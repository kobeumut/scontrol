//! Deciding where a new service runs and what it reserves: the pools its
//! paying account may use, the units it asked for, and a server with room.
//!
//! The account that pays is the owner of the service's project. For a
//! *managed* account (a reseller, a reseller's customer, or anyone holding
//! a plan) a service always reserves memory in whole 128 MiB units with the
//! CPU share that goes with them, and only servers of the account's pools
//! are candidates. Other accounts keep the earlier behaviour: this host
//! unless asked otherwise, no limit unless one is named.
//!
//! This is the friendly half. The database trigger of migration 0026
//! applies the same rules again when the row is written, under a lock, so
//! concurrent requests cannot pass a quota or a server's capacity together.

use crate::db;
use crate::db::accounts::Account;
use crate::db::compose_projects::Allocation;
use crate::db::servers::{Server, LOCAL_SERVER_ID};
use crate::error::{ApiError, ApiResult};
use crate::services::placement::{choose, ineligible_reason, Demand};
use panel_core::billing::cpu_millis_for_units;
use panel_core::resources::{MAX_SERVICE_MEMORY_MB, RESOURCE_UNIT_MB};
use panel_core::types::ComposeSource;
use sqlx::PgPool;
use uuid::Uuid;

/// What a create request says about placement and size.
#[derive(Debug, Clone, Copy, Default)]
pub struct Wish {
    pub server_id: Option<Uuid>,
    pub pool_id: Option<Uuid>,
    pub auto_place: bool,
    /// Memory in MiB, a multiple of 128.
    pub memory_mb: Option<u32>,
}

/// The account that pays for services of `environment_id`, or of the
/// creator's default project when there is none.
pub async fn paying_account(
    db: &PgPool,
    environment_id: Option<Uuid>,
    creator: Uuid,
) -> ApiResult<Account> {
    let owner = match environment_id {
        Some(id) => db::accounts::owner_of_environment(db, id)
            .await?
            .ok_or_else(|| ApiError::BadRequest("environment not found".into()))?,
        None => creator,
    };
    db::accounts::load(db, owner)
        .await?
        .ok_or_else(|| ApiError::BadRequest("the project's owner no longer exists".into()))
}

fn checked_memory(memory_mb: u32) -> ApiResult<u32> {
    if memory_mb == 0
        || !memory_mb.is_multiple_of(RESOURCE_UNIT_MB)
        || memory_mb > MAX_SERVICE_MEMORY_MB
    {
        return Err(ApiError::BadRequest(format!(
            "memory must be a multiple of {RESOURCE_UNIT_MB} MiB, at most {MAX_SERVICE_MEMORY_MB} MiB"
        )));
    }
    Ok(memory_mb)
}

/// The server and reservation for a new service paid by `account`.
pub async fn plan(
    db: &PgPool,
    account: &Account,
    source: &ComposeSource,
    wish: Wish,
) -> ApiResult<Allocation> {
    let settings = db::billing::settings(db).await?;
    let cpu_per_unit = u32::try_from(settings.cpu_millis_per_unit).unwrap_or(100);
    // A static site runs no container: nothing to reserve.
    let is_static = matches!(source, ComposeSource::Static(_));
    let memory_mb = match (is_static, wish.memory_mb, account.is_managed()) {
        (true, _, _) => None,
        (false, Some(memory), _) => Some(checked_memory(memory)?),
        (false, None, true) => {
            Some(u32::try_from(settings.default_units).unwrap_or(2) * RESOURCE_UNIT_MB)
        }
        (false, None, false) => None,
    };
    let cpu_millis = memory_mb.map(|mb| cpu_millis_for_units(mb / RESOURCE_UNIT_MB, cpu_per_unit));
    let demand = Demand {
        needs_docker: !is_static,
        memory_mb,
        cpu_millis,
    };
    let servers = db::servers::list(db).await?;
    let server_id = if account.is_managed() {
        place_managed(db, account, &servers, &demand, wish).await?
    } else {
        place_unmanaged(&servers, &demand, wish)?
    };
    Ok(Allocation {
        server_id,
        memory_mb,
        cpu_millis,
    })
}

async fn place_managed(
    db: &PgPool,
    account: &Account,
    servers: &[Server],
    demand: &Demand,
    wish: Wish,
) -> ApiResult<Uuid> {
    if account.allocation_blocked {
        return Err(ApiError::Conflict(
            "the credit limit of this account is reached; no new resources can be reserved".into(),
        ));
    }
    let pools = db::pools::accessible_pool_ids(db, account.id).await?;
    if pools.is_empty() {
        return Err(ApiError::Conflict(
            "this account has no plan with a server pool yet".into(),
        ));
    }
    if let Some(pool) = wish.pool_id {
        // A pool the account cannot use does not exist for it.
        if !pools.contains(&pool) {
            return Err(ApiError::BadRequest("pool not found".into()));
        }
    }
    let candidates: Vec<Server> = servers
        .iter()
        .filter(|s| {
            s.pool_id.is_some_and(|pool| {
                pools.contains(&pool) && wish.pool_id.is_none_or(|wanted| wanted == pool)
            })
        })
        .cloned()
        .collect();
    if let Some(id) = wish.server_id {
        let server = candidates
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| ApiError::BadRequest("server not found".into()))?;
        return match ineligible_reason(server, demand) {
            Some(reason) => Err(ApiError::Conflict(reason)),
            None => Ok(server.id),
        };
    }
    choose(&candidates, demand)
        .map(|server| server.id)
        .ok_or_else(|| {
            ApiError::Conflict(match demand.memory_mb {
                Some(memory) => format!(
                    "no server in your pools has {} free units ({memory} MiB)",
                    memory / RESOURCE_UNIT_MB
                ),
                None => "no server in your pools can take this service".into(),
            })
        })
}

/// The earlier rule, now capacity-aware: the requested server if it can
/// take the service; with `auto_place` (or a pool) the eligible server with
/// the most free capacity; otherwise this host, or the best eligible server
/// when this host is draining or full. Never a remote server the request
/// did not ask for while this host can take the service.
fn place_unmanaged(servers: &[Server], demand: &Demand, wish: Wish) -> ApiResult<Uuid> {
    if let Some(id) = wish.server_id {
        let server = servers
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| ApiError::BadRequest("server not found".into()))?;
        return match ineligible_reason(server, demand) {
            Some(reason) => Err(ApiError::Conflict(reason)),
            None => Ok(server.id),
        };
    }
    if let Some(pool) = wish.pool_id {
        let candidates: Vec<Server> = servers
            .iter()
            .filter(|s| s.pool_id == Some(pool))
            .cloned()
            .collect();
        if candidates.is_empty() {
            return Err(ApiError::BadRequest("pool not found".into()));
        }
        return choose(&candidates, demand)
            .map(|server| server.id)
            .ok_or_else(|| {
                ApiError::Conflict("no server in that pool can take this service".into())
            });
    }
    if !wish.auto_place {
        let local = servers.iter().find(|s| s.id == LOCAL_SERVER_ID);
        if local.is_some_and(|l| ineligible_reason(l, demand).is_none()) {
            return Ok(LOCAL_SERVER_ID);
        }
    }
    choose(servers, demand)
        .map(|server| server.id)
        .ok_or_else(|| ApiError::Conflict("no server can take this service".into()))
}
