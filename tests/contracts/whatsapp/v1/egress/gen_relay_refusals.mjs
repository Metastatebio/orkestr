// Differential fixture for apps/server/src/whatsapp/egress/refusals.rs.
//
// Runs the pinned scoped relay refusal decision of
// whatsapp-scoped-relay-remote.js (definiteRefusal, scopedRelayInputMaxAgeMs,
// inputExpired and the reason and text lines of the forward's catch block) on
// synthetic forward failures with an injected clock, and records each outcome
// in relay_refusals.json. The module's storage imports are not part of every
// checkout, so the generator compiles the pinned function and line sources
// alone and fails if any of them changed.
//
//   node gen_relay_refusals.mjs <legacy connectors dir> [--check]
//
// --check regenerates in memory and fails on any byte difference.
import assert from 'node:assert/strict';
import { readFile, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const args = process.argv.slice(2);
const check = args.includes('--check');
const [legacyRoot] = args.filter(arg => arg !== '--check');
assert(legacyRoot, 'usage: node gen_relay_refusals.mjs <legacy connectors dir> [--check]');
const sourcePath = resolve(legacyRoot, 'packages/connectors/src/whatsapp-scoped-relay-remote.js');
const source = await readFile(sourcePath, 'utf8');

const block = (pattern, what) => {
  const found = source.match(pattern)?.[0];
  assert(found, `${what} not found in the pinned relay`);
  return found;
};
const definiteSource = block(/^function definiteRefusal\(error\) \{\n[\s\S]*?\n\}$/m, 'definiteRefusal');
const defaultSource = block(/^const defaultRelayInputMaxAgeMs = .*;$/m, 'defaultRelayInputMaxAgeMs');
const maxAgeSource = block(/^export function scopedRelayInputMaxAgeMs\(env = process\.env\) \{\n[\s\S]*?\n\}$/m,
  'scopedRelayInputMaxAgeMs').replace(/^export /, '');
const expiredSource = block(/^function inputExpired\(message, env, now = Date\.now\(\)\) \{\n[\s\S]*?\n\}$/m, 'inputExpired');
const lines = [
  'const definite = definiteRefusal(error);',
  'const expired = !definite && inputExpired(message, env);',
  'const failure = /^[a-z0-9_:-]{1,120}$/i.test(String(error?.message || "")) ? error.message : "remote_runtime_request_failed";',
  'const reason = expired ? `remote_runtime_input_expired:${Number(error?.statusCode || 0) || "unavailable"}` : failure;',
  'if (!definite && !expired) throw statusError("scoped_relay_remote_unavailable", 502);',
  'text: `The Rust runtime did not accept this message (${reason}). It was not run.`,',
];
for (const line of lines) assert(source.includes(line), `forward catch block changed: ${line}`);

const NOW = Date.parse('2026-12-19T10:00:00.000Z');
const realNow = Date.now;
Date.now = () => NOW;
const statusError = (code, statusCode) => Object.assign(new Error(code), { statusCode });
const decide = new Function('statusError', `${definiteSource}
${defaultSource}
${maxAgeSource}
${expiredSource}
return {
  maxAge: scopedRelayInputMaxAgeMs,
  forward(error, message, env) {
    try {
      ${lines.slice(0, 5).join('\n      ')}
      return { reason, ${lines[5].replace(/,$/, '')} };
    } catch (thrown) {
      return { retry: thrown.message, status: thrown.statusCode };
    }
  },
};`)(statusError);

const STATUSES = [null, 0, 400, 401, 403, 404, 408, 409, 410, 413, 422, 425, 429, 451, 499, 500, 502, 503];
const MESSAGES = ['participant_not_allowed', 'member_not_permitted', 'input_scope', 'ineligible_input',
  'text_only_binding', 'invalid_text', 'remote_runtime_request_failed:503', 'A-Z_09:-', '', 'Bad request',
  'a'.repeat(120), 'a'.repeat(121), 'ſ_long_s', 'K_kelvin', 'tab\there', 'line\nbreak', 'ünïcode'];
// Age in ms before NOW; null is an unparsable creation time.
const AGES = [0, 60_000, 1_799_999, 1_800_000, 1_800_001, 86_400_000, null];
const ENVS = [null, '', '0', '59999', '60000', ' 60000 ', '0x1d4c0', '6e4', '1e9', 'abc', 'Infinity', '-60000',
  '120000.5', '\t90000\n', '0b1111010100110000000'];

const forward = [];
for (const status of STATUSES) {
  for (const message of MESSAGES) {
    for (const age of AGES) {
      const error = Object.assign(new Error(message), status === null ? {} : { statusCode: status });
      const createdAt = age === null ? 'not a date' : new Date(NOW - age).toISOString();
      const outcome = decide.forward(error, { createdAt }, {});
      forward.push({ status, message, age_ms: age, outcome });
    }
  }
}
// A configured age limit changes only which transient failures expire.
for (const env of ENVS.filter(value => value !== null)) {
  for (const age of [60_000, 90_001, 1_800_001]) {
    const error = Object.assign(new Error('binding_disabled'), { statusCode: 503 });
    const createdAt = new Date(NOW - age).toISOString();
    forward.push({ status: 503, message: 'binding_disabled', age_ms: age, env,
      outcome: decide.forward(error, { createdAt }, { ORKESTR_REMOTE_RELAY_INPUT_MAX_AGE_MS: env }) });
  }
}
const maxAge = ENVS.map(env => ({ env, ms: decide.maxAge(env === null ? {} : { ORKESTR_REMOTE_RELAY_INPUT_MAX_AGE_MS: env }) }));
Date.now = realNow;

const fixture = {
  about: 'Pinned scoped relay refusal decision; generated by gen_relay_refusals.mjs. Do not edit.',
  now: new Date(NOW).toISOString(),
  max_age: maxAge,
  forward,
};
const text = `${JSON.stringify(fixture, null, 1)}\n`;
const target = fileURLToPath(new URL('relay_refusals.json', import.meta.url));
if (check) {
  const committed = await readFile(target, 'utf8');
  assert.equal(committed, text, 'relay_refusals.json differs from the pinned relay');
  console.log(`relay_refusals.json matches (${forward.length} forward cases, ${maxAge.length} age limits)`);
} else {
  await writeFile(target, text);
  console.log(`wrote relay_refusals.json (${forward.length} forward cases, ${maxAge.length} age limits)`);
}
