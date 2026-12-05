pub mod accounts;
pub mod api_keys;
pub mod audit;
pub mod backup_schedules;
pub mod backups;
pub mod billing;
pub mod compose_projects;
pub mod cron;
pub mod database_services;
pub mod databases;
pub mod deploy_tokens;
pub mod firewall;
pub mod github_apps;
pub mod metrics;
pub mod notifications;
pub mod observability;
pub mod plans;
pub mod pools;
pub mod previews;
pub mod projects;
pub mod rbac;
pub mod registries;
pub mod scheduled_jobs;
pub mod servers;
pub mod sites;
pub mod users;

pub use sqlx::PgPool;

pub async fn connect(database_url: &str) -> anyhow::Result<PgPool> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(10)
        .connect(database_url)
        .await?;
    Ok(pool)
}

pub async fn run_migrations(pool: &PgPool) -> anyhow::Result<()> {
    sqlx::migrate!("./migrations").run(pool).await?;
    rbac::sync_catalog(pool).await?;
    Ok(())
}
