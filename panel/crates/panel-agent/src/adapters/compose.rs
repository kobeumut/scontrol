//! Dokploy-inspired, Compose-project deployment adapter.
//!
//! This is deliberately not a general `docker run` control surface. Each
//! deployment has a stable, validated project slug and an isolated directory:
//! `<docker_projects_root>/<slug>/`. The agent accepts only a Git source or
//! raw Compose YAML, keeps the write-only environment in a 0600 file outside
//! the source tree, applies a conservative Compose policy, and invokes Docker
//! with a fixed argv vector.
//!
//! Layout of a project directory (mode 0700):
//!
//! ```text
//! code/                     checked-out Git source or raw Compose file
//! env                       0600 merged environment file (`--env-file`)
//! env.masked                0600 overridden inherited values, masked in logs
//! env.run-<uuid>            static builds only: 0600 copy of `env` in the
//!                           unquoted `docker run --env-file` format, removed
//!                           when the build ends
//! scontrol.override.yml     generated loopback port publishing for domains
//!                           and resource limits of ephemeral projects
//! .scontrol-ephemeral       marker: a pull request preview, whose named
//!                           volumes are removed with the project
//! .scontrol-compose-path    Compose file path relative to code/
//! domains.json              domains whose vhosts this project owns
//! logs/<deployment>.log     streamed, redacted, bounded deployment logs
//! deploy_key, known_hosts,  private Git access (see `git_auth`)
//! git-credentials
//! build/                    builder output that is not an image (Railpack plan)
//! static-release            static sites only: the release being served
//! db.env                    database services: 0600 generated credentials
//! redis.conf                Redis services: 0400 config holding the password
//! exposure.json             database services: applied outside access
//! jobs/<id>/                scheduled job definition, run records and logs
//!                           (see `scheduled_jobs`)
//! ```
//!
//! A database service (`ComposeSource::Database`) is rendered from a vetted
//! template: the port is published on `127.0.0.1` only, data lives in a
//! named volume, and credentials come from `db.env` (see
//! `panel_core::database_services`).
//!
//! A static site (`ComposeSource::Static`) runs no container: its files are
//! copied into `<static_sites_root>/<slug>/releases/<deployment>/`, which the
//! generated Nginx vhost serves directly.

use super::db_exposure;
use super::deploy_log::{self, maskable_secrets, redact, DeployLog};
use super::docker_config;
use super::exec::{
    follow_lines, run, run_allow_nonzero, run_allow_nonzero_within, run_streamed,
    run_with_stdin_env,
};
use super::git_auth;
use super::nginx::{self, VhostTarget};
use super::releases;
use super::vhost_secrets;
use crate::config::AgentConfig;
use panel_core::adapters::{
    ComposeProjectActionParams, ComposeProjectLogsParams, DeployComposeProjectParams,
    DeploymentLogParams, FollowComposeLogsParams, LogLines, RemoveComposeProjectParams,
    WriteComposeEnvironmentParams, LOG_LINES_CAPACITY,
};
use panel_core::database_services::{SharedNetwork, SHARED_NETWORK_KEY};
use panel_core::error::{CoreError, CoreResult};
use panel_core::previews::{ResourceLimits, PREVIEW_PIDS_LIMIT};
use panel_core::types::{
    validate, ApplicationBuild, ApplicationSpec, ComposeDeployOutcome, ComposeDomainBinding,
    ComposeServiceInfo, ComposeSource, DatabaseDeployment, DatabaseServiceSpec, DeploymentLogChunk,
    StaticSiteSpec, DATABASE_SERVICE_NAME, MAX_MERGED_ENV_VARS,
};
use serde_yaml::Value as Yaml;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

const DEFAULT_COMPOSE_FILE: &str = "docker-compose.yml";
/// Generated Compose file for a Dockerfile application, inside the checkout
/// so the build context resolves relative to the repository root.
const APPLICATION_COMPOSE_FILE: &str = ".scontrol-app.yml";
const ENV_FILE: &str = "env";
const ENV_FORMAT_PREFIX: &str = "# scontrol-env-format:";
const ENV_FORMAT: &str = "# scontrol-env-format: 1";
/// Overridden inherited values (0600), read only to mask them in logs.
const MASKED_VALUES_FILE: &str = "env.masked";
/// The environment for `docker run --env-file` (static builds), which takes
/// every value literally and so must not see Compose quoting.
const RUN_ENV_FILE: &str = "env.run";
const OVERRIDE_FILE: &str = "scontrol.override.yml";
/// Generated credentials of a database service (0600), the last `env_file`.
const DATABASE_ENV_FILE: &str = "db.env";
/// Redis configuration holding the password, mounted as a Compose secret.
const REDIS_CONFIG_FILE: &str = "redis.conf";
/// Where the Redis secret appears inside the container.
const REDIS_SECRET_NAME: &str = "redis_conf";
/// UID and GID of the `redis` user in the official images; the server reads
/// its config after dropping root, so the 0400 file must belong to it.
const REDIS_CONTAINER_UID: u32 = 999;
const COMPOSE_PATH_MARKER: &str = ".scontrol-compose-path";
const DOMAINS_FILE: &str = "domains.json";
/// Present only for static sites; holds the deployment ID being served.
const STATIC_MARKER: &str = "static-release";
/// Present in the root of an ephemeral (pull request preview) project.
const EPHEMERAL_MARKER: &str = ".scontrol-ephemeral";
/// Static releases kept per site, the served one included.
const STATIC_RELEASES_RETAINED: usize = 3;
const MAX_DOMAIN_BINDINGS: usize = 32;
const GIT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const CERTBOT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const PROJECT_ID_FILE: &str = ".scontrol-project-id";

// Weak entries avoid retaining a lock for every project ever seen. The slug
// lock fences separate RPC connections, including abandoned timed-out requests.
type ProjectLocks = std::collections::HashMap<PathBuf, std::sync::Weak<tokio::sync::Mutex<()>>>;
static PROJECT_LOCKS: once_cell::sync::Lazy<tokio::sync::Mutex<ProjectLocks>> =
    once_cell::sync::Lazy::new(|| tokio::sync::Mutex::new(ProjectLocks::new()));

async fn project_guard(root: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    let mut locks = PROJECT_LOCKS.lock().await;
    locks.retain(|_, lock| lock.strong_count() > 0);
    let lock = locks
        .get(root)
        .and_then(std::sync::Weak::upgrade)
        .unwrap_or_else(|| {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            locks.insert(root.to_path_buf(), Arc::downgrade(&lock));
            lock
        });
    drop(locks);
    lock.lock_owned().await
}

async fn project_owner(root: &Path) -> CoreResult<Option<uuid::Uuid>> {
    match tokio::fs::read_to_string(root.join(PROJECT_ID_FILE)).await {
        Ok(id) => uuid::Uuid::parse_str(id.trim())
            .map(Some)
            .map_err(|_| CoreError::Validation("invalid project incarnation marker".into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CoreError::Io(format!("reading project incarnation: {e}"))),
    }
}

async fn prepare_incarnation(cfg: &AgentConfig, root: &Path, id: uuid::Uuid) -> CoreResult<()> {
    match tokio::fs::metadata(
        cfg.docker_projects_root
            .join(".removed")
            .join(id.to_string()),
    )
    .await
    {
        Ok(_) => {
            return Err(CoreError::Cancelled(
                "project incarnation was removed".into(),
            ))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(CoreError::Io(e.to_string())),
    }
    if project_owner(root).await?.is_some_and(|owner| owner != id) {
        return Err(CoreError::Validation(
            "project slug belongs to another incarnation".into(),
        ));
    }
    create_private_dir(root).await?;
    tokio::fs::write(root.join(PROJECT_ID_FILE), id.to_string())
        .await
        .map_err(|e| CoreError::Io(format!("recording project incarnation: {e}")))
}

/// Called only with the slug lock. A stale removal is an idempotent no-op.
async fn fence_removal(
    cfg: &AgentConfig,
    root: &Path,
    expected: Option<uuid::Uuid>,
) -> CoreResult<bool> {
    let Some(expected) = expected else {
        return Ok(true);
    };
    let owner = project_owner(root).await?;
    if owner.is_none() {
        // A first removal may adopt a pre-upgrade/pre-deployment directory.
        // A repeated old removal must NOT adopt a new, not-yet-deployed slug.
        match tokio::fs::metadata(
            cfg.docker_projects_root
                .join(".removed")
                .join(expected.to_string()),
        )
        .await
        {
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(CoreError::Io(e.to_string())),
        }
        if root.exists() {
            prepare_incarnation(cfg, root, expected).await?;
        }
    }
    let tombstones = cfg.docker_projects_root.join(".removed");
    create_private_dir(&tombstones).await?;
    tokio::fs::write(tombstones.join(expected.to_string()), b"")
        .await
        .map_err(|e| CoreError::Io(format!("fencing removed project: {e}")))?;
    Ok(owner.is_none_or(|owner| owner == expected))
}

pub async fn deploy(
    cfg: &AgentConfig,
    params: DeployComposeProjectParams,
    cancel: watch::Receiver<bool>,
) -> CoreResult<ComposeDeployOutcome> {
    validate_project_params(&params)?;
    let root = project_root(cfg, &params.project_slug);
    let _lifecycle = project_guard(&root).await;
    prepare_incarnation(cfg, &root, params.project_id).await?;

    let env_path = root.join(ENV_FILE);
    adopt_legacy_env_file(&root, &env_path).await;
    let mut secrets = environment_secrets(&root).await?;
    secrets.extend(git_auth::stored_secrets(&root).await);
    secrets.extend(docker_config::stored_secrets(&root).await);
    secrets.extend(params.git_credentials.iter().map(|c| c.token.clone()));
    if let Some(database) = &params.database {
        secrets.extend(database.credentials.secrets());
    }
    let mut log = DeployLog::create(
        &root.join("logs"),
        params.deployment_id,
        cfg.deployment_log_max_bytes,
        secrets,
        cancel,
    )
    .await?;

    let result = match &params.source {
        ComposeSource::Static(spec) => deploy_static(cfg, &params, spec, &root, &mut log).await,
        _ => deploy_steps(cfg, &params, &root, &env_path, &mut log).await,
    }
    .map(|mut outcome| {
        for warning in &mut outcome.warnings {
            *warning = redact(warning, log.secrets());
        }
        outcome
    })
    .map_err(|error| deploy_log::redact_error(error, log.secrets()));
    // Registry logins live only for the deployment, whatever its outcome.
    tokio::fs::remove_dir_all(docker_config::config_dir(&root))
        .await
        .ok();
    git_auth::clear_ephemeral(&root).await;
    match &result {
        Ok(outcome) => {
            for warning in &outcome.warnings {
                log.step(&format!("warning: {warning}")).await.ok();
            }
            log.step("deployment finished").await.ok();
        }
        Err(CoreError::Cancelled(_)) => {
            log.step("deployment cancelled").await.ok();
        }
        Err(error) => {
            log.step(&format!("deployment failed: {error}")).await.ok();
        }
    }
    deploy_log::prune(&root.join("logs"), cfg.deployment_logs_retained)
        .await
        .ok();
    result
}

async fn deploy_steps(
    cfg: &AgentConfig,
    params: &DeployComposeProjectParams,
    root: &Path,
    env_path: &Path,
    log: &mut DeployLog,
) -> CoreResult<ComposeDeployOutcome> {
    let code_dir = root.join("code");
    let (compose_path, commit_sha) = match &params.rollback {
        Some(target) => {
            let path =
                releases::prepare_rollback(root, &code_dir, &params.project_slug, target, log)
                    .await?;
            (path, None)
        }
        None => {
            log.step("preparing source").await?;
            materialize_source(cfg, params, root, &code_dir, log).await?
        }
    };
    ensure_inside(&code_dir, &compose_path).await?;
    let agent_files = [
        env_path.to_path_buf(),
        root.join(DATABASE_ENV_FILE),
        root.join(REDIS_CONFIG_FILE),
    ];
    let compose = validate_compose_file(&compose_path, &code_dir, &agent_files).await?;
    if params.ephemeral {
        ephemeral_policy(&compose)?;
    }
    check_bindings_against_compose(&compose, &params.domains)?;
    persist_compose_path(root, &code_dir, &compose_path).await?;

    mark_ephemeral(root, params.ephemeral).await?;
    let override_path = root.join(OVERRIDE_FILE);
    let service_names: Vec<String> = compose
        .get("services")
        .and_then(Yaml::as_mapping)
        .map(|services| {
            services
                .keys()
                .filter_map(Yaml::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let shared = match &params.shared_network {
        Some(_) if params.ephemeral => {
            return Err(CoreError::Validation(
                "previews cannot join an environment network".into(),
            ))
        }
        Some(network) => {
            network.validate().map_err(CoreError::Validation)?;
            let services = shared_network_targets(&compose)?;
            if services.is_empty() {
                None
            } else {
                log.step(&format!("attaching services to network {}", network.name))
                    .await?;
                ensure_shared_network(&network.name).await?;
                Some(SharedOverride { network, services })
            }
        }
        None => None,
    };
    // A shared reservation is split among the services, one container each.
    let limits = match (&params.resource_limits, params.limits_shared) {
        (Some(total), true) => {
            single_container_policy(&compose)?;
            Some(
                total
                    .split(service_names.len())
                    .map_err(CoreError::Validation)?,
            )
        }
        (limits, _) => *limits,
    };
    let override_body = if params.domains.is_empty()
        && params.resource_limits.is_none()
        && !params.ephemeral
        && shared.is_none()
    {
        let _ = tokio::fs::remove_file(&override_path).await;
        None
    } else {
        let body = render_override(
            &params.domains,
            &service_names,
            limits.as_ref(),
            params.ephemeral,
            shared.as_ref(),
        )?;
        tokio::fs::write(&override_path, &body)
            .await
            .map_err(|e| CoreError::Io(format!("writing Compose override: {e}")))?;
        Some(body)
    };

    let paths = ProjectPaths {
        code_dir,
        compose: compose_path,
        env: Some(env_path.to_path_buf()),
        override_file: override_body.is_some().then_some(override_path),
    };
    // Resolve privately with the same files and process environment as `up`,
    // before any Compose output or diagnostics can reach a log.
    let docker_config = docker_config::config_dir(root)
        .to_string_lossy()
        .into_owned();
    let envs = [("DOCKER_CONFIG", docker_config.as_str())];
    let secrets = tokio::select! {
        result = resolved_environment_secrets(root, &params.project_slug, &paths, &envs) => result?,
        _ = log.cancelled() => return Err(CoreError::Cancelled("deployment cancelled".into())),
    };
    log.extend_secrets(secrets);
    if params.ephemeral {
        check_ephemeral_publications(&params.project_slug, &paths, &params.domains).await?;
    }
    // A builder's image exists only locally; there is nothing to pull.
    let builds_locally = matches!(
        &params.source,
        ComposeSource::Application(spec) if matches!(spec.build, ApplicationBuild::Builder { .. })
    );
    // A rollback only swaps containers: its images are pinned local tags.
    let rollback = params.rollback.is_some();
    let args = compose_up_args(
        &params.project_slug,
        &paths,
        !rollback,
        params.pull_images && !builds_locally && !rollback,
    );
    log.step("starting services with docker compose").await?;
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let timeout = Duration::from_secs(cfg.deploy_timeout_secs.max(60));
    // Pulls use the project's own registry logins, never root's `~/.docker`.
    let code = run_streamed("docker", &refs, &envs, log, timeout).await?;
    if code != 0 {
        return Err(CoreError::External(format!(
            "docker compose up failed (exit code {code}); see the deployment log"
        )));
    }

    let warnings = apply_domains(
        cfg,
        &params.project_slug,
        root,
        &params.domains,
        params.acme_email.as_deref(),
        None,
        log,
    )
    .await?;
    let mut warnings = warnings;
    let keep = cfg.rollback_releases_retained;
    let (snapshot, current) = match &params.rollback {
        Some(target) => {
            if let Err(error) = releases::mark_current(root, target.deployment_id).await {
                warnings.push(format!("marking the release as current failed: {error}"));
            }
            (None, target.deployment_id)
        }
        // Database services are never rolled back: an older engine image
        // may not read data a newer one has written.
        None if matches!(params.source, ComposeSource::Database(_)) || keep == 0 => {
            (None, params.deployment_id)
        }
        None => {
            let snapshot = record_release(
                params,
                root,
                &paths,
                &compose,
                override_body.as_deref(),
                log,
            )
            .await;
            match snapshot {
                Ok(snapshot) => (Some(snapshot), params.deployment_id),
                Err(error) => {
                    warnings.push(format!(
                        "rollback to this deployment is unavailable: {error}"
                    ));
                    (None, params.deployment_id)
                }
            }
        }
    };
    let retained_releases = if keep == 0 {
        Vec::new()
    } else {
        releases::prune(root, &params.project_slug, current, keep).await
    };
    let services = list_services_for(cfg, &params.project_slug).await?;
    Ok(ComposeDeployOutcome {
        services,
        commit_sha,
        warnings,
        snapshot,
        retained_releases,
    })
}

/// Pins the images of a successful deployment and records its release.
async fn record_release(
    params: &DeployComposeProjectParams,
    root: &Path,
    paths: &ProjectPaths,
    compose: &Yaml,
    override_body: Option<&str>,
    log: &mut DeployLog,
) -> CoreResult<panel_core::types::DeploymentSnapshot> {
    let compose_body = tokio::fs::read_to_string(&paths.compose)
        .await
        .map_err(|e| CoreError::Io(format!("reading deployed Compose file: {e}")))?;
    let compose_path = paths
        .compose
        .strip_prefix(&paths.code_dir)
        .map_err(|_| CoreError::Validation("Compose path escaped project code directory".into()))?
        .to_string_lossy()
        .into_owned();
    let mut containers = Vec::new();
    if let Some(services) = compose.get("services").and_then(Yaml::as_mapping) {
        for name in services.keys().filter_map(Yaml::as_str) {
            let ids = service_container_ids(&params.project_slug, paths, name).await?;
            containers.push((name.to_string(), ids.into_iter().next()));
        }
    }
    let env_keys = read_environment(&root.join(ENV_FILE))
        .await?
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    releases::record(
        releases::DeployedRelease {
            slug: &params.project_slug,
            deployment_id: params.deployment_id,
            root,
            compose_path: &compose_path,
            compose_body: &compose_body,
            compose,
            override_body,
            env_keys,
            containers,
        },
        log,
    )
    .await
}

/// Replaces the project's environment file; the next deployment uses it.
pub async fn write_project_environment(
    cfg: &AgentConfig,
    params: WriteComposeEnvironmentParams,
) -> CoreResult<()> {
    if !validate::is_valid_project_slug(&params.project_slug) {
        return Err(CoreError::Validation(format!(
            "invalid project slug: {}",
            params.project_slug
        )));
    }
    validate_environment(&params.environment)?;
    validate_masked_values(&params.masked_values)?;
    let root = project_root(cfg, &params.project_slug);
    create_private_dir(&root).await?;
    write_environment(&root.join(ENV_FILE), &params.environment).await?;
    write_private_file(
        &root.join(MASKED_VALUES_FILE),
        &params
            .masked_values
            .iter()
            .map(|value| format!("{value}\n"))
            .collect::<String>(),
    )
    .await
}

/// Every environment value of the project, including overridden inherited
/// ones, for masking in deployment and container logs.
pub(crate) async fn environment_secrets(root: &Path) -> CoreResult<Vec<String>> {
    let mut secrets: Vec<String> = read_environment(&root.join(ENV_FILE))
        .await?
        .into_iter()
        .map(|(_, value)| value)
        .collect();
    if root.join(DATABASE_ENV_FILE).is_file() {
        secrets.extend(
            read_environment(&root.join(DATABASE_ENV_FILE))
                .await?
                .into_iter()
                .map(|(_, value)| value),
        );
    }
    match tokio::fs::read_to_string(root.join(MASKED_VALUES_FILE)).await {
        Ok(body) => secrets.extend(body.lines().map(str::to_string)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(CoreError::Io(format!("reading masked values: {e}"))),
    }
    Ok(secrets)
}

/// Capture Compose's own interpolation and service env-file results. Never
/// stream config output: even a failed config can put secrets in stderr.
/// Keep original/inherited masks as well as effective and multiline values.
pub(crate) async fn resolved_environment_secrets(
    root: &Path,
    slug: &str,
    paths: &ProjectPaths,
    envs: &[(&str, &str)],
) -> CoreResult<Vec<String>> {
    let mut secrets = environment_secrets(root).await?;
    let environment = private_compose_config(slug, paths, envs, &["--environment"]).await?;
    for line in environment.lines() {
        if is_agent_process_variable(line) {
            continue;
        }
        // Continuations of multiline values have no key; retain them too.
        secrets.push(
            line.split_once('=')
                .map_or(line, |(_, value)| value)
                .to_string(),
        );
        secrets.push(line.to_string());
    }
    let model = private_compose_config(slug, paths, envs, &["--format", "json"]).await?;
    let model: serde_json::Value = serde_json::from_str(&model)
        .map_err(|_| CoreError::External("cannot decode private Compose configuration".into()))?;
    if let Some(services) = model.get("services").and_then(serde_json::Value::as_object) {
        for service in services.values() {
            for values in [service.get("environment"), service.pointer("/build/args")]
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_object)
            {
                for value in values.values().filter_map(serde_json::Value::as_str) {
                    secrets.push(value.to_string());
                    // `config` escapes runtime dollars for a subsequent
                    // Compose load. Mask both its export and container form.
                    secrets.push(value.replace("$$", "$"));
                }
            }
        }
    }
    let identifiers = structural_identifiers(slug, &model);
    secrets.retain(|secret| !identifiers.contains(secret.as_str()));
    Ok(maskable_secrets(secrets))
}

/// Whether a `NAME=value` line of `docker compose config --environment` is
/// only the agent's own process environment showing through: that listing
/// is everything Compose can interpolate, so it also carries `PATH`, `HOME`
/// and the variables the Docker CLI sets for its plugins
/// (`DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND=docker`). Masking those turns
/// `docker compose` into `******** compose` in every log. A variable the
/// project's environment file sets is never skipped here (its value differs
/// from the process value, or `environment_secrets` already holds it), and a
/// process variable that a service really uses is still collected from the
/// resolved service environment.
fn is_agent_process_variable(line: &str) -> bool {
    let Some((name, value)) = line.split_once('=') else {
        return false;
    };
    name.starts_with("DOCKER_CLI_PLUGIN_")
        || matches!(name, "COMPOSE_PROJECT_NAME" | "DOCKER_CONFIG")
        || std::env::var(name).is_ok_and(|own| own == value)
}

/// Names Docker prints in every line about the project: its slug, its
/// service names, and the repository names of its images. They are part of
/// the Compose file's structure, not confidential, so a value that merely
/// equals one (`WORDPRESS_DB_USER: wordpress` next to a service called
/// `wordpress`) must not blank the name out of `Container shop-wordpress-1
/// Started` or of the `wordpress-1  |` prefix of the container logs.
fn structural_identifiers(
    slug: &str,
    model: &serde_json::Value,
) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    names.insert(slug.to_string());
    if let Some(services) = model.get("services").and_then(serde_json::Value::as_object) {
        for (name, service) in services {
            names.insert(name.clone());
            let Some(image) = service.get("image").and_then(serde_json::Value::as_str) else {
                continue;
            };
            // `registry:5000/team/app:tag@sha256:…` → `registry:5000/team/app`.
            let repository = image.split('@').next().unwrap_or(image);
            let repository = match repository.rsplit_once(':') {
                Some((head, tag)) if !tag.contains('/') => head,
                _ => repository,
            };
            names.insert(repository.to_string());
            names.extend(repository.split('/').map(str::to_string));
        }
    }
    names
}

async fn private_compose_config(
    slug: &str,
    paths: &ProjectPaths,
    envs: &[(&str, &str)],
    options: &[&str],
) -> CoreResult<String> {
    let mut args = compose_args(slug, paths);
    args.push("config".into());
    args.extend(options.iter().map(|s| s.to_string()));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_with_stdin_env("docker", &refs, envs, b"")
        .await
        .map_err(|_| CoreError::External(
            "cannot resolve Compose environment safely; check the Compose configuration privately".into(),
        ))
}

fn validate_masked_values(values: &[String]) -> CoreResult<()> {
    if values.len() > MAX_MERGED_ENV_VARS
        || values
            .iter()
            .any(|v| v.contains('\0') || v.contains('\n') || v.len() > 16 * 1024)
    {
        return Err(CoreError::Validation("invalid masked values".into()));
    }
    Ok(())
}

pub async fn stop(cfg: &AgentConfig, params: ComposeProjectActionParams) -> CoreResult<()> {
    if validate::is_valid_project_slug(&params.project_slug)
        && static_release(cfg, &params.project_slug).is_some()
    {
        return Err(CoreError::Validation(
            "a static site runs no containers; remove its domains to stop serving it".into(),
        ));
    }
    let paths = existing_project_paths(cfg, &params.project_slug)?;
    let mut args = compose_args(&params.project_slug, &paths);
    args.extend(["stop".into()]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, stdout, stderr) = run_allow_nonzero("docker", &refs).await?;
    write_action_log(
        &project_root(cfg, &params.project_slug),
        &params.project_slug,
        &paths,
        &stdout,
        &stderr,
    )
    .await?;
    if code != 0 {
        return Err(CoreError::External(format!(
            "docker compose stop failed (exit code {code})"
        )));
    }
    Ok(())
}

/// `docker compose start` of the last deployed project model: starts the
/// containers `stop` left behind (environment start). A service whose
/// containers were removed needs a deployment instead; Compose then fails
/// and the error is reported for that service.
pub async fn start(cfg: &AgentConfig, params: ComposeProjectActionParams) -> CoreResult<()> {
    if validate::is_valid_project_slug(&params.project_slug)
        && static_release(cfg, &params.project_slug).is_some()
    {
        return Err(CoreError::Validation(
            "a static site runs no containers to start".into(),
        ));
    }
    let paths = existing_project_paths(cfg, &params.project_slug)?;
    let mut args = compose_args(&params.project_slug, &paths);
    args.extend(["start".into()]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, stdout, stderr) = run_allow_nonzero("docker", &refs).await?;
    write_action_log(
        &project_root(cfg, &params.project_slug),
        &params.project_slug,
        &paths,
        &stdout,
        &stderr,
    )
    .await?;
    if code != 0 {
        return Err(CoreError::External(format!(
            "docker compose start failed (exit code {code})"
        )));
    }
    Ok(())
}

/// `docker compose restart` of the last deployed project model.
pub async fn restart(cfg: &AgentConfig, params: ComposeProjectActionParams) -> CoreResult<()> {
    if validate::is_valid_project_slug(&params.project_slug)
        && static_release(cfg, &params.project_slug).is_some()
    {
        return Err(CoreError::Validation(
            "a static site runs no containers to restart".into(),
        ));
    }
    let paths = existing_project_paths(cfg, &params.project_slug)?;
    let mut args = compose_args(&params.project_slug, &paths);
    args.extend(["restart".into()]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, stdout, stderr) = run_allow_nonzero("docker", &refs).await?;
    write_action_log(
        &project_root(cfg, &params.project_slug),
        &params.project_slug,
        &paths,
        &stdout,
        &stderr,
    )
    .await?;
    if code != 0 {
        return Err(CoreError::External(format!(
            "docker compose restart failed (exit code {code})"
        )));
    }
    Ok(())
}

/// `docker compose stop|start <service>` for one service, used around a
/// volume backup or restore.
pub async fn service_action(
    cfg: &AgentConfig,
    slug: &str,
    action: &str,
    service: &str,
) -> CoreResult<()> {
    if !validate::is_valid_service_name(service) || !matches!(action, "stop" | "start") {
        return Err(CoreError::Validation("invalid service action".into()));
    }
    let paths = existing_project_paths(cfg, slug)?;
    let mut args = compose_args(slug, &paths);
    args.extend([action.to_string(), service.to_string()]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, _, _) = run_allow_nonzero("docker", &refs).await?;
    if code != 0 {
        return Err(CoreError::External(format!(
            "docker compose {action} {service} failed (exit code {code})"
        )));
    }
    Ok(())
}

pub async fn remove(cfg: &AgentConfig, params: RemoveComposeProjectParams) -> CoreResult<()> {
    if !validate::is_valid_project_slug(&params.project_slug) {
        return Err(CoreError::Validation(format!(
            "invalid project slug: {}",
            params.project_slug
        )));
    }
    let root = project_root(cfg, &params.project_slug);
    let _lifecycle = project_guard(&root).await;
    if !fence_removal(cfg, &root, params.expected_project_id).await? {
        return Ok(());
    }
    // Timers of the project's scheduled jobs go first: they would otherwise
    // keep firing into a project that no longer exists.
    super::scheduled_jobs::remove_project_jobs(cfg, &params.project_slug).await?;
    // A database service may be reachable from outside through a stream
    // proxy and firewall rule; close that first.
    db_exposure::clear(cfg, &root, &params.project_slug).await?;
    let static_dir = static_site_dir(cfg, &params.project_slug);
    if root.join(STATIC_MARKER).exists() || static_dir.exists() {
        // A static site: no containers, only vhosts and release files.
        let owned = read_owned_domains(&root).await;
        remove_domains(cfg, &owned).await?;
        for dir in [&static_dir, &root] {
            if dir.exists() {
                tokio::fs::remove_dir_all(dir)
                    .await
                    .map_err(|e| CoreError::Io(format!("removing project files: {e}")))?;
            }
        }
        return Ok(());
    }
    let paths = match existing_project_paths(cfg, &params.project_slug) {
        Ok(paths) => paths,
        // Never deployed: nothing runs, but the environment file or Git
        // credentials may exist, and a later project could reuse the slug.
        Err(CoreError::NotFound(_)) => {
            if root.exists() {
                tokio::fs::remove_dir_all(&root)
                    .await
                    .map_err(|e| CoreError::Io(format!("removing project files: {e}")))?;
            }
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let remove_volumes = params.remove_volumes || root.join(EPHEMERAL_MARKER).is_file();
    if remove_volumes {
        // `down` leaves the anonymous volumes of the containers behind (an
        // image's own `VOLUME`, e.g. a database data directory the Compose
        // file mounts nothing over). They carry no project label, so once
        // their containers are gone nothing can find them again.
        let args = compose_rm_args(&params.project_slug, &paths);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, _, _) = run_allow_nonzero("docker", &refs).await?;
        if code != 0 {
            return Err(CoreError::External(format!(
                "removing the project's containers failed (exit code {code})"
            )));
        }
    }
    let mut args = compose_args(&params.project_slug, &paths);
    // Never pass `--volumes`: persistent named volumes survive a project
    // removal unless the request asks for their removal, and `--volumes`
    // would also delete explicitly named volumes another project shares. A
    // pull request preview is temporary by definition. In both cases only
    // the volumes the project owns (by label and name prefix) are removed
    // below.
    args.extend(["down".into(), "--remove-orphans".into()]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, stdout, stderr) = run_allow_nonzero("docker", &refs).await?;
    write_action_log(&root, &params.project_slug, &paths, &stdout, &stderr).await?;
    if code != 0 {
        return Err(CoreError::External(format!(
            "docker compose removal failed (exit code {code})"
        )));
    }
    if remove_volumes {
        remove_owned_volumes(&params.project_slug).await?;
    }
    let owned = read_owned_domains(&root).await;
    remove_domains(cfg, &owned).await?;
    // The containers are gone, so the release tags can go with them.
    releases::remove_all(&root, &params.project_slug).await;
    tokio::fs::remove_dir_all(&root)
        .await
        .map_err(|e| CoreError::Io(format!("removing project files: {e}")))?;
    Ok(())
}

pub async fn list_services_for(
    cfg: &AgentConfig,
    project_slug: &str,
) -> CoreResult<Vec<ComposeServiceInfo>> {
    if validate::is_valid_project_slug(project_slug) {
        if let Some(release) = static_release(cfg, project_slug) {
            return Ok(vec![static_service_info(&release)]);
        }
    }
    let paths = existing_project_paths(cfg, project_slug)?;
    let mut args = compose_args(project_slug, &paths);
    args.extend([
        "ps".into(),
        "--all".into(),
        "--format".into(),
        "json".into(),
    ]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, stdout, stderr) = run_allow_nonzero("docker", &refs).await?;
    if code != 0 {
        return Err(CoreError::External(format!(
            "docker compose ps failed: {stderr}"
        )));
    }
    parse_ps_json(&stdout)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PsEntry {
    service: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    image: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    health: String,
    #[serde(default)]
    exit_code: i32,
    #[serde(default)]
    publishers: Option<Vec<PsPublisher>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PsPublisher {
    #[serde(rename = "URL", default)]
    url: String,
    #[serde(default)]
    target_port: u16,
    #[serde(default)]
    published_port: u16,
    #[serde(default)]
    protocol: String,
}

/// Compose v2.21+ prints one JSON object per line; older releases print a
/// single JSON array. Accept both.
fn parse_ps_json(output: &str) -> CoreResult<Vec<ComposeServiceInfo>> {
    let trimmed = output.trim();
    let entries: Vec<PsEntry> = if trimmed.is_empty() {
        Vec::new()
    } else if trimmed.starts_with('[') {
        serde_json::from_str(trimmed)
            .map_err(|e| CoreError::External(format!("parsing docker compose ps: {e}")))?
    } else {
        trimmed
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()
            .map_err(|e| CoreError::External(format!("parsing docker compose ps: {e}")))?
    };
    Ok(entries
        .into_iter()
        .map(|entry| {
            let mut ports: Vec<String> = entry
                .publishers
                .unwrap_or_default()
                .into_iter()
                .filter(|p| p.target_port != 0)
                .map(|p| {
                    if p.published_port == 0 {
                        format!("{}/{}", p.target_port, p.protocol)
                    } else {
                        let host = if p.url.is_empty() { "0.0.0.0" } else { &p.url };
                        format!(
                            "{host}:{}->{}/{}",
                            p.published_port, p.target_port, p.protocol
                        )
                    }
                })
                .collect();
            ports.dedup();
            ComposeServiceInfo {
                name: entry.service,
                container: entry.name,
                image: entry.image,
                state: entry.state,
                status: entry.status,
                health: entry.health,
                exit_code: entry.exit_code,
                ports,
            }
        })
        .collect())
}

/// Hard limit for a one-shot `docker compose logs` read. A deleted or wedged
/// container, or a dockerd that stopped answering, must not leave the
/// process (and its plugin child) running: the exec layer stops the whole
/// process group when this elapses.
const LOGS_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn logs(cfg: &AgentConfig, params: ComposeProjectLogsParams) -> CoreResult<String> {
    if validate::is_valid_project_slug(&params.project_slug)
        && static_release(cfg, &params.project_slug).is_some()
    {
        return Ok(
            "A static site runs no container, so it has no container logs; see the deployment log.
"
            .into(),
        );
    }
    let paths = existing_project_paths(cfg, &params.project_slug)?;
    let secrets = resolved_environment_secrets(
        &project_root(cfg, &params.project_slug),
        &params.project_slug,
        &paths,
        &[],
    )
    .await?;
    let tail = params.tail_lines.clamp(1, 2_000).to_string();
    let mut args = compose_args(&params.project_slug, &paths);
    args.extend(["logs".into(), "--no-color".into(), "--tail".into(), tail]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, stdout, stderr) = run_allow_nonzero_within("docker", &refs, LOGS_TIMEOUT)
        .await
        .map_err(|error| deploy_log::redact_error(error, &secrets))?;
    if code != 0 {
        return Err(CoreError::External(format!(
            "docker compose logs failed: {}",
            redact(&stderr, &secrets)
        )));
    }
    Ok(stdout
        .lines()
        .map(|line| redact(line, &secrets) + "\n")
        .collect())
}

/// Concurrent live log followers across all projects. Each holds a
/// `docker compose logs` process, so the count is bounded.
const MAX_LOG_FOLLOWERS: usize = 16;
/// A follower stops after this long; clients reconnect if they still care.
const FOLLOW_LIMIT: Duration = Duration::from_secs(60 * 60);
static LOG_FOLLOWERS: once_cell::sync::Lazy<Arc<tokio::sync::Semaphore>> =
    once_cell::sync::Lazy::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_LOG_FOLLOWERS)));

/// With a search, history is looked for in up to this many recent lines per
/// container, not only in the requested tail, so an older match is found.
const SEARCH_SCAN_LINES: u32 = 20_000;
/// The history scan of a search is stopped (process group included) after
/// this long; whatever matched until then is still sent.
const SEARCH_SCAN_LIMIT: Duration = Duration::from_secs(30);

/// Follows container output with `docker compose logs --follow`. Each line
/// is redacted with the project's environment values first and filtered by
/// `search` second, so searching cannot reveal a masked value.
///
/// Without a search, `tail_lines` is handed to Docker as `--tail`. With a
/// search, `tail_lines` counts *matching* lines: Docker would otherwise cut
/// the history to the last N lines before the filter runs and an older match
/// would never be shown. So the history up to a fixed instant `T` is scanned
/// first (`--until T`, up to [`SEARCH_SCAN_LINES`] lines per container) and
/// the last `tail_lines` matches per container are sent, then the live
/// follower starts at `--since T`, which neither repeats nor skips a line.
pub async fn follow_logs(
    cfg: &AgentConfig,
    params: FollowComposeLogsParams,
) -> CoreResult<LogLines> {
    if validate::is_valid_project_slug(&params.project_slug)
        && static_release(cfg, &params.project_slug).is_some()
    {
        return Err(CoreError::Validation(
            "a static site runs no container, so there are no live logs".into(),
        ));
    }
    let paths = existing_project_paths(cfg, &params.project_slug)?;
    if let Some(service) = &params.service {
        if !validate::is_valid_service_name(service) {
            return Err(CoreError::Validation(format!(
                "invalid service name: {service}"
            )));
        }
    }
    let needle = log_search_needle(params.search.as_deref())?;
    let permit = LOG_FOLLOWERS.clone().try_acquire_owned().map_err(|_| {
        CoreError::External("too many live log viewers are open; close one and retry".into())
    })?;
    let secrets = resolved_environment_secrets(
        &project_root(cfg, &params.project_slug),
        &params.project_slug,
        &paths,
        &[],
    )
    .await?;

    let base = compose_args(&params.project_slug, &paths);
    let mut options = vec!["--no-color".to_string()];
    if params.timestamps {
        options.push("--timestamps".into());
    }
    let selector: Vec<String> = match params.service {
        Some(service) => vec!["--".into(), service],
        None => Vec::new(),
    };
    let tail_lines = usize::from(params.tail_lines.min(2_000));
    let logs_args = |mode: &[String]| -> Vec<String> {
        let mut args = base.clone();
        args.push("logs".into());
        args.extend(options.iter().cloned());
        args.extend(mode.iter().cloned());
        args.extend(selector.iter().cloned());
        args
    };
    let (history_args, follow_args) = match &needle {
        None => (
            None,
            logs_args(&["--follow".into(), "--tail".into(), tail_lines.to_string()]),
        ),
        Some(_) => {
            let instant = docker_timestamp(std::time::SystemTime::now());
            let history = (tail_lines > 0).then(|| {
                logs_args(&[
                    "--tail".into(),
                    SEARCH_SCAN_LINES.to_string(),
                    "--until".into(),
                    instant.clone(),
                ])
            });
            (
                history,
                logs_args(&["--follow".into(), "--since".into(), instant]),
            )
        }
    };

    let (tx, rx) = tokio::sync::mpsc::channel(LOG_LINES_CAPACITY);
    tokio::spawn(async move {
        let _permit = permit;
        let filter = |line: &str| filter_log_line(line, &secrets, needle.as_deref());
        if let Some(args) = history_args {
            match last_matches_per_container(&args, tail_lines, &tx, filter).await {
                Ok(Some(lines)) => {
                    for line in lines {
                        if tx.send(Ok(line)).await.is_err() {
                            return;
                        }
                    }
                }
                // The client left during the scan.
                Ok(None) => return,
                Err(error) => {
                    tx.send(Err(error)).await.ok();
                    return;
                }
            }
        }
        let refs: Vec<&str> = follow_args.iter().map(String::as_str).collect();
        if let Err(error) = follow_lines("docker", &refs, &tx, FOLLOW_LIMIT, filter).await {
            tx.send(Err(error)).await.ok();
        }
    });
    Ok(rx)
}

/// The normalized (trimmed, lower-cased) search, or `None` for no search.
fn log_search_needle(search: Option<&str>) -> CoreResult<Option<String>> {
    match search.map(str::trim) {
        Some(s) if s.len() > 200 || s.chars().any(char::is_control) => {
            Err(CoreError::Validation("invalid log search".into()))
        }
        Some(s) if !s.is_empty() => Ok(Some(s.to_lowercase())),
        _ => Ok(None),
    }
}

/// Redacts first, then filters, so a search can never probe for a secret.
fn filter_log_line(line: &str, secrets: &[String], needle: Option<&str>) -> Option<String> {
    let line = redact(line, secrets);
    match needle {
        Some(n) if !line.to_lowercase().contains(n) => None,
        _ => Some(line),
    }
}

/// A time Docker's `--since`/`--until` accept: Unix seconds with nanoseconds.
fn docker_timestamp(at: std::time::SystemTime) -> String {
    let since_epoch = at.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    format!(
        "{}.{:09}",
        since_epoch.as_secs(),
        since_epoch.subsec_nanos()
    )
}

/// Runs a bounded, non-following `docker compose logs` and keeps the last
/// `keep` lines that pass `filter` for each container, in log order. Returns
/// `Ok(None)` when `client` closed meanwhile; the scan's process group is
/// stopped in every case before this returns.
async fn last_matches_per_container(
    args: &[String],
    keep: usize,
    client: &tokio::sync::mpsc::Sender<CoreResult<String>>,
    filter: impl FnMut(&str) -> Option<String>,
) -> CoreResult<Option<Vec<String>>> {
    let (scan_tx, mut scan_rx) = tokio::sync::mpsc::channel(LOG_LINES_CAPACITY);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let scan = async move {
        let result = follow_lines("docker", &refs, &scan_tx, SEARCH_SCAN_LIMIT, filter).await;
        drop(scan_tx);
        result
    };
    let collect = async move {
        let mut kept = LastMatches::new(keep);
        loop {
            tokio::select! {
                item = scan_rx.recv() => match item {
                    Some(Ok(line)) => kept.push(line),
                    Some(Err(error)) => return Err(error),
                    None => return Ok(Some(kept.into_lines())),
                },
                // Dropping `scan_rx` (by returning) makes the scan stop its
                // process group.
                _ = client.closed() => return Ok(None),
            }
        }
    };
    let (scanned, collected) = tokio::join!(scan, collect);
    scanned?;
    collected
}

/// The last `keep` lines per container prefix (`name  | `), so a match in a
/// quiet service is not pushed out by a noisy one, mirroring Docker's
/// per-container `--tail`.
struct LastMatches {
    keep: usize,
    bytes: usize,
    per_container: Vec<(String, std::collections::VecDeque<String>)>,
}

impl LastMatches {
    /// Distinct prefixes tracked; anything beyond shares one bucket.
    const MAX_CONTAINERS: usize = 256;
    // With at most 16 viewers, retained history consumes at most 32 MiB.
    const MAX_BYTES: usize = 2 * 1024 * 1024;

    fn new(keep: usize) -> Self {
        Self {
            keep,
            bytes: 0,
            per_container: Vec::new(),
        }
    }

    fn push(&mut self, line: String) {
        if self.keep == 0 {
            return;
        }
        let prefix = line
            .split_once(" | ")
            .map_or("", |(name, _)| name.trim_end());
        let index = match self.per_container.iter().position(|(p, _)| p == prefix) {
            Some(index) => index,
            None if self.per_container.len() < Self::MAX_CONTAINERS => {
                self.per_container
                    .push((prefix.to_string(), std::collections::VecDeque::new()));
                self.per_container.len() - 1
            }
            None => self.per_container.len() - 1,
        };
        let lines = &mut self.per_container[index].1;
        if lines.len() == self.keep {
            self.bytes -= lines.pop_front().unwrap().len();
        }
        self.bytes += line.len();
        lines.push_back(line);
        // ponytail: history beyond the byte budget is best-effort; evict by bucket.
        for (_, lines) in &mut self.per_container {
            while self.bytes > Self::MAX_BYTES {
                let Some(old) = lines.pop_front() else { break };
                self.bytes -= old.len();
            }
        }
    }

    fn into_lines(self) -> Vec<String> {
        self.per_container
            .into_iter()
            .flat_map(|(_, lines)| lines)
            .collect()
    }
}

pub async fn read_deployment_log(
    cfg: &AgentConfig,
    params: DeploymentLogParams,
) -> CoreResult<DeploymentLogChunk> {
    if !validate::is_valid_project_slug(&params.project_slug) {
        return Err(CoreError::Validation(format!(
            "invalid project slug: {}",
            params.project_slug
        )));
    }
    let logs_dir = project_root(cfg, &params.project_slug).join("logs");
    deploy_log::read_chunk(
        &logs_dir,
        params.deployment_id,
        params.offset,
        params.max_bytes,
    )
    .await
}

fn validate_project_params(params: &DeployComposeProjectParams) -> CoreResult<()> {
    if !validate::is_valid_project_slug(&params.project_slug) {
        return Err(CoreError::Validation(format!(
            "invalid project slug: {}",
            params.project_slug
        )));
    }
    match &params.source {
        ComposeSource::Git {
            repository_url,
            branch,
            compose_path,
        } => {
            if !validate::is_valid_git_url(repository_url) {
                return Err(CoreError::Validation("invalid Git repository URL".into()));
            }
            if !validate::is_valid_git_branch(branch) {
                return Err(CoreError::Validation("invalid Git branch".into()));
            }
            if !validate::is_valid_compose_path(compose_path) {
                return Err(CoreError::Validation("invalid Compose path".into()));
            }
        }
        ComposeSource::Raw { compose_yaml } => {
            if compose_yaml.is_empty() || compose_yaml.len() > 512 * 1024 {
                return Err(CoreError::Validation(
                    "raw Compose YAML must be 1..=512KiB".into(),
                ));
            }
        }
        ComposeSource::Application(spec) => {
            spec.validate().map_err(CoreError::Validation)?;
        }
        ComposeSource::Static(spec) => {
            spec.validate().map_err(CoreError::Validation)?;
        }
        ComposeSource::Database(spec) => {
            spec.validate().map_err(CoreError::Validation)?;
            let database = params.database.as_ref().ok_or_else(|| {
                CoreError::Validation("a database service needs its port and credentials".into())
            })?;
            validate_database_deployment(spec, database)?;
            if !params.domains.is_empty() {
                return Err(CoreError::Validation(
                    "database services cannot have domains".into(),
                ));
            }
        }
    }
    if params.database.is_some() && !matches!(params.source, ComposeSource::Database(_)) {
        return Err(CoreError::Validation(
            "database credentials sent for a service that is not a database".into(),
        ));
    }
    if let Some(target) = &params.rollback {
        validate_rollback_target(params, target)?;
    }
    if let Some(limits) = &params.resource_limits {
        limits.validate().map_err(CoreError::Validation)?;
    }
    validate_bindings(&params.domains, params.acme_email.as_deref())
}

/// A rollback restarts pinned images of a Compose release. Static sites and
/// database services have none, and every tag must be one this project
/// recorded for the target deployment (checked again against the release).
fn validate_rollback_target(
    params: &DeployComposeProjectParams,
    target: &panel_core::types::RollbackTarget,
) -> CoreResult<()> {
    if matches!(
        params.source,
        ComposeSource::Static(_) | ComposeSource::Database(_)
    ) {
        return Err(CoreError::Validation(
            "static sites and database services cannot be rolled back".into(),
        ));
    }
    if target.deployment_id == params.deployment_id
        || target.compose_sha256.len() != 64
        || !target.compose_sha256.bytes().all(|b| b.is_ascii_hexdigit())
        || target.images.len() > 64
    {
        return Err(CoreError::Validation("invalid rollback target".into()));
    }
    for image in &target.images {
        let expected = panel_core::types::deployment_image_tag(
            &params.project_slug,
            &image.service,
            target.deployment_id,
        );
        if expected.as_deref() != Some(image.tag.as_str()) {
            return Err(CoreError::Validation(format!(
                "rollback image for service {} is not a tag of the target deployment",
                image.service
            )));
        }
    }
    Ok(())
}

fn validate_database_deployment(
    spec: &DatabaseServiceSpec,
    database: &DatabaseDeployment,
) -> CoreResult<()> {
    if !panel_core::database_services::DATABASE_LOOPBACK_PORTS.contains(&database.loopback_port) {
        return Err(CoreError::Validation(
            "invalid database loopback port".into(),
        ));
    }
    database
        .credentials
        .validate(spec.engine)
        .map_err(CoreError::Validation)
}

fn validate_environment(environment: &[(String, String)]) -> CoreResult<()> {
    if environment.len() > MAX_MERGED_ENV_VARS {
        return Err(CoreError::Validation(
            "too many environment variables".into(),
        ));
    }
    for (key, value) in environment {
        if !validate::is_valid_env_key(key)
            || value.contains('\0')
            || value.contains('\n')
            || value.len() > 16 * 1024
        {
            return Err(CoreError::Validation(format!(
                "invalid environment value for key: {key}"
            )));
        }
    }
    Ok(())
}

fn validate_bindings(
    bindings: &[ComposeDomainBinding],
    acme_email: Option<&str>,
) -> CoreResult<()> {
    if bindings.len() > MAX_DOMAIN_BINDINGS {
        return Err(CoreError::Validation(format!(
            "at most {MAX_DOMAIN_BINDINGS} domains per project"
        )));
    }
    let mut domains = HashSet::new();
    let mut host_ports = HashSet::new();
    for binding in bindings {
        if !validate::is_valid_domain(&binding.domain) {
            return Err(CoreError::Validation(format!(
                "invalid domain: {}",
                binding.domain
            )));
        }
        if !validate::is_valid_service_name(&binding.service_name) {
            return Err(CoreError::Validation(format!(
                "invalid service name: {}",
                binding.service_name
            )));
        }
        if binding.container_port == 0 || binding.host_port < 1024 {
            return Err(CoreError::Validation(format!(
                "invalid port binding for {}",
                binding.domain
            )));
        }
        binding.options.validate().map_err(|e| {
            CoreError::Validation(format!("vhost options of {}: {e}", binding.domain))
        })?;
        if binding.options.custom_cert && !binding.https {
            return Err(CoreError::Validation(format!(
                "a custom certificate on {} needs HTTPS enabled",
                binding.domain
            )));
        }
        if let Some(certificate) = &binding.certificate {
            // Names a directory under the certbot live dir: domain syntax
            // only, so no separator or traversal reaches the path.
            if !validate::is_valid_domain(certificate) {
                return Err(CoreError::Validation(format!(
                    "invalid certificate name for {}",
                    binding.domain
                )));
            }
        }
        if !domains.insert(binding.domain.as_str()) || !host_ports.insert(binding.host_port) {
            return Err(CoreError::Validation(format!(
                "duplicate domain or host port: {}",
                binding.domain
            )));
        }
    }
    if bindings.iter().any(|b| b.https && b.certificate.is_none())
        && !acme_email.is_some_and(is_plausible_email)
    {
        return Err(CoreError::Validation(
            "a valid ACME email is required for HTTPS domains".into(),
        ));
    }
    Ok(())
}

/// The certbot lineage whose files serve a binding's HTTPS.
fn certificate_of(binding: &ComposeDomainBinding) -> &str {
    binding.certificate.as_deref().unwrap_or(&binding.domain)
}

fn is_plausible_email(email: &str) -> bool {
    email.len() <= 254
        && !email.starts_with('-')
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
        && email
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && validate::is_valid_domain(domain))
}

fn check_bindings_against_compose(
    compose: &Yaml,
    bindings: &[ComposeDomainBinding],
) -> CoreResult<()> {
    let services = compose
        .get("services")
        .and_then(Yaml::as_mapping)
        .ok_or_else(|| CoreError::Validation("Compose file requires a services mapping".into()))?;
    for binding in bindings {
        if !services.contains_key(Yaml::String(binding.service_name.clone())) {
            return Err(CoreError::Validation(format!(
                "domain {} targets unknown service {}",
                binding.domain, binding.service_name
            )));
        }
    }
    Ok(())
}

/// Writes or removes the ephemeral marker.
async fn mark_ephemeral(root: &Path, ephemeral: bool) -> CoreResult<()> {
    let marker = root.join(EPHEMERAL_MARKER);
    if ephemeral {
        tokio::fs::write(&marker, b"pull request preview\n")
            .await
            .map_err(|e| CoreError::Io(format!("writing ephemeral marker: {e}")))?;
    } else {
        let _ = tokio::fs::remove_file(&marker).await;
    }
    Ok(())
}

/// With a shared reservation every Compose service runs exactly one
/// container, so the equal split of the limits is the service's whole
/// footprint. `scale`, `deploy.replicas` above one and `deploy.mode: global`
/// would multiply it and are refused.
fn single_container_policy(compose: &Yaml) -> CoreResult<()> {
    let Some(services) = compose.get("services").and_then(Yaml::as_mapping) else {
        return Ok(());
    };
    for (name, service) in services {
        let name = name.as_str().unwrap_or("?");
        let more_than_one = |value: Option<&Yaml>| match value {
            None | Some(Yaml::Null) => false,
            Some(value) => value.as_u64() != Some(1),
        };
        let deploy = service.get("deploy");
        if more_than_one(service.get("scale"))
            || more_than_one(deploy.and_then(|d| d.get("replicas")))
            || deploy
                .and_then(|d| d.get("mode"))
                .and_then(Yaml::as_str)
                .is_some_and(|mode| mode != "replicated")
        {
            return Err(CoreError::Validation(format!(
                "service {name}: this account's services run one container per Compose service; \
                 remove `scale`, `deploy.replicas` and `deploy.mode`"
            )));
        }
    }
    Ok(())
}

/// Generates the override that publishes each bound container port on the
/// loopback interface only, where the generated Nginx vhost reaches it, and
/// (for ephemeral projects) caps every service's memory, CPU and PIDs. The
/// limits are set both as service keys and as `deploy.resources.limits`, so
/// a value the Compose file sets in either place is overridden consistently
/// and Compose never sees two different limits.
///
/// For an ephemeral project every service's `ports` is replaced (`!override`
/// / `!reset`), not merged: Compose appends override sequences to the source
/// ones, so a preview would otherwise keep the application's own public
/// publications (and collide with the production project).
fn render_override(
    bindings: &[ComposeDomainBinding],
    service_names: &[String],
    limits: Option<&ResourceLimits>,
    ephemeral: bool,
    shared: Option<&SharedOverride<'_>>,
) -> CoreResult<String> {
    let mut services = serde_yaml::Mapping::new();
    if let Some(limits) = limits {
        // The request's limits were validated as a whole (`validate_deploy`);
        // here they may be one container's share of a split reservation.
        limits.validate_share().map_err(CoreError::Validation)?;
        for name in service_names {
            if !validate::is_valid_service_name(name) {
                return Err(CoreError::Validation(format!(
                    "invalid service name: {name}"
                )));
            }
            let mut service = serde_yaml::Mapping::new();
            service.insert("mem_limit".into(), Yaml::String(limits.memory()));
            service.insert("memswap_limit".into(), Yaml::String(limits.memory()));
            service.insert("cpus".into(), Yaml::String(limits.cpus()));
            // The PID cap is for previews (untrusted pull requests); a
            // service's own limits stop at memory and CPU, so thread-heavy
            // workloads (JVM, Elasticsearch) are not cut off.
            if ephemeral {
                service.insert("pids_limit".into(), Yaml::Number(PREVIEW_PIDS_LIMIT.into()));
            }
            let mut resource = serde_yaml::Mapping::new();
            resource.insert("memory".into(), Yaml::String(limits.memory()));
            resource.insert("cpus".into(), Yaml::String(limits.cpus()));
            if ephemeral {
                resource.insert("pids".into(), Yaml::Number(PREVIEW_PIDS_LIMIT.into()));
            }
            let mut resources = serde_yaml::Mapping::new();
            resources.insert("limits".into(), Yaml::Mapping(resource));
            let mut deploy = serde_yaml::Mapping::new();
            deploy.insert("resources".into(), Yaml::Mapping(resources));
            service.insert("deploy".into(), Yaml::Mapping(deploy));
            services.insert(Yaml::String(name.clone()), Yaml::Mapping(service));
        }
    }
    if ephemeral {
        for name in service_names {
            if !validate::is_valid_service_name(name) {
                return Err(CoreError::Validation(format!(
                    "invalid service name: {name}"
                )));
            }
            services
                .entry(Yaml::String(name.clone()))
                .or_insert_with(|| Yaml::Mapping(serde_yaml::Mapping::new()));
        }
    }
    for binding in bindings {
        let entry = services
            .entry(Yaml::String(binding.service_name.clone()))
            .or_insert_with(|| Yaml::Mapping(serde_yaml::Mapping::new()));
        if let Some(service) = entry.as_mapping_mut() {
            if !service.contains_key("ports") {
                service.insert("ports".into(), Yaml::Sequence(Vec::new()));
            }
        }
        if let Some(Yaml::Sequence(ports)) = entry.get_mut("ports") {
            ports.push(Yaml::String(format!(
                "127.0.0.1:{}:{}",
                binding.host_port, binding.container_port
            )));
        }
    }
    if ephemeral {
        for (_, service) in services.iter_mut() {
            let Some(service) = service.as_mapping_mut() else {
                continue;
            };
            let replacement = match service.remove("ports") {
                Some(ports) => tagged("override", ports),
                None => tagged("reset", Yaml::Sequence(Vec::new())),
            };
            service.insert("ports".into(), replacement);
        }
    }
    let mut document = serde_yaml::Mapping::new();
    if let Some(shared) = shared {
        for target in &shared.services {
            if !validate::is_valid_service_name(&target.name) {
                return Err(CoreError::Validation(format!(
                    "invalid service name: {}",
                    target.name
                )));
            }
            let entry = services
                .entry(Yaml::String(target.name.clone()))
                .or_insert_with(|| Yaml::Mapping(serde_yaml::Mapping::new()));
            let Some(service) = entry.as_mapping_mut() else {
                continue;
            };
            let mut networks = serde_yaml::Mapping::new();
            // A service without `networks` is on `default` only; listing the
            // shared network alone would take it off `default`. A service
            // with its own list keeps it: Compose merges the two.
            if !target.declares_networks {
                networks.insert("default".into(), Yaml::Mapping(serde_yaml::Mapping::new()));
            }
            let mut attachment = serde_yaml::Mapping::new();
            if let Some(alias) = &shared.network.alias {
                attachment.insert(
                    "aliases".into(),
                    Yaml::Sequence(vec![Yaml::String(alias.clone())]),
                );
            }
            networks.insert(SHARED_NETWORK_KEY.into(), Yaml::Mapping(attachment));
            service.insert("networks".into(), Yaml::Mapping(networks));
        }
        let mut network = serde_yaml::Mapping::new();
        network.insert("name".into(), Yaml::String(shared.network.name.clone()));
        network.insert("external".into(), Yaml::Bool(true));
        let mut networks = serde_yaml::Mapping::new();
        networks.insert(SHARED_NETWORK_KEY.into(), Yaml::Mapping(network));
        document.insert("networks".into(), Yaml::Mapping(networks));
    }
    document.insert("services".into(), Yaml::Mapping(services));
    serde_yaml::to_string(&Yaml::Mapping(document))
        .map_err(|e| CoreError::External(format!("rendering Compose override: {e}")))
}

/// An environment network to attach services to in the override.
struct SharedOverride<'a> {
    network: &'a SharedNetwork,
    services: Vec<SharedTarget>,
}

#[derive(Debug, PartialEq)]
struct SharedTarget {
    name: String,
    /// The Compose file lists the service's networks itself.
    declares_networks: bool,
}

/// Services of a validated Compose file that can join the environment
/// network: every service without `network_mode` (a service sharing another
/// container's or the host's stack, or with networking off, has no networks
/// of its own). A Compose file that defines a network under the reserved key
/// is refused rather than silently redirected.
fn shared_network_targets(compose: &Yaml) -> CoreResult<Vec<SharedTarget>> {
    let compose = expand_merges(compose.clone())?;
    if compose
        .get("networks")
        .and_then(Yaml::as_mapping)
        .is_some_and(|networks| networks.contains_key(SHARED_NETWORK_KEY))
    {
        return Err(CoreError::Validation(format!(
            "the network name {SHARED_NETWORK_KEY} is reserved for the environment network"
        )));
    }
    let Some(services) = compose.get("services").and_then(Yaml::as_mapping) else {
        return Ok(Vec::new());
    };
    Ok(services
        .iter()
        .filter_map(|(name, service)| {
            let name = name.as_str()?;
            if service
                .get("network_mode")
                .is_some_and(|mode| !mode.is_null())
            {
                return None;
            }
            Some(SharedTarget {
                name: name.to_string(),
                declares_networks: service
                    .get("networks")
                    .is_some_and(|networks| !networks.is_null()),
            })
        })
        .collect())
}

/// Creates the environment's internal bridge network unless it exists.
/// `--internal` keeps it off the outside world; containers keep their
/// project network for egress and published ports. A concurrent deployment
/// creating the same network first is not an error.
async fn ensure_shared_network(name: &str) -> CoreResult<()> {
    if !panel_core::database_services::is_valid_shared_network_name(name) {
        return Err(CoreError::Validation(format!(
            "invalid shared network name: {name}"
        )));
    }
    let inspect = ["network", "inspect", "--format", "{{.Name}}", name];
    let quick = Duration::from_secs(30);
    if run_allow_nonzero_within("docker", &inspect, quick).await?.0 == 0 {
        return Ok(());
    }
    let create = [
        "network",
        "create",
        "--driver",
        "bridge",
        "--internal",
        "--label",
        "io.scontrol.network=environment",
        name,
    ];
    let (code, _, stderr) = run_allow_nonzero_within("docker", &create, quick).await?;
    if code == 0 || run_allow_nonzero_within("docker", &inspect, quick).await?.0 == 0 {
        return Ok(());
    }
    let reason: String = stderr.trim().chars().take(300).collect();
    Err(CoreError::External(format!(
        "creating Docker network {name} failed: {reason}"
    )))
}

fn tagged(tag: &str, value: Yaml) -> Yaml {
    Yaml::Tagged(Box::new(serde_yaml::value::TaggedValue {
        tag: serde_yaml::value::Tag::new(tag),
        value,
    }))
}

/// Checks the effective model of an ephemeral project (`docker compose
/// config`): every published port must be one of its managed loopback
/// bindings. Guards against a Compose version that would merge instead of
/// honouring `!override`. The rendered model holds environment values, so it
/// is parsed in memory and never logged.
async fn check_ephemeral_publications(
    slug: &str,
    paths: &ProjectPaths,
    bindings: &[ComposeDomainBinding],
) -> CoreResult<()> {
    let mut args = compose_args(slug, paths);
    args.extend(["config".into(), "--format".into(), "json".into()]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, stdout, _stderr) = run_allow_nonzero("docker", &refs).await?;
    if code != 0 {
        return Err(CoreError::Validation(
            "the preview's Compose model is invalid (docker compose config failed)".into(),
        ));
    }
    let model: serde_json::Value = serde_json::from_str(&stdout)
        .map_err(|_| CoreError::External("docker compose config returned invalid JSON".into()))?;
    effective_publications_are_managed(&model, bindings)
}

/// Pure part of [`check_ephemeral_publications`].
fn effective_publications_are_managed(
    model: &serde_json::Value,
    bindings: &[ComposeDomainBinding],
) -> CoreResult<()> {
    let Some(services) = model.get("services").and_then(|s| s.as_object()) else {
        return Ok(());
    };
    for (name, service) in services {
        let Some(ports) = service.get("ports").and_then(|p| p.as_array()) else {
            continue;
        };
        for port in ports {
            let host_ip = port.get("host_ip").and_then(|v| v.as_str()).unwrap_or("");
            let published = port
                .get("published")
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .unwrap_or_default();
            let target = port.get("target").and_then(|v| v.as_u64()).unwrap_or(0);
            let managed = bindings.iter().any(|b| {
                &b.service_name == name
                    && published == b.host_port.to_string()
                    && target == u64::from(b.container_port)
            });
            if host_ip != "127.0.0.1" || !managed {
                return Err(CoreError::Validation(format!(
                    "service {name} of a preview would publish a port the panel does not manage"
                )));
            }
        }
    }
    Ok(())
}

/// Extra policy for ephemeral (preview) projects: a preview must not reach
/// any resource outside its own Compose project, because it runs
/// unreviewed code and is removed with its volumes. Explicit volume or
/// network names, `external` resources, `volumes_from`, `external_links`,
/// and namespace sharing with containers are refused.
fn ephemeral_policy(yaml: &Yaml) -> CoreResult<()> {
    let yaml = expand_merges(yaml.clone())?;
    for section in ["volumes", "networks"] {
        if let Some(entries) = yaml.get(section).and_then(Yaml::as_mapping) {
            for (name, entry) in entries {
                let name = name.as_str().unwrap_or("unknown");
                let external = match entry.get("external") {
                    None | Some(Yaml::Null) => false,
                    Some(Yaml::Bool(value)) => *value,
                    Some(_) => true,
                };
                if external || entry.get("name").is_some() {
                    let kind = section.trim_end_matches('s');
                    return Err(CoreError::Validation(format!(
                        "previews cannot use the {kind} {name}: explicit names and external {section} could share another project's data"
                    )));
                }
            }
        }
    }
    let Some(services) = yaml.get("services").and_then(Yaml::as_mapping) else {
        return Ok(());
    };
    for (name, service) in services {
        let name = name.as_str().unwrap_or("unknown");
        for key in ["volumes_from", "external_links"] {
            if service.get(key).is_some() {
                return Err(CoreError::Validation(format!(
                    "service {name} of a preview uses {key}, which reaches other projects"
                )));
            }
        }
        for key in ["network_mode", "pid", "ipc"] {
            if service
                .get(key)
                .and_then(Yaml::as_str)
                .is_some_and(|mode| mode.starts_with("container:"))
            {
                return Err(CoreError::Validation(format!(
                    "service {name} of a preview shares the {key} of another container"
                )));
            }
        }
    }
    Ok(())
}

/// Removes the named volumes Compose created for `slug`, and only those: a
/// volume must carry this project's `com.docker.compose.project` label and
/// the `<slug>_` prefix Compose gives the volumes it owns. Used instead of
/// `down --volumes`, which also deletes explicitly named volumes that other
/// projects may share.
async fn remove_owned_volumes(slug: &str) -> CoreResult<()> {
    let filter = format!("label=com.docker.compose.project={slug}");
    let (code, stdout, _) =
        run_allow_nonzero("docker", &["volume", "ls", "--quiet", "--filter", &filter]).await?;
    if code != 0 {
        return Err(CoreError::External(
            "listing the project's volumes failed".into(),
        ));
    }
    for volume in owned_volume_names(slug, &stdout) {
        let (code, _, _) = run_allow_nonzero("docker", &["volume", "rm", volume]).await?;
        if code != 0 {
            return Err(CoreError::External(format!(
                "removing volume {volume} failed"
            )));
        }
    }
    Ok(())
}

/// Names from `docker volume ls --quiet` that the project `slug` owns.
fn owned_volume_names<'a>(slug: &str, listing: &'a str) -> Vec<&'a str> {
    let prefix = format!("{slug}_");
    listing
        .lines()
        .map(str::trim)
        .filter(|name| {
            name.strip_prefix(&prefix).is_some_and(|rest| {
                !rest.is_empty()
                    && rest
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            })
        })
        .collect()
}

/// Writes vhosts for the desired bindings, removes vhosts of bindings that
/// were dropped, and reloads Nginx once. A configuration that fails
/// `nginx -t` is rolled back to the previous files. Certificates are then
/// requested for HTTPS bindings that lack one; a failed request is a warning,
/// not a failed deployment, and the domain keeps serving plain HTTP.
/// `static_site` is the release directory (and SPA flag) of a static site;
/// otherwise each binding proxies to its loopback port.
async fn remove_domains(cfg: &AgentConfig, domains: &[String]) -> CoreResult<()> {
    if domains.is_empty() {
        return Ok(());
    }
    let _guard = nginx::CONFIG_LOCK.lock().await;
    let changes: Vec<_> = domains.iter().map(|d| (d.clone(), None)).collect();
    apply_vhost_changes(cfg, &changes, nginx::test_and_reload_unlocked).await
}

async fn apply_vhost_changes<F, Fut>(
    cfg: &AgentConfig,
    changes: &[(String, Option<String>)],
    mut reload: F,
) -> CoreResult<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = CoreResult<()>>,
{
    let mut backups = Vec::new();
    // A read failure is not an absent vhost: never replace what we cannot back up.
    for (domain, _) in changes {
        let path = cfg
            .nginx_sites_available
            .join(format!("scontrol-compose-{domain}.conf"));
        let content = match tokio::fs::read_to_string(path).await {
            Ok(content) => Some(content),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(CoreError::Io(format!("backing up vhost: {e}"))),
        };
        backups.push((domain.clone(), content));
    }
    let result = async {
        for (domain, content) in changes {
            match content {
                Some(content) => nginx::write_compose_vhost(cfg, domain, content).await?,
                None => nginx::remove_compose_vhost(cfg, domain).await?,
            }
        }
        reload().await
    }
    .await;
    if let Err(error) = result {
        for (domain, content) in backups {
            match content {
                Some(content) => nginx::write_compose_vhost(cfg, &domain, &content).await?,
                None => nginx::remove_compose_vhost(cfg, &domain).await?,
            }
        }
        // Reload can fail after the master accepted new files. Reload the restored
        // config too; both immutable secret generations are still intact.
        reload().await.map_err(|rollback| {
            CoreError::External(format!(
                "Nginx update failed: {error}; reloading restored configuration failed: {rollback}"
            ))
        })?;
        return Err(CoreError::External(format!(
            "Nginx update failed and was rolled back: {error}"
        )));
    }
    Ok(())
}

async fn apply_domains(
    cfg: &AgentConfig,
    project_slug: &str,
    root: &Path,
    bindings: &[ComposeDomainBinding],
    acme_email: Option<&str>,
    static_site: Option<(&Path, bool)>,
    log: &mut DeployLog,
) -> CoreResult<Vec<String>> {
    let guard = nginx::CONFIG_LOCK.lock().await;
    let target = |binding: &ComposeDomainBinding| match static_site {
        Some((root, spa)) => VhostTarget::Static { root, spa },
        None => VhostTarget::Proxy(binding.host_port),
    };
    if static_site.is_some() && bindings.iter().any(|b| b.options.path_prefix.is_some()) {
        return Err(CoreError::Validation(
            "a path prefix is only available for container services".into(),
        ));
    }
    let previous = read_owned_domains(root).await;
    if bindings.is_empty() && previous.is_empty() {
        return Ok(Vec::new());
    }
    log.step("configuring domains").await?;

    let mut changes = Vec::new();
    for binding in bindings {
        let dir =
            vhost_secrets::revision_dir(cfg, &binding.domain, binding.options.secret_revision);
        let tls = (binding.https
            && nginx::certificate_available(cfg, certificate_of(binding), &binding.options, &dir))
        .then(|| certificate_of(binding));
        let content = nginx::render_compose_vhost(
            cfg,
            project_slug,
            &binding.domain,
            &target(binding),
            tls,
            &binding.options,
            &dir,
        );
        changes.push((binding.domain.clone(), Some(content)));
    }
    for stale in previous
        .iter()
        .filter(|domain| !bindings.iter().any(|b| &b.domain == *domain))
    {
        changes.push((stale.clone(), None));
    }
    apply_vhost_changes(cfg, &changes, nginx::test_and_reload_unlocked).await?;
    write_owned_domains(root, bindings).await?;
    drop(guard); // certonly --webroot does not mutate Nginx; never lock during ACME.
                 // ponytail: retain secret generations; a stale deployment cannot know which
                 // revisions a re-bound domain or an in-flight deployment still references.
                 // Collect only with an authoritative cross-deployment reference inventory.

    let mut warnings = Vec::new();
    // A named (wildcard) certificate is issued out of band, never by certbot
    // here: an HTTP-01 challenge cannot issue a wildcard.
    for binding in bindings.iter().filter(|b| {
        b.https && b.certificate.is_some() && !nginx::certificate_exists(cfg, certificate_of(b))
    }) {
        warnings.push(format!(
            "certificate {} for {} was not found; serving HTTP only",
            certificate_of(binding),
            binding.domain
        ));
    }
    let mut tls_changes = Vec::new();
    for binding in bindings.iter().filter(|b| {
        b.https && b.certificate.is_none() && !nginx::certificate_exists(cfg, &b.domain)
    }) {
        if binding.options.custom_cert {
            // The uploaded certificate replaces ACME for this domain.
            if !nginx::certificate_available(
                cfg,
                &binding.domain,
                &binding.options,
                &vhost_secrets::revision_dir(cfg, &binding.domain, binding.options.secret_revision),
            ) {
                warnings.push(format!(
                    "no custom certificate uploaded for {}; serving HTTP only",
                    binding.domain
                ));
            }
            continue;
        }
        let Some(email) = acme_email else { continue };
        log.step(&format!("requesting certificate for {}", binding.domain))
            .await?;
        tokio::fs::create_dir_all(&cfg.acme_webroot)
            .await
            .map_err(|e| CoreError::Io(format!("creating ACME webroot: {e}")))?;
        if let Some(blocked) = nginx::untraversable_ancestor(&cfg.acme_webroot) {
            log.step(&format!(
                "warning: {} is not traversable by other users, so Nginx cannot serve \
                 ACME challenges from {} (set acme_webroot to /srv/scontrol/acme)",
                blocked.display(),
                cfg.acme_webroot.display()
            ))
            .await?;
        }
        let webroot = cfg.acme_webroot.to_string_lossy().into_owned();
        let args = certbot_webroot_args(&webroot, &binding.domain, email);
        let code = match run_streamed("certbot", &args, &[], log, CERTBOT_TIMEOUT).await {
            Ok(code) => code,
            Err(error @ CoreError::Cancelled(_)) => return Err(error),
            Err(_) => -1,
        };
        if code == 0 && nginx::certificate_exists(cfg, &binding.domain) {
            let content = nginx::render_compose_vhost(
                cfg,
                project_slug,
                &binding.domain,
                &target(binding),
                Some(&binding.domain),
                &binding.options,
                &vhost_secrets::revision_dir(cfg, &binding.domain, binding.options.secret_revision),
            );
            tls_changes.push((binding.domain.clone(), Some(content)));
        } else {
            warnings.push(format!(
                "certificate for {} could not be issued; serving HTTP only",
                binding.domain
            ));
        }
    }
    if !tls_changes.is_empty() {
        let _guard = nginx::CONFIG_LOCK.lock().await;
        for (domain, _) in &tls_changes {
            let original = changes
                .iter()
                .find(|(d, _)| d == domain)
                .and_then(|(_, c)| c.as_deref());
            let path = cfg
                .nginx_sites_available
                .join(format!("scontrol-compose-{domain}.conf"));
            let current = tokio::fs::read_to_string(path)
                .await
                .map_err(|e| CoreError::Io(format!("rechecking vhost after issuance: {e}")))?;
            if Some(current.as_str()) != original {
                return Err(CoreError::Cancelled(
                    "vhost changed during certificate issuance".into(),
                ));
            }
        }
        apply_vhost_changes(cfg, &tls_changes, nginx::test_and_reload_unlocked).await?;
    }
    Ok(warnings)
}

/// Deploys a static site: checkout, optional containerised build, a copy of
/// the publish directory into a fresh release, then the Nginx vhosts. The
/// previous release keeps serving until the new vhosts pass `nginx -t`.
async fn deploy_static(
    cfg: &AgentConfig,
    params: &DeployComposeProjectParams,
    spec: &StaticSiteSpec,
    root: &Path,
    log: &mut DeployLog,
) -> CoreResult<ComposeDeployOutcome> {
    let slug = &params.project_slug;
    let code_dir = root.join("code");
    log.step("preparing source").await?;
    let commit = checkout(
        root,
        &code_dir,
        &spec.repository_url,
        &spec.branch,
        params.git_credentials.as_ref(),
        log,
    )
    .await?;
    if let Some(build) = &spec.build {
        run_static_build(cfg, slug, root, &code_dir, build, log).await?;
    }

    let publish = code_dir.join(&spec.publish_path);
    ensure_inside_named(&code_dir, &publish, "publish directory").await?;
    let publish = tokio::fs::canonicalize(&publish)
        .await
        .map_err(|e| CoreError::Io(format!("resolving publish directory: {e}")))?;
    if !publish.is_dir() {
        return Err(CoreError::Validation(format!(
            "publish path {} is not a directory",
            spec.publish_path
        )));
    }

    let releases = static_site_dir(cfg, slug).join("releases");
    create_public_dirs(&cfg.static_sites_root, &releases).await?;
    let release = releases.join(params.deployment_id.to_string());
    log.step("publishing static files").await?;
    let stats = {
        let (from, to) = (publish.clone(), release.clone());
        tokio::task::spawn_blocking(move || publish_tree(&from, &to))
            .await
            .map_err(|e| CoreError::Io(format!("publishing static files: {e}")))?
    };
    let stats = match stats {
        Ok(stats) => stats,
        Err(error) => {
            tokio::fs::remove_dir_all(&release).await.ok();
            return Err(error);
        }
    };
    log.step(&format!(
        "published {} files ({} bytes) to release {}",
        stats.files, stats.bytes, params.deployment_id
    ))
    .await?;
    if !stats.skipped.is_empty() {
        log.step(&format!(
            "skipped {} symlinks or special files (only regular files are published): {}",
            stats.skipped_total,
            stats.skipped.join(", ")
        ))
        .await?;
    }

    let mut warnings = match apply_domains(
        cfg,
        slug,
        root,
        &params.domains,
        params.acme_email.as_deref(),
        Some((&release, spec.spa)),
        log,
    )
    .await
    {
        Ok(warnings) => warnings,
        Err(error) => {
            tokio::fs::remove_dir_all(&release).await.ok();
            return Err(error);
        }
    };
    if params.domains.is_empty() {
        warnings.push("the site has no domain yet; add one to serve it".into());
    }
    tokio::fs::write(root.join(STATIC_MARKER), params.deployment_id.to_string())
        .await
        .map_err(|e| CoreError::Io(format!("recording static release: {e}")))?;
    prune_static_releases(&releases, &params.deployment_id.to_string()).await;
    Ok(ComposeDeployOutcome {
        services: vec![static_service_info(&params.deployment_id.to_string())],
        commit_sha: commit,
        warnings,
        snapshot: None,
        retained_releases: Vec::new(),
    })
}

/// Runs each build command in a throwaway container with the checkout at
/// `/workspace`. Exec form only, all capabilities dropped, no new
/// privileges; the project environment file is passed by path, so build
/// tools (e.g. Vite) can read public settings without values on argv.
async fn run_static_build(
    cfg: &AgentConfig,
    slug: &str,
    root: &Path,
    code_dir: &Path,
    build: &panel_core::types::StaticBuild,
    log: &mut DeployLog,
) -> CoreResult<()> {
    let body = tokio::fs::read_to_string(root.join(ENV_FILE))
        .await
        .map_err(|e| CoreError::Io(format!("reading static environment: {e}")))?;
    let run_env = RunEnvironment::create(root, &body)?;
    run_static_build_steps(cfg, slug, &run_env.path, code_dir, build, log).await
}

/// Legacy files go straight to Docker, byte-for-byte as before. Only marked
/// files need a decoded copy. Synchronous create/write/drop avoids async fs
/// work outliving cancellation and leaving a second secret file behind.
struct RunEnvironment {
    path: PathBuf,
    temporary: bool,
}

impl RunEnvironment {
    fn create(root: &Path, body: &str) -> CoreResult<Self> {
        if !encoded_environment(body)? {
            return Ok(Self {
                path: root.join(ENV_FILE),
                temporary: false,
            });
        }
        let environment = parse_environment(body)?;
        let path = root.join(format!("{RUN_ENV_FILE}-{}", uuid::Uuid::new_v4()));
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .map_err(|e| CoreError::Io(format!("creating static environment: {e}")))?;
        let guard = Self {
            path,
            temporary: true,
        };
        std::io::Write::write_all(&mut file, docker_run_env_body(&environment).as_bytes())
            .map_err(|e| CoreError::Io(format!("writing static environment: {e}")))?;
        Ok(guard)
    }
}

impl Drop for RunEnvironment {
    fn drop(&mut self) {
        if self.temporary {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// `docker run --env-file` reads `KEY=value` with no quoting, comments, or
/// interpolation, so values go in as they are (newlines are rejected).
fn docker_run_env_body(environment: &[(String, String)]) -> String {
    environment
        .iter()
        .map(|(key, value)| format!("{key}={value}\n"))
        .collect()
}

async fn run_static_build_steps(
    cfg: &AgentConfig,
    slug: &str,
    run_env: &Path,
    code_dir: &Path,
    build: &panel_core::types::StaticBuild,
    log: &mut DeployLog,
) -> CoreResult<()> {
    let name = format!("scontrol-static-build-{slug}");
    // A container left behind by a killed deployment would block the name.
    let _ = run_allow_nonzero("docker", &["rm", "-f", &name]).await;
    let timeout = Duration::from_secs(cfg.deploy_timeout_secs.max(60));
    let (code, env) = (
        code_dir.to_string_lossy().into_owned(),
        run_env.to_string_lossy().into_owned(),
    );
    let total = build.commands.len();
    for (index, command) in build.commands.iter().enumerate() {
        log.step(&format!(
            "build step {}/{total} in {}: {}",
            index + 1,
            build.image,
            command.join(" ")
        ))
        .await?;
        let args = static_build_args(&name, &code, &env, &build.image, command);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let result = run_streamed("docker", &refs, &[], log, timeout).await;
        let failure = match result {
            Ok(0) => continue,
            Ok(exit) => CoreError::External(format!(
                "static build step {} failed (exit code {exit}); see the deployment log",
                index + 1
            )),
            Err(error) => error,
        };
        // Cancellation stops the `docker run` client; make sure the
        // container itself goes too.
        let _ = run_allow_nonzero("docker", &["rm", "-f", &name]).await;
        return Err(failure);
    }
    Ok(())
}

fn static_build_args(
    name: &str,
    code_dir: &str,
    env_file: &str,
    image: &str,
    command: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = [
        "run",
        "--rm",
        "--name",
        name,
        "--pull",
        "missing",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--env-file",
        env_file,
        "--mount",
    ]
    .map(String::from)
    .into();
    // The source path is agent-built (configured root + validated slug).
    args.push(format!("type=bind,source={code_dir},target=/workspace"));
    // `image` is a validated reference, which never starts with `-`; the
    // command follows it, so Docker passes it to the container untouched.
    args.extend(["--workdir".into(), "/workspace".into(), image.into()]);
    args.extend(command.iter().cloned());
    args
}

/// Static releases are read by the Nginx worker, so unlike the private
/// project directory they are world-readable.
fn static_site_dir(cfg: &AgentConfig, slug: &str) -> PathBuf {
    cfg.static_sites_root.join(slug)
}

async fn create_public_dirs(base: &Path, dir: &Path) -> CoreResult<()> {
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| CoreError::Io(format!("creating release directory: {e}")))?;
    let mut current = dir.to_path_buf();
    loop {
        tokio::fs::set_permissions(
            &current,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .await
        .map_err(|e| CoreError::Io(format!("setting release directory mode: {e}")))?;
        if current == base || !current.pop() || !current.starts_with(base) {
            return Ok(());
        }
    }
}

/// Files and bytes a single static release may hold.
const MAX_PUBLISH_FILES: u64 = 100_000;
const MAX_PUBLISH_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_PUBLISH_DEPTH: usize = 64;

#[derive(Debug, Default)]
struct PublishStats {
    files: u64,
    bytes: u64,
    skipped_total: u64,
    /// First few skipped paths, for the deployment log.
    skipped: Vec<String>,
}

/// Copies regular files and directories from `from` into the new directory
/// `to`. Symlinks, devices, sockets, and FIFOs are skipped, never followed,
/// so a link planted in the repository or by the build cannot publish a
/// host file. `.git` directories are skipped so repository history never
/// becomes public. Files get mode 0644, directories 0755.
fn publish_tree(from: &Path, to: &Path) -> CoreResult<PublishStats> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let io = |what: &str, e: std::io::Error| CoreError::Io(format!("{what}: {e}"));
    std::fs::create_dir(to).map_err(|e| io("creating release", e))?;
    std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| io("setting release mode", e))?;
    let mut stats = PublishStats::default();
    let mut pending = vec![(from.to_path_buf(), to.to_path_buf(), String::new(), 0usize)];
    while let Some((src_dir, dst_dir, prefix, depth)) = pending.pop() {
        if depth > MAX_PUBLISH_DEPTH {
            return Err(CoreError::Validation(
                "publish directory is nested too deeply".into(),
            ));
        }
        let entries =
            std::fs::read_dir(&src_dir).map_err(|e| io("reading publish directory", e))?;
        for entry in entries {
            let entry = entry.map_err(|e| io("reading publish directory", e))?;
            let name = entry.file_name();
            let relative = format!("{prefix}{}", name.to_string_lossy());
            if name == ".git" {
                continue;
            }
            let (src, dst) = (entry.path(), dst_dir.join(&name));
            // lstat: a symlink is reported as a symlink, not its target.
            let meta = std::fs::symlink_metadata(&src).map_err(|e| io("inspecting file", e))?;
            let kind = meta.file_type();
            if kind.is_dir() {
                std::fs::create_dir(&dst).map_err(|e| io("creating release directory", e))?;
                std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755))
                    .map_err(|e| io("setting release directory mode", e))?;
                pending.push((src, dst, format!("{relative}/"), depth + 1));
            } else if kind.is_file() {
                stats.files += 1;
                stats.bytes += meta.len();
                if stats.files > MAX_PUBLISH_FILES || stats.bytes > MAX_PUBLISH_BYTES {
                    return Err(CoreError::Validation(format!(
                        "publish directory exceeds {MAX_PUBLISH_FILES} files or {} GiB",
                        MAX_PUBLISH_BYTES >> 30
                    )));
                }
                let mut input = std::fs::File::open(&src).map_err(|e| io("reading file", e))?;
                // The opened file must be the regular file inspected above,
                // not something swapped in for it since.
                let opened = input.metadata().map_err(|e| io("reading file", e))?;
                if opened.dev() != meta.dev() || opened.ino() != meta.ino() || !opened.is_file() {
                    return Err(CoreError::Validation(format!(
                        "{relative} changed while publishing"
                    )));
                }
                let mut output = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o644)
                    .open(&dst)
                    .map_err(|e| io("writing release file", e))?;
                std::io::copy(&mut input, &mut output).map_err(|e| io("copying file", e))?;
                std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o644))
                    .map_err(|e| io("setting release file mode", e))?;
            } else {
                stats.skipped_total += 1;
                if stats.skipped.len() < 10 {
                    stats.skipped.push(relative);
                }
            }
        }
    }
    Ok(stats)
}

/// Keeps the served release and the newest others, up to
/// [`STATIC_RELEASES_RETAINED`]. Only UUID-named directories are touched.
async fn prune_static_releases(releases: &Path, current: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(releases).await else {
        return;
    };
    let mut others = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == current || uuid::Uuid::parse_str(&name).is_err() {
            continue;
        }
        if let Ok(meta) = tokio::fs::symlink_metadata(entry.path()).await {
            if meta.is_dir() {
                others.push((meta.modified().ok(), entry.path()));
            }
        }
    }
    others.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, path) in others.into_iter().skip(STATIC_RELEASES_RETAINED - 1) {
        tokio::fs::remove_dir_all(path).await.ok();
    }
}

/// The release a static site serves, if it was deployed.
/// Whether the project is a static site (no containers).
pub(crate) fn is_static_project(cfg: &AgentConfig, slug: &str) -> bool {
    project_root(cfg, slug).join(STATIC_MARKER).exists() || static_site_dir(cfg, slug).exists()
}

fn static_release(cfg: &AgentConfig, slug: &str) -> Option<String> {
    std::fs::read_to_string(project_root(cfg, slug).join(STATIC_MARKER))
        .ok()
        .map(|id| id.trim().to_string())
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
}

fn static_service_info(release: &str) -> ComposeServiceInfo {
    ComposeServiceInfo {
        name: panel_core::types::STATIC_SERVICE_NAME.into(),
        container: String::new(),
        image: "nginx (static files)".into(),
        state: "running".into(),
        status: format!("serving release {release}"),
        health: String::new(),
        exit_code: 0,
        ports: Vec::new(),
    }
}

async fn read_owned_domains(root: &Path) -> Vec<String> {
    let Ok(raw) = tokio::fs::read_to_string(root.join(DOMAINS_FILE)).await else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<String>>(&raw)
        .unwrap_or_default()
        .into_iter()
        // The file is agent-written, but it names files we delete: re-check.
        .filter(|domain| validate::is_valid_domain(domain))
        .collect()
}

async fn write_owned_domains(root: &Path, bindings: &[ComposeDomainBinding]) -> CoreResult<()> {
    let domains: Vec<&str> = bindings.iter().map(|b| b.domain.as_str()).collect();
    let body = serde_json::to_string(&domains)
        .map_err(|e| CoreError::External(format!("encoding domain list: {e}")))?;
    tokio::fs::write(root.join(DOMAINS_FILE), body)
        .await
        .map_err(|e| CoreError::Io(format!("writing domain list: {e}")))
}

/// Fetches or writes the project source and returns the Compose file path
/// plus, for Git, the deployed commit. An existing checkout of the same
/// remote is updated in place with a shallow fetch instead of a fresh clone.
async fn materialize_source(
    cfg: &AgentConfig,
    params: &DeployComposeProjectParams,
    root: &Path,
    code_dir: &Path,
    log: &mut DeployLog,
) -> CoreResult<(PathBuf, Option<String>)> {
    let credentials = params.git_credentials.as_ref();
    match &params.source {
        ComposeSource::Raw { compose_yaml } => {
            reset_dir(code_dir).await?;
            let path = code_dir.join(DEFAULT_COMPOSE_FILE);
            tokio::fs::write(&path, compose_yaml)
                .await
                .map_err(|e| CoreError::Io(format!("writing Compose YAML: {e}")))?;
            Ok((path, None))
        }
        ComposeSource::Git {
            repository_url,
            branch,
            compose_path,
        } => {
            let commit = checkout(root, code_dir, repository_url, branch, credentials, log).await?;
            Ok((code_dir.join(compose_path), commit))
        }
        ComposeSource::Application(spec) => match &spec.build {
            ApplicationBuild::Image { .. } => {
                reset_dir(code_dir).await?;
                let path = code_dir.join(DEFAULT_COMPOSE_FILE);
                let body = render_application(spec, root, &params.project_slug)?;
                write_generated_file(&path, &body).await?;
                Ok((path, None))
            }
            ApplicationBuild::Dockerfile {
                repository_url,
                branch,
                context_path,
                dockerfile_path,
                ..
            } => {
                let commit =
                    checkout(root, code_dir, repository_url, branch, credentials, log).await?;
                let context = code_dir.join(context_path);
                ensure_inside_named(code_dir, &context, "build context").await?;
                ensure_inside_named(code_dir, &context.join(dockerfile_path), "Dockerfile").await?;
                let path = code_dir.join(APPLICATION_COMPOSE_FILE);
                let body = render_application(spec, root, &params.project_slug)?;
                write_generated_file(&path, &body).await?;
                Ok((path, commit))
            }
            ApplicationBuild::Builder {
                builder,
                repository_url,
                branch,
                context_path,
            } => {
                let commit =
                    checkout(root, code_dir, repository_url, branch, credentials, log).await?;
                let context = code_dir.join(context_path);
                ensure_inside_named(code_dir, &context, "build context").await?;
                // Builders follow the path they are given, so hand them the
                // resolved directory rather than one that crosses a link.
                let context = tokio::fs::canonicalize(&context)
                    .await
                    .map_err(|e| CoreError::Io(format!("resolving build context: {e}")))?;
                build_with(cfg, *builder, &context, root, &params.project_slug, log).await?;
                let path = code_dir.join(APPLICATION_COMPOSE_FILE);
                let body = render_application(spec, root, &params.project_slug)?;
                write_generated_file(&path, &body).await?;
                Ok((path, commit))
            }
        },
        ComposeSource::Static(_) => Err(CoreError::Validation(
            "static sites are not deployed through Compose".into(),
        )),
        ComposeSource::Database(spec) => {
            let database = params.database.as_ref().ok_or_else(|| {
                CoreError::Validation("a database service needs its port and credentials".into())
            })?;
            write_database_files(spec, database, root).await?;
            reset_dir(code_dir).await?;
            let path = code_dir.join(DEFAULT_COMPOSE_FILE);
            let body = render_database(spec, database.loopback_port, root)?;
            write_generated_file(&path, &body).await?;
            Ok((path, None))
        }
    }
}

#[cfg(feature = "builders")]
async fn build_with(
    cfg: &AgentConfig,
    builder: panel_core::types::BuildTool,
    context: &Path,
    root: &Path,
    slug: &str,
    log: &mut DeployLog,
) -> CoreResult<()> {
    let image = panel_core::types::built_image_tag(slug);
    super::builders::build_image(cfg, builder, context, &root.join("build"), &image, log).await
}

#[cfg(not(feature = "builders"))]
async fn build_with(
    _cfg: &AgentConfig,
    builder: panel_core::types::BuildTool,
    _context: &Path,
    _root: &Path,
    _slug: &str,
    _log: &mut DeployLog,
) -> CoreResult<()> {
    Err(CoreError::PermissionDenied(format!(
        "this agent was built without application builders, so {} is unavailable; \
         re-run the installer and enable them",
        builder.as_str()
    )))
}

/// Clones `repository_url` into `code_dir`, or updates an existing checkout
/// of the same remote in place. Returns the checked-out commit.
async fn checkout(
    root: &Path,
    code_dir: &Path,
    repository_url: &str,
    branch: &str,
    credentials: Option<&panel_core::adapters::GitHttpCredentials>,
    log: &mut DeployLog,
) -> CoreResult<Option<String>> {
    let auth = git_auth::for_remote(root, repository_url, credentials).await?;
    log.step(&format!("Git access: {}", auth.description))
        .await?;
    let env = auth.env();
    let dir = code_dir.to_string_lossy().into_owned();
    let reusable = code_dir.join(".git").is_dir()
        && run("git", &["-C", &dir, "remote", "get-url", "origin"])
            .await
            .is_ok_and(|url| url.trim() == repository_url);
    let fetched = reusable && update_checkout(&dir, branch, &env, log).await?;
    if !fetched {
        reset_dir(code_dir).await?;
        tokio::fs::remove_dir(code_dir).await.ok();
        log.step(&format!("cloning {repository_url} ({branch})"))
            .await?;
        let args = git_clone_args(branch, repository_url, &dir);
        let code = run_streamed("git", &args, &env, log, GIT_TIMEOUT).await?;
        if code != 0 {
            return Err(CoreError::External(format!(
                "Git clone failed (exit code {code}); see the deployment log"
            )));
        }
    }
    let commit = run("git", &["-C", &dir, "rev-parse", "HEAD"])
        .await
        .ok()
        .map(|sha| sha.trim().to_string())
        .filter(|sha| sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()));
    if let Some(sha) = &commit {
        log.step(&format!("source at commit {sha}")).await?;
    }
    Ok(commit)
}

/// Writes a panel-generated file inside a checkout. Whatever the repository
/// put at that path (a symlink to a host file, a directory) is removed first
/// and the file is created fresh, so the write can never follow a link.
pub(crate) async fn write_generated_file(path: &Path, body: &str) -> CoreResult<()> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.is_dir() => {
            return Err(CoreError::Validation(format!(
                "source tree has a directory at the generated path {}",
                path.file_name().unwrap_or_default().to_string_lossy()
            )))
        }
        Ok(_) => tokio::fs::remove_file(path)
            .await
            .map_err(|e| CoreError::Io(format!("replacing generated Compose file: {e}")))?,
        Err(_) => {}
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(|e| CoreError::Io(format!("writing generated Compose file: {e}")))?;
    tokio::io::AsyncWriteExt::write_all(&mut file, body.as_bytes())
        .await
        .map_err(|e| CoreError::Io(format!("writing generated Compose file: {e}")))
}

/// Renders a single-service application as Compose YAML. Values are placed
/// through `serde_yaml`, never string-interpolated, so no input can add keys.
/// The project environment file becomes the container's `env_file`.
fn render_application(spec: &ApplicationSpec, root: &Path, slug: &str) -> CoreResult<String> {
    use serde_yaml::{Mapping, Value};
    fn key(k: &str) -> Value {
        Value::String(k.into())
    }
    let mut service = Mapping::new();
    match &spec.build {
        ApplicationBuild::Image { image } => {
            service.insert(key("image"), Value::String(image.clone()));
        }
        ApplicationBuild::Dockerfile {
            context_path,
            dockerfile_path,
            target,
            ..
        } => {
            let mut build = Mapping::new();
            build.insert(key("context"), Value::String(format!("./{context_path}")));
            build.insert(key("dockerfile"), Value::String(dockerfile_path.clone()));
            if let Some(target) = target {
                build.insert(key("target"), Value::String(target.clone()));
            }
            service.insert(key("build"), Value::Mapping(build));
        }
        ApplicationBuild::Builder { .. } => {
            // Built by `builders` into the local image store before `up`.
            service.insert(
                key("image"),
                Value::String(panel_core::types::built_image_tag(slug)),
            );
            service.insert(key("pull_policy"), key("never"));
        }
    }
    service.insert(
        key("restart"),
        Value::String(spec.restart.as_compose().into()),
    );
    service.insert(
        key("env_file"),
        Value::Sequence(vec![Value::String(
            root.join(ENV_FILE).to_string_lossy().into_owned(),
        )]),
    );
    if let Some(port) = spec.container_port {
        service.insert(
            key("expose"),
            Value::Sequence(vec![Value::String(port.to_string())]),
        );
    }
    if let Some(mb) = spec.memory_limit_mb {
        service.insert(key("mem_limit"), Value::String(format!("{mb}m")));
    }
    if let Some(millis) = spec.cpu_limit_millis {
        service.insert(
            key("cpus"),
            Value::String(format!("{}.{:03}", millis / 1000, millis % 1000)),
        );
    }
    if let Some(check) = &spec.health_check {
        let mut test = vec![Value::String("CMD".into())];
        test.extend(check.command.iter().cloned().map(Value::String));
        let mut health = Mapping::new();
        health.insert(key("test"), Value::Sequence(test));
        health.insert(
            key("interval"),
            Value::String(format!("{}s", check.interval_secs)),
        );
        health.insert(
            key("timeout"),
            Value::String(format!("{}s", check.timeout_secs)),
        );
        health.insert(key("retries"), Value::Number(check.retries.into()));
        health.insert(
            key("start_period"),
            Value::String(format!("{}s", check.start_period_secs)),
        );
        service.insert(key("healthcheck"), Value::Mapping(health));
    }
    let mut volumes = Mapping::new();
    if !spec.volumes.is_empty() {
        let mounts = spec
            .volumes
            .iter()
            .map(|v| {
                let mut mount = Mapping::new();
                mount.insert(key("type"), key("volume"));
                mount.insert(key("source"), Value::String(v.name.clone()));
                mount.insert(key("target"), Value::String(v.target.clone()));
                Value::Mapping(mount)
            })
            .collect();
        service.insert(key("volumes"), Value::Sequence(mounts));
        for v in &spec.volumes {
            volumes.insert(
                Value::String(v.name.clone()),
                Value::Mapping(Mapping::new()),
            );
        }
    }
    let mut services = Mapping::new();
    services.insert(
        Value::String(spec.service_name.clone()),
        Value::Mapping(service),
    );
    let mut doc = Mapping::new();
    doc.insert(key("services"), Value::Mapping(services));
    if !volumes.is_empty() {
        doc.insert(key("volumes"), Value::Mapping(volumes));
    }
    let body = serde_yaml::to_string(&Value::Mapping(doc))
        .map_err(|e| CoreError::External(format!("rendering application Compose: {e}")))?;
    Ok(format!(
        "# Generated by scontrol from the application settings; do not edit.\n{body}"
    ))
}

/// Writes the generated credentials: `db.env` (0600) for every engine and,
/// for Redis, the 0400 config the server reads after dropping to its user.
async fn write_database_files(
    spec: &DatabaseServiceSpec,
    database: &DatabaseDeployment,
    root: &Path,
) -> CoreResult<()> {
    write_environment(
        &root.join(DATABASE_ENV_FILE),
        &spec.container_environment(&database.credentials),
    )
    .await?;
    let redis_config = root.join(REDIS_CONFIG_FILE);
    if spec.engine == panel_core::types::ManagedDatabaseEngine::Redis {
        // Recreate rather than rewrite: the file belongs to the container
        // user and is read-only.
        tokio::fs::remove_file(&redis_config).await.ok();
        write_private_file(
            &redis_config,
            &DatabaseServiceSpec::redis_config(&database.credentials),
        )
        .await?;
        #[cfg(unix)]
        {
            std::os::unix::fs::chown(
                &redis_config,
                Some(REDIS_CONTAINER_UID),
                Some(REDIS_CONTAINER_UID),
            )
            .map_err(|e| CoreError::Io(format!("handing the Redis config to its user: {e}")))?;
            tokio::fs::set_permissions(
                &redis_config,
                std::os::unix::fs::PermissionsExt::from_mode(0o400),
            )
            .await
            .map_err(|e| CoreError::Io(format!("protecting the Redis config: {e}")))?;
        }
    } else {
        tokio::fs::remove_file(&redis_config).await.ok();
    }
    Ok(())
}

/// Renders a database service from its engine template through
/// `serde_yaml` values. The port is published on loopback only, data is a
/// named volume, credentials come from the agent's own env files, and the
/// health check is exec form without a password.
fn render_database(
    spec: &DatabaseServiceSpec,
    loopback_port: u16,
    root: &Path,
) -> CoreResult<String> {
    use serde_yaml::{Mapping, Value};
    fn key(k: &str) -> Value {
        Value::String(k.into())
    }
    fn strings<'a>(items: impl IntoIterator<Item = &'a str>) -> Value {
        Value::Sequence(items.into_iter().map(|s| Value::String(s.into())).collect())
    }
    let engine = spec.engine;
    let mut service = Mapping::new();
    service.insert(key("image"), Value::String(engine.image(&spec.version)));
    service.insert(key("restart"), key("unless-stopped"));
    let env = root.join(ENV_FILE).to_string_lossy().into_owned();
    let db_env = root.join(DATABASE_ENV_FILE).to_string_lossy().into_owned();
    // Later files win, so user variables cannot replace the credentials.
    service.insert(key("env_file"), strings([env.as_str(), db_env.as_str()]));
    service.insert(
        key("ports"),
        strings([format!("127.0.0.1:{loopback_port}:{}", engine.container_port()).as_str()]),
    );
    let mut mount = Mapping::new();
    mount.insert(key("type"), key("volume"));
    mount.insert(
        key("source"),
        key(panel_core::database_services::DATABASE_VOLUME_NAME),
    );
    mount.insert(key("target"), key(engine.data_path(&spec.version)));
    service.insert(key("volumes"), Value::Sequence(vec![Value::Mapping(mount)]));
    service.insert(key("security_opt"), strings(["no-new-privileges:true"]));
    if let Some(mb) = spec.memory_limit_mb {
        service.insert(key("mem_limit"), Value::String(format!("{mb}m")));
    }
    if let Some(millis) = spec.cpu_limit_millis {
        service.insert(
            key("cpus"),
            Value::String(format!("{}.{:03}", millis / 1000, millis % 1000)),
        );
    }
    let mut test = vec![key("CMD")];
    test.extend(spec.health_check().into_iter().map(Value::String));
    let mut health = Mapping::new();
    health.insert(key("test"), Value::Sequence(test));
    health.insert(key("interval"), key("10s"));
    health.insert(key("timeout"), key("5s"));
    health.insert(key("retries"), Value::Number(10.into()));
    health.insert(key("start_period"), key("30s"));
    service.insert(key("healthcheck"), Value::Mapping(health));

    let mut doc = Mapping::new();
    if engine == panel_core::types::ManagedDatabaseEngine::Redis {
        let target = format!("/run/secrets/{REDIS_SECRET_NAME}");
        service.insert(key("command"), strings(["redis-server", target.as_str()]));
        service.insert(key("secrets"), strings([REDIS_SECRET_NAME]));
        let mut secret = Mapping::new();
        secret.insert(
            key("file"),
            Value::String(root.join(REDIS_CONFIG_FILE).to_string_lossy().into_owned()),
        );
        let mut secrets = Mapping::new();
        secrets.insert(key(REDIS_SECRET_NAME), Value::Mapping(secret));
        doc.insert(key("secrets"), Value::Mapping(secrets));
    }
    let mut services = Mapping::new();
    services.insert(key(DATABASE_SERVICE_NAME), Value::Mapping(service));
    doc.insert(key("services"), Value::Mapping(services));
    let mut volumes = Mapping::new();
    volumes.insert(
        key(panel_core::database_services::DATABASE_VOLUME_NAME),
        Value::Mapping(Mapping::new()),
    );
    doc.insert(key("volumes"), Value::Mapping(volumes));
    let body = serde_yaml::to_string(&Value::Mapping(doc))
        .map_err(|e| CoreError::External(format!("rendering database Compose: {e}")))?;
    Ok(format!(
        "# Generated by scontrol from the database settings; do not edit.\n{body}"
    ))
}

/// Shallow-fetches `branch` into an existing checkout and resets to it.
/// Returns `false` (caller re-clones) when the fetch fails.
async fn update_checkout(
    dir: &str,
    branch: &str,
    env: &[(&str, &str)],
    log: &mut DeployLog,
) -> CoreResult<bool> {
    log.step(&format!("fetching {branch}")).await?;
    let fetch = git_fetch_args(dir, branch);
    if run_streamed("git", &fetch, env, log, GIT_TIMEOUT).await? != 0 {
        log.step("fetch failed; re-cloning").await?;
        return Ok(false);
    }
    let reset = ["-C", dir, "reset", "--hard", "FETCH_HEAD"];
    let clean = ["-C", dir, "clean", "-ffdx"];
    Ok(
        run_streamed("git", &reset, env, log, GIT_TIMEOUT).await? == 0
            && run_streamed("git", &clean, env, log, GIT_TIMEOUT).await? == 0,
    )
}

async fn reset_dir(dir: &Path) -> CoreResult<()> {
    if dir.exists() {
        tokio::fs::remove_dir_all(dir)
            .await
            .map_err(|e| CoreError::Io(format!("clearing previous source: {e}")))?;
    }
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| CoreError::Io(format!("creating source directory: {e}")))
}

pub(crate) async fn create_private_dir(dir: &Path) -> CoreResult<()> {
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| CoreError::Io(format!("creating project root: {e}")))?;
    #[cfg(unix)]
    tokio::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .await
        .map_err(|e| CoreError::Io(format!("protecting project root: {e}")))?;
    Ok(())
}

/// Rejects a Compose path that resolves (e.g. through a symlink committed to
/// the repository) outside the project's code directory.
async fn ensure_inside(code_dir: &Path, compose_path: &Path) -> CoreResult<()> {
    ensure_inside_named(code_dir, compose_path, "Compose file").await
}

async fn ensure_inside_named(code_dir: &Path, path: &Path, what: &str) -> CoreResult<()> {
    let base = tokio::fs::canonicalize(code_dir)
        .await
        .map_err(|e| CoreError::Io(format!("resolving source directory: {e}")))?;
    let resolved = tokio::fs::canonicalize(path)
        .await
        .map_err(|_| CoreError::Validation(format!("{what} not found in source")))?;
    if !resolved.starts_with(&base) {
        return Err(CoreError::Validation(format!(
            "{what} escapes the project source directory"
        )));
    }
    Ok(())
}

/// Projects deployed before the environment moved out of the source tree
/// kept it at `code/.env`; adopt it once so a redeploy keeps the values.
async fn adopt_legacy_env_file(root: &Path, env_path: &Path) {
    let legacy = root.join("code").join(".env");
    if !env_path.exists() && legacy.is_file() {
        tokio::fs::rename(&legacy, env_path).await.ok();
    }
}

async fn write_environment(path: &Path, environment: &[(String, String)]) -> CoreResult<()> {
    let mut body = format!("{ENV_FORMAT}\n");
    for (key, value) in environment {
        // Newlines are rejected in validation, so one key/value occupies one
        // line.
        body.push_str(key);
        body.push('=');
        body.push_str(&encode_env_value(value));
        body.push('\n');
    }
    write_private_file(path, &body).await
}

/// Encodes one value for the Compose `.env` parser (compose-go `dotenv`),
/// which reads both `--env-file` and the services' `env_file`.
///
/// Values made only of plain characters are written as they are, so files
/// stay readable. Anything else is double-quoted:
/// - unquoted, ` #` starts an inline comment (`p #ss` would become `p`),
///   trailing whitespace is trimmed, and leading quotes start a quoted value;
/// - inside double quotes, `\` and `"` are escaped, so backslash sequences
///   such as `\n` in a Windows path or JSON reach the container literally.
///
/// `$` is literal (`$$`), except a braced reference `${NAME}` or
/// `${NAME:-default}` (also `-`, `:?`, `?`, `:+`, `+`), which Compose still
/// interpolates on purpose, including a self-reference like
/// `PATH=${PATH}:/opt/bin`. A password such as `pa$word` or `a$$b` thus
/// arrives unchanged, instead of having `$word` replaced by an empty string.
/// Single quotes are not used because they turn off those references.
fn encode_env_value(value: &str) -> String {
    if value.chars().all(is_plain_env_char) {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    let mut rest = value;
    while let Some(c) = rest.chars().next() {
        if c == '$' {
            if let Some(len) = env_reference_len(rest) {
                out.push_str(&rest[..len]);
                rest = &rest[len..];
                continue;
            }
            out.push_str("$$");
        } else {
            if c == '\\' || c == '"' {
                out.push('\\');
            }
            out.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    out.push('"');
    out
}

/// Characters Compose reads literally in an unquoted value anywhere in it.
fn is_plain_env_char(c: char) -> bool {
    !(c.is_whitespace() || c.is_control() || matches!(c, '#' | '"' | '\'' | '\\' | '$' | '`'))
}

/// Length of a braced variable reference at the start of `s` (which starts
/// with `$`): `${NAME}` or `${NAME<op>default}` with `op` one of `:-`, `-`,
/// `:?`, `?`, `:+`, `+`, and a default without `$`, `{`, `}`, `"` or `\`
/// (nested references are treated as literal text).
fn env_reference_len(s: &str) -> Option<usize> {
    let body = s.strip_prefix("${")?;
    let end = body.find('}')?;
    let inner = &body[..end];
    let name_len = inner
        .find(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
        .unwrap_or(inner.len());
    if !inner.starts_with(|c: char| c == '_' || c.is_ascii_alphabetic()) {
        return None;
    }
    let modifier = &inner[name_len..];
    let default = if modifier.is_empty() {
        ""
    } else {
        [":-", ":?", ":+", "-", "?", "+"]
            .iter()
            .find_map(|op| modifier.strip_prefix(op))?
    };
    if default.contains(['$', '{', '"', '\\']) {
        return None;
    }
    Some("${".len() + end + 1)
}

/// Reverses [`encode_env_value`] only for files bearing [`ENV_FORMAT`].
/// Legacy values must never be guessed from their leading/trailing quotes.
fn decode_env_value(raw: &str) -> String {
    let Some(inner) = raw
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return raw.to_string();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next().unwrap_or('\\')),
            '$' if chars.peek() == Some(&'$') => {
                chars.next();
                out.push('$');
            }
            _ => out.push(c),
        }
    }
    out
}

/// Replaces `path` with `body`, readable by root only (0600).
pub(crate) async fn write_private_file(path: &Path, body: &str) -> CoreResult<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(path)
        .await
        .map_err(|e| CoreError::Io(format!("writing environment file: {e}")))?;
    tokio::io::AsyncWriteExt::write_all(&mut file, body.as_bytes())
        .await
        .map_err(|e| CoreError::Io(format!("writing environment file: {e}")))?;
    #[cfg(unix)]
    tokio::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .await
        .map_err(|e| CoreError::Io(format!("protecting environment file: {e}")))?;
    Ok(())
}

/// Reads the existing environment file (only to mask its values in logs).
/// A missing file becomes an empty one so `--env-file` always resolves.
pub(crate) async fn read_environment(path: &Path) -> CoreResult<Vec<(String, String)>> {
    match tokio::fs::read_to_string(path).await {
        Ok(body) => parse_environment(&body),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            write_environment(path, &[]).await?;
            Ok(Vec::new())
        }
        Err(e) => Err(CoreError::Io(format!("reading environment file: {e}"))),
    }
}

fn encoded_environment(body: &str) -> CoreResult<bool> {
    match body.lines().next() {
        Some(ENV_FORMAT) => Ok(true),
        Some(header) if header.starts_with(ENV_FORMAT_PREFIX) => Err(CoreError::Validation(
            "unsupported environment file format".into(),
        )),
        _ => Ok(false),
    }
}

fn parse_environment(body: &str) -> CoreResult<Vec<(String, String)>> {
    let encoded = encoded_environment(body)?;
    Ok(body
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| {
            (
                key.to_string(),
                if encoded {
                    decode_env_value(value)
                } else {
                    value.to_string()
                },
            )
        })
        .collect())
}

/// Parses and validates the Compose file, then checks that every host path
/// it names (relative bind mounts, `env_file`, build contexts, secret and
/// config files) resolves inside the source tree, so a symlink committed to
/// the repository cannot point Docker at a host file. `allowed_env_file` is
/// the project's own environment file, which generated application files
/// reference by absolute path.
async fn validate_compose_file(
    path: &Path,
    code_dir: &Path,
    agent_files: &[PathBuf],
) -> CoreResult<Yaml> {
    let body = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| CoreError::Validation(format!("cannot read Compose file: {e}")))?;
    let yaml = expand_merges(
        serde_yaml::from_str(&body)
            .map_err(|e| CoreError::Validation(format!("invalid Compose YAML: {e}")))?,
    )?;
    let services = yaml
        .get("services")
        .and_then(Yaml::as_mapping)
        .ok_or_else(|| CoreError::Validation("Compose file requires a services mapping".into()))?;
    if services.is_empty() || services.len() > 64 {
        return Err(CoreError::Validation(
            "Compose must define 1..=64 services".into(),
        ));
    }
    let host_paths = compose_policy(&yaml, agent_files)?;
    for relative in host_paths {
        ensure_resolves_inside(code_dir, &relative).await?;
    }
    Ok(yaml)
}

/// Checks a relative host path the way Docker will use it: the deepest
/// existing ancestor (Docker creates missing bind directories) must
/// canonicalize inside the source tree.
async fn ensure_resolves_inside(code_dir: &Path, relative: &str) -> CoreResult<()> {
    let base = tokio::fs::canonicalize(code_dir)
        .await
        .map_err(|e| CoreError::Io(format!("resolving source directory: {e}")))?;
    let mut candidate = base.join(relative);
    loop {
        match tokio::fs::canonicalize(&candidate).await {
            Ok(resolved) if resolved.starts_with(&base) => return Ok(()),
            Ok(_) => {
                return Err(CoreError::Validation(format!(
                    "host path {relative} escapes the project source directory"
                )))
            }
            Err(_) => {
                if !candidate.pop() || !candidate.starts_with(&base) {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
fn reject_unsafe_compose_features(yaml: &Yaml) -> CoreResult<()> {
    compose_policy(yaml, &[]).map(|_| ())
}

/// Capabilities that let a container escape or read the host.
const FORBIDDEN_CAPABILITIES: [&str; 8] = [
    "ALL",
    "SYS_ADMIN",
    "SYS_MODULE",
    "SYS_RAWIO",
    "SYS_PTRACE",
    "SYS_BOOT",
    "DAC_READ_SEARCH",
    "BPF",
];

/// A host path relative to the project directory: no absolute path, `~`,
/// `..` segment, or `$` interpolation (which could pull in the agent's own
/// environment, e.g. `${HOME}`).
fn safe_relative_host_path(path: &str) -> Option<String> {
    if path.is_empty()
        || path.starts_with('/')
        || path.starts_with('~')
        || path.contains(['$', '\0', '\\'])
        || path.contains("://")
        || path.split('/').any(|segment| segment == "..")
    {
        return None;
    }
    Some(path.to_string())
}

/// Static Compose policy. Returns the relative host paths the file names so
/// the caller can check they resolve inside the source tree.
/// `agent_files` are the agent's own files outside the source tree (the
/// environment file, database credentials) that generated Compose files
/// reference by absolute path; nothing else may be named that way.
fn expand_merges(mut yaml: Yaml) -> CoreResult<Yaml> {
    fn normalize(value: &mut Yaml, depth: usize) -> CoreResult<()> {
        if depth > 64 {
            return Err(CoreError::Validation(
                "Compose nesting exceeds 64 levels".into(),
            ));
        }
        // serde_yaml merges a parent before its children; nested aliases can
        // otherwise leave an inherited << unresolved. Normalize bottom-up.
        match value {
            Yaml::Mapping(map) => {
                for child in map.values_mut() {
                    normalize(child, depth + 1)?;
                }
            }
            Yaml::Sequence(items) => {
                for child in items {
                    normalize(child, depth + 1)?;
                }
            }
            Yaml::Tagged(tag) => normalize(&mut tag.value, depth + 1)?,
            _ => {}
        }
        value
            .apply_merge()
            .map_err(|e| CoreError::Validation(format!("invalid Compose merge: {e}")))
    }
    normalize(&mut yaml, 0)?;
    Ok(yaml)
}

fn compose_policy(yaml: &Yaml, agent_files: &[PathBuf]) -> CoreResult<Vec<String>> {
    // Compose resolves anchors before interpreting security and resource options.
    let yaml = expand_merges(yaml.clone())?;
    let is_agent_file = |path: &str| agent_files.iter().any(|f| Path::new(path) == f);
    let mut host_paths = Vec::new();
    let Some(root) = yaml.as_mapping() else {
        return Err(CoreError::Validation(
            "Compose file must be a mapping".into(),
        ));
    };
    if root.contains_key("include") {
        return Err(CoreError::Validation(
            "Compose `include` is not supported; use a single Compose file".into(),
        ));
    }
    for section in ["secrets", "configs"] {
        if let Some(entries) = yaml.get(section).and_then(Yaml::as_mapping) {
            for (name, entry) in entries {
                if let Some(file) = entry.get("file") {
                    if file.as_str().is_some_and(is_agent_file) {
                        continue;
                    }
                    let path =
                        file.as_str()
                            .and_then(safe_relative_host_path)
                            .ok_or_else(|| {
                                CoreError::Validation(format!(
                                    "{section} entry {} must use a file inside the source tree",
                                    name.as_str().unwrap_or("unknown")
                                ))
                            })?;
                    host_paths.push(path);
                }
            }
        }
    }
    if let Some(volumes) = yaml.get("volumes").and_then(Yaml::as_mapping) {
        for (name, volume) in volumes {
            if volume.get("driver_opts").is_some() {
                return Err(CoreError::Validation(format!(
                    "volume {} sets driver_opts, which can bind host paths",
                    name.as_str().unwrap_or("unknown")
                )));
            }
        }
    }
    let Some(services) = yaml.get("services").and_then(Yaml::as_mapping) else {
        return Ok(host_paths);
    };
    for (name, service) in services {
        let service_name = name.as_str().unwrap_or("unknown");
        let forbid = |what: &str| {
            Err(CoreError::Validation(format!(
                "service {service_name} {what}"
            )))
        };
        let Some(map) = service.as_mapping() else {
            return forbid("must be a mapping");
        };
        let host_namespace = ["network_mode", "pid", "ipc", "uts", "cgroup", "userns_mode"]
            .iter()
            .any(|key| map.get(*key).and_then(Yaml::as_str) == Some("host"));
        let dangerous_capability =
            map.get("cap_add")
                .and_then(Yaml::as_sequence)
                .is_some_and(|caps| {
                    caps.iter().any(|cap| {
                        let cap = cap.as_str().unwrap_or("ALL").to_ascii_uppercase();
                        let cap = cap.strip_prefix("CAP_").unwrap_or(&cap);
                        FORBIDDEN_CAPABILITIES.contains(&cap)
                    })
                });
        let unconfined_security = map
            .get("security_opt")
            .and_then(Yaml::as_sequence)
            .is_some_and(|opts| {
                opts.iter().any(|opt| {
                    let opt = opt.as_str().unwrap_or("unconfined").replace(':', "=");
                    opt.ends_with("=unconfined") || opt == "label=disable"
                })
            });
        if map.get("privileged").and_then(Yaml::as_bool) == Some(true)
            || host_namespace
            || map.get("devices").is_some()
            || map.get("device_cgroup_rules").is_some()
            || dangerous_capability
            || unconfined_security
        {
            return forbid("requests a forbidden host privilege");
        }
        if map.contains_key("label_file") {
            return forbid("uses label_file, which reads host files");
        }
        if map
            .get("extends")
            .is_some_and(|extends| extends.get("file").is_some())
        {
            return forbid("extends another file; only same-file extends is supported");
        }
        if let Some(build) = map.get("build") {
            let (context, dockerfile) = match build {
                Yaml::String(context) => (Some(context.as_str()), None),
                Yaml::Mapping(spec) => {
                    for key in ["additional_contexts", "secrets", "ssh"] {
                        if spec.contains_key(key) {
                            return forbid(&format!("uses build.{key}, which reaches host files"));
                        }
                    }
                    (
                        spec.get("context").and_then(Yaml::as_str),
                        spec.get("dockerfile").and_then(Yaml::as_str),
                    )
                }
                _ => return forbid("has an invalid build section"),
            };
            let context = context.unwrap_or(".");
            let Some(context_path) = safe_relative_host_path(context) else {
                return forbid("has a build context outside the source tree");
            };
            if let Some(dockerfile) = dockerfile {
                let Some(file) = safe_relative_host_path(dockerfile) else {
                    return forbid("has a Dockerfile outside the source tree");
                };
                host_paths.push(format!("{context_path}/{file}"));
            }
            host_paths.push(context_path);
        }
        if let Some(env_files) = map.get("env_file") {
            let entries: Vec<&Yaml> = match env_files {
                Yaml::Sequence(seq) => seq.iter().collect(),
                other => vec![other],
            };
            for entry in entries {
                let path = entry
                    .as_str()
                    .or_else(|| entry.get("path").and_then(Yaml::as_str))
                    .unwrap_or_default();
                if is_agent_file(path) {
                    continue;
                }
                match safe_relative_host_path(path) {
                    Some(path) => host_paths.push(path),
                    None => return forbid("reads an env_file outside the source tree"),
                }
            }
        }
        if let Some(volumes) = map.get("volumes").and_then(Yaml::as_sequence) {
            for volume in volumes {
                if let Some(spec) = volume.as_str() {
                    let source = spec.split(':').next().unwrap_or_default();
                    let is_named = !source.is_empty()
                        && !source.contains(['/', '~', '$'])
                        && !source.starts_with('.');
                    if is_named || !spec.contains(':') {
                        // `name:/target`, or an anonymous volume `/target`.
                        continue;
                    }
                    match safe_relative_host_path(source) {
                        Some(path)
                            if path.trim_start_matches("./") != "."
                                && !path.trim_start_matches("./").is_empty() =>
                        {
                            host_paths.push(path)
                        }
                        _ => return forbid("uses a forbidden host bind mount"),
                    }
                } else if let Some(spec) = volume.as_mapping() {
                    if spec.get("type").and_then(Yaml::as_str) != Some("volume")
                        && spec.get("type").and_then(Yaml::as_str) != Some("tmpfs")
                    {
                        return forbid("uses a forbidden host bind mount");
                    }
                } else {
                    return forbid("uses a forbidden host bind mount");
                }
            }
        }
    }
    Ok(host_paths)
}

pub(crate) struct ProjectPaths {
    code_dir: PathBuf,
    compose: PathBuf,
    env: Option<PathBuf>,
    override_file: Option<PathBuf>,
}

pub(crate) fn project_root(cfg: &AgentConfig, slug: &str) -> PathBuf {
    cfg.docker_projects_root.join(slug)
}

pub(crate) fn existing_project_paths(cfg: &AgentConfig, slug: &str) -> CoreResult<ProjectPaths> {
    if !validate::is_valid_project_slug(slug) {
        return Err(CoreError::Validation(format!(
            "invalid project slug: {slug}"
        )));
    }
    let root = project_root(cfg, slug);
    let code_dir = root.join("code");
    let marker = std::fs::read_to_string(root.join(COMPOSE_PATH_MARKER)).map_err(|_| {
        CoreError::NotFound(format!("Compose metadata not found for project {slug}"))
    })?;
    let relative = marker.trim();
    if !validate::is_valid_compose_path(relative) {
        return Err(CoreError::Validation(format!(
            "invalid stored Compose path for project {slug}"
        )));
    }
    let compose = code_dir.join(relative);
    if !compose.exists() {
        return Err(CoreError::NotFound(format!(
            "Compose file not found for project {slug}"
        )));
    }
    // Same files as the last deployment, so `ps`/`stop`/`down` see the same
    // project model (including loopback ports published for domains).
    let env = [root.join(ENV_FILE), code_dir.join(".env")]
        .into_iter()
        .find(|path| path.is_file());
    let override_file = Some(root.join(OVERRIDE_FILE)).filter(|path| path.is_file());
    Ok(ProjectPaths {
        code_dir,
        compose,
        env,
        override_file,
    })
}

async fn persist_compose_path(root: &Path, code_dir: &Path, compose_path: &Path) -> CoreResult<()> {
    let relative = compose_path
        .strip_prefix(code_dir)
        .map_err(|_| CoreError::Validation("Compose path escaped project code directory".into()))?
        .to_string_lossy()
        .into_owned();
    if !validate::is_valid_compose_path(&relative) {
        return Err(CoreError::Validation("invalid Compose path".into()));
    }
    tokio::fs::write(root.join(COMPOSE_PATH_MARKER), relative)
        .await
        .map_err(|e| CoreError::Io(format!("writing Compose metadata: {e}")))
}

// Argv builders. Each user-influenced value is one discrete argument, and
// positional Git values follow `--` so they can never be read as options.

fn git_clone_args<'a>(branch: &'a str, repository_url: &'a str, dir: &'a str) -> [&'a str; 9] {
    [
        "clone",
        "--depth",
        "1",
        "--single-branch",
        "--branch",
        branch,
        "--",
        repository_url,
        dir,
    ]
}

fn git_fetch_args<'a>(dir: &'a str, branch: &'a str) -> [&'a str; 9] {
    [
        "-C", dir, "fetch", "--depth", "1", "--prune", "origin", "--", branch,
    ]
}

fn certbot_webroot_args<'a>(webroot: &'a str, domain: &'a str, email: &'a str) -> [&'a str; 11] {
    [
        "certonly",
        "--webroot",
        "-w",
        webroot,
        "-d",
        domain,
        "--non-interactive",
        "--agree-tos",
        "--keep-until-expiring",
        "-m",
        email,
    ]
}

fn compose_up_args(
    slug: &str,
    paths: &ProjectPaths,
    build: bool,
    pull_images: bool,
) -> Vec<String> {
    let mut args = compose_args(slug, paths);
    args.extend(["up".into(), "-d".into()]);
    if build {
        args.push("--build".into());
    }
    args.push("--remove-orphans".into());
    if pull_images {
        args.extend(["--pull".into(), "always".into()]);
    }
    args
}

/// `docker compose ... rm --stop --force --volumes`: stops and removes the
/// project's containers together with their anonymous volumes. Named
/// volumes are not touched by it.
fn compose_rm_args(slug: &str, paths: &ProjectPaths) -> Vec<String> {
    let mut args = compose_args(slug, paths);
    args.extend([
        "rm".into(),
        "--stop".into(),
        "--force".into(),
        "--volumes".into(),
    ]);
    args
}

/// `docker compose ... exec -T -e <marker>... <service> <argv...>` for a
/// scheduled job. Compose stops parsing its own options at the service
/// name, and the command never starts with `-` (see
/// `validate_job_command`), so every argument reaches the container
/// process as is, without a shell. `markers` are `NAME=value` variables the
/// agent uses to find the run's processes again.
pub(crate) fn compose_exec_args(
    slug: &str,
    paths: &ProjectPaths,
    service: &str,
    markers: &[String],
    command: &[String],
) -> Vec<String> {
    let mut args = compose_args(slug, paths);
    args.extend(["exec".into(), "-T".into()]);
    for marker in markers {
        args.extend(["-e".into(), marker.clone()]);
    }
    args.push(service.into());
    args.extend(command.iter().cloned());
    args
}

/// IDs of the containers of one service (`docker compose ps -q`).
pub(crate) async fn service_container_ids(
    slug: &str,
    paths: &ProjectPaths,
    service: &str,
) -> CoreResult<Vec<String>> {
    let mut args = compose_args(slug, paths);
    args.extend(["ps".into(), "-q".into(), service.into()]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, stdout, stderr) = run_allow_nonzero("docker", &refs).await?;
    if code != 0 {
        return Err(CoreError::External(format!(
            "docker compose ps failed: {stderr}"
        )));
    }
    Ok(stdout
        .lines()
        .map(str::trim)
        .filter(|id| id.len() >= 12 && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_string)
        .collect())
}

fn compose_args(slug: &str, paths: &ProjectPaths) -> Vec<String> {
    let mut args = vec![
        "compose".into(),
        "-p".into(),
        slug.into(),
        "--project-directory".into(),
        paths.code_dir.to_string_lossy().into_owned(),
    ];
    if let Some(env) = &paths.env {
        args.extend(["--env-file".into(), env.to_string_lossy().into_owned()]);
    }
    args.extend(["-f".into(), paths.compose.to_string_lossy().into_owned()]);
    if let Some(override_file) = &paths.override_file {
        args.extend(["-f".into(), override_file.to_string_lossy().into_owned()]);
    }
    args
}

/// Output of stop/remove actions (deployments have their own logs).
async fn write_action_log(
    root: &Path,
    slug: &str,
    paths: &ProjectPaths,
    stdout: &str,
    stderr: &str,
) -> CoreResult<()> {
    let secrets = resolved_environment_secrets(root, slug, paths, &[]).await?;
    let body = redact(&format!("{stdout}{stderr}"), &secrets);
    let logs = root.join("logs");
    tokio::fs::create_dir_all(&logs)
        .await
        .map_err(|e| CoreError::Io(format!("creating deployment logs: {e}")))?;
    let path = logs.join("latest.log");
    tokio::fs::write(&path, body)
        .await
        .map_err(|e| CoreError::Io(format!("writing action log: {e}")))?;
    #[cfg(unix)]
    tokio::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o640))
        .await
        .map_err(|e| CoreError::Io(format!("protecting action log: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_search_keeps_the_last_matches_of_each_container() {
        let mut kept = LastMatches::new(2);
        for line in [
            "web-1  | GET /a",
            "db-1  | ready",
            "web-1  | GET /b",
            "web-1  | GET /c",
            "no prefix",
        ] {
            kept.push(line.to_string());
        }
        // `db-1`'s single match survives three newer `web-1` matches.
        assert_eq!(
            kept.into_lines(),
            [
                "web-1  | GET /b",
                "web-1  | GET /c",
                "db-1  | ready",
                "no prefix"
            ]
        );

        let mut none = LastMatches::new(0);
        none.push("web-1  | GET /a".into());
        assert!(none.into_lines().is_empty());
    }

    #[test]
    fn log_search_history_has_a_total_byte_budget() {
        let mut kept = LastMatches::new(2000);
        for container in 0..256 {
            for _ in 0..4 {
                kept.push(format!("web-{container} | {}", "x".repeat(16 * 1024)));
                assert!(kept.bytes <= LastMatches::MAX_BYTES);
            }
        }
        let lines = kept.into_lines();
        assert!(lines.iter().map(String::len).sum::<usize>() <= LastMatches::MAX_BYTES);
        assert!(lines.iter().any(|line| line.starts_with("web-255 | ")));
    }

    #[test]
    fn log_search_redacts_before_matching() {
        let secrets = vec!["hunter2-secret".to_string()];
        assert_eq!(
            filter_log_line("token=hunter2-secret", &secrets, Some("hunter2")),
            None
        );
        assert_eq!(
            filter_log_line("ERROR token=hunter2-secret", &secrets, Some("error")).as_deref(),
            Some("ERROR token=********")
        );
        assert_eq!(filter_log_line("x", &secrets, None).as_deref(), Some("x"));

        assert_eq!(
            log_search_needle(Some("  GET ")).unwrap().as_deref(),
            Some("get")
        );
        assert_eq!(log_search_needle(Some("   ")).unwrap(), None);
        assert_eq!(log_search_needle(None).unwrap(), None);
        assert!(log_search_needle(Some("a\nb")).is_err());
        assert!(log_search_needle(Some(&"x".repeat(201))).is_err());
    }

    #[test]
    fn docker_timestamps_carry_nanoseconds() {
        let at = std::time::UNIX_EPOCH + Duration::new(1_700_000_000, 42);
        assert_eq!(docker_timestamp(at), "1700000000.000000042");
    }

    #[test]
    fn rejects_privileged_or_host_compose_features() {
        let yaml: Yaml =
            serde_yaml::from_str("services:\n  app:\n    image: nginx\n    privileged: true")
                .unwrap();
        assert!(reject_unsafe_compose_features(&yaml).is_err());
        let yaml: Yaml =
            serde_yaml::from_str("services:\n  app:\n    image: nginx\n    network_mode: host")
                .unwrap();
        assert!(reject_unsafe_compose_features(&yaml).is_err());
        let yaml: Yaml =
            serde_yaml::from_str("services:\n  app:\n    image: nginx\n    cap_add: [SYS_ADMIN]")
                .unwrap();
        assert!(reject_unsafe_compose_features(&yaml).is_err());
    }

    #[test]
    fn allows_named_volumes_but_not_host_binds() {
        let safe: Yaml = serde_yaml::from_str(
            "services:\n  app:\n    image: nginx\n    volumes: [data:/var/lib/data]",
        )
        .unwrap();
        assert!(reject_unsafe_compose_features(&safe).is_ok());
        let unsafe_yaml: Yaml = serde_yaml::from_str("services:\n  app:\n    image: nginx\n    volumes: [/var/run/docker.sock:/var/run/docker.sock]").unwrap();
        assert!(reject_unsafe_compose_features(&unsafe_yaml).is_err());
    }

    fn policy(yaml: &str) -> CoreResult<Vec<String>> {
        compose_policy(&serde_yaml::from_str(yaml).unwrap(), &[])
    }

    #[test]
    fn rejects_compose_features_that_read_host_files() {
        for (case, yaml) in [
            ("abs context", "services:\n  a:\n    build: /\n"),
            ("parent context", "services:\n  a:\n    build:\n      context: ../..\n"),
            ("url context", "services:\n  a:\n    build: https://example.com/r.git\n"),
            ("dockerfile escape", "services:\n  a:\n    build:\n      context: .\n      dockerfile: ../../etc/x\n"),
            ("additional ctx", "services:\n  a:\n    build:\n      context: .\n      additional_contexts:\n        etc: /etc\n"),
            ("build secrets", "services:\n  a:\n    build:\n      context: .\n      secrets: [s]\n"),
            ("build ssh", "services:\n  a:\n    build:\n      context: .\n      ssh: [default]\n"),
            ("abs env_file", "services:\n  a:\n    image: x\n    env_file: /etc/shadow\n"),
            ("env_file map", "services:\n  a:\n    image: x\n    env_file:\n      - path: /root/.env\n"),
            ("label_file", "services:\n  a:\n    image: x\n    label_file: ./l\n"),
            ("extends file", "services:\n  a:\n    extends:\n      file: /etc/x.yml\n      service: b\n"),
            ("include", "include: [/etc/x.yml]\nservices:\n  a:\n    image: x\n"),
            ("secret file", "services:\n  a:\n    image: x\nsecrets:\n  s:\n    file: /etc/shadow\n"),
            ("config file", "services:\n  a:\n    image: x\nconfigs:\n  c:\n    file: ../x\n"),
            ("driver_opts bind", "services:\n  a:\n    image: x\nvolumes:\n  v:\n    driver_opts:\n      type: none\n      o: bind\n      device: /etc\n"),
            ("traversal bind", "services:\n  a:\n    image: x\n    volumes: ['./data/../../..:/h']\n"),
            ("home bind", "services:\n  a:\n    image: x\n    volumes: ['~/.ssh:/h']\n"),
            ("interpolated bind", "services:\n  a:\n    image: x\n    volumes: ['${HOME}:/h']\n"),
            ("whole tree bind", "services:\n  a:\n    image: x\n    volumes: ['./:/h']\n"),
            ("dac_read_search", "services:\n  a:\n    image: x\n    cap_add: [CAP_DAC_READ_SEARCH]\n"),
            ("sys_module", "services:\n  a:\n    image: x\n    cap_add: [sys_module]\n"),
            ("userns host", "services:\n  a:\n    image: x\n    userns_mode: host\n"),
            ("apparmor colon", "services:\n  a:\n    image: x\n    security_opt: ['apparmor:unconfined']\n"),
            ("systempaths", "services:\n  a:\n    image: x\n    security_opt: [systempaths=unconfined]\n"),
            ("device rules", "services:\n  a:\n    image: x\n    device_cgroup_rules: ['c 1:3 mr']\n"),
        ] {
            assert!(policy(yaml).is_err(), "{case} should be rejected");
        }
    }

    #[test]
    fn collects_relative_host_paths_for_resolution() {
        let paths = policy(
            "services:\n  a:\n    build:\n      context: ./web\n      dockerfile: docker/Dockerfile\n    env_file: [.env.app]\n    volumes: ['./data:/data', 'named:/n', '/anon']\n    cap_add: [NET_ADMIN]\nsecrets:\n  s:\n    file: ./secret.txt\n",
        )
        .unwrap();
        for expected in [
            "./web",
            "./web/docker/Dockerfile",
            ".env.app",
            "./data",
            "./secret.txt",
        ] {
            assert!(
                paths.iter().any(|p| p == expected),
                "{expected} in {paths:?}"
            );
        }
    }

    #[tokio::test]
    async fn host_paths_through_symlinks_must_stay_in_the_source() {
        let tmp = std::env::temp_dir().join(format!("scontrol-bind-{}", uuid::Uuid::new_v4()));
        let code = tmp.join("code");
        std::fs::create_dir_all(code.join("real")).unwrap();
        std::os::unix::fs::symlink("/etc", code.join("etc-link")).unwrap();
        std::os::unix::fs::symlink("real", code.join("inner-link")).unwrap();
        assert!(ensure_resolves_inside(&code, "./real").await.is_ok());
        assert!(ensure_resolves_inside(&code, "./inner-link/x")
            .await
            .is_ok());
        assert!(ensure_resolves_inside(&code, "./missing/deeper")
            .await
            .is_ok());
        assert!(ensure_resolves_inside(&code, "./etc-link").await.is_err());
        assert!(ensure_resolves_inside(&code, "etc-link/not-yet-there")
            .await
            .is_err());
        std::fs::remove_dir_all(tmp).unwrap();
    }

    fn application(build: ApplicationBuild) -> ApplicationSpec {
        ApplicationSpec {
            build,
            service_name: "web".into(),
            container_port: Some(8080),
            restart: panel_core::types::RestartPolicy::Always,
            memory_limit_mb: Some(512),
            cpu_limit_millis: Some(1500),
            health_check: Some(panel_core::types::ApplicationHealthCheck {
                command: vec![
                    "curl".into(),
                    "-f".into(),
                    "http://localhost:8080/ $(id)".into(),
                ],
                interval_secs: 15,
                timeout_secs: 5,
                retries: 4,
                start_period_secs: 10,
            }),
            volumes: vec![panel_core::types::ApplicationVolume {
                name: "uploads".into(),
                target: "/srv/uploads".into(),
            }],
        }
    }

    /// Every shipped template must deploy as it is: accepted by the Compose
    /// policy, exposing the service its suggested domain names, and ordered
    /// so that no application starts before its database answers.
    #[tokio::test]
    async fn shipped_templates_pass_the_policy_and_wait_for_their_dependencies() {
        let base =
            std::env::temp_dir().join(format!("scontrol-templates-{}", uuid::Uuid::new_v4()));
        for template in panel_core::templates::catalogue() {
            let id = &template.meta.id;
            let code = base.join(id);
            std::fs::create_dir_all(&code).unwrap();
            let path = code.join("docker-compose.yml");
            std::fs::write(&path, &template.compose_yaml).unwrap();
            let yaml = validate_compose_file(&path, &code, &[])
                .await
                .unwrap_or_else(|error| panic!("template {id}: {error}"));
            let services = yaml.get("services").and_then(Yaml::as_mapping).unwrap();
            if let Some(domain) = &template.meta.suggested_domain {
                assert!(
                    services.contains_key(domain.service.as_str()),
                    "template {id}: suggested domain names no service"
                );
            }
            // A template installs with no domain; it must not publish a
            // host port on its own.
            for (name, service) in services {
                let name = name.as_str().unwrap();
                assert!(
                    service.get("ports").is_none(),
                    "template {id}: {name} publishes a port"
                );
                assert_eq!(
                    service.get("restart").and_then(Yaml::as_str),
                    Some("unless-stopped"),
                    "template {id}: {name} restart policy"
                );
                let Some(depends_on) = service.get("depends_on") else {
                    continue;
                };
                let depends_on = depends_on.as_mapping().unwrap_or_else(|| {
                    panic!("template {id}: {name} must use the long depends_on form")
                });
                for (dependency, settings) in depends_on {
                    let dependency = dependency.as_str().unwrap();
                    assert_eq!(
                        settings.get("condition").and_then(Yaml::as_str),
                        Some("service_healthy"),
                        "template {id}: {name} does not wait for {dependency}"
                    );
                    assert!(
                        services
                            .get(dependency)
                            .and_then(|s| s.get("healthcheck"))
                            .and_then(|h| h.get("test"))
                            .is_some(),
                        "template {id}: {dependency} has no health check"
                    );
                }
            }
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn renders_application_into_a_policy_clean_compose_file() {
        let root = Path::new("/var/lib/scontrol/docker/shop");
        let spec = application(ApplicationBuild::Image {
            image: "ghcr.io/acme/shop:1.2".into(),
        });
        spec.validate().unwrap();
        let body = render_application(&spec, root, "shop").unwrap();
        let yaml: Yaml = serde_yaml::from_str(&body).unwrap();
        let env_file = root.join(ENV_FILE);
        assert!(compose_policy(&yaml, std::slice::from_ref(&env_file))
            .unwrap()
            .is_empty());
        // Without the project env file allowed, the absolute path is refused.
        assert!(compose_policy(&yaml, &[]).is_err());
        let web = &yaml["services"]["web"];
        assert_eq!(web["image"].as_str(), Some("ghcr.io/acme/shop:1.2"));
        assert_eq!(web["restart"].as_str(), Some("always"));
        assert_eq!(web["mem_limit"].as_str(), Some("512m"));
        assert_eq!(web["cpus"].as_str(), Some("1.500"));
        assert_eq!(web["expose"][0].as_str(), Some("8080"));
        assert_eq!(
            web["env_file"][0].as_str(),
            Some("/var/lib/scontrol/docker/shop/env")
        );
        // Exec-form health check: the hostile-looking argument stays one
        // argument and no shell form (`CMD-SHELL`) is produced.
        let test = web["healthcheck"]["test"].as_sequence().unwrap();
        assert_eq!(test[0].as_str(), Some("CMD"));
        assert_eq!(test[3].as_str(), Some("http://localhost:8080/ $(id)"));
        assert_eq!(web["volumes"][0]["type"].as_str(), Some("volume"));
        assert!(yaml["volumes"]["uploads"].is_mapping());
        assert_eq!(
            web.as_mapping().unwrap().len(),
            8,
            "unexpected keys in {body}"
        );

        let built = application(ApplicationBuild::Dockerfile {
            repository_url: "https://github.com/acme/shop.git".into(),
            branch: "main".into(),
            context_path: "services/web".into(),
            dockerfile_path: "Dockerfile.prod".into(),
            target: Some("runtime".into()),
        });
        let yaml: Yaml =
            serde_yaml::from_str(&render_application(&built, root, "shop").unwrap()).unwrap();
        let build = &yaml["services"]["web"]["build"];
        assert_eq!(build["context"].as_str(), Some("./services/web"));
        assert_eq!(build["dockerfile"].as_str(), Some("Dockerfile.prod"));
        assert_eq!(build["target"].as_str(), Some("runtime"));
        let paths = compose_policy(&yaml, std::slice::from_ref(&env_file)).unwrap();
        assert!(paths.contains(&"./services/web/Dockerfile.prod".to_string()));
    }

    #[test]
    fn application_validation_rejects_hostile_values() {
        let mut spec = application(ApplicationBuild::Image {
            image: "nginx\nprivileged: true".into(),
        });
        assert!(spec.validate().is_err());
        spec.build = ApplicationBuild::Image {
            image: "nginx".into(),
        };
        spec.validate().unwrap();
        spec.service_name = "web\n    privileged: true".into();
        assert!(spec.validate().is_err());
        spec.service_name = "web".into();
        spec.volumes[0].target = "/data:/etc".into();
        assert!(spec.validate().is_err());
        spec.volumes[0].target = "/data".into();
        spec.health_check.as_mut().unwrap().command = vec![];
        assert!(spec.validate().is_err());
        spec.health_check = None;
        spec.build = ApplicationBuild::Dockerfile {
            repository_url: "https://github.com/acme/shop.git".into(),
            branch: "main".into(),
            context_path: "../..".into(),
            dockerfile_path: "Dockerfile".into(),
            target: None,
        };
        assert!(spec.validate().is_err());
    }

    #[tokio::test]
    async fn generated_file_replaces_a_symlink_instead_of_following_it() {
        let tmp = std::env::temp_dir().join(format!("scontrol-gen-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let victim = tmp.join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let generated = tmp.join(APPLICATION_COMPOSE_FILE);
        std::os::unix::fs::symlink(&victim, &generated).unwrap();
        write_generated_file(&generated, "services: {}\n")
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert!(!std::fs::symlink_metadata(&generated)
            .unwrap()
            .file_type()
            .is_symlink());
        std::fs::create_dir(tmp.join("dir.yml")).unwrap();
        assert!(write_generated_file(&tmp.join("dir.yml"), "x")
            .await
            .is_err());
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn builder_applications_run_the_locally_built_image_without_pulling() {
        let root = Path::new("/var/lib/scontrol/docker/shop");
        let spec = application(ApplicationBuild::Builder {
            builder: panel_core::types::BuildTool::Nixpacks,
            repository_url: "https://github.com/acme/shop.git".into(),
            branch: "main".into(),
            context_path: ".".into(),
        });
        spec.validate().unwrap();
        let yaml: Yaml =
            serde_yaml::from_str(&render_application(&spec, root, "shop").unwrap()).unwrap();
        let web = &yaml["services"]["web"];
        assert_eq!(web["image"].as_str(), Some("scontrol-app/shop:latest"));
        assert_eq!(web["pull_policy"].as_str(), Some("never"));
        assert!(web.get("build").is_none());
        assert!(compose_policy(&yaml, &[root.join(ENV_FILE)])
            .unwrap()
            .is_empty());
    }

    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn static_publish_directory_must_resolve_inside_the_checkout() {
        let tmp = temp_dir("scontrol-static-escape");
        let code = tmp.join("code");
        std::fs::create_dir_all(code.join("dist")).unwrap();
        std::fs::create_dir_all(tmp.join("outside")).unwrap();
        std::os::unix::fs::symlink(tmp.join("outside"), code.join("escape")).unwrap();
        std::os::unix::fs::symlink("/etc", code.join("etc")).unwrap();
        assert!(
            ensure_inside_named(&code, &code.join("dist"), "publish directory")
                .await
                .is_ok()
        );
        for escaping in ["escape", "etc"] {
            let error = ensure_inside_named(&code, &code.join(escaping), "publish directory")
                .await
                .unwrap_err();
            assert!(error.to_string().contains("escapes"), "{error}");
        }
        std::fs::remove_dir_all(tmp).ok();
    }

    #[test]
    fn static_publish_copies_regular_files_only_and_never_follows_links() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = temp_dir("scontrol-publish");
        let dist = tmp.join("dist");
        std::fs::create_dir_all(dist.join("assets/js")).unwrap();
        std::fs::create_dir_all(dist.join(".git")).unwrap();
        std::fs::write(dist.join("index.html"), "<h1>hi</h1>").unwrap();
        std::fs::write(dist.join("assets/js/app.js"), "console.log(1)").unwrap();
        std::fs::write(dist.join(".git/config"), "[remote]").unwrap();
        std::fs::write(tmp.join("secret"), "host file").unwrap();
        std::fs::set_permissions(
            dist.join("index.html"),
            std::fs::Permissions::from_mode(0o4755),
        )
        .unwrap();
        // Links a hostile repository or build could plant.
        std::os::unix::fs::symlink(tmp.join("secret"), dist.join("leak.txt")).unwrap();
        std::os::unix::fs::symlink("/etc", dist.join("assets/etc")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", dist.join("passwd")).unwrap();

        let release = tmp.join("release");
        let stats = publish_tree(&dist, &release).unwrap();
        assert_eq!(stats.files, 2);
        assert_eq!(stats.skipped_total, 3);
        assert_eq!(
            std::fs::read_to_string(release.join("index.html")).unwrap(),
            "<h1>hi</h1>"
        );
        assert!(release.join("assets/js/app.js").is_file());
        for absent in ["leak.txt", "assets/etc", "passwd", ".git"] {
            assert!(
                std::fs::symlink_metadata(release.join(absent)).is_err(),
                "{absent} was published"
            );
        }
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&release.join("index.html")), 0o644, "setuid bit kept");
        assert_eq!(mode(&release.join("assets")), 0o755);
        // A release is always fresh: publishing into an existing one fails.
        assert!(publish_tree(&dist, &release).is_err());
        std::fs::remove_dir_all(tmp).ok();
    }

    #[tokio::test]
    async fn old_static_releases_are_pruned_but_the_served_one_stays() {
        let releases = temp_dir("scontrol-releases");
        let mut ids = Vec::new();
        for _ in 0..5 {
            let id = uuid::Uuid::new_v4().to_string();
            std::fs::create_dir(releases.join(&id)).unwrap();
            ids.push(id);
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::create_dir(releases.join("not-a-release")).unwrap();
        prune_static_releases(&releases, &ids[0]).await;
        let left: HashSet<String> = std::fs::read_dir(&releases)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let expected: HashSet<String> = [&ids[0], &ids[3], &ids[4]]
            .into_iter()
            .cloned()
            .chain(["not-a-release".to_string()])
            .collect();
        assert_eq!(left, expected);
        std::fs::remove_dir_all(releases).ok();
    }

    #[tokio::test]
    async fn static_sites_report_their_release_and_remove_their_files() {
        let tmp = temp_dir("scontrol-static-site");
        let cfg = AgentConfig {
            docker_projects_root: tmp.join("docker"),
            docker_volumes_root: std::path::PathBuf::from("/nonexistent-volumes"),
            static_sites_root: tmp.join("static"),
            ..Default::default()
        };
        let release = uuid::Uuid::new_v4().to_string();
        let root = project_root(&cfg, "site");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(
            static_site_dir(&cfg, "site")
                .join("releases")
                .join(&release),
        )
        .unwrap();
        std::fs::write(root.join(STATIC_MARKER), &release).unwrap();

        let services = list_services_for(&cfg, "site").await.unwrap();
        assert_eq!(services.len(), 1);
        assert!(services[0].status.contains(&release));
        let action = || ComposeProjectActionParams {
            project_slug: "site".into(),
        };
        assert!(matches!(
            stop(&cfg, action()).await,
            Err(CoreError::Validation(_))
        ));
        let logs = logs(
            &cfg,
            ComposeProjectLogsParams {
                project_slug: "site".into(),
                tail_lines: 10,
            },
        )
        .await
        .unwrap();
        assert!(logs.contains("no container"));
        remove(
            &cfg,
            RemoveComposeProjectParams {
                project_slug: "site".into(),
                expected_project_id: None,
                remove_volumes: false,
            },
        )
        .await
        .unwrap();
        assert!(!root.exists());
        assert!(!static_site_dir(&cfg, "site").exists());
        std::fs::remove_dir_all(tmp).ok();
    }

    #[test]
    fn static_build_runs_exec_form_without_privileges() {
        let command = vec![
            "npm".to_string(),
            "run".into(),
            "build; id $(whoami)".into(),
        ];
        let args = static_build_args(
            "scontrol-static-build-site",
            "/var/lib/scontrol/docker/site/code",
            "/var/lib/scontrol/docker/site/env",
            "node:22-alpine",
            &command,
        );
        assert_eq!(&args[..2], &["run", "--rm"]);
        let after = |flag: &str| args[args.iter().position(|a| a == flag).unwrap() + 1].clone();
        assert_eq!(after("--cap-drop"), "ALL");
        assert_eq!(after("--security-opt"), "no-new-privileges");
        assert_eq!(after("--env-file"), "/var/lib/scontrol/docker/site/env");
        assert_eq!(
            after("--mount"),
            "type=bind,source=/var/lib/scontrol/docker/site/code,target=/workspace"
        );
        let image = args.iter().position(|a| a == "node:22-alpine").unwrap();
        assert_eq!(&args[image + 1..], command.as_slice());
        for forbidden in ["--privileged", "sh", "-c", "--network=host", "-v"] {
            assert!(!args.iter().any(|a| a == forbidden), "{forbidden}");
        }
    }

    fn database_spec(engine: panel_core::types::ManagedDatabaseEngine) -> DatabaseServiceSpec {
        DatabaseServiceSpec {
            engine,
            version: engine.default_version().into(),
            database_name: "shop".into(),
            username: "shop_user".into(),
            memory_limit_mb: Some(512),
            cpu_limit_millis: Some(1500),
        }
    }

    fn database_credentials(
        engine: panel_core::types::ManagedDatabaseEngine,
    ) -> panel_core::types::DatabaseCredentials {
        panel_core::types::DatabaseCredentials {
            password: "SecretPw0123456789abcdefXYZ".into(),
            root_password: engine
                .has_root_password()
                .then(|| "RootPw0123456789abcdefXYZ".into()),
        }
    }

    #[test]
    fn database_templates_publish_on_loopback_only_with_named_volumes() {
        use panel_core::types::ManagedDatabaseEngine;
        let root = Path::new("/var/lib/scontrol/docker/shop-db");
        let agent_files = [
            root.join(ENV_FILE),
            root.join(DATABASE_ENV_FILE),
            root.join(REDIS_CONFIG_FILE),
        ];
        for engine in ManagedDatabaseEngine::ALL {
            let spec = database_spec(engine);
            let body = render_database(&spec, 25003, root).unwrap();
            let creds = database_credentials(engine);
            for secret in creds.secrets() {
                assert!(!body.contains(&secret), "{engine} leaks a password");
            }
            let yaml: Yaml = serde_yaml::from_str(&body).unwrap();
            // The shared policy accepts it; without the agent files it cannot
            // name the absolute credential paths.
            assert!(
                compose_policy(&yaml, &agent_files).unwrap().is_empty(),
                "{engine}"
            );
            assert!(compose_policy(&yaml, &[]).is_err(), "{engine}");
            let db = &yaml["services"][DATABASE_SERVICE_NAME];
            assert_eq!(
                db["image"].as_str(),
                Some(engine.image(&spec.version).as_str())
            );
            let ports = db["ports"].as_sequence().unwrap();
            assert_eq!(ports.len(), 1);
            assert_eq!(
                ports[0].as_str().unwrap(),
                format!("127.0.0.1:25003:{}", engine.container_port())
            );
            let volume = &db["volumes"][0];
            assert_eq!(volume["type"].as_str(), Some("volume"));
            assert_eq!(volume["source"].as_str(), Some("data"));
            assert_eq!(
                volume["target"].as_str(),
                Some(engine.data_path(&spec.version))
            );
            assert!(yaml["volumes"]["data"].is_mapping());
            let env_files: Vec<&str> = db["env_file"]
                .as_sequence()
                .unwrap()
                .iter()
                .filter_map(Yaml::as_str)
                .collect();
            assert_eq!(
                env_files.last().copied(),
                Some(root.join(DATABASE_ENV_FILE).to_str().unwrap()),
                "credentials must be the last env_file so they win"
            );
            assert_eq!(db["healthcheck"]["test"][0].as_str(), Some("CMD"));
            assert_eq!(db["mem_limit"].as_str(), Some("512m"));
            assert_eq!(db["cpus"].as_str(), Some("1.500"));
            assert!(db.get("privileged").is_none());
            assert!(db.get("network_mode").is_none());
            if engine == ManagedDatabaseEngine::Redis {
                assert_eq!(db["command"][1].as_str(), Some("/run/secrets/redis_conf"));
                assert_eq!(
                    yaml["secrets"]["redis_conf"]["file"].as_str(),
                    Some(root.join(REDIS_CONFIG_FILE).to_str().unwrap())
                );
            } else {
                assert!(db.get("command").is_none());
            }
        }
    }

    #[test]
    fn database_deployments_need_matching_credentials_and_no_domains() {
        use panel_core::types::{DatabaseDeployment, ManagedDatabaseEngine};
        let engine = ManagedDatabaseEngine::Postgres;
        let params = |database: Option<DatabaseDeployment>, domains| DeployComposeProjectParams {
            project_id: uuid::Uuid::new_v4(),
            deployment_id: uuid::Uuid::new_v4(),
            project_slug: "shop-db".into(),
            source: ComposeSource::Database(Box::new(database_spec(engine))),
            pull_images: false,
            domains,
            acme_email: None,
            git_credentials: None,
            database,
            rollback: None,
            resource_limits: None,
            limits_shared: false,
            ephemeral: false,
            shared_network: None,
        };
        let good = DatabaseDeployment {
            loopback_port: 25000,
            credentials: database_credentials(engine),
        };
        assert!(validate_project_params(&params(Some(good.clone()), vec![])).is_ok());
        assert!(validate_project_params(&params(None, vec![])).is_err());
        let public_port = DatabaseDeployment {
            loopback_port: 5432,
            ..good.clone()
        };
        assert!(validate_project_params(&params(Some(public_port), vec![])).is_err());
        let mysql_creds = DatabaseDeployment {
            credentials: database_credentials(ManagedDatabaseEngine::Mysql),
            ..good.clone()
        };
        assert!(validate_project_params(&params(Some(mysql_creds), vec![])).is_err());
        let domain = vec![binding("db.example.com", "db", 40000, false)];
        assert!(validate_project_params(&params(Some(good.clone()), domain)).is_err());

        let mut raw = params(Some(good.clone()), vec![]);
        raw.source = ComposeSource::Raw {
            compose_yaml: "services: {}".into(),
        };
        assert!(validate_project_params(&raw).is_err());

        // Database services are never rolled back.
        let mut rollback = params(Some(good), vec![]);
        let target = uuid::Uuid::new_v4();
        rollback.rollback = Some(panel_core::types::RollbackTarget {
            deployment_id: target,
            compose_sha256: "a".repeat(64),
            images: vec![],
        });
        assert!(validate_project_params(&rollback).is_err());
    }

    #[test]
    fn rollback_targets_name_only_tags_of_the_target_deployment() {
        use panel_core::types::{deployment_image_tag, PinnedImage, RollbackTarget};
        let target = uuid::Uuid::new_v4();
        let pinned = |tag: String| PinnedImage {
            service: "web".into(),
            tag,
            image_id: format!("sha256:{}", "0".repeat(64)),
        };
        let params = |images: Vec<PinnedImage>| DeployComposeProjectParams {
            project_id: uuid::Uuid::new_v4(),
            deployment_id: uuid::Uuid::new_v4(),
            project_slug: "shop".into(),
            source: ComposeSource::Raw {
                compose_yaml: "services:\n  web:\n    image: nginx".into(),
            },
            pull_images: false,
            domains: vec![],
            acme_email: None,
            git_credentials: None,
            database: None,
            rollback: Some(RollbackTarget {
                deployment_id: target,
                compose_sha256: "a".repeat(64),
                images,
            }),
            resource_limits: None,
            limits_shared: false,
            ephemeral: false,
            shared_network: None,
        };
        let own = deployment_image_tag("shop", "web", target).unwrap();
        assert!(validate_project_params(&params(vec![pinned(own)])).is_ok());
        for foreign in [
            "nginx:latest".to_string(),
            deployment_image_tag("other", "web", target).unwrap(),
            deployment_image_tag("shop", "web", uuid::Uuid::new_v4()).unwrap(),
        ] {
            assert!(
                validate_project_params(&params(vec![pinned(foreign.clone())])).is_err(),
                "{foreign}"
            );
        }
        let mut bad_hash = params(vec![]);
        bad_hash.rollback.as_mut().unwrap().compose_sha256 = "zz".into();
        assert!(validate_project_params(&bad_hash).is_err());
        let mut static_site = params(vec![]);
        static_site.source = ComposeSource::Static(Box::new(panel_core::types::StaticSiteSpec {
            repository_url: "https://github.com/acme/site.git".into(),
            branch: "main".into(),
            publish_path: "dist".into(),
            build: None,
            spa: false,
        }));
        assert!(validate_project_params(&static_site).is_err());
    }

    #[tokio::test]
    async fn database_credentials_are_private_and_masked() {
        use panel_core::types::ManagedDatabaseEngine;
        let root = temp_dir("scontrol-db-files");
        let engine = ManagedDatabaseEngine::Mysql;
        let database = panel_core::types::DatabaseDeployment {
            loopback_port: 25000,
            credentials: database_credentials(engine),
        };
        write_database_files(&database_spec(engine), &database, &root)
            .await
            .unwrap();
        let path = root.join(DATABASE_ENV_FILE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert!(!root.join(REDIS_CONFIG_FILE).exists());
        let secrets = maskable_secrets(environment_secrets(&root).await.unwrap());
        let line = format!(
            "mysql -p{} root={}",
            database.credentials.password,
            database.credentials.root_password.clone().unwrap()
        );
        let masked = redact(&line, &secrets);
        for secret in database.credentials.secrets() {
            assert!(!masked.contains(&secret));
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn every_catalogue_template_passes_the_compose_validator() {
        for template in panel_core::templates::catalogue() {
            let env = panel_core::templates::generate_variables(&template, &Default::default())
                .unwrap_or_else(|e| panic!("{}: {e}", template.meta.id));
            // Interpolate like Compose would, so the YAML parses as deployed.
            let mut text = template.compose_yaml.clone();
            for (key, value) in &env {
                text = text.replace(&format!("${{{key}}}"), value);
            }
            let yaml: Yaml =
                serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", template.meta.id));
            compose_policy(&yaml, &[])
                .unwrap_or_else(|e| panic!("{} rejected: {e}", template.meta.id));
            if let Some(domain) = &template.meta.suggested_domain {
                assert!(
                    yaml["services"].get(domain.service.as_str()).is_some(),
                    "{} suggests a missing service",
                    template.meta.id
                );
            }
        }
    }

    fn binding(domain: &str, service: &str, host_port: u16, https: bool) -> ComposeDomainBinding {
        ComposeDomainBinding {
            domain: domain.into(),
            service_name: service.into(),
            container_port: 3000,
            host_port,
            https,
            options: Default::default(),
            certificate: None,
        }
    }

    #[test]
    fn override_publishes_bound_ports_on_loopback_only() {
        let rendered = render_override(
            &[
                binding("a.example.com", "web", 40001, false),
                binding("b.example.com", "web", 40002, false),
                binding("api.example.com", "api", 40003, false),
            ],
            &[],
            None,
            false,
            None,
        )
        .unwrap();
        let yaml: Yaml = serde_yaml::from_str(&rendered).unwrap();
        let web_ports = yaml["services"]["web"]["ports"].as_sequence().unwrap();
        assert_eq!(web_ports.len(), 2);
        assert_eq!(web_ports[0].as_str(), Some("127.0.0.1:40001:3000"));
        assert_eq!(
            yaml["services"]["api"]["ports"][0].as_str(),
            Some("127.0.0.1:40003:3000")
        );
    }

    #[test]
    fn a_shared_reservation_allows_one_container_per_service_only() {
        let ok: Yaml = serde_yaml::from_str(
            "services:\n  web:\n    image: nginx\n    deploy:\n      replicas: 1\n  db:\n    image: postgres\n    scale: 1\n",
        )
        .unwrap();
        single_container_policy(&ok).unwrap();
        for bad in [
            "services:\n  web:\n    image: nginx\n    scale: 3\n",
            "services:\n  web:\n    image: nginx\n    deploy:\n      replicas: 2\n",
            "services:\n  web:\n    image: nginx\n    deploy:\n      replicas: 0\n",
            "services:\n  web:\n    image: nginx\n    deploy:\n      replicas: '${N}'\n",
            "services:\n  web:\n    image: nginx\n    deploy:\n      mode: global\n",
        ] {
            let compose: Yaml = serde_yaml::from_str(bad).unwrap();
            let error = single_container_policy(&compose).unwrap_err().to_string();
            assert!(
                error.contains("one container per Compose service"),
                "{bad}: {error}"
            );
        }
    }

    #[test]
    fn a_split_reservation_is_rendered_per_container() {
        let total = ResourceLimits {
            memory_mb: 256,
            cpu_millis: 200,
        };
        let share = total.split(4).unwrap();
        let names: Vec<String> = ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect();
        let rendered = render_override(&[], &names, Some(&share), false, None).unwrap();
        let yaml: Yaml = serde_yaml::from_str(&rendered).unwrap();
        for service in &names {
            let svc = &yaml["services"][service.as_str()];
            assert_eq!(svc["mem_limit"].as_str(), Some("64m"));
            assert_eq!(svc["memswap_limit"].as_str(), Some("64m"));
            assert_eq!(svc["cpus"].as_str(), Some("0.05"));
        }
    }

    #[test]
    fn service_limits_cap_memory_and_cpu_of_every_container_but_not_pids() {
        let limits = ResourceLimits {
            memory_mb: 384,
            cpu_millis: 750,
        };
        let rendered = render_override(
            &[],
            &["web".into(), "db".into()],
            Some(&limits),
            false,
            None,
        )
        .unwrap();
        let yaml: Yaml = serde_yaml::from_str(&rendered).unwrap();
        for service in ["web", "db"] {
            let svc = &yaml["services"][service];
            assert_eq!(svc["mem_limit"].as_str(), Some("384m"));
            assert_eq!(svc["memswap_limit"].as_str(), Some("384m"), "no swap");
            assert_eq!(svc["cpus"].as_str(), Some("0.75"));
            assert!(svc["pids_limit"].is_null(), "{rendered}");
            assert!(svc["deploy"]["resources"]["limits"]["pids"].is_null());
        }
    }

    #[test]
    fn override_caps_every_service_of_an_ephemeral_project() {
        let limits = ResourceLimits {
            memory_mb: 256,
            cpu_millis: 250,
        };
        let rendered = render_override(
            &[binding("pr.example.com", "web", 40010, false)],
            &["web".into(), "worker".into()],
            Some(&limits),
            true,
            None,
        )
        .unwrap();
        let yaml: Yaml = serde_yaml::from_str(&rendered).unwrap();
        for service in ["web", "worker"] {
            let svc = &yaml["services"][service];
            assert_eq!(svc["mem_limit"].as_str(), Some("256m"));
            assert_eq!(svc["memswap_limit"].as_str(), Some("256m"));
            assert_eq!(svc["cpus"].as_str(), Some("0.25"));
            assert_eq!(svc["pids_limit"].as_u64(), Some(1024));
            let limits = &svc["deploy"]["resources"]["limits"];
            assert_eq!(limits["memory"].as_str(), Some("256m"));
            assert_eq!(limits["cpus"].as_str(), Some("0.25"));
        }
        // Ports replace the source ones instead of merging with them.
        assert!(rendered.contains("ports: !override"), "{rendered}");
        assert!(rendered.contains("ports: !reset []"), "{rendered}");
        let Yaml::Tagged(web) = &yaml["services"]["web"]["ports"] else {
            panic!("web ports must be tagged: {rendered}");
        };
        assert_eq!(web.tag, serde_yaml::value::Tag::new("override"));
        assert_eq!(web.value[0].as_str(), Some("127.0.0.1:40010:3000"));
        let Yaml::Tagged(worker) = &yaml["services"]["worker"]["ports"] else {
            panic!("worker ports must be reset: {rendered}");
        };
        assert_eq!(worker.tag, serde_yaml::value::Tag::new("reset"));

        let too_small = ResourceLimits {
            memory_mb: 1,
            cpu_millis: 250,
        };
        assert!(render_override(&[], &["web".into()], Some(&too_small), true, None).is_err());
        assert!(render_override(&[], &["bad name".into()], Some(&limits), true, None).is_err());
        assert!(render_override(&[], &["bad name".into()], None, true, None).is_err());
    }

    #[test]
    fn override_attaches_services_to_the_environment_network() {
        let compose: Yaml = serde_yaml::from_str(
            "services:\n  web:\n    image: nginx\n  worker:\n    image: app\n    networks: [backend]\n  sidecar:\n    image: app\n    network_mode: service:web\nnetworks:\n  backend: {}\n",
        )
        .unwrap();
        let services = shared_network_targets(&compose).unwrap();
        assert_eq!(
            services,
            vec![
                SharedTarget {
                    name: "web".into(),
                    declares_networks: false
                },
                SharedTarget {
                    name: "worker".into(),
                    declares_networks: true
                },
            ]
        );
        let network = SharedNetwork {
            name: "scontrol-env-6f1c2d3e4a5b4c6d8e7f001122334455".into(),
            alias: None,
        };
        let shared = SharedOverride {
            network: &network,
            services,
        };
        let rendered = render_override(
            &[binding("a.example.com", "web", 40001, false)],
            &[],
            None,
            false,
            Some(&shared),
        )
        .unwrap();
        let yaml: Yaml = serde_yaml::from_str(&rendered).unwrap();
        // `web` stays on its project network and keeps its domain port.
        let web = &yaml["services"]["web"];
        assert!(web["networks"]["default"].is_mapping());
        assert!(web["networks"][SHARED_NETWORK_KEY].is_mapping());
        assert_eq!(web["ports"][0], "127.0.0.1:40001:3000");
        // `worker` lists its own networks, which Compose merges with ours.
        let worker = &yaml["services"]["worker"];
        assert!(worker["networks"].get("default").is_none());
        assert!(worker["networks"][SHARED_NETWORK_KEY].is_mapping());
        assert!(yaml["services"].get("sidecar").is_none());
        assert_eq!(
            yaml["networks"][SHARED_NETWORK_KEY]["name"],
            "scontrol-env-6f1c2d3e4a5b4c6d8e7f001122334455"
        );
        assert_eq!(yaml["networks"][SHARED_NETWORK_KEY]["external"], true);

        // A database service answers by its slug.
        let network = SharedNetwork {
            alias: Some("main-db".into()),
            ..network
        };
        let shared = SharedOverride {
            network: &network,
            services: vec![SharedTarget {
                name: DATABASE_SERVICE_NAME.into(),
                declares_networks: false,
            }],
        };
        let rendered = render_override(&[], &[], None, false, Some(&shared)).unwrap();
        let yaml: Yaml = serde_yaml::from_str(&rendered).unwrap();
        assert_eq!(
            yaml["services"][DATABASE_SERVICE_NAME]["networks"][SHARED_NETWORK_KEY]["aliases"][0],
            "main-db"
        );

        // The reserved key cannot be defined by the application.
        let taken: Yaml = serde_yaml::from_str(
            "services:\n  web:\n    image: nginx\nnetworks:\n  scontrol_shared: {}\n",
        )
        .unwrap();
        assert!(shared_network_targets(&taken).is_err());
    }

    #[test]
    fn previews_only_publish_managed_loopback_ports() {
        let bindings = [binding("pr.example.com", "web", 40010, false)];
        let model = |ports: serde_json::Value| serde_json::json!({ "services": { "web": { "ports": ports }, "db": {} } });
        let managed = serde_json::json!([
            { "host_ip": "127.0.0.1", "target": 3000, "published": "40010" }
        ]);
        assert!(effective_publications_are_managed(&model(managed), &bindings).is_ok());
        for bad in [
            // A source publication merged next to the managed one.
            serde_json::json!([
                { "host_ip": "127.0.0.1", "target": 3000, "published": "40010" },
                { "target": 80, "published": "8080" }
            ]),
            serde_json::json!([{ "host_ip": "0.0.0.0", "target": 3000, "published": "40010" }]),
            serde_json::json!([{ "host_ip": "127.0.0.1", "target": 3000, "published": "40011" }]),
        ] {
            assert!(
                effective_publications_are_managed(&model(bad.clone()), &bindings).is_err(),
                "{bad}"
            );
        }
        let db_port = serde_json::json!({ "services": { "db": { "ports": [
            { "host_ip": "127.0.0.1", "target": 5432, "published": "5432" }
        ] } } });
        assert!(effective_publications_are_managed(&db_port, &bindings).is_err());
    }

    #[test]
    fn previews_cannot_reach_other_projects_resources() {
        let ok: Yaml = serde_yaml::from_str(
            "services:\n  web:\n    image: nginx\n    volumes: [data:/data]\n    network_mode: service:db\n  db:\n    image: postgres\nvolumes:\n  data: {}\nnetworks:\n  internal:\n    external: false\n",
        )
        .unwrap();
        ephemeral_policy(&ok).unwrap();
        for bad in [
            "services:\n  web:\n    image: nginx\nvolumes:\n  data:\n    name: shop_data\n",
            "services:\n  web:\n    image: nginx\nvolumes:\n  data:\n    external: true\n",
            "services:\n  web:\n    image: nginx\nvolumes:\n  data:\n    external:\n      name: shop_data\n",
            "services:\n  web:\n    image: nginx\nnetworks:\n  prod:\n    external: true\n",
            "services:\n  web:\n    image: nginx\nnetworks:\n  prod:\n    name: shop_default\n",
            "services:\n  web:\n    image: nginx\n    volumes_from: [shop-db-1]\n",
            "services:\n  web:\n    image: nginx\n    external_links: [shop-db-1]\n",
            "services:\n  web:\n    image: nginx\n    network_mode: container:shop-db-1\n",
            "services:\n  web:\n    image: nginx\n    pid: container:shop-db-1\n",
        ] {
            let yaml: Yaml = serde_yaml::from_str(bad).unwrap();
            assert!(ephemeral_policy(&yaml).is_err(), "{bad}");
        }
    }

    #[test]
    fn merge_keys_cannot_hide_preview_resources_or_privileges() {
        for section in ["volumes", "networks"] {
            for field in ["name: production_data", "external: true"] {
                let text = format!("x-base: &base {{{field}}}\nx-nested: &nested\n  <<: *base\n{section}:\n  data:\n    <<: [*nested]\nservices:\n  web:\n    image: nginx\n");
                let yaml: Yaml = serde_yaml::from_str(&text).unwrap();
                assert!(ephemeral_policy(&yaml).is_err(), "{text}");
            }
        }
        for field in [
            "privileged: true",
            "network_mode: host",
            "pid: host",
            "devices: [/dev/kvm]",
            "cap_add: [SYS_ADMIN]",
            "volumes: [/etc:/host]",
        ] {
            let text = format!(
                "x-base: &base\n  {field}\nservices:\n  web:\n    <<: *base\n    image: nginx\n"
            );
            assert!(policy(&text).is_err(), "{text}");
        }
        assert!(policy("x-base: &base\n  driver_opts: {type: none, device: /etc, o: bind}\nvolumes:\n  data:\n    <<: *base\nservices:\n  web:\n    image: nginx\n").is_err());
        // Explicit keys override merged values, exactly as Compose interprets them.
        policy("x-base: &base {privileged: true}\nservices:\n  web:\n    <<: *base\n    privileged: false\n    image: nginx\n").unwrap();
    }

    /// Real Nginx/OpenSSL regression for a matched, date-valid weak RSA pair.
    #[tokio::test]
    #[ignore = "requires Linux nginx and openssl; run in an isolated container"]
    async fn nginx_rejected_pair_preserves_live_certificate_and_config() {
        use panel_core::adapters::WriteVhostSecretsParams;
        use panel_core::vhost::{CustomCertificate, SecretChange};
        let root = std::env::temp_dir().join(format!("gene82-nginx-{}", uuid::Uuid::new_v4()));
        let cfg = AgentConfig {
            nginx_sites_available: root.join("available"),
            nginx_sites_enabled: root.join("enabled"),
            nginx_vhost_secrets_dir: root.join("secrets"),
            nginx_main_conf: root.join("nginx.conf"),
            ..AgentConfig::default()
        };
        tokio::fs::create_dir_all(&cfg.nginx_sites_available)
            .await
            .unwrap();
        tokio::fs::create_dir_all(&cfg.nginx_sites_enabled)
            .await
            .unwrap();
        let main = cfg.nginx_main_conf.to_string_lossy().into_owned();
        tokio::fs::write(&cfg.nginx_main_conf, format!("user www-data;\npid {}/nginx.pid;\nerror_log {}/nginx-error.log;\nevents {{}}\nhttp {{ access_log off; include {}/*; }}\n", root.display(), root.display(), cfg.nginx_sites_enabled.display())).await.unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let domain = "shop.example.com";
        let mut revisions = Vec::new();
        let mut pairs = Vec::new();
        for bits in ["2048", "1024"] {
            let cert = root
                .join(format!("{bits}.crt"))
                .to_string_lossy()
                .into_owned();
            let key = root
                .join(format!("{bits}.key"))
                .to_string_lossy()
                .into_owned();
            run(
                "openssl",
                &[
                    "req",
                    "-x509",
                    "-newkey",
                    &format!("rsa:{bits}"),
                    "-nodes",
                    "-subj",
                    "/CN=shop.example.com",
                    "-days",
                    "30",
                    "-keyout",
                    &key,
                    "-out",
                    &cert,
                ],
            )
            .await
            .unwrap();
            let pair = CustomCertificate {
                certificate_pem: tokio::fs::read_to_string(cert).await.unwrap(),
                private_key_pem: tokio::fs::read_to_string(key).await.unwrap(),
            };
            let revision = uuid::Uuid::new_v4();
            vhost_secrets::write_vhost_secrets(
                &cfg,
                WriteVhostSecretsParams {
                    project_slug: "shop".into(),
                    domain: domain.into(),
                    revision,
                    previous_revision: None,
                    basic_auth: SecretChange::Keep,
                    certificate: SecretChange::Set(pair.clone()),
                },
            )
            .await
            .unwrap();
            revisions.push(revision);
            pairs.push(pair);
        }
        let render = |revision| {
            let dir = vhost_secrets::revision_dir(&cfg, domain, Some(revision));
            format!("server {{ listen 127.0.0.1:{port} ssl; server_name {domain}; ssl_certificate {}/cert.pem; ssl_certificate_key {}/key.pem; location / {{ return 200 'old pair serving'; }} }}\n", dir.display(), dir.display())
        };
        let old = render(revisions[0]);
        nginx::write_compose_vhost(&cfg, domain, &old)
            .await
            .unwrap();
        // A file error log prevents the daemon retaining exec's capture pipe.
        run("nginx", &["-c", &main]).await.unwrap();
        let result = apply_vhost_changes(
            &cfg,
            &[(domain.into(), Some(render(revisions[1])))],
            || async {
                run("nginx", &["-t", "-c", &main]).await?;
                run("nginx", &["-s", "reload", "-c", &main]).await?;
                Ok(())
            },
        )
        .await;
        let response = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap()
            .get(format!("https://127.0.0.1:{port}/"))
            .send()
            .await;
        let _ = run("nginx", &["-s", "quit", "-c", &main]).await;
        assert!(result.is_err(), "Nginx must reject the 1024-bit key");
        assert!(response.unwrap().status().is_success());
        assert_eq!(
            tokio::fs::read_to_string(
                cfg.nginx_sites_available
                    .join(format!("scontrol-compose-{domain}.conf"))
            )
            .await
            .unwrap(),
            old
        );
        let old_dir = vhost_secrets::revision_dir(&cfg, domain, Some(revisions[0]));
        assert_eq!(
            tokio::fs::read_to_string(old_dir.join("cert.pem"))
                .await
                .unwrap(),
            pairs[0].certificate_pem
        );
        assert_eq!(
            tokio::fs::read_to_string(old_dir.join("key.pem"))
                .await
                .unwrap(),
            pairs[0].private_key_pem
        );
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn delayed_removal_cannot_touch_a_recreated_slug() {
        let tmp = std::env::temp_dir().join(format!("gene82-incarnation-{}", uuid::Uuid::new_v4()));
        let cfg = AgentConfig {
            docker_projects_root: tmp.clone(),
            ..AgentConfig::default()
        };
        let root = project_root(&cfg, "preview");
        let old = uuid::Uuid::new_v4();
        let new = uuid::Uuid::new_v4();
        let first = project_guard(&root).await;
        prepare_incarnation(&cfg, &root, old).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), project_guard(&root))
                .await
                .is_err()
        );
        assert!(fence_removal(&cfg, &root, Some(old)).await.unwrap());
        tokio::fs::remove_dir_all(&root).await.unwrap();
        drop(first);
        let second = project_guard(&root).await;
        prepare_incarnation(&cfg, &root, new).await.unwrap();
        assert!(
            prepare_incarnation(&cfg, &root, old).await.is_err(),
            "old deployments stay fenced after deletion"
        );
        drop(second);
        // This follows exactly the RPC removal path, before any host mutation.
        remove(
            &cfg,
            RemoveComposeProjectParams {
                project_slug: "preview".into(),
                expected_project_id: Some(old),
                remove_volumes: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(project_owner(&root).await.unwrap(), Some(new));
        let legacy = project_root(&cfg, "legacy");
        create_private_dir(&legacy).await.unwrap();
        let legacy_id = uuid::Uuid::new_v4();
        assert!(fence_removal(&cfg, &legacy, Some(legacy_id)).await.unwrap());
        assert_eq!(project_owner(&legacy).await.unwrap(), Some(legacy_id));
        tokio::fs::remove_dir_all(&legacy).await.unwrap();
        create_private_dir(&legacy).await.unwrap(); // recreated, still undeployed
        assert!(!fence_removal(&cfg, &legacy, Some(legacy_id)).await.unwrap());
        tokio::fs::remove_dir_all(tmp).await.unwrap();
    }

    #[tokio::test]
    async fn failed_vhost_validation_reload_and_write_restore_config_and_secret_paths() {
        let root = std::env::temp_dir().join(format!("gene82-vhost-{}", uuid::Uuid::new_v4()));
        let cfg = AgentConfig {
            nginx_sites_available: root.join("available"),
            nginx_sites_enabled: root.join("enabled"),
            ..AgentConfig::default()
        };
        tokio::fs::create_dir_all(&cfg.nginx_sites_available)
            .await
            .unwrap();
        tokio::fs::create_dir_all(&cfg.nginx_sites_enabled)
            .await
            .unwrap();
        let domain = "shop.example.com";
        let path = cfg
            .nginx_sites_available
            .join(format!("scontrol-compose-{domain}.conf"));
        let old =
            "ssl_certificate /secrets/old/cert.pem; ssl_certificate_key /secrets/old/key.pem;";
        nginx::write_compose_vhost(&cfg, domain, old).await.unwrap();
        let changes = vec![(
            domain.to_string(),
            Some("ssl_certificate /secrets/new/cert.pem;".into()),
        )];
        for failure in ["nginx -t", "reload"] {
            let mut calls = 0;
            let result = apply_vhost_changes(&cfg, &changes, || {
                calls += 1;
                let result = if calls == 1 {
                    Err(CoreError::External(failure.into()))
                } else {
                    Ok(())
                };
                std::future::ready(result)
            })
            .await;
            assert!(result.is_err());
            assert_eq!(calls, 2, "restored config must be reloaded");
            assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), old);
        }
        // First write succeeds, second staging write fails: restore before nginx -t.
        let blocked = cfg
            .nginx_sites_available
            .join(".scontrol-compose-blocked.example.com.conf.tmp");
        tokio::fs::create_dir_all(&blocked).await.unwrap();
        let changes = vec![
            changes[0].clone(),
            ("blocked.example.com".into(), Some("new".into())),
        ];
        let mut reloaded = false;
        assert!(apply_vhost_changes(&cfg, &changes, || {
            reloaded = true;
            std::future::ready(Ok(()))
        })
        .await
        .is_err());
        assert!(
            reloaded,
            "must enter rollback after the first mutation, not fail at backup"
        );
        assert_eq!(tokio::fs::read_to_string(path).await.unwrap(), old);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    /// Uses only UUID-namespaced fixture resources; requires Docker + alpine:latest.
    #[tokio::test]
    #[ignore = "requires a Docker daemon and alpine:latest"]
    async fn docker_preview_merge_isolation_fixture() {
        let slug = format!("gene82-{}", uuid::Uuid::new_v4().simple());
        let production = format!("{slug}-fixture-production");
        let root = std::env::temp_dir().join(&slug);
        tokio::fs::create_dir_all(&root).await.unwrap();
        let source = root.join("compose.yml");
        let source_arg = source.to_string_lossy().into_owned();
        let result: CoreResult<()> = async {
            run("docker", &["volume", "create", &production]).await?;
            let mount = format!("{production}:/data");
            run("docker", &["run", "--rm", "--pull=never", "-v", &mount, "alpine:latest", "touch", "/data/production-canary"]).await?;
            // Compose really resolves this anchor to the fixture production volume.
            let hostile = format!("x-resource: &resource\n  name: {production}\nservices:\n  web:\n    image: alpine:latest\n    volumes: [data:/data]\nvolumes:\n  data:\n    <<: *resource\n");
            tokio::fs::write(&source, &hostile).await.map_err(|e| CoreError::Io(e.to_string()))?;
            let model = run("docker", &["compose", "-p", &slug, "-f", &source_arg, "config", "--format", "json"]).await?;
            let model: serde_json::Value = serde_json::from_str(&model).map_err(|e| CoreError::External(e.to_string()))?;
            if model["volumes"]["data"]["name"] != production {
                return Err(CoreError::External("fixture did not resolve merge".into()));
            }
            let hostile: Yaml = serde_yaml::from_str(&hostile).unwrap();
            if ephemeral_policy(&hostile).is_ok() { return Err(CoreError::External("merged shared volume was allowed".into())); }
            // A safe anchored model gets a separate project-scoped volume.
            let safe = "x-resource: &resource {}\nservices:\n  web:\n    image: alpine:latest\n    volumes: [data:/data]\nvolumes:\n  data:\n    <<: *resource\n";
            ephemeral_policy(&serde_yaml::from_str(safe).unwrap())?;
            tokio::fs::write(&source, safe).await.map_err(|e| CoreError::Io(e.to_string()))?;
            run("docker", &["compose", "-p", &slug, "-f", &source_arg, "run", "--rm", "--pull", "never", "web", "test", "!", "-e", "/data/production-canary"]).await?;
            run("docker", &["compose", "-p", &slug, "-f", &source_arg, "down"]).await?;
            remove_owned_volumes(&slug).await?;
            let (code, _, _) = run_allow_nonzero("docker", &["volume", "inspect", &format!("{slug}_data")]).await?;
            if code == 0 { return Err(CoreError::External("preview volume was not removed".into())); }
            run("docker", &["run", "--rm", "--pull=never", "-v", &mount, "alpine:latest", "test", "-e", "/data/production-canary"]).await?;
            Ok(())
        }.await;
        // Cleanup even on a failed assertion; never touch non-fixture resources.
        let _ = run_allow_nonzero(
            "docker",
            &[
                "compose",
                "-p",
                &slug,
                "-f",
                &source_arg,
                "down",
                "--volumes",
            ],
        )
        .await;
        let _ = run_allow_nonzero("docker", &["volume", "rm", &production]).await;
        tokio::fs::remove_dir_all(root).await.unwrap();
        result.unwrap();
    }

    #[test]
    fn only_the_previews_own_volumes_are_removed() {
        let listing = "shop-pr-1_data\nshop-pr-1_cache\nshop_data\nshop-pr-12_data\nshop-pr-1_\nshop-pr-1_x;rm\nother\n";
        assert_eq!(
            owned_volume_names("shop-pr-1", listing),
            vec!["shop-pr-1_data", "shop-pr-1_cache"]
        );
    }

    #[test]
    fn named_certificates_skip_acme_and_are_validated() {
        let mut wildcard = binding("shop-pr-1.preview.example.com", "web", 40011, true);
        wildcard.certificate = Some("preview.example.com".into());
        // No ACME email needed: certbot is never asked for a wildcard.
        assert!(validate_bindings(std::slice::from_ref(&wildcard), None).is_ok());
        assert_eq!(certificate_of(&wildcard), "preview.example.com");
        wildcard.certificate = Some("../../etc".into());
        assert!(validate_bindings(&[wildcard], None).is_err());
    }

    #[test]
    fn rejects_invalid_or_conflicting_bindings() {
        assert!(validate_bindings(&[binding("a.example.com", "web", 40001, false)], None).is_ok());
        // HTTPS needs an ACME email.
        assert!(validate_bindings(&[binding("a.example.com", "web", 40001, true)], None).is_err());
        assert!(validate_bindings(
            &[binding("a.example.com", "web", 40001, true)],
            Some("ops@example.com")
        )
        .is_ok());
        assert!(validate_bindings(
            &[binding("a.example.com", "web", 40001, true)],
            Some("-oProxyCommand@example.com")
        )
        .is_err());
        // Duplicate host port, privileged host port, injection in names.
        assert!(validate_bindings(
            &[
                binding("a.example.com", "web", 40001, false),
                binding("b.example.com", "web", 40001, false)
            ],
            None
        )
        .is_err());
        assert!(validate_bindings(&[binding("a.example.com", "web", 80, false)], None).is_err());
        assert!(
            validate_bindings(&[binding("a.example.com", "web;rm", 40001, false)], None).is_err()
        );
        assert!(
            validate_bindings(&[binding("a.com\nlisten 1", "web", 40001, false)], None).is_err()
        );
    }

    #[test]
    fn bindings_must_target_declared_services() {
        let compose: Yaml = serde_yaml::from_str("services:\n  web:\n    image: nginx").unwrap();
        assert!(check_bindings_against_compose(
            &compose,
            &[binding("a.example.com", "web", 40001, false)]
        )
        .is_ok());
        assert!(check_bindings_against_compose(
            &compose,
            &[binding("a.example.com", "db", 40001, false)]
        )
        .is_err());
    }

    #[tokio::test]
    async fn compose_path_symlink_cannot_escape_source() {
        let base = std::env::temp_dir().join(format!("scontrol-compose-{}", uuid::Uuid::new_v4()));
        let code = base.join("code");
        std::fs::create_dir_all(&code).unwrap();
        std::fs::write(base.join("outside.yml"), "services: {}").unwrap();
        std::fs::write(code.join("inside.yml"), "services: {}").unwrap();
        std::os::unix::fs::symlink(base.join("outside.yml"), code.join("escape.yml")).unwrap();
        assert!(ensure_inside(&code, &code.join("inside.yml")).await.is_ok());
        assert!(ensure_inside(&code, &code.join("escape.yml"))
            .await
            .is_err());
        std::fs::remove_dir_all(base).ok();
    }

    #[tokio::test]
    async fn environment_file_is_private_and_round_trips() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("scontrol-env-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join(ENV_FILE);
        let env = vec![("TOKEN".to_string(), "a=b c".to_string())];
        write_environment(&path, &env).await.unwrap();
        assert_eq!(read_environment(&path).await.unwrap(), env);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(base).ok();
    }

    /// What compose-go's `dotenv` parser yields for one encoded value: the
    /// unquoted path cuts ` #` comments and trims trailing space; the
    /// double-quoted one unescapes `\X` (`\$` and `$$` are a literal `$`).
    /// Braced references resolve from `vars`, like `--env-file` lookups.
    fn compose_dotenv_value(raw: &str, vars: &[(&str, &str)]) -> String {
        let (text, quoted) = match raw.strip_prefix('"') {
            Some(rest) => (rest.strip_suffix('"').expect("terminated"), true),
            None => (raw.split(" #").next().unwrap().trim_end(), false),
        };
        let mut unescaped = String::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if quoted && c == '\\' {
                match chars.next().expect("escape at the end") {
                    'n' => unescaped.push('\n'),
                    't' => unescaped.push('\t'),
                    '$' => unescaped.push_str("$$"),
                    other => unescaped.push(other),
                }
            } else {
                assert!(!(quoted && c == '"'), "unescaped quote in {raw}");
                unescaped.push(c);
            }
        }
        let mut out = String::new();
        let mut rest = unescaped.as_str();
        while let Some(c) = rest.chars().next() {
            if let Some(after) = rest.strip_prefix("$$") {
                out.push('$');
                rest = after;
            } else if let Some(body) = rest.strip_prefix("${") {
                let end = body.find('}').expect("closed reference");
                let inner = &body[..end];
                let name = inner.split([':', '-', '?', '+']).next().unwrap();
                let fallback = inner[name.len()..].trim_start_matches(':');
                let found = vars.iter().find(|(k, _)| *k == name).map(|(_, v)| *v);
                match (found, fallback.chars().next()) {
                    (Some(_), Some('+')) => out.push_str(&fallback[1..]),
                    (Some(v), _) => out.push_str(v),
                    (None, Some('-')) => out.push_str(&fallback[1..]),
                    (None, _) => {}
                }
                rest = &body[end + 1..];
            } else if c == '$' {
                // A lone `$NAME` would be interpolated: never written bare.
                assert!(
                    !rest[1..].starts_with(|c: char| c == '_' || c.is_ascii_alphabetic()),
                    "unescaped $ in {raw}"
                );
                out.push('$');
                rest = &rest[1..];
            } else {
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
        out
    }

    #[test]
    fn plain_environment_values_stay_unquoted() {
        for value in [
            "",
            "abc123",
            "postgres://u:p@db:5432/app?ssl=true",
            "a=b",
            "x,y;z!",
        ] {
            assert_eq!(encode_env_value(value), value);
        }
    }

    #[test]
    fn special_environment_values_reach_the_container_literally() {
        let cases = [
            ("p#ssword!123", r#""p#ssword!123""#),
            ("p #ssword", r#""p #ssword""#),
            ("#leading", r##""#leading""##),
            ("two words", r#""two words""#),
            ("tab\there", "\"tab\there\""),
            (" padded ", r#"" padded ""#),
            (r#"say "hi""#, r#""say \"hi\"""#),
            (
                r#"{"a":[1,"b c"],"n":"x\ny"}"#,
                r#""{\"a\":[1,\"b c\"],\"n\":\"x\\ny\"}""#,
            ),
            (r"C:\new\table", r#""C:\\new\\table""#),
            (r"ends\", r#""ends\\""#),
            ("it's", r#""it's""#),
            ("'quoted'", r#""'quoted'""#),
            ("pa$word", r#""pa$$word""#),
            ("a$$b", r#""a$$$$b""#),
            ("cost$", r#""cost$$""#),
            ("$(whoami)`id`", r#""$$(whoami)`id`""#),
            ("${1X}", r#""$${1X}""#),
            ("${}", r#""$${}""#),
            ("${A:-$B}", r#""$${A:-$$B}""#),
            ("ünïcode ✓", r#""ünïcode ✓""#),
        ];
        for (value, encoded) in cases {
            assert_eq!(encode_env_value(value), encoded, "encoding {value}");
            assert_eq!(compose_dotenv_value(encoded, &[("A", "set")]), value);
            assert_eq!(decode_env_value(encoded), value, "decoding {encoded}");
        }
    }

    #[test]
    fn braced_environment_references_still_interpolate() {
        let vars = [("PATH", "/usr/bin"), ("DB_HOST", "db"), ("_X1", "x")];
        let cases = [
            (
                "${PATH}:/opt/bin",
                r#""${PATH}:/opt/bin""#,
                "/usr/bin:/opt/bin",
            ),
            ("${_X1}", r#""${_X1}""#, "x"),
            ("host ${DB_HOST}", r#""host ${DB_HOST}""#, "host db"),
            (
                "${MISSING:-local host}",
                r#""${MISSING:-local host}""#,
                "local host",
            ),
            ("${DB_HOST:-other}#1", r#""${DB_HOST:-other}#1""#, "db#1"),
            ("$5 ${PATH-x}$", r#""$$5 ${PATH-x}$$""#, "$5 /usr/bin$"),
            ("${DB_HOST:+on}", r#""${DB_HOST:+on}""#, "on"),
        ];
        for (value, encoded, delivered) in cases {
            assert_eq!(encode_env_value(value), encoded, "encoding {value}");
            assert_eq!(compose_dotenv_value(encoded, &vars), delivered);
            assert_eq!(decode_env_value(encoded), value, "decoding {encoded}");
        }
    }

    #[test]
    fn static_builds_get_the_values_unquoted() {
        let env = [
            ("A".to_string(), "p #ss \"x\" $y".to_string()),
            ("B".to_string(), String::new()),
        ];
        assert_eq!(docker_run_env_body(&env), "A=p #ss \"x\" $y\nB=\n");
    }

    #[tokio::test]
    async fn special_environment_values_round_trip_through_the_file() {
        let base = std::env::temp_dir().join(format!("scontrol-env-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join(ENV_FILE);
        let env: Vec<(String, String)> = [
            ("DB_PASSWORD", "p#ssword!123"),
            ("JSON", r#"{"k": "v\n", "list": [1, 2]}"#),
            ("SECRET", r#"a$b"c'd\e f"#),
            ("URL", "${BASE}/api"),
            ("PLAIN", "value"),
            ("EMPTY", ""),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        write_environment(&path, &env).await.unwrap();
        assert_eq!(read_environment(&path).await.unwrap(), env);
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("DB_PASSWORD=\"p#ssword!123\"\n"), "{body}");
        assert!(body.contains("PLAIN=value\n"), "{body}");
        // Files written before values were quoted are still read as is.
        std::fs::write(&path, "OLD=raw value#1\n").unwrap();
        assert_eq!(
            read_environment(&path).await.unwrap(),
            vec![("OLD".to_string(), "raw value#1".to_string())]
        );
        std::fs::remove_dir_all(base).ok();
    }

    #[tokio::test]
    async fn environment_versions_preserve_legacy_values_and_clean_up_on_cancel() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("scontrol-env-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join(ENV_FILE);
        let legacy = "QUOTED=\"keep quotes\"\nSINGLE='keep quotes'\nSLASH=\"a\\n\\t\\\\b\"\nDOLLAR=\"a$$b\"\n";
        std::fs::write(&path, legacy).unwrap();
        let parsed = read_environment(&path).await.unwrap();
        for (line, (_, value)) in legacy.lines().zip(&parsed) {
            assert_eq!(line.split_once('=').unwrap().1, value);
        }
        let guard = RunEnvironment::create(&base, legacy).unwrap();
        assert_eq!(guard.path, path);
        drop(guard);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
        assert!(parse_environment("# scontrol-env-format: 99\nX=y\n").is_err());

        let env = vec![("TOKEN".to_string(), "p #ss \"q\" $x \\end".to_string())];
        write_environment(&path, &env).await.unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.starts_with(ENV_FORMAT));
        assert_eq!(read_environment(&path).await.unwrap(), env);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let root = base.clone();
        let task = tokio::spawn(async move {
            let guard = RunEnvironment::create(&root, &body).unwrap();
            tx.send(guard.path.clone()).unwrap();
            std::future::pending::<()>().await;
            drop(guard);
        });
        let run_path = rx.await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&run_path).unwrap(),
            docker_run_env_body(&env)
        );
        assert_eq!(
            std::fs::metadata(&run_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!run_path.exists());
        assert!(path.exists());
        std::fs::remove_dir_all(base).unwrap();
    }

    /// Run with `cargo test -p panel-agent --features docker real_compose_ -- --ignored`.
    /// Needs the Compose plugin, not a Docker daemon or any pulled images.
    #[tokio::test]
    #[ignore = "requires the real Docker Compose plugin"]
    async fn real_compose_resolution_masks_effective_values() {
        let base =
            std::env::temp_dir().join(format!("scontrol-real-compose-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let paths = ProjectPaths {
            code_dir: base.clone(),
            compose: base.join("compose.yml"),
            env: Some(base.join(ENV_FILE)),
            override_file: Some(base.join("override.yml")),
        };
        let environment: Vec<(String, String)> = [
            ("BASE", "base-secret-8371"),
            ("RESOLVED", "${BASE}/suffix"),
            (
                "FALLBACK",
                "${SCONTROL_TEST_MISSING_8842:-fallback-secret-8371}",
            ),
            ("ALTERNATE", "x${BASE:+alternate-secret-8371}y"),
            ("DOLLAR", "price$789 # hash"),
            ("JSON", r#"{"a": "b\\c"}"#),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        write_environment(paths.env.as_ref().unwrap(), &environment)
            .await
            .unwrap();
        std::fs::write(base.join("legacy.env"), "LEGACY=\"quoted-legacy-8371\"\nSINGLE='single-legacy-8371'\nCOMMENT=comment-secret-8371 # ignored\nLOCAL_DOLLAR='local$secret-8371'\n").unwrap();
        std::fs::write(&paths.compose, "services:\n  web:\n    image: alpine\n    env_file: [env, legacy.env]\n    build:\n      context: .\n      args:\n        TOKEN: ${BASE}/build\n        LITERAL: 'build$$secret-8371'\n    environment:\n      INLINE: 'inline$$secret-8371'\n      DIRECT: ${BASE}/direct\n      HOST_ONLY: ${SCONTROL_TEST_HOST_8842}\n      MULTILINE: ${SCONTROL_TEST_MULTILINE_8842}\n").unwrap();
        std::fs::write(
            paths.override_file.as_ref().unwrap(),
            "services:\n  web:\n    environment:\n      OVERRIDE: ${BASE}/override\n",
        )
        .unwrap();
        let envs = [
            ("SCONTROL_TEST_HOST_8842", "host-secret-8371"),
            (
                "SCONTROL_TEST_MULTILINE_8842",
                "first-secret-8371\nlast-secret-8371",
            ),
        ];
        let secrets = resolved_environment_secrets(&base, "mask-test", &paths, &envs)
            .await
            .unwrap();
        let expected = [
            "base-secret-8371/suffix",
            "fallback-secret-8371",
            "xalternate-secret-8371y",
            "price$789 # hash",
            r#"{"a": "b\\c"}"#,
            "quoted-legacy-8371",
            "single-legacy-8371",
            "comment-secret-8371",
            "local$secret-8371",
            "inline$secret-8371",
            "build$secret-8371",
            "base-secret-8371/direct",
            "base-secret-8371/build",
            "base-secret-8371/override",
            "host-secret-8371",
            "first-secret-8371",
            "last-secret-8371",
        ];
        // Neither Docker's own plugin variables nor names Docker prints in
        // every line (project, service, image) are masked.
        for value in ["docker", "mask-test", "alpine"] {
            assert!(!secrets.iter().any(|s| s == value), "masked: {value:?}");
        }
        let id = uuid::Uuid::new_v4();
        let mut log = DeployLog::create(
            &base.join("logs"),
            id,
            65536,
            vec!["inherited-8371".into()],
            watch::channel(false).1,
        )
        .await
        .unwrap();
        log.extend_secrets(secrets.clone());
        for value in expected {
            assert!(
                secrets.iter().any(|s| s == value),
                "unresolved mask: {value:?}"
            );
            assert_eq!(
                filter_log_line(value, &secrets, None).as_deref(),
                Some("********")
            );
            assert!(filter_log_line(value, &secrets, Some(value)).is_none());
            log.line(value.as_bytes()).await.unwrap();
            let error = deploy_log::redact_error(CoreError::External(value.into()), &secrets);
            assert!(!error.message().contains(value));
        }
        log.line(b"inherited-8371").await.unwrap();
        let content = deploy_log::read_chunk(&base.join("logs"), id, 0, 65536)
            .await
            .unwrap()
            .content;
        for value in expected.into_iter().chain(["inherited-8371"]) {
            assert!(!content.contains(value));
        }
        write_action_log(
            &base,
            "mask-test",
            &paths,
            "fallback-secret-8371",
            "quoted-legacy-8371",
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(base.join("logs/latest.log")).unwrap(),
            "****************"
        );

        // A required-variable diagnostic contains its secret default/error
        // text in stderr; the public error must never echo that diagnostic.
        std::fs::write(
            &paths.compose,
            "services:\n  web:\n    image: ${SCONTROL_TEST_MISSING_8842:?required-secret-8371}\n",
        )
        .unwrap();
        let error = resolved_environment_secrets(&base, "mask-test", &paths, &envs)
            .await
            .unwrap_err();
        assert!(error
            .message()
            .contains("cannot resolve Compose environment safely"));
        assert!(!error.message().contains("required-secret-8371"));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn removing_volumes_takes_anonymous_ones_with_the_containers() {
        let paths = ProjectPaths {
            code_dir: PathBuf::from("/srv/p/code"),
            compose: PathBuf::from("/srv/p/code/docker-compose.yml"),
            env: Some(PathBuf::from("/srv/p/env")),
            override_file: None,
        };
        let args = compose_rm_args("shop", &paths);
        assert_eq!(
            args,
            [
                "compose",
                "-p",
                "shop",
                "--project-directory",
                "/srv/p/code",
                "--env-file",
                "/srv/p/env",
                "-f",
                "/srv/p/code/docker-compose.yml",
                "rm",
                "--stop",
                "--force",
                "--volumes",
            ]
        );
    }

    #[test]
    fn structural_names_and_the_agents_own_environment_are_not_masked() {
        let model = serde_json::json!({ "services": {
            "wordpress": { "image": "wordpress:6-apache" },
            "db": { "image": "registry.example.com:5000/team/mariadb:11@sha256:abc" },
            "built": { "build": { "context": "." } },
        }});
        let names = structural_identifiers("shop", &model);
        for name in [
            "shop",
            "wordpress",
            "db",
            "built",
            "mariadb",
            "team",
            "registry.example.com:5000/team/mariadb",
        ] {
            assert!(names.contains(name), "{name}");
        }
        // Tags, digests and anything else stay maskable.
        assert!(!names.contains("6-apache") && !names.contains("11"));

        assert!(is_agent_process_variable(
            "DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND=docker"
        ));
        assert!(is_agent_process_variable("COMPOSE_PROJECT_NAME=shop"));
        let path = std::env::var("PATH").unwrap();
        assert!(is_agent_process_variable(&format!("PATH={path}")));
        // The same name with another value comes from the project.
        assert!(!is_agent_process_variable("PATH=project-secret-value"));
        assert!(!is_agent_process_variable("DB_PASSWORD=hunter2-hunter2"));
        assert!(!is_agent_process_variable(
            "continuation of a multiline value"
        ));
    }

    #[tokio::test]
    async fn overridden_inherited_values_are_kept_private_for_masking() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("scontrol-mask-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let cfg = AgentConfig {
            docker_projects_root: base.clone(),
            docker_volumes_root: std::path::PathBuf::from("/nonexistent-volumes"),
            ..AgentConfig::default()
        };
        write_project_environment(
            &cfg,
            WriteComposeEnvironmentParams {
                project_slug: "layered".into(),
                environment: vec![("DB_URL".into(), "service-value-1".into())],
                masked_values: vec!["project-value-1".into()],
            },
        )
        .await
        .unwrap();
        let root = project_root(&cfg, "layered");
        let secrets = maskable_secrets(environment_secrets(&root).await.unwrap());
        let line = redact("db=service-value-1 old=project-value-1", &secrets);
        assert!(!line.contains("service-value-1"), "{line}");
        assert!(!line.contains("project-value-1"), "{line}");
        let mode = std::fs::metadata(root.join(MASKED_VALUES_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        assert!(validate_masked_values(&["a\nb".into()]).is_err());
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn parses_compose_ps_json_lines_and_arrays() {
        let line = r#"{"Service":"web","Name":"shop-web-1","Image":"nginx","State":"running","Status":"Up 2 minutes (healthy)","Health":"healthy","ExitCode":0,"Publishers":[{"URL":"127.0.0.1","TargetPort":80,"PublishedPort":40000,"Protocol":"tcp"},{"URL":"","TargetPort":443,"PublishedPort":0,"Protocol":"tcp"}]}"#;
        let worker = r#"{"Service":"worker","Name":"shop-worker-1","Image":"app","State":"exited","Status":"Exited (1)","ExitCode":1,"Publishers":null}"#;
        let services = parse_ps_json(&format!("{line}\n{worker}\n")).unwrap();
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].name, "web");
        assert_eq!(services[0].container, "shop-web-1");
        assert_eq!(services[0].health, "healthy");
        assert_eq!(
            services[0].ports,
            vec!["127.0.0.1:40000->80/tcp", "443/tcp"]
        );
        assert_eq!(services[1].exit_code, 1);
        assert!(services[1].ports.is_empty());

        let array = parse_ps_json(&format!("[{line}]")).unwrap();
        assert_eq!(array.len(), 1);
        assert!(parse_ps_json("").unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancelling_stops_the_running_process_group() {
        let dir = std::env::temp_dir().join(format!("scontrol-cancel-{}", uuid::Uuid::new_v4()));
        let (tx, rx) = watch::channel(false);
        let mut log = DeployLog::create(&dir, uuid::Uuid::new_v4(), 4096, vec![], rx)
            .await
            .unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            tx.send(true).ok();
        });
        let started = std::time::Instant::now();
        let result = run_streamed("sleep", &["30"], &[], &mut log, Duration::from_secs(60)).await;
        assert!(matches!(result, Err(CoreError::Cancelled(_))));
        assert!(started.elapsed() < Duration::from_secs(5));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn timeout_stops_the_running_process_group() {
        let dir = std::env::temp_dir().join(format!("scontrol-timeout-{}", uuid::Uuid::new_v4()));
        let mut log = DeployLog::create(
            &dir,
            uuid::Uuid::new_v4(),
            4096,
            vec![],
            watch::channel(false).1,
        )
        .await
        .unwrap();
        let result =
            run_streamed("sleep", &["30"], &[], &mut log, Duration::from_millis(200)).await;
        assert!(matches!(result, Err(CoreError::External(m)) if m.contains("timed out")));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn argv_keeps_each_value_discrete_and_positionals_after_double_dash() {
        // Values a validator would refuse, to show the argv shape alone keeps
        // them inert: no shell parses them and none can become an option.
        let hostile = "x; rm -rf / $(id) `id` --upload-pack=evil";

        let clone = git_clone_args(hostile, hostile, "/var/lib/scontrol/docker/app/code");
        let dash = clone.iter().position(|a| *a == "--").unwrap();
        assert_eq!(clone[dash + 1], hostile);
        assert_eq!(clone[dash + 2], "/var/lib/scontrol/docker/app/code");
        assert_eq!(
            clone[clone.iter().position(|a| *a == "--branch").unwrap() + 1],
            hostile
        );

        let fetch = git_fetch_args("/srv/code", hostile);
        assert_eq!(&fetch[fetch.len() - 2..], &["--", hostile]);

        let certbot = certbot_webroot_args("/var/lib/scontrol/acme", hostile, hostile);
        assert_eq!(
            certbot[certbot.iter().position(|a| *a == "-d").unwrap() + 1],
            hostile
        );
        assert_eq!(certbot[certbot.len() - 1], hostile);
        assert!(certbot.contains(&"--non-interactive"));

        let paths = ProjectPaths {
            code_dir: "/data/my app/code".into(),
            compose: "/data/my app/code/compose file.yml".into(),
            env: Some("/data/my app/env".into()),
            override_file: Some("/data/my app/scontrol.override.yml".into()),
        };
        let up = compose_up_args("my-app", &paths, true, true);
        assert_eq!(&up[..3], &["compose", "-p", "my-app"]);
        assert!(up.contains(&"/data/my app/code/compose file.yml".to_string()));
        assert_eq!(
            up[up.iter().position(|a| a == "--env-file").unwrap() + 1],
            "/data/my app/env",
            "the env file is passed by path; values never reach argv"
        );
        assert!(up.ends_with(&[
            "up".into(),
            "-d".into(),
            "--build".into(),
            "--remove-orphans".into(),
            "--pull".into(),
            "always".into()
        ]));
        assert!(!compose_up_args("my-app", &paths, true, false).contains(&"--pull".to_string()));
        // A rollback neither builds nor pulls.
        let rollback = compose_up_args("my-app", &paths, false, false);
        assert!(rollback.ends_with(&["up".into(), "-d".into(), "--remove-orphans".into()]));
        assert!(!rollback.iter().any(|a| a == "--build" || a == "--pull"));

        for args in [clone.to_vec(), fetch.to_vec(), certbot.to_vec()] {
            assert!(!args
                .iter()
                .any(|a| *a == "sh" || *a == "-c" || *a == "bash"));
        }
    }
}
