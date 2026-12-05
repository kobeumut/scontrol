import { useCallback, useEffect, useState } from 'react';

export type BuildTool = 'nixpacks' | 'railpack' | 'buildpacks';

export type Capability = { docker: boolean; mail: boolean; antivirus: boolean; version: string; build_tools?: BuildTool[] };
export type User = { id: string; username: string; email: string; is_admin: boolean; totp_enabled: boolean };
export type Site = { id: string; domain: string; status: string; ssl_enabled: boolean; runtime: { kind: string } };

export type ApplicationBuild =
  | { type: 'image'; image: string }
  | { type: 'dockerfile'; repository_url: string; branch: string; context_path: string; dockerfile_path: string; target?: string | null }
  | { type: 'builder'; builder: BuildTool; repository_url: string; branch: string; context_path: string };

export const BUILD_TOOL_LABELS: Record<BuildTool, string> = {
  nixpacks: 'Nixpacks', railpack: 'Railpack', buildpacks: 'Buildpacks',
};

/** Static files served by the host Nginx; `build` runs in a throwaway container. */
export type StaticSiteSpec = {
  repository_url: string; branch: string; publish_path: string; spa: boolean;
  build?: { image: string; commands: string[][] } | null;
};

export type RestartPolicy = 'no' | 'always' | 'unless-stopped' | 'on-failure';

export type ApplicationSpec = {
  build: ApplicationBuild;
  service_name: string;
  container_port?: number | null;
  restart: RestartPolicy;
  memory_limit_mb?: number | null;
  cpu_limit_millis?: number | null;
  health_check?: { command: string[]; interval_secs: number; timeout_secs: number; retries: number; start_period_secs: number } | null;
  volumes: { name: string; target: string }[];
};

export type ComposeSource =
  | { kind: 'git'; repository_url: string; branch: string; compose_path: string }
  | { kind: 'raw'; compose_yaml: string }
  | ({ kind: 'application' } & ApplicationSpec)
  | ({ kind: 'static' } & StaticSiteSpec)
  | ({ kind: 'database' } & DatabaseSpec);

export type DatabaseEngine = 'postgres' | 'mysql' | 'mariadb' | 'mongo' | 'redis';

export const DATABASE_ENGINE_LABELS: Record<DatabaseEngine, string> = {
  postgres: 'PostgreSQL', mysql: 'MySQL', mariadb: 'MariaDB', mongo: 'MongoDB', redis: 'Redis',
};

export type DatabaseSpec = {
  engine: DatabaseEngine;
  version: string;
  database_name: string;
  username: string;
  memory_limit_mb?: number | null;
  cpu_limit_millis?: number | null;
};

/** Repository and branch for sources that deploy from Git. */
export function gitCheckout(source: ComposeSource): { repository_url: string; branch: string } | null {
  if (source.kind === 'git' || source.kind === 'static') return source;
  if (source.kind === 'application' && source.build.type !== 'image') return source.build;
  return null;
}

export function sourceLabel(source: ComposeSource): string {
  if (source.kind === 'git') return `git · ${source.branch}`;
  if (source.kind === 'raw') return 'raw';
  if (source.kind === 'static') return `static · ${source.branch}`;
  if (source.kind === 'database') return `database · ${DATABASE_ENGINE_LABELS[source.engine]} ${source.version}`;
  if (source.build.type === 'builder') return `app · ${BUILD_TOOL_LABELS[source.build.builder]} · ${source.build.branch}`;
  return source.build.type === 'image' ? 'app · image' : `app · Dockerfile · ${source.build.branch}`;
}

/** What kind of thing a service is, in two or three words. */
export function kindLabel(source: ComposeSource): string {
  if (source.kind === 'git') return 'Compose · Git';
  if (source.kind === 'raw') return 'Compose · raw';
  if (source.kind === 'static') return 'Static site';
  if (source.kind === 'database') return 'Database';
  if (source.build.type === 'builder') return `App · ${BUILD_TOOL_LABELS[source.build.builder]}`;
  return source.build.type === 'image' ? 'App · image' : 'App · Dockerfile';
}

/** Where a service's code or image comes from, short enough for a table cell. */
export function sourceDetail(source: ComposeSource): string {
  if (source.kind === 'raw') return 'Compose file kept in the panel';
  if (source.kind === 'database') return `${DATABASE_ENGINE_LABELS[source.engine]} ${source.version}`;
  if (source.kind === 'application' && source.build.type === 'image') return source.build.image;
  const git = gitCheckout(source);
  return git ? `${git.repository_url.replace(/^https?:\/\//, '').replace(/\.git$/, '')} @ ${git.branch}` : '';
}

/** A managed database service as `/database-services` returns it. */
export type DatabaseExposure = { public_port: number; allow_from: string[] };
export type DatabaseService = { project: ComposeProject; spec: DatabaseSpec; loopback_port: number; exposure: DatabaseExposure | null };

export type DeploymentStatus = 'queued' | 'running' | 'succeeded' | 'failed' | 'stopped' | 'cancelled';

export type ComposeProject = {
  id: string; name: string; slug: string; status: DeploymentStatus; source: ComposeSource;
  /** What the service is for (at most 500 characters); empty when unset. */
  description: string;
  /** Grouping labels, `[a-z0-9-]{1,32}`, at most 10. */
  tags: string[];
  /** The catalogue template the service was installed from, if any. */
  template_id: string | null;
  /** Environment (of a project) the service inherits variables from. */
  environment_id: string;
  /** Server (agent) the service runs on; the nil UUID is this host. */
  server_id?: string;
  /** False for a service that predates layering: nothing is inherited until its variables are saved. */
  env_layered: boolean;
  /** Vertical scaling: limits on every container from the next deployment on; null = none set by the panel. */
  resource_limits?: ResourceLimits | null;
  created_at: string; updated_at: string;
};

/** Memory in MiB, CPU in thousandths of a core. */
export type ResourceLimits = { memory_mb: number; cpu_millis: number };

/** One resource unit; memory is chosen in whole units (mirrors `panel_core::resources::RESOURCE_UNIT_MB`). */
export const RESOURCE_UNIT_MB = 128;
export const MAX_SERVICE_MEMORY_MB = 65536;

export const formatMemory = (mb: number) => mb >= 1024 && mb % 1024 === 0 ? `${mb / 1024} GiB` : `${mb} MiB`;
export const formatCpu = (millis: number) => `${(millis / 1000).toLocaleString(undefined, { maximumFractionDigits: 3 })} CPU`;

export type LifecycleAction = 'start' | 'stop' | 'restart';

/** What an environment start/stop/restart did to each service. */
export type LifecycleReport = {
  action: LifecycleAction; environment_id: string; succeeded: number; skipped: number; failed: number;
  services: { service_id: string; name: string; slug: string; server_id: string; outcome: 'succeeded' | 'skipped' | 'failed'; message: string | null }[];
};

/** `GET /projects/:id/environments/:environment_id/summary`: one answer for the project page. */
export type EnvironmentSummary = {
  environment: Omit<Environment, 'service_count'>;
  services: {
    id: string; name: string; slug: string; kind: ComposeSource['kind']; status: DeploymentStatus;
    server_id: string; server_name: string | null; description: string; tags: string[];
    domains: { domain: string; service_name: string; https: boolean }[];
    last_deployment: { id: string; status: DeploymentStatus; trigger: string; commit_sha: string | null; queued_at: string; finished_at: string | null } | null;
    memory_mb: number | null; cpu_millis: number | null; limit_source: 'panel' | 'spec' | 'none';
  }[];
  totals: {
    services: number; running: number; stopped: number; failed: number; deploying: number; not_deployed: number; domains: number;
    memory_mb: number; memory_units: number; cpu_millis: number; unlimited: number;
  };
};

export type CloneResult = {
  environment: Omit<Environment, 'service_count'>;
  services: { source_id: string; id: string; name: string; slug: string; needs_git_credentials: boolean }[];
  deployments: Deployment[];
  deploy_failures: { service_id: string; message: string }[];
};

/** A CI token that can only queue a deployment of one service; the secret itself is shown once, at creation. */
export type DeployToken = {
  id: string; compose_project_id: string; name: string; prefix: string;
  expires_at: string | null; last_used_at: string | null; revoked_at: string | null; created_at: string;
};

/** An image reference without its tag and digest (`ghcr.io/org/app:1.0` → `ghcr.io/org/app`); mirrors the API. */
export function imageRepository(image: string): string {
  const name = image.split('@')[0];
  const colon = name.lastIndexOf(':');
  return colon >= 0 && !name.slice(colon).includes('/') ? name.slice(0, colon) : name;
}

/** Splits what was typed into tags: commas and spaces separate, case is folded. */
export const parseTags = (text: string): string[] =>
  [...new Set(text.split(/[,\s]+/).map((tag) => tag.trim().toLowerCase()).filter(Boolean))];

export type Environment = {
  id: string; project_id: string; name: string; slug: string; service_count: number;
  created_at: string; updated_at: string;
};

export type Project = {
  id: string; name: string; slug: string; owner_user_id: string; environments: Environment[];
  created_at: string; updated_at: string;
};

/** Least to most specific; a later layer overrides an earlier one. */
export type EnvLayer = 'project' | 'environment' | 'service';
export const ENV_LAYERS: EnvLayer[] = ['project', 'environment', 'service'];

/** Key names only: stored values are write-only and never returned. */
export type EnvKeyInfo = { key: string; source: EnvLayer; overrides: EnvLayer[] };
export type EnvLayerKeys = { layer: EnvLayer; keys: string[] };
export type LayerVariables = { layers: EnvLayerKeys[]; variables: EnvKeyInfo[]; layered?: boolean };
/** `value` omitted keeps the stored value of an existing key. */
export type VariableInput = { key: string; value?: string };

export type Deployment = {
  id: string; project_id: string; status: DeploymentStatus; trigger: string; commit_sha: string | null;
  queued_at: string; started_at: string | null; finished_at: string | null; error_message: string | null;
  /** For a rollback: the deployment whose release it started again. */
  rollback_of?: string | null;
  /** Succeeded, recorded a release, and the agent still keeps its images. */
  rollback_available?: boolean;
};

export type PinnedImage = { service: string; tag: string; image_id: string };
/** Non-secret record of a deployed release: key names, never values. */
export type DeploymentSnapshot = {
  compose_path: string; compose_sha256: string; compose_file: string; override_file: string | null;
  env_keys: string[]; images: PinnedImage[];
};

export type ServiceInfo = {
  name: string; container: string; image: string; state: string; status: string;
  health: string; exit_code: number; ports: string[];
};

export type VhostRedirect = { status: 301 | 302; target: string; preserve_path: boolean };
/** Non-secret vhost options; passwords and keys are write-only and never returned. */
export type VhostOptions = {
  redirect: VhostRedirect | null; path_prefix: string | null; basic_auth: boolean; custom_cert: boolean;
};
export type SecretChange<T> = { action: 'keep' } | { action: 'remove' } | { action: 'set'; value: T };

export type Domain = {
  id: string; domain: string; service_name: string; container_port: number; host_port: number; https: boolean;
  options?: VhostOptions;
};

export type TemplateInput = { name: string; label: string; default: string | null };
export type TemplateInfo = {
  id: string; name: string; description: string; category: string;
  suggested_domain: { service: string; port: number } | null;
  inputs: TemplateInput[]; generated: string[];
};

/** Non-secret Git access state; tokens are write-only and never returned. */
export type GitAccess = {
  transport: 'ssh' | 'https' | null; host: string | null;
  deploy_public_key: string | null; token_host: string | null;
  github_app: { id: string; name: string; app_id: number; installation_id: number } | null;
};

/** A registered GitHub App; its private key is write-only. */
export type GitHubApp = { id: string; name: string; app_id: number; created_at: string };

/** GitHub App tokens apply only to https://github.com/<owner>/<repo> remotes. */
export const isGitHubHttps = (url: string) => /^https:\/\/github\.com\/[^/\s]+\/[^/\s]+?(\.git)?\/?$/i.test(url.trim());

/** Mirrors the API's transport check closely enough to pick the right form. */
export const gitTransport = (url: string): 'ssh' | 'https' | null =>
  url.startsWith('https://') ? 'https' : url.startsWith('ssh://') || /^[^/@:\s]+@[^/:\s]+:/.test(url) ? 'ssh' : null;

export type LogChunk = { content: string; next_offset: number; eof: boolean; status: DeploymentStatus };

/** Cron (converted to systemd `OnCalendar=`) or a systemd calendar expression. */
export type JobSchedule = { kind: 'cron' | 'calendar'; expression: string };
export type JobRunStatus = 'running' | 'succeeded' | 'failed';

/** A command run by a systemd timer inside a service container; `command` is argv, never a shell string. */
export type ScheduledJob = {
  id: string; compose_project_id: string; name: string; service_name: string; command: string[];
  schedule: JobSchedule; timezone: string; on_calendar: string[]; timeout_secs: number; enabled: boolean;
  last_run_at: string | null; last_run_status: JobRunStatus | null; created_at: string; updated_at: string;
};

export type JobInput = Pick<ScheduledJob, 'name' | 'service_name' | 'command' | 'schedule' | 'timezone' | 'timeout_secs' | 'enabled'>;

export type JobRun = {
  id: string; job_id: string; trigger: 'schedule' | 'manual'; status: JobRunStatus;
  started_at: string; finished_at: string | null; exit_code: number | null; error_message: string | null;
  log_bytes: number; log_truncated: boolean;
};

export type JobLogChunk = { content: string; next_offset: number; eof: boolean; status: JobRunStatus };

/** The panel's own host; remote agents are added under Servers. */
export const LOCAL_SERVER_ID = '00000000-0000-0000-0000-000000000000';

export type ServerTransport = 'local' | 'mtls' | 'ssh_socket';
export type Server = {
  id: string; name: string; transport: ServerTransport; address: string;
  cert_fingerprint: string | null; cert_serial: string | null; cert_expires_at: string | null;
  /** A new certificate was signed; the old one is accepted until the agent presents the new one. */
  rotation_pending: boolean;
  draining: boolean; max_services: number | null;
  status: 'pending' | 'online' | 'offline'; docker: boolean; agent_version: string | null;
  last_seen_at: string | null; last_error: string | null; service_count: number; created_at: string;
};

export type Permission =
  | 'projects:read' | 'projects:create' | 'projects:update' | 'projects:delete'
  | 'services:read' | 'services:create' | 'services:update' | 'services:delete' | 'services:deploy'
  | 'services:terminal' | 'templates:install'
  | 'variables:read' | 'variables:update' | 'servers:read' | 'servers:manage'
  | 'access:manage' | 'system:admin';

export type PermissionInfo = { key: Permission; description: string; scopable: boolean; api_keys: boolean };

export type Scope =
  | { kind: 'global' }
  | { kind: 'project'; project_id: string }
  | { kind: 'environment'; project_id: string; environment_id: string };

export type Grant = { permission: Permission; scope: Scope };
export type Role = { id: string; name: string; description: string; builtin: boolean; permissions: Permission[] };
export type RoleBinding = {
  id: string; user_id: string; username: string; role_id: string; role_name: string;
  project_id: string | null; project_name: string | null;
  environment_id: string | null; environment_name: string | null; created_at: string;
};
/** The caller's grants; the server still checks every request. */
export type AccessMe = { user_id: string; username: string; superuser: boolean; api_key: boolean; grants: Grant[] };

export type ApiKey = {
  id: string; user_id: string; username: string; name: string; prefix: string; grants: Grant[];
  expires_at: string | null; last_used_at: string | null; revoked_at: string | null; created_at: string;
};

/** Whether `me` holds `permission` globally (UI hint only). */
export function holdsGlobally(me: AccessMe | undefined, permission: Permission): boolean {
  return !!me && (me.superuser || me.grants.some((g) => g.permission === permission && g.scope.kind === 'global'));
}

export class ApiError extends Error {
  constructor(message: string, readonly status: number) { super(message); }
}

/** JSON request against the panel API; 204 resolves to `undefined`. */
export async function api<T>(path: string, init: { method?: string; body?: unknown } = {}): Promise<T> {
  const response = await fetch(`/api${path}`, {
    method: init.method ?? 'GET',
    credentials: 'same-origin',
    headers: init.body === undefined ? undefined : { 'content-type': 'application/json' },
    body: init.body === undefined ? undefined : JSON.stringify(init.body),
  });
  if (!response.ok) {
    const body = await response.json().catch(() => ({}));
    throw new ApiError(body.error || `Request failed (${response.status})`, response.status);
  }
  if (response.status === 204) return undefined as T;
  return response.json() as Promise<T>;
}

export type ApiState<T> = { loading: boolean; data?: T; error?: string; reload: () => void };

/** Loads `path` (skipped when null) and reloads on demand or every `pollMs`. */
export function useApi<T>(path: string | null, pollMs?: number): ApiState<T> {
  const [state, setState] = useState<Omit<ApiState<T>, 'reload'>>({ loading: path !== null });
  const [tick, setTick] = useState(0);
  const reload = useCallback(() => setTick((t) => t + 1), []);

  useEffect(() => {
    if (path === null) return;
    let active = true;
    api<T>(path)
      .then((data) => active && setState({ loading: false, data }))
      .catch((error: Error) => active && setState((s) => ({ ...s, loading: false, error: error.message })));
    return () => { active = false; };
  }, [path, tick]);

  useEffect(() => {
    if (!pollMs || path === null) return;
    const timer = window.setInterval(reload, pollMs);
    return () => window.clearInterval(timer);
  }, [pollMs, path, reload]);

  return { ...state, reload };
}

export const isActive = (status: DeploymentStatus) => status === 'queued' || status === 'running';

export function formatTime(value: string | null): string {
  return value ? new Date(value).toLocaleString() : '—';
}

/** "3 min ago" for a timestamp; the exact time belongs in a `title`. */
export function timeAgo(value: string | null): string {
  if (!value) return '—';
  const seconds = Math.max(0, Math.round((Date.now() - new Date(value).getTime()) / 1000));
  if (seconds < 60) return 'just now';
  if (seconds < 3600) return `${Math.floor(seconds / 60)} min ago`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)} h ago`;
  return `${Math.floor(seconds / 86400)} d ago`;
}

export function duration(start: string | null, end: string | null): string {
  if (!start) return '—';
  const seconds = Math.max(0, Math.round(((end ? new Date(end) : new Date()).getTime() - new Date(start).getTime()) / 1000));
  return seconds < 60 ? `${seconds}s` : `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
}
