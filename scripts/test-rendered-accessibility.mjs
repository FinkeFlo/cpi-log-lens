import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { startServer } from './server-under-test.mjs';

// CPI_LOG_LENS_URL (default http://127.0.0.1:8080), PLAYWRIGHT_MODULE and AXE_CORE_PATH; SERVER_CMD starts the app
// under test instead (see server-under-test.mjs).
const server = await startServer();
const baseUrl = server.baseUrl;
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE);
const axeSource = await readFile(process.env.AXE_CORE_PATH, 'utf8');
const browser = await chromium.launch({ headless: true });
const page = await browser.newPage();
let auditScheduleId;
let auditTenantId;

async function audit(state) {
  const result = await page.evaluate(async () => window.axe.run(document));
  const critical = result.violations.filter(violation => violation.impact === 'critical');
  assert.deepEqual(
    critical.map(({ id, help, nodes }) => ({ id, help, nodes: nodes.length })),
    [],
    `${state} has no critical axe-core violations`,
  );
  const lower = result.violations.filter(violation => violation.impact !== 'critical');
  console.log(
    `${state}: 0 critical axe-core findings${lower.length ? `; lower impact: ${lower.map(item => `${item.id} (${item.impact}, ${item.nodes.length})`).join(', ')}` : ''}`,
  );
}

// The pages are audited with entries in them (the first one opens the drawer): a fresh app gets the demo data.
async function ensureEntries() {
  const stats = await (await page.request.get(`${baseUrl}/api/stats`)).json();
  if (stats.total > 0) return;
  const demo = await page.request.post(`${baseUrl}/api/demo`);
  assert.ok([200, 409].includes(demo.status()), `demo import accepted (got ${demo.status()})`);
  // Over the API, not in the page: the app reads the tenants when it first loads, which must be after the one below.
  for (let waited = 0; waited < 60_000; waited += 500) {
    const job = await (await page.request.get(`${baseUrl}/api/fetch/status`)).json();
    if (job.status !== 'running') break;
    await new Promise(resolve => setTimeout(resolve, 500));
  }
  const after = await (await page.request.get(`${baseUrl}/api/stats`)).json();
  assert.ok(after.total > 0, 'demo data was imported');
}

async function openRoute(route, title) {
  await page.goto(`${baseUrl}/#${route}`);
  await page.waitForFunction(expected => document.title === expected, title);
  await page.locator('main h1:visible').waitFor();
  if (!(await page.evaluate(() => Boolean(window.axe)))) {
    await page.addScriptTag({ content: axeSource });
  }
}

async function openDialog(buttonName, dialogSelector, state, exact = false) {
  const trigger = typeof buttonName === 'string'
    ? page.getByRole('button', { name: buttonName, exact })
    : buttonName;
  await trigger.click();
  const dialog = page.locator(dialogSelector);
  await dialog.waitFor({ state: 'visible' });
  await audit(state);
  return { dialog, trigger };
}

async function dismissWithEscape(dialog, trigger) {
  await page.keyboard.press('Escape');
  await dialog.waitFor({ state: 'hidden' });
  await page.waitForFunction(element => document.activeElement === element, await trigger.elementHandle());
}

try {
  await ensureEntries();
  auditTenantId = `axe-${Date.now().toString(36)}`;
  const tenantResponse = await page.request.post(`${baseUrl}/api/tenants`, {
    data: {
      id: auditTenantId,
      name: `Axe audit ${auditTenantId}`,
      api_url: 'https://example.invalid',
      oauth_url: 'https://example.invalid/token',
      client_id: 'axe-audit-client',
      client_secret: 'axe-audit-secret',
    },
  });
  assert.equal(tenantResponse.status(), 201, await tenantResponse.text());

  const scheduleResponse = await page.request.post(`${baseUrl}/api/schedules`, {
    data: {
      name: `Accessibility audit ${Date.now()}`,
      tenants: [auditTenantId],
      log_types: ['trace'],
      hours: 0,
      interval_minutes: 60,
      enabled: false,
    },
  });
  assert.equal(scheduleResponse.status(), 201, await scheduleResponse.text());
  auditScheduleId = (await scheduleResponse.json()).id;

  await openRoute('browse', 'Browse logs | CPI Log Lens');
  await audit('Browse');
  const firstEntry = page.locator('table[aria-label="Log entries"] tbody tr button[data-entry-id]').first();
  const { dialog: entryDialog, trigger: entryTrigger } = await openDialog(
    firstEntry,
    'dialog[aria-labelledby="log-detail-title"]',
    'Browse / log entry drawer',
  );
  await entryDialog.getByText('Raw line', { exact: true }).waitFor();
  await dismissWithEscape(entryDialog, entryTrigger);
  console.log('Log entry drawer opens from its row, passes axe-core, and Escape restores focus to the row');

  await openRoute('fetch', 'Fetch logs | CPI Log Lens');
  await audit('Fetch');
  const { dialog: scheduleDialog, trigger: scheduleTrigger } = await openDialog(
    'New schedule',
    'dialog[aria-labelledby="schedule-dialog-title"]',
    'Fetch / new schedule dialog',
  );
  await page.getByRole('heading', { name: 'New schedule' }).click();
  await scheduleDialog.waitFor({ state: 'visible' });
  await page.mouse.click(8, Math.floor((await page.evaluate(() => innerHeight)) / 2));
  await scheduleDialog.waitFor({ state: 'hidden' });
  await page.waitForFunction(
    element => document.activeElement === element,
    await scheduleTrigger.elementHandle(),
  );
  console.log('Native dialog backdrop click closes without dismissing on content clicks and restores focus');

  const { dialog: deleteScheduleDialog, trigger: deleteScheduleTrigger } = await openDialog(
    'Delete schedule',
    'dialog[aria-labelledby="delete-schedule-dialog-title"]',
    'Fetch / delete schedule dialog',
  );
  await dismissWithEscape(deleteScheduleDialog, deleteScheduleTrigger);

  await openRoute('stats', 'Statistics | CPI Log Lens');
  await audit('Stats');

  await openRoute('settings', 'Settings | CPI Log Lens');
  await audit('Settings');
  const { dialog: tenantDialog, trigger: tenantTrigger } = await openDialog(
    'Add tenant',
    'dialog[aria-labelledby="tenant-dialog-title"]',
    'Settings / add tenant dialog',
  );
  await dismissWithEscape(tenantDialog, tenantTrigger);

  const tenantRow = page.getByText(auditTenantId, { exact: true }).locator('xpath=../../..');
  const { dialog: deleteTenantDialog, trigger: deleteTenantTrigger } = await openDialog(
    tenantRow.getByRole('button', { name: 'Delete', exact: true }),
    'dialog[aria-labelledby="delete-tenant-dialog-title"]',
    'Settings / delete tenant dialog',
  );
  await dismissWithEscape(deleteTenantDialog, deleteTenantTrigger);

  const { dialog: clearDialog, trigger: clearTrigger } = await openDialog(
    'Clear database',
    'dialog[aria-labelledby="clear-database-dialog-title"]',
    'Settings / clear database dialog',
  );
  await dismissWithEscape(clearDialog, clearTrigger);

  const { dialog: cleanupDialog, trigger: cleanupTrigger } = await openDialog(
    'Delete old entries',
    'dialog[aria-labelledby="cleanup-dialog-title"]',
    'Settings / cleanup dialog',
  );
  await dismissWithEscape(cleanupDialog, cleanupTrigger);

  await page.setViewportSize({ width: 390, height: 844 });
  await openRoute('browse', 'Browse logs | CPI Log Lens');
  const menu = page.getByRole('button', { name: 'Menu', exact: true });
  await menu.click();
  await page.getByRole('button', { name: 'Close', exact: true }).waitFor();
  await page.getByRole('button', { name: 'Close', exact: true }).click();
  await page.getByRole('button', { name: 'Menu', exact: true }).waitFor();
  console.log('Mobile navigation accessible names match visible Menu and Close labels');
} finally {
  if (auditScheduleId) {
    const response = await page.request.delete(`${baseUrl}/api/schedules/${auditScheduleId}`);
    assert.equal(response.status(), 200, await response.text());
  }
  if (auditTenantId) {
    const response = await page.request.delete(`${baseUrl}/api/tenants/${auditTenantId}`);
    assert.equal(response.status(), 200, await response.text());
  }
  await browser.close();
  await server.stop();
}
