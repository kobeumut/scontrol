import { FormEvent, RefObject, useEffect, useRef, useState } from 'react';
import { RegistrySelect } from './Registries';
import { EMPTY_PLACEMENT, PlacementFields, placementFields, usePlacement } from './Placement';
import {
  AccessMe, api, ApplicationBuild, ApplicationSpec, BUILD_TOOL_LABELS, BuildTool, ComposeProject, ComposeSource,
  DATABASE_ENGINE_LABELS,
  DeployToken, Deployment, DeploymentSnapshot, Domain, duration, formatTime, GitAccess, gitCheckout, GitHubApp, gitTransport, imageRepository, isActive, isGitHubHttps,
  formatCpu, formatMemory, formatMicros, HOURS_PER_MONTH, kindLabel, LOCAL_SERVER_ID, LogChunk, MAX_SERVICE_MEMORY_MB, parseTags, Project, RESOURCE_UNIT_MB, Server,
  RestartPolicy, ServiceInfo, sourceLabel, StaticSiteSpec, timeAgo, useApi,
} from './api';
import { ScheduledJobs } from './ScheduledJobs';
import { DomainOptions } from './DomainOptions';
import { Terminal } from './Terminal';
import { Previews } from './Previews';
import { ErrorLine, StateView, Tags, useAction } from './ui';
import { LayeredVariables } from './Variables';

type EnvRow = { key: string; value: string };

/**
 * Write-only environment editor: values are typed in but never loaded back,
 * because the panel does not return stored secrets.
 */
function EnvEditor({ rows, onChange }: { rows: EnvRow[]; onChange: (rows: EnvRow[]) => void }) {
  const update = (index: number, patch: Partial<EnvRow>) =>
    onChange(rows.map((row, i) => (i === index ? { ...row, ...patch } : row)));
  return <div className="env-editor">
    {rows.map((row, index) => <div className="env-row" key={index}>
      <input aria-label="Variable name" placeholder="NAME" className="mono" value={row.key}
        onChange={(e) => update(index, { key: e.target.value })} />
      <input aria-label="Variable value" placeholder="value" type="password" autoComplete="off" value={row.value}
        onChange={(e) => update(index, { value: e.target.value })} />
      <button type="button" className="link" onClick={() => onChange(rows.filter((_, i) => i !== index))}>remove</button>
    </div>)}
    <button type="button" className="link" onClick={() => onChange([...rows, { key: '', value: '' }])}>+ add variable</button>
  </div>;
}

const toPairs = (rows: EnvRow[]) => rows.filter((r) => r.key.trim()).map((r) => [r.key.trim(), r.value]);

/**
 * Services: every deployable unit (Compose project, application, static site,
 * database) across all projects. `buildTools` are the builders the agent
 * reports as installed; `undefined` while unknown.
 */
export function ComposeProjects({ buildTools, initialOpenId, initialEnvironmentId, onOpenProject, me }: {
  buildTools?: BuildTool[];
  /** Service to show first, e.g. one picked on a project's page. */
  initialOpenId?: string;
  /** Opens the "new service" form aimed at this environment. */
  initialEnvironmentId?: string;
  onOpenProject?: (projectId: string) => void;
  /** The signed-in account; under the reseller model the platform's registries and GitHub Apps are not offered. */
  me?: AccessMe;
}) {
  const [openId, setOpenId] = useState<string | null>(initialOpenId ?? null);
  const managed = me?.managed === true;
  if (openId) return <ProjectDetail key={openId} id={openId} managed={managed} onBack={() => setOpenId(null)} onOpen={setOpenId} onOpenProject={onOpenProject} />;
  return <ProjectList onOpen={setOpenId} buildTools={buildTools} initialEnvironmentId={initialEnvironmentId} managed={managed} />;
}

/** `Project / environment` label of every environment, by environment id. */
function environmentLabels(projects?: Project[]): Map<string, string> {
  const labels = new Map<string, string>();
  for (const p of projects ?? []) for (const e of p.environments) labels.set(e.id, `${p.name} / ${e.name}`);
  return labels;
}

function ProjectList({ onOpen, buildTools, initialEnvironmentId, managed }: {
  onOpen: (id: string) => void; buildTools?: BuildTool[]; initialEnvironmentId?: string; managed: boolean;
}) {
  const projects = useApi<ComposeProject[]>('/compose-projects', 5000);
  const groups = useApi<Project[]>('/projects');
  const labels = environmentLabels(groups.data);
  const [creating, setCreating] = useState(initialEnvironmentId !== undefined);
  const [filter, setFilter] = useState('');
  const [tag, setTag] = useState('');
  const allTags = [...new Set(projects.data?.flatMap((p) => p.tags) ?? [])].sort();
  const shown = projects.data?.filter((p) => (!filter || (groups.data?.find((g) => g.id === filter)?.environments.some((e) => e.id === p.environment_id) ?? false))
    && (!tag || p.tags.includes(tag)));

  return <section className="panel">
    <div className="panel-title">
      <h2>Services</h2>
      <button className="action" onClick={() => setCreating((c) => !c)}>{creating ? 'Close' : 'New service'}</button>
    </div>
    <p className="hint">Everything the panel deploys, across all projects: Compose projects (Git or raw), single-service applications (image, Dockerfile, or an automatic builder), static sites served by Nginx, and databases. Each one lives in an environment of a project.</p>
    {creating && <CreateProjectForm projects={groups.data} buildTools={buildTools} initialEnvironmentId={initialEnvironmentId} managed={managed}
      onCreated={(id) => { setCreating(false); onOpen(id); }} />}
    {((groups.data?.length ?? 0) > 1 || allTags.length > 0) && <div className="toolbar">
      {(groups.data?.length ?? 0) > 1 && <label className="inline">Show<select aria-label="Filter by project" value={filter} onChange={(e) => setFilter(e.target.value)}>
        <option value="">all projects</option>
        {groups.data?.map((g) => <option key={g.id} value={g.id}>{g.name}</option>)}
      </select></label>}
      {allTags.length > 0 && <label className="inline">Tag<select aria-label="Filter by tag" value={tag} onChange={(e) => setTag(e.target.value)}>
        <option value="">all tags</option>
        {allTags.map((t) => <option key={t} value={t}>{t}</option>)}
      </select></label>}
    </div>}
    <StateView state={projects} />
    {shown && <table className="stack-narrow"><thead><tr><th>Service</th><th>Slug</th><th>Project / environment</th><th>Type</th><th>Status</th></tr></thead><tbody>
      {shown.length === 0
        ? <tr><td colSpan={5} className="empty">{projects.data?.length ? 'No services match the filter.' : 'No services yet. Create one with “New service”, or install an application from Templates.'}</td></tr>
        : shown.map((project) => <tr key={project.id} className="clickable" onClick={() => onOpen(project.id)}>
          <td data-label="Service"><button className="link strong" onClick={() => onOpen(project.id)}>{project.name}</button>
            {project.description && <div className="small muted row-note wrap-anywhere">{project.description.length > 120 ? `${project.description.slice(0, 120)}…` : project.description}</div>}
            <Tags tags={project.tags} /></td>
          <td data-label="Slug" className="mono">{project.slug}</td>
          <td data-label="Project / environment">{labels.get(project.environment_id) ?? '—'}</td>
          <td data-label="Type">{sourceLabel(project.source)}</td>
          <td data-label="Status"><span className={`badge ${project.status}`}>{project.status}</span></td>
        </tr>)}
    </tbody></table>}
  </section>;
}

const SAMPLE_COMPOSE = 'services:\n  web:\n    image: traefik/whoami:v1.10\n';

function CreateProjectForm({ projects, buildTools, initialEnvironmentId, managed, onCreated }: {
  projects?: Project[]; buildTools?: BuildTool[]; initialEnvironmentId?: string;
  /** The signed-in account cannot use the platform's registries and GitHub Apps (the server refuses them with 403). */
  managed: boolean;
  onCreated: (id: string) => void;
}) {
  const [name, setName] = useState('');
  // Empty: the owner's Default project, production environment.
  const [environmentId, setEnvironmentId] = useState(initialEnvironmentId ?? '');
  const [slug, setSlug] = useState('');
  const [kind, setKind] = useState<SourceChoice>('git');
  const [repo, setRepo] = useState('');
  const [branch, setBranch] = useState('main');
  const [composePath, setComposePath] = useState('docker-compose.yml');
  const [yaml, setYaml] = useState(SAMPLE_COMPOSE);
  const [image, setImage] = useState('');
  const [contextPath, setContextPath] = useState('.');
  const [dockerfilePath, setDockerfilePath] = useState('Dockerfile');
  const [builder, setBuilder] = useState<BuildTool>(buildTools?.[0] ?? 'nixpacks');
  const [site, setSite] = useState<StaticSettings>(DEFAULT_STATIC);
  const [githubApp, setGithubApp] = useState('');
  const [installationId, setInstallationId] = useState('');
  const [app, setApp] = useState<AppSettings>(DEFAULT_APP);
  const [env, setEnv] = useState<EnvRow[]>([]);
  const [tokenUser, setTokenUser] = useState('x-access-token');
  const [token, setToken] = useState('');
  const [registryId, setRegistryId] = useState('');
  const [place, setPlace] = useState(EMPTY_PLACEMENT);
  const [deployNow, setDeployNow] = useState<boolean>();
  const action = useAction();
  const fromGit = kind !== 'raw' && kind !== 'image';
  const transport = fromGit ? gitTransport(repo.trim()) : null;
  const canUseApp = fromGit && isGitHubHttps(repo) && !managed;
  const useApp = canUseApp && githubApp !== '';
  // A private SSH repository needs its deploy key registered first, and the
  // key exists only once the project does.
  const deploy = deployNow ?? transport !== 'ssh';

  const submit = (event: FormEvent) => {
    event.preventDefault();
    let source: ComposeSource;
    const git = { repository_url: repo.trim(), branch: branch.trim() };
    if (kind === 'git') source = { kind, ...git, compose_path: composePath.trim() };
    else if (kind === 'raw') source = { kind, compose_yaml: yaml };
    else if (kind === 'static') {
      const spec = toStaticSpec(site, git);
      if (typeof spec === 'string') { action.fail(spec); return; }
      source = { kind: 'static', ...spec };
    } else {
      const build: ApplicationBuild = kind === 'image'
        ? { type: 'image', image: image.trim() }
        : kind === 'builder'
          ? { type: 'builder', builder, ...git, context_path: contextPath.trim() || '.' }
          : { type: 'dockerfile', ...git, context_path: contextPath.trim() || '.', dockerfile_path: dockerfilePath.trim() || 'Dockerfile' };
      const spec = toApplicationSpec(app, build);
      if (typeof spec === 'string') { action.fail(spec); return; }
      source = { kind: 'application', ...spec };
    }
    let github_app: { github_app_id: string; installation_id: number } | undefined;
    if (useApp) {
      const id = Number(installationId);
      if (!Number.isInteger(id) || id < 1) { action.fail('Installation ID is the number at the end of the installation settings URL.'); return; }
      github_app = { github_app_id: githubApp, installation_id: id };
    }
    const git_credentials = transport === 'https' && token && !useApp ? { username: tokenUser.trim(), token } : undefined;
    action.run(async () => {
      const created = await api<{ project: ComposeProject }>('/compose-projects', {
        method: 'POST',
        body: {
          name: name.trim(), slug: slug.trim(), environment_id: environmentId || undefined, source,
          environment: toPairs(env), git_credentials, github_app, deploy, registry_id: registryId || undefined,
          ...(source.kind === 'static' ? {} : placementFields(place)),
        },
      });
      setToken('');
      onCreated(created.project.id);
    });
  };

  return <form className="card" onSubmit={submit}>
    <div className="grid2">
      <label>Name<input required maxLength={100} value={name} onChange={(e) => {
        setName(e.target.value);
        setSlug(e.target.value.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '').slice(0, 48));
      }} /></label>
      <label>Slug<input required className="mono" pattern="[a-z][a-z0-9\-]{2,47}" value={slug}
        onChange={(e) => setSlug(e.target.value)} /></label>
    </div>
    <label>Project / environment<select value={environmentId} onChange={(e) => setEnvironmentId(e.target.value)}>
      <option value="">Default / production</option>
      {(projects ?? []).flatMap((p) => p.environments.map((e) => <option key={e.id} value={e.id}>{p.name} / {e.name}</option>))}
    </select></label>
    <div className="segmented" role="radiogroup" aria-label="Source">
      {SOURCE_CHOICES.map(([k, label]) => <button type="button" key={k} role="radio" aria-checked={kind === k}
        className={kind === k ? 'selected' : ''} onClick={() => setKind(k)}>{label}</button>)}
    </div>
    {fromGit && <div className="grid3">
      <label>Repository URL<input required placeholder="https://github.com/org/app.git or git@github.com:org/app.git" value={repo} onChange={(e) => setRepo(e.target.value)} /></label>
      <label>Branch<input required value={branch} onChange={(e) => setBranch(e.target.value)} /></label>
      {kind === 'git' && <label>Compose path<input required className="mono" value={composePath} onChange={(e) => setComposePath(e.target.value)} /></label>}
      {kind === 'dockerfile' && <div className="grid2">
        <label>Build context<input required className="mono" value={contextPath} onChange={(e) => setContextPath(e.target.value)} /></label>
        <label>Dockerfile<input required className="mono" value={dockerfilePath} onChange={(e) => setDockerfilePath(e.target.value)} /></label>
      </div>}
      {kind === 'builder' && <div className="grid2">
        <label>Builder<select value={builder} onChange={(e) => setBuilder(e.target.value as BuildTool)}>
          {(Object.keys(BUILD_TOOL_LABELS) as BuildTool[]).map((tool) => <option key={tool} value={tool}>
            {BUILD_TOOL_LABELS[tool]}{buildTools && !buildTools.includes(tool) ? ' (not installed)' : ''}</option>)}
        </select></label>
        <label>App directory<input required className="mono" value={contextPath} onChange={(e) => setContextPath(e.target.value)} /></label>
      </div>}
      {kind === 'static' && <label>Publish directory<input required className="mono" value={site.publishPath}
        onChange={(e) => setSite({ ...site, publishPath: e.target.value })} /></label>}
    </div>}
    {kind === 'builder' && <p className="hint">{buildTools && !buildTools.includes(builder)
      ? <span className="error">{BUILD_TOOL_LABELS[builder]} is not installed on this server; re-run the installer and enable application builders.</span>
      : <>The builder detects the language and builds an image without a Dockerfile. Build-time variables are not passed (they would be visible in the process list); the environment reaches the running container.</>}</p>}
    {kind === 'static' && <StaticFields value={site} onChange={setSite} />}
    {kind === 'raw' && <label>Compose YAML<textarea required rows={8} className="mono" value={yaml} onChange={(e) => setYaml(e.target.value)} /></label>}
    {kind === 'image' && <label>Image<input required className="mono" placeholder="ghcr.io/org/app:1.0" value={image} onChange={(e) => setImage(e.target.value)} /></label>}
    {(kind === 'image' || kind === 'dockerfile' || kind === 'builder') && <ApplicationFields value={app} onChange={setApp} />}
    {canUseApp && <GitHubAppPicker app={githubApp} installation={installationId}
      onApp={setGithubApp} onInstallation={setInstallationId} />}
    {transport === 'https' && !useApp && <fieldset><legend>Private repository token (optional, write-only)</legend>
      <div className="grid2">
        <label>Username<input className="mono" value={tokenUser} onChange={(e) => setTokenUser(e.target.value)} /></label>
        <label>Token<input type="password" autoComplete="off" placeholder="leave empty for a public repository" value={token}
          onChange={(e) => setToken(e.target.value)} /></label>
      </div>
      <p className="hint">GitHub: <span className="mono">x-access-token</span> with a fine-grained token. GitLab: <span className="mono">oauth2</span>. Gitea/Forgejo: your login name.</p>
    </fieldset>}
    {transport === 'ssh' && <p className="hint">SSH remote: after creating, generate the project deploy key under Git access, add it to the repository as a read-only deploy key, then deploy.</p>}
    {!managed && <RegistrySelect value={registryId} onChange={setRegistryId} />}
    {kind !== 'static' && <PlacementFields value={place} onChange={setPlace} environmentId={environmentId || undefined} perContainer={kind === 'git' || kind === 'raw'} />}
    <fieldset><legend>Service variables (write-only)</legend>
      <p className="hint">Inherited from the project and environment; set here to override them for this service only.</p>
      <EnvEditor rows={env} onChange={setEnv} /></fieldset>
    <label className="check"><input type="checkbox" checked={deploy} onChange={(e) => setDeployNow(e.target.checked)} /> deploy right away</label>
    <ErrorLine error={action.error} />
    <button className="action" disabled={action.busy}>{action.busy ? 'Creating…' : deploy ? 'Create and deploy' : 'Create'}</button>
  </form>;
}

type SourceChoice = 'git' | 'raw' | 'image' | 'dockerfile' | 'builder' | 'static';

const SOURCE_CHOICES: [SourceChoice, string][] = [
  ['git', 'Compose from Git'], ['raw', 'Raw Compose'], ['image', 'App: image'], ['dockerfile', 'App: Dockerfile'],
  ['builder', 'App: Nixpacks / Railpack / Buildpacks'], ['static', 'Static site'],
];

/** Pick a registered GitHub App for a github.com HTTPS remote. */
function GitHubAppPicker({ app, installation, onApp, onInstallation }: {
  app: string; installation: string; onApp: (id: string) => void; onInstallation: (id: string) => void;
}) {
  const apps = useApi<GitHubApp[]>('/github-apps');
  return <fieldset><legend>GitHub App (optional)</legend>
    <StateView state={apps} />
    {apps.data && (apps.data.length === 0
      ? <p className="hint">No GitHub App registered. Add one under GitHub Apps to deploy private repositories with short-lived tokens.</p>
      : <div className="grid2">
        <label>App<select value={app} onChange={(e) => onApp(e.target.value)}>
          <option value="">none (public repository or a stored token)</option>
          {apps.data.map((a) => <option key={a.id} value={a.id}>{a.name} (App ID {a.app_id})</option>)}
        </select></label>
        {app && <label>Installation ID<input required inputMode="numeric" className="mono" placeholder="12345678" value={installation}
          onChange={(e) => onInstallation(e.target.value)} /></label>}
      </div>)}
    {app && <p className="hint">Each deployment mints a one-hour token limited to this repository with read-only contents access. The installation ID is the number in <span className="mono">github.com/settings/installations/&lt;id&gt;</span>.</p>}
  </fieldset>;
}

type StaticSettings = { publishPath: string; spa: boolean; buildImage: string; buildCommands: string };

const DEFAULT_STATIC: StaticSettings = { publishPath: 'dist', spa: false, buildImage: '', buildCommands: '' };

/** Builds the static-site spec from form fields, or returns a message to show. */
function toStaticSpec(site: StaticSettings, git: { repository_url: string; branch: string }): StaticSiteSpec | string {
  // One command per line, arguments split on whitespace; never a shell.
  const commands = site.buildCommands.split('\n').map((line) => line.trim().split(/\s+/).filter(Boolean)).filter((c) => c.length);
  const image = site.buildImage.trim();
  if (commands.length && !image) return 'A build needs a toolchain image, e.g. node:22-alpine.';
  if (image && !commands.length) return 'Add at least one build command, e.g. npm ci.';
  return {
    ...git,
    publish_path: site.publishPath.trim() || '.',
    spa: site.spa,
    build: image ? { image, commands } : null,
  };
}

function StaticFields({ value, onChange }: { value: StaticSettings; onChange: (v: StaticSettings) => void }) {
  return <fieldset><legend>Static site</legend>
    <div className="grid2">
      <label>Build image (optional)<input className="mono" placeholder="node:22-alpine" value={value.buildImage}
        onChange={(e) => onChange({ ...value, buildImage: e.target.value })} /></label>
      <label>Build commands (one per line, no shell)<textarea rows={3} className="mono" placeholder={'npm ci\nnpm run build'}
        value={value.buildCommands} onChange={(e) => onChange({ ...value, buildCommands: e.target.value })} /></label>
    </div>
    <label className="check"><input type="checkbox" checked={value.spa} onChange={(e) => onChange({ ...value, spa: e.target.checked })} /> single-page app (serve index.html for unknown paths)</label>
    <p className="hint">Leave the build empty to publish files committed to the repository. Commands run in a throwaway container with the checkout at <span className="mono">/workspace</span>; the environment is available to them. Only regular files are published (symlinks are skipped), and Nginx serves them with no container running.</p>
  </fieldset>;
}

type AppSettings = {
  serviceName: string; port: string; restart: RestartPolicy; memoryMb: string; cpus: string;
  healthCommand: string; volumes: string;
};

const DEFAULT_APP: AppSettings = {
  serviceName: 'app', port: '', restart: 'unless-stopped', memoryMb: '', cpus: '', healthCommand: '', volumes: '',
};

/** Builds the API spec from form fields, or returns a message to show. */
function toApplicationSpec(app: AppSettings, build: ApplicationBuild): ApplicationSpec | string {
  const optionalInt = (value: string) => (value.trim() === '' ? null : Number(value));
  const port = optionalInt(app.port);
  if (port !== null && !(Number.isInteger(port) && port >= 1 && port <= 65535)) return 'Container port must be 1–65535.';
  const memory = optionalInt(app.memoryMb);
  if (memory !== null && !(Number.isInteger(memory) && memory >= 6)) return 'Memory limit is a whole number of MiB, at least 6.';
  const cpus = app.cpus.trim() === '' ? null : Math.round(Number(app.cpus) * 1000);
  if (cpus !== null && !(Number.isFinite(cpus) && cpus >= 10)) return 'CPU limit must be at least 0.01.';
  // One argument per line: the command runs in exec form, never in a shell.
  const command = app.healthCommand.split('\n').map((arg) => arg.trim()).filter(Boolean);
  const volumes = [];
  for (const line of app.volumes.split('\n').map((l) => l.trim()).filter(Boolean)) {
    const at = line.indexOf(':');
    if (at < 1) return `Volume "${line}" must be name:/container/path.`;
    volumes.push({ name: line.slice(0, at), target: line.slice(at + 1) });
  }
  return {
    build,
    service_name: app.serviceName.trim() || 'app',
    container_port: port,
    restart: app.restart,
    memory_limit_mb: memory,
    cpu_limit_millis: cpus,
    health_check: command.length
      ? { command, interval_secs: 30, timeout_secs: 10, retries: 3, start_period_secs: 0 }
      : null,
    volumes,
  };
}

function ApplicationFields({ value, onChange }: { value: AppSettings; onChange: (v: AppSettings) => void }) {
  const set = (key: keyof AppSettings) => (e: { target: { value: string } }) => onChange({ ...value, [key]: e.target.value });
  return <fieldset><legend>Application</legend>
    <div className="grid3">
      <label>Service name<input className="mono" pattern="[a-zA-Z0-9][a-zA-Z0-9_.\-]{0,62}" value={value.serviceName} onChange={set('serviceName')} /></label>
      <label>Container port<input inputMode="numeric" placeholder="e.g. 3000" value={value.port} onChange={set('port')} /></label>
      <label>Restart<select value={value.restart} onChange={set('restart')}>
        {(['unless-stopped', 'always', 'on-failure', 'no'] as const).map((r) => <option key={r} value={r}>{r}</option>)}
      </select></label>
      <label>Memory limit (MiB)<input inputMode="numeric" placeholder="none" value={value.memoryMb} onChange={set('memoryMb')} /></label>
      <label>CPU limit (cores)<input inputMode="decimal" placeholder="none" value={value.cpus} onChange={set('cpus')} /></label>
    </div>
    <div className="grid2">
      <label>Health check command (one argument per line, no shell)<textarea rows={3} className="mono"
        placeholder={'wget\n-qO-\nhttp://127.0.0.1:3000/health'} value={value.healthCommand} onChange={set('healthCommand')} /></label>
      <label>Named volumes (name:/container/path per line)<textarea rows={3} className="mono"
        placeholder="uploads:/app/uploads" value={value.volumes} onChange={set('volumes')} /></label>
    </div>
    <p className="hint">The environment below reaches the container through the project's write-only env file. Bind a domain to the service name and container port after creating.</p>
  </fieldset>;
}

function SourceSummary({ source }: { source: ComposeSource }) {
  if (source.kind === 'git') {
    return <>Git <span className="mono">{source.repository_url}</span> · branch <span className="mono">{source.branch}</span> · <span className="mono">{source.compose_path}</span></>;
  }
  if (source.kind === 'raw') return <>Raw Compose YAML</>;
  if (source.kind === 'static') {
    return <>Static site from <span className="mono">{source.repository_url}</span> · branch <span className="mono">{source.branch}</span> · publishes <span className="mono">{source.publish_path}</span>
      {source.build ? <> · built in <span className="mono">{source.build.image}</span></> : null}{source.spa ? ' · SPA' : ''}</>;
  }
  if (source.kind === 'database') {
    return <>{DATABASE_ENGINE_LABELS[source.engine]} {source.version} database · manage credentials and outside access under Databases</>;
  }
  const limits = [
    source.container_port ? `port ${source.container_port}` : null,
    source.memory_limit_mb ? `${source.memory_limit_mb} MiB` : null,
    source.cpu_limit_millis ? `${source.cpu_limit_millis / 1000} CPU` : null,
    source.restart,
  ].filter(Boolean).join(' · ');
  const build = source.build;
  return <>Application <span className="mono">{source.service_name}</span> · {build.type === 'image'
    ? <>image <span className="mono">{build.image}</span></>
    : build.type === 'builder'
    ? <>{BUILD_TOOL_LABELS[build.builder]} build of <span className="mono">{build.context_path}</span> from <span className="mono">{build.repository_url}</span> · branch <span className="mono">{build.branch}</span></>
    : <>Dockerfile <span className="mono">{build.dockerfile_path}</span> in <span className="mono">{build.context_path}</span> from <span className="mono">{build.repository_url}</span> · branch <span className="mono">{build.branch}</span></>}
    {' · '}{limits}</>;
}

function ProjectDetail({ id, managed, onBack, onOpen, onOpenProject }: {
  id: string; managed: boolean; onBack: () => void; onOpen: (id: string) => void; onOpenProject?: (projectId: string) => void;
}) {
  const project = useApi<ComposeProject>(`/compose-projects/${id}`, 3000);
  const groups = useApi<Project[]>('/projects');
  // Needs `servers:read`; the name is left out without it.
  const servers = useApi<Server[]>('/servers');
  const sections = useRef<HTMLDivElement>(null);
  const deployments = useApi<Deployment[]>(`/compose-projects/${id}/deployments`, 3000);
  const [selected, setSelected] = useState<string | null>(null);
  const [pull, setPull] = useState(false);
  const [dropVolumes, setDropVolumes] = useState(false);
  const action = useAction();

  const latest = deployments.data?.[0];
  const isStatic = project.data?.source.kind === 'static';
  const shown = deployments.data?.find((d) => d.id === (selected ?? latest?.id));

  const deploy = () => action.run(async () => {
    const queued = await api<Deployment>(`/compose-projects/${id}/deploy`, { method: 'POST', body: { pull_images: pull } });
    setSelected(queued.id);
    deployments.reload(); project.reload();
  });
  const stop = () => action.run(async () => {
    await api(`/compose-projects/${id}/stop`, { method: 'POST' });
    project.reload();
  });
  const remove = () => {
    const volumes = dropVolumes
      ? 'Its data volumes are DELETED too; this cannot be undone.'
      : 'Named volumes are kept, so a service created later with this slug starts on the old data.';
    if (!project.data || window.prompt(`Type ${project.data.slug} to delete this service. ${volumes}`) !== project.data.slug) return;
    action.run(async () => { await api(`/compose-projects/${id}${dropVolumes ? '?volumes=true' : ''}`, { method: 'DELETE' }); onBack(); });
  };

  const owner = groups.data?.find((g) => g.environments.some((e) => e.id === project.data?.environment_id));
  const environment = owner?.environments.find((e) => e.id === project.data?.environment_id);
  const serverId = project.data?.server_id;
  const serverName = !serverId || serverId === LOCAL_SERVER_ID ? 'this host' : servers.data?.find((s) => s.id === serverId)?.name ?? 'remote server';

  return <section className="panel">
    <button className="link" onClick={onBack}>← All services</button>
    <StateView state={project} />
    {project.data && <>
      <div className="panel-title">
        <h2>{project.data.name} <span className="mono muted">{project.data.slug}</span></h2>
        <span className={`badge ${project.data.status}`}>{project.data.status}</span>
      </div>
      <dl className="facts">
        <div><dt>Project</dt><dd>{owner
          ? <>{onOpenProject ? <button className="link" onClick={() => onOpenProject(owner.id)}>{owner.name}</button> : owner.name} / {environment?.name}</>
          : '—'}</dd></div>
        <div><dt>Type</dt><dd>{kindLabel(project.data.source)}</dd></div>
        {project.data.template_id && <div><dt>Template</dt><dd className="mono">{project.data.template_id}</dd></div>}
        <div><dt>Server</dt><dd>{serverName}</dd></div>
        <div className="wide"><dt>Source</dt><dd><SourceSummary source={project.data.source} /></dd></div>
      </dl>
      <ServiceDetails project={project.data} onSaved={project.reload} />
      <div className="toolbar">
        <button className="action" disabled={action.busy} onClick={deploy}>Deploy</button>
        {!isStatic && <label className="check"><input type="checkbox" checked={pull} onChange={(e) => setPull(e.target.checked)} /> pull images</label>}
        <span className="spacer" />
        {!isStatic && <button className="ghost" disabled={action.busy || project.data.status === 'running'} onClick={stop}>Stop</button>}
        {!isStatic && <label className="check" title="Without this the named volumes stay on the host and a later service with the same slug reuses them."><input type="checkbox" checked={dropVolumes} onChange={(e) => setDropVolumes(e.target.checked)} /> also delete data volumes</label>}
        <button className="ghost danger" disabled={action.busy || project.data.status === 'running'} onClick={remove}>Delete</button>
      </div>
      <ErrorLine error={action.error} />

      <SectionNav container={sections} />
      <div className="sections" ref={sections}>
      <h3>Deployments</h3>
      <StateView state={deployments} />
      {deployments.data && <DeploymentTable projectId={id} deployments={deployments.data} selectedId={shown?.id}
        onSelect={setSelected} onChanged={deployments.reload} />}
      {shown && <DeploymentLog key={shown.id} projectId={id} deployment={shown} />}

      <Services projectId={id} refreshKey={latest?.status} />
      {!isStatic && <ContainerLogs projectId={id} refreshKey={latest?.status} />}
      <Domains projectId={id} isStatic={isStatic} onDeploy={(d) => { setSelected(d.id); deployments.reload(); }} />
      {!isStatic && <Resources project={project.data}
        onSaved={(d) => { project.reload(); if (d) { setSelected(d.id); deployments.reload(); } }} />}
      {!isStatic && <ScheduledJobs projectId={id} />}
      {!isStatic && <ProjectTerminal projectId={id} refreshKey={latest?.status} />}
      <LayeredVariables path={`/compose-projects/${id}/variables`} layer="service" title="Variables"
        hint="Write-only. Merged at each deployment: project → environment → this service, the most specific value wins. Stored values are never shown again." />
      {!isStatic && <SharedNetworkPanel key={id} projectId={id} />}
      {!managed && <RegistryPanel projectId={id} />}
      {project.data.source.kind !== 'database' && <DeployTokens projectId={id} source={project.data.source} />}
      {gitCheckout(project.data.source) && <GitAccessPanel projectId={id} managed={managed} />}
      {gitCheckout(project.data.source) && <Webhook projectId={id} />}
      {gitCheckout(project.data.source) && <Previews projectId={id} onOpenProject={onOpen} />}
      </div>
    </>}
  </section>;
}

/** Description and tags of a service, with an editor; neither affects a deployment. */
function ServiceDetails({ project, onSaved }: { project: ComposeProject; onSaved: () => void }) {
  const [editing, setEditing] = useState(false);
  const [description, setDescription] = useState('');
  const [tagText, setTagText] = useState('');
  const action = useAction();
  const open = () => {
    setDescription(project.description); setTagText(project.tags.join(', ')); action.fail(undefined); setEditing(true);
  };
  const save = (event: FormEvent) => {
    event.preventDefault();
    const tags = parseTags(tagText);
    if (tags.length > 10) { action.fail('A service can have at most 10 tags.'); return; }
    action.run(async () => {
      await api(`/compose-projects/${project.id}`, { method: 'PATCH', body: { description, tags } });
      setEditing(false); onSaved();
    });
  };
  if (!editing) {
    return <div className="card" role="group" aria-label="Description and tags">
      {project.description ? <p className="pre-wrap">{project.description}</p> : <p className="muted">No description.</p>}
      <Tags tags={project.tags} />
      <div className="toolbar"><button className="link" onClick={open}>Edit description and tags</button></div>
    </div>;
  }
  return <form className="card" onSubmit={save} aria-label="Edit description and tags">
    <label>Description
      <textarea rows={3} maxLength={500} value={description} onChange={(e) => setDescription(e.target.value)} />
      <span className="small muted">{description.length}/500</span>
    </label>
    <label>Tags (separated by commas)
      <input className="mono" pattern="[a-z0-9\-, ]*" placeholder="production, billing" value={tagText}
        onChange={(e) => setTagText(e.target.value.toLowerCase())} />
    </label>
    <p className="hint">Up to 10 tags of lowercase letters, digits and hyphens, 32 characters each. The service list can be filtered by tag.</p>
    <ErrorLine error={action.error} />
    <div className="toolbar">
      <button className="action" disabled={action.busy}>{action.busy ? 'Saving…' : 'Save'}</button>
      <button type="button" className="ghost" disabled={action.busy} onClick={() => setEditing(false)}>Cancel</button>
    </div>
  </form>;
}

/**
 * Vertical scaling: memory in whole 128 MiB units and a CPU limit for every
 * container of the service, applied on its next deployment.
 */
function Resources({ project, onSaved }: { project: ComposeProject; onSaved: (deployment?: Deployment) => void }) {
  const limits = project.resource_limits ?? null;
  const specLimits = project.source.kind === 'application' || project.source.kind === 'database'
    ? { memory: project.source.memory_limit_mb, cpu: project.source.cpu_limit_millis } : null;
  // An account under a plan pays per unit: its CPU follows the units and the
  // limit cannot be removed. The plan is the project owner's, whoever looks.
  const available = usePlacement(project.environment_id);
  const managed = available.data?.managed === true;
  const [units, setUnits] = useState(Math.max(1, Math.round((limits?.memory_mb ?? 512) / RESOURCE_UNIT_MB)));
  const [cpu, setCpu] = useState(limits?.cpu_millis ?? 500);
  const [redeploy, setRedeploy] = useState(true);
  const action = useAction();
  const memory = units * RESOURCE_UNIT_MB;
  const unitCpu = Math.min(64000, Math.max(100, units * (available.data?.cpu_millis_per_unit ?? 100)));
  const price = available.data?.pools.find((p) => p.servers.some((s) => s.id === project.server_id))?.unit_price_micros
    ?? available.data?.plan?.unit_price_micros ?? 0;
  const currentUnits = (limits?.memory_mb ?? 0) / RESOURCE_UNIT_MB;
  const plan = available.data?.plan;
  const left = plan ? plan.max_units - plan.units_used + currentUnits : undefined;
  const save = (event: FormEvent) => {
    event.preventDefault();
    action.run(async () => {
      const result = await api<{ project: ComposeProject; deployment: Deployment | null }>(`/compose-projects/${project.id}/resources`,
        { method: 'PUT', body: { memory_mb: memory, cpu_millis: managed ? undefined : cpu, redeploy } });
      available.reload();
      onSaved(result.deployment ?? undefined);
    });
  };
  const clear = () => action.run(async () => {
    const result = await api<{ project: ComposeProject; deployment: Deployment | null }>(`/compose-projects/${project.id}/resources`,
      { method: 'PUT', body: { redeploy } });
    onSaved(result.deployment ?? undefined);
  });
  return <>
    <h3>Resources</h3>
    <p className="hint">{limits
      ? <>{managed ? 'The service' : 'Every container'} is limited to <strong>{formatMemory(limits.memory_mb)}</strong> ({limits.memory_mb / RESOURCE_UNIT_MB} × {RESOURCE_UNIT_MB} MiB, no swap) and <strong>{formatCpu(limits.cpu_millis)}</strong>.</>
      : specLimits?.memory || specLimits?.cpu
        ? <>No panel limit; the {project.source.kind} settings limit it to {specLimits.memory ? formatMemory(specLimits.memory) : 'unlimited memory'}{specLimits.cpu ? `, ${formatCpu(specLimits.cpu)}` : ''}.</>
        : 'No limit: the containers may use what the server has.'}
      {' '}{managed
        ? 'These are the units your plan counts and bills: the whole service gets them, split equally among its containers (one per Compose service), with no swap; changes apply on the next deployment.'
        : 'The limits apply to each container of the service separately (a Compose file with an app and a database gets them twice), with no swap; changes apply on the next deployment.'}</p>
    <form className="card" onSubmit={save} aria-label="Resource limits">
      <div className="grid2">
        <label>{managed ? 'Memory' : 'Memory per container'} ({formatMemory(memory)})
          <input type="number" aria-label="Memory units" min={1} max={MAX_SERVICE_MEMORY_MB / RESOURCE_UNIT_MB} step={1} required value={units}
            onChange={(e) => setUnits(Math.max(1, Math.floor(Number(e.target.value) || 1)))} />
          <span className="small muted">units of {RESOURCE_UNIT_MB} MiB</span>
        </label>
        {managed ? <p className="hint">CPU: <strong>{formatCpu(unitCpu)}</strong>, the share that comes with {units} {units === 1 ? 'unit' : 'units'}.</p>
          : <label>CPU per container (thousandths of a core)
          <input type="number" aria-label="CPU millicores" min={100} max={64000} step={50} required value={cpu}
            onChange={(e) => setCpu(Number(e.target.value))} />
          <span className="small muted">{formatCpu(cpu)}</span>
        </label>}
      </div>
      {managed && available.data && <p className="hint" role="status" aria-label="Price preview">
        {price > 0 ? <><strong>{formatMicros(price * units, available.data.currency)}</strong> per hour, about <strong>{formatMicros(price * units * HOURS_PER_MONTH, available.data.currency)}</strong> per month. </> : null}
        {plan && left !== undefined && <>Plan {plan.name}: {left} of {plan.max_units} units available to this service.</>}
      </p>}
      {managed && left !== undefined && units > left && <p className="state error" role="alert">Quota full: this service can have at most {left} units under your plan.</p>}
      <label className="check"><input type="checkbox" checked={redeploy} onChange={(e) => setRedeploy(e.target.checked)} /> Redeploy now so the limits apply</label>
      <ErrorLine error={action.error} />
      <div className="toolbar">
        <button className="action" disabled={action.busy}>{action.busy ? 'Saving…' : 'Save limits'}</button>
        {limits && !managed && <button type="button" className="ghost" disabled={action.busy} onClick={clear}>Remove limits</button>}
      </div>
    </form>
  </>;
}

/**
 * CI tokens that can only start a deployment of this service. The token is
 * shown once, when it is created; the panel keeps a hash of it.
 */
function DeployTokens({ projectId, source }: { projectId: string; source: ComposeSource }) {
  const base = `/compose-projects/${projectId}/deploy-tokens`;
  const tokens = useApi<DeployToken[]>(base);
  const [creating, setCreating] = useState(false);
  const [name, setName] = useState('');
  const [expires, setExpires] = useState('');
  const [created, setCreated] = useState<{ name: string; token: string }>();
  const [copied, setCopied] = useState(false);
  const action = useAction();
  const storedImage = source.kind === 'application' && source.build.type === 'image' ? source.build.image : undefined;
  const imageApp = storedImage !== undefined;
  const endpoint = `${window.location.origin}/api/deploy-tokens/deploy`;
  const example = [
    `curl -fsS -X POST ${endpoint} \\`,
    '  -H "Authorization: Bearer $SCONTROL_DEPLOY_TOKEN"',
  ].join('\n');
  const imageExample = [
    `curl -fsS -X POST ${endpoint} \\`,
    '  -H "Authorization: Bearer $SCONTROL_DEPLOY_TOKEN" \\',
    '  -H "Content-Type: application/json" \\',
    `  -d '{"image": "${imageRepository(storedImage ?? '')}:1.2.3"}'`,
  ].join('\n');

  const create = (event: FormEvent) => {
    event.preventDefault();
    action.run(async () => {
      const result = await api<{ deploy_token: DeployToken; token: string }>(base, {
        method: 'POST', body: { name: name.trim(), expires_in_days: expires ? Number(expires) : null },
      });
      setCreated({ name: result.deploy_token.name, token: result.token });
      setCopied(false); setCreating(false); setName(''); setExpires('');
      tokens.reload();
    });
  };
  const revoke = (token: DeployToken) => {
    if (!window.confirm(`Revoke ${token.name}? Anything deploying with it stops working immediately.`)) return;
    action.run(async () => { await api(`${base}/${token.id}`, { method: 'DELETE' }); tokens.reload(); });
  };
  const copy = (value: string) => navigator.clipboard?.writeText(value).then(() => setCopied(true)).catch(() => undefined);
  const status = (token: DeployToken) => token.revoked_at ? 'revoked'
    : token.expires_at && new Date(token.expires_at) < new Date() ? 'expired' : 'active';

  return <>
    <div className="panel-title subsection">
      <h3>Deploy tokens</h3>
      {!creating && <button className="ghost" onClick={() => { setCreating(true); setCreated(undefined); action.fail(undefined); }}>New token</button>}
    </div>
    <p className="hint">A token can only start a deployment of this service, nothing else. Put it in your CI as a secret and call the endpoint below; the deployment shows up here with the trigger <span className="mono">token</span>.</p>
    {created && <div className="card" role="status">
      <strong>Copy the token for {created.name} now. It is not shown again.</strong>
      <div className="secret mono">{created.token}</div>
      <div className="toolbar">
        <button className="ghost" onClick={() => copy(created.token)}>{copied ? 'Copied' : 'Copy'}</button>
        <button className="ghost" onClick={() => setCreated(undefined)}>Done</button>
      </div>
    </div>}
    {creating && <form className="card" onSubmit={create}>
      <div className="grid2">
        <label>Name<input required maxLength={100} placeholder="github-actions" value={name} onChange={(e) => setName(e.target.value)} /></label>
        <label>Expires after (days)<input type="number" min={1} max={3650} placeholder="never" value={expires} onChange={(e) => setExpires(e.target.value)} /></label>
      </div>
      <ErrorLine error={action.error} />
      <div className="toolbar">
        <button className="action" disabled={action.busy}>{action.busy ? 'Creating…' : 'Create token'}</button>
        <button type="button" className="ghost" onClick={() => setCreating(false)}>Cancel</button>
      </div>
    </form>}
    <StateView state={tokens} />
    {!creating && <ErrorLine error={action.error} />}
    {tokens.data && <table className="compact"><thead><tr><th>Name</th><th>Last used</th><th>Status</th><th /></tr></thead><tbody>
      {tokens.data.length === 0 ? <tr><td colSpan={4} className="empty">No deploy tokens.</td></tr>
        : tokens.data.map((token) => <tr key={token.id} className={token.revoked_at ? 'muted' : ''}>
          <td className="wrap-anywhere"><strong>{token.name}</strong><div className="mono small muted">scd_{token.prefix}_…</div></td>
          <td className="small" title={formatTime(token.last_used_at)}>{token.last_used_at ? timeAgo(token.last_used_at) : 'never'}</td>
          <td className="small">{status(token) === 'active'
            ? (token.expires_at ? `expires ${formatTime(token.expires_at)}` : 'no expiry')
            : <span className="badge failed">{status(token)}</span>}</td>
          <td className="actions">{!token.revoked_at && <button className="link danger" disabled={action.busy} onClick={() => revoke(token)}>revoke</button>}</td>
        </tr>)}
    </tbody></table>}
    <p className="hint">Deploy from CI with the token in <span className="mono">SCONTROL_DEPLOY_TOKEN</span>:</p>
    <pre className="snippet" aria-label="Example deploy command">{example}</pre>
    {imageApp && <>
      <p className="hint">This service runs <span className="mono">{storedImage}</span>. Name another tag or digest of the same image to deploy that one for this deployment only (the stored image is not changed). A different repository is refused, so a token can publish a new build but never run something else:</p>
      <pre className="snippet" aria-label="Example deploy command with an image">{imageExample}</pre>
    </>}
  </>;
}

/**
 * Jump links to the sections of a long detail page. The list is read from the
 * headings that are actually rendered, so optional sections need no bookkeeping.
 */
function SectionNav({ container }: { container: RefObject<HTMLElement | null> }) {
  const [titles, setTitles] = useState<string[]>([]);
  const headings = () => Array.from(container.current?.querySelectorAll('h3') ?? [])
    .filter((h) => !h.closest('.card, .modal, form, fieldset'));
  useEffect(() => {
    const element = container.current;
    if (!element) return;
    const read = () => {
      const next = headings().map((h) => (h.textContent ?? '').trim());
      setTitles((previous) => (previous.join('\n') === next.join('\n') ? previous : next));
    };
    read();
    const observer = new MutationObserver(read);
    observer.observe(element, { childList: true, subtree: true });
    return () => observer.disconnect();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [container]);
  if (titles.length < 3) return null;
  return <nav className="section-nav" aria-label="Sections of this service">
    {titles.map((title, index) => <a key={title + index} href={`#section-${index}`} onClick={(e) => {
      e.preventDefault();
      headings()[index]?.scrollIntoView({ behavior: 'smooth', block: 'start' });
    }}>{title}</a>)}
  </nav>;
}

function DeploymentTable({ projectId, deployments, selectedId, onSelect, onChanged }: {
  projectId: string; deployments: Deployment[]; selectedId?: string;
  onSelect: (id: string) => void; onChanged: () => void;
}) {
  const action = useAction();
  const cancel = (deployment: Deployment) => action.run(async () => {
    await api(`/compose-projects/${projectId}/deployments/${deployment.id}/cancel`, { method: 'POST' });
    onChanged();
  });
  const rollback = (deployment: Deployment) => action.run(async () => {
    const snapshot = await api<DeploymentSnapshot>(`/compose-projects/${projectId}/deployments/${deployment.id}/snapshot`);
    const images = snapshot.images.map((i) => `  ${i.service} → ${i.tag}`).join('\n') || '  (Compose images as deployed)';
    const commit = deployment.commit_sha ? ` (commit ${deployment.commit_sha.slice(0, 8)})` : '';
    if (!window.confirm(`Roll back to deployment ${deployment.id.slice(0, 8)}${commit}?\n\nPinned images:\n${images}\n\n`
      + 'Nothing is fetched, built, or pulled. The current environment variables and domains are used.')) return;
    const queued = await api<Deployment>(`/compose-projects/${projectId}/rollback/${deployment.id}`, { method: 'POST' });
    onSelect(queued.id);
    onChanged();
  });
  if (deployments.length === 0) return <p className="state">No deployments yet.</p>;
  return <>
    <ErrorLine error={action.error} />
    <table><thead><tr><th>Queued</th><th>Trigger</th><th>Commit</th><th>Duration</th><th>Status</th><th /></tr></thead><tbody>
      {deployments.slice(0, 10).map((d) => <tr key={d.id} className={d.id === selectedId ? 'selected-row clickable' : 'clickable'} onClick={() => onSelect(d.id)}>
        <td>{formatTime(d.queued_at)}</td>
        <td>{d.trigger}{d.rollback_of && <span className="mono muted"> → {d.rollback_of.slice(0, 8)}</span>}
          {d.image_override && <div className="mono small muted wrap-anywhere" title="Image this deployment ran instead of the service's own">image {d.image_override}</div>}</td>
        <td className="mono">{d.commit_sha?.slice(0, 8) ?? '—'}</td>
        <td>{duration(d.started_at, d.finished_at)}</td>
        <td><span className={`badge ${d.status}`}>{d.status}</span></td>
        <td>{isActive(d.status) && <button className="link danger" disabled={action.busy}
          onClick={(e) => { e.stopPropagation(); cancel(d); }}>cancel</button>}
          {d.rollback_available && <button className="link" disabled={action.busy}
            title="Start this deployment's pinned images again"
            onClick={(e) => { e.stopPropagation(); rollback(d); }}>Rollback to this version</button>}</td>
      </tr>)}
    </tbody></table>
  </>;
}

/** Tails a deployment log by byte offset until it is complete. */
function DeploymentLog({ projectId, deployment }: { projectId: string; deployment: Deployment }) {
  const [text, setText] = useState('');
  const [error, setError] = useState<string>();
  const pre = useRef<HTMLPreElement>(null);

  useEffect(() => {
    let offset = 0;
    let stopped = false;
    let timer: number | undefined;
    const poll = async () => {
      try {
        const chunk = await api<LogChunk>(`/compose-projects/${projectId}/deployments/${deployment.id}/log?offset=${offset}`);
        if (stopped) return;
        offset = chunk.next_offset;
        if (chunk.content) setText((t) => t + chunk.content);
        // Keep reading at once while there is more; otherwise wait, and stop
        // for good once a finished deployment has been read to the end.
        if (!chunk.eof) timer = window.setTimeout(poll, 0);
        else if (isActive(chunk.status)) timer = window.setTimeout(poll, 1000);
      } catch (e) {
        if (!stopped) setError((e as Error).message);
      }
    };
    poll();
    return () => { stopped = true; window.clearTimeout(timer); };
  }, [projectId, deployment.id]);

  useEffect(() => {
    const el = pre.current;
    if (el && el.scrollHeight - el.scrollTop - el.clientHeight < 80) el.scrollTop = el.scrollHeight;
  }, [text]);

  return <div className="log">
    <div className="log-head mono">deployment {deployment.id.slice(0, 8)} · {deployment.status}</div>
    <pre ref={pre}>{text || (isActive(deployment.status) ? 'Waiting for output…' : 'No output.')}</pre>
    {deployment.error_message && <p className="state error">{deployment.error_message}</p>}
    <ErrorLine error={error} />
  </div>;
}

function Services({ projectId, refreshKey }: { projectId: string; refreshKey?: string }) {
  const services = useApi<ServiceInfo[]>(`/compose-projects/${projectId}/services`, 10000);
  const { reload } = services;
  useEffect(reload, [refreshKey, reload]);
  return <>
    <h3>Services</h3>
    {services.error ? <p className="state">Not deployed yet, or Docker is unavailable.</p> : <StateView state={services} />}
    {services.data && <table><thead><tr><th>Service</th><th>Image</th><th>State</th><th>Ports</th></tr></thead><tbody>
      {services.data.length === 0 ? <tr><td colSpan={4} className="empty">No containers.</td></tr> : services.data.map((s) => <tr key={s.container || s.name}>
        <td>{s.name}</td>
        <td className="mono">{s.image}</td>
        <td><span className={`badge ${s.state === 'running' ? (s.health === 'unhealthy' ? 'failed' : 'succeeded') : 'failed'}`}>{s.health || s.state}</span> <span className="muted small">{s.status}</span></td>
        <td className="mono">{s.ports.join(', ') || '—'}</td>
      </tr>)}
    </tbody></table>}
  </>;
}

/** Longest live log kept in the browser; older lines are dropped. */
const MAX_LIVE_LINES = 2000;

/**
 * Live container output over Server-Sent Events. Searching happens on the
 * agent, after secrets are masked. A dropped connection is not retried
 * automatically, because a reconnect would replay the tail as duplicates.
 */
function ContainerLogs({ projectId, refreshKey }: { projectId: string; refreshKey?: string }) {
  // Reloaded like the Services table, so the services of a deployment that
  // just finished can be picked.
  const services = useApi<ServiceInfo[]>(`/compose-projects/${projectId}/services`, 10000);
  const reloadServices = services.reload;
  useEffect(reloadServices, [refreshKey, reloadServices]);
  const [service, setService] = useState('');
  const [search, setSearch] = useState('');
  const [timestamps, setTimestamps] = useState(false);
  const [query, setQuery] = useState<string | null>(null);
  const [lines, setLines] = useState<string[]>([]);
  const [status, setStatus] = useState<string>();
  const [live, setLive] = useState(false);
  const pre = useRef<HTMLPreElement>(null);

  useEffect(() => {
    if (query === null) return;
    setLines([]); setStatus('connecting…'); setLive(true);
    const source = new EventSource(`/api/compose-projects/${projectId}/logs/stream?${query}`);
    const finish = (message: string) => { source.close(); setStatus(message); setLive(false); };
    source.onopen = () => setStatus('following');
    source.onmessage = (event) => setLines((current) => {
      const next = [...current, event.data];
      return next.length > MAX_LIVE_LINES ? next.slice(next.length - MAX_LIVE_LINES) : next;
    });
    source.addEventListener('end', () => finish('stream ended (containers stopped or the follow limit elapsed)'));
    source.addEventListener('stream-error', (event) => finish(`error: ${(event as MessageEvent).data}`));
    source.onerror = () => finish('disconnected');
    return () => source.close();
  }, [projectId, query]);

  useEffect(() => {
    const el = pre.current;
    if (el && el.scrollHeight - el.scrollTop - el.clientHeight < 80) el.scrollTop = el.scrollHeight;
  }, [lines]);

  const start = (event: FormEvent) => {
    event.preventDefault();
    const params = new URLSearchParams({ tail: '200' });
    if (service) params.set('service', service);
    if (search.trim()) params.set('search', search.trim());
    if (timestamps) params.set('timestamps', 'true');
    // A changed nonce restarts the stream even when the filters are unchanged.
    params.set('n', String(Date.now()));
    setQuery(params.toString());
  };
  return <>
    <h3>Container logs</h3>
    <form className="inline-form" onSubmit={start}>
      <select aria-label="Service" value={service} onChange={(e) => setService(e.target.value)}>
        <option value="">all services</option>
        {[...new Set(services.data?.map((s) => s.name) ?? [])].map((name) => <option key={name} value={name}>{name}</option>)}
      </select>
      <input aria-label="Search" placeholder="search (case-insensitive)" value={search} onChange={(e) => setSearch(e.target.value)} />
      <label className="check"><input type="checkbox" checked={timestamps} onChange={(e) => setTimestamps(e.target.checked)} /> timestamps</label>
      <button className="action">{live ? 'Restart' : 'Follow'}</button>
      {live && <button type="button" className="ghost" onClick={() => { setQuery(null); setLive(false); setStatus('stopped'); }}>Stop</button>}
    </form>
    {status ? <div className="log">
      <div className="log-head mono">live · {status}</div>
      <pre ref={pre}>{lines.length ? lines.join('\n') : 'Waiting for output…'}</pre>
    </div> : <p className="hint">Shows the last 200 lines, then follows new output. Environment values are masked.</p>}
  </>;
}

function Domains({ projectId, isStatic, onDeploy }: {
  projectId: string; isStatic: boolean; onDeploy: (deployment: Deployment) => void;
}) {
  const domains = useApi<Domain[]>(`/compose-projects/${projectId}/domains`);
  const [domain, setDomain] = useState('');
  const [service, setService] = useState('');
  const [port, setPort] = useState('80');
  const [https, setHttps] = useState(true);
  const [editing, setEditing] = useState<string>();
  // Off saves the change only; it takes effect with the next deployment.
  const [redeploy, setRedeploy] = useState(true);
  const [pending, setPending] = useState(false);
  const action = useAction();
  const applied = (deployment?: Deployment) => {
    if (deployment) { setPending(false); onDeploy(deployment); } else setPending(true);
  };

  const add = (event: FormEvent) => {
    event.preventDefault();
    action.run(async () => {
      const created = await api<Domain & { deployment?: Deployment }>(`/compose-projects/${projectId}/domains`, {
        method: 'POST',
        // A static site has one implicit target: its release directory.
        body: isStatic
          ? { domain: domain.trim(), service_name: 'static', container_port: 80, https, redeploy }
          : { domain: domain.trim(), service_name: service.trim(), container_port: Number(port), https, redeploy },
      });
      setDomain('');
      domains.reload();
      applied(created.deployment);
    });
  };
  const remove = (d: Domain) => action.run(async () => {
    const result = await api<{ deployment?: Deployment }>(
      `/compose-projects/${projectId}/domains/${d.id}${redeploy ? '' : '?redeploy=false'}`, { method: 'DELETE' });
    domains.reload();
    applied(result.deployment);
  });

  return <>
    <h3>Domains</h3>
    <p className="hint">{isStatic
      ? 'Each domain serves the current release directly from Nginx.'
      : 'Each domain proxies to one service port published on loopback only.'} With “Redeploy now” off, a change is only saved and takes effect with the next deployment.</p>
    <label className="check"><input type="checkbox" checked={redeploy} onChange={(e) => setRedeploy(e.target.checked)} /> Redeploy now when domains change</label>
    {pending && <p className="state" role="status">Saved. The change takes effect with the next deployment.</p>}
    <StateView state={domains} />
    {domains.data && domains.data.length > 0 && <table><thead><tr><th>Domain</th><th>Target</th><th>Loopback</th><th>HTTPS</th><th /></tr></thead><tbody>
      {domains.data.map((d) => <tr key={d.id}>
        <td><a href={`${d.https ? 'https' : 'http'}://${d.domain}`} target="_blank" rel="noreferrer">{d.domain}</a></td>
        <td className="mono">{isStatic ? 'static files' : `${d.service_name}:${d.container_port}`}</td>
        <td className="mono">{isStatic ? '—' : `127.0.0.1:${d.host_port}`}</td>
        <td>{d.https ? 'yes' : '—'}</td>
        <td>
          <button className="link" onClick={() => setEditing(editing === d.id ? undefined : d.id)}>options{d.options && (d.options.redirect || d.options.path_prefix || d.options.basic_auth || d.options.custom_cert) ? ' •' : ''}</button>{' '}
          <button className="link danger" disabled={action.busy} onClick={() => remove(d)}>remove</button></td>
      </tr>)}
    </tbody></table>}
    {domains.data?.filter((d) => d.id === editing).map((d) => <DomainOptions key={d.id} projectId={projectId} domain={d} redeploy={redeploy}
      onSaved={(deployment) => { setEditing(undefined); domains.reload(); applied(deployment); }} />)}
    <form className="inline-form" onSubmit={add}>
      <input required aria-label="Domain" placeholder="app.example.com" value={domain} onChange={(e) => setDomain(e.target.value)} />
      {!isStatic && <input required aria-label="Service" placeholder="service" className="mono" value={service} onChange={(e) => setService(e.target.value)} />}
      {!isStatic && <input required aria-label="Container port" type="number" min={1} max={65535} className="port" value={port} onChange={(e) => setPort(e.target.value)} />}
      <label className="check"><input type="checkbox" checked={https} onChange={(e) => setHttps(e.target.checked)} /> HTTPS</label>
      <button className="action" disabled={action.busy}>Add domain</button>
    </form>
    <ErrorLine error={action.error} />
  </>;
}

/**
 * Deploy key (SSH remotes) or write-only token (HTTPS remotes). The deploy
 * key's private half never leaves the server; the token is never shown again.
 */
/** Which private registry the project's image pulls use. */
type SharedNetwork = {
  network: string; joined: boolean; always: boolean; supported: boolean;
  databases: { id: string; name: string; engine: string; host: string; port: number }[];
};

function SharedNetworkPanel({ projectId }: { projectId: string }) {
  const current = useApi<SharedNetwork>(`/compose-projects/${projectId}/shared-network`);
  const action = useAction();
  const [saved, setSaved] = useState(false);
  // Shown right away while the change is saved; the response replaces it.
  const [pending, setPending] = useState<boolean>();
  const [updated, setUpdated] = useState<SharedNetwork>();
  const change = (joined: boolean) => {
    setSaved(false); setPending(joined);
    return action.run(async () => {
      try {
        setUpdated(await api<SharedNetwork>(`/compose-projects/${projectId}/shared-network`, { method: 'PUT', body: { joined } }));
        setSaved(true);
      } finally { setPending(undefined); }
    });
  };
  const data = updated ?? current.data;
  return <>
    <h3>Database network</h3>
    <StateView state={current} />
    {data && <>
      {data.always
        ? <p className="hint">This database service is always on its environment&apos;s internal network <code>{data.network}</code>.</p>
        : <label className="check">
            <input type="checkbox" checked={pending ?? data.joined} disabled={action.busy || !data.supported}
              onChange={(e) => change(e.target.checked)} />
            Join the environment&apos;s internal network <code>{data.network}</code>
          </label>}
      {data.databases.length > 0
        ? <table><thead><tr><th>Database service</th><th>Engine</th><th>Address on the network</th></tr></thead>
            <tbody>{data.databases.map((d) => <tr key={d.id}><td>{d.name}</td><td>{d.engine}</td><td><code>{d.host}:{d.port}</code></td></tr>)}</tbody>
          </table>
        : <p className="hint">No database services in this environment on this server yet.</p>}
      {!data.always && <p className="hint">Joined containers reach database services of the same environment by name, without the host&apos;s loopback port. Applies from the next deployment. Docker also registers every service name on this network, so keep service names unique across joined services. Previews never join.</p>}
    </>}
    <ErrorLine error={action.error} />
    {saved && <p className="state" role="status">Saved. Redeploy to apply.</p>}
  </>;
}

function RegistryPanel({ projectId }: { projectId: string }) {
  const current = useApi<{ registry_id: string | null }>(`/compose-projects/${projectId}/registry`);
  const action = useAction();
  const [saved, setSaved] = useState(false);
  const change = (registryId: string) => action.run(async () => {
    setSaved(false);
    await api(`/compose-projects/${projectId}/registry`, { method: 'PUT', body: { registry_id: registryId || null } });
    current.reload(); setSaved(true);
  });
  return <>
    <h3>Registry</h3>
    <StateView state={current} />
    {current.data && <RegistrySelect value={current.data.registry_id ?? ''} onChange={change} disabled={action.busy} />}
    <p className="hint">The login is used by the next deployment's image pulls. Enable "pull images" when deploying to fetch newer tags.</p>
    <ErrorLine error={action.error} />
    {saved && <p className="state" role="status">Saved.</p>}
  </>;
}

function GitAccessPanel({ projectId, managed }: { projectId: string; managed: boolean }) {
  const base = `/compose-projects/${projectId}/git-access`;
  const access = useApi<GitAccess>(base);
  const [username, setUsername] = useState('x-access-token');
  const [token, setToken] = useState('');
  const [copied, setCopied] = useState(false);
  const action = useAction();
  const data = access.data;

  const generate = () => {
    if (data?.deploy_public_key && !window.confirm('Replace the deploy key? Deployments fail until the new key is added on the Git host.')) return;
    action.run(async () => { await api(`${base}/deploy-key`, { method: 'POST' }); setCopied(false); access.reload(); });
  };
  const removeKey = () => action.run(async () => { await api(`${base}/deploy-key`, { method: 'DELETE' }); access.reload(); });
  const saveToken = (event: FormEvent) => {
    event.preventDefault();
    action.run(async () => {
      await api(`${base}/token`, { method: 'PUT', body: { username: username.trim(), token } });
      setToken(''); access.reload();
    });
  };
  const removeToken = () => action.run(async () => { await api(`${base}/token`, { method: 'DELETE' }); access.reload(); });
  const [githubApp, setGithubApp] = useState('');
  const [installationId, setInstallationId] = useState('');
  const linkApp = (event: FormEvent) => {
    event.preventDefault();
    action.run(async () => {
      await api(`${base}/github-app`, { method: 'PUT', body: { github_app_id: githubApp, installation_id: Number(installationId) } });
      setGithubApp(''); setInstallationId(''); access.reload();
    });
  };
  const unlinkApp = () => action.run(async () => { await api(`${base}/github-app`, { method: 'DELETE' }); access.reload(); });
  const copy = (key: string) => navigator.clipboard?.writeText(key).then(() => setCopied(true)).catch(() => undefined);

  return <>
    <h3>Git access</h3>
    <StateView state={access} />
    {data?.transport === 'ssh' && <div className="card">
      <p className="hint">Add this public key to the repository on <span className="mono">{data.host}</span> as a read-only deploy key. The private key stays on this server. The host key is trusted on first connection.</p>
      {data.deploy_public_key
        ? <p className="secret mono">{data.deploy_public_key}</p>
        : <p className="state">No deploy key yet; deployments connect without an SSH identity.</p>}
      <div className="toolbar">
        <button className="ghost" disabled={action.busy} onClick={generate}>{data.deploy_public_key ? 'Replace key' : 'Generate deploy key'}</button>
        {data.deploy_public_key && <button className="ghost" onClick={() => copy(data.deploy_public_key!)}>{copied ? 'Copied' : 'Copy'}</button>}
        {data.deploy_public_key && <button className="ghost danger" disabled={action.busy} onClick={removeKey}>Remove</button>}
      </div>
    </div>}
    {data?.transport === 'https' && data.host === 'github.com' && !managed && <form className="card" onSubmit={linkApp}>
      {data.github_app
        ? <p className="hint">Deployments mint a short-lived, read-only token from GitHub App <strong>{data.github_app.name}</strong> (App ID {data.github_app.app_id}, installation <span className="mono">{data.github_app.installation_id}</span>). It takes precedence over a saved token.</p>
        : <p className="hint">Link a GitHub App installation to deploy with a one-hour token minted per deployment instead of a long-lived token.</p>}
      {!data.github_app && <GitHubAppPicker app={githubApp} installation={installationId} onApp={setGithubApp} onInstallation={setInstallationId} />}
      <div className="toolbar">
        {!data.github_app && <button className="ghost" disabled={action.busy || !githubApp || !installationId}>Link GitHub App</button>}
        {data.github_app && <button type="button" className="ghost danger" disabled={action.busy} onClick={unlinkApp}>Unlink GitHub App</button>}
      </div>
    </form>}
    {data?.transport === 'https' && <form className="card" onSubmit={saveToken}>
      <p className="hint">{data.token_host
        ? <>A token is saved for <span className="mono">{data.token_host}</span>. It is never shown again; saving replaces it.</>
        : <>Public repository, or no token yet. A token is offered only to <span className="mono">{data.host}</span>.</>}</p>
      <div className="grid2">
        <label>Username<input required className="mono" value={username} onChange={(e) => setUsername(e.target.value)} /></label>
        <label>Token<input required type="password" autoComplete="off" value={token} onChange={(e) => setToken(e.target.value)} /></label>
      </div>
      <div className="toolbar">
        <button className="ghost" disabled={action.busy || !token}>{data.token_host ? 'Replace token' : 'Save token'}</button>
        {data.token_host && <button type="button" className="ghost danger" disabled={action.busy} onClick={removeToken}>Remove token</button>}
      </div>
    </form>}
    {data && data.transport === null && <p className="state">This remote URL is not a supported Git transport.</p>}
    <ErrorLine error={action.error} />
  </>;
}

type WebhookStatus = { enabled: boolean; path: string; watch_paths: string[] };

function Webhook({ projectId }: { projectId: string }) {
  const status = useApi<WebhookStatus>(`/compose-projects/${projectId}/webhook`);
  const [secret, setSecret] = useState<string>();
  const [watchPaths, setWatchPaths] = useState<string>();
  const action = useAction();
  const rotate = () => action.run(async () => {
    const credentials = await api<{ path: string; secret: string }>(`/compose-projects/${projectId}/webhook`, { method: 'POST' });
    setSecret(credentials.secret); status.reload();
  });
  const disable = () => action.run(async () => {
    await api(`/compose-projects/${projectId}/webhook`, { method: 'DELETE' });
    setSecret(undefined); status.reload();
  });
  const saveWatchPaths = () => action.run(async () => {
    const lines = (watchPaths ?? '').split('\n').map((line) => line.trim()).filter(Boolean);
    await api(`/compose-projects/${projectId}/webhook`, { method: 'PUT', body: { watch_paths: lines } });
    setWatchPaths(undefined); status.reload();
  });
  const url = status.data ? `${window.location.origin}${status.data.path}` : '';
  const editedPaths = watchPaths ?? status.data?.watch_paths.join('\n') ?? '';

  return <>
    <h3>Push webhook</h3>
    <p className="hint">Deploys on pushes to the project branch. Requests must be signed (GitHub/Gitea secret) or carry the GitLab secret token.</p>
    <StateView state={status} />
    {status.data && <div className="card">
      <p>Payload URL <span className="mono">{url}</span> · content type <span className="mono">application/json</span></p>
      {secret && <p className="secret">Secret (shown once): <span className="mono">{secret}</span></p>}
      <div className="toolbar">
        <button className="ghost" disabled={action.busy} onClick={rotate}>{status.data.enabled ? 'Rotate secret' : 'Enable webhook'}</button>
        {status.data.enabled && <button className="ghost danger" disabled={action.busy} onClick={disable}>Disable</button>}
        <span className="state">{status.data.enabled ? 'enabled' : 'disabled'}</span>
      </div>
      <label>Watch paths
        <textarea className="mono" rows={3} placeholder={'src/**\ncompose.yml'} value={editedPaths}
          onChange={(e) => setWatchPaths(e.target.value)} />
      </label>
      <p className="hint">One glob per line, relative to the repository root (<span className="mono">*</span>, <span className="mono">?</span>, <span className="mono">**</span>). A directory covers everything below it. Leave empty to deploy every push. Pushes whose payload does not list all changed files always deploy.</p>
      <div className="toolbar">
        <button className="ghost" disabled={action.busy || watchPaths === undefined} onClick={saveWatchPaths}>Save watch paths</button>
      </div>
    </div>}
    <ErrorLine error={action.error} />
  </>;
}

/** Terminal for the project's services (admin-only endpoint). */
function ProjectTerminal({ projectId, refreshKey }: { projectId: string; refreshKey?: string }) {
  const services = useApi<ServiceInfo[]>(`/compose-projects/${projectId}/services`);
  const { reload } = services;
  useEffect(reload, [refreshKey, reload]);
  const names = Array.from(new Set((services.data ?? []).map((s) => s.name)));
  return names.length === 0 ? null : <Terminal projectId={projectId} services={names} />;
}
