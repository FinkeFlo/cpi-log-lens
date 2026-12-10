import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';

// The Fetch page remembers the form selection in the browser, so a reload (or a second tab)
// does not reset it to "all tenants". Issue #34: a user who had picked a subset could start a
// fetch that silently re-downloaded every tenant, including ones fetched minutes before.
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
const selectionUrl = moduleUrl(await sourceOf('../frontend/js/fetch-selection.js').catch(() => 'export {};'));
const source = (await sourceOf('../frontend/js/pages/fetch.js'))
  .replace("'../api.js'", `'${apiStub}'`)
  .replace("'../events.js'", `'${eventsStub}'`)
  .replace("'../schedules.js'", `'${moduleUrl(await sourceOf('../frontend/js/schedules.js'))}'`)
  .replace("'../states.js'", `'${moduleUrl(await sourceOf('../frontend/js/states.js'))}'`)
  .replace("'../fetch-selection.js'", `'${selectionUrl}'`);
const { default: fetchPage } = await import(moduleUrl(source));
globalThis.setInterval = () => 0; // the page refreshes its schedule list on a timer

// The browser's localStorage outlives the page; everything else starts over on a reload.
const browserStorage = new Map();
globalThis.localStorage = {
  getItem: key => (browserStorage.has(key) ? browserStorage.get(key) : null),
  setItem: (key, value) => browserStorage.set(key, String(value)),
  removeItem: key => browserStorage.delete(key),
};

const tenant = id => ({ id, name: id.toUpperCase() });
const newStores = ids => ({
  tenants: { list: ids.map(tenant), loaded: true },
  fetchJob: { status: 'idle' },
  route: { page: 'fetch' },
  toast: { notify() {} },
});
// One page load: Alpine creates the component and runs init(). $watch callbacks are kept so that
// the test can report a change the way Alpine does.
async function load(stores) {
  const page = Object.defineProperties({}, Object.getOwnPropertyDescriptors(fetchPage()));
  const watchers = new Map();
  page.$store = stores;
  page.$watch = (expression, callback) => watchers.set(expression, callback);
  page.changed = expression => watchers.get(expression)?.();
  await page.init();
  return page;
}
const configure = defaultConfig => {
  Object.assign(globalThis.__api, { defaultConfig, calls: 0 });
  browserStorage.clear();
};

// First load of a browser without a saved default: all tenants are preselected.
configure(null);
let stores = newStores(['dev', 'qas', 'prd']);
let page = await load(stores);
assert.deepEqual(page.form.tenants, ['dev', 'qas', 'prd']);

// The user picks a subset and a time range, then reloads: the choice is still there.
page.form.tenants = ['dev'];
page.changed('form.tenants');
page.form.hours = 6;
page.changed('form.hours');
page = await load(newStores(['dev', 'qas', 'prd']));
assert.deepEqual(page.form.tenants, ['dev'], 'the selection survives a reload');
assert.equal(page.form.hours, 6);
assert.deepEqual(page.form.log_types, ['trace', 'http']);

// Deselecting everything is a choice too; it is not turned back into "all tenants".
page.form.tenants = [];
page.changed('form.tenants');
page = await load(newStores(['dev', 'qas', 'prd']));
assert.deepEqual(page.form.tenants, [], 'an empty selection stays empty');

// "All tenants" is remembered as "all", so a tenant added later is included.
page.form.tenants = ['dev', 'qas', 'prd'];
page.changed('form.tenants');
page = await load(newStores(['dev', 'qas', 'prd', 'sbx']));
assert.deepEqual(page.form.tenants, ['dev', 'qas', 'prd', 'sbx']);

// A tenant that was deleted in the meantime drops out of the remembered selection.
page.form.tenants = ['dev', 'qas'];
page.changed('form.tenants');
page = await load(newStores(['dev', 'prd']));
assert.deepEqual(page.form.tenants, ['dev']);

// Log types are remembered as well.
page.form.log_types = ['http'];
page.changed('form.log_types');
page = await load(newStores(['dev', 'prd']));
assert.deepEqual(page.form.log_types, ['http']);

// What the user chose last wins over the saved default.
configure({ tenants: ['qas'], log_types: ['http'], hours: 48 });
page = await load(newStores(['dev', 'qas', 'prd']));
assert.deepEqual(page.form.tenants, ['qas'], 'a browser without a remembered choice starts from the saved default');
assert.equal(page.form.hours, 48);
page.form.tenants = ['prd'];
page.changed('form.tenants');
page = await load(newStores(['dev', 'qas', 'prd']));
assert.deepEqual(page.form.tenants, ['prd']);

// A saved "all" means every tenant that exists when the page opens.
configure({ tenants: ['all'], log_types: ['trace'], hours: 24 });
page = await load(newStores(['dev', 'qas']));
assert.deepEqual(page.form.tenants, ['dev', 'qas']);

// Garbage in the storage (older version, hand-edited) is ignored; the unparsable one is logged as a warning.
const warn = console.warn;
console.warn = () => {};
for (const value of ['{', 'null', '"x"', '{"tenants":"dev"}', '{"tenants":[1],"hours":"x"}']) {
  configure(null);
  browserStorage.set('cpi-log-lens-fetch-selection', value);
  page = await load(newStores(['dev', 'qas']));
  assert.deepEqual(page.form.tenants, ['dev', 'qas'], `unusable stored value ${value} is ignored`);
}

console.warn = warn;

// Tenants that load after the page opened are picked up.
configure(null);
stores = newStores([]);
stores.tenants.loaded = false;
page = await load(stores);
assert.deepEqual(page.form.tenants, []);
assert.equal(browserStorage.size, 0, 'nothing is saved before the tenants are known');
stores.tenants.list = [tenant('dev'), tenant('qas')];
stores.tenants.loaded = true;
page.selectTenants();
assert.deepEqual(page.form.tenants, ['dev', 'qas']);

console.log('Fetch selection is remembered across reloads: subset, empty, all, deleted tenants, saved default, bad data');
