pub mod access;
pub mod admin;
pub mod api_keys;
pub mod auth;
pub mod backup_schedules;
pub mod backups;
pub mod billing;
pub mod compose_projects;
pub mod cron;
pub mod customers;
pub mod database_services;
pub mod databases;
pub mod deploy_tokens;
pub mod domain_options;
pub mod environments;
pub mod firewall;
pub mod github_apps;
pub mod health;
pub mod mcp;
pub mod metrics;
pub mod notifications;
pub mod observability;
pub mod openapi;
pub mod plans;
pub mod pools;
pub mod previews;
pub mod projects;
pub mod registries;
pub mod scheduled_jobs;
pub mod servers;
pub mod service_resources;
pub mod shared_network;
pub mod sites;
pub mod templates;
pub mod terminal;
pub mod tls;
pub mod webhooks;

use crate::state::AppState;
use axum::Router;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .nest("/api/auth", auth::router())
        .nest("/api/sites", sites::router())
        .nest("/api/databases", databases::router())
        .nest("/api/database-services", database_services::router())
        .nest("/api/mcp", mcp::router())
        .nest("/api/cron", cron::router())
        .nest("/api/projects", projects::router())
        .nest("/api/compose-projects", compose_projects::router())
        .nest("/api/deploy-tokens", deploy_tokens::router())
        .nest("/api/scheduled-jobs", scheduled_jobs::preview_router())
        .nest("/api/observability", observability::router())
        .nest("/api/metrics", metrics::router())
        .nest("/api/notifications", notifications::router())
        .nest("/api/backups", backups::router())
        .nest("/api/registries", registries::router())
        .nest("/api/github-apps", github_apps::router())
        .nest("/api/firewall", firewall::router())
        .nest("/api/tls", tls::router())
        .nest("/api/templates", templates::router())
        .nest("/api/webhooks", webhooks::router())
        .nest("/api/admin", admin::router())
        .nest("/api/access", access::router())
        .nest("/api/api-keys", api_keys::router())
        .nest("/api/servers", servers::router())
        .nest("/api/pools", pools::router())
        .nest("/api/plans", plans::router())
        .nest("/api/customers", customers::router())
        .nest("/api/billing", billing::router())
        .route("/api/openapi.json", axum::routing::get(openapi::serve))
        // `/health` serves Nginx/systemd probes; the SPA calls everything
        // under `/api`, so the same handlers are mounted there too.
        .nest("/health", health::router())
        .nest("/api/health", health::router())
        .layer(TraceLayer::new_for_http())
        .layer(CorsLayer::permissive())
        .with_state(state)
}
#[cfg(test)]
mod admin_tests;
#[cfg(test)]
mod rbac_tests;
#[cfg(test)]
mod reseller_tests;
