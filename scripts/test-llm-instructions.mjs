import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';

// The text the "Copy for LLM" button puts on the clipboard (frontend/js/llm-instructions.js): a pure function of the
// app's origin. The LLM reads the tenants itself from the schema (available_tenants).
const source = await readFile(new URL('../frontend/js/llm-instructions.js', import.meta.url));
const { buildLlmInstructions } = await import(`data:text/javascript;base64,${source.toString('base64')}`);

const MAX_LENGTH = 1200;

function check(origin) {
  const text = buildLlmInstructions({ origin });
  const base = origin.replace(/\/+$/, '');
  assert.equal(typeof text, 'string');
  assert.ok(text.length <= MAX_LENGTH, `${text.length} characters, at most ${MAX_LENGTH}`);
  assert.ok(text.includes(base), 'the app\'s own address');
  assert.doesNotMatch(text, new RegExp(`${base.replaceAll('.', '\\.')}//`), 'a trailing slash is not doubled');
  assert.ok(text.includes(`GET ${base}/api/query/schema`), 'read the schema');
  assert.ok(text.indexOf('/api/query/schema') < text.indexOf('POST'), 'the schema comes first');
  assert.ok(text.includes(`POST ${base}/api/query`), 'search with POST /api/query');
  assert.ok(text.includes(`GET ${base}/api/stats`), 'statistics');
  assert.ok(text.includes(`GET ${base}/api/logs`), 'paged list');
  for (const field of ['tenant', 'level', 'iflow', 'grep', 'date_from', 'date_to', 'limit']) {
    assert.match(text, new RegExp(`\\b${field}\\b`), `names the field ${field}`);
  }

  // The tenants come from the schema: three cases.
  assert.match(text, /available_tenants/, 'points to available_tenants');
  assert.match(text, /more than one tenant[^.]*ask the user which tenant/i, 'several: ask the user first');
  assert.match(text, /all tenants/i, 'several: "all tenants" is an option');
  assert.match(text, /omit tenant/i, 'says how to query all tenants');
  assert.match(text, /do not guess/i, 'several: do not guess');
  assert.match(text, /exactly one[^.]*use it/i, 'one: use it');
  assert.match(text, /empty[^.]*add a tenant[^.]*Settings[^.]*fetch/i, 'none: add one under Settings and fetch');

  assert.match(text, /only this API/i, 'only this API');
  assert.match(text, /no other connector or tool/i, 'no other connector or tool');
  assert.match(text, /local/i, 'the data is local');
  assert.match(text, /do not (send|forward)/i, 'the data must not be forwarded');
  assert.match(text, /language the user writes in/i, 'answer in the user\'s language');
  assert.doesNotMatch(text, /\|.*\|/, 'no markdown table');
  assert.doesNotMatch(text, /\*\*|^#|`/m, 'plain text, no markdown');
  return text;
}

const desktop = check('http://127.0.0.1:47831');
check('http://localhost:8080/');
check('https://logs.example.test');
console.log(`LLM instructions passed (${desktop.length} characters)`);
