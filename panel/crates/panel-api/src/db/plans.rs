//! Plans: the quota, pools and retail price a reseller (or the platform)
//! sells to its customers. Runtime `sqlx::query*`.

use super::accounts::Realm;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct Plan {
    pub id: Uuid,
    /// The reseller that sells the plan; `null` = the platform.
    pub tenant_id: Option<Uuid>,
    pub tenant_username: Option<String>,
    pub name: String,
    /// Most resource units (128 MiB each) an account may reserve.
    pub max_units: i32,
    pub max_services: i32,
    pub max_projects: i32,
    /// Retail price: millionths of a currency unit per unit per hour.
    pub unit_price_micros: i64,
    /// Fixed fee per calendar month, in minor currency units.
    pub monthly_fee_minor: i64,
    /// Pools the plan's accounts may place services in.
    pub pool_ids: Vec<Uuid>,
    /// Accounts holding the plan.
    pub accounts: i64,
}

const SELECT: &str = "SELECT pl.id, pl.tenant_id, t.username AS tenant_username, pl.name,
        pl.max_units, pl.max_services, pl.max_projects, pl.unit_price_micros, pl.monthly_fee_minor,
        ARRAY(SELECT pp.pool_id FROM plan_pools pp WHERE pp.plan_id = pl.id ORDER BY pp.pool_id)
            AS pool_ids,
        (SELECT COUNT(*) FROM users u WHERE u.plan_id = pl.id) AS accounts
     FROM plans pl LEFT JOIN users t ON t.id = pl.tenant_id
     WHERE ($1 OR pl.tenant_id IS NOT DISTINCT FROM $2)";

fn params(realm: Realm) -> (bool, Option<Uuid>) {
    match realm {
        Realm::All => (true, None),
        Realm::Tenant(tenant) => (false, tenant),
    }
}

pub async fn list(pool: &PgPool, realm: Realm) -> sqlx::Result<Vec<Plan>> {
    let (all, tenant) = params(realm);
    sqlx::query_as(&format!(
        "{SELECT} ORDER BY t.username NULLS FIRST, pl.name"
    ))
    .bind(all)
    .bind(tenant)
    .fetch_all(pool)
    .await
}

/// The plan `id` if it is inside `realm`.
pub async fn find(pool: &PgPool, realm: Realm, id: Uuid) -> sqlx::Result<Option<Plan>> {
    let (all, tenant) = params(realm);
    sqlx::query_as(&format!("{SELECT} AND pl.id = $3"))
        .bind(all)
        .bind(tenant)
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub struct PlanInput<'a> {
    pub name: &'a str,
    pub max_units: i32,
    pub max_services: i32,
    pub max_projects: i32,
    pub unit_price_micros: i64,
    pub monthly_fee_minor: i64,
    pub pool_ids: &'a [Uuid],
}

/// Pools a plan of `tenant` may name: every pool for the platform, the
/// pools opened to the reseller otherwise. Returns the ones not allowed.
pub async fn pools_not_allowed(
    pool: &PgPool,
    tenant: Option<Uuid>,
    pool_ids: &[Uuid],
) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT wanted.id FROM UNNEST($2::uuid[]) AS wanted(id)
         WHERE NOT EXISTS (
             SELECT 1 FROM server_pools sp
             WHERE sp.id = wanted.id
               AND ($1::uuid IS NULL OR EXISTS (
                    SELECT 1 FROM pool_resellers pr
                    WHERE pr.pool_id = sp.id AND pr.reseller_id = $1
                      AND pr.closed_at IS NULL)))",
    )
    .bind(tenant)
    .bind(pool_ids)
    .fetch_all(pool)
    .await
}

/// Creates (`id = None`) or replaces a plan of `tenant`. Returns `None`
/// when `id` names no plan of that tenant.
pub async fn save(
    pool: &PgPool,
    tenant: Option<Uuid>,
    id: Option<Uuid>,
    input: PlanInput<'_>,
) -> sqlx::Result<Option<Uuid>> {
    let mut tx = pool.begin().await?;
    let id: Option<Uuid> =
        match id {
            None => {
                sqlx::query_scalar(
                    "INSERT INTO plans (id, tenant_id, name, max_units, max_services, max_projects,
                                    unit_price_micros, monthly_fee_minor)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
                )
                .bind(Uuid::new_v4())
                .bind(tenant)
                .bind(input.name)
                .bind(input.max_units)
                .bind(input.max_services)
                .bind(input.max_projects)
                .bind(input.unit_price_micros)
                .bind(input.monthly_fee_minor)
                .fetch_optional(&mut *tx)
                .await?
            }
            Some(id) => sqlx::query_scalar(
                "UPDATE plans SET name = $3, max_units = $4, max_services = $5, max_projects = $6,
                        unit_price_micros = $7, monthly_fee_minor = $8, updated_at = now()
                 WHERE id = $1 AND tenant_id IS NOT DISTINCT FROM $2 RETURNING id",
            )
            .bind(id)
            .bind(tenant)
            .bind(input.name)
            .bind(input.max_units)
            .bind(input.max_services)
            .bind(input.max_projects)
            .bind(input.unit_price_micros)
            .bind(input.monthly_fee_minor)
            .fetch_optional(&mut *tx)
            .await?,
        };
    let Some(id) = id else {
        return Ok(None);
    };
    sqlx::query("DELETE FROM plan_pools WHERE plan_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO plan_pools (plan_id, pool_id) SELECT $1, UNNEST($2::uuid[])
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(input.pool_ids)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(id))
}

/// Deletes a plan of `tenant`. A plan accounts still hold fails with a
/// foreign-key violation.
pub async fn delete(pool: &PgPool, tenant: Option<Uuid>, id: Uuid) -> sqlx::Result<bool> {
    let result =
        sqlx::query("DELETE FROM plans WHERE id = $1 AND tenant_id IS NOT DISTINCT FROM $2")
            .bind(id)
            .bind(tenant)
            .execute(pool)
            .await?;
    Ok(result.rows_affected() == 1)
}
