import { useApi } from './api';
import { StateView } from './ui';

type Operation = { summary?: string; operationId?: string; tags?: string[] };
type OpenApiDocument = { info: { title: string; version: string }; paths: Record<string, Record<string, Operation>> };

const METHODS = ['get', 'post', 'put', 'patch', 'delete'];

/**
 * How to call the panel from scripts and CI: base URL, authentication,
 * examples, and the operations of the generated OpenAPI document.
 */
export function ApiDocs({ onOpenKeys }: { onOpenKeys: () => void }) {
  const doc = useApi<OpenApiDocument>('/openapi.json');
  const base = `${window.location.origin}/api`;
  const operations = doc.data ? Object.entries(doc.data.paths).flatMap(([path, item]) =>
    METHODS.filter((m) => item[m]).map((method) => ({ path, method, op: item[method] }))) : [];
  const project = '<project id>', environment = '<environment id>', service = '<service id>';
  const examples: { title: string; command: string }[] = [
    { title: 'List projects and environments', command: `curl -H "Authorization: Bearer $SCONTROL_KEY" ${base}/projects` },
    { title: 'Environment summary (services, status, domains, last deployment, resources)',
      command: `curl -H "Authorization: Bearer $SCONTROL_KEY" ${base}/projects/${project}/environments/${environment}/summary` },
    { title: 'Stop / start / restart every service of an environment',
      command: `curl -X POST -H "Authorization: Bearer $SCONTROL_KEY" ${base}/projects/${project}/environments/${environment}/stop` },
    { title: 'Clone an environment (definitions and variables, no data or domains)',
      command: `curl -X POST -H "Authorization: Bearer $SCONTROL_KEY" -H "Content-Type: application/json" \\\n  -d '{"name": "staging", "deploy": false}' ${base}/projects/${project}/environments/${environment}/clone` },
    { title: 'Scale a service to 512 MiB (4 × 128 MiB) and half a CPU, and redeploy',
      command: `# cpu_millis is ignored for an account with a plan: its CPU is the share that comes with the units (4 × cpu_millis_per_unit).\ncurl -X PUT -H "Authorization: Bearer $SCONTROL_KEY" -H "Content-Type: application/json" \\\n  -d '{"memory_mb": 512, "cpu_millis": 500, "redeploy": true}' ${base}/compose-projects/${service}/resources` },
    { title: 'Deploy a service', command: `curl -X POST -H "Authorization: Bearer $SCONTROL_KEY" ${base}/compose-projects/${service}/deploy` },
  ];

  return <section className="panel">
    <div className="panel-title"><h2>API</h2>
      <a className="link" href="/api/openapi.json" target="_blank" rel="noreferrer">OpenAPI schema (JSON)</a>
    </div>
    <p className="hint">Everything the panel does goes through this REST API. The schema is generated from the API itself (OpenAPI 3.1), so code generators and API clients can import it.</p>
    <dl className="facts">
      <div className="wide"><dt>Base URL</dt><dd className="mono">{base}</dd></div>
      <div className="wide"><dt>Authentication</dt><dd>
        An API key in the header <span className="mono">Authorization: Bearer sck_…</span>. A key can do only what its grants allow <em>and</em> what its owner can still do; it cannot manage keys, roles, or users.{' '}
        <button className="link" onClick={onOpenKeys}>Create an API key</button>. A deploy token (<span className="mono">scd_…</span>, on a service’s page) can only start that service’s deployment.
      </dd></div>
      <div className="wide"><dt>Errors</dt><dd><span className="mono">{'{"error": "message"}'}</span> with 400, 401, 403, 404, or 409. Deployments are asynchronous: deploy calls answer 202 with the queued deployment.</dd></div>
    </dl>

    <h3>Examples</h3>
    {examples.map((e) => <div key={e.title} className="card">
      <p className="small strong">{e.title}</p>
      <pre className="mono small api-example">{e.command}</pre>
    </div>)}

    <h3>Operations</h3>
    <StateView state={doc} />
    {doc.data && <table className="stack-narrow" aria-label="API operations"><thead><tr><th>Method</th><th>Path</th><th>What it does</th></tr></thead><tbody>
      {operations.map(({ path, method, op }) => <tr key={`${method} ${path}`}>
        <td data-label="Method" className="mono">{method.toUpperCase()}</td>
        <td data-label="Path" className="mono small wrap-anywhere">{path}</td>
        <td data-label="What it does" className="small">{op.summary ?? op.operationId}</td>
      </tr>)}
    </tbody></table>}
  </section>;
}
