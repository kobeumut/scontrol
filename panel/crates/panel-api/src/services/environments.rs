//! Environment-wide operations (Jelastic `StartEnv` / `StopEnv` /
//! `RestartNodes`, `GetEnvInfo`, `CloneEnv`) over the services of one
//! environment.
//!
//! Every service is acted on through the agent of the server it is placed
//! on (`AgentPool::for_server_id`), never through the local agent for a
//! remote service. A service that cannot take the action is reported on its
//! own; one failure never stops the others.
//!
//! A clone copies service definitions, not data: no domains, no volumes, no
//! deployments. Variable layers are opened and sealed again under the new
//! scope (the associated data names the scope, so a ciphertext cannot simply
//! be copied); plaintext exists only in memory during the copy. Database
//! services get new credentials and a new loopback port.

use crate::db;
use crate::db::projects::EnvScope;
use crate::error::{ApiError, ApiResult};
use crate::services::{database_services as credentials, env_layers};
use crate::state::AppState;
use chrono::{DateTime, Utc};
use panel_core::adapters::ComposeProjectActionParams;
use panel_core::error::CoreError;
use panel_core::previews::ResourceLimits;
use panel_core::resources::memory_units;
use panel_core::types::{validate, ComposeProject, ComposeSource, DeploymentStatus, Environment};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// Most services one clone copies.
pub const MAX_CLONE_SERVICES: usize = 100;

/// What to do with every service of an environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleAction {
    Start,
    Stop,
    Restart,
}

impl LifecycleAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }
}

/// How the action went for one service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcome {
    Succeeded,
    /// Nothing to do (a static site, a deployment in progress, never
    /// deployed); `message` says why.
    Skipped,
    Failed,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ServiceActionResult {
    pub service_id: Uuid,
    pub name: String,
    pub slug: String,
    pub server_id: Uuid,
    pub outcome: ActionOutcome,
    /// Why it was skipped or failed. Never carries command output.
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct LifecycleReport {
    pub action: LifecycleAction,
    pub environment_id: Uuid,
    pub succeeded: usize,
    pub skipped: usize,
    pub failed: usize,
    pub services: Vec<ServiceActionResult>,
}

/// The services of an environment, previews and services being deleted
/// left out (previews follow their parent's pull request, not the
/// environment).
pub async fn services_of(state: &AppState, environment_id: Uuid) -> ApiResult<Vec<ComposeProject>> {
    Ok(db::compose_projects::list_in_environment(&state.db, environment_id).await?)
}

/// A message about `error` that is safe to show: what the API would answer
/// for it, without agent output or internals.
pub fn public_message(error: &ApiError) -> String {
    match error {
        ApiError::Core(CoreError::Validation(m))
        | ApiError::Core(CoreError::NotFound(m))
        | ApiError::Core(CoreError::AlreadyExists(m))
        | ApiError::Core(CoreError::PermissionDenied(m))
        | ApiError::Core(CoreError::Cancelled(m))
        | ApiError::BadRequest(m)
        | ApiError::NotFound(m)
        | ApiError::Conflict(m) => m.clone(),
        ApiError::Core(_) => "the server's agent could not complete the action".into(),
        ApiError::Unauthorized | ApiError::Forbidden => "not allowed".into(),
        ApiError::Db(_) | ApiError::Internal(_) => "internal error".into(),
    }
}

/// How many services of one environment are acted on at once on the same
/// server; servers are worked in parallel with each other.
const LIFECYCLE_PER_SERVER: usize = 4;

/// Runs `action` on every service of the environment, each on its own
/// server, and reports per service. At most [`LIFECYCLE_PER_SERVER`]
/// services of a server are in flight at once, so a large environment
/// cannot flood an agent. The work runs on its own task: a client that
/// goes away mid-way does not cancel it, so every service's status is
/// still recorded.
pub async fn run_lifecycle(
    state: &AppState,
    environment_id: Uuid,
    action: LifecycleAction,
) -> ApiResult<LifecycleReport> {
    use futures::StreamExt;

    let services = services_of(state, environment_id).await?;
    let mut by_server: HashMap<Uuid, Vec<ComposeProject>> = HashMap::new();
    for service in services {
        by_server
            .entry(service.server_id)
            .or_default()
            .push(service);
    }
    let state = state.clone();
    let worker = tokio::spawn(async move {
        let per_server = by_server.into_values().map(|services| {
            let state = state.clone();
            async move {
                futures::stream::iter(services)
                    .map(|service| {
                        let state = state.clone();
                        async move { act_on_service(&state, service, action).await }
                    })
                    .buffer_unordered(LIFECYCLE_PER_SERVER)
                    .collect::<Vec<_>>()
                    .await
            }
        });
        let mut results: Vec<ServiceActionResult> = futures::future::join_all(per_server)
            .await
            .into_iter()
            .flatten()
            .collect();
        results.sort_by(|a, b| a.name.cmp(&b.name).then(a.slug.cmp(&b.slug)));
        results
    });
    let results = worker
        .await
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("environment action task: {e}")))?;
    let count = |o: ActionOutcome| results.iter().filter(|r| r.outcome == o).count();
    Ok(LifecycleReport {
        action,
        environment_id,
        succeeded: count(ActionOutcome::Succeeded),
        skipped: count(ActionOutcome::Skipped),
        failed: count(ActionOutcome::Failed),
        services: results,
    })
}

async fn act_on_service(
    state: &AppState,
    service: ComposeProject,
    action: LifecycleAction,
) -> ServiceActionResult {
    let mut result = ServiceActionResult {
        service_id: service.id,
        name: service.name.clone(),
        slug: service.slug.clone(),
        server_id: service.server_id,
        outcome: ActionOutcome::Skipped,
        message: None,
    };
    if matches!(service.source, ComposeSource::Static(_)) {
        result.message = Some("a static site runs no containers".into());
        return result;
    }
    // A deployment in progress (or waiting) decides what runs; a service
    // created without deploying is `queued` with no job and falls through
    // to the agent, which reports it as not deployed.
    let waiting = match db::compose_projects::queued_count(&state.db, service.id).await {
        Ok(n) => n > 0,
        Err(error) => {
            result.outcome = ActionOutcome::Failed;
            result.message = Some(public_message(&ApiError::Db(error)));
            return result;
        }
    };
    if service.status == DeploymentStatus::Running || waiting {
        result.message = Some("a deployment is queued or running".into());
        return result;
    }
    match perform(state, &service, action).await {
        Ok(()) => {
            result.outcome = ActionOutcome::Succeeded;
            let status = match action {
                LifecycleAction::Stop => Some(DeploymentStatus::Stopped),
                // Running again: the containers of its last deployment.
                LifecycleAction::Start | LifecycleAction::Restart
                    if service.status == DeploymentStatus::Stopped =>
                {
                    Some(DeploymentStatus::Succeeded)
                }
                _ => None,
            };
            if let Some(status) = status {
                if let Err(error) =
                    db::compose_projects::set_status(&state.db, service.id, status).await
                {
                    tracing::error!(%error, service = %service.id, "recording service status");
                }
            }
        }
        // Never deployed: there is nothing on the server to act on.
        Err(ApiError::Core(CoreError::NotFound(_))) => {
            result.message = Some("not deployed yet".into());
        }
        Err(error) => {
            if matches!(
                error,
                ApiError::Core(CoreError::External(_) | CoreError::Io(_))
                    | ApiError::Db(_)
                    | ApiError::Internal(_)
            ) {
                tracing::error!(error = %error, service = %service.id, action = action.as_str(), "environment action");
            }
            result.outcome = ActionOutcome::Failed;
            result.message = Some(public_message(&error));
        }
    }
    result
}

async fn perform(
    state: &AppState,
    service: &ComposeProject,
    action: LifecycleAction,
) -> ApiResult<()> {
    // The agent of the service's own server; an unreachable or unknown
    // server fails this service only, and never falls back to this host.
    let agent = state
        .agents
        .for_server_id(&state.db, service.server_id)
        .await?;
    let params = ComposeProjectActionParams {
        project_slug: service.slug.clone(),
    };
    match action {
        LifecycleAction::Start => agent.start_compose_project(params).await?,
        LifecycleAction::Stop => agent.stop_compose_project(params).await?,
        LifecycleAction::Restart => agent.restart_compose_project(params).await?,
    }
    Ok(())
}

// ---------------------------------------------------------------- summary

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DomainSummary {
    pub domain: String,
    pub service_name: String,
    pub https: bool,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct LastDeployment {
    pub id: Uuid,
    pub status: String,
    pub trigger: String,
    pub commit_sha: Option<String>,
    pub queued_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// Where a service's limits come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitSource {
    /// Vertical scaling (`PUT /api/compose-projects/:id/resources`).
    Panel,
    /// The application or database spec's own limits.
    Spec,
    /// No limit.
    None,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ServiceSummary {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    /// `git`, `raw`, `application`, `static`, or `database`.
    pub kind: String,
    #[schema(value_type = crate::routes::openapi::DeploymentStatusDoc)]
    pub status: DeploymentStatus,
    pub server_id: Uuid,
    pub server_name: Option<String>,
    pub description: String,
    pub tags: Vec<String>,
    pub domains: Vec<DomainSummary>,
    pub last_deployment: Option<LastDeployment>,
    /// Effective memory limit in MiB **per container** of the service (no
    /// swap), if any. A service with several containers may use this much
    /// in each.
    pub memory_mb: Option<u32>,
    /// Effective CPU limit per container, in thousandths of a CPU, if any.
    pub cpu_millis: Option<u32>,
    pub limit_source: LimitSource,
}

#[derive(Debug, Clone, Default, Serialize, utoipa::ToSchema)]
pub struct SummaryTotals {
    pub services: usize,
    pub running: usize,
    pub stopped: usize,
    pub failed: usize,
    /// Services with a deployment queued or running.
    pub deploying: usize,
    /// Services created without a deployment that never ran one.
    pub not_deployed: usize,
    pub domains: usize,
    /// Sum over services of their per-container memory limit (each service
    /// counted once, whatever its number of containers).
    pub memory_mb: u64,
    /// The same in 128 MiB resource units.
    pub memory_units: u64,
    /// Sum over services of their per-container CPU limit.
    pub cpu_millis: u64,
    /// Services without a memory limit (not in the sums).
    pub unlimited: usize,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct EnvironmentSummary {
    #[schema(value_type = crate::routes::openapi::EnvironmentDoc)]
    pub environment: Environment,
    pub services: Vec<ServiceSummary>,
    pub totals: SummaryTotals,
    /// The project's owner is under the reseller model: a service's limits
    /// are the whole service's, split among its containers, and `memory_mb`
    /// of a service is what it reserves in total. Otherwise every container
    /// gets the limit.
    pub limits_shared: bool,
}

/// The limits a service's containers run under, and where they come from.
pub fn effective_limits(service: &ComposeProject) -> (Option<u32>, Option<u32>, LimitSource) {
    if let Some(ResourceLimits {
        memory_mb,
        cpu_millis,
    }) = service.resource_limits
    {
        if !matches!(service.source, ComposeSource::Static(_)) {
            return (Some(memory_mb), Some(cpu_millis), LimitSource::Panel);
        }
    }
    let (memory, cpu) = match &service.source {
        ComposeSource::Application(spec) => (spec.memory_limit_mb, spec.cpu_limit_millis),
        ComposeSource::Database(spec) => (spec.memory_limit_mb, spec.cpu_limit_millis),
        _ => (None, None),
    };
    let source = if memory.is_some() || cpu.is_some() {
        LimitSource::Spec
    } else {
        LimitSource::None
    };
    (memory, cpu, source)
}

/// Services, status, domains, last deployment, and reserved resources of
/// one environment, in one answer.
pub async fn summary(state: &AppState, environment: Environment) -> ApiResult<EnvironmentSummary> {
    let services = services_of(state, environment.id).await?;
    let limits_shared =
        crate::services::deploy_queue::paid_by_managed_account(&state.db, environment.id).await?;
    let ids: Vec<Uuid> = services.iter().map(|s| s.id).collect();
    let servers: HashMap<Uuid, String> = db::servers::list(&state.db)
        .await?
        .into_iter()
        .map(|s| (s.id, s.name))
        .collect();
    let mut domains: HashMap<Uuid, Vec<DomainSummary>> = HashMap::new();
    for (project_id, domain, service_name, https) in
        sqlx::query_as::<_, (Uuid, String, String, bool)>(
            "SELECT project_id, domain, service_name, https FROM compose_project_domains
             WHERE project_id = ANY($1) ORDER BY domain",
        )
        .bind(&ids)
        .fetch_all(&state.db)
        .await?
    {
        domains.entry(project_id).or_default().push(DomainSummary {
            domain,
            service_name,
            https,
        });
    }
    type DeploymentRow = (
        Uuid,
        Uuid,
        String,
        String,
        Option<String>,
        DateTime<Utc>,
        Option<DateTime<Utc>>,
    );
    let mut last: HashMap<Uuid, LastDeployment> = HashMap::new();
    for (project_id, id, status, trigger, commit_sha, queued_at, finished_at) in
        sqlx::query_as::<_, DeploymentRow>(
            "SELECT DISTINCT ON (project_id) project_id, id, status, trigger, commit_sha,
                    queued_at, finished_at
             FROM compose_deployments WHERE project_id = ANY($1)
             ORDER BY project_id, queued_at DESC",
        )
        .bind(&ids)
        .fetch_all(&state.db)
        .await?
    {
        last.insert(
            project_id,
            LastDeployment {
                id,
                status,
                trigger,
                commit_sha,
                queued_at,
                finished_at,
            },
        );
    }

    let mut totals = SummaryTotals::default();
    let mut summaries = Vec::with_capacity(services.len());
    for service in services {
        let (memory_mb, cpu_millis, limit_source) = effective_limits(&service);
        let service_domains = domains.remove(&service.id).unwrap_or_default();
        let last_deployment = last.remove(&service.id);
        totals.services += 1;
        totals.domains += service_domains.len();
        // A service created without deploying is `queued` with no job: it is
        // not deploying, it was never deployed.
        let job_active = last_deployment
            .as_ref()
            .is_some_and(|d| d.status == "queued" || d.status == "running");
        match service.status {
            DeploymentStatus::Succeeded => totals.running += 1,
            DeploymentStatus::Stopped => totals.stopped += 1,
            DeploymentStatus::Failed | DeploymentStatus::Cancelled => totals.failed += 1,
            DeploymentStatus::Running => totals.deploying += 1,
            DeploymentStatus::Queued if job_active => totals.deploying += 1,
            DeploymentStatus::Queued => totals.not_deployed += 1,
        }
        // A static site reserves no container resources.
        if !matches!(service.source, ComposeSource::Static(_)) {
            match memory_mb {
                Some(mb) => {
                    totals.memory_mb += u64::from(mb);
                    totals.memory_units += u64::from(memory_units(mb));
                }
                None => totals.unlimited += 1,
            }
            totals.cpu_millis += u64::from(cpu_millis.unwrap_or(0));
        }
        summaries.push(ServiceSummary {
            id: service.id,
            kind: service.source.kind().to_string(),
            status: service.status,
            server_name: servers.get(&service.server_id).cloned(),
            server_id: service.server_id,
            domains: service_domains,
            last_deployment,
            memory_mb,
            cpu_millis,
            limit_source,
            name: service.name,
            slug: service.slug,
            description: service.description,
            tags: service.tags,
        });
    }
    Ok(EnvironmentSummary {
        environment,
        services: summaries,
        totals,
        limits_shared,
    })
}

// ------------------------------------------------------------------ clone

/// A service created by a clone.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ClonedService {
    pub source_id: Uuid,
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    /// The original used a deploy key or HTTPS token. Those stay on the
    /// original's agent and are not copied: set them on the clone before
    /// it can fetch a private repository.
    pub needs_git_credentials: bool,
}

pub struct CloneRequest<'a> {
    pub project_id: Uuid,
    pub source: &'a Environment,
    pub name: &'a str,
    pub slug: &'a str,
    pub owner_user_id: Uuid,
}

pub struct CloneOutcome {
    pub environment: Environment,
    pub services: Vec<ClonedService>,
}

/// Picks a free slug for the clone of `base` in the environment `env_slug`:
/// `<base>-<env>`, shortened to fit, with a random suffix when taken.
fn clone_slug(base: &str, env_slug: &str, taken: &HashSet<String>) -> Option<String> {
    const MAX: usize = 48;
    let random = || Uuid::new_v4().simple().to_string()[..6].to_string();
    let mut tails = vec![env_slug.to_string()];
    for _ in 0..8 {
        tails.push(format!(
            "{}-{}",
            &env_slug[..env_slug.len().min(12)],
            random()
        ));
    }
    for tail in tails {
        let room = MAX.saturating_sub(tail.len() + 1);
        if room < 3 {
            continue;
        }
        let head = base[..base.len().min(room)].trim_end_matches('-');
        let candidate = format!("{head}-{tail}");
        if validate::is_valid_project_slug(&candidate) && !taken.contains(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Creates the new environment with copies of the source environment's
/// services and variable layers, in one transaction. Nothing is deployed.
pub async fn clone_environment(
    state: &AppState,
    request: CloneRequest<'_>,
) -> ApiResult<CloneOutcome> {
    let services = services_of(state, request.source.id).await?;
    if services.len() > MAX_CLONE_SERVICES {
        return Err(ApiError::BadRequest(format!(
            "an environment with more than {MAX_CLONE_SERVICES} services cannot be cloned"
        )));
    }
    // Each copy goes on its original's server, which must be able to take
    // it now (online, not draining, room left); a clone never moves a
    // service to another server silently.
    let servers: HashMap<Uuid, db::servers::Server> = db::servers::list(&state.db)
        .await?
        .into_iter()
        .map(|s| (s.id, s))
        .collect();
    let mut added: HashMap<Uuid, i64> = HashMap::new();
    let mut added_memory: HashMap<Uuid, i64> = HashMap::new();
    for service in &services {
        let server = servers
            .get(&service.server_id)
            .ok_or_else(|| ApiError::Conflict(format!("the server of {} is gone", service.slug)))?;
        let needs_docker = !matches!(service.source, ComposeSource::Static(_));
        let count = added.entry(server.id).or_default();
        *count += 1;
        let mut probe = server.clone();
        probe.service_count += *count - 1;
        // Every copy reserves what its original does; earlier copies in
        // this clone count too.
        let memory = added_memory.entry(server.id).or_default();
        probe.reserved_memory_mb += *memory;
        *memory += service
            .resource_limits
            .map_or(0, |l| i64::from(l.memory_mb));
        let demand = crate::services::placement::Demand {
            needs_docker,
            memory_mb: service.resource_limits.map(|l| l.memory_mb),
            cpu_millis: None,
        };
        if let Some(reason) = crate::services::placement::ineligible_reason(&probe, &demand) {
            return Err(ApiError::Conflict(format!(
                "cannot clone {}: {reason}",
                service.slug
            )));
        }
    }

    // Plaintext of every layer, opened before the transaction and only
    // ever held in memory.
    let environment_pairs = env_layers::open_layer(
        &state.db,
        &state.secret_box,
        EnvScope::Environment(request.source.id),
    )
    .await?;
    let mut service_pairs = HashMap::with_capacity(services.len());
    for service in &services {
        service_pairs.insert(
            service.id,
            env_layers::open_layer(&state.db, &state.secret_box, EnvScope::Service(service.id))
                .await?,
        );
    }
    let git_access: HashSet<Uuid> = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM compose_projects
         WHERE id = ANY($1) AND (deploy_public_key IS NOT NULL OR git_token_host IS NOT NULL)",
    )
    .bind(services.iter().map(|s| s.id).collect::<Vec<_>>())
    .fetch_all(&state.db)
    .await?
    .into_iter()
    .collect();

    let mut taken: HashSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT slug FROM compose_projects WHERE slug LIKE '%' || $1 || '%'",
    )
    .bind(request.slug)
    .fetch_all(&state.db)
    .await?
    .into_iter()
    .collect();

    let mut tx = state.db.begin().await?;
    let environment_id = Uuid::new_v4();
    let environment: (Uuid, Uuid, String, String, DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "INSERT INTO environments (id, project_id, name, slug) VALUES ($1, $2, $3, $4)
         RETURNING id, project_id, name, slug, created_at, updated_at",
    )
    .bind(environment_id)
    .bind(request.project_id)
    .bind(request.name)
    .bind(request.slug)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| {
        if e.as_database_error()
            .is_some_and(|d| d.is_unique_violation())
        {
            ApiError::Conflict("an environment with this slug already exists".into())
        } else {
            ApiError::Db(e)
        }
    })?;
    let environment = Environment {
        id: environment.0,
        project_id: environment.1,
        name: environment.2,
        slug: environment.3,
        created_at: environment.4,
        updated_at: environment.5,
    };
    env_layers::replace_in(
        &mut tx,
        &state.secret_box,
        EnvScope::Environment(environment.id),
        &environment_pairs,
    )
    .await?;

    let mut cloned = Vec::with_capacity(services.len());
    for service in &services {
        let slug = clone_slug(&service.slug, request.slug, &taken).ok_or_else(|| {
            ApiError::Conflict(format!("no free slug for the copy of {}", service.slug))
        })?;
        taken.insert(slug.clone());
        let id = Uuid::new_v4();
        db::compose_projects::create_in(
            &mut tx,
            id,
            &service.name,
            &slug,
            request.owner_user_id,
            environment.id,
            &service.source,
            // On its original's server with its original's reservation,
            // from the first write: the quota, pool and capacity rules of
            // migration 0026 judge each copy inside this transaction, and a
            // refusal rolls the whole clone back.
            &db::compose_projects::Allocation {
                server_id: service.server_id,
                memory_mb: service.resource_limits.map(|l| l.memory_mb),
                cpu_millis: service.resource_limits.map(|l| l.cpu_millis),
            },
        )
        .await
        .map_err(|e| {
            let unique = e
                .downcast_ref::<sqlx::Error>()
                .and_then(|e| e.as_database_error())
                .is_some_and(|e| e.is_unique_violation());
            if unique {
                ApiError::Conflict(format!("the slug {slug} was just taken; retry"))
            } else {
                ApiError::Internal(e)
            }
        })?;
        // Everything that describes the service, but nothing bound to its
        // host or its history: no domains, webhook secret, deploy key, Git
        // token, previews, jobs, or deployments.
        sqlx::query(
            "UPDATE compose_projects c SET
                 server_id = s.server_id, description = s.description, tags = s.tags,
                 template_id = s.template_id, join_shared_network = s.join_shared_network,
                 registry_id = s.registry_id, github_app_id = s.github_app_id,
                 github_installation_id = s.github_installation_id,
                 webhook_watch_paths = s.webhook_watch_paths,
                 memory_mb = s.memory_mb, cpu_millis = s.cpu_millis
             FROM compose_projects s WHERE c.id = $1 AND s.id = $2",
        )
        .bind(id)
        .bind(service.id)
        .execute(&mut *tx)
        .await?;
        let pairs = service_pairs.remove(&service.id).unwrap_or_default();
        env_layers::replace_in(&mut tx, &state.secret_box, EnvScope::Service(id), &pairs).await?;
        if let ComposeSource::Database(spec) = &service.source {
            // New credentials, sealed for the new service, and the lowest
            // free loopback port.
            let generated = credentials::generate(spec.engine);
            let sealed = credentials::seal(&state.secret_box, id, &generated);
            drop(generated);
            let port: Option<i32> = sqlx::query_scalar(
                "INSERT INTO database_services (project_id, loopback_port, credentials_ciphertext)
                 SELECT $1, port, $2 FROM generate_series(25000, 29999) AS port
                 WHERE NOT EXISTS (SELECT 1 FROM database_services WHERE loopback_port = port)
                 ORDER BY port LIMIT 1
                 RETURNING loopback_port",
            )
            .bind(id)
            .bind(&sealed)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| {
                // Another clone or database took the same port meanwhile.
                if e.as_database_error()
                    .is_some_and(|d| d.is_unique_violation())
                {
                    ApiError::Conflict("a database port was just taken; retry".into())
                } else {
                    ApiError::Db(e)
                }
            })?;
            if port.is_none() {
                return Err(ApiError::Conflict(
                    "no free loopback port for database services".into(),
                ));
            }
        }
        cloned.push(ClonedService {
            source_id: service.id,
            id,
            name: service.name.clone(),
            slug,
            needs_git_credentials: git_access.contains(&service.id),
        });
    }
    tx.commit().await?;
    Ok(CloneOutcome {
        environment,
        services: cloned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_slugs_fit_and_avoid_taken_ones() {
        let taken = HashSet::new();
        assert_eq!(clone_slug("web", "staging", &taken).unwrap(), "web-staging");
        let long = "a".repeat(48);
        let slug = clone_slug(&long, "staging", &taken).unwrap();
        assert!(slug.len() <= 48 && slug.ends_with("-staging"), "{slug}");
        assert!(validate::is_valid_project_slug(&slug));

        let taken: HashSet<String> = ["web-staging".to_string()].into();
        let slug = clone_slug("web", "staging", &taken).unwrap();
        assert_ne!(slug, "web-staging");
        assert!(slug.starts_with("web-staging-"), "{slug}");
        assert!(validate::is_valid_project_slug(&slug));
    }

    #[test]
    fn a_trailing_hyphen_is_not_doubled() {
        let base = format!("{}-b", "a".repeat(38));
        let slug = clone_slug(&base, "staging", &HashSet::new()).unwrap();
        assert!(!slug.contains("--"), "{slug}");
    }
}
