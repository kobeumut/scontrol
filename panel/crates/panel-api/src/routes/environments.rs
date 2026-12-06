//! Environment lifecycle, summary, and clone (Jelastic `StartEnv`,
//! `StopEnv`, `RestartNodes`, `GetEnvInfo`, `CloneEnv`) under
//! `/api/projects/:id/environments/:environment_id/...`. Merged into the
//! projects router; the work is in `services::environments`.

use crate::auth::{perm, Principal, ProjectAccess};
use crate::db;
use crate::error::{ApiError, ApiResult};
use crate::services::environments::{
    self, CloneRequest, ClonedService, EnvironmentSummary, LifecycleAction, LifecycleReport,
};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use panel_core::rbac::{Permission, Target};
use panel_core::types::{validate, DeploymentInfo, Environment};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/:id/environments/:environment_id/start", post(start))
        .route("/:id/environments/:environment_id/stop", post(stop))
        .route("/:id/environments/:environment_id/restart", post(restart))
        .route("/:id/environments/:environment_id/summary", get(summary))
        .route("/:id/environments/:environment_id/clone", post(clone))
}

async fn find_environment(state: &AppState, project_id: Uuid, id: Uuid) -> ApiResult<Environment> {
    db::projects::find_environment(&state.db, id)
        .await?
        .filter(|e| e.project_id == project_id)
        .ok_or_else(|| ApiError::NotFound("environment not found".into()))
}

async fn lifecycle(
    state: &AppState,
    principal: &Principal,
    project_id: Uuid,
    environment_id: Uuid,
    action: LifecycleAction,
) -> ApiResult<Json<LifecycleReport>> {
    let project = db::projects::find_by_id(&state.db, project_id)
        .await?
        .ok_or_else(|| ApiError::NotFound("project not found".into()))?;
    let report = environments::run_lifecycle(state, environment_id, action).await?;
    db::audit::record(
        &state.db,
        Some(principal.id),
        principal.actor_kind(),
        &format!("environment_{}", action.as_str()),
        Some(&project.slug),
        serde_json::json!({
            "project_id": project_id,
            "environment_id": environment_id,
            "succeeded": report.succeeded,
            "skipped": report.skipped,
            "failed": report.failed,
            "services": report.services.iter().map(|s| s.service_id).collect::<Vec<_>>(),
        }),
    )
    .await
    .ok();
    Ok(Json(report))
}

/// Starts the stopped containers of every service in the environment, each
/// through the agent of its own server. Static sites, services with a
/// deployment in progress, and services never deployed are skipped; one
/// service's failure is reported without stopping the others.
#[utoipa::path(
    post,
    operation_id = "startEnvironment",
    path = "/api/projects/{id}/environments/{environment_id}/start",
    tag = "environments",
    params(("id" = Uuid, Path, description = "Project"), ("environment_id" = Uuid, Path, description = "Environment")),
    responses(
        (status = 200, description = "Per-service result", body = LifecycleReport),
        (status = 403, description = "Missing services:deploy on the environment"),
        (status = 404, description = "No such project or environment"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn start(
    ProjectAccess { principal, .. }: ProjectAccess<perm::ServicesDeploy>,
    State(state): State<AppState>,
    Path((id, environment_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<LifecycleReport>> {
    lifecycle(
        &state,
        &principal,
        id,
        environment_id,
        LifecycleAction::Start,
    )
    .await
}

/// Stops every service of the environment (`docker compose stop`, data and
/// containers kept).
#[utoipa::path(
    post,
    operation_id = "stopEnvironment",
    path = "/api/projects/{id}/environments/{environment_id}/stop",
    tag = "environments",
    params(("id" = Uuid, Path, description = "Project"), ("environment_id" = Uuid, Path, description = "Environment")),
    responses(
        (status = 200, description = "Per-service result", body = LifecycleReport),
        (status = 403, description = "Missing services:deploy on the environment"),
        (status = 404, description = "No such project or environment"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn stop(
    ProjectAccess { principal, .. }: ProjectAccess<perm::ServicesDeploy>,
    State(state): State<AppState>,
    Path((id, environment_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<LifecycleReport>> {
    lifecycle(
        &state,
        &principal,
        id,
        environment_id,
        LifecycleAction::Stop,
    )
    .await
}

/// Restarts the containers of every service of the environment.
#[utoipa::path(
    post,
    operation_id = "restartEnvironment",
    path = "/api/projects/{id}/environments/{environment_id}/restart",
    tag = "environments",
    params(("id" = Uuid, Path, description = "Project"), ("environment_id" = Uuid, Path, description = "Environment")),
    responses(
        (status = 200, description = "Per-service result", body = LifecycleReport),
        (status = 403, description = "Missing services:deploy on the environment"),
        (status = 404, description = "No such project or environment"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn restart(
    ProjectAccess { principal, .. }: ProjectAccess<perm::ServicesDeploy>,
    State(state): State<AppState>,
    Path((id, environment_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<LifecycleReport>> {
    lifecycle(
        &state,
        &principal,
        id,
        environment_id,
        LifecycleAction::Restart,
    )
    .await
}

/// Services, status, domains, last deployment, and reserved resources of
/// the environment in one answer.
#[utoipa::path(
    get,
    operation_id = "getEnvironmentSummary",
    path = "/api/projects/{id}/environments/{environment_id}/summary",
    tag = "environments",
    params(("id" = Uuid, Path, description = "Project"), ("environment_id" = Uuid, Path, description = "Environment")),
    responses(
        (status = 200, description = "Environment summary", body = EnvironmentSummary),
        (status = 403, description = "Missing services:read on the environment"),
        (status = 404, description = "No such project or environment"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn summary(
    _: ProjectAccess<perm::ServicesRead>,
    State(state): State<AppState>,
    Path((id, environment_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<EnvironmentSummary>> {
    let environment = find_environment(&state, id, environment_id).await?;
    Ok(Json(environments::summary(&state, environment).await?))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloneBody {
    /// Name of the new environment.
    name: String,
    /// Slug of the new environment; derived from `name` when omitted.
    #[serde(default)]
    slug: Option<String>,
    /// Queue a deployment of every copy (also needs `services:deploy`).
    #[serde(default)]
    deploy: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct CloneResponse {
    #[schema(value_type = crate::routes::openapi::EnvironmentDoc)]
    environment: Environment,
    services: Vec<ClonedService>,
    #[schema(value_type = Vec<crate::routes::openapi::DeploymentInfoDoc>)]
    deployments: Vec<DeploymentInfo>,
    /// Copies whose deployment could not be queued (`deploy: true`); the
    /// environment and the copies exist regardless, deploy them again.
    deploy_failures: Vec<DeployFailure>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct DeployFailure {
    service_id: Uuid,
    message: String,
}

/// Copies the environment: its variables and its services' definitions and
/// variables into a new environment of the same project. Domains, volumes
/// and data, deployments, webhook secrets, deploy keys and Git tokens,
/// previews, and scheduled jobs are not copied. Database services get new
/// credentials and a new loopback port. Every copy stays on its original's
/// server. Variable values are sealed again for their new scope and never
/// returned.
///
/// Needs `projects:update`, `services:create`, and `variables:update` on
/// the project, `services:read` and `variables:read` on the source
/// environment, and `services:deploy` on the project with `deploy: true`.
#[utoipa::path(
    post,
    operation_id = "cloneEnvironment",
    path = "/api/projects/{id}/environments/{environment_id}/clone",
    tag = "environments",
    params(("id" = Uuid, Path, description = "Project"), ("environment_id" = Uuid, Path, description = "Environment to copy")),
    request_body = CloneBody,
    responses(
        (status = 201, description = "The new environment and its services", body = CloneResponse),
        (status = 400, description = "Invalid name or slug"),
        (status = 403, description = "A required permission is missing"),
        (status = 404, description = "No such project or environment"),
        (status = 409, description = "Slug taken, or a server cannot take the copies"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn clone(
    ProjectAccess { principal, .. }: ProjectAccess<perm::ServicesRead>,
    State(state): State<AppState>,
    Path((id, environment_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<CloneBody>,
) -> ApiResult<(StatusCode, Json<CloneResponse>)> {
    let source_target = Target::Environment {
        project: id,
        environment: environment_id,
    };
    let project_target = Target::Project(id);
    // Every permission the request needs, before anything changes.
    principal.require(Permission::VariablesRead, source_target)?;
    principal.require(Permission::ProjectsUpdate, project_target)?;
    principal.require(Permission::ServicesCreate, project_target)?;
    principal.require(Permission::VariablesUpdate, project_target)?;
    if body.deploy {
        principal.require(Permission::ServicesDeploy, project_target)?;
    }
    let name = body.name.trim();
    if name.is_empty() || name.len() > 100 {
        return Err(ApiError::BadRequest(
            "name must be 1..=100 characters".into(),
        ));
    }
    let slug = match body.slug {
        Some(slug) if validate::is_valid_project_slug(&slug) => slug,
        Some(_) => return Err(ApiError::BadRequest("invalid environment slug".into())),
        None => crate::routes::projects::slugify(name)?,
    };
    let project = db::projects::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound("project not found".into()))?;
    let source = find_environment(&state, id, environment_id).await?;
    let outcome = environments::clone_environment(
        &state,
        CloneRequest {
            project_id: id,
            source: &source,
            name,
            slug: &slug,
            // The copies belong to the project's owner, like the originals,
            // whoever asks for the clone.
            owner_user_id: project.owner_user_id,
        },
    )
    .await?;
    // The environment exists from here on: a failed enqueue is reported
    // with the result, never as an error that would invite a retry (which
    // would meet the taken slug).
    let mut deployments = Vec::new();
    let mut deploy_failures = Vec::new();
    if body.deploy {
        for service in &outcome.services {
            match state
                .deploy_queue
                .enqueue(&state.db, service.id, &service.slug, false, "manual")
                .await
            {
                Ok(deployment) => deployments.push(deployment),
                Err(error) => deploy_failures.push(DeployFailure {
                    service_id: service.id,
                    message: environments::public_message(&error),
                }),
            }
        }
    }
    db::audit::record(
        &state.db,
        Some(principal.id),
        principal.actor_kind(),
        "clone_environment",
        Some(&project.slug),
        serde_json::json!({
            "project_id": id,
            "environment_id": environment_id,
            "new_environment_id": outcome.environment.id,
            "services": outcome.services.iter().map(|s| serde_json::json!({
                "source_id": s.source_id,
                "id": s.id,
            })).collect::<Vec<_>>(),
            "deploy": body.deploy,
            "deploy_failures": deploy_failures.len(),
        }),
    )
    .await
    .ok();
    Ok((
        StatusCode::CREATED,
        Json(CloneResponse {
            environment: outcome.environment,
            services: outcome.services,
            deployments,
            deploy_failures,
        }),
    ))
}
