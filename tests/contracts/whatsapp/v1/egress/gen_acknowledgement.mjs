// Differential fixture for core/server/src/whatsapp/egress/acknowledgement.rs.
//
// Runs the pinned relay acknowledgement code on synthetic inputs and records
// acknowledgement.json:
// - acknowledgement-language.js: detectLanguage, acknowledgementLanguage,
//   acknowledgementText;
// - scoped-acknowledgement-activity.js: acknowledgementActivity for a
//   delegated thread over scripted V1 input-activity answers;
// - scoped-group-acknowledgements.js: createScopedAcknowledgements under a
//   fake clock and fake timers, with scripted run activity, real sends and
//   NO_REPLY marks, recording every check, send and timer.
//
//   node gen_acknowledgement.mjs <legacy connectors dir> [--check]
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { readFile, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { fileURLToPath, pathToFileURL } from 'node:url';

const args = process.argv.slice(2);
const check = args.includes('--check');
const [legacyRoot] = args.filter(arg => arg !== '--check');
assert(legacyRoot, 'usage: node gen_acknowledgement.mjs <legacy connectors dir> [--check]');
const source = name => pathToFileURL(resolve(legacyRoot, 'packages/connectors/src', name));
const language = await import(source('acknowledgement-language.js'));
const { acknowledgementActivity } = await import(source('scoped-acknowledgement-activity.js'));
const { createScopedAcknowledgements, ACKNOWLEDGEMENT_FALLBACK_MS } = await import(source('scoped-group-acknowledgements.js'));

const key = value => crypto.createHash('sha256').update(value).digest('hex');

// Language detection and wording.
const TEXTS = [
  '', '   ', '﻿', 'ok', 'Ok thanks', 'Can you please check the logs?', 'Bunu bir kontrol eder misin lütfen',
  'Kannst du das bitte prüfen? Danke', 'Send it to Ayşe', 'Ayşe ve Ali geldi', 'Straße', 'Größe ändern bitte',
  'İstanbul', 'ISTANBUL için', 'Ich und du', 'the the the', 've ve', 'und und und the', 'yes ja evet',
  'çok güzel', 'şşş', 'ğ ş ı', 'ßä ßä', 'DAS IST GUT', 'Was ist das', 'what is this ne', 'hello merhaba hallo',
  'Ünïcødé wörds', 'ok ok ok ok', 'naïve café', 'é combined', 'ΣΑΣ the and', 'mi mı mu mü',
  '123 456 the 789 and', 'the_and is', 'you are here', 'Ich bin hier, aber du nicht', 'teşekkürler abi',
  'Şimdi değil', 'Thanks! Will do.', 'Bitte, danke', 'dans le jardin', 'IŞIK', 'äää', 'ä', 'Ä Ä Ä und',
];
const languageCases = TEXTS.map(text => ({ text, detected: language.detectLanguage(text) }));
const GROUP_LANGUAGES = [undefined, 'tr', 'fr', 'de'];
const POLICIES = [
  { text: 'Got it, on it.', queuedText: 'Got it, queued.', language: 'en' },
  { text: 'Tamam, bakıyorum.', language: 'tr' },
  { text: 'Configured text' },
  { text: 'Ich schaue.', queuedText: 'Wartet.', language: 'de' },
];
const wordingCases = [];
for (const body of ['', 'Can you please check this?', 'Bunu kontrol eder misin lütfen', 'Kannst du das bitte machen', 'ok'])
  for (const groupLanguage of GROUP_LANGUAGES)
    for (const [policyIndex, policy] of POLICIES.entries()) {
      const lang = language.acknowledgementLanguage({ body }, groupLanguage === undefined ? {} : { language: groupLanguage }, policy);
      wordingCases.push({ body, groupLanguage: groupLanguage ?? null, policy: policyIndex, lang,
        active: language.acknowledgementText(policy, lang, 'active'),
        queued: language.acknowledgementText(policy, lang, 'queued') });
    }

// Activity of a delegated thread.
const NOW = 1_800_000_000_000;
const activityCases = [];
const remoteBinding = { remoteThreadId: 'remote-1' };
for (const own of ['none', 'no_reply', 'delivered', 'delivered_blank', 'delivered_no_ids', 'pending'])
  for (const answer of [
    { ok: true, supported: true, phase: 'running', active: true, observedAtMs: NOW - 1000 },
    { ok: true, supported: true, phase: 'running', active: true, observedAtMs: NOW - 6000 },
    { ok: true, supported: true, phase: 'running', active: false, observedAtMs: NOW - 1000 },
    { ok: true, supported: true, phase: 'queued', active: false },
    { ok: true, supported: false, phase: 'queued', active: false },
    { ok: true, supported: true, phase: 'completed', active: false, finalReady: true, observedAtMs: NOW },
    { ok: true, supported: true, phase: 'running', active: true, fastReady: true, observedAtMs: NOW },
    { ok: false },
    { ok: true, supported: true, phase: 'running', active: true, observedAtMs: NOW + 1, publicMessageId: 'other' },
  ]) activityCases.push({ own, answer });
for (const c of activityCases) {
  const messages = {
    none: [],
    no_reply: [{ parentMessageId: 'msg-1', role: 'assistant', text: ' NO_REPLY ' }],
    delivered: [{ parentMessageId: 'msg-1', role: 'assistant', text: 'Done', deliveryState: 'delivered', whatsappMessageIds: ['w1'] }],
    delivered_blank: [{ parentMessageId: 'msg-1', role: 'assistant', text: '  ', deliveryState: 'delivered', whatsappMessageIds: ['w1'] }],
    delivered_no_ids: [{ parentMessageId: 'msg-1', role: 'assistant', text: 'Done', deliveryState: 'delivered', whatsappMessageIds: [] }],
    pending: [{ parentMessageId: 'msg-1', role: 'assistant', text: 'Done', deliveryState: 'pending' }],
  }[c.own];
  const api = async () => ({ publicThreadId: 'thread-1', publicMessageId: 'msg-1', ...c.answer });
  c.result = await acknowledgementActivity({ api, group: { threadId: 'thread-1' }, thread: { binding: remoteBinding },
    route: { message_id: 'msg-1' }, messages, now: () => NOW });
}

// Configuration refusals.
const configCases = [];
for (const [name, policy] of [
  ['valid', { text: 'ok', since: '2026-01-01T00:00:00Z' }],
  ['blank_text', { text: ' \n', since: '2026-01-01T00:00:00Z' }],
  ['bom_text', { text: '﻿', since: '2026-01-01T00:00:00Z' }],
  ['long_text', { text: 'x'.repeat(501), since: '2026-01-01T00:00:00Z' }],
  ['text_at_limit', { text: '😀'.repeat(250), since: '2026-01-01T00:00:00Z' }],
  ['text_over_limit_units', { text: '😀'.repeat(251), since: '2026-01-01T00:00:00Z' }],
  ['blank_queued', { text: 'ok', queuedText: ' ', since: '2026-01-01T00:00:00Z' }],
  ['bad_language', { text: 'ok', language: 'fr', since: '2026-01-01T00:00:00Z' }],
  ['good_language', { text: 'ok', language: 'tr', since: '2026-01-01T00:00:00Z' }],
]) {
  let error = null;
  try {
    createScopedAcknowledgements({ config: { acknowledgement: policy }, db: new DatabaseSync(':memory:') });
  } catch (caught) { error = caught.message; }
  configCases.push({ name, policy, error });
}

// Timing under a fake clock.
async function simulate(scenario) {
  let clock = scenario.start;
  const timers = new Map();
  let nextTimer = 1;
  const realSetTimeout = globalThis.setTimeout, realClearTimeout = globalThis.clearTimeout;
  globalThis.setTimeout = (fn, delay) => { const id = nextTimer++; timers.set(id, { at: clock + Math.max(0, delay), fn }); return id; };
  globalThis.clearTimeout = id => { timers.delete(id); };
  const events = [];
  try {
    const db = new DatabaseSync(':memory:');
    db.exec("CREATE TABLE replies(id TEXT PRIMARY KEY, state TEXT NOT NULL); CREATE TABLE reply_receipts(id TEXT PRIMARY KEY, ids TEXT NOT NULL); CREATE TABLE reply_sent_text(provider_id TEXT PRIMARY KEY, request_id TEXT, text TEXT, sent_at TEXT);");
    const inbox = new DatabaseSync(':memory:');
    inbox.exec('CREATE TABLE group_input_author(id TEXT PRIMARY KEY)');
    for (const input of scenario.inputs) if (!input.owner) inbox.prepare('INSERT INTO group_input_author VALUES(?)').run(input.id);
    const groups = new Map(scenario.groups.map(group => [group.chatId, group]));
    const at = ms => new Date(scenario.start + ms).toISOString();
    const inputs = scenario.inputs.map(input => ({ id: input.id, chat_id: input.chat, created_at: at(input.at), body: input.body }));
    const activityAt = (id, time) => {
      let value = null;
      for (const step of scenario.activity[id] || []) if (time - scenario.start >= step.from) value = step.value;
      return value;
    };
    let sendFailures = scenario.sendFailures || 0;
    const acks = createScopedAcknowledgements({
      config: { acknowledgement: scenario.policy, forwardProgressUpdates: scenario.forwardProgressUpdates },
      inbox, db, groups, now: () => clock, key, serial: async (_, fn) => fn(), blocked: () => false,
      inspect: async input => {
        const value = activityAt(input.id, clock);
        events.push({ at: clock - scenario.start, check: input.id, value: value ?? 'idle' });
        if (value === 'covered') return { active: false, covered: true, reason: 'native_output_ready' };
        if (value === 'queued') return { active: false, queued: true };
        if (value === 'active') return { active: true };
        return { active: false };
      },
      send: async request => {
        events.push({ at: clock - scenario.start, send: request.parentId, text: request.text,
          requestIsKey: request.requestId === `reply:${key(`${request.parentId}:acknowledgement:v1`)}` });
        if (sendFailures > 0) { sendFailures--; return { ok: false }; }
        return { ok: true, ids: [`provider-${events.length}`] };
      },
      log: () => {},
    });
    const marks = [...(scenario.marks || [])];
    // The relay passes every journal input to schedule on each 3 s tick.
    for (let tick = scenario.start; tick <= scenario.start + scenario.until; tick += 3000) {
      while (true) {
        const due = [...timers.entries()].filter(([, timer]) => timer.at <= tick).sort((a, b) => a[1].at - b[1].at || a[0] - b[0]);
        if (!due.length) break;
        const [id, timer] = due[0];
        timers.delete(id);
        clock = timer.at;
        await timer.fn();
        await new Promise(resolveTick => realSetTimeout(resolveTick, 0));
      }
      clock = tick;
      while (marks.length && marks[0].at <= tick - scenario.start) {
        const mark = marks.shift();
        events.push({ at: tick - scenario.start, mark: mark.id });
        acks.mark(mark.id, 'real_send_attempt');
      }
      acks.schedule(inputs);
      const armed = [...timers.values()].map(timer => timer.at - scenario.start).sort((a, b) => a - b);
      events.push({ at: tick - scenario.start, armed });
    }
    acks.close();
  } finally {
    globalThis.setTimeout = realSetTimeout;
    globalThis.clearTimeout = realClearTimeout;
  }
  // Keep only ticks where the armed timers changed, plus every check, send and mark.
  let last = null;
  return events.filter(event => {
    if (!('armed' in event)) return true;
    const value = JSON.stringify(event.armed);
    if (value === last) return false;
    last = value;
    return true;
  });
}

const START = Date.parse('2026-12-19T10:00:00Z');
const POLICY = { text: 'Got it, on it.', queuedText: 'Got it, queued.', language: 'en', since: '2026-12-19T09:00:00Z' };
const GROUP = { chatId: 'g1@g.us', deterministicAcknowledgement: true };
const timingCases = [];
const scenario = (name, fields) => timingCases.push({ name, start: START, until: 330_000, policy: POLICY,
  forwardProgressUpdates: true, groups: [GROUP], marks: [], ...fields });
const owner = (id, at, body = 'Can you check the build please', extra = {}) => ({ id, chat: 'g1@g.us', at, body, owner: true, ...extra });
scenario('active_at_twenty_seconds', { inputs: [owner('i1', 1000)], activity: { i1: [{ from: 0, value: 'active' }] } });
scenario('queued_wording', { inputs: [owner('i1', 1000)], activity: { i1: [{ from: 0, value: 'queued' }] } });
scenario('idle_then_active', { inputs: [owner('i1', 1000)], activity: { i1: [{ from: 0, value: null }, { from: 47_000, value: 'active' }] } });
scenario('idle_until_window_ends', { inputs: [owner('i1', 1000)], activity: { i1: [{ from: 0, value: null }, { from: 302_000, value: 'active' }] } });
scenario('covered_by_answer', { inputs: [owner('i1', 1000)], activity: { i1: [{ from: 0, value: 'covered' }] } });
scenario('covered_after_idle', { inputs: [owner('i1', 1000)], activity: { i1: [{ from: 0, value: null }, { from: 30_000, value: 'covered' }, { from: 40_000, value: 'active' }] } });
scenario('real_send_before_due', { inputs: [owner('i1', 1000)], activity: { i1: [{ from: 0, value: 'active' }] }, marks: [{ at: 9000, id: 'i1' }] });
scenario('participant_never', { inputs: [owner('i1', 1000, 'Can you check', { owner: false })], activity: { i1: [{ from: 0, value: 'active' }] } });
scenario('before_since', { inputs: [owner('i1', 1000)], policy: { ...POLICY, since: '2026-12-19T10:00:05Z' }, activity: { i1: [{ from: 0, value: 'active' }] } });
scenario('group_without_consent', { inputs: [owner('i1', 1000)], groups: [{ chatId: 'g1@g.us' }], activity: { i1: [{ from: 0, value: 'active' }] } });
scenario('updates_off_in_config', { inputs: [owner('i1', 1000)], forwardProgressUpdates: false, activity: { i1: [{ from: 0, value: 'active' }] } });
scenario('updates_on_in_group', { inputs: [owner('i1', 1000)], forwardProgressUpdates: false, groups: [{ ...GROUP, forwardProgressUpdates: true }], activity: { i1: [{ from: 0, value: 'active' }] } });
scenario('updates_off_in_group', { inputs: [owner('i1', 1000)], groups: [{ ...GROUP, forwardProgressUpdates: false }], activity: { i1: [{ from: 0, value: 'active' }] } });
scenario('send_unconfirmed_retries', { inputs: [owner('i1', 1000)], sendFailures: 2, activity: { i1: [{ from: 0, value: 'active' }] } });
scenario('turkish_input_built_in', { inputs: [owner('i1', 1000, 'Bunu kontrol eder misin lütfen')], activity: { i1: [{ from: 0, value: 'active' }] } });
scenario('group_language_de', { inputs: [owner('i1', 1000, 'ok')], groups: [{ ...GROUP, language: 'de' }], activity: { i1: [{ from: 0, value: 'queued' }] } });
scenario('two_inputs', { inputs: [owner('i1', 1000), owner('i2', 13_000, 'Und das bitte auch')], activity: { i1: [{ from: 0, value: 'active' }], i2: [{ from: 0, value: 'queued' }] } });
scenario('late_input_after_old', { inputs: [owner('i1', -400_000), owner('i2', 2000)], activity: { i1: [{ from: 0, value: 'active' }], i2: [{ from: 0, value: 'active' }] } });
for (const c of timingCases) {
  c.sinceMs = Date.parse(c.policy.since);
  c.events = await simulate(c);
}

const fixture = {
  source: 'Legacy v1-live-connectors-20261217 packages/connectors/src: acknowledgement-language.js, '
    + 'scoped-acknowledgement-activity.js, scoped-group-acknowledgements.js',
  generator: 'tests/contracts/whatsapp/v1/egress/gen_acknowledgement.mjs',
  fallbackMs: ACKNOWLEDGEMENT_FALLBACK_MS,
  texts: language.ACKNOWLEDGEMENT_TEXTS,
  policies: POLICIES,
  language: languageCases,
  wording: wordingCases,
  activity: activityCases,
  config: configCases,
  timing: timingCases,
};
const output = `${JSON.stringify(fixture, null, 1)}\n`;
const target = fileURLToPath(new URL('acknowledgement.json', import.meta.url));
if (check) {
  const current = await readFile(target, 'utf8').catch(() => '');
  if (current !== output) {
    console.error('acknowledgement.json differs from the pinned JS output');
    process.exit(1);
  }
  console.log(`acknowledgement.json matches (${languageCases.length} texts, ${wordingCases.length} wordings, ${activityCases.length} activities, ${timingCases.length} timelines)`);
} else {
  await writeFile(target, output);
  console.log(`wrote acknowledgement.json (${languageCases.length} texts, ${wordingCases.length} wordings, ${activityCases.length} activities, ${timingCases.length} timelines)`);
}
