//! Billing settings, metered usage, fixed fees and credits. Runtime
//! `sqlx::query*`. Amounts are integers: micros per hour of usage, minor
//! units for fees, credits and totals (see `panel_core::billing`).

use chrono::{DateTime, NaiveDate, Utc};
use panel_core::billing::{micros_to_minor, outstanding_minor, over_credit_limit, Month};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct Settings {
    /// ISO 4217 code shown with every amount.
    pub currency: String,
    /// Decimals of the currency's minor unit (2 for cents).
    pub minor_decimals: i32,
    /// CPU, in thousandths of a core, that comes with one 128 MiB unit.
    pub cpu_millis_per_unit: i32,
    /// Units a new service of a managed account gets when it names none.
    pub default_units: i32,
    /// Every hour before this instant has been metered.
    pub metered_through: DateTime<Utc>,
}

impl Settings {
    pub fn decimals(&self) -> u32 {
        u32::try_from(self.minor_decimals).unwrap_or(2)
    }
}

pub async fn settings(pool: &PgPool) -> sqlx::Result<Settings> {
    sqlx::query_as(
        "SELECT currency, minor_decimals, cpu_millis_per_unit, default_units, metered_through
         FROM billing_settings",
    )
    .fetch_one(pool)
    .await
}

pub async fn update_settings(
    pool: &PgPool,
    currency: &str,
    minor_decimals: i32,
    cpu_millis_per_unit: i32,
    default_units: i32,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE billing_settings SET currency = $1, minor_decimals = $2,
             cpu_millis_per_unit = $3, default_units = $4, updated_at = now()",
    )
    .bind(currency)
    .bind(minor_decimals)
    .bind(cpu_millis_per_unit)
    .bind(default_units)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether any amount has been recorded in the current currency scale:
/// usage, a monthly fee, a credit, or a plan with a fee or price. From
/// then on `currency` and `minor_decimals` are fixed, because stored
/// amounts are not rescaled.
pub async fn has_amounts(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM usage_records)
             OR EXISTS (SELECT 1 FROM monthly_charges)
             OR EXISTS (SELECT 1 FROM account_credits)
             OR EXISTS (SELECT 1 FROM plans)",
    )
    .fetch_one(pool)
    .await
}

/// One service's usage in a month.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct UsageLine {
    pub service_id: Uuid,
    pub service_slug: String,
    /// Units × seconds held; 460800 is one unit (128 MiB) for 128 hours.
    pub unit_seconds: i64,
    /// Charge in micros (millionths of a currency unit).
    pub amount_micros: i64,
}

/// An account's usage, fee and total for one calendar month (UTC).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct Statement {
    pub user_id: Uuid,
    /// `YYYY-MM`.
    pub month: String,
    pub currency: String,
    pub minor_decimals: i32,
    pub lines: Vec<UsageLine>,
    pub usage_micros: i64,
    /// The plan's fixed fee charged for the month, in minor units.
    pub monthly_fee_minor: i64,
    pub plan_name: Option<String>,
    /// Usage (rounded once, half up) plus the fee, in minor units.
    pub total_minor: i64,
    /// False while hours of the month are still to be metered.
    pub closed: bool,
}

/// The statement of `user_id` at retail prices. Reads stored rows only, so
/// a statement of a closed month never changes.
pub async fn statement(pool: &PgPool, user_id: Uuid, month: Month) -> sqlx::Result<Statement> {
    let settings = settings(pool).await?;
    let lines: Vec<UsageLine> = sqlx::query_as(
        "SELECT service_id, MAX(service_slug) AS service_slug,
                SUM(unit_seconds)::BIGINT AS unit_seconds,
                SUM(retail_micros)::BIGINT AS amount_micros
         FROM usage_records
         WHERE owner_user_id = $1 AND hour >= $2 AND hour < $3
         GROUP BY service_id ORDER BY 2, 1",
    )
    .bind(user_id)
    .bind(month.start())
    .bind(month.end())
    .fetch_all(pool)
    .await?;
    let fee: Option<(i64, String)> = sqlx::query_as(
        "SELECT amount_minor, plan_name FROM monthly_charges WHERE user_id = $1 AND month = $2",
    )
    .bind(user_id)
    .bind(month.first_day())
    .fetch_optional(pool)
    .await?;
    let usage_micros: i64 = lines.iter().map(|l| l.amount_micros).sum();
    let (monthly_fee_minor, plan_name) = fee.map_or((0, None), |(fee, name)| (fee, Some(name)));
    Ok(Statement {
        user_id,
        month: month.to_string(),
        total_minor: micros_to_minor(i128::from(usage_micros), settings.decimals())
            .saturating_add(monthly_fee_minor),
        currency: settings.currency,
        minor_decimals: settings.minor_decimals,
        lines,
        usage_micros,
        monthly_fee_minor,
        plan_name,
        closed: settings.metered_through >= month.end(),
    })
}

/// One customer in a reseller's month.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CustomerRevenue {
    pub user_id: Uuid,
    pub username: Option<String>,
    pub unit_seconds: i64,
    pub usage_micros: i64,
    pub monthly_fee_minor: i64,
    pub total_minor: i64,
}

/// What a tenant's usage cost at wholesale in one pool.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct PoolCost {
    pub pool_id: Option<Uuid>,
    pub pool_name: Option<String>,
    pub unit_seconds: i64,
    pub cost_micros: i64,
}

/// A reseller's month: what its customers owe it and what it owes the
/// platform. For the platform (`tenant_id = null`): what its own customers
/// owe.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct TenantSummary {
    pub tenant_id: Option<Uuid>,
    pub month: String,
    pub currency: String,
    pub minor_decimals: i32,
    pub customers: Vec<CustomerRevenue>,
    /// Sum of the customers' statement totals, in minor units.
    pub revenue_minor: i64,
    pub pools: Vec<PoolCost>,
    /// Wholesale cost of everything the tenant ran (its own services
    /// included), rounded once, in minor units.
    pub cost_minor: i64,
    pub margin_minor: i64,
}

pub async fn tenant_summary(
    pool: &PgPool,
    tenant: Option<Uuid>,
    month: Month,
) -> sqlx::Result<TenantSummary> {
    let settings = settings(pool).await?;
    let decimals = settings.decimals();
    // Customers: everyone of the tenant except the reseller itself, by
    // what was recorded for them in the month.
    let rows: Vec<(Uuid, Option<String>, i64, i64, i64)> = sqlx::query_as(
        "SELECT a.user_id, u.username,
                COALESCE(us.unit_seconds, 0)::BIGINT, COALESCE(us.micros, 0)::BIGINT,
                COALESCE(mc.amount_minor, 0)::BIGINT
         FROM (SELECT owner_user_id AS user_id FROM usage_records
                WHERE tenant_id IS NOT DISTINCT FROM $1 AND hour >= $2 AND hour < $3
               UNION
               SELECT user_id FROM monthly_charges
                WHERE tenant_id IS NOT DISTINCT FROM $1 AND month = $4) a
         LEFT JOIN users u ON u.id = a.user_id
         LEFT JOIN (SELECT owner_user_id, SUM(unit_seconds) AS unit_seconds,
                           SUM(retail_micros) AS micros
                      FROM usage_records
                     WHERE tenant_id IS NOT DISTINCT FROM $1 AND hour >= $2 AND hour < $3
                     GROUP BY owner_user_id) us ON us.owner_user_id = a.user_id
         LEFT JOIN monthly_charges mc ON mc.user_id = a.user_id AND mc.month = $4
         WHERE a.user_id IS DISTINCT FROM $1
         ORDER BY u.username NULLS LAST, a.user_id",
    )
    .bind(tenant)
    .bind(month.start())
    .bind(month.end())
    .bind(month.first_day())
    .fetch_all(pool)
    .await?;
    let customers: Vec<CustomerRevenue> = rows
        .into_iter()
        .map(
            |(user_id, username, unit_seconds, usage_micros, monthly_fee_minor)| CustomerRevenue {
                user_id,
                username,
                unit_seconds,
                usage_micros,
                monthly_fee_minor,
                total_minor: micros_to_minor(i128::from(usage_micros), decimals)
                    .saturating_add(monthly_fee_minor),
            },
        )
        .collect();
    let pools: Vec<PoolCost> = sqlx::query_as(
        "SELECT r.pool_id, sp.name AS pool_name, SUM(r.unit_seconds)::BIGINT AS unit_seconds,
                SUM(r.wholesale_micros)::BIGINT AS cost_micros
         FROM usage_records r LEFT JOIN server_pools sp ON sp.id = r.pool_id
         WHERE r.tenant_id IS NOT DISTINCT FROM $1 AND r.hour >= $2 AND r.hour < $3
         GROUP BY r.pool_id, sp.name ORDER BY sp.name NULLS LAST",
    )
    .bind(tenant)
    .bind(month.start())
    .bind(month.end())
    .fetch_all(pool)
    .await?;
    let revenue_minor: i64 = customers.iter().map(|c| c.total_minor).sum();
    let cost_micros: i128 = pools.iter().map(|p| i128::from(p.cost_micros)).sum();
    let cost_minor = micros_to_minor(cost_micros, decimals);
    Ok(TenantSummary {
        tenant_id: tenant,
        month: month.to_string(),
        currency: settings.currency,
        minor_decimals: settings.minor_decimals,
        customers,
        revenue_minor,
        pools,
        cost_minor,
        margin_minor: revenue_minor.saturating_sub(cost_minor),
    })
}

/// What each reseller owes the platform for a month, at wholesale.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ResellerCost {
    pub reseller_id: Uuid,
    pub username: Option<String>,
    pub unit_seconds: i64,
    pub cost_minor: i64,
}

pub async fn reseller_costs(pool: &PgPool, month: Month) -> sqlx::Result<Vec<ResellerCost>> {
    let decimals = settings(pool).await?.decimals();
    let rows: Vec<(Uuid, Option<String>, i64, i64)> = sqlx::query_as(
        "SELECT r.tenant_id, u.username, SUM(r.unit_seconds)::BIGINT,
                SUM(r.wholesale_micros)::BIGINT
         FROM usage_records r LEFT JOIN users u ON u.id = r.tenant_id
         WHERE r.tenant_id IS NOT NULL AND r.hour >= $1 AND r.hour < $2
         GROUP BY r.tenant_id, u.username ORDER BY u.username NULLS LAST",
    )
    .bind(month.start())
    .bind(month.end())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(reseller_id, username, unit_seconds, micros)| ResellerCost {
                reseller_id,
                username,
                unit_seconds,
                cost_minor: micros_to_minor(i128::from(micros), decimals),
            },
        )
        .collect())
}

/// Everything recorded for an account so far, as one balance.
#[derive(Debug, Clone, Copy, Serialize, utoipa::ToSchema)]
pub struct Balance {
    /// Usage and fees minus credits, in minor units. Negative = prepaid
    /// credit is left.
    pub outstanding_minor: i64,
    pub credits_minor: i64,
    pub credit_limit_minor: Option<i64>,
    /// New reservations are refused.
    pub blocked: bool,
}

pub async fn balance(pool: &PgPool, user_id: Uuid) -> sqlx::Result<Balance> {
    let decimals = settings(pool).await?.decimals();
    let (usage_micros, fees, credits, limit): (i64, i64, i64, Option<i64>) = sqlx::query_as(
        "SELECT (SELECT COALESCE(SUM(retail_micros), 0)::BIGINT FROM usage_records
                  WHERE owner_user_id = $1),
                (SELECT COALESCE(SUM(amount_minor), 0)::BIGINT FROM monthly_charges
                  WHERE user_id = $1),
                (SELECT COALESCE(SUM(amount_minor), 0)::BIGINT FROM account_credits
                  WHERE user_id = $1),
                (SELECT credit_limit_minor FROM users WHERE id = $1)",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await?;
    let outstanding = outstanding_minor(i128::from(usage_micros), fees, credits, decimals);
    Ok(Balance {
        outstanding_minor: outstanding,
        credits_minor: credits,
        credit_limit_minor: limit,
        blocked: over_credit_limit(outstanding, limit),
    })
}

/// Recomputes `users.allocation_blocked` for one account; returns it.
pub async fn refresh_block(pool: &PgPool, user_id: Uuid) -> sqlx::Result<bool> {
    let blocked = balance(pool, user_id).await?.blocked;
    sqlx::query(
        "UPDATE users SET allocation_blocked = $2
         WHERE id = $1 AND allocation_blocked IS DISTINCT FROM $2",
    )
    .bind(user_id)
    .bind(blocked)
    .execute(pool)
    .await?;
    Ok(blocked)
}

/// Accounts whose block must follow their balance: those with a credit
/// limit, and those still blocked from when they had one.
pub async fn accounts_to_refresh(pool: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT id FROM users WHERE credit_limit_minor IS NOT NULL OR allocation_blocked",
    )
    .fetch_all(pool)
    .await
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct Credit {
    pub id: Uuid,
    pub user_id: Uuid,
    /// Minor units; negative for a correction that raises what is owed.
    pub amount_minor: i64,
    pub note: String,
    pub created_at: DateTime<Utc>,
}

pub async fn add_credit(
    pool: &PgPool,
    user_id: Uuid,
    amount_minor: i64,
    note: &str,
    created_by: Uuid,
) -> sqlx::Result<Credit> {
    sqlx::query_as(
        "INSERT INTO account_credits (id, user_id, tenant_id, amount_minor, note, created_by)
         VALUES ($1, $2, user_tenant($2), $3, $4, $5)
         RETURNING id, user_id, amount_minor, note, created_at",
    )
    .bind(Uuid::new_v4())
    .bind(user_id)
    .bind(amount_minor)
    .bind(note)
    .bind(created_by)
    .fetch_one(pool)
    .await
}

pub async fn credits(pool: &PgPool, user_id: Uuid) -> sqlx::Result<Vec<Credit>> {
    sqlx::query_as(
        "SELECT id, user_id, amount_minor, note, created_at FROM account_credits
         WHERE user_id = $1 ORDER BY created_at DESC LIMIT 200",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
}

/// Charges the fixed fee of the account's current plan for `month`, once.
/// Not prorated: an account that holds a plan at any time in a month pays
/// that month's fee of the first plan it held.
pub async fn charge_monthly_fee<'e, E>(
    executor: E,
    user_id: Uuid,
    month: NaiveDate,
) -> sqlx::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query(
        "INSERT INTO monthly_charges (user_id, month, tenant_id, plan_id, plan_name, amount_minor)
         SELECT u.id, $2, user_tenant(u.id), pl.id, pl.name, pl.monthly_fee_minor
         FROM users u JOIN plans pl ON pl.id = u.plan_id
         WHERE u.id = $1 AND pl.monthly_fee_minor > 0
         ON CONFLICT (user_id, month) DO NOTHING",
    )
    .bind(user_id)
    .bind(month)
    .execute(executor)
    .await?;
    Ok(())
}
