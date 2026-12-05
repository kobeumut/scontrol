import { expect, Page, test } from '@playwright/test';
import { openTab, signIn, unique, watchForFailures } from './helpers';

// Service description and tags, the tag filter of the service list, the
// template a service was installed from, and deploy tokens (CI tokens that
// can only queue a deployment of their own service).

test.describe.configure({ mode: 'serial' });

const RAW = 'services:\n  web:\n    image: nginx:alpine\n';

let page: Page;
let failures: string[];
const created: string[] = [];

type Service = { id: string; slug: string; name: string };

async function createService(source: object, label: string): Promise<Service> {
  const slug = unique(label);
  const response = await page.request.post('/api/compose-projects', {
    data: { name: `Svc ${slug}`, slug, source, deploy: false },
  });
  expect(response.status()).toBe(202);
  const { project } = (await response.json()) as { project: Service };
  created.push(project.id);
  return project;
}

async function openService(service: Service) {
  await openTab(page, 'Services');
  await page.getByRole('button', { name: service.name, exact: true }).click();
  await expect(page.getByRole('heading', { name: new RegExp(service.name) })).toBeVisible();
}

const section = (heading: string) => page.locator('h3', { hasText: heading });
const deploymentRows = () => page.locator('table').filter({ hasText: 'Trigger' }).locator('tbody tr');
const tokenForm = () => page.locator('form.card', { has: page.getByLabel('Expires after (days)') });

test.beforeAll(async ({ browser }) => {
  page = await browser.newPage();
  failures = watchForFailures(page);
  await signIn(page);
});

test.afterAll(async () => {
  for (const id of created) await page.request.delete(`/api/compose-projects/${id}`).catch(() => undefined);
  await page.close();
});

test.afterEach(() => {
  expect(failures).toEqual([]);
});

let tagged: Service;
let plain: Service;

test('a service starts without a description or tags and edits both', async () => {
  tagged = await createService({ kind: 'raw', compose_yaml: RAW }, 'tagged');
  plain = await createService({ kind: 'raw', compose_yaml: RAW }, 'plain');
  await openService(tagged);

  const card = page.getByLabel('Description and tags');
  await expect(card).toContainText('No description.');
  await card.getByRole('button', { name: 'Edit description and tags' }).click();
  const form = page.getByRole('form', { name: 'Edit description and tags' });
  await form.getByLabel('Description').fill('Billing API\nowned by team A');
  await form.getByLabel('Tags (separated by commas)').fill('Production, billing prod');
  await form.getByRole('button', { name: 'Save' }).click();

  await expect(card).toContainText('Billing API');
  await expect(card).toContainText('owned by team A');
  await expect(card.locator('.chip')).toHaveText(['production', 'billing', 'prod']);
  const stored = (await (await page.request.get(`/api/compose-projects/${tagged.id}`)).json()) as { description: string; tags: string[] };
  expect(stored.tags).toEqual(['production', 'billing', 'prod']);
  expect(stored.description).toBe('Billing API\nowned by team A');
});

test('the editor reports a tag the server refuses and more than ten tags', async () => {
  const card = page.getByLabel('Description and tags');
  await card.getByRole('button', { name: 'Edit description and tags' }).click();
  const form = page.getByRole('form', { name: 'Edit description and tags' });
  const tags = form.getByLabel('Tags (separated by commas)');

  await tags.fill('a'.repeat(33));
  await form.getByRole('button', { name: 'Save' }).click();
  await expect(form.getByRole('alert')).toContainText('invalid tag');

  await tags.fill(Array.from({ length: 11 }, (_, i) => `t${i}`).join(', '));
  await form.getByRole('button', { name: 'Save' }).click();
  await expect(form.getByRole('alert')).toHaveText('A service can have at most 10 tags.');

  // The pattern keeps other characters out of the field before anything is sent.
  await tags.fill('Bad_Tag!');
  await expect(tags).toHaveValue('bad_tag!');
  expect(await tags.evaluate((el: HTMLInputElement) => el.validity.patternMismatch)).toBe(true);

  await form.getByRole('button', { name: 'Cancel' }).click();
  await expect(card.locator('.chip')).toHaveText(['production', 'billing', 'prod']);
});

test('the service list shows description and tags and filters by tag', async () => {
  await openTab(page, 'Services');
  const back = page.getByRole('button', { name: '← All services' });
  if (await back.isVisible()) await back.click();
  await expect(page.getByRole('heading', { name: 'Services', exact: true })).toBeVisible();
  const row = (service: Service) => page.locator('tr', { hasText: service.slug });
  await expect(row(tagged)).toContainText('Billing API');
  await expect(row(tagged).locator('.chip')).toHaveText(['production', 'billing', 'prod']);
  await expect(row(plain)).toBeVisible();

  const filter = page.getByLabel('Filter by tag');
  await filter.selectOption('billing');
  await expect(row(tagged)).toBeVisible();
  await expect(row(plain)).toHaveCount(0);
  await filter.selectOption('');
  await expect(row(plain)).toBeVisible();

  // The same filter is available to API clients.
  const listed = (await (await page.request.get('/api/compose-projects?tag=billing')).json()) as Service[];
  expect(listed.map((s) => s.id)).toContain(tagged.id);
  expect(listed.map((s) => s.id)).not.toContain(plain.id);
});

test('a template install remembers its template and the project page labels it', async () => {
  const projectSlug = unique('tpl');
  const project = (await (await page.request.post('/api/projects', { data: { name: `Tpl ${projectSlug}`, slug: projectSlug } })).json()) as {
    id: string; environments: { id: string }[];
  };
  const slug = unique('kuma');
  const installed = await page.request.post('/api/templates/uptime-kuma/install', {
    data: { name: `Kuma ${slug}`, slug, environment_id: project.environments[0].id, deploy: false },
  });
  expect(installed.status()).toBe(202);
  const service = ((await installed.json()) as { project: Service & { template_id: string } }).project;
  expect(service.template_id).toBe('uptime-kuma');
  created.push(service.id);

  await openTab(page, 'Projects');
  await page.getByRole('row', { name: new RegExp(projectSlug) }).getByRole('button').click();
  const row = page.getByRole('table', { name: 'Services in production' }).getByRole('row', { name: new RegExp(slug) });
  await expect(row).toContainText('Template · uptime-kuma');

  await openService(service);
  await expect(page.locator('dl.facts')).toContainText('uptime-kuma');
  await page.request.delete(`/api/compose-projects/${service.id}`);
  await page.request.delete(`/api/projects/${project.id}`).catch(() => undefined);
});

test('a deploy token is shown once, deploys only its service, and stops when revoked', async ({ request }) => {
  await openService(tagged);
  await expect(section('Deploy tokens')).toBeVisible();
  await expect(page.getByText('No deploy tokens.')).toBeVisible();
  const example = page.getByLabel('Example deploy command', { exact: true });
  await expect(example).toContainText('/api/deploy-tokens/deploy');
  await expect(example).toContainText('Authorization: Bearer $SCONTROL_DEPLOY_TOKEN');
  // An image is only offered for image applications.
  await expect(page.getByLabel('Example deploy command with an image')).toHaveCount(0);

  await page.getByRole('button', { name: 'New token' }).click();
  await tokenForm().getByLabel('Name').fill('github actions');
  await tokenForm().getByRole('button', { name: 'Create token' }).click();
  const shown = page.getByRole('status').filter({ hasText: 'Copy the token for github actions now' });
  const token = ((await shown.locator('.secret').textContent()) ?? '').trim();
  expect(token).toMatch(/^scd_[0-9a-f]{12}_[A-Za-z0-9_-]{43}$/);
  const prefix = token.split('_')[1];
  const row = page.getByRole('row', { name: /github actions/ });
  await expect(row).toContainText(`scd_${prefix}_…`);
  await expect(row).toContainText('never');
  await expect(row).toContainText('no expiry');
  await shown.getByRole('button', { name: 'Done' }).click();
  await expect(shown).toHaveCount(0);
  expect(await page.content()).not.toContain(token);

  // The token, and nothing else, deploys the service (no session cookie here).
  const headers = { authorization: `Bearer ${token}` };
  const queued = await request.post('/api/deploy-tokens/deploy', { headers });
  expect(queued.status()).toBe(202);
  const deployment = (await queued.json()) as { trigger: string; project_id: string };
  expect(deployment).toMatchObject({ trigger: 'token', project_id: tagged.id });
  await expect(deploymentRows().filter({ hasText: 'token' })).toHaveCount(1);
  await expect(deploymentRows().filter({ hasText: 'token' }).getByText('succeeded')).toBeVisible();
  expect(((await (await page.request.get(`/api/compose-projects/${plain.id}/deployments`)).json()) as unknown[]).length).toBe(0);

  // Wrong secret, another service's id, and fields that do not exist are refused.
  expect((await request.post('/api/deploy-tokens/deploy', { headers: { authorization: `Bearer ${token.slice(0, -1)}A` } })).status()).toBe(401);
  expect((await request.post('/api/deploy-tokens/deploy', { headers })).status()).toBe(202);
  expect((await request.post('/api/deploy-tokens/deploy', { headers, data: { service_id: plain.id } })).status()).toBe(403);
  expect((await request.post('/api/deploy-tokens/deploy', { headers, data: { branch: 'main' } })).status()).toBe(400);
  expect((await request.get('/api/compose-projects', { headers })).status()).toBe(401);

  // The listing never carries the secret and records the use.
  const listing = await (await page.request.get(`/api/compose-projects/${tagged.id}/deploy-tokens`)).text();
  expect(listing).not.toContain(token.slice('scd_'.length + 12 + 1));
  expect(listing).not.toContain('secret_hash');
  // The app keeps no route, so a reload starts on the first screen again.
  await page.reload();
  await openService(tagged);
  await expect(page.getByRole('row', { name: /github actions/ })).toContainText('just now');

  // Revoking cuts it off at once.
  page.once('dialog', (dialog) => dialog.accept());
  await page.getByRole('row', { name: /github actions/ }).getByRole('button', { name: 'revoke' }).click();
  await expect(page.getByRole('row', { name: /github actions/ })).toContainText('revoked');
  await expect(page.getByRole('row', { name: /github actions/ }).getByRole('button', { name: 'revoke' })).toHaveCount(0);
  expect((await request.post('/api/deploy-tokens/deploy', { headers })).status()).toBe(401);
});

test('a token for an image application can name the image to deploy once', async ({ request }) => {
  const app = await createService({ kind: 'application', build: { type: 'image', image: 'nginx:1.27-alpine' }, service_name: 'app' }, 'imgapp');
  await openService(app);
  await expect(section('Deploy tokens')).toBeVisible();
  await expect(page.getByLabel('Example deploy command with an image')).toContainText('"image": "nginx:1.2.3"');
  await expect(page.getByText('A different repository is refused')).toBeVisible();

  const made = await page.request.post(`/api/compose-projects/${app.id}/deploy-tokens`, { data: { name: 'ci', expires_in_days: 30 } });
  expect(made.status()).toBe(201);
  const { token } = (await made.json()) as { token: string };
  const headers = { authorization: `Bearer ${token}` };

  // Malformed images, and any image outside the service's own repository, are refused.
  for (const image of ['', 'Not An Image', '-v /:/host alpine', 'evil.example/x:1', 'alpine:3', 'docker.io/library/nginx:1.27.1', 'nginx-other:1']) {
    expect((await request.post('/api/deploy-tokens/deploy', { headers, data: { image } })).status(), image).toBe(400);
  }
  expect(((await (await page.request.get(`/api/compose-projects/${app.id}/deployments`)).json()) as unknown[]).length).toBe(0);
  const ok = await request.post('/api/deploy-tokens/deploy', { headers, data: { image: 'nginx:1.27.1-alpine' } });
  expect(ok.status()).toBe(202);
  // The service itself keeps the image it was created with.
  const stored = (await (await page.request.get(`/api/compose-projects/${app.id}`)).json()) as { source: { build: { image: string } } };
  expect(stored.source.build.image).toBe('nginx:1.27-alpine');
  // A Compose service has no image to replace.
  const raw = await page.request.post(`/api/compose-projects/${tagged.id}/deploy-tokens`, { data: { name: 'raw' } });
  const { token: rawToken } = (await raw.json()) as { token: string };
  const refused = await request.post('/api/deploy-tokens/deploy', { headers: { authorization: `Bearer ${rawToken}` }, data: { image: 'nginx:1.27.1-alpine' } });
  expect(refused.status()).toBe(400);

  await page.reload();
  await openService(app);
  await expect(page.getByRole('row', { name: /ci/ }).first()).toContainText('expires');
});

test('the service list and page, with long tags and token names, do not scroll sideways', async () => {
  const app = await createService({ kind: 'application', build: { type: 'image', image: 'ghcr.io/example/a-rather-long-image-name-for-the-layout-check:1.2.3' }, service_name: 'app' }, 'wide');
  const edited = await page.request.patch(`/api/compose-projects/${app.id}`, {
    data: { description: 'long '.repeat(96).trim(), tags: ['a', 'b', 'c'].map((c) => c.repeat(32)) },
  });
  expect(edited.status()).toBe(200);
  expect((await page.request.post(`/api/compose-projects/${app.id}/deploy-tokens`, { data: { name: 'n'.repeat(100) } })).status()).toBe(201);
  const overflow = () => page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  for (const width of [1024, 390]) {
    await page.setViewportSize({ width, height: 900 });
    await openTab(page, 'Services');
    await expect(page.getByRole('button', { name: app.name, exact: true })).toBeVisible();
    expect(await overflow(), `service list at ${width}px`).toBe(0);
    await page.getByRole('button', { name: app.name, exact: true }).click();
    await expect(section('Deploy tokens')).toBeVisible();
    await expect(page.getByText('n'.repeat(100))).toBeVisible();
    expect(await overflow(), `service page at ${width}px`).toBe(0);
  }
  await page.setViewportSize({ width: 1280, height: 720 });
});

test('someone who may only read a service cannot manage its tokens', async () => {
  const username = unique('viewer').slice(0, 24);
  const password = 'correct-horse-battery';
  const made = await page.request.post('/api/admin/users', { data: { username, email: `${username}@example.test`, password, is_admin: false } });
  expect(made.ok(), await made.text()).toBe(true);
  const user = (await made.json()) as { id: string };
  const roles = (await (await page.request.get('/api/access/roles')).json()) as { id: string; name: string }[];
  const viewer = roles.find((r) => r.name === 'viewer')!;
  const binding = await page.request.post('/api/access/bindings', { data: { user_id: user.id, role_id: viewer.id, scope: { kind: 'global' } } });
  expect(binding.ok(), await binding.text()).toBe(true);

  const other = await page.context().browser()!.newPage();
  await signIn(other, { username, password });
  const list = await other.request.get(`/api/compose-projects/${tagged.id}/deploy-tokens`);
  expect(list.status()).toBe(403);
  const create = await other.request.post(`/api/compose-projects/${tagged.id}/deploy-tokens`, { data: { name: 'nope' } });
  expect(create.status()).toBe(403);
  const edit = await other.request.patch(`/api/compose-projects/${tagged.id}`, { data: { tags: [] } });
  expect(edit.status()).toBe(403);
  await other.close();
  await page.request.delete(`/api/admin/users/${user.id}`).catch(() => undefined);
});
