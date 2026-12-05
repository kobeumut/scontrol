# AGENTS.md

Guidance for AI coding agents working in this repository. `CLAUDE.md` imports this file, so Claude Code follows the same rules as every other tool.

## Project Overview

scontrol is a lightweight, Rust-based server control panel for Ubuntu/Debian, meant as an alternative to HestiaCP and CloudPanel. It manages PHP, Node.js, and Python sites. Docker (application and Compose deployments), Mail, and Antivirus are optional and are selected at install time. The panel exposes an MCP (Model Context Protocol) server so AI tools can call panel operations, and it opens GitHub PRs when managed configuration changes.

## Architecture

```
Browser → Nginx ─┬─ /api/*  → panel-api ──(Unix socket RPC)──► panel-agent (root) → host
                 └─ /*      → frontend (static)                 │
                                    └──► PostgreSQL (panel state) ┘
```

| Component | Path | Role |
|-----------|------|------|
| panel-api | `panel/crates/panel-api` | Axum HTTP API, auth, business logic, MCP server (`/api/mcp`). Runs as the unprivileged `scontrol` user. |
| panel-agent | `panel/crates/panel-agent` | Root-level host operations behind a Unix-socket RPC. Runs as root. |
| panel-core | `panel/crates/panel-core` | Shared types, errors, security helpers, agent RPC protocol and client, `AdapterPort` trait, `MockAdapter`. |
| panel-cli | `panel/crates/panel-cli` | Administration CLI. Talks to PostgreSQL and the agent socket directly, so it works during install. |
| Frontend | `panel/frontend` | React 19 + Vite + TypeScript dashboard (npm package `scontrol-web`). |

Supporting directories: `install/` (installer, auto-PR script, Nginx config), `systemd/` (unit files), `.kilo/plans/` (architecture plan), `TASK.md` (live checklist).

## Key Conventions

### Security
- Build every host command with `Command::new(..).arg(..)`. Never build a command with `format!` or string concatenation, never use `sh -c`, and never pass a user-controlled command string. This turns unescaped-input bugs from remote-code-execution risks into type and validation errors.
- Spawn processes only through `panel-agent/src/adapters/exec.rs`, whose `ALLOWED_PROGRAMS` list excludes every shell. A source-scan test enforces this; add a new tool to the list in the same change that uses it.
- Every adapter takes pre-validated typed arguments. Validate user input with allow-lists before it reaches an adapter: project IDs, service names, hostnames, paths, branches, images, ports.
- panel-agent runs as root, so keep privileged logic there, typed and validated. panel-api stays unprivileged.
- Password hashing is Argon2id. Session cookies are AES-GCM encrypted. TOTP 2FA is part of core.
- Never log or return secret values. Redact configured secrets from logs.
- Never expose Docker's TCP socket.
- `.env` files are git-ignored. Keep real secrets out of commits.

### Rust
- Edition 2021+. Every crate root has `#![forbid(unsafe_code)]`. Keep it.
- `thiserror` for error types, `serde` for serialization, async handlers on Tokio, Axum 0.7 for HTTP.
- Shared dependency versions live in `[workspace.dependencies]` in `panel/Cargo.toml`.
- Database access is PostgreSQL through SQLx with compile-time checked queries. Migrations live in `panel/crates/panel-api/migrations/`.

### Adapters
Each host operation is a method on `AdapterPort` (`panel/crates/panel-core/src/adapters.rs`). The API calls it, the agent implements it, and tests use `MockAdapter` (`panel_core::adapters::mock`).

```rust
#[async_trait]
pub trait AdapterPort: Send + Sync {
    async fn create_site(&self, params: CreateSiteParams) -> CoreResult<()>;
    async fn delete_site(&self, params: DeleteSiteParams) -> CoreResult<()>;
    // ...
}
```

Mock adapters let unit tests fail a step on purpose, so rollback paths get exercised.

### Optional Features
Docker, mail, and antivirus are Cargo features of `panel-agent` (`docker`, `mail`, `antivirus`), plus `builders` (Nixpacks, Railpack, Buildpacks; implies `docker`). They are off by default and gated with `#[cfg(feature = "...")]`. An installation that did not opt in must not install their packages or compile their code.

## Docker Deployment (Dokploy-inspired)

Docker is **not** a Portainer-like container dashboard. It is a lightweight PaaS-style deployment workflow inspired by Dokploy's application, Compose, and deployment models.

- The primary unit is a named project/application or Compose project, not an arbitrary `docker run` command.
- Supported sources are Compose from Git, raw Compose, single-service applications (a validated image reference, a Dockerfile in Git, or a Git checkout built by Nixpacks, Railpack, or Cloud Native Buildpacks), and static sites served by the host Nginx. Panel-managed inputs are a validated source/Compose path, a write-only environment file, and a stable project name. Deployments keep status, history, commit SHA, and bounded logs.
- Deploy with typed argv only, for example `docker compose -p <project> -f <file> up -d --remove-orphans`. Never put credentials on argv; pass them through env, 0600 files, or stdin.
- Deployments are asynchronous. The `compose_deployments` table is a durable queue: endpoints insert a `queued` row and return `202`, and the workers in `services/deploy_queue.rs` claim rows with `FOR UPDATE SKIP LOCKED`. One project deploys at a time; separate projects run in parallel. Do not run a deployment inside an HTTP handler.
- Compose files are application-controlled code, but they are still validated (`compose_policy` in `adapters/compose.rs`). Reject privileged mode, host namespaces, devices, dangerous capabilities, and forbidden host bind mounts. Every host path a Compose file names (binds, `env_file`, build context and Dockerfile, secret/config files) must resolve inside the source tree, symlinks included. `include`, cross-file `extends`, `label_file`, and volume `driver_opts` are refused, as is a Compose path that resolves outside the source tree. Write all files under the project's isolated directory (installer default `/var/lib/scontrol/docker/<slug>/`).
- Applications (`ComposeSource::Application`, image or Dockerfile) are rendered by the agent into a generated Compose file (`code/docker-compose.yml` for images, `code/.scontrol-app.yml` in the checkout for Dockerfiles), so they share the Compose deploy engine. Render with `serde_yaml` values, never string templates; the shared validation is `ApplicationSpec::validate` in panel-core.
- Builders (`ApplicationBuild::Builder`) are behind the agent Cargo feature `builders` (implies `docker`) and pinned, checksummed binaries from the installer. They run through `adapters/builders.rs` with typed argv, get the canonicalized context, never receive environment values (their only channel is argv), and write side outputs to the agent-owned `build/` directory, never into the checkout. The image `scontrol-app/<slug>:latest` is used with `pull_policy: never`.
- Static sites (`ComposeSource::Static`) run no container. An optional build runs exec-form commands in `docker run --cap-drop ALL --security-opt no-new-privileges` with the checkout mounted. The publish directory must canonicalize inside the checkout, and `publish_tree` copies only regular files and directories (lstat, no symlinks, no `.git`, mode 0644/0755) into `<static_sites_root>/<slug>/releases/<deployment>/`. The vhost serves that directory with `disable_symlinks on`.
- Services (Compose projects) belong to an environment of a project: `projects → environments → compose_projects`. Variables are layered project → environment → service, and on a shared key the most specific layer wins.
- Environment values are write-only. panel-api stores each layer only sealed with `SecretBox` in `env_variables` (AAD = layer + scope id + key) and returns key names only, with the layer that wins and the layers it overrides. Right before a deployment the queue worker merges the layers (`services/env_layers.rs`) and writes the result to the agent through `write_compose_environment`, never through a queue row, response, audit entry, or log. Overridden inherited values travel as `masked_values` only so the agent can mask them too. The agent keeps the merged set in a 0600 `env` file outside `code/` (overridden values in 0600 `env.masked`) and masks all of them in deployment and container logs. `write_environment` encodes values for the Compose dotenv parser (`encode_env_value`): plain values stay unquoted, anything else is double-quoted with `\` and `"` escaped, and every `$` is literal (`$$`) except a braced `${NAME}` / `${NAME:-default}` reference. Never write raw values into that file, and never hand it to plain `docker run --env-file`, which reads quotes literally (static builds get an unquoted `env.run` copy).
- A service from before layering has `env_layered = false`: the panel never saw its own variables, so deployments leave its agent `env` file alone (no inheritance) until its variables are saved once through the panel.
- A project domain is an explicit binding to a declared service and container port. The agent publishes that port on `127.0.0.1:<40000–49999>` through a generated `scontrol.override.yml`, writes an Nginx vhost `scontrol-compose-<domain>.conf`, and rolls back if `nginx -t` fails. HTTPS uses `certbot certonly --webroot` from `acme_webroot` (`/srv/scontrol/acme`; keep it outside the 0750 data root, because the Nginx worker must traverse every parent). No Traefik.
- Code map:
  - `panel-agent`: `adapters/s3.rs` (SigV4 S3 client, multipart streaming), `adapters/backup.rs` (database/volume backup and restore pipelines), `adapters/compose.rs` (including static sites), `adapters/scheduled_jobs.rs` (timers and the `run-scheduled-job` helper), `adapters/metrics.rs` (in-process `/proc` and cgroup v2 sampler), `adapters/builders.rs`, `adapters/deploy_log.rs`, `adapters/docker_config.rs`, `adapters/db_exposure.rs` (database outside access), `adapters/git_auth.rs` (deploy keys, HTTPS tokens, per-deployment tokens, the `GIT_SSH`/`GIT_ASKPASS` helper mode), and `adapters/nginx.rs` (Compose and static vhosts, with redirect/basic-auth/prefix/custom-cert options), `adapters/vhost_secrets.rs` (0600 htpasswd and certificate files), and `adapters/terminal.rs` (PTY `docker exec -it` sessions for the web terminal; admin only, never a host shell). `adapters/docker.rs` is legacy container CRUD and is not a product surface.
  - `panel-api`: `services/deploy_queue.rs`, `services/database_services.rs` (credential generation and sealing), `services/env_layers.rs` (sealing, merging, key-only views), `services/github_app.rs`, `services/registries.rs`, `services/webhook.rs` (signatures, watch paths), `services/notifications.rs`, `services/secret_box.rs`, `services/scheduled_jobs.rs` (run collector), `routes/compose_projects.rs` (including the SSE `logs/stream` and `/:id/variables`), `routes/database_services.rs`, `routes/github_apps.rs`, `routes/projects.rs` (projects, environments, and their variables), `routes/registries.rs`, `routes/backups.rs`, `services/backups.rs`, `db/backups.rs`, `routes/backup_schedules.rs`, `services/backup_schedules.rs` (scheduler), `db/backup_schedules.rs`, `routes/webhooks.rs` (public, signature-authenticated), `routes/notifications.rs`, `db/compose_projects.rs`, `db/database_services.rs`, `db/github_apps.rs`, `db/projects.rs`, `db/registries.rs`, `db/notifications.rs`, `routes/scheduled_jobs.rs` (`/:id/jobs`, merged into the Compose router), `db/scheduled_jobs.rs`, `services/metrics.rs` (collector, rollups, threshold alerts), `routes/metrics.rs`, `db/metrics.rs`.
  - `panel-core`: `merge_env_layers` and `describe_env_layers` in `types.rs` (pure layering rules), `schedule.rs` (job specs, cron → `OnCalendar=`, command validation), and `metrics.rs` (`/proc` and cgroup parsers, snapshot types, the `AlertTracker` state machine).
  - `panel-core`: `database_services.rs` (engine templates, credentials, exposure validation).
  - Frontend: `frontend/src/ComposeProjects.tsx`, `frontend/src/Databases.tsx`, `frontend/src/GitHubApps.tsx`, `frontend/src/Projects.tsx`, `frontend/src/Registries.tsx`, `frontend/src/Backups.tsx`, `frontend/src/Variables.tsx` (layered write-only editor), `frontend/src/Notifications.tsx`, `frontend/src/ScheduledJobs.tsx`, `frontend/src/Observability.tsx`, `frontend/src/Monitoring.tsx` (metrics charts and alert thresholds), `frontend/src/ui.tsx` (shared state/error/action helpers), and `frontend/src/api.ts`.
  - Migrations: `0002_compose_projects.sql`, `0003_deploy_queue_and_domains.sql`, `0004_compose_webhooks.sql`, `0005_webhook_watch_paths.sql`, `0006_notification_channels.sql`, `0007_compose_git_access.sql`, `0008_projects_environments.sql`, `0009_docker_registries.sql`, `0010_github_apps.sql`, `0011_database_services.sql`, `0012_s3_backups.sql`, `0013_scheduled_jobs.sql`, `0014_request_stats_docker_cleanup.sql`, `0015_metrics.sql`, `0016_deployment_rollbacks.sql`, `0017_rbac_api_keys_servers.sql`, and `0022_scheduled_backups.sql`.
  - D6: `panel-core` `rbac.rs` (permissions, scopes, built-in roles, `Authority`), `pki.rs` (CA, CSR signing, TLS configs), and `agent_client.rs` (Unix and mTLS transports); `panel-agent` `remote.rs` (TLS listener, `remote-init`); `panel-api` `auth/mod.rs` (principal and extractors), `auth/api_keys.rs`, `services/agent_pool.rs`, `services/placement.rs`, `routes/access.rs`, `routes/api_keys.rs`, `routes/servers.rs`, `routes/rbac_tests.rs`, `db/rbac.rs`, `db/api_keys.rs`, `db/servers.rs`; frontend `Servers.tsx`, `Access.tsx`, `ApiKeys.tsx`.
  - `panel-agent`: `adapters/s3.rs` (SigV4 S3 client, multipart streaming), `adapters/backup.rs` (database/volume backup and restore pipelines), `adapters/compose.rs` (including static sites), `adapters/scheduled_jobs.rs` (timers and the `run-scheduled-job` helper), `adapters/builders.rs`, `adapters/releases.rs` (rollback releases and image pins), `adapters/deploy_log.rs`, `adapters/docker_config.rs`, `adapters/db_exposure.rs` (database outside access), `adapters/git_auth.rs` (deploy keys, HTTPS tokens, per-deployment tokens, the `GIT_SSH`/`GIT_ASKPASS` helper mode), and `adapters/nginx.rs` (Compose and static vhosts, with redirect/basic-auth/prefix/custom-cert options), `adapters/vhost_secrets.rs` (0600 htpasswd and certificate files), and `adapters/terminal.rs` (PTY `docker exec -it` sessions for the web terminal; admin only, never a host shell). `adapters/docker.rs` is legacy container CRUD and is not a product surface.
  - `panel-api`: `services/deploy_queue.rs`, `services/database_services.rs` (credential generation and sealing), `services/env_layers.rs` (sealing, merging, key-only views), `services/github_app.rs`, `services/registries.rs`, `services/webhook.rs` (signatures, watch paths), `services/notifications.rs`, `services/secret_box.rs`, `services/scheduled_jobs.rs` (run collector), `routes/compose_projects.rs` (including the SSE `logs/stream` and `/:id/variables`), `routes/database_services.rs`, `routes/github_apps.rs`, `routes/projects.rs` (projects, environments, and their variables), `routes/registries.rs`, `routes/backups.rs`, `services/backups.rs`, `db/backups.rs`, `routes/webhooks.rs` (public, signature-authenticated), `routes/notifications.rs`, `db/compose_projects.rs`, `db/database_services.rs`, `db/github_apps.rs`, `db/projects.rs`, `db/registries.rs`, `db/notifications.rs`, `routes/scheduled_jobs.rs` (`/:id/jobs`, merged into the Compose router), `db/scheduled_jobs.rs`.
  - `panel-core`: `merge_env_layers` and `describe_env_layers` in `types.rs` (pure layering rules), and `schedule.rs` (job specs, cron → `OnCalendar=`, command validation).
  - `panel-core`: `database_services.rs` (engine templates, credentials, exposure validation).
  - Frontend: `frontend/src/ComposeProjects.tsx`, `frontend/src/Databases.tsx`, `frontend/src/GitHubApps.tsx`, `frontend/src/Projects.tsx`, `frontend/src/Registries.tsx`, `frontend/src/Backups.tsx`, `frontend/src/Variables.tsx` (layered write-only editor), `frontend/src/Notifications.tsx`, `frontend/src/ScheduledJobs.tsx`, `frontend/src/ui.tsx` (shared state/error/action helpers), and `frontend/src/api.ts`.
  - Migrations: `0002_compose_projects.sql`, `0003_deploy_queue_and_domains.sql`, `0004_compose_webhooks.sql`, `0005_webhook_watch_paths.sql`, `0006_notification_channels.sql`, `0007_compose_git_access.sql`, `0008_projects_environments.sql`, `0009_docker_registries.sql`, `0010_github_apps.sql`, `0011_database_services.sql`, `0012_s3_backups.sql`, `0013_scheduled_jobs.sql`, `0016_deployment_rollbacks.sql`, `0019_preview_deployments.sql`, `0022_scheduled_backups.sql`, `0023_shared_database_network.sql`, `0024_deploy_tokens_service_details.sql`, `0025_service_resources.sql`, and `0026_reseller_pools_billing.sql`.
- Database services (`ComposeSource::Database`: PostgreSQL, MySQL, MariaDB, MongoDB, Redis) are created only through `/api/database-services`, which allocates a loopback port (`25000–29999`) and generated credentials sealed in `database_services`. The agent renders them from the templates in `panel_core::database_services`: port on `127.0.0.1` only, named volume, credentials from its 0600 `db.env` (Redis: 0400 config as a Compose secret), and a password-free exec health check. Outside access is a host Nginx `stream` server plus UFW rules (`adapters/db_exposure.rs`); never publish a database on `0.0.0.0`, because Docker-published ports bypass UFW. Database services get no domains. Containers reach them through the environment's internal network `scontrol-env-<environment id>` (`panel_core::database_services::SharedNetwork`, `DeployComposeProjectParams::shared_network`): database services always join with their slug as alias, other services only when `compose_projects.join_shared_network` is on (`routes/shared_network.rs`), never previews or static sites. Docker registers every service name on each network it joins, so never attach services to a shared network automatically. The agent creates the network (`--internal`) and accepts only that exact name form; the override adds it as the external network `scontrol_shared`.
- Backups stream: dump tool stdout → in-process gzip → S3 multipart upload (and the reverse for restore), never a file on disk. Spawn dump/restore tools only through `exec::spawn_piped` with a literal program; pass passwords by environment or a 0600 file, never argv; redact S3 keys and DB passwords from every surfaced error. The panel runs backups as asynchronous tasks that finish a `backup_runs` row. Scheduled backups (`backup_schedules`) are run by the panel-api scheduler, never by an agent timer, because their S3 keys and database passwords stay sealed in panel-api; only managed database services (credentials from their sealed row at run time) and volumes can be scheduled, and the cron evaluator is `panel_core::schedule::CronSpec`. Backup SQL uses runtime `sqlx::query_as` (no offline metadata needed). Every backup series is namespaced by whose data it is (`BackupDatabaseParams::namespace`: `svc-<slug>`, else `[srv-<id>-]host-<host>-<port>`; volumes: `volume-<slug>-<volume>`), and retention deletes only exact series members (`is_backup_of_series`), never everything under a listing prefix. `mysqldump` runs with `--single-transaction --routines --events`.
- Rollbacks (`adapters/releases.rs`, `RollbackTarget` in `DeployComposeProjectParams`): a successful Compose deployment pins each running service image as `<slug>/<service>:deploy-<id>` (by image ID), keeps a 0600 release copy of the deployed Compose file, and reports a sanitized `DeploymentSnapshot` that panel-api stores in `compose_deployments.snapshot`. Snapshots never hold a value: environment/build-arg values, inline secret/config content, `x-` fields, and comments are removed and every known secret is masked, by the agent and again by the worker. A rollback is a queued deployment with `rollback_of`; it writes the current environment, never fetches, builds, pulls, or logs in to a registry, and the agent refuses a target that does not match its own release record. Static sites and database services are not rolled back. Keep `rollback_releases_retained` releases (default 5).
- Pull request previews (`panel_core::previews`, `services/previews.rs`, `routes/previews.rs`, `db/previews.rs`, migration `0019_preview_deployments.sql`, `frontend/src/Previews.tsx`) arrive on the project's push webhook (`pull_request` / `Merge Request Hook`, same authentication). A preview is a Compose project `<slug>-pr-<n>` on the PR head branch with one domain `<slug>-pr-<n>.<base domain>`; it deploys through the normal queue with the parent's service variables, `DeployComposeProjectParams::resource_limits` (memory, CPU, PIDs on every service via the override) and `ephemeral` (volumes removed with the project). Never preview requests from forks, validate the number, head branch and SHA before use, take the per-project advisory lock for transitions, and keep teardown out of HTTP handlers (mark `closing`, tear down in the background; the sweeper retries and expires by TTL). PR comments carry the URL and status only, never an error text; the comment token is sealed and write-only.
- Live container logs use the streamed agent RPC `follow_compose_logs` (see `panel_core::agent_protocol::StreamFrame`). Mask secrets before filtering, and stop the follower when the client goes away.
- Secrets panel-api must store (notification credentials, layered environment variables, registry credentials, GitHub App private keys, and database service passwords; S3 later) are sealed with `SecretBox` under `PANEL_SECRET_KEY`, are write-only in the API, and are stripped from stored delivery errors.
- GitHub App installation tokens (`services/github_app.rs`) are minted by the queue worker when a job starts, scoped to the project's repository with `contents: read`, and sent only in that job's `DeployComposeProjectParams::git_credentials`. The agent keeps them in a 0600 file for the askpass helper, masks them, and deletes the file when the deployment ends. Never put them in a queue row, project row, audit entry, or log.
- Private Git credentials stay on the agent. Deploy keys are generated there (only the public key leaves the host), and HTTPS tokens are write-only, sent through `write_git_credentials`, and stored 0600. Git gets them through the agent binary acting as `GIT_SSH` or `GIT_ASKPASS` (`SCONTROL_GIT_HELPER`). Never use `GIT_SSH_COMMAND` or a credential helper string, because Git runs those through `sh -c`.
- Push webhooks must be authenticated by a body HMAC or by GitLab's token, never by a URL secret alone. The webhook secret is derived (server key + project ID + nonce) and never stored.
- Cancellation and timeouts stop a step's own process group (`exec::run_streamed`). Never use a host-wide `pkill`. One-shot commands are bounded too: `exec::run`/`run_allow_nonzero` stop their process group after `DEFAULT_EXEC_TIMEOUT` (10 min); pass a tighter limit with `run_allow_nonzero_within` for reads that should be quick (container logs: 30 s).
- A log `search` filters after redaction, and with a search `tail` counts matching lines (scan history `--until T`, then follow `--since T`), so an older match is never cut off by the tail.
- Scheduled jobs (`panel_core::schedule`, agent `adapters/scheduled_jobs.rs`) are systemd timers whose service runs the agent binary in helper mode (`run-scheduled-job <slug> <id>`); the job's argv lives in a 0600 `job.json`, never in a unit file. Commands are exec-form argv run with `docker compose exec -T` in a running service container; `sh -c`-style command strings are refused in panel-api and again in the agent. Only validated values (UUIDs, slugs, checked paths, calendar expressions and zones) are written into units. Runs carry `SCONTROL_JOB`/`SCONTROL_JOB_RUN` markers so the agent can stop exactly their container processes. Run records live next to their masked, 5 MiB-capped logs on the agent and are collected into `job_runs` by `services/scheduled_jobs.rs`, which sends `job_failed` once per failed run.
- Request statistics come from the Nginx `scontrol_json` access log (`install/nginx-scontrol-log.conf`; keep it free of headers, query strings, user agents and referers, and keep `escape=json`). `panel-agent` `adapters/observability.rs` reads it statelessly from the offset and inode panel-api passes, and `panel_core::observability` parses and aggregates per host and minute. panel-api (`services/observability.rs`) stores buckets and the cursor in one transaction. Docker cleanup (`adapters/observability.rs::prune_docker`) runs fixed argv only: `docker image prune -f` (dangling), then `docker image rm` per reference of tagged images older than the cutoff that no container (running or stopped) uses and that carry no rollback pin (`<slug>/<service>:deploy-<id>`; selection is `panel_core::observability::removable_images`), then `docker builder prune -a -f`, with `--filter until=<n>h`, `n` range-checked; no free-form arguments, never `image prune -a` (it deletes release pins). A cleanup never overlaps a deployment on its server: `db::observability::start_run` refuses (409) while one is queued or running there, and the claim query skips a server whose cleanup is running; both hold `lock_deploy_claims`. The run is owned by a spawned task bounded by `CLEANUP_TIMEOUT`, so a dropped request or the scheduler's per-server timeout never leaves a row `running`; a row older than `CLEANUP_STALE_SECS` stops blocking deployments and is failed by the next start.
- Metrics (`panel_core::metrics`, agent `adapters/metrics.rs`, `services/metrics.rs`) are read from `/proc` and cgroup v2 files in-process; never spawn `docker stats`, `top`, `free`, or similar to sample. Read files with `std::fs` calls whose descriptors close on return. panel-api stores 30 s buckets (24 h), 5 min (7 d), and 1 h (30 d) and sends `metric_alert`/`metric_resolved` only on edge transitions (consecutive samples plus hysteresis), with state in `metric_alert_state`. Metrics SQL uses runtime `sqlx::query*` like backups.
- Notification events (`services/notifications.rs::EVENTS`): `deploy_succeeded`/`deploy_failed`/`deploy_cancelled`, `job_failed`, `metric_alert`/`metric_resolved`, `backup_succeeded`/`backup_failed` (every finished backup or restore run, sent by the run task in `routes/backups.rs` after `finish_run`), and `docker_cleanup_finished` (manual and scheduled, from the cleanup task in `services/observability.rs`). Build a notification from the stored, already-redacted row; never put credentials, environment values, or command output in it. A new event needs a label in `frontend/src/Notifications.tsx`.
- Remote agents (D6). A service runs on the server in `compose_projects.server_id` (nil UUID = this host). Reach its agent with `state.agents.for_server_id(&state.db, project.server_id)` (`services/agent_pool.rs`), never `state.agent`; deploy workers resolve it per job. Scheduled jobs, volume and database backups, database services, metrics, request statistics, and Docker cleanup all run per server; background collectors ask every server at once with a per-server timeout, so one unreachable server delays no other. A new feature that cannot work on a remote server must refuse its services with 409, never fall back to the local agent. Remote transports: mutual TLS 1.3 (`panel_core::pki`, agent `remote.rs`) or an SSH-forwarded socket under `/run/scontrol/remote/`. Agent keys are made on the agent host (`panel-agent remote-init`, 0600) and never sent to the panel; the panel signs CSRs with its own SAN/EKU/validity, pins the leaf fingerprint, and keeps one EKU per certificate (`serverAuth` for agents, `clientAuth` for the panel). Placement: without `server_id` a new service of an unmanaged account stays on this host unless it is draining or full; `auto_place: true` (or a `pool_id`) picks the online, non-draining server with the most free reserved capacity (`services/placement.rs`, `services/allocation.rs`), so adding a server never moves existing clients' services. A managed account is placed only on servers of its pools. `AgentClient` keeps up to 4 idle mTLS connections per server for 60 s (the agent closes idle remote connections after 5 min) and re-sends a request on a reused connection only if it is read-only (`is_read_only`), never a change. Health checks are bounded (`HEALTH_TIMEOUT`) and concurrent. Agent-only hosts are installed with `SCONTROL_ROLE=agent` (UFW allows only the panel's address); SSH-forwarded servers use `systemd/scontrol-agent-tunnel@.service`.
- RBAC (D6). Authorize in extractors (`auth/mod.rs`): `ServiceAccess<perm::X>` for `/api/compose-projects/:id/...`, `ProjectAccess<perm::X>` for `/api/projects/:id[/environments/:environment_id]`, `Require<perm::X>` for global permissions, `AdminUser` for server-wide settings (`system:admin`, session only), `SessionUser` for anything a key must not reach. Checks fail closed; add a permission to `panel_core::rbac::Permission` (and the built-in roles) rather than reusing a broader one. Audit with `principal.actor_kind()` so API-key actions are distinguishable. Nobody may grant a permission they do not hold at that scope. A request that does two things needs both permissions, checked before anything changes: deploying with an `environment` also needs `variables:update`; adding/removing a domain with redeploy, rotating a webhook secret, creating with `deploy: true`, and creating or editing a scheduled job also need `services:deploy`. MCP tools check the same permissions through `McpIdentity::authority`; API keys reach only the Compose and environment tools.
- API keys (D6): `sck_<prefix>_<secret>`, stored as the prefix plus an Argon2id hash; the token is returned once. A key's grants are checked together with its owner's current grants; keys cannot hold `access:manage` or `system:admin` and cannot manage keys, roles, or bindings.
- Removing a service keeps its named volumes unless the request carries `?volumes=true` (`RemoveComposeProjectParams::remove_volumes`); then only volumes the project owns are deleted, anonymous ones included. Never pass `--volumes` to `compose down`.
- Templates (`panel-core/templates/*.yml`) must pass the Compose policy as shipped, publish no port, give every `input` variable a default, and make every dependency `condition: service_healthy` with a health check on the dependency; unit tests in `adapters/compose.rs` and `templates.rs` enforce this. A new template also needs a proof in `CHECKS` of `panel/e2e/real-docker/smoke.mjs`, which installs the catalogue on a real Docker daemon and requires every health check to pass; run it before shipping a template or bumping an image.
- Deploy tokens (CapRover "app tokens", `auth/deploy_tokens.rs`, `db/deploy_tokens.rs`, `routes/deploy_tokens.rs`, migration `0024_deploy_tokens_service_details.sql`, frontend `DeployTokens` in `ComposeProjects.tsx`): `scd_<prefix>_<secret>`, stored as the prefix plus an Argon2id hash, returned once, one service each. `POST /api/deploy-tokens/deploy` (header `Authorization: Bearer scd_…`, no session, no `Principal`) queues a deployment with `trigger = 'token'` and answers `202`. Every token failure is `401`, the token is checked before the body is parsed, a deploy token is never accepted as an API key (and the reverse), and neither the token nor its hash may reach a log, audit entry, queue row, or response. The body is empty or `{image?, service_id?}` and anything else is refused; `image` only for image applications, and only a new tag or digest of the service's own image (same registry and repository, enforced by `ComposeSource::with_image_override` in the route and again in the worker, because choosing what a service runs is `services:create`, not `services:deploy`), kept in `compose_deployments.image_override`. Create/list/revoke are `ServiceAccess<perm::ServicesDeploy>` under `/api/compose-projects/:id/deploy-tokens` with audit; creating needs a session. Services also carry `description`, `tags` (`PATCH /api/compose-projects/:id`, `services:update`) and `template_id`.
- Environment operations (Jelastic `StartEnv`/`StopEnv`/`RestartNodes`/`GetEnvInfo`/`CloneEnv`, `services/environments.rs`, `routes/environments.rs` merged into the projects router, tests in `routes/environments_tests.rs`): `POST /api/projects/:id/environments/:environment_id/{start,stop,restart}` (`ProjectAccess<ServicesDeploy>`), `GET …/summary` (`ServicesRead`), `POST …/clone`. Lifecycle fans out over the environment's services (previews and deleting ones excluded), each through `for_server_id`, and reports per service; never stop at the first error or fall back to the local agent. Agent RPC `start_compose_project` is `docker compose start`. A clone opens each variable layer and seals it again under the new scope (never copy ciphertext), copies no domains, keys, tokens, webhook secrets or data, gives database copies new credentials and port, keeps each copy on its original's server (409 if it cannot take it), and checks every permission at the project before changing anything.
- Vertical scaling (`routes/service_resources.rs`, `panel_core::resources`, migration `0025_service_resources.sql`): `PUT /api/compose-projects/:id/resources` sets `compose_projects.memory_mb`/`cpu_millis`, sent by the queue worker as `DeployComposeProjectParams::resource_limits` (the preview override: memory without swap and CPU on each container; the PID cap only for `ephemeral` previews). Memory is a multiple of `RESOURCE_UNIT_MB` (128); never introduce a second unit constant (a test compares it with migration 0025 and `frontend/src/api.ts`).
- OpenAPI (`routes/openapi.rs`, `GET /api/openapi.json`): add `#[utoipa::path]` (with a unique `operation_id`) to a handler and list it in `ApiDoc` when the endpoint is part of the public API; request/response structs derive `utoipa::ToSchema`, and a `panel_core` type is referenced through a `*Doc` marker whose schema comes from schemars. The frontend API page is `frontend/src/ApiDocs.tsx`.
- Reseller model (GENE-267; migration `0026_reseller_pools_billing.sql`, `panel_core::billing`, `db/accounts.rs`, `db/pools.rs`, `db/plans.rs`, `db/billing.rs`, `services/allocation.rs`, `services/billing.rs`, `routes/customers.rs`, `routes/plans.rs`, `routes/pools.rs`, `routes/billing.rs`, tests in `routes/reseller_tests.rs`; frontend `Customers.tsx`, `Billing.tsx`, `Pools.tsx`, `Placement.tsx`). Accounts are `admin → reseller → customer`; a *managed* account is a reseller, a reseller's customer, or a plan holder (`Account::is_managed`), and everything else behaves as before. Rules:
  - Tenant isolation is in `auth::user_grants` (`rbac::confine_to_tenant`), for REST, API keys and MCP at once. Authorize through the extractors and `Authority`; never by `is_admin`, `owner_user_id`, or a tenant filter written in a route. Lists of accounts, plans and usage take a `db::accounts::Realm` from `Principal::realm()`, and an object outside it answers as if it did not exist. A new global-only permission is closed to tenants unless added to `Permission::is_tenant_safe`, which is right only when every endpoint behind it filters by realm.
  - Quota, pool access, server capacity, suspension and the credit limit are enforced by the triggers of migration 0026 on `compose_projects` and `projects`, under advisory locks, and answered as `409` (`error::allocation_refusal`, SQLSTATE `SC4xx`). Do not re-implement them in a handler. Create a service with its final server and reservation in one insert (`db::compose_projects::create_allocated` or `create_in` with an `Allocation` from `services::allocation::plan`); never insert on the local server and move the row.
  - One unit is `RESOURCE_UNIT_MB` plus `billing_settings.cpu_millis_per_unit`. A managed service always has a limit and never chooses its CPU; its limits are the whole service's (`DeployComposeProjectParams::limits_shared`: the agent splits them among the containers and refuses `scale`/`replicas`).
  - Money is integers: `*_micros` (millionths of a currency unit, per unit-hour prices and hourly charges) and `*_minor` (fees, credits, totals). Add up micros and round once (`panel_core::billing`); never use a float, never round per line. Usage is reserved units times the time a service exists, stopped or not, from `service_allocations` (kept by a trigger). The collector is idempotent per `(service_id, hour)`; recorded hours are never rewritten.
  - Audit every change of a price, plan, quota, credit, pool or capacity with the old and new values. Host-level surfaces (`HostUser`) and the platform's registries and GitHub Apps stay closed to managed accounts.
- Dokploy and CapRover are conceptual guidance only. Do not copy their code, and do not treat either as a license source. The research basis and parity roadmap are in `PLAN.md`.

## Work Tracking

- `TASK.md` is the live implementation checklist. Update it in the same change set whenever work is completed, reprioritized, or newly discovered.
- The architecture plan is `.kilo/plans/1789208962783-rust-server-panel-plan.md`. Read it together with `TASK.md`.
- `PLAN.md` is the Dokploy-parity roadmap: research basis, parity matrix, performance budgets, and phases D0–D6. Update its status column when a parity item lands.
- `MEMORY.md` records durable decisions and their reasons. Update it when a decision changes.

## Common Commands

The Cargo workspace is in `panel/`. SQLx checks queries at compile time, so a build needs either a live `DATABASE_URL` or `SQLX_OFFLINE=true`. Offline metadata is committed in `panel/.sqlx`.

```bash
cd panel

# Build without a database (uses committed offline metadata)
SQLX_OFFLINE=true cargo build --release --workspace

# Build with compile-time SQL checks against a live database
DATABASE_URL=postgres://user:pass@localhost/scontrol cargo build --workspace

# Test (database-backed tests read DATABASE_URL)
cargo test --workspace

# Lint
SQLX_OFFLINE=true cargo clippy --workspace --all-targets -- -D warnings

# Check optional agent code (not compiled by default)
cargo check -p panel-agent --features docker,builders,mail,antivirus

# Regenerate offline SQLx metadata after changing any SQL query
cargo sqlx prepare --workspace

# Run the API (development)
cargo run --bin panel-api

# Run the agent (requires root)
sudo cargo run --bin panel-agent

# Frontend
cd frontend && npm install && npm run build

# Browser end-to-end tests (after building panel-api and the frontend)
cargo build -p panel-core --features test-utils --bin scontrol-mock-agent
cd e2e && npm install && npm test
```

Before you report work as done, run the build, lint, and test commands that apply, and say which ones you could not run.

## Testing

- Unit tests for every adapter, using `MockAdapter`, including rollback paths.
- Integration tests for the full site provisioning flow.
- Compose validation tests, including rejection of privileged mode and host bind mounts.
- MCP tool-call validation tests.
- Browser end-to-end tests live in `panel/e2e` (Playwright; see its `README.md`). The primary navigation is a sidebar (`navigation` named "Primary content"); `tests/helpers.ts` `openTab` opens it on narrow viewports, and `tests/layout.spec.ts` fails any screen that scrolls sideways. They run the real frontend and panel-api against a throwaway PostgreSQL and `scontrol-mock-agent`, so they need no root, Nginx, or Docker. A change to a screen or to the API it calls updates the matching spec. When a screen needs the host to answer, extend `scontrol-mock-agent`, not `MockAdapter`'s defaults.
- Pending: E2E test of the installer on a clean Ubuntu 24.04 VM (tracked in `TASK.md`).

## Frontend

- React 19 + Vite + TypeScript. Styling is plain CSS in `panel/frontend/src/styles.css`. Tailwind is not installed.
- New screens need loading, error, and optional-capability states (for example, Docker not installed).
- Write a `-` inside an input `pattern` character class as `\-`. Browsers compile `pattern` with the regex `v` flag, where a bare `-` is a syntax error and the whole pattern is silently ignored.
- `useApi` keeps the last data when a reload fails; where an error means the data is gone (the session), check `error` first.

## Installation and Operations

- `install/install.sh` targets Ubuntu/Debian. It asks explicitly about Docker, Mail, and Antivirus, installs the GitHub CLI, and requires interactive `gh auth login` before automation is enabled.
- `systemd/`: `panel-api` runs as `scontrol`. `panel-agent` runs as root with group `scontrol`. `scontrol-git-sync.path` and `.service` watch managed config and run the auto-PR script as root.
- `install/auto-pr.sh` stages exactly one allow-listed file (`/etc/scontrol/agent.toml`) and rejects config that looks like it contains secrets. Keep both guards when you change what gets committed.
- `install/nginx-scontrol.conf` serves the frontend and proxies `/api/` and `/health/` to the API on `127.0.0.1:8080`.

## Module Structure

```
panel/
├── Cargo.toml              # workspace root (members: crates/*)
├── .sqlx/                  # committed offline SQLx metadata
├── crates/
│   ├── panel-core/         # shared types, errors, security, agent RPC, AdapterPort + MockAdapter
│   ├── panel-agent/        # root host operations; adapters/: nginx, tls, firewall, users, cron,
│   │                       #   php_fpm, systemd_app, database, exec, compose, scheduled_jobs,
│   │                       #   docker, mail, antivirus
│   ├── panel-api/          # Axum API: auth/, db/, routes/, services/, mcp/, migrations/
│   └── panel-cli/          # administration CLI
├── frontend/               # React 19 + Vite dashboard (package: scontrol-web)
└── e2e/                    # Playwright end-to-end tests and the stack launcher
```
