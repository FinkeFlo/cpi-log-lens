import assert from 'node:assert/strict';
import { startServer } from './server-under-test.mjs';

// The "Copy for LLM" button in the navbar, in a real browser: it copies instructions with the app's own address and
// says so in a toast, on a wide and on a narrow screen.
// CPI_LOG_LENS_URL (default http://127.0.0.1:8080) and PLAYWRIGHT_MODULE (path to playwright's index.mjs).
// SERVER_CMD starts the app under test instead (see server-under-test.mjs).
const server = await startServer();
const baseUrl = server.baseUrl;
const origin = new URL(baseUrl).origin;
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE);
const browser = await chromium.launch({ headless: true });
const context = await browser.newContext({ permissions: ['clipboard-read', 'clipboard-write'] });
const page = await context.newPage();
const problems = [];
page.on('pageerror', error => problems.push(`page error: ${error.message}`));
page.on('console', message => {
  if (message.type() === 'error' && !message.text().includes('404')) problems.push(`console: ${message.text()}`);
});

const button = () => page.getByRole('button', { name: 'Copy for LLM' });
const toast = () => page.locator('.toast').getByText('Instructions for your LLM copied');

async function copy() {
  await page.evaluate(() => navigator.clipboard.writeText(''));
  await button().click();
  await toast().waitFor();
  const text = await page.evaluate(() => navigator.clipboard.readText());
  assert.ok(text.includes(origin), 'the text has the app\'s own address');
  assert.ok(text.includes(`GET ${origin}/api/query/schema`), 'the text says to read the schema first');
  assert.match(text, /available_tenants/, 'the text says where the tenants are');
  await toast().waitFor({ state: 'hidden', timeout: 10_000 });
  return text;
}

try {
  await page.goto(`${baseUrl}/#browse`);
  await page.locator('main h1:visible').waitFor();
  const text = await copy();
  console.log(`Wide screen: ${text.length} characters copied with ${origin}`);

  // The mobile layout: the button stays in the header (outside the collapsed menu), named, and the header fits.
  await page.setViewportSize({ width: 375, height: 812 });
  await button().waitFor({ state: 'visible' });
  const overflow = await page.evaluate(() => {
    const header = document.querySelector('header.navbar');
    return header.scrollWidth - header.clientWidth;
  });
  assert.ok(overflow <= 0, `the header fits on a narrow screen (overflows by ${overflow} px)`);
  await copy();
  console.log('Narrow screen: the button is visible and copies');

  assert.deepEqual(problems, [], 'no script errors in the browser');
  console.log('Copy for LLM (address, schema URL, toast, narrow screen) passed');
} finally {
  await browser.close();
  await server.stop();
}
