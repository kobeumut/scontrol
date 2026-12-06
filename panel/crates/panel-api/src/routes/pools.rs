//! Server pools (Jelastic regions / hardware node groups).
//!
//! An admin (`pools:manage`) groups servers into pools, opens pools to
//! resellers and sets the wholesale price each reseller pays there. Any
//! account can ask which pools it may place services in
//! (`GET /api/pools/available`); a reseller or customer never sees a pool,
//! a server or a price outside its own.

use crate::auth::{perm, Authenticated, Require};
use crate::db;
use crate::db::accounts::AccountKind;
use crate::db::pools::{AvailablePool, Pool};
use crate::error::{ApiError, ApiResult};
use crate::routes::access::{audit, conflict_on_unique};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::{Json, Router};
use panel_core::billing::{is_valid_label, validate_price_micros};
use panel_core::rbac::{Permission, Target};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list).post(create))
        .route("/available", get(available))
        .route("/:id", axum::routing::patch(update).delete(remove))
        .route("/:id/servers", put(set_servers))
        .route(
            "/:id/resellers/:reseller_id",
            put(set_reseller).delete(remove_reseller),
        )
}

/// Every pool with its servers, capacity and reseller prices.
#[utoipa::path(
    get,
    operation_id = "listPools",
    path = "/api/pools",
    tag = "pools",
    responses(
        (status = 200, description = "Pools", body = Vec<Pool>),
        (status = 403, description = "Missing pools:manage"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn list(
    _: Require<perm::PoolsManage>,
    State(state): State<AppState>,
) -> ApiResult<Json<Vec<Pool>>> {
    Ok(Json(db::pools::list(&state.db).await?))
}

/// The plan of the paying account and what it already uses, for a form's
/// quota and price preview.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct PlanUse {
    id: Uuid,
    name: String,
    max_units: i32,
    max_services: i32,
    max_projects: i32,
    /// Retail price: millionths of a currency unit per unit per hour.
    unit_price_micros: i64,
    units_used: i64,
    services_used: i64,
    projects_used: i64,
}

#[derive(Deserialize, Default, utoipa::IntoParams)]
pub(crate) struct AvailableQuery {
    /// Answer for the account that pays for this environment (its
    /// project's owner) instead of the caller's own: what an admin or a
    /// helper creating a service in a customer's project needs to see.
    /// Needs `services:read` on the environment.
    #[serde(default)]
    environment_id: Option<Uuid>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Available {
    /// Whether the paying account is under a plan or a reseller: then its
    /// services always reserve units and only these pools can be used.
    managed: bool,
    /// The account the answer is about: the caller, or the owner of the
    /// environment asked for.
    owner_user_id: Uuid,
    account_kind: AccountKind,
    /// The paying account's plan and what it uses; `null` without a plan.
    plan: Option<PlanUse>,
    /// The paying account is over its credit limit: nothing new can be
    /// reserved for it.
    blocked: bool,
    /// Units a new service gets when it names no memory.
    default_units: i32,
    /// CPU, in thousandths of a core, per unit.
    cpu_millis_per_unit: i32,
    currency: String,
    minor_decimals: i32,
    pools: Vec<AvailablePool>,
}

/// The pools the caller's own account (or, with `environment_id`, the
/// account that pays for that environment) can place services in, with
/// their servers' free units, the price per unit and hour that account
/// pays, and its plan's quota.
#[utoipa::path(
    get,
    operation_id = "listAvailablePools",
    path = "/api/pools/available",
    params(AvailableQuery),
    tag = "pools",
    responses((status = 200, description = "Pools the caller can use", body = Available)),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn available(
    Authenticated(principal): Authenticated,
    State(state): State<AppState>,
    query: Option<Query<AvailableQuery>>,
) -> ApiResult<Json<Available>> {
    let Query(query) = query.unwrap_or_default();
    let settings = db::billing::settings(&state.db).await?;
    let account = match query.environment_id {
        Some(environment_id) => {
            let environment = db::projects::find_environment(&state.db, environment_id)
                .await?
                .ok_or_else(|| ApiError::NotFound("environment not found".into()))?;
            principal.require(
                Permission::ServicesRead,
                Target::Environment {
                    project: environment.project_id,
                    environment: environment.id,
                },
            )?;
            crate::services::allocation::paying_account(
                &state.db,
                Some(environment_id),
                principal.id,
            )
            .await?
        }
        None => principal.account.clone(),
    };
    let managed = account.is_managed();
    let plan = match account.plan_id {
        Some(id) => {
            let usage = db::accounts::quota_use(&state.db, account.id).await?;
            db::plans::find(&state.db, db::accounts::Realm::All, id)
                .await?
                .map(|plan| PlanUse {
                    id: plan.id,
                    name: plan.name,
                    max_units: plan.max_units,
                    max_services: plan.max_services,
                    max_projects: plan.max_projects,
                    unit_price_micros: plan.unit_price_micros,
                    units_used: usage.units,
                    services_used: usage.services,
                    projects_used: usage.projects,
                })
        }
        None => None,
    };
    let pools = if managed {
        db::pools::available_to(&state.db, account.id).await?
    } else if principal.allows(Permission::ServersRead, Target::Global) {
        // Someone who may see every server may see every pool; nothing is
        // billed to an unmanaged account.
        db::pools::list(&state.db)
            .await?
            .into_iter()
            .map(|pool| AvailablePool {
                id: pool.id,
                name: pool.name,
                description: pool.description,
                unit_price_micros: 0,
                servers: pool.servers.iter().map(Into::into).collect(),
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(Json(Available {
        managed,
        owner_user_id: account.id,
        account_kind: account.kind,
        plan,
        blocked: account.allocation_blocked,
        default_units: settings.default_units,
        cpu_millis_per_unit: settings.cpu_millis_per_unit,
        currency: settings.currency,
        minor_decimals: settings.minor_decimals,
        pools,
    }))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PoolBody {
    name: String,
    #[serde(default)]
    description: String,
}

fn validate(body: &PoolBody) -> ApiResult<()> {
    if !is_valid_label(&body.name) {
        return Err(ApiError::BadRequest(
            "a pool name is 1–60 characters".into(),
        ));
    }
    if body.description.chars().count() > 300 {
        return Err(ApiError::BadRequest(
            "a pool description is at most 300 characters".into(),
        ));
    }
    Ok(())
}

async fn find(state: &AppState, id: Uuid) -> ApiResult<Pool> {
    db::pools::find(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound("pool not found".into()))
}

/// Creates an empty pool.
#[utoipa::path(
    post,
    operation_id = "createPool",
    path = "/api/pools",
    tag = "pools",
    request_body = PoolBody,
    responses(
        (status = 201, description = "Created", body = Pool),
        (status = 403, description = "Missing pools:manage"),
        (status = 409, description = "Name taken"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn create(
    Require { principal, .. }: Require<perm::PoolsManage>,
    State(state): State<AppState>,
    Json(body): Json<PoolBody>,
) -> ApiResult<(StatusCode, Json<Pool>)> {
    validate(&body)?;
    let id = db::pools::insert(&state.db, body.name.trim(), body.description.trim())
        .await
        .map_err(|e| conflict_on_unique(e, "a pool with this name exists"))?;
    audit(
        &state,
        &principal,
        "create_pool",
        body.name.trim(),
        serde_json::json!({ "pool_id": id }),
    )
    .await;
    Ok((StatusCode::CREATED, Json(find(&state, id).await?)))
}

async fn update(
    Require { principal, .. }: Require<perm::PoolsManage>,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<PoolBody>,
) -> ApiResult<Json<Pool>> {
    validate(&body)?;
    let updated = db::pools::update(&state.db, id, body.name.trim(), body.description.trim())
        .await
        .map_err(|e| conflict_on_unique(e, "a pool with this name exists"))?;
    if !updated {
        return Err(ApiError::NotFound("pool not found".into()));
    }
    audit(
        &state,
        &principal,
        "update_pool",
        body.name.trim(),
        serde_json::json!({ "pool_id": id }),
    )
    .await;
    Ok(Json(find(&state, id).await?))
}

/// Deletes a pool. Its servers leave the pool and keep their services;
/// accounts that could only place there can place nowhere until a plan
/// names another pool. Refused (`409`) while a reseller's services are
/// still billed through it, because their wholesale price lives with the
/// pool; closing the pool to the reseller stops new placements instead.
async fn remove(
    Require { principal, .. }: Require<perm::PoolsManage>,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let pool = find(&state, id).await?;
    let billed = db::pools::billed_reservations(&state.db, id).await?;
    if billed > 0 {
        return Err(ApiError::Conflict(format!(
            "{billed} service(s) of resellers are still billed through this pool; close the pool to its resellers instead, or delete those services first"
        )));
    }
    db::pools::delete(&state.db, id).await?;
    audit(
        &state,
        &principal,
        "delete_pool",
        &pool.name,
        serde_json::json!({
            "pool_id": id,
            "servers": pool.servers.iter().map(|s| s.id).collect::<Vec<_>>(),
            "resellers": pool.resellers.iter().map(|r| r.reseller_id).collect::<Vec<_>>(),
        }),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServersBody {
    /// Exactly the servers of the pool afterwards. A server in another
    /// pool moves here.
    server_ids: Vec<Uuid>,
}

/// Sets which servers are in the pool. Services never move: taking a
/// server out only stops new placements through this pool.
#[utoipa::path(
    put,
    operation_id = "setPoolServers",
    path = "/api/pools/{id}/servers",
    tag = "pools",
    params(("id" = Uuid, Path, description = "Pool")),
    request_body = ServersBody,
    responses(
        (status = 200, description = "Updated pool", body = Pool),
        (status = 400, description = "Unknown server"),
        (status = 403, description = "Missing pools:manage"),
        (status = 404, description = "No such pool"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn set_servers(
    Require { principal, .. }: Require<perm::PoolsManage>,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(mut body): Json<ServersBody>,
) -> ApiResult<Json<Pool>> {
    let pool = find(&state, id).await?;
    body.server_ids.sort();
    body.server_ids.dedup();
    if body.server_ids.len() > 1000 {
        return Err(ApiError::BadRequest("too many servers".into()));
    }
    if !db::pools::set_servers(&state.db, id, &body.server_ids).await? {
        return Err(ApiError::BadRequest("server not found".into()));
    }
    audit(
        &state,
        &principal,
        "set_pool_servers",
        &pool.name,
        serde_json::json!({ "pool_id": id, "server_ids": body.server_ids }),
    )
    .await;
    Ok(Json(find(&state, id).await?))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResellerPriceBody {
    /// Wholesale price: millionths of a currency unit per resource unit
    /// (128 MiB) per hour. `2500` is 0.0025 per unit-hour.
    unit_price_micros: i64,
}

/// Opens the pool to a reseller, or changes the wholesale price the
/// reseller pays there (from the next metered hour).
#[utoipa::path(
    put,
    operation_id = "setPoolReseller",
    path = "/api/pools/{id}/resellers/{reseller_id}",
    tag = "pools",
    params(
        ("id" = Uuid, Path, description = "Pool"),
        ("reseller_id" = Uuid, Path, description = "Reseller account"),
    ),
    request_body = ResellerPriceBody,
    responses(
        (status = 200, description = "Updated pool", body = Pool),
        (status = 400, description = "Not a reseller, or a price out of range"),
        (status = 403, description = "Missing pools:manage"),
        (status = 404, description = "No such pool"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn set_reseller(
    Require { principal, .. }: Require<perm::PoolsManage>,
    State(state): State<AppState>,
    Path((id, reseller_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<ResellerPriceBody>,
) -> ApiResult<Json<Pool>> {
    let pool = find(&state, id).await?;
    validate_price_micros(body.unit_price_micros).map_err(ApiError::BadRequest)?;
    let reseller = db::accounts::load(&state.db, reseller_id)
        .await?
        .filter(|account| account.kind == AccountKind::Reseller)
        .ok_or_else(|| ApiError::BadRequest("reseller not found".into()))?;
    let previous =
        db::pools::upsert_reseller(&state.db, id, reseller.id, body.unit_price_micros).await?;
    audit(
        &state,
        &principal,
        "set_wholesale_price",
        &pool.name,
        serde_json::json!({
            "pool_id": id,
            "reseller_id": reseller.id,
            "unit_price_micros": body.unit_price_micros,
            "previous_unit_price_micros": previous,
        }),
    )
    .await;
    Ok(Json(find(&state, id).await?))
}

/// Closes the pool to a reseller and takes it out of the reseller's plans.
/// Services already placed stay and keep being metered.
async fn remove_reseller(
    Require { principal, .. }: Require<perm::PoolsManage>,
    State(state): State<AppState>,
    Path((id, reseller_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Pool>> {
    let pool = find(&state, id).await?;
    if !db::pools::remove_reseller(&state.db, id, reseller_id).await? {
        return Err(ApiError::NotFound(
            "the pool is not open to this reseller".into(),
        ));
    }
    audit(
        &state,
        &principal,
        "remove_pool_reseller",
        &pool.name,
        serde_json::json!({ "pool_id": id, "reseller_id": reseller_id }),
    )
    .await;
    Ok(Json(find(&state, id).await?))
}
