//! Sub-accounts: a reseller's customers, and for an installation admin the
//! resellers and the platform's own customers. `customers:manage`.
//!
//! Every lookup goes through the caller's [`Realm`]: an account outside it
//! answers `404`, exactly like one that does not exist. Nobody changes
//! their own account here, so a quota or a credit limit cannot be lifted by
//! the account it binds.

use crate::auth::{password, perm, Principal, Require};
use crate::db;
use crate::db::accounts::{AccountKind, ManagedAccount, NewAccount, Realm};
use crate::db::billing::Credit;
use crate::error::{ApiError, ApiResult};
use crate::routes::access::audit;
use crate::services::user_purge;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use panel_core::billing::{validate_amount_minor, Month, MAX_AMOUNT_MINOR};
use panel_core::rbac::{Permission, Target};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list).post(create))
        .route("/:id", axum::routing::patch(update).delete(remove))
        .route("/:id/credits", get(credits).post(add_credit))
}

/// Distinguishes a field that is absent (keep) from one that is `null`
/// (clear).
fn nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// The accounts the caller manages.
#[utoipa::path(
    get,
    operation_id = "listCustomers",
    path = "/api/customers",
    tag = "customers",
    responses(
        (status = 200, description = "A reseller's customers; for an admin every reseller and customer", body = Vec<ManagedAccount>),
        (status = 403, description = "Missing customers:manage"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn list(
    Require { principal, .. }: Require<perm::CustomersManage>,
    State(state): State<AppState>,
) -> ApiResult<Json<Vec<ManagedAccount>>> {
    Ok(Json(
        db::accounts::list_managed(&state.db, principal.realm()).await?,
    ))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateBody {
    username: String,
    email: String,
    /// At least 12 characters. Stored only as an Argon2id hash.
    password: String,
    /// `customer` (default) or `reseller`. Only an installation admin
    /// creates resellers.
    #[serde(default)]
    account_kind: Option<AccountKind>,
    /// For an installation admin: create the customer under this reseller
    /// instead of the platform.
    #[serde(default)]
    reseller_id: Option<Uuid>,
    #[serde(default)]
    plan_id: Option<Uuid>,
}

/// The tenant a customer created by this caller joins, and the account
/// that becomes its parent.
async fn new_customer_home(
    state: &AppState,
    principal: &Principal,
    reseller_id: Option<Uuid>,
) -> ApiResult<(Option<Uuid>, Option<Uuid>)> {
    match principal.realm() {
        Realm::All => match reseller_id {
            Some(id) => {
                db::accounts::load(&state.db, id)
                    .await?
                    .filter(|a| a.kind == AccountKind::Reseller)
                    .ok_or_else(|| ApiError::BadRequest("reseller not found".into()))?;
                Ok((Some(id), Some(id)))
            }
            None => Ok((None, Some(principal.id))),
        },
        Realm::Tenant(tenant) => {
            // Outside the caller's own tenant nothing exists.
            if reseller_id.is_some_and(|id| Some(id) != tenant) {
                return Err(ApiError::BadRequest("reseller not found".into()));
            }
            // A platform account that is not an admin leaves the parent to
            // the platform (NULL).
            Ok((tenant, tenant))
        }
    }
}

/// Creates a customer (or, as an installation admin, a reseller).
#[utoipa::path(
    post,
    operation_id = "createCustomer",
    path = "/api/customers",
    tag = "customers",
    request_body = CreateBody,
    responses(
        (status = 201, description = "Created", body = ManagedAccount),
        (status = 400, description = "Invalid input, or a plan outside the tenant"),
        (status = 403, description = "Missing customers:manage, or creating a reseller without system:admin"),
        (status = 409, description = "Username or email taken"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn create(
    Require { principal, .. }: Require<perm::CustomersManage>,
    State(state): State<AppState>,
    Json(body): Json<CreateBody>,
) -> ApiResult<(StatusCode, Json<ManagedAccount>)> {
    let kind = body.account_kind.unwrap_or(AccountKind::Customer);
    if !panel_core::types::validate::is_valid_username(&body.username) {
        return Err(ApiError::BadRequest("invalid username".into()));
    }
    let email = body.email.trim();
    if email.len() > 254 || !email.contains('@') || email.chars().any(char::is_whitespace) {
        return Err(ApiError::BadRequest("invalid email".into()));
    }
    if body.password.len() < 12 {
        return Err(ApiError::BadRequest(
            "password must be at least 12 characters".into(),
        ));
    }
    let (tenant, parent) = match kind {
        AccountKind::Admin => {
            return Err(ApiError::BadRequest(
                "administrators are created under Users".into(),
            ))
        }
        AccountKind::Reseller => {
            // A reseller is a platform-level account: `system:admin`, which
            // no API key and no tenant member can hold.
            principal.require(Permission::SystemAdmin, Target::Global)?;
            if body.plan_id.is_some() || body.reseller_id.is_some() {
                return Err(ApiError::BadRequest(
                    "a reseller has no plan and no reseller of its own".into(),
                ));
            }
            (None, Some(principal.id))
        }
        AccountKind::Customer => new_customer_home(&state, &principal, body.reseller_id).await?,
    };
    if let Some(plan_id) = body.plan_id {
        db::plans::find(&state.db, Realm::Tenant(tenant), plan_id)
            .await?
            .ok_or_else(|| ApiError::BadRequest("plan not found".into()))?;
    }
    let hash = password::hash_password(&body.password)
        .map_err(|e| ApiError::Internal(anyhow::anyhow!(e)))?;
    let id = db::accounts::insert(
        &state.db,
        NewAccount {
            username: &body.username,
            email,
            password_hash: &hash,
            kind,
            parent_user_id: parent,
            plan_id: body.plan_id,
        },
    )
    .await
    .map_err(|error| match error.as_database_error() {
        Some(db) if db.is_unique_violation() => {
            ApiError::Conflict("a user with that username or email already exists".into())
        }
        _ => error.into(),
    })?;
    if body.plan_id.is_some() {
        db::billing::charge_monthly_fee(&state.db, id, Month::of(chrono::Utc::now()).first_day())
            .await?;
    }
    audit(
        &state,
        &principal,
        "create_account",
        &body.username,
        serde_json::json!({
            "user_id": id,
            "account_kind": kind,
            "parent_user_id": parent,
            "plan_id": body.plan_id,
        }),
    )
    .await;
    let account = db::accounts::find_managed(&state.db, Realm::All, id)
        .await?
        .ok_or_else(|| ApiError::NotFound("account not found".into()))?;
    Ok((StatusCode::CREATED, Json(account)))
}

/// The account `id` if the caller manages it and it is not the caller.
async fn managed(state: &AppState, principal: &Principal, id: Uuid) -> ApiResult<ManagedAccount> {
    let account = db::accounts::find_managed(&state.db, principal.realm(), id)
        .await?
        .ok_or_else(|| ApiError::NotFound("account not found".into()))?;
    if account.id == principal.id {
        return Err(ApiError::BadRequest(
            "you cannot change your own account here".into(),
        ));
    }
    // Suspending or deleting a reseller, or changing what it may do, is the
    // platform's decision.
    if account.account_kind == AccountKind::Reseller.as_str() {
        principal.require(Permission::SystemAdmin, Target::Global)?;
    }
    Ok(account)
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateBody {
    /// A plan of the account's tenant; `null` removes the plan. Services
    /// the account already runs without a limit get the default units, and
    /// the change is refused (`409`) when the plan or their server has no
    /// room for that.
    #[serde(default, deserialize_with = "nullable")]
    #[schema(value_type = Option<Uuid>)]
    plan_id: Option<Option<Uuid>>,
    /// Credit limit in minor currency units; `null` removes it. When what
    /// the account owes exceeds it, new reservations are refused.
    #[serde(default, deserialize_with = "nullable")]
    #[schema(value_type = Option<i64>)]
    credit_limit_minor: Option<Option<i64>>,
    /// Suspend (true) or resume (false). A suspended account cannot sign
    /// in, use an API key or reserve anything; its services keep running
    /// and keep being metered.
    #[serde(default)]
    suspended: Option<bool>,
}

/// Changes an account's plan, credit limit, or suspension. Only the fields
/// that are present change.
#[utoipa::path(
    patch,
    operation_id = "updateCustomer",
    path = "/api/customers/{id}",
    tag = "customers",
    params(("id" = Uuid, Path, description = "Account")),
    request_body = UpdateBody,
    responses(
        (status = 200, description = "Updated", body = ManagedAccount),
        (status = 400, description = "A plan outside the account's tenant, or the caller's own account"),
        (status = 403, description = "Missing customers:manage"),
        (status = 404, description = "No such account among the caller's"),
        (status = 409, description = "The plan's quota or a server's capacity cannot take what the account already runs"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn update(
    Require { principal, .. }: Require<perm::CustomersManage>,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateBody>,
) -> ApiResult<Json<ManagedAccount>> {
    let before = managed(&state, &principal, id).await?;
    // Everything is validated before anything changes.
    if let Some(Some(plan_id)) = body.plan_id {
        if before.account_kind == AccountKind::Reseller.as_str() {
            return Err(ApiError::BadRequest("a reseller has no plan".into()));
        }
        let tenant = db::accounts::load(&state.db, id)
            .await?
            .and_then(|account| account.tenant_id);
        db::plans::find(&state.db, Realm::Tenant(tenant), plan_id)
            .await?
            .ok_or_else(|| ApiError::BadRequest("plan not found".into()))?;
    }
    if let Some(None) = body.plan_id {
        // Without a plan the hourly collector reads no retail price for a
        // reseller's customer while the reseller keeps paying wholesale for
        // what still runs. The services go first, or another plan.
        let tenant = db::accounts::load(&state.db, id)
            .await?
            .and_then(|account| account.tenant_id);
        if tenant.is_some() && before.plan_id.is_some() {
            let holdings = db::accounts::holdings(&state.db, id).await?;
            if holdings.services > 0 {
                return Err(ApiError::Conflict(format!(
                    "the account still runs {} service(s); they would be billed to you at wholesale and to the customer at nothing. Assign another plan, or delete the services first",
                    holdings.services
                )));
            }
        }
    }
    if let Some(Some(limit)) = body.credit_limit_minor {
        // A limit works on what a customer owes at retail. A reseller owes
        // the platform wholesale, which no balance tracks: a limit on it
        // would look set and never act.
        if before.account_kind == AccountKind::Reseller.as_str() {
            return Err(ApiError::BadRequest(
                "a credit limit applies to customers, not to a reseller".into(),
            ));
        }
        validate_amount_minor(limit).map_err(ApiError::BadRequest)?;
    }

    if let Some(plan_id) = body.plan_id {
        db::accounts::set_plan(&state.db, id, plan_id).await?;
        if plan_id.is_some() {
            db::billing::charge_monthly_fee(
                &state.db,
                id,
                Month::of(chrono::Utc::now()).first_day(),
            )
            .await?;
        }
    }
    if let Some(limit) = body.credit_limit_minor {
        db::accounts::set_credit_limit(&state.db, id, limit).await?;
    }
    if body.plan_id.is_some() || body.credit_limit_minor.is_some() {
        db::billing::refresh_block(&state.db, id).await?;
    }
    if let Some(suspended) = body.suspended {
        db::accounts::set_suspended(&state.db, id, suspended).await?;
    }
    let after = db::accounts::find_managed(&state.db, principal.realm(), id)
        .await?
        .ok_or_else(|| ApiError::NotFound("account not found".into()))?;
    audit(
        &state,
        &principal,
        "update_account",
        &after.username,
        serde_json::json!({
            "user_id": id,
            "plan_id": { "before": before.plan_id, "after": after.plan_id },
            "credit_limit_minor": {
                "before": before.credit_limit_minor,
                "after": after.credit_limit_minor,
            },
            "suspended": { "before": before.suspended, "after": after.suspended },
        }),
    )
    .await;
    Ok(Json(after))
}

#[derive(Deserialize, Default, utoipa::IntoParams)]
pub(crate) struct DeleteQuery {
    /// Tear the account's services and sites down on their servers and
    /// delete its projects first.
    #[serde(default)]
    delete_resources: bool,
}

/// What closing an account removed with it.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Closed {
    services: Vec<String>,
    sites: Vec<String>,
    projects: u64,
}

/// Deletes an account that owns nothing. One that still has projects,
/// services, sites or (a reseller) customers is refused with `409`: delete
/// those first, so nothing keeps running unmanaged and unbilled — or pass
/// `?delete_resources=true` to close the account with everything it runs:
/// its services and sites are torn down on their servers and its projects
/// deleted, inside the caller's tenant, then the account goes. A reseller
/// that still has customers is refused either way.
#[utoipa::path(
    delete,
    operation_id = "deleteCustomer",
    path = "/api/customers/{id}",
    tag = "customers",
    params(("id" = Uuid, Path, description = "Account"), DeleteQuery),
    responses(
        (status = 204, description = "Deleted; it owned nothing"),
        (status = 200, description = "Deleted with what it ran", body = Closed),
        (status = 403, description = "Missing customers:manage"),
        (status = 404, description = "No such account among the caller's"),
        (status = 409, description = "The account still owns projects, services, sites or customers, or a service is deploying"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn remove(
    Require { principal, .. }: Require<perm::CustomersManage>,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    query: Option<Query<DeleteQuery>>,
) -> ApiResult<axum::response::Response> {
    use axum::response::IntoResponse;
    let Query(query) = query.unwrap_or_default();
    let account = managed(&state, &principal, id).await?;
    let holdings = db::accounts::holdings(&state.db, id).await?;
    let refused = |holdings: db::accounts::Holdings| {
        ApiError::Conflict(format!(
            "the account still has {} project(s), {} service(s), {} site(s) and {} customer(s); delete them first",
            holdings.projects, holdings.services, holdings.sites, holdings.customers
        ))
    };
    let mut closed = None;
    if !holdings.is_empty() {
        if !query.delete_resources || holdings.customers > 0 {
            return Err(refused(holdings));
        }
        // Every service and site on its server first (nothing is touched
        // while one is deploying), then the empty projects.
        let purged = user_purge::purge(&state, id, principal.id).await?;
        let projects = db::accounts::delete_owned_projects(&state.db, id).await?;
        closed = Some(Closed {
            services: purged.services,
            sites: purged.sites,
            projects,
        });
    }
    // Checked again inside the delete: something gained meanwhile refuses it.
    if !db::accounts::delete_empty(&state.db, id).await? {
        return Err(refused(db::accounts::holdings(&state.db, id).await?));
    }
    audit(
        &state,
        &principal,
        "delete_account",
        &account.username,
        serde_json::json!({
            "user_id": id,
            "account_kind": account.account_kind,
            "removed": closed.as_ref().map(|c| serde_json::json!({
                "services": c.services, "sites": c.sites, "projects": c.projects,
            })),
        }),
    )
    .await;
    Ok(match closed {
        Some(closed) => (StatusCode::OK, Json(closed)).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

async fn credits(
    Require { principal, .. }: Require<perm::CustomersManage>,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Vec<Credit>>> {
    let account = managed(&state, &principal, id).await?;
    Ok(Json(db::billing::credits(&state.db, account.id).await?))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreditBody {
    /// Minor currency units. Positive records a payment or a credit;
    /// negative corrects one.
    amount_minor: i64,
    #[serde(default)]
    note: String,
}

/// Records a payment or an adjustment for an account (there is no payment
/// integration) and re-evaluates its credit limit.
#[utoipa::path(
    post,
    operation_id = "addCustomerCredit",
    path = "/api/customers/{id}/credits",
    tag = "customers",
    params(("id" = Uuid, Path, description = "Account")),
    request_body = CreditBody,
    responses(
        (status = 201, description = "Recorded", body = Credit),
        (status = 403, description = "Missing customers:manage"),
        (status = 404, description = "No such account among the caller's"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn add_credit(
    Require { principal, .. }: Require<perm::CustomersManage>,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<CreditBody>,
) -> ApiResult<(StatusCode, Json<Credit>)> {
    let account = managed(&state, &principal, id).await?;
    if body.amount_minor == 0 || body.amount_minor.abs() > MAX_AMOUNT_MINOR {
        return Err(ApiError::BadRequest(format!(
            "an amount is 1..={MAX_AMOUNT_MINOR} minor units, positive or negative"
        )));
    }
    let note = body.note.trim();
    if note.chars().count() > 200 {
        return Err(ApiError::BadRequest(
            "a note is at most 200 characters".into(),
        ));
    }
    let credit =
        db::billing::add_credit(&state.db, account.id, body.amount_minor, note, principal.id)
            .await?;
    let blocked = db::billing::refresh_block(&state.db, account.id).await?;
    audit(
        &state,
        &principal,
        "add_account_credit",
        &account.username,
        serde_json::json!({
            "user_id": account.id,
            "credit_id": credit.id,
            "amount_minor": body.amount_minor,
            "allocation_blocked": blocked,
        }),
    )
    .await;
    Ok((StatusCode::CREATED, Json(credit)))
}
