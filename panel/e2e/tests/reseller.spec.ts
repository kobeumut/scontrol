import { APIRequestContext, Browser, expect, Page, test } from '@playwright/test';
import { ADMIN, openTab, signIn, unique, watchForFailures } from './helpers';

const LOCAL_SERVER = '00000000-0000-0000-0000-000000000000';
const PASSWORD = 'correct-horse-battery';
const nav = (page: Page) => page.getByRole('navigation', { name: 'Primary content' });

/** A signed-in page of its own (its own cookies), for a second account. */
async function sessionOf(browser: Browser, username: string) {
  const context = await browser.newContext();
  const page = await context.newPage();
  const failures = watchForFailures(page);
  await signIn(page, { username, password: PASSWORD });
  return { context, page, failures };
}

/** Everything the admin sets up through the API; the screens are driven by the tests below. */
async function setUp(api: APIRequestContext, prefix: string) {
  const poolName = `Pool ${unique(prefix)}`;
  const pool = await (await api.post('/api/pools', { data: { name: poolName } })).json();
  expect((await api.put(`/api/pools/${pool.id}/servers`, { data: { server_ids: [LOCAL_SERVER] } })).ok()).toBe(true);
  const reseller = unique('res').replace(/-/g, '_');
  const created = await api.post('/api/customers', {
    data: { username: reseller, email: `${reseller}@example.test`, password: PASSWORD, account_kind: 'reseller' },
  });
  expect(created.status()).toBe(201);
  const resellerId = (await created.json()).id as string;
  expect((await api.put(`/api/pools/${pool.id}/resellers/${resellerId}`, { data: { unit_price_micros: 1000 } })).ok()).toBe(true);
  return { poolId: pool.id as string, poolName, reseller, resellerId };
}

/** Removes the tenant: services, projects, customers, plans, the reseller, the pool. */
async function tearDown(api: APIRequestContext, world: { poolId: string; resellerId: string }) {
  const accounts: { id: string; parent_user_id: string | null }[] = await (await api.get('/api/customers')).json();
  const members = new Set([world.resellerId, ...accounts.filter((a) => a.parent_user_id === world.resellerId).map((a) => a.id)]);
  const projects: { id: string; owner_user_id: string; environments: { id: string }[] }[] = await (await api.get('/api/projects')).json();
  const services: { id: string; environment_id: string }[] = await (await api.get('/api/compose-projects')).json();
  for (const project of projects.filter((p) => members.has(p.owner_user_id))) {
    const environments = new Set(project.environments.map((e) => e.id));
    for (const service of services.filter((s) => environments.has(s.environment_id))) {
      await api.delete(`/api/compose-projects/${service.id}`);
    }
    expect((await api.delete(`/api/projects/${project.id}`)).status()).toBe(204);
  }
  for (const id of [...members].filter((id) => id !== world.resellerId)) {
    expect((await api.delete(`/api/customers/${id}`)).status()).toBe(204);
  }
  const plans: { id: string; tenant_id: string | null }[] = await (await api.get('/api/plans')).json();
  for (const plan of plans.filter((p) => p.tenant_id === world.resellerId)) await api.delete(`/api/plans/${plan.id}`);
  expect((await api.delete(`/api/customers/${world.resellerId}`)).status()).toBe(204);
  await api.delete(`/api/pools/${world.poolId}`);
  await api.put(`/api/servers/${LOCAL_SERVER}`, {
    data: { name: 'local', draining: false, max_services: null, capacity: { capacity_memory_mb: null, capacity_cpu_millis: null, overcommit_percent: 100 } },
  });
}

test('an admin sets server capacity, builds a pool and opens it to a reseller', async ({ page }) => {
  const failures = watchForFailures(page);
  await signIn(page);

  // What the server offers.
  await openTab(page, 'Servers');
  const local = page.getByRole('row', { name: /panel host/ });
  await expect(local).toContainText('no capacity set');
  await local.getByRole('button', { name: 'resources' }).click();
  const resources = page.getByRole('form', { name: 'Resources of local' });
  await resources.getByLabel('Memory capacity').fill('8192');
  await resources.getByLabel('CPU capacity').fill('8');
  await resources.getByLabel('Overcommit').fill('150');
  await expect(resources.getByRole('status')).toContainText('96 units can be reserved in total');
  await resources.getByRole('button', { name: 'Save resources' }).click();
  await expect(local).toContainText('of 12 GiB');
  await expect(local).toContainText('150% overcommit');

  // A reseller account.
  const reseller = unique('res').replace(/-/g, '_');
  await openTab(page, 'Customers');
  await page.getByRole('button', { name: 'New account' }).click();
  const account = page.getByRole('form', { name: 'New account' });
  await account.getByRole('button', { name: 'Reseller', exact: true }).click();
  await account.getByLabel('Username').fill(reseller);
  await account.getByLabel('Email').fill(`${reseller}@example.test`);
  await account.getByLabel(/Password/).fill(PASSWORD);
  await account.getByRole('button', { name: 'Create reseller' }).click();
  const row = page.getByRole('row', { name: new RegExp(reseller) });
  await expect(row).toContainText('reseller');
  await expect(row).toContainText('0 customers');

  // A pool with the server, open to the reseller at a wholesale price.
  const poolName = `Pool ${unique('adm')}`;
  await openTab(page, 'Pools');
  await page.getByRole('button', { name: 'New pool' }).click();
  await page.getByLabel('Name', { exact: true }).fill(poolName);
  await page.getByRole('button', { name: 'Create pool' }).click();
  const pool = page.getByRole('article', { name: `Pool ${poolName}` });
  await expect(pool).toContainText('Not open to any reseller.');
  await pool.getByRole('checkbox', { name: /local/ }).click();
  await expect(pool.getByRole('checkbox', { name: /local/ })).toBeChecked();
  await expect(pool).toContainText(/\d+ of 96 units reserved/);
  const open = pool.getByRole('form', { name: `Open ${poolName} to a reseller` });
  await open.getByLabel('Reseller').selectOption({ label: reseller });
  // A price that is not a number is refused in the form.
  await open.getByLabel('Wholesale price per unit-hour').fill('cheap');
  await open.getByRole('button', { name: 'Open' }).click();
  await expect(pool.getByRole('alert')).toContainText('Enter a price like 0.0025');
  await open.getByLabel('Wholesale price per unit-hour').fill('0.0025');
  await open.getByRole('button', { name: 'Open' }).click();
  await expect(pool.getByRole('row', { name: new RegExp(reseller) })).toContainText('0.0025 USD');

  // The billing screen of an admin: settings and what resellers owe.
  await openTab(page, 'Usage & billing');
  await expect(page.getByRole('heading', { name: 'What resellers owe' })).toBeVisible();
  await expect(page.getByRole('form', { name: 'Billing settings' }).getByLabel('Currency')).toHaveValue('USD');
  await expect(page.getByText('This account has no plan: nothing it runs is limited or billed.')).toBeVisible();

  // Clean up through the screens: close the pool to the reseller, delete both.
  await openTab(page, 'Pools');
  page.once('dialog', (d) => d.accept());
  await pool.getByRole('button', { name: 'close' }).click();
  await expect(pool).toContainText('Not open to any reseller.');
  page.once('dialog', (d) => d.accept());
  await pool.getByRole('button', { name: 'delete pool' }).click();
  await expect(pool).toHaveCount(0);
  await openTab(page, 'Customers');
  page.once('dialog', (d) => d.accept());
  await page.getByRole('row', { name: new RegExp(reseller) }).getByRole('button', { name: 'delete' }).click();
  await expect(page.getByRole('row', { name: new RegExp(reseller) })).toHaveCount(0);
  await page.request.put(`/api/servers/${LOCAL_SERVER}`, {
    data: { name: 'local', draining: false, max_services: null, capacity: { capacity_memory_mb: null, capacity_cpu_millis: null, overcommit_percent: 100 } },
  });
  expect(failures).toEqual([]);
});

test('a reseller sells a plan and its customer picks memory in 128 MiB steps with a price', async ({ page, browser }) => {
  const adminFailures = watchForFailures(page);
  await signIn(page);
  const world = await setUp(page.request, 'sell');
  const plan = `Starter ${unique('p')}`;
  const customer = unique('cust').replace(/-/g, '_');

  // --- The reseller: a plan and a customer.
  const reseller = await sessionOf(browser, world.reseller);
  await expect(nav(reseller.page).getByRole('button')).toHaveText([
    'Projects', 'Services', 'Templates', 'Databases', 'Customers', 'Usage & billing', 'Monitoring', 'API keys', 'API', 'Account',
  ]);
  await openTab(reseller.page, 'Customers');
  await expect(reseller.page.getByText('No accounts yet.')).toBeVisible();
  await reseller.page.getByRole('button', { name: 'New plan' }).click();
  const planForm = reseller.page.getByRole('form', { name: 'New plan' });
  await planForm.getByLabel('Name').fill(plan);
  await planForm.getByLabel('Price per unit-hour').fill('0.004');
  await planForm.getByLabel('Monthly fee').fill('5');
  await planForm.getByLabel('Max units').fill('4');
  // Only the pool opened to this reseller is offered, with its wholesale price and the margin.
  await expect(planForm.getByRole('group', { name: 'Pools the plan may use' }).getByRole('checkbox')).toHaveCount(1);
  await planForm.getByLabel(new RegExp(world.poolName)).check();
  await expect(planForm).toContainText('you pay 0.001 USD per unit-hour, margin 0.003 USD');
  await expect(planForm.getByRole('status')).toContainText('One unit costs a customer about 2.92 USD per month.');
  await planForm.getByRole('button', { name: 'Create plan' }).click();
  await expect(reseller.page.getByRole('row', { name: new RegExp(plan) })).toContainText('4 units · 10 services · 3 projects');

  await reseller.page.getByRole('button', { name: 'New customer' }).click();
  const accountForm = reseller.page.getByRole('form', { name: 'New account' });
  // A reseller cannot create resellers: there is no kind to choose.
  await expect(accountForm.getByRole('group', { name: 'Account kind' })).toHaveCount(0);
  await accountForm.getByLabel('Username').fill(customer);
  await accountForm.getByLabel('Email').fill(`${customer}@example.test`);
  await accountForm.getByLabel(/Password/).fill(PASSWORD);
  await accountForm.getByLabel('Plan').selectOption({ label: plan });
  await accountForm.getByRole('button', { name: 'Create customer' }).click();
  const customerRow = reseller.page.getByRole('row', { name: new RegExp(customer) });
  await expect(customerRow).toContainText('0 units · 0 services · 0 projects');
  await expect(customerRow.getByLabel(`Plan of ${customer}`)).toHaveValue(/.+/);

  // --- The customer: a project, then a service with a chosen size.
  const buyer = await sessionOf(browser, customer);
  await expect(nav(buyer.page).getByRole('button')).toHaveText([
    'Projects', 'Services', 'Templates', 'Databases', 'Usage & billing', 'Monitoring', 'API keys', 'API', 'Account',
  ]);
  const slug = unique('shop');
  const project = await (await buyer.page.request.post('/api/projects', { data: { name: `Shop ${slug}`, slug } })).json();
  const environment = project.environments[0].id as string;

  await openTab(buyer.page, 'Services');
  await buyer.page.getByRole('button', { name: 'New service' }).click();
  const form = buyer.page.locator('form.card').first();
  await form.getByLabel('Name', { exact: true }).fill(`${slug}-web`);
  await form.getByRole('radio', { name: /raw/i }).click().catch(() => undefined);
  const placement = form.getByRole('group', { name: 'Resources and placement' });
  await expect(placement).toBeVisible();
  // Memory comes in whole 128 MiB units, up to the plan's 4.
  await expect(placement.getByLabel('Memory').locator('option')).toHaveText([
    '128 MiB (1 unit)', '256 MiB (2 units)', '384 MiB (3 units)', '512 MiB (4 units)',
  ]);
  // The default size, its CPU share and its price are shown before anything is created.
  await expect(placement.getByLabel('Memory')).toHaveValue('2');
  const price = placement.getByRole('status', { name: 'Price preview' });
  await expect(price).toContainText('0.008 USD per hour, about 5.84 USD per month');
  await expect(price).toContainText('0 of 4 units in use');
  // Nothing is in the way: no quota, credit or capacity warning.
  await expect(placement.getByRole('alert')).toHaveCount(0);
  await placement.getByLabel('Memory').selectOption('3');
  await expect(placement).toContainText('with 0.3 CPU');
  await expect(price).toContainText('0.012 USD per hour');
  // The server of the pool, with its free units; nothing outside the pool.
  await expect(placement.getByLabel('Server').locator('option')).toHaveText(['automatic (most free capacity)', 'local · room']);
  expect(await (await buyer.page.request.get('/api/servers')).status()).toBe(403);

  // Created through the API with the same fields the form sends (the form's source editors are covered by compose.spec.ts).
  const created = await buyer.page.request.post('/api/compose-projects', {
    data: {
      name: `${slug}-web`, slug: `${slug}-web`, environment_id: environment, deploy: true, memory_mb: 384,
      source: { kind: 'raw', compose_yaml: 'services:\n  web:\n    image: nginx\n' },
    },
  });
  expect(created.status()).toBe(202);
  const service = (await created.json()).project;
  expect(service.resource_limits).toEqual({ memory_mb: 384, cpu_millis: 300 });
  expect(service.server_id).toBe(LOCAL_SERVER);

  // Quota: 3 of 4 units used. Asking for 2 more warns in the form and is refused by the API.
  await buyer.page.getByRole('button', { name: 'Close' }).click();
  await buyer.page.getByRole('button', { name: 'New service' }).click();
  await expect(price).toContainText('3 of 4 units in use');
  await expect(placement.getByRole('alert')).toContainText('Quota full: your plan has 1 unit left and this asks for 2.');
  const refused = await buyer.page.request.post('/api/compose-projects', {
    data: {
      name: 'second', slug: `${slug}-two`, environment_id: environment, deploy: false, memory_mb: 256,
      source: { kind: 'raw', compose_yaml: 'services:\n  web:\n    image: nginx\n' },
    },
  });
  expect(refused.status()).toBe(409);
  expect((await refused.json()).error).toContain('the plan allows 4 units');
  await placement.getByLabel('Memory').selectOption('1');
  await expect(placement.getByRole('alert')).toHaveCount(0);
  await buyer.page.getByRole('button', { name: 'Close' }).click();

  // Scaling the service: the CPU follows the units, the price is shown, the quota is enforced.
  await buyer.page.getByRole('button', { name: `${slug}-web`, exact: true }).click();
  const limits = buyer.page.getByRole('form', { name: 'Resource limits' });
  await expect(limits.getByLabel('CPU millicores')).toHaveCount(0);
  await expect(limits.getByRole('button', { name: 'Remove limits' })).toHaveCount(0);
  await limits.getByLabel('Memory units').fill('5');
  await expect(limits.getByRole('alert')).toContainText('Quota full: this service can have at most 4 units');
  await limits.getByLabel('Memory units').fill('4');
  await expect(limits.getByRole('status', { name: 'Price preview' })).toContainText('0.016 USD per hour');
  await limits.getByRole('button', { name: 'Save limits' }).click();
  await expect(buyer.page.getByText(/The service is limited to 512 MiB \(4 × 128 MiB, no swap\) and 0\.4 CPU/)).toBeVisible();

  // The customer's usage page: plan, quota, the fee charged for this month.
  await openTab(buyer.page, 'Usage & billing');
  const quota = buyer.page.getByLabel('Plan and quota');
  await expect(quota).toContainText(`Plan ${plan}`);
  await expect(buyer.page.getByLabel('units (128 MiB each): 4 of 4')).toContainText('full');
  await expect(buyer.page.getByLabel('services: 1 of 10')).toBeVisible();
  await expect(quota).toContainText('0.004 USD per unit and hour, plus 5.00 USD per month');
  await expect(buyer.page.getByLabel('Statement', { exact: true })).toContainText('Monthly fee');
  await expect(buyer.page.getByLabel('Statement', { exact: true })).toContainText('5.00 USD');
  await expect(buyer.page.getByRole('status', { name: 'Balance' })).toContainText('5.00 USD owed');
  // Nothing of the reseller's side is shown to a customer.
  await expect(buyer.page.getByRole('heading', { name: 'Customers and revenue' })).toHaveCount(0);

  // --- Back at the reseller: the customer's usage, its statement, a payment, a credit limit.
  await openTab(reseller.page, 'Customers');
  await expect(customerRow).toContainText('4 units · 1 services · 1 projects');
  // The reseller sees its customer's service but not its variables.
  expect((await reseller.page.request.get(`/api/compose-projects/${service.id}`)).status()).toBe(200);
  expect((await reseller.page.request.get(`/api/compose-projects/${service.id}/variables`)).status()).toBe(403);
  await openTab(reseller.page, 'Usage & billing');
  const revenue = reseller.page.getByRole('status', { name: 'Revenue summary' });
  await expect(revenue).toContainText('Revenue 5.00 USD');
  await reseller.page.getByRole('row', { name: new RegExp(customer) }).getByRole('button', { name: 'statement' }).click();
  await expect(reseller.page.getByLabel(`Statement of ${customer}`)).toContainText('Monthly fee');

  await openTab(reseller.page, 'Customers');
  await customerRow.getByRole('button', { name: 'record payment' }).click();
  const payment = reseller.page.getByRole('form', { name: `Record a payment for ${customer}` });
  await payment.getByLabel('Amount').fill('2.50');
  await payment.getByLabel(/Note/).fill('bank transfer');
  await payment.getByRole('button', { name: 'Record' }).click();
  await expect(payment).toHaveCount(0);
  // Owes 2.50 now; a limit of 1.00 blocks new reservations at once.
  reseller.page.once('dialog', (d) => d.accept('1'));
  await customerRow.getByRole('button', { name: 'credit limit' }).click();
  await expect(customerRow).toContainText('over credit limit');
  await buyer.page.reload();
  await expect(buyer.page.getByRole('alert')).toContainText('owes 2.50 USD, above its credit limit of 1.00 USD');
  const blocked = await buyer.page.request.put(`/api/compose-projects/${service.id}/resources`, { data: { memory_mb: 128 } });
  expect(blocked.status(), 'scaling down is still allowed').toBe(200);
  const grow = await buyer.page.request.put(`/api/compose-projects/${service.id}/resources`, { data: { memory_mb: 256 } });
  expect(grow.status()).toBe(409);
  expect((await grow.json()).error).toContain('credit limit');

  // Suspending signs the customer out.
  reseller.page.once('dialog', (d) => d.accept());
  await customerRow.getByRole('button', { name: 'suspend' }).click();
  await expect(customerRow).toContainText('suspended');
  expect((await buyer.page.request.get('/api/projects')).status()).toBe(401);
  await customerRow.getByRole('button', { name: 'resume' }).click();
  await expect(customerRow).not.toContainText('suspended');
  // Without a plan the customer's services would be billed at nothing while the reseller pays wholesale:
  // the "no plan" choice is closed while services run.
  await expect(customerRow.getByLabel(`Plan of ${customer}`).locator('option', { hasText: 'no plan' })).toBeDisabled();
  const unplanned = await reseller.page.request.patch(`/api/customers/${(await (await reseller.page.request.get('/api/customers')).json()).find((a: { username: string }) => a.username === customer).id}`, { data: { plan_id: null } });
  expect(unplanned.status()).toBe(409);

  // An account that still runs something is closed with everything it runs, after its name is typed;
  // leaving the prompt keeps it. The prompt opens after the first delete request is refused, so each
  // dialog is awaited in turn.
  const closeAccount = async (typed: string | null) => {
    const confirm = reseller.page.waitForEvent('dialog');
    const clicked = customerRow.getByRole('button', { name: 'delete' }).click();
    const confirmDialog = await confirm;
    expect(confirmDialog.type()).toBe('confirm');
    const prompt = reseller.page.waitForEvent('dialog');
    await confirmDialog.accept();
    await clicked;
    const promptDialog = await prompt;
    expect(promptDialog.type()).toBe('prompt');
    expect(promptDialog.message()).toContain(`${customer} still has 1 project(s) and 1 service(s)`);
    if (typed === null) await promptDialog.dismiss();
    else await promptDialog.accept(typed);
  };
  await closeAccount(null);
  await expect(customerRow.getByRole('button', { name: 'delete' })).toBeEnabled();
  await expect(customerRow).toBeVisible();
  await expect(reseller.page.getByRole('alert')).toHaveCount(0);
  await closeAccount(customer);
  await expect(reseller.page.getByRole('status')).toContainText(`Closed ${customer} with 1 service(s) and 1 project(s).`);
  await expect(reseller.page.getByRole('row', { name: new RegExp(customer) })).toHaveCount(0);
  expect((await page.request.get(`/api/compose-projects/${service.id}`)).status()).toBe(404);

  expect(reseller.failures).toEqual([]);
  expect(buyer.failures).toEqual([]);
  await buyer.context.close();
  await reseller.context.close();
  await tearDown(page.request, world);
  expect(adminFailures).toEqual([]);
});

test('a one-unit plan sizes the form alike, an admin sees the owner\'s plan, a customer monitors its services', async ({ page, browser }) => {
  const adminFailures = watchForFailures(page);
  await signIn(page);
  const world = await setUp(page.request, 'one');
  const reseller = await sessionOf(browser, world.reseller);
  const planName = `Tiny ${unique('p')}`;
  const plan = await (await reseller.page.request.post('/api/plans', {
    data: { name: planName, max_units: 1, max_services: 5, max_projects: 2, unit_price_micros: 4000, monthly_fee_minor: 0, pool_ids: [world.poolId] },
  })).json();
  const customer = unique('tiny').replace(/-/g, '_');
  const created = await reseller.page.request.post('/api/customers', {
    data: { username: customer, email: `${customer}@example.test`, password: PASSWORD, plan_id: plan.id },
  });
  expect(created.status()).toBe(201);
  const buyer = await sessionOf(browser, customer);
  // The platform's registries and GitHub Apps are closed to a managed account: never asked for.
  const platformRequests: string[] = [];
  buyer.page.on('request', (r) => { if (/\/api\/(registries|github-apps)/.test(r.url())) platformRequests.push(r.url()); });
  const slug = unique('tiny');
  const projectName = `Tiny ${slug}`;
  const project = await (await buyer.page.request.post('/api/projects', { data: { name: projectName, slug } })).json();
  const environment = project.environments[0].id as string;

  // The form: the default of 2 units is capped by the plan, so the one choice is chosen,
  // priced and sent as one unit (state, dropdown, preview and request agree).
  await openTab(buyer.page, 'Services');
  await buyer.page.getByRole('button', { name: 'New service' }).click();
  const form = buyer.page.locator('form.card').filter({ has: buyer.page.getByRole('radiogroup', { name: 'Source' }) });
  await form.getByLabel('Name', { exact: true }).fill(`${slug}-web`);
  await form.getByLabel('Slug').fill(`${slug}-web`);
  await form.getByRole('radio', { name: 'Raw Compose', exact: true }).click();
  await form.getByLabel('Project / environment').selectOption(environment);
  const placement = form.getByRole('group', { name: 'Resources and placement' });
  await expect(placement.getByLabel('Memory').locator('option')).toHaveText(['128 MiB (1 unit)']);
  await expect(placement.getByLabel('Memory')).toHaveValue('1');
  await expect(placement).toContainText('with 0.1 CPU');
  await expect(placement.getByRole('status', { name: 'Price preview' })).toContainText('0.004 USD per hour');
  await expect(placement.getByRole('status', { name: 'Price preview' })).toContainText(`Plan ${planName}: 0 of 1 units in use`);
  await expect(placement.getByRole('alert')).toHaveCount(0);
  await expect(form.getByLabel('Private registry')).toHaveCount(0);
  const response = buyer.page.waitForResponse((r) => r.url().endsWith('/api/compose-projects') && r.request().method() === 'POST');
  await form.getByRole('button', { name: /^Create/ }).click();
  const answer = await response;
  expect(answer.status()).toBe(202);
  expect(JSON.parse(answer.request().postData() ?? '{}').memory_mb).toBe(128);
  const service = (await answer.json()).project;
  expect(service.resource_limits).toEqual({ memory_mb: 128, cpu_millis: 100 });
  await expect(buyer.page.getByRole('heading', { name: new RegExp(`${slug}-web`) })).toBeVisible();
  // The service page has no registry section either.
  await expect(buyer.page.getByRole('heading', { name: 'Resources', exact: true })).toBeVisible();
  await expect(buyer.page.getByRole('heading', { name: 'Registry', exact: true })).toHaveCount(0);
  expect(platformRequests).toEqual([]);

  // The project page: the limit is the service's, shared by its containers, not per container.
  await openTab(buyer.page, 'Projects');
  await buyer.page.getByRole('button', { name: projectName }).click();
  const production = buyer.page.getByRole('tabpanel', { name: 'production environment' });
  await expect(production.getByLabel('Environment totals')).toContainText('reserved 128 MiB (1 unit of 128 MiB)');
  await expect(production.getByLabel('Environment totals')).toContainText('shared by its containers');
  await expect(production.getByRole('row', { name: new RegExp(`${slug}-web`) })).toContainText('128 MiB for the service, shared by its containers');

  // Monitoring for a customer: its own services, no host.
  await openTab(buyer.page, 'Monitoring');
  await expect(buyer.page.getByRole('heading', { name: 'Monitoring' })).toBeVisible();
  await expect(buyer.page.getByLabel('Service', { exact: true })).toHaveValue(service.id);
  await expect(buyer.page.getByRole('heading', { name: 'Server', exact: true })).toHaveCount(0);
  await expect(buyer.page.getByText(/No stored samples for/)).toBeVisible();

  // The template catalogue says what each application needs, and the install form warns below it.
  await openTab(buyer.page, 'Templates');
  const n8n = buyer.page.locator('article.card').filter({ has: buyer.page.getByRole('heading', { name: 'n8n', exact: true }) });
  await expect(n8n).toContainText('2 containers · needs 1 GiB (8 units)');
  await n8n.getByRole('button', { name: 'Install…' }).click();
  const install = buyer.page.locator('form.card').filter({ has: buyer.page.getByRole('heading', { name: 'Install n8n' }) });
  await install.getByLabel('Project / environment').selectOption(environment);
  await expect(install.getByRole('group', { name: 'Resources and placement' }).getByRole('alert').first())
    .toContainText('needs at least 8 units (1 GiB) for its 2 containers');

  // An admin opening the form in the customer's project sees the customer's plan, which is what the server applies.
  await openTab(page, 'Services');
  await page.getByRole('button', { name: 'New service' }).click();
  const adminForm = page.locator('form.card').filter({ has: page.getByRole('radiogroup', { name: 'Source' }) });
  await expect(adminForm.getByRole('group', { name: 'Resources and placement' })).toHaveCount(0);
  await expect(adminForm.getByLabel('Private registry')).toBeVisible();
  await adminForm.getByLabel('Project / environment').selectOption(environment);
  const adminPlacement = adminForm.getByRole('group', { name: 'Resources and placement' });
  await expect(adminPlacement.getByRole('status', { name: 'Price preview' })).toContainText(`Plan ${planName}: 1 of 1 units in use`);
  await expect(adminPlacement.getByRole('alert')).toContainText('Quota full: your plan has 0 units left and this asks for 1.');

  expect(reseller.failures).toEqual([]);
  expect(buyer.failures).toEqual([]);
  await buyer.context.close();
  await reseller.context.close();
  await tearDown(page.request, world);
  expect(adminFailures).toEqual([]);
});

test('two resellers never see each other in the panel', async ({ page, browser }) => {
  await signIn(page);
  const a = await setUp(page.request, 'iso-a');
  // The second pool has no server: its reseller can place nothing, and sees nothing of the first.
  const poolB = await (await page.request.post('/api/pools', { data: { name: `Pool ${unique('iso-b')}` } })).json();
  const resellerB = unique('resb').replace(/-/g, '_');
  const createdB = await (await page.request.post('/api/customers', {
    data: { username: resellerB, email: `${resellerB}@example.test`, password: PASSWORD, account_kind: 'reseller' },
  })).json();
  await page.request.put(`/api/pools/${poolB.id}/resellers/${createdB.id}`, { data: { unit_price_micros: 0 } });

  const first = await sessionOf(browser, a.reseller);
  const planA = await (await first.page.request.post('/api/plans', {
    data: { name: `Plan ${unique('a')}`, max_units: 8, max_services: 5, max_projects: 2, unit_price_micros: 2000, pool_ids: [a.poolId] },
  })).json();
  const customerA = unique('ca').replace(/-/g, '_');
  const createdA = await (await first.page.request.post('/api/customers', {
    data: { username: customerA, email: `${customerA}@example.test`, password: PASSWORD, plan_id: planA.id },
  })).json();
  const slug = unique('iso');
  const projectA = await (await first.page.request.post('/api/projects', { data: { name: `Secret ${slug}`, slug } })).json();

  const second = await sessionOf(browser, resellerB);
  for (const tab of ['Projects', 'Services', 'Customers', 'Usage & billing']) {
    await openTab(second.page, tab);
    await expect(second.page.getByRole('heading', { level: 2 }).first()).toBeVisible();
    await expect(second.page.getByText(new RegExp(`${slug}|${customerA}|${a.reseller}|${a.poolName}`))).toHaveCount(0);
  }
  await openTab(second.page, 'Customers');
  await expect(second.page.getByText('No accounts yet.')).toBeVisible();
  // By id, everything of the first tenant is a refusal.
  const api = second.page.request;
  expect((await api.get(`/api/projects/${projectA.id}`)).status()).toBe(403);
  expect((await api.patch(`/api/customers/${createdA.id}`, { data: { suspended: true } })).status()).toBe(404);
  expect((await api.put(`/api/plans/${planA.id}`, { data: { name: 'x', max_units: 999, max_services: 9, max_projects: 9 } })).status()).toBe(404);
  expect((await api.get(`/api/billing/statement?user_id=${createdA.id}`)).status()).toBe(404);
  expect((await api.get(`/api/billing/summary?reseller_id=${a.resellerId}`)).status()).toBe(404);
  expect((await api.get('/api/pools')).status()).toBe(403);
  expect((await api.get('/api/sites')).status()).toBe(403);
  const own = await (await api.get('/api/pools/available')).json();
  expect(own.pools.map((p: { id: string }) => p.id)).toEqual([poolB.id]);
  // Its own pool has no server: a service cannot be placed, said clearly.
  const projectB = await (await api.post('/api/projects', { data: { name: 'B', slug: unique('b') } })).json();
  const refused = await api.post('/api/compose-projects', {
    data: {
      name: 'web', slug: unique('bweb'), environment_id: projectB.environments[0].id, deploy: false, server_id: LOCAL_SERVER,
      source: { kind: 'raw', compose_yaml: 'services:\n  web:\n    image: nginx\n' },
    },
  });
  expect(refused.status()).toBe(400);

  expect(first.failures).toEqual([]);
  expect(second.failures).toEqual([]);
  await first.context.close();
  await second.context.close();
  await tearDown(page.request, a);
  await tearDown(page.request, { poolId: poolB.id, resellerId: createdB.id });
});
