import assert from 'node:assert/strict';
import { mkdir, readFile, readdir, stat, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { test, type TestContext } from 'node:test';
import whatsapp from 'whatsapp-web.js';
import { GAP_CHANGES_FORMAT } from '../src/gap-changes.mjs';
import type { ProviderMessage } from '../src/provider.mjs';
import { CUT_CURSOR_FORMAT, InboundRecovery } from '../src/recovery.mjs';
import type { ReplaySession } from '../src/transport.mjs';
import { temporaryDirectory } from './harness.mjs';

const ownId = '123@c.us';
const group = '100-200@g.us';
const T = 1_700_000_000;
const cut = T * 1000;

function message(id: string, time: number, { fromMe = false, revoked = false, editedAt = 0 } = {}): ProviderMessage {
  return {
    id: { fromMe, remote: group, id, _serialized: id }, from: fromMe ? ownId : group, to: fromMe ? group : ownId,
    author: '456@c.us', fromMe, ack: 1, body: revoked ? '' : 'synthetic body', timestamp: time,
    type: revoked ? whatsapp.MessageTypes.REVOKED : whatsapp.MessageTypes.TEXT,
    ...(editedAt && { latestEditSenderTimestampMs: editedAt }),
    hasMedia: false, hasQuotedMsg: false, rawData: {}, downloadMedia: async () => undefined, getQuotedMessage: async () => undefined,
  };
}

function session(history: ProviderMessage[], epoch: string, settled = new Set<string>()) {
  const replayed: string[] = [];
  const bodies: string[] = [];
  const replay: ReplaySession = {
    signal: new AbortController().signal, epoch, hold() {}, release() {},
    async replay(item) {
      replayed.push(item.id._serialized);
      bodies.push(item.body);
      return settled.has(item.id._serialized);
    },
    async fetchRecent(_chat, limit) { return history.slice(-limit); },
  };
  return { replay, replayed, bodies };
}

async function fixture(t: TestContext, cursor: Record<string, unknown>) {
  const dir = await temporaryDirectory(t);
  const stateDirectory = join(dir, 'state');
  await mkdir(stateDirectory, { mode: 0o700 });
  const cutCursor = join(dir, 'cut-cursor.json');
  await writeFile(cutCursor, JSON.stringify({ format: CUT_CURSOR_FORMAT, generation: cut, chats: { [group]: cursor } }));
  const lines: string[] = [];
  const options = { accountId: 'synthetic-account', stateDirectory, cutCursor, maxMessagesPerChat: 100, log: (line: string) => lines.push(line) };
  return { stateDirectory, options, lines };
}

test('a gap message replays with its edited text and waits for Core while older edits are only reported', async t => {
  const { stateDirectory, options, lines } = await fixture(t, { after_ms: cut, boundary_ids: ['L3'], recent_ids: ['L1', 'L2', 'L3'] });
  const recovery = await InboundRecovery.open(options);
  const history = [
    message('L0', T - 30, { revoked: true }), // older than recent_ids: its revoke time is unknown
    message('L1', T - 20, { revoked: true }), // the previous transport saw it, so the revoke came later
    message('L2', T - 10, { editedAt: cut + 5_000 }), // edited during the gap
    message('L3', T, { editedAt: cut + 6_000 }), // edited at the cursor boundary
    { ...message('F1', T + 5, { editedAt: (T + 7) * 1000 }), body: 'current edited text' },
    message('S1', T + 6, { fromMe: true, editedAt: (T + 7) * 1000 }),
    message('F2', T + 8),
  ];
  const first = session(history, '7', new Set(['F2']));
  recovery.ready(first.replay);
  const pass = await recovery.lastPass;
  assert.deepEqual(pass?.changes, { chats: 1, edited: 2, deleted: 1, editedBeforeReplay: 1 });
  assert.equal(pass?.replayed, 2);
  assert.deepEqual(first.replayed, ['F1', 'F2']);
  assert.deepEqual(first.bodies, ['current edited text', 'synthetic body']);
  assert(lines.includes('whatsapp_leaf recovery_changes chats=1 edited=2 deleted=1 edited_before_replay=1'));
  assert(lines.every(line => !line.includes('@') && !line.includes('L1')));

  const reportFile = join(stateDirectory, 'gap-changes-7.json');
  assert.equal((await stat(reportFile)).mode & 0o777, 0o600);
  assert.deepEqual(JSON.parse(await readFile(reportFile, 'utf8')), {
    format: GAP_CHANGES_FORMAT, account_id: 'synthetic-account', session_epoch: '7',
    chats: {
      [group]: [
        { provider_message_id: 'L1', kind: 'deleted', from_me: false, sent_at_ms: (T - 20) * 1000 },
        { provider_message_id: 'L2', kind: 'edited', from_me: false, sent_at_ms: (T - 10) * 1000, edited_at_ms: cut + 5_000 },
        { provider_message_id: 'L3', kind: 'edited', from_me: false, sent_at_ms: cut, edited_at_ms: cut + 6_000 },
        { provider_message_id: 'F1', kind: 'edited_before_replay', from_me: false, sent_at_ms: (T + 5) * 1000, edited_at_ms: (T + 7) * 1000 },
      ],
    },
  });
  assert.deepEqual(recovery.cursors().get(group), {
    after_ms: cut, boundary_ids: ['L3'], recent_ids: ['L2', 'L3'], edits_checked_ms: (T + 7) * 1000,
  });

  // Core settles both messages on the next pass, with no repeat gap report.
  const second = session(history, '8', new Set(['F1', 'F2']));
  recovery.ready(second.replay);
  assert.deepEqual((await recovery.lastPass)?.changes, { chats: 0, edited: 0, deleted: 0, editedBeforeReplay: 0 });
  assert.deepEqual(second.replayed, ['F1', 'F2']);
  assert.equal(recovery.cursors().get(group)?.after_ms, (T + 8) * 1000);
  assert.equal(lines.filter(line => line === 'whatsapp_leaf recovery_changes chats=0 edited=0 deleted=0 edited_before_replay=0').length, 1);
  assert.deepEqual((await readdir(stateDirectory)).filter(name => name.startsWith('gap-changes-')), ['gap-changes-7.json']);

  // A later edit is new, and the persisted cursor keeps what was already reported.
  const reopened = await InboundRecovery.open(options);
  assert.deepEqual(reopened.cursors(), recovery.cursors());
  history[2] = message('L2', T - 10, { editedAt: (T + 60) * 1000 });
  reopened.ready(session(history, '9').replay);
  assert.deepEqual((await reopened.lastPass)?.changes, { chats: 1, edited: 1, deleted: 0, editedBeforeReplay: 0 });
  assert.deepEqual((await readdir(stateDirectory)).filter(name => name.startsWith('gap-changes-')).sort(),
    ['gap-changes-7.json', 'gap-changes-9.json']);
});

test('an unconfirmed late message replays with its edited text even behind a newer edit watermark', async t => {
  const { stateDirectory, options } = await fixture(t, {
    after_ms: cut, boundary_ids: [], pending_ids: ['older'],
  });
  const newer = message('newer', T + 1, { editedAt: cut + 9_000 });
  const older = message('older', T - 1, { editedAt: cut + 8_000 });
  const first = await InboundRecovery.open(options);
  first.ready(session([newer], '11').replay);
  assert.equal((await first.lastPass)?.changes.editedBeforeReplay, 1);

  const reopened = await InboundRecovery.open(options);
  const second = session([newer], '12', new Set(['older']));
  second.replay.fetchById = async id => id === 'older' ? older : undefined;
  reopened.ready(second.replay);
  assert.equal((await reopened.lastPass)?.changes.editedBeforeReplay, 1);
  assert.deepEqual(second.replayed, ['older', 'newer']);
  const report = JSON.parse(await readFile(join(stateDirectory, 'gap-changes-12.json'), 'utf8'));
  assert.deepEqual(report.chats[group], [{
    provider_message_id: 'older', kind: 'edited_before_replay', from_me: false,
    sent_at_ms: cut - 1_000, edited_at_ms: cut + 8_000,
  }]);
  const state = JSON.parse(await readFile(join(stateDirectory, 'inbound-cursor.json'), 'utf8'));
  assert.equal(state.chats[group].pending_ids, undefined);
});

test('a later edit is reported once while an earlier replay remains unconfirmed', async t => {
  const { stateDirectory, options } = await fixture(t, { after_ms: cut, boundary_ids: [] });
  const waiting = message('waiting-for-body', T + 1);
  const edited = message('edited-once', T + 2, { editedAt: cut + 3_000 });
  const editedAgain = message('edited-once', T + 2, { editedAt: cut + 4_000 });
  for (const [epoch, item, expected] of [
    ['21', edited, 1], ['22', edited, 0], ['23', editedAgain, 1], ['24', editedAgain, 0],
  ] as const) {
    const recovery = await InboundRecovery.open(options);
    const attempt = session([waiting, item], epoch);
    recovery.ready(attempt.replay);
    assert.equal((await recovery.lastPass)?.changes.editedBeforeReplay, expected);
    assert.deepEqual(attempt.replayed, ['waiting-for-body', 'edited-once']);
    assert.equal(recovery.cursors().get(group)?.after_ms, cut);
  }
  assert.deepEqual((await readdir(stateDirectory)).filter(name => name.startsWith('gap-changes-')).sort(),
    ['gap-changes-21.json', 'gap-changes-23.json']);
});

test('an edit the previous leaf reported starts nothing on the first upgraded start, a later one is replayed', async t => {
  const { stateDirectory, options } = await fixture(t, { after_ms: cut, boundary_ids: [] });
  const waiting = message('waiting-for-body', T + 1);
  const reported = message('reported', T + 2, { editedAt: cut + 3_000 });
  const gap = message('gap', T + 5, { editedAt: cut + 6_000 });
  await writeFile(join(stateDirectory, 'inbound-cursor.json'), JSON.stringify({
    format: 'orkestr-whatsapp-recovery-v1', account_id: 'synthetic-account', generation: cut,
    chats: { [group]: { after_ms: cut, boundary_ids: [], edits_checked_ms: cut + 3_000,
      reported_edits: { reported: cut + 3_000 } } },
  }), { mode: 0o600 });
  for (const epoch of ['31', '32']) {
    const recovery = await InboundRecovery.open(options);
    const attempt = session([waiting, reported, gap], epoch);
    recovery.ready(attempt.replay);
    await recovery.flush();
    // This leaf reported `gap` as well, but replays it until Core has it.
    assert.deepEqual(attempt.replayed, ['waiting-for-body', 'gap']);
  }
  const again = await InboundRecovery.open(options);
  const later = session([waiting, message('reported', T + 2, { editedAt: cut + 9_000 }), gap], '33',
    new Set(['waiting-for-body', 'reported', 'gap']));
  again.ready(later.replay);
  await again.flush();
  assert.deepEqual(later.replayed, ['waiting-for-body', 'reported', 'gap']);
  assert.equal(again.cursors().get(group)?.after_ms, (T + 5) * 1000);
});

test('recent_ids stay optional, are bounded and the cut cursor cannot carry leaf state', async t => {
  const plain = await fixture(t, { after_ms: cut, boundary_ids: [] });
  assert.deepEqual((await InboundRecovery.open(plain.options)).cursors().get(group), { after_ms: cut, boundary_ids: [] });
  const ids = Array.from({ length: 201 }, (_, index) => `synthetic-${index}`);
  for (const cursor of [
    { after_ms: cut, boundary_ids: [], recent_ids: ids },
    { after_ms: cut, boundary_ids: [], recent_ids: ['bad id'] },
    { after_ms: cut, boundary_ids: [], edits_checked_ms: cut },
    { after_ms: cut, boundary_ids: [], unexpected: [] },
  ]) {
    const { options } = await fixture(t, cursor);
    await assert.rejects(InboundRecovery.open(options), { message: 'invalid_cut_cursor' });
  }
  const bounded = await fixture(t, { after_ms: cut, boundary_ids: [], recent_ids: ids.slice(1) });
  assert.equal((await InboundRecovery.open(bounded.options)).cursors().get(group)?.recent_ids?.length, 200);
});
