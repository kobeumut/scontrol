import { expect, Page, test } from '@playwright/test';
import { openTab, signIn, unique, watchForFailures } from './helpers';

type Service = { id: string; slug: string; environment_id: string };

/** A project with one raw Compose service in production, created through the API. */
async function projectWithService(page: Page, prefix: string) {
  const slug = unique(prefix);
  const project = await (await page.request.post('/api/projects', { data: { name: `Env ${slug}`, slug } })).json();
  const production = project.environments[0].id as string;
  const created = await page.request.post('/api/compose-projects', {
    data: {
      name: 'web', slug: `${slug}-web`, environment_id: production, deploy: true,
      source: { kind: 'raw', compose_yaml: 'services:\n  web:\n    image: nginx\n' },
    },
  });
  expect(created.status()).toBe(202);
  const service = (await created.json()).project as Service;
  await openTab(page, 'Projects');
  await page.getByRole('row', { name: new RegExp(slug) }).getByRole('button').click();
  await expect(page.getByRole('heading', { name: new RegExp(`Env ${slug}`) })).toBeVisible();
  return { slug, projectId: project.id as string, production, service };
}

/** Deletes every service of the project, then the project. */
async function cleanUp(page: Page, projectId: string) {
  const project = await (await page.request.get(`/api/projects/${projectId}`)).json();
  const ids = new Set((project.environments as { id: string }[]).map((e) => e.id));
  const services: Service[] = await (await page.request.get('/api/compose-projects')).json();
  for (const s of services.filter((s) => ids.has(s.environment_id))) {
    await page.request.delete(`/api/compose-projects/${s.id}`);
  }
  await page.request.delete(`/api/projects/${projectId}`);
}

test('stops, starts and restarts every service of an environment', async ({ page }) => {
  const failures = watchForFailures(page);
  await signIn(page);
  const { projectId, service } = await projectWithService(page, 'life');
  const panel = page.getByRole('tabpanel', { name: 'production environment' });
  await expect(panel.getByRole('row', { name: new RegExp(service.slug) })).toContainText('succeeded');
  await expect(panel.getByLabel('Environment totals')).toContainText('1 service');

  page.once('dialog', (d) => d.accept());
  await panel.getByRole('button', { name: 'Stop all', exact: true }).click();
  const result = panel.getByRole('status', { name: 'Environment action result' });
  await expect(result).toContainText('Stopped 1 · skipped 0 · failed 0');
  await expect(panel.getByRole('row', { name: new RegExp(service.slug) })).toContainText('stopped');
  await expect(panel.getByLabel('Environment totals')).toContainText('1 stopped');

  await panel.getByRole('button', { name: 'Start all', exact: true }).click();
  await expect(result).toContainText('Started 1 · skipped 0 · failed 0');
  await expect(panel.getByRole('row', { name: new RegExp(service.slug) })).toContainText('succeeded');

  await panel.getByRole('button', { name: 'Restart all', exact: true }).click();
  await expect(result).toContainText('Restarted 1');

  // Declining the confirmation sends nothing.
  let posted = false;
  page.on('request', (r) => { if (r.method() === 'POST' && r.url().endsWith('/stop')) posted = true; });
  page.once('dialog', (d) => d.dismiss());
  await panel.getByRole('button', { name: 'Stop all', exact: true }).click();
  expect(posted).toBe(false);

  await cleanUp(page, projectId);
  expect(failures).toEqual([]);
});

test('clones an environment without its domains or values', async ({ page }) => {
  const failures = watchForFailures(page);
  await signIn(page);
  const { slug, projectId, service } = await projectWithService(page, 'clone');
  await page.request.put(`/api/compose-projects/${service.id}/variables`, { data: { variables: [{ key: 'API_TOKEN', value: 'clone-secret-value' }] } });
  // A private-repository service with a deploy key: its copy needs the key set again.
  const git = await page.request.post('/api/compose-projects', {
    data: {
      name: 'api', slug: `${slug}-api`, environment_id: service.environment_id, deploy: false,
      source: { kind: 'git', repository_url: 'git@github.com:acme/private-api.git', branch: 'main', compose_path: 'docker-compose.yml' },
    },
  });
  expect(git.status()).toBe(202);
  const gitId = (await git.json()).project.id as string;
  expect((await page.request.post(`/api/compose-projects/${gitId}/git-access/deploy-key`)).ok()).toBe(true);
  // The page polls the service list; the new service appears without a reload.
  await expect(page.getByRole('tabpanel', { name: 'production environment' }).getByRole('row', { name: new RegExp(`${slug}-api`) })).toBeVisible();
  const panel = page.getByRole('tabpanel', { name: 'production environment' });

  await panel.getByRole('button', { name: 'Clone environment' }).click();
  const form = panel.getByRole('form', { name: 'Clone environment' });
  await form.getByLabel('New environment name').fill(`Staging ${slug}`);
  await form.getByRole('button', { name: 'Clone' }).click();

  // The copy opens on its own tab with the copied service.
  const tab = page.getByRole('tab', { name: new RegExp(`Staging ${slug}`) });
  await expect(tab).toHaveAttribute('aria-selected', 'true');
  await expect(tab).toContainText('2 services');
  // The result stays on screen after the copy's tab opens, with what still needs a hand.
  const notice = page.getByRole('status', { name: 'Clone result' });
  await expect(notice).toContainText(`Created Staging ${slug} with 2 services`);
  await expect(notice).toContainText(`Set them again before deploying: ${slug}-api-staging`);
  await expect(notice).not.toContainText(`${service.slug}-staging`);
  const copyPanel = page.getByRole('tabpanel', { name: `Staging ${slug} environment` });
  await expect(copyPanel.getByRole('row', { name: new RegExp(`${service.slug}-staging`) })).toBeVisible();

  // Same key, never the value.
  const services: (Service & { id: string })[] = await (await page.request.get('/api/compose-projects')).json();
  const copy = services.find((s) => s.slug.startsWith(`${service.slug}-staging`))!;
  const vars = await (await page.request.get(`/api/compose-projects/${copy.id}/variables`)).text();
  expect(vars).toContain('API_TOKEN');
  expect(vars).not.toContain('clone-secret-value');

  // A second clone with the same name is refused.
  await page.getByRole('tab', { name: /production/ }).click();
  await panel.getByRole('button', { name: 'Clone environment' }).click();
  await form.getByLabel('New environment name').fill(`Staging ${slug}`);
  await form.getByRole('button', { name: 'Clone' }).click();
  await expect(panel.getByRole('alert')).toHaveText('an environment with this slug already exists');

  await cleanUp(page, projectId);
  expect(failures).toEqual([]);
});

test('sets service resources in 128 MiB units and redeploys', async ({ page }) => {
  const failures = watchForFailures(page);
  await signIn(page);
  const { projectId, service } = await projectWithService(page, 'res');
  await page.getByRole('tabpanel', { name: 'production environment' }).getByRole('button', { name: 'web', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Resources' })).toBeVisible();
  await expect(page.getByText('No limit: the containers may use what the server has.')).toBeVisible();

  const form = page.getByRole('form', { name: 'Resource limits' });
  await form.getByLabel('Memory units').fill('3');
  await expect(form).toContainText('Memory per container (384 MiB)');
  await form.getByLabel('CPU millicores').fill('750');
  await form.getByRole('button', { name: 'Save limits' }).click();
  await expect(page.getByText(/limited to 384 MiB \(3 × 128 MiB, no swap\) and 0\.75 CPU/)).toBeVisible();
  const saved = await (await page.request.get(`/api/compose-projects/${service.id}`)).json();
  expect(saved.resource_limits).toEqual({ memory_mb: 384, cpu_millis: 750 });
  // Redeployed with the limits.
  const deployments = await (await page.request.get(`/api/compose-projects/${service.id}/deployments`)).json();
  expect(deployments.length).toBeGreaterThanOrEqual(2);

  // The API refuses memory that is not whole units.
  const bad = await page.request.put(`/api/compose-projects/${service.id}/resources`, { data: { memory_mb: 200, cpu_millis: 500 } });
  expect(bad.status()).toBe(400);

  await form.getByRole('button', { name: 'Remove limits' }).click();
  await expect(page.getByText('No limit: the containers may use what the server has.')).toBeVisible();

  await cleanUp(page, projectId);
  expect(failures).toEqual([]);
});

test('the API page links the generated schema and lists the operations', async ({ page }) => {
  const failures = watchForFailures(page);
  await signIn(page);
  await openTab(page, 'API');
  await expect(page.getByRole('heading', { name: 'API', exact: true })).toBeVisible();
  await expect(page.getByText(/\/api$/).first()).toBeVisible();
  await expect(page.getByRole('link', { name: 'OpenAPI schema (JSON)' })).toHaveAttribute('href', '/api/openapi.json');
  const operations = page.getByRole('table', { name: 'API operations' });
  await expect(operations).toContainText('/api/projects/{id}/environments/{environment_id}/clone');
  await expect(operations).toContainText('/api/compose-projects/{id}/resources');
  const schema = await (await page.request.get('/api/openapi.json')).json();
  expect(schema.openapi).toBe('3.1.0');
  await page.getByRole('button', { name: 'Create an API key' }).click();
  await expect(page.getByRole('heading', { name: 'API keys' })).toBeVisible();
  expect(failures).toEqual([]);
});
