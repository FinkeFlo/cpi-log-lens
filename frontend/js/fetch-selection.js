// What the user last chose on the Fetch form (tenants, log types, time range), kept in this
// browser so that a reload or a second tab does not start from "all tenants" again.
const STORAGE_KEY = 'cpi-log-lens-fetch-selection';
const LOG_TYPES = ['trace', 'http'];

const strings = value => Array.isArray(value) && value.every(item => typeof item === 'string');

/** The remembered selection { tenants, log_types, hours }, or null when there is none or it is unusable. */
export function loadSelection() {
  try {
    const stored = JSON.parse(localStorage.getItem(STORAGE_KEY));
    if (!stored || typeof stored !== 'object') return null;
    const { tenants, log_types: logTypes, hours } = stored;
    if (!strings(tenants) || !strings(logTypes) || !logTypes.every(type => LOG_TYPES.includes(type))) return null;
    if (!Number.isInteger(hours) || hours < 0) return null;
    return { tenants, log_types: logTypes, hours };
  } catch (error) {
    console.warn('The remembered Fetch selection is unavailable:', error);
    return null;
  }
}

export function saveSelection({ tenants, log_types: logTypes, hours }) {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify({ tenants, log_types: logTypes, hours }));
  } catch (error) {
    console.warn('The Fetch selection could not be remembered:', error);
  }
}
