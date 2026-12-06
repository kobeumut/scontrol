//! Server pools (Jelastic regions / hardware node groups): which servers an
//! admin groups together, which resellers may use a pool and at what
//! wholesale price. Runtime `sqlx::query*`.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct PoolServer {
    pub id: Uuid,
    pub pool_id: Option<Uuid>,
    pub name: String,
    pub status: String,
    pub draining: bool,
    pub docker: bool,
    /// Units (128 MiB) the server may reserve in total; `null` = not bounded.
    pub capacity_units: Option<i64>,
    pub reserved_units: i64,
    /// Units still free; `null` = not bounded.
    pub free_units: Option<i64>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct PoolReseller {
    pub pool_id: Uuid,
    pub reseller_id: Uuid,
    pub username: String,
    /// Wholesale price: millionths of a currency unit per unit per hour.
    pub unit_price_micros: i64,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct Pool {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub servers: Vec<PoolServer>,
    pub resellers: Vec<PoolReseller>,
    pub created_at: DateTime<Utc>,
}

/// A server as an account that may place services on it sees it: whether
/// it can take something, not how much everyone else has reserved there.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct AvailableServer {
    pub id: Uuid,
    pub name: String,
    pub status: String,
    pub draining: bool,
    pub docker: bool,
    /// Units (128 MiB) still free; `null` = not bounded.
    pub free_units: Option<i64>,
}

impl From<&PoolServer> for AvailableServer {
    fn from(server: &PoolServer) -> Self {
        Self {
            id: server.id,
            name: server.name.clone(),
            status: server.status.clone(),
            draining: server.draining,
            docker: server.docker,
            free_units: server.free_units,
        }
    }
}

/// A pool as an account that may place services in it sees it.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct AvailablePool {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    /// What the caller pays per unit per hour here, in micros: a customer's
    /// plan price, a reseller's wholesale price.
    pub unit_price_micros: i64,
    pub servers: Vec<AvailableServer>,
}

const SERVER_SELECT: &str = "SELECT s.id, s.pool_id, s.name, s.status, s.draining, s.docker,
        (s.capacity_memory_mb::BIGINT * s.overcommit_percent / 100 / 128) AS capacity_units,
        (SELECT COALESCE(SUM(c.memory_mb), 0)::BIGINT / 128 FROM compose_projects c
          WHERE c.server_id = s.id) AS reserved_units,
        -- NULL (not bounded) must stay NULL: GREATEST would skip it and say 0.
        CASE WHEN s.capacity_memory_mb IS NOT NULL THEN
            GREATEST(0, (s.capacity_memory_mb::BIGINT * s.overcommit_percent / 100
                - (SELECT COALESCE(SUM(c.memory_mb), 0)::BIGINT FROM compose_projects c
                    WHERE c.server_id = s.id)) / 128)
        END AS free_units
     FROM servers s";

pub async fn servers_in(pool: &PgPool, pool_ids: &[Uuid]) -> sqlx::Result<Vec<PoolServer>> {
    sqlx::query_as(&format!(
        "{SERVER_SELECT} WHERE s.pool_id = ANY($1) ORDER BY s.name"
    ))
    .bind(pool_ids)
    .fetch_all(pool)
    .await
}

async fn assemble(
    pool: &PgPool,
    rows: Vec<(Uuid, String, String, DateTime<Utc>)>,
) -> sqlx::Result<Vec<Pool>> {
    let ids: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
    let servers = servers_in(pool, &ids).await?;
    let resellers: Vec<PoolReseller> = sqlx::query_as(
        "SELECT pr.pool_id, pr.reseller_id, u.username, pr.unit_price_micros
         FROM pool_resellers pr JOIN users u ON u.id = pr.reseller_id
         WHERE pr.pool_id = ANY($1) AND pr.closed_at IS NULL ORDER BY u.username",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, description, created_at)| Pool {
            servers: servers
                .iter()
                .filter(|s| s.pool_id == Some(id))
                .cloned()
                .collect(),
            resellers: resellers
                .iter()
                .filter(|r| r.pool_id == id)
                .cloned()
                .collect(),
            id,
            name,
            description,
            created_at,
        })
        .collect())
}

pub async fn list(pool: &PgPool) -> sqlx::Result<Vec<Pool>> {
    let rows =
        sqlx::query_as("SELECT id, name, description, created_at FROM server_pools ORDER BY name")
            .fetch_all(pool)
            .await?;
    assemble(pool, rows).await
}

pub async fn find(pool: &PgPool, id: Uuid) -> sqlx::Result<Option<Pool>> {
    let rows =
        sqlx::query_as("SELECT id, name, description, created_at FROM server_pools WHERE id = $1")
            .bind(id)
            .fetch_all(pool)
            .await?;
    Ok(assemble(pool, rows).await?.pop())
}

pub async fn insert(pool: &PgPool, name: &str, description: &str) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO server_pools (id, name, description) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(name)
    .bind(description)
    .fetch_one(pool)
    .await
}

pub async fn update(pool: &PgPool, id: Uuid, name: &str, description: &str) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "UPDATE server_pools SET name = $2, description = $3, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(name)
    .bind(description)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Reservations of reseller tenants still billed through the pool. While
/// there are any, deleting the pool would delete their wholesale price.
pub async fn billed_reservations(pool: &PgPool, id: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM service_allocations a
         WHERE a.pool_id = $1 AND a.ended_at IS NULL
           AND user_tenant(a.owner_user_id) IS NOT NULL",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

pub async fn delete(pool: &PgPool, id: Uuid) -> sqlx::Result<bool> {
    let result = sqlx::query("DELETE FROM server_pools WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() == 1)
}

/// Makes `server_ids` exactly the pool's servers. A server that was in
/// another pool moves here. Returns false when one of them does not exist.
pub async fn set_servers(pool: &PgPool, id: Uuid, server_ids: &[Uuid]) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    let known: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM servers WHERE id = ANY($1)")
        .bind(server_ids)
        .fetch_one(&mut *tx)
        .await?;
    if known != server_ids.len() as i64 {
        return Ok(false);
    }
    sqlx::query("UPDATE servers SET pool_id = NULL WHERE pool_id = $1 AND NOT (id = ANY($2))")
        .bind(id)
        .bind(server_ids)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE servers SET pool_id = $1 WHERE id = ANY($2)")
        .bind(id)
        .bind(server_ids)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Opens the pool to a reseller, or changes its wholesale price. Returns
/// the price it replaced, if any.
pub async fn upsert_reseller(
    pool: &PgPool,
    id: Uuid,
    reseller_id: Uuid,
    unit_price_micros: i64,
) -> sqlx::Result<Option<i64>> {
    let mut tx = pool.begin().await?;
    let previous: Option<i64> = sqlx::query_scalar(
        "SELECT unit_price_micros FROM pool_resellers
         WHERE pool_id = $1 AND reseller_id = $2 AND closed_at IS NULL FOR UPDATE",
    )
    .bind(id)
    .bind(reseller_id)
    .fetch_optional(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO pool_resellers (pool_id, reseller_id, unit_price_micros) VALUES ($1, $2, $3)
         ON CONFLICT (pool_id, reseller_id) DO UPDATE
             SET unit_price_micros = EXCLUDED.unit_price_micros, closed_at = NULL",
    )
    .bind(id)
    .bind(reseller_id)
    .bind(unit_price_micros)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(previous)
}

/// Closes the pool to a reseller: also takes it out of the reseller's
/// plans. Services already placed stay where they are, and the row stays
/// (closed) so the collector keeps billing them at the last wholesale price.
pub async fn remove_reseller(pool: &PgPool, id: Uuid, reseller_id: Uuid) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query(
        "UPDATE pool_resellers SET closed_at = now()
         WHERE pool_id = $1 AND reseller_id = $2 AND closed_at IS NULL",
    )
    .bind(id)
    .bind(reseller_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM plan_pools WHERE pool_id = $1
           AND plan_id IN (SELECT id FROM plans WHERE tenant_id = $2)",
    )
    .bind(id)
    .bind(reseller_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

/// Pools a *managed* account may place services in, by the same rule as
/// the trigger `enforce_service_allocation`: the plan's pools, and for a
/// reseller's tenant only pools opened to that reseller.
pub async fn accessible_pool_ids(pool: &PgPool, account: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT sp.id
         FROM users u
         LEFT JOIN users p ON p.id = u.parent_user_id
         CROSS JOIN server_pools sp
         WHERE u.id = $1
           AND (u.plan_id IS NULL OR EXISTS (
                SELECT 1 FROM plan_pools pp WHERE pp.plan_id = u.plan_id AND pp.pool_id = sp.id))
           AND (u.account_kind <> 'reseller' OR EXISTS (
                SELECT 1 FROM pool_resellers pr
                WHERE pr.pool_id = sp.id AND pr.reseller_id = u.id AND pr.closed_at IS NULL))
           AND (u.account_kind = 'reseller' OR NOT COALESCE(p.account_kind = 'reseller', FALSE)
                OR (u.plan_id IS NOT NULL AND EXISTS (
                    SELECT 1 FROM pool_resellers pr
                    WHERE pr.pool_id = sp.id AND pr.reseller_id = p.id
                      AND pr.closed_at IS NULL)))
           AND (u.account_kind = 'reseller' OR u.plan_id IS NOT NULL)
         ORDER BY sp.name",
    )
    .bind(account)
    .fetch_all(pool)
    .await
}

/// The pools an account can place in, with their servers and the price the
/// account pays there.
pub async fn available_to(pool: &PgPool, account: Uuid) -> sqlx::Result<Vec<AvailablePool>> {
    let ids = accessible_pool_ids(pool, account).await?;
    let rows: Vec<(Uuid, String, String, i64)> = sqlx::query_as(
        "SELECT sp.id, sp.name, sp.description,
                COALESCE(CASE WHEN u.account_kind = 'reseller'
                              THEN (SELECT pr.unit_price_micros FROM pool_resellers pr
                                     WHERE pr.pool_id = sp.id AND pr.reseller_id = u.id
                                       AND pr.closed_at IS NULL)
                              ELSE (SELECT pl.unit_price_micros FROM plans pl WHERE pl.id = u.plan_id)
                         END, 0)
         FROM server_pools sp CROSS JOIN users u
         WHERE u.id = $1 AND sp.id = ANY($2) ORDER BY sp.name",
    )
    .bind(account)
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let servers = servers_in(pool, &ids).await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, description, unit_price_micros)| AvailablePool {
            servers: servers
                .iter()
                .filter(|s| s.pool_id == Some(id))
                .map(AvailableServer::from)
                .collect(),
            id,
            name,
            description,
            unit_price_micros,
        })
        .collect())
}
