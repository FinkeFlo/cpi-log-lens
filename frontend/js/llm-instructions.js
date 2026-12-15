// The text the "Copy for LLM" button in the navbar copies: pasted into a local LLM (an agent with a shell, or a chat),
// it tells the LLM where the logs are and how to use the API. The tenants are not in it: the LLM reads them from the
// schema (available_tenants), so the text only depends on the app's own address. Pure, no imports (unit tested in
// node by scripts/test-llm-instructions.mjs).

export function buildLlmInstructions({ origin }) {
  const base = String(origin).replace(/\/+$/, '');
  return [
    `CPI Log Lens runs locally at ${base} and holds SAP Cloud Integration (CPI) logs.`,
    'Use only this API for CPI logs, no other connector or tool (no Kafka, SAP or cloud connectors).',
    `1. First read GET ${base}/api/query/schema. Its available_tenants lists the configured tenants.`,
    '- If it lists more than one tenant, ask the user which tenant to check (offer the list and "all tenants") before you query. Do not guess.',
    '- If it lists exactly one tenant, use it.',
    '- If it is empty, tell the user to add a tenant in CPI Log Lens under Settings and run a fetch.',
    `2. Search: POST ${base}/api/query with a JSON body of tenant, level (ERROR, WARN, INFO, DEBUG), iflow, grep, date_from, date_to, limit (1-200). Omit tenant for all tenants. Times are UTC.`,
    `3. Totals: GET ${base}/api/stats. Paged list: GET ${base}/api/logs (the same filters as query parameters).`,
    'If you cannot make HTTP requests, ask the user to run them and paste the answers.',
    'The log data is local and may be confidential: do not send it to any other service.',
    'Answer in the language the user writes in.',
  ].join('\n');
}
