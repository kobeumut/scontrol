use chrono::{DateTime, Utc};
use panel_core::previews::ResourceLimits;
use panel_core::types::{
    ComposeDomain, ComposeProject, ComposeSource, DeploymentInfo, DeploymentSnapshot,
    DeploymentStatus,
};
use sqlx::PgPool;
use std::str::FromStr;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct ProjectRecord {
    id: Uuid,
    name: String,
    slug: String,
    owner_user_id: Uuid,
    environment_id: Uuid,
    env_layered: bool,
    server_id: Uuid,
    source: serde_json::Value,
    description: String,
    tags: Vec<String>,
    template_id: Option<String>,
    memory_mb: Option<i32>,
    cpu_millis: Option<i32>,
    status: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl ProjectRecord {
    fn into_project(self) -> anyhow::Result<ComposeProject> {
        Ok(ComposeProject {
            id: self.id,
            name: self.name,
            slug: self.slug,
            owner_user_id: self.owner_user_id,
            environment_id: self.environment_id,
            env_layered: self.env_layered,
            server_id: self.server_id,
            source: serde_json::from_value(self.source)?,
            description: self.description,
            tags: self.tags,
            template_id: self.template_id,
            resource_limits: match (self.memory_mb, self.cpu_millis) {
                (Some(memory_mb), Some(cpu_millis)) => Some(ResourceLimits {
                    memory_mb: u32::try_from(memory_mb)?,
                    cpu_millis: u32::try_from(cpu_millis)?,
                }),
                _ => None,
            },
            status: DeploymentStatus::from_str(&self.status).map_err(anyhow::Error::msg)?,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct DeploymentRecord {
    id: Uuid,
    project_id: Uuid,
    status: String,
    log_path: String,
    trigger: String,
    commit_sha: Option<String>,
    queued_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    error_message: Option<String>,
    rollback_of: Option<Uuid>,
    rollback_available: bool,
    image_override: Option<String>,
}

impl DeploymentRecord {
    fn into_info(self) -> anyhow::Result<DeploymentInfo> {
        Ok(DeploymentInfo {
            id: self.id,
            project_id: self.project_id,
            status: DeploymentStatus::from_str(&self.status).map_err(anyhow::Error::msg)?,
            log_path: self.log_path,
            trigger: self.trigger,
            commit_sha: self.commit_sha,
            queued_at: self.queued_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
            error_message: self.error_message,
            rollback_of: self.rollback_of,
            rollback_available: self.rollback_available,
            image_override: self.image_override,
        })
    }
}

#[derive(sqlx::FromRow)]
struct DomainRecord {
    id: Uuid,
    project_id: Uuid,
    domain: String,
    service_name: String,
    container_port: i32,
    host_port: i32,
    https: bool,
    created_at: DateTime<Utc>,
}

impl DomainRecord {
    fn into_domain(self) -> anyhow::Result<ComposeDomain> {
        Ok(ComposeDomain {
            id: self.id,
            project_id: self.project_id,
            domain: self.domain,
            service_name: self.service_name,
            container_port: u16::try_from(self.container_port)?,
            host_port: u16::try_from(self.host_port)?,
            https: self.https,
            options: Default::default(),
            created_at: self.created_at,
        })
    }
}

/// A queued deployment claimed by a worker (now `running`).
pub struct ClaimedDeployment {
    pub id: Uuid,
    pub project_id: Uuid,
    pub pull_images: bool,
    /// Set for a rollback: the deployment whose release it starts again.
    pub rollback_of: Option<Uuid>,
}

/// Where a new service runs and what it reserves there. The default is
/// this host with no limit, as before pools and units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allocation {
    pub server_id: Uuid,
    /// Memory limit in MiB, a whole number of resource units.
    pub memory_mb: Option<u32>,
    pub cpu_millis: Option<u32>,
}

impl Default for Allocation {
    fn default() -> Self {
        Self {
            server_id: super::servers::LOCAL_SERVER_ID,
            memory_mb: None,
            cpu_millis: None,
        }
    }
}

/// A service on this host with no reservation (tests).
#[cfg(test)]
pub async fn create(
    pool: &PgPool,
    id: Uuid,
    name: &str,
    slug: &str,
    owner_user_id: Uuid,
    environment_id: Option<Uuid>,
    source: &ComposeSource,
) -> anyhow::Result<ComposeProject> {
    create_allocated(
        pool,
        id,
        name,
        slug,
        owner_user_id,
        environment_id,
        source,
        &Allocation::default(),
    )
    .await
}

/// Creates the service on its server with its reservation in one insert, so
/// the quota, pool and capacity rules (migration 0026) judge the row as it
/// will be.
#[allow(clippy::too_many_arguments)]
pub async fn create_allocated(
    pool: &PgPool,
    id: Uuid,
    name: &str,
    slug: &str,
    owner_user_id: Uuid,
    environment_id: Option<Uuid>,
    source: &ComposeSource,
    allocation: &Allocation,
) -> anyhow::Result<ComposeProject> {
    let environment_id = match environment_id {
        Some(id) => id,
        None => super::projects::default_environment(pool, owner_user_id).await?,
    };
    let mut tx = pool.begin().await?;
    let project = create_in(
        &mut tx,
        id,
        name,
        slug,
        owner_user_id,
        environment_id,
        source,
        allocation,
    )
    .await?;
    tx.commit().await?;
    Ok(project)
}

#[allow(clippy::too_many_arguments)]
pub async fn create_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    name: &str,
    slug: &str,
    owner_user_id: Uuid,
    environment_id: Uuid,
    source: &ComposeSource,
    allocation: &Allocation,
) -> anyhow::Result<ComposeProject> {
    let source = serde_json::to_value(source)?;
    let memory_mb = allocation.memory_mb.map(i32::try_from).transpose()?;
    let cpu_millis = allocation.cpu_millis.map(i32::try_from).transpose()?;
    // A service created by the panel starts layered: the panel holds its
    // own variables from the first write on.
    let record: ProjectRecord = sqlx::query_as(
        "INSERT INTO compose_projects
               (id, name, slug, owner_user_id, environment_id, env_layered, source,
                server_id, memory_mb, cpu_millis)
           VALUES ($1, $2, $3, $4, $5, TRUE, $6, $7, $8, $9)
           RETURNING id, name, slug, owner_user_id, environment_id, env_layered, server_id, source,
                     description, tags, template_id, memory_mb, cpu_millis, status, created_at, updated_at",
    )
    .bind(id)
    .bind(name)
    .bind(slug)
    .bind(owner_user_id)
    .bind(environment_id)
    .bind(source)
    .bind(allocation.server_id)
    .bind(memory_mb)
    .bind(cpu_millis)
    .fetch_one(&mut **tx)
    .await?;
    record.into_project()
}

pub async fn find_by_id(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<ComposeProject>> {
    let record = sqlx::query_as!(
        ProjectRecord,
        "SELECT id, name, slug, owner_user_id, environment_id, env_layered, server_id, source, description, tags, template_id, memory_mb, cpu_millis, status, created_at, updated_at FROM compose_projects WHERE id = $1",
        id,
    )
    .fetch_optional(pool)
    .await?;
    record.map(ProjectRecord::into_project).transpose()
}

pub async fn list_all(pool: &PgPool) -> anyhow::Result<Vec<ComposeProject>> {
    let records = sqlx::query_as!(
        ProjectRecord,
        "SELECT id, name, slug, owner_user_id, environment_id, env_layered, server_id, source, description, tags, template_id, memory_mb, cpu_millis, status, created_at, updated_at FROM compose_projects ORDER BY created_at DESC",
    )
    .fetch_all(pool)
    .await?;
    records
        .into_iter()
        .map(ProjectRecord::into_project)
        .collect()
}

/// The services of one environment, by name: previews and services being
/// deleted left out (previews follow their parent's pull request, not the
/// environment).
pub async fn list_in_environment(
    pool: &PgPool,
    environment_id: Uuid,
) -> anyhow::Result<Vec<ComposeProject>> {
    let records: Vec<ProjectRecord> = sqlx::query_as(
        "SELECT id, name, slug, owner_user_id, environment_id, env_layered, server_id, source,
                description, tags, template_id, memory_mb, cpu_millis, status, created_at, updated_at
         FROM compose_projects c
         WHERE environment_id = $1 AND NOT deleting
           AND NOT EXISTS (SELECT 1 FROM preview_deployments p WHERE p.preview_project_id = c.id)
         ORDER BY name, slug",
    )
    .bind(environment_id)
    .fetch_all(pool)
    .await?;
    records
        .into_iter()
        .map(ProjectRecord::into_project)
        .collect()
}

/// Sets (`Some`) or clears the service's vertical-scaling limits; they
/// apply on its next deployment.
pub async fn set_resource_limits(
    pool: &PgPool,
    id: Uuid,
    limits: Option<ResourceLimits>,
) -> anyhow::Result<()> {
    let (memory_mb, cpu_millis) = match limits {
        Some(l) => (
            Some(i32::try_from(l.memory_mb)?),
            Some(i32::try_from(l.cpu_millis)?),
        ),
        None => (None, None),
    };
    sqlx::query(
        "UPDATE compose_projects SET memory_mb = $2, cpu_millis = $3, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(memory_mb)
    .bind(cpu_millis)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_status(pool: &PgPool, id: Uuid, status: DeploymentStatus) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE compose_projects SET status = $1, updated_at = now() WHERE id = $2",
        status.to_string(),
        id
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete(pool: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query!("DELETE FROM compose_projects WHERE id = $1", id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Queues a deployment job. The row is the job: it survives restarts.
pub async fn enqueue_deployment(
    pool: &PgPool,
    id: Uuid,
    project_id: Uuid,
    log_path: &str,
    pull_images: bool,
    trigger: &str,
    rollback_of: Option<Uuid>,
) -> anyhow::Result<DeploymentInfo> {
    let mut tx = pool.begin().await?;
    let info = enqueue_deployment_in(
        &mut tx,
        id,
        project_id,
        log_path,
        pull_images,
        trigger,
        rollback_of,
    )
    .await?;
    tx.commit().await?;
    Ok(info)
}

/// [`enqueue_deployment`] inside the caller's transaction, so the job
/// commits (or not) together with the state change that justified it.
pub async fn enqueue_deployment_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    project_id: Uuid,
    log_path: &str,
    pull_images: bool,
    trigger: &str,
    rollback_of: Option<Uuid>,
) -> anyhow::Result<DeploymentInfo> {
    let record = sqlx::query_as!(
        DeploymentRecord,
        r#"INSERT INTO compose_deployments
               (id, project_id, status, log_path, pull_images, trigger, rollback_of)
           VALUES ($1, $2, 'queued', $3, $4, $5, $6)
           RETURNING id, project_id, status, log_path, trigger, commit_sha, queued_at,
                     started_at, finished_at, error_message, rollback_of,
                     (status = 'succeeded' AND snapshot IS NOT NULL AND release_retained) AS "rollback_available!",
                  image_override"#,
        id,
        project_id,
        log_path,
        pull_images,
        trigger,
        rollback_of,
    )
    .fetch_one(&mut **tx)
    .await?;
    // Only an idle project shows "queued"; a running one keeps its status.
    sqlx::query!(
        "UPDATE compose_projects SET status = 'queued', updated_at = now() WHERE id = $1 AND status <> 'running'",
        project_id
    )
    .execute(&mut **tx)
    .await?;
    record.into_info()
}

/// Queues a deployment requested with a deploy token: `trigger = 'token'`,
/// the token that asked, and (image applications only) the image to deploy
/// this once. Images are pulled, since a CI deploy exists to get what it
/// just pushed. The job and its token columns commit together.
pub async fn enqueue_token_deployment(
    pool: &PgPool,
    id: Uuid,
    project_id: Uuid,
    log_path: &str,
    deploy_token_id: Uuid,
    image_override: Option<&str>,
) -> anyhow::Result<DeploymentInfo> {
    let mut tx = pool.begin().await?;
    let info =
        enqueue_deployment_in(&mut tx, id, project_id, log_path, true, "token", None).await?;
    sqlx::query(
        "UPDATE compose_deployments SET deploy_token_id = $1, image_override = $2 WHERE id = $3",
    )
    .bind(deploy_token_id)
    .bind(image_override)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(info)
}

/// Deployments of the service waiting in the queue.
pub async fn queued_count(pool: &PgPool, project_id: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM compose_deployments WHERE project_id = $1 AND status = 'queued'",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await
}

/// The image a deployment was queued with instead of the service's own
/// (a deploy token request for an image application).
pub async fn deployment_image_override(
    pool: &PgPool,
    deployment_id: Uuid,
) -> sqlx::Result<Option<String>> {
    let image: Option<Option<String>> =
        sqlx::query_scalar("SELECT image_override FROM compose_deployments WHERE id = $1")
            .bind(deployment_id)
            .fetch_optional(pool)
            .await?;
    Ok(image.flatten())
}

/// Replaces the description and, when given, the tags (already validated
/// by the caller). `false` if the service does not exist.
pub async fn update_details(
    pool: &PgPool,
    id: Uuid,
    description: Option<&str>,
    tags: Option<&[String]>,
) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "UPDATE compose_projects
         SET description = COALESCE($2, description), tags = COALESCE($3, tags), updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .bind(description)
    .bind(tags)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Lock shared by the claim query and preview teardown (see
/// [`claim_next_deployment`]).
pub async fn lock_deploy_claims(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> sqlx::Result<()> {
    sqlx::query!("SELECT pg_advisory_xact_lock(hashtext('scontrol.compose_deploy_claim'))")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Claims the oldest queued deployment whose project has nothing running,
/// so deployments of one project run strictly in order while different
/// projects run in parallel. Claims are serialised with a transaction-scoped
/// advisory lock, which keeps the "nothing running" check race-free even
/// with several workers (or several panel-api processes). A preview that is
/// being removed is never claimed; preview teardown takes the same lock, so
/// it either sees a claimed deployment as running or claims none. Nothing
/// is claimed on a server while a Docker cleanup runs there; starting a
/// cleanup takes the same lock (`db::observability::start_run`).
pub async fn claim_next_deployment(pool: &PgPool) -> sqlx::Result<Option<ClaimedDeployment>> {
    claim_next_deployment_of(pool, None).await
}

/// [`claim_next_deployment`], optionally limited to one project (tests).
pub async fn claim_next_deployment_of(
    pool: &PgPool,
    only_project: Option<Uuid>,
) -> sqlx::Result<Option<ClaimedDeployment>> {
    let mut tx = pool.begin().await?;
    lock_deploy_claims(&mut tx).await?;
    let claimed = sqlx::query!(
        r#"UPDATE compose_deployments
           SET status = 'running', started_at = now()
           WHERE id = (
               SELECT d.id FROM compose_deployments d
               WHERE d.status = 'queued'
                 AND ($1::uuid IS NULL OR d.project_id = $1)
                 AND NOT EXISTS (
                     SELECT 1 FROM compose_deployments r
                     WHERE r.project_id = d.project_id AND r.status = 'running'
                 )
                 AND NOT EXISTS (
                     SELECT 1 FROM preview_deployments p
                     WHERE p.preview_project_id = d.project_id AND p.status = 'closing'
                 )
                 AND NOT EXISTS (
                     SELECT 1 FROM compose_projects cp
                     JOIN docker_cleanup_runs c ON c.server_id = cp.server_id
                     WHERE cp.id = d.project_id AND c.status = 'running'
                       AND c.started_at > now() - $2::int * interval '1 second'
                 )
               ORDER BY d.queued_at
               LIMIT 1
               FOR UPDATE SKIP LOCKED
           )
           RETURNING id, project_id, pull_images, rollback_of"#,
        only_project,
        super::observability::CLEANUP_STALE_SECS,
    )
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(row) = &claimed {
        sqlx::query!(
            "UPDATE compose_projects SET status = 'running', updated_at = now() WHERE id = $1",
            row.project_id
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(claimed.map(|row| ClaimedDeployment {
        id: row.id,
        project_id: row.project_id,
        pull_images: row.pull_images,
        rollback_of: row.rollback_of,
    }))
}

/// Stores the snapshot of a deployment's release (if it recorded one) and
/// mirrors which releases the agent still keeps, in one transaction.
pub async fn record_releases(
    pool: &PgPool,
    project_id: Uuid,
    deployment_id: Uuid,
    snapshot: Option<&DeploymentSnapshot>,
    retained: &[Uuid],
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    if let Some(snapshot) = snapshot {
        sqlx::query!(
            "UPDATE compose_deployments SET snapshot = $1 WHERE id = $2 AND project_id = $3",
            serde_json::to_value(snapshot)?,
            deployment_id,
            project_id,
        )
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query!(
        r#"UPDATE compose_deployments SET release_retained = (id = ANY($2))
           WHERE project_id = $1 AND (release_retained OR id = ANY($2))"#,
        project_id,
        retained,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// What a rollback needs from its target deployment.
pub struct ReleaseRecord {
    pub status: DeploymentStatus,
    pub commit_sha: Option<String>,
    pub snapshot: Option<DeploymentSnapshot>,
    pub retained: bool,
}

pub async fn find_release(
    pool: &PgPool,
    project_id: Uuid,
    deployment_id: Uuid,
) -> anyhow::Result<Option<ReleaseRecord>> {
    let row = sqlx::query!(
        r#"SELECT status, commit_sha, snapshot, release_retained
           FROM compose_deployments WHERE id = $1 AND project_id = $2"#,
        deployment_id,
        project_id,
    )
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        Ok(ReleaseRecord {
            status: DeploymentStatus::from_str(&row.status).map_err(anyhow::Error::msg)?,
            commit_sha: row.commit_sha,
            snapshot: row.snapshot.map(serde_json::from_value).transpose()?,
            retained: row.release_retained,
        })
    })
    .transpose()
}

/// Records a deployment's result and mirrors it onto the project, unless
/// more deployments of the project are already queued behind it.
pub async fn finish_deployment(
    pool: &PgPool,
    id: Uuid,
    status: DeploymentStatus,
    error_message: Option<&str>,
    commit_sha: Option<&str>,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    let project_id = sqlx::query_scalar!(
        r#"UPDATE compose_deployments
           SET status = $1, finished_at = now(), error_message = $2, commit_sha = $3
           WHERE id = $4
           RETURNING project_id"#,
        status.to_string(),
        error_message,
        commit_sha,
        id,
    )
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query!(
        r#"UPDATE compose_projects
           SET status = CASE WHEN EXISTS (
                   SELECT 1 FROM compose_deployments WHERE project_id = $2 AND status = 'queued'
               ) THEN 'queued' ELSE $1 END,
               updated_at = now()
           WHERE id = $2"#,
        status.to_string(),
        project_id,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Cancels a deployment that has not started. Returns false if it is no
/// longer queued (already running or finished).
pub async fn cancel_queued_deployment(
    pool: &PgPool,
    project_id: Uuid,
    id: Uuid,
) -> sqlx::Result<bool> {
    let updated = sqlx::query!(
        r#"UPDATE compose_deployments
           SET status = 'cancelled', finished_at = now()
           WHERE id = $1 AND project_id = $2 AND status = 'queued'"#,
        id,
        project_id,
    )
    .execute(pool)
    .await?
    .rows_affected();
    if updated == 1 {
        sqlx::query!(
            r#"UPDATE compose_projects SET status = 'cancelled', updated_at = now()
               WHERE id = $1 AND status = 'queued' AND NOT EXISTS (
                   SELECT 1 FROM compose_deployments WHERE project_id = $1 AND status = 'queued'
               )"#,
            project_id,
        )
        .execute(pool)
        .await?;
    }
    Ok(updated == 1)
}

/// At startup, a `running` row means the previous panel-api process died
/// mid-deployment and nobody will record its result: mark it failed. Queued
/// rows stay queued and are picked up again.
pub async fn fail_interrupted_deployments(pool: &PgPool) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    let failed = sqlx::query!(
        r#"UPDATE compose_deployments
           SET status = 'failed', finished_at = now(),
               error_message = 'interrupted: panel-api restarted during the deployment'
           WHERE status = 'running'"#
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query!(
        r#"UPDATE compose_projects p
           SET status = CASE WHEN EXISTS (
                   SELECT 1 FROM compose_deployments d WHERE d.project_id = p.id AND d.status = 'queued'
               ) THEN 'queued' ELSE 'failed' END,
               updated_at = now()
           WHERE p.status = 'running'"#
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(failed)
}

pub async fn find_deployment(
    pool: &PgPool,
    project_id: Uuid,
    id: Uuid,
) -> anyhow::Result<Option<DeploymentInfo>> {
    let record = sqlx::query_as!(
        DeploymentRecord,
        r#"SELECT id, project_id, status, log_path, trigger, commit_sha, queued_at, started_at,
                  finished_at, error_message, rollback_of,
                  (status = 'succeeded' AND snapshot IS NOT NULL AND release_retained) AS "rollback_available!",
                  image_override
           FROM compose_deployments WHERE id = $1 AND project_id = $2"#,
        id,
        project_id,
    )
    .fetch_optional(pool)
    .await?;
    record.map(DeploymentRecord::into_info).transpose()
}

pub async fn list_deployments(
    pool: &PgPool,
    project_id: Uuid,
) -> anyhow::Result<Vec<DeploymentInfo>> {
    let records = sqlx::query_as!(
        DeploymentRecord,
        r#"SELECT id, project_id, status, log_path, trigger, commit_sha, queued_at, started_at,
                  finished_at, error_message, rollback_of,
                  (status = 'succeeded' AND snapshot IS NOT NULL AND release_retained) AS "rollback_available!",
                  image_override
           FROM compose_deployments WHERE project_id = $1
           ORDER BY queued_at DESC LIMIT 100"#,
        project_id,
    )
    .fetch_all(pool)
    .await?;
    records
        .into_iter()
        .map(DeploymentRecord::into_info)
        .collect()
}

pub async fn list_domains(pool: &PgPool, project_id: Uuid) -> anyhow::Result<Vec<ComposeDomain>> {
    let records = sqlx::query_as!(
        DomainRecord,
        r#"SELECT id, project_id, domain, service_name, container_port, host_port, https, created_at
           FROM compose_project_domains WHERE project_id = $1 ORDER BY created_at"#,
        project_id,
    )
    .fetch_all(pool)
    .await?;
    let mut domains: Vec<ComposeDomain> = records
        .into_iter()
        .map(DomainRecord::into_domain)
        .collect::<anyhow::Result<_>>()?;
    let options = domain_options_of_project(pool, project_id).await?;
    for domain in &mut domains {
        if let Some(found) = options.get(&domain.id) {
            domain.options = found.clone();
        }
    }
    Ok(domains)
}

/// Vhost options of every domain of a project, by domain id.
pub async fn domain_options_of_project(
    pool: &PgPool,
    project_id: Uuid,
) -> anyhow::Result<std::collections::HashMap<Uuid, panel_core::vhost::VhostOptions>> {
    let rows: Vec<(Uuid, sqlx::types::Json<panel_core::vhost::VhostOptions>)> = sqlx::query_as(
        "SELECT o.domain_id, o.options
         FROM compose_domain_options o
         JOIN compose_project_domains d ON d.id = o.domain_id
         WHERE d.project_id = $1",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id, o)| (id, o.0)).collect())
}

/// Compare-and-set options under the domain row lock. A stale Keep request
/// must not select a revoked secret revision. False means deleted or changed.
pub async fn set_domain_options(
    pool: &PgPool,
    project_id: Uuid,
    domain_id: Uuid,
    previous: &panel_core::vhost::VhostOptions,
    options: &panel_core::vhost::VhostOptions,
) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    let domain: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM compose_project_domains WHERE id = $1 AND project_id = $2 FOR UPDATE",
    )
    .bind(domain_id)
    .bind(project_id)
    .fetch_optional(&mut *tx)
    .await?;
    if domain.is_none() {
        return Ok(false);
    }
    let current: Option<sqlx::types::Json<panel_core::vhost::VhostOptions>> =
        sqlx::query_scalar("SELECT options FROM compose_domain_options WHERE domain_id = $1")
            .bind(domain_id)
            .fetch_optional(&mut *tx)
            .await?;
    if current.map(|v| v.0).unwrap_or_default() != *previous {
        return Ok(false);
    }
    let result = sqlx::query(
        "INSERT INTO compose_domain_options (domain_id, options)
         SELECT id, $3 FROM compose_project_domains WHERE id = $1 AND project_id = $2
         ON CONFLICT (domain_id) DO UPDATE SET options = EXCLUDED.options",
    )
    .bind(domain_id)
    .bind(project_id)
    .bind(sqlx::types::Json(options))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

/// True if a site or any Compose project already serves `domain`.
pub async fn domain_in_use(pool: &PgPool, domain: &str) -> sqlx::Result<bool> {
    let in_use = sqlx::query_scalar!(
        r#"SELECT (EXISTS (SELECT 1 FROM sites WHERE domain = $1)
               OR EXISTS (SELECT 1 FROM compose_project_domains WHERE domain = $1)) AS "in_use!""#,
        domain,
    )
    .fetch_one(pool)
    .await?;
    Ok(in_use)
}

/// Adds a binding with the lowest free loopback host port in 40000..=49999.
/// Returns `None` when the port range is exhausted.
pub async fn create_domain(
    pool: &PgPool,
    project_id: Uuid,
    domain: &str,
    service_name: &str,
    container_port: u16,
    https: bool,
) -> anyhow::Result<Option<ComposeDomain>> {
    let record = sqlx::query_as!(
        DomainRecord,
        r#"INSERT INTO compose_project_domains
               (id, project_id, domain, service_name, container_port, https, host_port)
           SELECT $1, $2, $3, $4, $5, $6, port
           FROM generate_series(40000, 49999) AS port
           WHERE NOT EXISTS (SELECT 1 FROM compose_project_domains WHERE host_port = port)
           ORDER BY port
           LIMIT 1
           RETURNING id, project_id, domain, service_name, container_port, host_port, https,
                     created_at"#,
        Uuid::new_v4(),
        project_id,
        domain,
        service_name,
        i32::from(container_port),
        https,
    )
    .fetch_optional(pool)
    .await?;
    record.map(DomainRecord::into_domain).transpose()
}

pub async fn delete_domain(pool: &PgPool, project_id: Uuid, id: Uuid) -> sqlx::Result<bool> {
    let deleted = sqlx::query!(
        "DELETE FROM compose_project_domains WHERE id = $1 AND project_id = $2",
        id,
        project_id,
    )
    .execute(pool)
    .await?
    .rows_affected();
    Ok(deleted == 1)
}

/// The project's webhook nonce, or `None` when its webhook is disabled.
pub async fn webhook_nonce(pool: &PgPool, project_id: Uuid) -> sqlx::Result<Option<String>> {
    let nonce = sqlx::query_scalar!(
        "SELECT webhook_nonce FROM compose_projects WHERE id = $1",
        project_id
    )
    .fetch_optional(pool)
    .await?;
    Ok(nonce.flatten())
}

/// Sets (enable/rotate) or clears (disable) the webhook nonce.
pub async fn set_webhook_nonce(
    pool: &PgPool,
    project_id: Uuid,
    nonce: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE compose_projects SET webhook_nonce = $1, updated_at = now() WHERE id = $2",
        nonce,
        project_id
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn webhook_watch_paths(pool: &PgPool, project_id: Uuid) -> sqlx::Result<Vec<String>> {
    let paths = sqlx::query_scalar!(
        "SELECT webhook_watch_paths FROM compose_projects WHERE id = $1",
        project_id
    )
    .fetch_optional(pool)
    .await?;
    Ok(paths.unwrap_or_default())
}

pub async fn set_webhook_watch_paths(
    pool: &PgPool,
    project_id: Uuid,
    paths: &[String],
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE compose_projects SET webhook_watch_paths = $1, updated_at = now() WHERE id = $2",
        paths,
        project_id
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// The oldest deployment of the project that has not started yet.
pub async fn find_queued_deployment(
    pool: &PgPool,
    project_id: Uuid,
) -> anyhow::Result<Option<DeploymentInfo>> {
    let record = sqlx::query_as!(
        DeploymentRecord,
        r#"SELECT id, project_id, status, log_path, trigger, commit_sha, queued_at, started_at,
                  finished_at, error_message, rollback_of,
                  (status = 'succeeded' AND snapshot IS NOT NULL AND release_retained) AS "rollback_available!",
                  image_override
           FROM compose_deployments
           WHERE project_id = $1 AND status = 'queued'
           ORDER BY queued_at LIMIT 1"#,
        project_id,
    )
    .fetch_optional(pool)
    .await?;
    record.map(DeploymentRecord::into_info).transpose()
}

/// [`find_queued_deployment`] inside the caller's transaction.
pub async fn find_queued_deployment_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    project_id: Uuid,
) -> anyhow::Result<Option<DeploymentInfo>> {
    let record = sqlx::query_as!(
        DeploymentRecord,
        r#"SELECT id, project_id, status, log_path, trigger, commit_sha, queued_at, started_at,
                  finished_at, error_message, rollback_of,
                  (status = 'succeeded' AND snapshot IS NOT NULL AND release_retained) AS "rollback_available!",
                  image_override
           FROM compose_deployments
           WHERE project_id = $1 AND status = 'queued'
           ORDER BY queued_at LIMIT 1"#,
        project_id,
    )
    .fetch_optional(&mut **tx)
    .await?;
    record.map(DeploymentRecord::into_info).transpose()
}

/// Non-secret Git access state: the deploy key's public half, the host a
/// write-only HTTPS token was saved for, and the linked GitHub App
/// installation.
#[derive(Default)]
pub struct GitAccessRecord {
    pub deploy_public_key: Option<String>,
    pub git_token_host: Option<String>,
    pub github_app_id: Option<Uuid>,
    pub github_installation_id: Option<i64>,
}

pub async fn git_access(pool: &PgPool, project_id: Uuid) -> sqlx::Result<GitAccessRecord> {
    let record = sqlx::query_as!(
        GitAccessRecord,
        "SELECT deploy_public_key, git_token_host, github_app_id, github_installation_id
         FROM compose_projects WHERE id = $1",
        project_id
    )
    .fetch_optional(pool)
    .await?;
    Ok(record.unwrap_or_default())
}

/// Links (`Some((app, installation))`) or unlinks a GitHub App installation.
pub async fn set_github_app(
    pool: &PgPool,
    project_id: Uuid,
    link: Option<(Uuid, i64)>,
) -> sqlx::Result<()> {
    let (app, installation) = link.unzip();
    sqlx::query!(
        "UPDATE compose_projects SET github_app_id = $1, github_installation_id = $2, updated_at = now()
         WHERE id = $3",
        app,
        installation,
        project_id
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_deploy_public_key(
    pool: &PgPool,
    project_id: Uuid,
    public_key: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE compose_projects SET deploy_public_key = $1, updated_at = now() WHERE id = $2",
        public_key,
        project_id
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_git_token_host(
    pool: &PgPool,
    project_id: Uuid,
    host: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE compose_projects SET git_token_host = $1, updated_at = now() WHERE id = $2",
        host,
        project_id
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether the service joins its environment's shared database network
/// (runtime query: the column is read and written only here).
pub async fn joins_shared_network(pool: &PgPool, id: Uuid) -> sqlx::Result<bool> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT join_shared_network FROM compose_projects WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .unwrap_or(false))
}

pub async fn set_joins_shared_network(pool: &PgPool, id: Uuid, join: bool) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE compose_projects SET join_shared_network = $2, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(join)
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}
