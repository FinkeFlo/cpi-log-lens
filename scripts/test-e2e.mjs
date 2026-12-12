import assert from 'node:assert/strict';
import { startServer } from './server-under-test.mjs';

// End-to-end check of the main journey in a real browser against a running app:
// fetch demo data, find entries with filters, open one, keep the Fetch selection, read the stats.
// CPI_LOG_LENS_URL (default http://127.0.0.1:8080) and PLAYWRIGHT_MODULE (path to playwright's index.mjs).
// SERVER_CMD starts the app under test instead (see server-under-test.mjs).
const server = await startServer();
const baseUrl = server.baseUrl;
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE);
const browser = await chromium.launch({ headless: true });
const page = await browser.newPage();
const problems = [];
page.on('pageerror', error => problems.push(`page error: ${error.message}`));
page.on('console', message => {
  // A missing optional asset (404) is not what this test is about; script errors are.
  if (message.type() === 'error' && !message.text().includes('404')) problems.push(`console: ${message.text()}`);
});

const rows = () => page.locator('table[aria-label="Log entries"] tbody tr.log-row');
const demoBox = () => page.locator('input[type=checkbox][value="demo"]');

async function open(route, title) {
  await page.goto(`${baseUrl}/#${route}`);
  await page.waitForFunction(expected => document.title === expected, title);
  await page.locator('main h1:visible').waitFor();
}

async function waitForJobEnd() {
  await page.waitForFunction(async () => {
    const response = await fetch('/api/fetch/status');
    return (await response.json()).status !== 'running';
  }, null, { timeout: 60_000, polling: 500 });
}

try {
  // 1. Demo data: the same call as the "Try demo data" button. A job from an earlier step may still
  //    be running; then the demo data is already on its way.
  const demo = await page.request.post(`${baseUrl}/api/demo`);
  assert.ok([200, 409].includes(demo.status()), `demo import accepted (got ${demo.status()})`);
  await open('browse', 'Browse logs | CPI Log Lens');
  await waitForJobEnd();
  const stats = await (await page.request.get(`${baseUrl}/api/stats`)).json();
  assert.ok(stats.total > 0, 'demo data was imported');

  // 2. Browse: the sample is from January 2026, so give the filters a date range.
  await page.locator('#filter-from').fill('2026-01-15T00:00');
  await page.locator('#filter-to').fill('2026-01-16T23:59');
  await rows().first().waitFor();
  assert.ok((await rows().count()) > 0, 'entries are listed');

  await page.locator('#filter-level').selectOption('ERROR');
  await page.waitForFunction(() => {
    const levels = [...document.querySelectorAll('table[aria-label="Log entries"] td[data-label="Level"]')]
      .map(cell => cell.textContent.trim());
    return levels.length > 0 && levels.every(level => level === 'ERROR');
  });
  console.log(`Level filter: ${await rows().count()} entries, all ERROR`);

  await page.locator('#filter-search').fill('timeout');
  await page.waitForFunction(() => {
    const messages = [...document.querySelectorAll('table[aria-label="Log entries"] td[data-label="Message"]')]
      .map(cell => cell.textContent.toLowerCase());
    return messages.every(text => text.includes('timeout'));
  });
  await page.locator('#filter-search').fill('');
  await rows().first().waitFor();

  // 3. The filters are in the address: a reload shows the same list (shareable link).
  assert.match(page.url(), /level=ERROR/, 'the level filter is part of the address');
  await page.reload();
  await rows().first().waitFor();
  assert.equal(await page.locator('#filter-level').inputValue(), 'ERROR', 'a reload keeps the filter');

  // 4. Open an entry: the drawer shows its raw line, Escape closes it.
  await page.locator('table[aria-label="Log entries"] tbody tr button[data-entry-id]').first().click();
  const drawer = page.locator('dialog[aria-labelledby="log-detail-title"]');
  await drawer.waitFor({ state: 'visible' });
  await drawer.getByText('Raw line', { exact: true }).waitFor();
  await page.keyboard.press('Escape');
  await drawer.waitFor({ state: 'hidden' });

  // 5. Fetch: leaving the page keeps the tenant selection (issue #34), and a fetch can be started.
  await open('fetch', 'Fetch logs | CPI Log Lens');
  await demoBox().waitFor();
  await demoBox().setChecked(false);
  await page.reload();
  await demoBox().waitFor();
  assert.equal(await demoBox().isChecked(), false, 'a deselected tenant stays deselected after a reload');
  await demoBox().setChecked(true);
  await page.getByRole('button', { name: 'Start fetch' }).click();
  await waitForJobEnd();
  await page.getByRole('button', { name: 'Reset' }).waitFor();
  console.log('Fetch started from the page and finished');

  // 5b. The entries are the same after fetching the same files again (duplicates are skipped).
  const after = await (await page.request.get(`${baseUrl}/api/stats`)).json();
  assert.equal(after.total, stats.total, 'fetching the same files again adds no duplicates');

  // 6. Stats: the page shows the same total as the API.
  await open('stats', 'Statistics | CPI Log Lens');
  await page.getByText(after.total.toLocaleString('en-US'), { exact: true }).first().waitFor();
  console.log(`Stats show ${after.total.toLocaleString('en-US')} entries, as the API does`);

  assert.deepEqual(problems, [], 'no script errors in the browser');
  console.log('Main journey (demo import, filters, shareable address, entry drawer, fetch selection, stats) passed');
} finally {
  await browser.close();
  await server.stop();
}
