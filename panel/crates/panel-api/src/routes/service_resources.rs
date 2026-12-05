//! Vertical scaling of a service (Jelastic `SetCloudletsCount`):
//! `PUT /api/compose-projects/:id/resources`, merged into the Compose
//! router.
//!
//! Memory is chosen in whole 128 MiB units
//! (`panel_core::resources::RESOURCE_UNIT_MB`). The limits are stored on the
//! service and applied to every container through the generated Compose
//! override on its next deployment, the mechanism previews use; with
//! `redeploy: true` that deployment is queued right away.

use crate::auth::{perm, ServiceAccess};
use crate::db;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::routing::put;
use axum::{Json, Router};
use panel_core::previews::ResourceLimits;
use panel_core::rbac::Permission;
use panel_core::resources::validate_service_resources;
use panel_core::types::{ComposeProject, ComposeSource, DeploymentInfo};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new().route("/:id/resources", put(update_resources))
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResourcesBody {
    /// Memory limit in MiB **per container** of the service (no swap), a
    /// multiple of 128 (128..=65536). Omit together with `cpu_millis` to
    /// remove the limits.
    #[serde(default)]
    memory_mb: Option<u32>,
    /// CPU limit per container, in thousandths of a CPU (100..=64000).
    #[serde(default)]
    cpu_millis: Option<u32>,
    /// Queue a deployment so the limits apply now (also needs
    /// `services:deploy`).
    #[serde(default)]
    redeploy: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct ResourcesResponse {
    #[schema(value_type = crate::routes::openapi::ComposeProjectDoc)]
    project: ComposeProject,
    #[schema(value_type = Option<crate::routes::openapi::DeploymentInfoDoc>)]
    deployment: Option<DeploymentInfo>,
}

/// The requested limits: both values or neither.
fn requested_limits(body: &ResourcesBody) -> ApiResult<Option<ResourceLimits>> {
    match (body.memory_mb, body.cpu_millis) {
        (Some(memory_mb), Some(cpu_millis)) => {
            let limits = ResourceLimits {
                memory_mb,
                cpu_millis,
            };
            validate_service_resources(&limits).map_err(ApiError::BadRequest)?;
            Ok(Some(limits))
        }
        (None, None) => Ok(None),
        _ => Err(ApiError::BadRequest(
            "give memory_mb and cpu_millis together, or neither to remove the limits".into(),
        )),
    }
}

/// Sets or removes the memory (no swap) and CPU limit that applies to each
/// container of the service; no PID cap is set.
#[utoipa::path(
    put,
    operation_id = "setServiceResources",
    path = "/api/compose-projects/{id}/resources",
    tag = "compose-projects",
    params(("id" = Uuid, Path, description = "Service")),
    request_body = ResourcesBody,
    responses(
        (status = 200, description = "Updated service, and the deployment when `redeploy`", body = ResourcesResponse),
        (status = 400, description = "Memory not a multiple of 128 MiB, a value out of range, or a static site"),
        (status = 403, description = "Missing services:update (and services:deploy with redeploy)"),
        (status = 404, description = "No such service"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn update_resources(
    ServiceAccess {
        principal: user,
        service,
        ..
    }: ServiceAccess<perm::ServicesUpdate>,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<ResourcesBody>,
) -> ApiResult<Json<ResourcesResponse>> {
    if body.redeploy {
        user.require(Permission::ServicesDeploy, service.target())?;
    }
    let limits = requested_limits(&body)?;
    let project = db::compose_projects::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound("service not found".into()))?;
    if matches!(project.source, ComposeSource::Static(_)) {
        return Err(ApiError::BadRequest(
            "a static site runs no containers to limit".into(),
        ));
    }
    db::compose_projects::set_resource_limits(&state.db, id, limits).await?;
    let deployment = if body.redeploy {
        Some(
            state
                .deploy_queue
                .enqueue(&state.db, id, &project.slug, false, "manual")
                .await?,
        )
    } else {
        None
    };
    db::audit::record(
        &state.db,
        Some(user.id),
        user.actor_kind(),
        "update_service_resources",
        Some(&project.slug),
        serde_json::json!({
            "project_id": id,
            "memory_mb": limits.map(|l| l.memory_mb),
            "cpu_millis": limits.map(|l| l.cpu_millis),
            "deployment_id": deployment.as_ref().map(|d| d.id),
        }),
    )
    .await
    .ok();
    let project = db::compose_projects::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound("service not found".into()))?;
    Ok(Json(ResourcesResponse {
        project,
        deployment,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(memory_mb: Option<u32>, cpu_millis: Option<u32>) -> ResourcesBody {
        ResourcesBody {
            memory_mb,
            cpu_millis,
            redeploy: false,
        }
    }

    /// The unit lives in `panel_core::resources`; the migration's CHECK and
    /// the frontend repeat it. Fails when one of them drifts.
    #[test]
    fn the_unit_is_the_same_in_the_schema_and_the_frontend() {
        use panel_core::resources::{MAX_SERVICE_MEMORY_MB, RESOURCE_UNIT_MB};
        let migration = include_str!("../../migrations/0025_service_resources.sql");
        assert!(migration.contains(&format!(
            "memory_mb BETWEEN {RESOURCE_UNIT_MB} AND {MAX_SERVICE_MEMORY_MB} AND memory_mb % {RESOURCE_UNIT_MB} = 0"
        )));
        let frontend = include_str!("../../../../frontend/src/api.ts");
        assert!(frontend.contains(&format!(
            "export const RESOURCE_UNIT_MB = {RESOURCE_UNIT_MB};"
        )));
        assert!(frontend.contains(&format!(
            "export const MAX_SERVICE_MEMORY_MB = {MAX_SERVICE_MEMORY_MB};"
        )));
    }

    #[test]
    fn limits_come_together_in_whole_units() {
        assert_eq!(
            requested_limits(&body(Some(256), Some(500))).unwrap(),
            Some(ResourceLimits {
                memory_mb: 256,
                cpu_millis: 500
            })
        );
        assert_eq!(requested_limits(&body(None, None)).unwrap(), None);
        assert!(requested_limits(&body(Some(256), None)).is_err());
        assert!(requested_limits(&body(None, Some(500))).is_err());
        assert!(requested_limits(&body(Some(200), Some(500))).is_err());
        assert!(requested_limits(&body(Some(128), Some(50))).is_err());
    }
}
