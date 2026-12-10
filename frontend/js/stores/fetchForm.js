// The Fetch form's selection (tenants, log types, time range). It lives in a store, not in the
// page component, because the page is created again every time the user comes back to it:
// what was chosen stays chosen until the app is reloaded.
export default {
  tenants: [], // selected tenant ids
  log_types: ['trace', 'http'],
  hours: 24,
  // The selection was set up once (from the saved default or "all tenants"); later visits keep it.
  ready: false,
};
