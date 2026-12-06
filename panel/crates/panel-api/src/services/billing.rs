//! The usage collector: turns the allocation history
//! (`service_allocations`, kept by a database trigger) into one
//! `usage_records` row per service and hour.
//!
//! It is idempotent and survives restarts. `billing_settings.metered_through`
//! is the cursor; each hour is metered in its own transaction that locks
//! the cursor row, writes the hour's rows (`ON CONFLICT DO NOTHING` on the
//! primary key `(service_id, hour)`) and advances the cursor together. A
//! panel that was down for a day meters the missed hours when it starts,
//! from the same history, so nothing is lost or counted twice. Two panel
//! processes cannot meter the same hour: the second waits on the row lock
//! and then finds the cursor moved.
//!
//! What is billed: the units a service has **reserved**, for as long as the
//! service exists, whether its containers run or are stopped. A stopped
//! service still holds its place in its server's capacity and in its
//! owner's quota; deleting it (or scaling it down) is what ends the charge.
//!
//! Prices are read when an hour is metered: the plan the owner holds and
//! the reseller's wholesale price in the pool the reservation was made in
//! (kept on the reservation; closing the pool to the reseller or moving the
//! server out of it does not end the charge). A price change
//! applies from the next metered hour and never rewrites recorded hours.

use crate::db;
use chrono::{DateTime, Duration, Utc};
use panel_core::billing::{charge_micros, hour_floor, overlap_seconds, Month};
use sqlx::PgPool;
use std::collections::BTreeMap;
use uuid::Uuid;

/// Most hours metered by one call, so a long outage is caught up in steps.
const MAX_HOURS_PER_PASS: u32 = 24 * 14;
const TICK: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(sqlx::FromRow)]
struct Span {
    service_id: Uuid,
    service_slug: String,
    owner_user_id: Uuid,
    server_id: Uuid,
    units: i32,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    tenant_id: Option<Uuid>,
    plan_id: Option<Uuid>,
    retail_price_micros: Option<i64>,
    pool_id: Option<Uuid>,
    wholesale_price_micros: Option<i64>,
}

struct HourUsage {
    span: Span,
    unit_seconds: i64,
}

/// Meters every closed hour up to `now`. Returns how many hours it wrote.
pub async fn meter_due(pool: &PgPool, now: DateTime<Utc>) -> anyhow::Result<u32> {
    let limit = hour_floor(now);
    let mut metered = 0;
    while metered < MAX_HOURS_PER_PASS {
        if !meter_next_hour(pool, limit).await? {
            break;
        }
        metered += 1;
    }
    if metered > 0 {
        for account in db::billing::accounts_to_refresh(pool).await? {
            db::billing::refresh_block(pool, account).await?;
        }
    }
    Ok(metered)
}

/// Meters the hour at the cursor if it ended by `limit`. False when there
/// is nothing to do.
async fn meter_next_hour(pool: &PgPool, limit: DateTime<Utc>) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    let cursor: DateTime<Utc> =
        sqlx::query_scalar("SELECT metered_through FROM billing_settings FOR UPDATE")
            .fetch_one(&mut *tx)
            .await?;
    let hour = hour_floor(cursor);
    let hour_end = hour + Duration::hours(1);
    if hour_end > limit {
        return Ok(false);
    }
    let spans: Vec<Span> = sqlx::query_as(
        "SELECT a.service_id, a.service_slug, a.owner_user_id, a.server_id, a.units,
                a.started_at, a.ended_at,
                user_tenant(a.owner_user_id) AS tenant_id,
                u.plan_id, pl.unit_price_micros AS retail_price_micros,
                a.pool_id, pr.unit_price_micros AS wholesale_price_micros
         FROM service_allocations a
         LEFT JOIN users u ON u.id = a.owner_user_id
         LEFT JOIN plans pl ON pl.id = u.plan_id
         -- By the pool the reservation was made in, closed or not: a
         -- server that left the pool, or a pool closed to the reseller,
         -- does not make what already runs there free.
         LEFT JOIN pool_resellers pr
                ON pr.pool_id = a.pool_id AND pr.reseller_id = user_tenant(a.owner_user_id)
         WHERE a.started_at < $2 AND (a.ended_at IS NULL OR a.ended_at > $1)
         ORDER BY a.service_id, a.started_at",
    )
    .bind(hour)
    .bind(hour_end)
    .fetch_all(&mut *tx)
    .await?;

    // A service scaled within the hour has several spans; they add up.
    let mut usage: BTreeMap<Uuid, HourUsage> = BTreeMap::new();
    for span in spans {
        let seconds = overlap_seconds(span.started_at, span.ended_at, hour);
        let unit_seconds = seconds * i64::from(span.units);
        match usage.get_mut(&span.service_id) {
            Some(entry) => {
                entry.unit_seconds += unit_seconds;
                entry.span = span;
            }
            None => {
                usage.insert(span.service_id, HourUsage { span, unit_seconds });
            }
        }
    }
    for HourUsage { span, unit_seconds } in usage.into_values() {
        if unit_seconds == 0 {
            continue;
        }
        // A reseller pays wholesale for what it runs itself and charges
        // itself nothing; a customer pays its plan's price.
        let own = span.tenant_id == Some(span.owner_user_id);
        let retail_price = if own {
            0
        } else {
            span.retail_price_micros.unwrap_or(0)
        };
        let wholesale_price = span.wholesale_price_micros.unwrap_or(0);
        sqlx::query(
            "INSERT INTO usage_records
                 (service_id, hour, service_slug, owner_user_id, tenant_id, plan_id, pool_id,
                  server_id, unit_seconds, retail_price_micros, wholesale_price_micros,
                  retail_micros, wholesale_micros)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
             ON CONFLICT (service_id, hour) DO NOTHING",
        )
        .bind(span.service_id)
        .bind(hour)
        .bind(&span.service_slug)
        .bind(span.owner_user_id)
        .bind(span.tenant_id)
        .bind(span.plan_id)
        .bind(span.pool_id)
        .bind(span.server_id)
        .bind(unit_seconds)
        .bind(retail_price)
        .bind(wholesale_price)
        .bind(charge_micros(unit_seconds, retail_price))
        .bind(charge_micros(unit_seconds, wholesale_price))
        .execute(&mut *tx)
        .await?;
    }
    // The first hour of a month charges that month's fixed fees.
    if hour == Month::of(hour).start() {
        sqlx::query(
            "INSERT INTO monthly_charges
                 (user_id, month, tenant_id, plan_id, plan_name, amount_minor)
             SELECT u.id, $1, user_tenant(u.id), pl.id, pl.name, pl.monthly_fee_minor
             FROM users u JOIN plans pl ON pl.id = u.plan_id
             WHERE pl.monthly_fee_minor > 0
             ON CONFLICT (user_id, month) DO NOTHING",
        )
        .bind(Month::of(hour).first_day())
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE billing_settings SET metered_through = $1")
        .bind(hour_end)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Runs the collector until the process ends.
pub fn start(pool: PgPool) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            match meter_due(&pool, Utc::now()).await {
                Ok(0) => {}
                Ok(hours) => tracing::info!(hours, "metered usage"),
                Err(error) => tracing::error!(%error, "usage metering failed"),
            }
        }
    });
}
