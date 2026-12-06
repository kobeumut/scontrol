//! The account hierarchy (admin → reseller → customer) and what a manager
//! may see of it. Runtime `sqlx::query*`.
//!
//! A *tenant* is a reseller together with its customers; `None` is the
//! platform (admins and the accounts they manage directly). Every query a
//! reseller can reach takes a [`Realm`], so no caller can forget the filter.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    Admin,
    Reseller,
    Customer,
}

impl AccountKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AccountKind::Admin => "admin",
            AccountKind::Reseller => "reseller",
            AccountKind::Customer => "customer",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "admin" => AccountKind::Admin,
            "reseller" => AccountKind::Reseller,
            // Unknown text is the least privileged kind.
            _ => AccountKind::Customer,
        }
    }
}

/// Where a user sits in the hierarchy.
#[derive(Debug, Clone)]
pub struct Account {
    pub id: Uuid,
    pub kind: AccountKind,
    /// The reseller this account belongs to (itself for a reseller).
    pub tenant_id: Option<Uuid>,
    pub plan_id: Option<Uuid>,
    /// The account, or its reseller, is suspended.
    pub suspended: bool,
    pub allocation_blocked: bool,
}

impl Account {
    /// Whether quotas, pools and billing apply: a reseller, a reseller's
    /// customer, or anyone holding a plan. Other accounts (admins and users
    /// from before the reseller model) keep the panel's earlier behaviour.
    pub fn is_managed(&self) -> bool {
        self.kind == AccountKind::Reseller || self.tenant_id.is_some() || self.plan_id.is_some()
    }
}

type AccountTuple = (Uuid, String, Option<Uuid>, Option<Uuid>, bool, bool);

pub async fn load(pool: &PgPool, id: Uuid) -> sqlx::Result<Option<Account>> {
    let row: Option<AccountTuple> = sqlx::query_as(
        "SELECT u.id, u.account_kind, user_tenant(u.id), u.plan_id,
                (u.suspended_at IS NOT NULL
                 OR COALESCE(p.account_kind = 'reseller' AND p.suspended_at IS NOT NULL, FALSE)),
                u.allocation_blocked
         FROM users u LEFT JOIN users p ON p.id = u.parent_user_id
         WHERE u.id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(id, kind, tenant_id, plan_id, suspended, allocation_blocked)| Account {
            id,
            kind: AccountKind::parse(&kind),
            tenant_id,
            plan_id,
            suspended,
            allocation_blocked,
        },
    ))
}

/// Projects owned by the reseller `tenant` or one of its customers.
pub async fn tenant_project_ids(pool: &PgPool, tenant: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT p.id FROM projects p JOIN users o ON o.id = p.owner_user_id
         WHERE o.id = $1 OR (o.parent_user_id = $1 AND o.account_kind = 'customer')",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await
}

pub async fn owned_project_ids(pool: &PgPool, owner: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar("SELECT id FROM projects WHERE owner_user_id = $1")
        .bind(owner)
        .fetch_all(pool)
        .await
}

/// The account that pays for an environment's services: its project's owner.
pub async fn owner_of_environment(
    pool: &PgPool,
    environment_id: Uuid,
) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar(
        "SELECT p.owner_user_id FROM environments e JOIN projects p ON p.id = e.project_id
         WHERE e.id = $1",
    )
    .bind(environment_id)
    .fetch_optional(pool)
    .await
}

/// Whose accounts a caller manages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Realm {
    /// An installation admin: every reseller and customer.
    All,
    /// The customers of one reseller, or (`None`) the platform's own
    /// customers.
    Tenant(Option<Uuid>),
}

impl Realm {
    fn params(self) -> (bool, Option<Uuid>) {
        match self {
            Realm::All => (true, None),
            Realm::Tenant(tenant) => (false, tenant),
        }
    }
}

/// An account as its manager sees it. Never carries a password hash or a
/// TOTP secret.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct ManagedAccount {
    pub id: Uuid,
    pub username: String,
    pub email: String,
    /// `reseller` or `customer`.
    pub account_kind: String,
    pub parent_user_id: Option<Uuid>,
    pub parent_username: Option<String>,
    pub plan_id: Option<Uuid>,
    pub plan_name: Option<String>,
    pub suspended: bool,
    /// Credit limit in minor currency units; `null` = none.
    pub credit_limit_minor: Option<i64>,
    /// New reservations are refused because the credit limit is exceeded.
    pub allocation_blocked: bool,
    pub projects: i64,
    pub services: i64,
    /// Reserved resource units (128 MiB each).
    pub units: i64,
    /// Customers of a reseller.
    pub customers: i64,
    pub created_at: DateTime<Utc>,
}

const MANAGED_SELECT: &str = "SELECT u.id, u.username, u.email, u.account_kind, u.parent_user_id,
        p.username AS parent_username, u.plan_id, pl.name AS plan_name,
        (u.suspended_at IS NOT NULL) AS suspended, u.credit_limit_minor, u.allocation_blocked,
        (SELECT COUNT(*) FROM projects pr WHERE pr.owner_user_id = u.id) AS projects,
        (SELECT COUNT(*) FROM compose_projects c
           JOIN environments e ON e.id = c.environment_id
           JOIN projects pr ON pr.id = e.project_id
          WHERE pr.owner_user_id = u.id) AS services,
        (SELECT COALESCE(SUM(c.memory_mb), 0)::BIGINT / 128 FROM compose_projects c
           JOIN environments e ON e.id = c.environment_id
           JOIN projects pr ON pr.id = e.project_id
          WHERE pr.owner_user_id = u.id) AS units,
        (SELECT COUNT(*) FROM users k WHERE k.parent_user_id = u.id
            AND u.account_kind = 'reseller') AS customers,
        u.created_at
     FROM users u
     LEFT JOIN users p ON p.id = u.parent_user_id
     LEFT JOIN plans pl ON pl.id = u.plan_id
     WHERE NOT u.is_admin
       AND ($1 OR (u.account_kind = 'customer'
                   AND user_tenant(u.id) IS NOT DISTINCT FROM $2
                   AND u.id IS DISTINCT FROM $2))";

pub async fn list_managed(pool: &PgPool, realm: Realm) -> sqlx::Result<Vec<ManagedAccount>> {
    let (all, tenant) = realm.params();
    sqlx::query_as(&format!(
        "{MANAGED_SELECT} ORDER BY (u.account_kind <> 'reseller'), u.username"
    ))
    .bind(all)
    .bind(tenant)
    .fetch_all(pool)
    .await
}

/// The account `id` if it is inside `realm`; an account outside it does not
/// exist as far as the caller can tell.
pub async fn find_managed(
    pool: &PgPool,
    realm: Realm,
    id: Uuid,
) -> sqlx::Result<Option<ManagedAccount>> {
    let (all, tenant) = realm.params();
    sqlx::query_as(&format!("{MANAGED_SELECT} AND u.id = $3"))
        .bind(all)
        .bind(tenant)
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub struct NewAccount<'a> {
    pub username: &'a str,
    pub email: &'a str,
    pub password_hash: &'a str,
    pub kind: AccountKind,
    pub parent_user_id: Option<Uuid>,
    pub plan_id: Option<Uuid>,
}

pub async fn insert(pool: &PgPool, account: NewAccount<'_>) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO users (username, email, password_hash, is_admin, account_kind,
                            parent_user_id, plan_id)
         VALUES ($1, $2, $3, FALSE, $4, $5, $6) RETURNING id",
    )
    .bind(account.username)
    .bind(account.email)
    .bind(account.password_hash)
    .bind(account.kind.as_str())
    .bind(account.parent_user_id)
    .bind(account.plan_id)
    .fetch_one(pool)
    .await
}

/// Gives the account a plan (or takes it away). With a plan the account is
/// managed, and every service of a managed account reserves units: in the
/// same transaction its services without a limit get the default units and
/// every service the CPU share of its units. The database rules judge
/// that like any other reservation, so a plan too small for what the
/// account already runs, or a server without room, refuses the whole
/// change (`SC4xx`, answered as `409`) and nothing is half applied.
pub async fn set_plan(pool: &PgPool, id: Uuid, plan_id: Option<Uuid>) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    // The same lock the service rules take: a service created while the
    // plan is being assigned either waits and is judged under the plan, or
    // is seen by the reservation update below. Without it a service of a
    // not-yet-managed account could slip in without a reservation.
    sqlx::query("SELECT lock_allocation('account', $1)")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE users SET plan_id = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(plan_id)
        .execute(&mut *tx)
        .await?;
    if plan_id.is_some() {
        // `cpu_millis = NULL` makes the trigger write the share again; a
        // static site is left without a reservation by the trigger itself.
        sqlx::query(
            "UPDATE compose_projects c
             SET memory_mb = COALESCE(c.memory_mb,
                     (SELECT default_units * 128 FROM billing_settings)),
                 cpu_millis = NULL
             FROM environments e JOIN projects p ON p.id = e.project_id
             WHERE e.id = c.environment_id AND p.owner_user_id = $1
               AND c.source ->> 'kind' <> 'static'",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

pub async fn set_credit_limit(pool: &PgPool, id: Uuid, limit: Option<i64>) -> sqlx::Result<()> {
    sqlx::query("UPDATE users SET credit_limit_minor = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(limit)
        .execute(pool)
        .await?;
    Ok(())
}

/// Suspends or resumes an account. Suspending ends its sessions; its
/// services keep running, but it cannot sign in, use an API key, or
/// reserve anything (for a reseller, neither can its customers).
pub async fn set_suspended(pool: &PgPool, id: Uuid, suspended: bool) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE users SET suspended_at = CASE WHEN $2 THEN COALESCE(suspended_at, now()) END,
                          updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .bind(suspended)
    .execute(&mut *tx)
    .await?;
    if suspended {
        sqlx::query(
            "DELETE FROM sessions WHERE user_id = $1
                OR user_id IN (SELECT id FROM users WHERE parent_user_id = $1)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// What stands in the way of deleting an account.
#[derive(Debug, Default, Clone, Copy)]
pub struct Holdings {
    pub projects: i64,
    pub services: i64,
    pub sites: i64,
    pub customers: i64,
}

impl Holdings {
    pub fn is_empty(&self) -> bool {
        self.projects == 0 && self.services == 0 && self.sites == 0 && self.customers == 0
    }
}

/// Services are counted through their projects: an account holds what runs
/// in its projects, whoever created it.
pub async fn holdings(pool: &PgPool, id: Uuid) -> sqlx::Result<Holdings> {
    let (projects, services, sites, customers): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM projects WHERE owner_user_id = $1),
                (SELECT COUNT(*) FROM compose_projects c
                   JOIN environments e ON e.id = c.environment_id
                   JOIN projects p ON p.id = e.project_id
                  WHERE p.owner_user_id = $1),
                (SELECT COUNT(*) FROM sites WHERE owner_user_id = $1),
                (SELECT COUNT(*) FROM users WHERE parent_user_id = $1)",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok(Holdings {
        projects,
        services,
        sites,
        customers,
    })
}

/// Deletes every project of an account, once their services are gone
/// (an environment that still holds a service refuses with a foreign key
/// violation). Returns how many went.
pub async fn delete_owned_projects(pool: &PgPool, owner: Uuid) -> sqlx::Result<u64> {
    let deleted = sqlx::query("DELETE FROM projects WHERE owner_user_id = $1")
        .bind(owner)
        .execute(pool)
        .await?;
    Ok(deleted.rows_affected())
}

/// Deletes an account that holds nothing. The holdings are checked again
/// under the account's allocation lock, which the project and service rules
/// take too: a project or service created meanwhile either is seen here or
/// waits and then fails on the missing owner, so the cascade never removes
/// rows whose containers would be left behind.
pub async fn delete_empty(pool: &PgPool, id: Uuid) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT lock_allocation('account', $1)")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let result = sqlx::query(
        "DELETE FROM users u WHERE u.id = $1 AND NOT u.is_admin
           AND NOT EXISTS (SELECT 1 FROM projects WHERE owner_user_id = u.id)
           AND NOT EXISTS (SELECT 1 FROM compose_projects c
                             JOIN environments e ON e.id = c.environment_id
                             JOIN projects p ON p.id = e.project_id
                            WHERE p.owner_user_id = u.id)
           AND NOT EXISTS (SELECT 1 FROM sites WHERE owner_user_id = u.id)
           AND NOT EXISTS (SELECT 1 FROM users k WHERE k.parent_user_id = u.id)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

/// How much of its plan an account uses.
#[derive(Debug, Clone, Copy, Serialize, utoipa::ToSchema)]
pub struct QuotaUse {
    pub projects: i64,
    pub services: i64,
    pub units: i64,
}

pub async fn quota_use(pool: &PgPool, owner: Uuid) -> sqlx::Result<QuotaUse> {
    let (projects, services, units): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM projects WHERE owner_user_id = $1),
                COUNT(c.id), COALESCE(SUM(c.memory_mb), 0)::BIGINT / 128
         FROM projects p
         JOIN environments e ON e.project_id = p.id
         JOIN compose_projects c ON c.environment_id = e.id
         WHERE p.owner_user_id = $1",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
    Ok(QuotaUse {
        projects,
        services,
        units,
    })
}
