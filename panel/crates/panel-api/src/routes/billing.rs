//! Usage, statements and prices. `billing:read` shows an account its own;
//! the usage of other accounts additionally needs `customers:manage` and
//! is confined to the caller's tenant. There is no payment integration:
//! statements say what is owed, and a reseller or admin records payments as
//! credits.

use crate::auth::{perm, AdminUser, Authenticated, Principal, Require};
use crate::db;
use crate::db::accounts::{AccountKind, QuotaUse, Realm};
use crate::db::billing::{Balance, ResellerCost, Settings, Statement, TenantSummary};
use crate::db::plans::Plan;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use panel_core::billing::Month;
use panel_core::rbac::{Permission, Target};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/settings", get(settings).put(update_settings))
        .route("/account", get(account))
        .route("/statement", get(statement))
        .route("/summary", get(summary))
        .route("/resellers", get(resellers))
}

/// Currency, the size of a unit's CPU share, and how far usage is metered.
#[utoipa::path(
    get,
    operation_id = "getBillingSettings",
    path = "/api/billing/settings",
    tag = "billing",
    responses((status = 200, description = "Settings", body = Settings)),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn settings(
    _: Authenticated,
    State(state): State<AppState>,
) -> ApiResult<Json<Settings>> {
    Ok(Json(db::billing::settings(&state.db).await?))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettingsBody {
    /// ISO 4217 code, three capital letters.
    currency: String,
    /// Decimals of the minor unit: 2 for cents, 0 for currencies without.
    minor_decimals: i32,
    /// CPU share of one unit in thousandths of a core (10..=4000). Applies
    /// to reservations made or changed afterwards.
    cpu_millis_per_unit: i32,
    /// Units a new service of a managed account gets by default (1..=512).
    default_units: i32,
}

async fn update_settings(
    AdminUser(actor): AdminUser,
    State(state): State<AppState>,
    Json(body): Json<SettingsBody>,
) -> ApiResult<Json<Settings>> {
    let currency_ok =
        body.currency.len() == 3 && body.currency.bytes().all(|b| b.is_ascii_uppercase());
    if !currency_ok
        || !(0..=4).contains(&body.minor_decimals)
        || !(10..=4000).contains(&body.cpu_millis_per_unit)
        || !(1..=512).contains(&body.default_units)
    {
        return Err(ApiError::BadRequest(
            "currency is three capital letters, minor_decimals 0..=4, cpu_millis_per_unit 10..=4000, default_units 1..=512".into(),
        ));
    }
    let before = db::billing::settings(&state.db).await?;
    // Usage is stored in micros and fees, credits and plan prices as minor
    // units of the currency as it was then; a statement adds them up with
    // the current scale. Once anything is recorded, the currency and its
    // decimals stay what they were.
    let rescales = before.currency != body.currency || before.minor_decimals != body.minor_decimals;
    if rescales && db::billing::has_amounts(&state.db).await? {
        return Err(ApiError::Conflict(
            "the currency and its decimals cannot change once usage, fees, credits or plans are recorded; stored amounts are not rescaled".into(),
        ));
    }
    db::billing::update_settings(
        &state.db,
        &body.currency,
        body.minor_decimals,
        body.cpu_millis_per_unit,
        body.default_units,
    )
    .await?;
    let after = db::billing::settings(&state.db).await?;
    db::audit::record(
        &state.db,
        Some(actor.id),
        "user",
        "update_billing_settings",
        None,
        serde_json::json!({ "before": before, "after": after }),
    )
    .await
    .ok();
    Ok(Json(after))
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct AccountOverview {
    user_id: Uuid,
    account_kind: AccountKind,
    /// Whether quotas, pools and metering apply to this account.
    managed: bool,
    plan: Option<Plan>,
    /// What the account's projects hold now.
    usage: QuotaUse,
    balance: Balance,
    settings: Settings,
}

/// The caller's own account: plan and quota, what is in use, and balance.
#[utoipa::path(
    get,
    operation_id = "getBillingAccount",
    path = "/api/billing/account",
    tag = "billing",
    responses(
        (status = 200, description = "The caller's account", body = AccountOverview),
        (status = 403, description = "Missing billing:read"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn account(
    Require { principal, .. }: Require<perm::BillingRead>,
    State(state): State<AppState>,
) -> ApiResult<Json<AccountOverview>> {
    let account = &principal.account;
    let plan = match account.plan_id {
        // The caller's own plan, whoever sells it, without what only its
        // seller should know (who else holds it).
        Some(id) => db::plans::find(&state.db, Realm::All, id)
            .await?
            .map(|plan| Plan {
                accounts: 0,
                tenant_username: None,
                ..plan
            }),
        None => None,
    };
    Ok(Json(AccountOverview {
        user_id: principal.id,
        account_kind: account.kind,
        managed: account.is_managed(),
        plan,
        usage: db::accounts::quota_use(&state.db, principal.id).await?,
        balance: db::billing::balance(&state.db, principal.id).await?,
        settings: db::billing::settings(&state.db).await?,
    }))
}

#[derive(Deserialize)]
pub(crate) struct StatementQuery {
    /// `YYYY-MM` (UTC); the current month when omitted.
    month: Option<String>,
    /// Another account the caller manages.
    user_id: Option<Uuid>,
}

fn month_of(text: Option<&str>) -> ApiResult<Month> {
    match text {
        Some(text) => Month::parse(text)
            .ok_or_else(|| ApiError::BadRequest("month must look like 2026-01".into())),
        None => Ok(Month::of(chrono::Utc::now())),
    }
}

/// The account whose usage `principal` asks for: its own, or one it
/// manages.
async fn readable_account(
    state: &AppState,
    principal: &Principal,
    user_id: Option<Uuid>,
) -> ApiResult<Uuid> {
    match user_id {
        None => Ok(principal.id),
        Some(id) if id == principal.id => Ok(id),
        Some(id) => {
            principal.require(Permission::CustomersManage, Target::Global)?;
            db::accounts::find_managed(&state.db, principal.realm(), id)
                .await?
                .map(|account| account.id)
                .ok_or_else(|| ApiError::NotFound("account not found".into()))
        }
    }
}

/// One account's usage per service, fixed fee and total for a month.
#[utoipa::path(
    get,
    operation_id = "getStatement",
    path = "/api/billing/statement",
    tag = "billing",
    params(
        ("month" = Option<String>, Query, description = "`YYYY-MM` in UTC; default the current month"),
        ("user_id" = Option<Uuid>, Query, description = "An account the caller manages (needs customers:manage); default the caller"),
    ),
    responses(
        (status = 200, description = "Statement", body = Statement),
        (status = 403, description = "Missing billing:read (or customers:manage for another account)"),
        (status = 404, description = "No such account among the caller's"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn statement(
    Require { principal, .. }: Require<perm::BillingRead>,
    State(state): State<AppState>,
    Query(query): Query<StatementQuery>,
) -> ApiResult<Json<Statement>> {
    let month = month_of(query.month.as_deref())?;
    let user_id = readable_account(&state, &principal, query.user_id).await?;
    Ok(Json(
        db::billing::statement(&state.db, user_id, month).await?,
    ))
}

#[derive(Deserialize)]
pub(crate) struct SummaryQuery {
    month: Option<String>,
    /// For an installation admin: this reseller's month instead of the
    /// platform's own customers.
    reseller_id: Option<Uuid>,
}

/// A reseller's month: revenue per customer, wholesale cost per pool, and
/// the margin. For an installation admin without `reseller_id`: the
/// platform's own customers.
#[utoipa::path(
    get,
    operation_id = "getBillingSummary",
    path = "/api/billing/summary",
    tag = "billing",
    params(
        ("month" = Option<String>, Query, description = "`YYYY-MM` in UTC; default the current month"),
        ("reseller_id" = Option<Uuid>, Query, description = "Installation admin only"),
    ),
    responses(
        (status = 200, description = "Summary of the caller's tenant", body = TenantSummary),
        (status = 403, description = "Missing customers:manage"),
        (status = 404, description = "Another tenant"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn summary(
    Require { principal, .. }: Require<perm::CustomersManage>,
    State(state): State<AppState>,
    Query(query): Query<SummaryQuery>,
) -> ApiResult<Json<TenantSummary>> {
    principal.require(Permission::BillingRead, Target::Global)?;
    let month = month_of(query.month.as_deref())?;
    let tenant = match principal.realm() {
        // An admin asks for a reseller's month: the account has to exist
        // and be a reseller, or the answer would be a quiet, empty summary.
        Realm::All => match query.reseller_id {
            Some(id) => {
                let reseller = db::accounts::load(&state.db, id)
                    .await?
                    .filter(|account| account.kind == AccountKind::Reseller)
                    .ok_or_else(|| ApiError::NotFound("reseller not found".into()))?;
                Some(reseller.id)
            }
            None => None,
        },
        Realm::Tenant(tenant) => {
            if query.reseller_id.is_some_and(|id| Some(id) != tenant) {
                return Err(ApiError::NotFound("reseller not found".into()));
            }
            tenant
        }
    };
    Ok(Json(
        db::billing::tenant_summary(&state.db, tenant, month).await?,
    ))
}

#[derive(Deserialize)]
pub(crate) struct MonthQuery {
    month: Option<String>,
}

/// What each reseller owes the platform for a month, at wholesale prices.
#[utoipa::path(
    get,
    operation_id = "getResellerCosts",
    path = "/api/billing/resellers",
    tag = "billing",
    params(("month" = Option<String>, Query, description = "`YYYY-MM` in UTC; default the current month")),
    responses(
        (status = 200, description = "Wholesale cost per reseller", body = Vec<ResellerCost>),
        (status = 403, description = "Missing pools:manage"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn resellers(
    _: Require<perm::PoolsManage>,
    State(state): State<AppState>,
    Query(query): Query<MonthQuery>,
) -> ApiResult<Json<Vec<ResellerCost>>> {
    let month = month_of(query.month.as_deref())?;
    Ok(Json(db::billing::reseller_costs(&state.db, month).await?))
}
