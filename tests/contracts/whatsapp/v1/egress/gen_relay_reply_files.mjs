// Differential fixture for the relay half of core/server/src/whatsapp/egress/reply_files.rs.
//
// Drives the pinned relay reply-file loop (whatsapp-scoped-relay-reply-files.js,
// createRelayReplyFiles().deliver) over scripted polls with an in-memory SQLite
// journal, a stub V1 snapshot listing and scripted send results, and records
// every send of each poll: the file attempts and the one "Not sent on WhatsApp"
// line per skipped file. Texts are stored well-formed (a lone surrogate from
// the 180-unit name cut becomes U+FFFD, as in Core).
//
//   node gen_relay_reply_files.mjs <legacy connectors dir> [--check]
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { readFile, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { fileURLToPath, pathToFileURL } from 'node:url';

const args = process.argv.slice(2);
const check = args.includes('--check');
const [legacyRoot] = args.filter(arg => arg !== '--check');
assert(legacyRoot, 'usage: node gen_relay_reply_files.mjs <legacy connectors dir> [--check]');
const source = name => pathToFileURL(resolve(legacyRoot, 'packages/connectors/src', name));
const { createRelayReplyFiles, notSentLine } = await import(source('whatsapp-scoped-relay-reply-files.js'));
const { SCOPED_FILE_MAX_BYTES } = await import(source('whatsapp-scoped-reply-files.js'));

const key = value => crypto.createHash('sha256').update(value).digest('hex');
const MIB = 1024 * 1024;

async function run(scenario) {
  const db = new DatabaseSync(':memory:');
  db.exec(`CREATE TABLE replies(id TEXT PRIMARY KEY, state TEXT NOT NULL);
    CREATE TABLE reply_file_attempts(id TEXT PRIMARY KEY, attempts INTEGER NOT NULL);
    CREATE TABLE reply_receipts(id TEXT PRIMARY KEY, provider_ids TEXT NOT NULL);`);
  const input = { id: 'input-1', chat_id: 'group-1@g.us' };
  const answer = { id: 'answer-1', attachments: scenario.attachments };
  const roles = new Map();
  for (const attachment of scenario.attachments) {
    const id = String(attachment?.id || '');
    roles.set(`reply:${key(`${input.id}:${answer.id}:file:${id}`)}`, `file:${id}`);
    roles.set(`reply:${key(`${input.id}:${answer.id}:file:${id}:not-sent`)}`, `not-sent:${id}`);
  }
  const scripts = new Map(Object.entries(scenario.sends).map(([id, steps]) => [id, [...steps]]));
  let sends = [];
  const send = async request => {
    const role = roles.get(request.requestId);
    assert(role, `unknown request ${request.requestId}`);
    assert.equal(request.parentId, input.id);
    assert.equal(request.chatId, input.chat_id);
    const step = scripts.get(role)?.shift() ?? 'ok';
    sends.push(request.text === undefined ? { role, file: request.file.filename }
      : { role, text: request.text.toWellFormed() });
    if (step === 'throw') throw new Error('transport failed');
    return step === 'ok' ? { ok: true, ids: [`provider-${sends.length}`] } : { ok: false };
  };
  const api = async () => ({
    files: scenario.snapshots.map(id => ({ id, path: `/root/thread-1/artifacts/${id}`, filename: `${id}.bin`,
      mimetype: 'application/octet-stream', sha256: key(id) })),
  });
  const config = { replyMediaRoot: scenario.mediaRoot === false ? '' : '/root' };
  const files = createRelayReplyFiles({ config, db, api, send, log: () => {}, key });
  const polls = [];
  for (let poll = 0; poll < scenario.polls; poll++) {
    sends = [];
    let error = null;
    try {
      await files.deliver(input, { threadId: 'thread-1' }, answer, async () => {});
    } catch (caught) {
      error = caught.message;
    }
    polls.push({ sends, error });
  }
  return polls;
}

const cases = [];
const add = (name, fields) => cases.push({ name, polls: 5, sends: {}, snapshots: [], ...fields });
add('sent_first_try', { attachments: [{ id: 'a', filename: 'a.pdf', size: 10 }], snapshots: ['a'] });
add('fails_three_times', { attachments: [{ id: 'a', filename: 'report.pdf', size: 10 }], snapshots: ['a'],
  sends: { 'file:a': ['fail', 'fail', 'fail'] } });
add('throws_then_succeeds', { attachments: [{ id: 'a', filename: 'a.pdf', size: 10 }], snapshots: ['a'],
  sends: { 'file:a': ['throw', 'ok'] } });
add('fails_twice_then_succeeds', { attachments: [{ id: 'a', filename: 'a.pdf', size: 10 }], snapshots: ['a'],
  sends: { 'file:a': ['fail', 'throw', 'ok'] } });
add('missing_copy', { attachments: [{ id: 'a', filename: 'gone.txt', size: 10 }] });
add('missing_copy_too_large', { attachments: [{ id: 'a', filename: 'big.iso', size: SCOPED_FILE_MAX_BYTES + 1 }] });
add('missing_copy_at_limit', { attachments: [{ id: 'a', filename: 'edge.iso', size: SCOPED_FILE_MAX_BYTES }] });
add('missing_copy_no_size', { attachments: [{ id: 'a', filename: 'x.txt' }] });
add('notice_send_fails_once', { attachments: [{ id: 'a', filename: 'gone.txt', size: 10 }],
  sends: { 'not-sent:a': ['fail'] } });
add('notice_send_throws', { attachments: [{ id: 'a', filename: 'gone.txt', size: 10 }],
  sends: { 'not-sent:a': ['throw'] } });
add('second_file_waits_for_first', { attachments: [{ id: 'a', filename: 'a.pdf', size: 10 }, { id: 'b', filename: 'b.pdf', size: 10 }],
  snapshots: ['a', 'b'], sends: { 'file:a': ['fail', 'fail', 'fail'] } });
add('mixed_files', { attachments: [{ id: 'a', filename: 'gone.txt', size: 10 }, { id: 'b', filename: 'b.png', size: 10 },
  { id: 'c', filename: 'c.zip', size: 70 * MIB }], snapshots: ['b'] });
add('name_line_breaks', { attachments: [{ id: 'a', filename: 'two\r\n\nlines\rname.txt', size: 1 }] });
add('name_empty', { attachments: [{ id: 'a', filename: '', size: 1 }] });
add('name_long', { attachments: [{ id: 'a', filename: `${'n'.repeat(200)}.txt`, size: 1 }] });
add('name_cut_in_surrogate', { attachments: [{ id: 'a', filename: `${'n'.repeat(179)}😀tail.txt`, size: 1 }] });
add('name_unicode', { attachments: [{ id: 'a', filename: 'Bericht über Ödland – ğüşı.pdf', size: 1 }] });
add('no_media_root', { attachments: [{ id: 'a', filename: 'a.pdf', size: 10 }], mediaRoot: false });

for (const c of cases) c.expect = await run(c);
const fixture = {
  source: 'Legacy v1-live-connectors-20261217 packages/connectors/src: whatsapp-scoped-relay-reply-files.js',
  generator: 'tests/contracts/whatsapp/v1/egress/gen_relay_reply_files.mjs',
  notSentExample: notSentLine('file', 'unavailable'),
  maxBytes: SCOPED_FILE_MAX_BYTES,
  cases,
};
const output = `${JSON.stringify(fixture, null, 1)}\n`;
const target = fileURLToPath(new URL('relay_reply_files.json', import.meta.url));
if (check) {
  const current = await readFile(target, 'utf8').catch(() => '');
  if (current !== output) {
    console.error(`relay_reply_files.json differs from the pinned JS output (${cases.length} cases)`);
    process.exit(1);
  }
  console.log(`relay_reply_files.json matches (${cases.length} cases)`);
} else {
  await writeFile(target, output);
  console.log(`wrote relay_reply_files.json (${cases.length} cases)`);
}
