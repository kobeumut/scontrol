//! Plans: quota (units, services, projects), usable pools and the retail
//! price a reseller sells to its customers. `plans:manage`.
//!
//! A reseller reaches only its own plans and may name only pools an admin
//! opened to it. An installation admin manages the platform's plans (for
//! the platform's own customers) and can read and correct every reseller's.

use crate::auth::{perm, Principal, Require};
use crate::db;
use crate::db::accounts::Realm;
use crate::db::plans::{Plan, PlanInput};
use crate::error::{ApiError, ApiResult};
use crate::routes::access::{audit, conflict_on_unique};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::{Json, Router};
use panel_core::billing::{is_valid_label, validate_amount_minor, validate_price_micros};
use serde::Deserialize;
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list).post(create))
        .route("/:id", put(update).delete(remove))
}

/// The plans of the caller's tenant (every plan for an installation admin).
#[utoipa::path(
    get,
    operation_id = "listPlans",
    path = "/api/plans",
    tag = "plans",
    responses(
        (status = 200, description = "Plans", body = Vec<Plan>),
        (status = 403, description = "Missing plans:manage"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn list(
    Require { principal, .. }: Require<perm::PlansManage>,
    State(state): State<AppState>,
) -> ApiResult<Json<Vec<Plan>>> {
    Ok(Json(db::plans::list(&state.db, principal.realm()).await?))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlanBody {
    name: String,
    /// Most resource units (128 MiB of memory each) an account may reserve.
    max_units: i32,
    max_services: i32,
    max_projects: i32,
    /// Retail price: millionths of a currency unit per unit per hour.
    #[serde(default)]
    unit_price_micros: i64,
    /// Fixed fee per calendar month, in minor currency units (cents).
    #[serde(default)]
    monthly_fee_minor: i64,
    /// Pools the plan's accounts may place services in.
    #[serde(default)]
    pool_ids: Vec<Uuid>,
}

async fn checked(state: &AppState, tenant: Option<Uuid>, body: &mut PlanBody) -> ApiResult<()> {
    if !is_valid_label(&body.name) {
        return Err(ApiError::BadRequest(
            "a plan name is 1–60 characters".into(),
        ));
    }
    if !(1..=1_000_000).contains(&body.max_units)
        || !(1..=100_000).contains(&body.max_services)
        || !(1..=100_000).contains(&body.max_projects)
    {
        return Err(ApiError::BadRequest(
            "max_units is 1..=1000000; max_services and max_projects are 1..=100000".into(),
        ));
    }
    validate_price_micros(body.unit_price_micros).map_err(ApiError::BadRequest)?;
    validate_amount_minor(body.monthly_fee_minor).map_err(ApiError::BadRequest)?;
    body.pool_ids.sort();
    body.pool_ids.dedup();
    if body.pool_ids.len() > 200 {
        return Err(ApiError::BadRequest("too many pools".into()));
    }
    // A pool that is not open to the tenant does not exist for it.
    if !db::plans::pools_not_allowed(&state.db, tenant, &body.pool_ids)
        .await?
        .is_empty()
    {
        return Err(ApiError::BadRequest("pool not found".into()));
    }
    Ok(())
}

fn input(body: &PlanBody) -> PlanInput<'_> {
    PlanInput {
        name: body.name.trim(),
        max_units: body.max_units,
        max_services: body.max_services,
        max_projects: body.max_projects,
        unit_price_micros: body.unit_price_micros,
        monthly_fee_minor: body.monthly_fee_minor,
        pool_ids: &body.pool_ids,
    }
}

fn describe(plan: &Plan) -> serde_json::Value {
    serde_json::json!({
        "plan_id": plan.id,
        "tenant_id": plan.tenant_id,
        "max_units": plan.max_units,
        "max_services": plan.max_services,
        "max_projects": plan.max_projects,
        "unit_price_micros": plan.unit_price_micros,
        "monthly_fee_minor": plan.monthly_fee_minor,
        "pool_ids": plan.pool_ids,
    })
}

/// The tenant a new plan of this caller belongs to: the caller's reseller,
/// or the platform.
fn own_tenant(principal: &Principal) -> Option<Uuid> {
    match principal.realm() {
        Realm::All => None,
        Realm::Tenant(tenant) => tenant,
    }
}

/// Creates a plan in the caller's tenant.
#[utoipa::path(
    post,
    operation_id = "createPlan",
    path = "/api/plans",
    tag = "plans",
    request_body = PlanBody,
    responses(
        (status = 201, description = "Created", body = Plan),
        (status = 400, description = "A value out of range, or a pool not open to the tenant"),
        (status = 403, description = "Missing plans:manage"),
        (status = 409, description = "Name taken"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn create(
    Require { principal, .. }: Require<perm::PlansManage>,
    State(state): State<AppState>,
    Json(mut body): Json<PlanBody>,
) -> ApiResult<(StatusCode, Json<Plan>)> {
    let tenant = own_tenant(&principal);
    checked(&state, tenant, &mut body).await?;
    let id = db::plans::save(&state.db, tenant, None, input(&body))
        .await
        .map_err(|e| conflict_on_unique(e, "a plan with this name exists"))?
        .ok_or_else(|| ApiError::NotFound("plan not found".into()))?;
    let plan = find(&state, &principal, id).await?;
    audit(
        &state,
        &principal,
        "create_plan",
        &plan.name,
        describe(&plan),
    )
    .await;
    Ok((StatusCode::CREATED, Json(plan)))
}

async fn find(state: &AppState, principal: &Principal, id: Uuid) -> ApiResult<Plan> {
    db::plans::find(&state.db, principal.realm(), id)
        .await?
        .ok_or_else(|| ApiError::NotFound("plan not found".into()))
}

/// Replaces a plan. Quotas apply to new reservations at once (accounts
/// already above a lowered quota keep what they have but cannot grow); a
/// new price applies from the next metered hour.
#[utoipa::path(
    put,
    operation_id = "updatePlan",
    path = "/api/plans/{id}",
    tag = "plans",
    params(("id" = Uuid, Path, description = "Plan")),
    request_body = PlanBody,
    responses(
        (status = 200, description = "Updated", body = Plan),
        (status = 403, description = "Missing plans:manage"),
        (status = 404, description = "No such plan in the caller's tenant"),
    ),
    security(("session" = []), ("api_key" = []))
)]
pub(crate) async fn update(
    Require { principal, .. }: Require<perm::PlansManage>,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(mut body): Json<PlanBody>,
) -> ApiResult<Json<Plan>> {
    let before = find(&state, &principal, id).await?;
    checked(&state, before.tenant_id, &mut body).await?;
    db::plans::save(&state.db, before.tenant_id, Some(id), input(&body))
        .await
        .map_err(|e| conflict_on_unique(e, "a plan with this name exists"))?
        .ok_or_else(|| ApiError::NotFound("plan not found".into()))?;
    let plan = find(&state, &principal, id).await?;
    audit(
        &state,
        &principal,
        "update_plan",
        &plan.name,
        serde_json::json!({ "before": describe(&before), "after": describe(&plan) }),
    )
    .await;
    Ok(Json(plan))
}

async fn remove(
    Require { principal, .. }: Require<perm::PlansManage>,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let plan = find(&state, &principal, id).await?;
    if plan.accounts > 0 {
        return Err(ApiError::Conflict(format!(
            "{} account(s) still hold this plan",
            plan.accounts
        )));
    }
    db::plans::delete(&state.db, plan.tenant_id, id)
        .await
        .map_err(|e| {
            if crate::error::is_still_referenced(&e) {
                ApiError::Conflict("accounts still hold this plan".into())
            } else {
                e.into()
            }
        })?;
    audit(
        &state,
        &principal,
        "delete_plan",
        &plan.name,
        describe(&plan),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}
