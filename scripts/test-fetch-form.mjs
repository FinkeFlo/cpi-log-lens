import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';

// The Fetch page keeps its tenant selection when the user leaves the page and comes back.
// (Issue #34: every visit reset the selection to all tenants, so a later "Start fetch" could
// fetch tenants the user had deliberately left out.)
const moduleUrl = source => `data:text/javascript;base64,${Buffer.from(source).toString('base64')}`;
const sourceOf = path => readFile(new URL(path, import.meta.url), 'utf8');
globalThis.__api = { defaultConfig: null, calls: 0 };
const apiStub = moduleUrl(`
  export const api = {
    fetch: { defaultConfig: async () => { globalThis.__api.calls += 1; return globalThis.__api.defaultConfig; } },
    schedules: { list: async () => [] },
  };
`);
const eventsStub = moduleUrl(`
  export const LOGS_CHANGED = 'logs-changed';
  export const OPEN_TENANT_MODAL = 'open-tenant-modal';
  export const emit = () => {};
`);
const source = (await sourceOf('../frontend/js/pages/fetch.js'))
  .replace("'../api.js'", `'${apiStub}'`)
  .replace("'../events.js'", `'${eventsStub}'`)
  .replace("'../schedules.js'", `'${moduleUrl(await sourceOf('../frontend/js/schedules.js'))}'`)
  .replace("'../states.js'", `'${moduleUrl(await sourceOf('../frontend/js/states.js'))}'`);
const { default: fetchPage } = await import(moduleUrl(source));
const { default: fetchForm } = await import(moduleUrl(await sourceOf('../frontend/js/stores/fetchForm.js')));
globalThis.setInterval = () => 0; // the page refreshes its schedule list on a timer

const tenant = id => ({ id, name: id.toUpperCase() });
const newStores = ids => ({
  tenants: { list: ids.map(tenant), loaded: true },
  fetchForm: structuredClone(fetchForm),
  fetchJob: { status: 'idle' },
  route: { page: 'fetch' },
  toast: { notify() {} },
});
// One visit to the page: Alpine creates the component again, with the stores kept from before.
async function visit(stores) {
  const page = Object.defineProperties({}, Object.getOwnPropertyDescriptors(fetchPage()));
  page.$store = stores;
  page.$watch = () => {};
  await page.init();
  return page;
}
const reset = defaultConfig => Object.assign(globalThis.__api, { defaultConfig, calls: 0 });

// First visit without a saved default: all tenants are preselected.
reset(null);
let stores = newStores(['dev', 'qas', 'prd']);
let page = await visit(stores);
assert.deepEqual(page.form.tenants, ['dev', 'qas', 'prd']);

// The user picks a subset, leaves, and comes back: the subset is still selected.
page.form.tenants = ['dev'];
page.form.hours = 6;
page = await visit(stores);
assert.deepEqual(page.form.tenants, ['dev'], 'the selection survives leaving the page');
assert.equal(page.form.hours, 6);
assert.equal(globalThis.__api.calls, 1, 'the saved default is read once, not on every visit');
page = await visit(stores);
assert.deepEqual(page.form.tenants, ['dev']);

// Deselecting everything is a choice too; it is not turned back into "all tenants".
page.form.tenants = [];
page = await visit(stores);
assert.deepEqual(page.form.tenants, [], 'an empty selection stays empty');

// A tenant that was deleted in the meantime drops out of the selection.
page.form.tenants = ['dev', 'qas'];
stores.tenants.list = [tenant('dev'), tenant('prd')];
page = await visit(stores);
assert.deepEqual(page.form.tenants, ['dev'], 'deleted tenants are removed from the selection');

// A saved default is applied on the first visit: a list of tenants ...
reset({ tenants: ['qas'], log_types: ['http'], hours: 48 });
stores = newStores(['dev', 'qas', 'prd']);
page = await visit(stores);
assert.deepEqual(page.form.tenants, ['qas']);
assert.deepEqual(page.form.log_types, ['http']);
assert.equal(page.form.hours, 48);
// ... and the user's change after that wins on the next visit.
page.form.tenants = ['prd'];
page = await visit(stores);
assert.deepEqual(page.form.tenants, ['prd']);

// A saved "all" means every tenant, including the ones that exist when the page opens.
reset({ tenants: ['all'], log_types: ['trace'], hours: 24 });
stores = newStores(['dev', 'qas']);
page = await visit(stores);
assert.deepEqual(page.form.tenants, ['dev', 'qas']);
assert.deepEqual(page.tenantSelection(page.form.tenants), ['all']);

// Tenants that load after the page opened are picked up (selection not set up yet).
reset(null);
stores = newStores([]);
stores.tenants.loaded = false;
page = await visit(stores);
assert.deepEqual(page.form.tenants, []);
stores.tenants.list = [tenant('dev'), tenant('qas')];
stores.tenants.loaded = true;
page.selectTenants();
assert.deepEqual(page.form.tenants, ['dev', 'qas']);

console.log('Fetch form selection survives leaving the page, empty and deleted tenants, saved defaults passed');
