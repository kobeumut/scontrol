//! Deploy token rows. Only the lookup prefix and an Argon2id hash of the
//! secret are stored (see `auth::deploy_tokens`).

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

/// Most unrevoked tokens one service can have at a time.
pub const MAX_ACTIVE_PER_SERVICE: i64 = 20;

/// A deploy token as the API shows it: never the secret or its hash.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct DeployToken {
    pub id: Uuid,
    pub compose_project_id: Uuid,
    pub name: String,
    /// The public part of the token (`scd_<prefix>_…`), to recognise it.
    pub prefix: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// What authenticating a presented token needs.
#[derive(sqlx::FromRow)]
pub struct ActiveToken {
    pub id: Uuid,
    pub compose_project_id: Uuid,
    pub secret_hash: String,
    pub prefix: String,
}

const COLUMNS: &str =
    "id, compose_project_id, name, prefix, expires_at, last_used_at, revoked_at, created_at";

#[allow(clippy::too_many_arguments)]
pub async fn insert(
    pool: &PgPool,
    id: Uuid,
    compose_project_id: Uuid,
    name: &str,
    prefix: &str,
    secret_hash: &str,
    created_by: Uuid,
    expires_at: Option<DateTime<Utc>>,
) -> sqlx::Result<DeployToken> {
    sqlx::query_as(&format!(
        "INSERT INTO deploy_tokens
             (id, compose_project_id, name, prefix, secret_hash, created_by, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         RETURNING {COLUMNS}"
    ))
    .bind(id)
    .bind(compose_project_id)
    .bind(name)
    .bind(prefix)
    .bind(secret_hash)
    .bind(created_by)
    .bind(expires_at)
    .fetch_one(pool)
    .await
}

/// The service's tokens, newest first (revoked ones included, so the list
/// shows what was used and when it was cut off).
pub async fn list(pool: &PgPool, compose_project_id: Uuid) -> sqlx::Result<Vec<DeployToken>> {
    sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM deploy_tokens
         WHERE compose_project_id = $1 ORDER BY created_at DESC LIMIT 200"
    ))
    .bind(compose_project_id)
    .fetch_all(pool)
    .await
}

/// A token of this service; another service's token id is "not found".
pub async fn find(
    pool: &PgPool,
    compose_project_id: Uuid,
    id: Uuid,
) -> sqlx::Result<Option<DeployToken>> {
    sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM deploy_tokens WHERE id = $1 AND compose_project_id = $2"
    ))
    .bind(id)
    .bind(compose_project_id)
    .fetch_optional(pool)
    .await
}

/// Unrevoked, unexpired tokens of the service.
pub async fn count_active(pool: &PgPool, compose_project_id: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM deploy_tokens
         WHERE compose_project_id = $1 AND revoked_at IS NULL
           AND (expires_at IS NULL OR expires_at > now())",
    )
    .bind(compose_project_id)
    .fetch_one(pool)
    .await
}

/// A token that is neither revoked nor expired, by its prefix.
pub async fn find_active(pool: &PgPool, prefix: &str) -> sqlx::Result<Option<ActiveToken>> {
    sqlx::query_as(
        "SELECT id, compose_project_id, secret_hash, prefix FROM deploy_tokens
         WHERE prefix = $1 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now())",
    )
    .bind(prefix)
    .fetch_optional(pool)
    .await
}

/// Records use at most once a minute, so a busy CI does not write per call.
pub async fn touch(pool: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE deploy_tokens SET last_used_at = now()
         WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < now() - interval '1 minute')",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Revokes a token of this service at once; `false` if it was already revoked.
pub async fn revoke(pool: &PgPool, compose_project_id: Uuid, id: Uuid) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "UPDATE deploy_tokens SET revoked_at = now()
         WHERE id = $1 AND compose_project_id = $2 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(compose_project_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}
