import assert from 'node:assert/strict';
import { chmod, mkdir, readFile, readdir, rm, stat, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { test, type TestContext } from 'node:test';
import whatsapp from 'whatsapp-web.js';
import type { ProviderMessage } from '../src/provider.mjs';
import { CUT_CURSOR_FORMAT, InboundRecovery, RECOVERY_MISSING_FILE, RECOVERY_STATE_FILE, RECOVERY_STATE_FORMAT } from '../src/recovery.mjs';
import type { ReplaySession } from '../src/transport.mjs';
import { temporaryDirectory } from './harness.mjs';

const ownId = '123@c.us';
const group = '100-200@g.us';
const busy = '300-400@g.us';
const T = 1_700_000_000;

function message(id: string, time: number, chat = group, fromMe = false): ProviderMessage {
  return {
    id: { fromMe, remote: chat, id, _serialized: id }, from: fromMe ? ownId : chat, to: fromMe ? chat : ownId,
    author: '456@c.us', fromMe, ack: 1, body: 'synthetic body', type: whatsapp.MessageTypes.TEXT, timestamp: time,
    hasMedia: false, hasQuotedMsg: false, rawData: {}, downloadMedia: async () => undefined, getQuotedMessage: async () => undefined,
  };
}

function session(history: Map<string, ProviderMessage[]>, settled: Set<string>) {
  const replayed: string[] = [];
  const fetched: [string, number][] = [];
  const replay: ReplaySession = {
    signal: new AbortController().signal, epoch: '1', hold() {}, release() {},
    async replay(item) {
      replayed.push(item.id._serialized);
      return settled.has(item.id._serialized);
    },
    async fetchRecent(chat, limit) {
      fetched.push([chat, limit]);
      if (!history.has(chat)) throw new Error('unknown_chat');
      return history.get(chat)!.slice(-limit);
    },
  };
  return { replay, replayed, fetched };
}

test('recovery seeds from the cut cursor, advances over final results in order and skips self-sent messages', async t => {
  const dir = await temporaryDirectory(t);
  const stateDirectory = join(dir, 'state');
  await mkdir(stateDirectory, { mode: 0o700 });
  const cutCursor = join(dir, 'cut-cursor.json');
  await writeFile(cutCursor, JSON.stringify({
    format: CUT_CURSOR_FORMAT,
    chats: {
      [group]: { after_ms: T * 1000, boundary_ids: ['b1'] }, [busy]: { after_ms: T * 1000, boundary_ids: [] },
      '777@c.us': { after_ms: 0, boundary_ids: [] },
    },
  }));
  const lines: string[] = [];
  const options = { accountId: 'synthetic-account', stateDirectory, cutCursor, maxMessagesPerChat: 5, log: (line: string) => lines.push(line) };
  const recovery = await InboundRecovery.open(options);
  const stateFile = join(stateDirectory, RECOVERY_STATE_FILE);
  assert.equal((await stat(stateFile)).mode & 0o777, 0o600);
  assert.deepEqual(JSON.parse(await readFile(stateFile, 'utf8')), {
    format: RECOVERY_STATE_FORMAT, account_id: 'synthetic-account', generation: null,
    chats: {
      [busy]: { after_ms: T * 1000, boundary_ids: [] }, [group]: { after_ms: T * 1000, boundary_ids: ['b1'] },
      '777@c.us': { after_ms: 0, boundary_ids: [] },
    },
  });

  const history = new Map([
    [group, [message('a', T + 1), message('s', T + 2, group, true), message('b', T + 3), message('c', T + 4)]],
    // More messages arrived than one window holds.
    [busy, [1, 2, 3, 4, 5, 6].map(n => message(`x${n}`, T + n, busy))],
  ]);
  const fake = session(history, new Set(['a', 'c', 'x2', 'x3', 'x4', 'x5', 'x6']));
  recovery.ready(fake.replay);
  assert.deepEqual(await recovery.lastPass, { chats: 2, replayed: 3, settled: 3, failed: 1, windowExceeded: 1,
    changes: { chats: 0, edited: 0, deleted: 0, editedBeforeReplay: 0 } });
  // b1 is in the boundary. The self-sent s is never fed, and the unfinished b holds the cursor before c.
  assert.deepEqual(fake.replayed, ['a', 'b', 'c']);
  assert.deepEqual(fake.fetched, [[group, 5], [busy, 5], ['777@c.us', 5], ['777@c.us', 5]]);
  assert.deepEqual(recovery.cursors(), new Map([
    [group, { after_ms: (T + 2) * 1000, boundary_ids: ['s'] }],
    [busy, { after_ms: T * 1000, boundary_ids: [] }],
    ['777@c.us', { after_ms: 0, boundary_ids: [] }],
  ]));
  assert(lines.includes('ALERT whatsapp_leaf recovery_window_exceeded chats=1'));
  assert(lines.includes('ALERT whatsapp_leaf recovery_history_unread chats=1'));
  assert(lines.every(line => !line.includes('@')));

  await recovery.bound('2000@c.us', message('n1', T + 7, '2000@c.us'));
  await recovery.bound('2000@c.us', message('n2', T + 8, '2000@c.us'));
  await rm(cutCursor);
  const reopened = await InboundRecovery.open(options);
  assert.deepEqual(reopened.cursors(), new Map([
    ...recovery.cursors(), ['2000@c.us', { after_ms: (T + 7) * 1000 - 1, boundary_ids: [] }],
  ]));
  assert.deepEqual((await readdir(stateDirectory)).filter(name => name !== RECOVERY_STATE_FILE), []);
});

test('a full parked replay window alerts and holds the cursor until missed history becomes visible', async t => {
  const stateDirectory = await temporaryDirectory(t);
  await chmod(stateDirectory, 0o700);
  const cutCursor = join(stateDirectory, 'cut.json');
  const cursor = { after_ms: T * 1000, boundary_ids: [] };
  await writeFile(cutCursor, JSON.stringify({ format: CUT_CURSOR_FORMAT, generation: 1, chats: { [group]: cursor } }));
  const lines: string[] = [];
  const options = { accountId: 'fixture', stateDirectory, cutCursor, maxMessagesPerChat: 100, log: (line: string) => lines.push(line) };
  const missed = message('first-parked-inbound', T + 1);
  const parked = Array.from({ length: 100 }, (_, index) => message(`parked-${index}`, T + 2 + index));
  const live = message('live', T + 102);
  const recovery = await InboundRecovery.open(options);
  const full = session(new Map([[group, [missed, ...parked]]]), new Set(parked.map(row => row.id._serialized)));
  recovery.ready(full.replay);
  await recovery.flush();
  assert(lines.includes('ALERT whatsapp_leaf recovery_window_exceeded chats=1'));
  assert.deepEqual(full.replayed, []);
  recovery.inbound(group, live, Promise.resolve(true));
  await recovery.flush();
  assert.deepEqual(recovery.cursors().get(group), cursor);

  const reopened = await InboundRecovery.open(options);
  assert.deepEqual(reopened.cursors().get(group), cursor);
  const history = [missed, ...parked.slice(-5), live];
  const ids = history.map(row => row.id._serialized);
  const retry = session(new Map([[group, history]]), new Set(ids));
  reopened.ready(retry.replay);
  await reopened.flush();
  assert.deepEqual(retry.replayed, ids);
  assert.deepEqual(reopened.cursors().get(group), { after_ms: (T + 102) * 1000, boundary_ids: ['live'] });
});

test('recovery refuses invalid state, a missing cut cursor and a shared state directory', async t => {
  const dir = await temporaryDirectory(t);
  const stateDirectory = join(dir, 'state');
  await mkdir(stateDirectory, { mode: 0o700 });
  const options = { accountId: 'synthetic-account', stateDirectory, cutCursor: join(dir, 'missing.json'), maxMessagesPerChat: 50, log: () => {} };
  await assert.rejects(InboundRecovery.open(options), { message: 'cut_cursor_missing' });
  await writeFile(options.cutCursor, JSON.stringify({ format: CUT_CURSOR_FORMAT, chats: { [group]: { after_ms: -1, boundary_ids: [] } } }));
  await assert.rejects(InboundRecovery.open(options), { message: 'invalid_cut_cursor' });
  await writeFile(join(stateDirectory, RECOVERY_STATE_FILE), JSON.stringify({ format: RECOVERY_STATE_FORMAT, account_id: 'other', chats: {} }));
  await assert.rejects(InboundRecovery.open(options), { message: 'invalid_recovery_state' });
  await chmod(stateDirectory, 0o755);
  await assert.rejects(InboundRecovery.open(options), { message: 'invalid_recovery_state_directory' });
});

test('a newer cut generation replaces the chats it lists and a stale or unversioned cut is not applied', async t => {
  const dir = await temporaryDirectory(t);
  const stateDirectory = join(dir, 'state');
  await mkdir(stateDirectory, { mode: 0o700 });
  const cutCursor = join(dir, 'cut-cursor.json');
  const writeCut = (value: unknown) => writeFile(cutCursor, JSON.stringify(value));
  const firstCut = {
    format: CUT_CURSOR_FORMAT, generation: T * 1000,
    chats: { [group]: { after_ms: T * 1000, boundary_ids: [] }, [busy]: { after_ms: T * 1000, boundary_ids: [] } },
  };
  await writeCut(firstCut);
  const lines: string[] = [];
  const options = { accountId: 'synthetic-account', stateDirectory, cutCursor, maxMessagesPerChat: 50, log: (line: string) => lines.push(line) };
  const recovery = await InboundRecovery.open(options);
  assert.equal(recovery.generation, T * 1000);
  const history = new Map([[group, [message('a', T + 1), message('b', T + 2)]], [busy, [message('y', T + 3, busy)]]]);
  recovery.ready(session(history, new Set(['a', 'b', 'y'])).replay);
  await recovery.lastPass;
  assert.deepEqual(recovery.cursors().get(group), { after_ms: (T + 2) * 1000, boundary_ids: ['b'] });

  // After a rollback, the previous transport handled more input. The second cut lists the group only.
  await writeCut({ format: CUT_CURSOR_FORMAT, generation: (T + 600) * 1000, chats: { [group]: { after_ms: (T + 500) * 1000, boundary_ids: ['z'] } } });
  const second = await InboundRecovery.open(options);
  assert.equal(second.generation, (T + 600) * 1000);
  assert.deepEqual(second.cursors(), new Map([
    [group, { after_ms: (T + 500) * 1000, boundary_ids: ['z'] }], [busy, { after_ms: (T + 3) * 1000, boundary_ids: ['y'] }],
  ]));
  assert(lines.includes('whatsapp_leaf recovery_cut_applied chats=1'));

  // A stale cut, including the first one again, leaves the stored state alone.
  for (const stale of [firstCut, { ...firstCut, generation: (T + 600) * 1000 }]) {
    await writeCut(stale);
    const reopened = await InboundRecovery.open(options);
    assert.deepEqual([reopened.generation, reopened.cursors()], [second.generation, second.cursors()]);
  }
  await writeCut({ format: CUT_CURSOR_FORMAT, chats: {} });
  await assert.rejects(InboundRecovery.open(options), { message: 'cut_cursor_generation_required' });
  await writeCut({ ...firstCut, generation: 0 });
  await assert.rejects(InboundRecovery.open(options), { message: 'invalid_cut_cursor' });
});

test('flush waits for the cursor of a newly bound chat to reach disk', async t => {
  const dir = await temporaryDirectory(t);
  const stateDirectory = join(dir, 'state');
  await mkdir(stateDirectory, { mode: 0o700 });
  const recovery = await InboundRecovery.open({ accountId: 'synthetic-account', stateDirectory, cutCursor: null, maxMessagesPerChat: 50, log: () => {} });
  void recovery.bound(group, message('first', T));
  await recovery.flush();
  const state = JSON.parse(await readFile(join(stateDirectory, RECOVERY_STATE_FILE), 'utf8'));
  assert.deepEqual(state.chats, { [group]: { after_ms: T * 1000 - 1, boundary_ids: [] } });
});

test('a late unconfirmed live input behind the cursor is fetched by ID on reconnect', async t => {
  t.mock.timers.enable({ apis: ['Date'], now: (T + 10) * 1000 });
  const stateDirectory = await temporaryDirectory(t);
  await chmod(stateDirectory, 0o700);
  const options = { accountId: 'fixture', stateDirectory, cutCursor: null, maxMessagesPerChat: 3, log() {} };
  const recovery = await InboundRecovery.open(options);
  const current = message('current', T + 2);
  const late = message('late', T + 1);
  await recovery.bound(group, current);
  recovery.inbound(group, current, Promise.resolve(true));
  await recovery.flush();
  recovery.inbound(group, late, Promise.resolve(false));
  await recovery.flush();

  const reopened = await InboundRecovery.open(options);
  const fake = session(new Map([[group, [current]]]), new Set(['late']));
  fake.replay.fetchById = async id => id === 'late' ? late : undefined;
  reopened.ready(fake.replay);
  await reopened.flush();
  assert.deepEqual(fake.replayed, ['late']);
  assert.deepEqual(reopened.cursors().get(group), { after_ms: (T + 2) * 1000, boundary_ids: ['current'] });
  const clean = await InboundRecovery.open(options);
  const next = session(new Map([[group, [late, current]]]), new Set());
  clean.ready(next.replay);
  await clean.flush();
  assert.deepEqual(next.replayed, []);
});

test('a failed history read is retried once, and a missing pending message is no unread history', async t => {
  const stateDirectory = await temporaryDirectory(t);
  await chmod(stateDirectory, 0o700);
  const lines: string[] = [];
  const options = { accountId: 'fixture', stateDirectory, cutCursor: null, maxMessagesPerChat: 5, log: (line: string) => lines.push(line) };
  const recovery = await InboundRecovery.open(options);
  await recovery.bound(group, message('first', T));
  recovery.inbound(group, message('gone', T - 1), Promise.resolve(false));
  const fake = session(new Map([[group, [message('gap', T + 1)]]]), new Set(['gap']));
  const { fetchRecent } = fake.replay;
  let calls = 0;
  fake.replay.fetchRecent = async (chat, limit) => {
    if (++calls === 1) throw new Error('synthetic_failure');
    return fetchRecent(chat, limit);
  };
  fake.replay.fetchById = async () => undefined;
  recovery.ready(fake.replay);
  const pass = await recovery.lastPass;
  assert.deepEqual([calls, pass?.chats, pass?.failed], [2, 1, 1]);
  assert.deepEqual(fake.replayed, ['gap']);
  assert(lines.every(line => !line.startsWith('ALERT')));
});

const day = 24 * 60 * 60_000;

// One chat with the pending message `m`, sent just before the cursor. `pass` is one leaf start at a given time.
async function pendingFixture(t: TestContext) {
  const stateDirectory = await temporaryDirectory(t);
  await chmod(stateDirectory, 0o700);
  t.mock.timers.enable({ apis: ['Date'], now: T * 1000 });
  const lines: string[] = [];
  const options = { accountId: 'fixture', stateDirectory, cutCursor: null, maxMessagesPerChat: 5, log: (line: string) => lines.push(line) };
  const state = async () => JSON.parse(await readFile(join(stateDirectory, RECOVERY_STATE_FILE), 'utf8'));
  await writeFile(join(stateDirectory, RECOVERY_STATE_FILE), JSON.stringify({
    format: RECOVERY_STATE_FORMAT, account_id: 'fixture', generation: null,
    chats: { [group]: { after_ms: T * 1000, boundary_ids: [], pending_ids: ['m'] } },
  }), { mode: 0o600 });
  const pass = async (at: number, fetchById: NonNullable<ReplaySession['fetchById']>) => {
    t.mock.timers.setTime(at);
    const recovery = await InboundRecovery.open(options);
    const fake = session(new Map([[group, []]]), new Set(['m']));
    fake.replay.fetchById = fetchById;
    recovery.ready(fake.replay);
    await recovery.flush();
    return { failed: (await recovery.lastPass)?.failed, replayed: fake.replayed, pending: (await state()).chats[group].pending_ids };
  };
  return { stateDirectory, lines, state, pass, alerts: () => lines.filter(line => line.startsWith('ALERT')) };
}
const absent = async () => undefined;
const broken = async () => { throw new Error('synthetic_failure'); };

test('a pending message missing once is kept and still handed over when it is found later', async t => {
  const { pass, alerts, stateDirectory } = await pendingFixture(t);
  assert.deepEqual(await pass(T * 1000, absent), { failed: 1, replayed: [], pending: ['m'] });
  assert.deepEqual(await pass(T * 1000 + 6 * day, async () => message('m', T - 1)), { failed: 0, replayed: ['m'], pending: undefined });
  assert.deepEqual(alerts(), []);
  assert.deepEqual(JSON.parse(await readFile(join(stateDirectory, RECOVERY_MISSING_FILE), 'utf8')), {});
});

test('a pending message missing for seven days is logged once and forgotten', async t => {
  const { pass, alerts } = await pendingFixture(t);
  await pass(T * 1000, absent);
  assert.deepEqual((await pass(T * 1000 + 7 * day - 1, absent)).pending, ['m']);
  assert.deepEqual(alerts(), []);
  assert.deepEqual(await pass(T * 1000 + 7 * day, absent), { failed: 1, replayed: [], pending: undefined });
  assert.equal((await pass(T * 1000 + 8 * day, absent)).failed, 0);
  assert.equal(alerts().length, 1);
  assert.match(alerts()[0]!, /^ALERT whatsapp_leaf recovery_message_gone chat=[0-9a-f]{12} message=[0-9a-f]{12}$/);
});

test('a failed lookup neither starts the seven days nor ends them', async t => {
  const { pass, alerts } = await pendingFixture(t);
  assert.deepEqual(await pass(T * 1000, broken), { failed: 1, replayed: [], pending: ['m'] });
  assert.deepEqual((await pass(T * 1000 + 8 * day, absent)).pending, ['m']);
  assert.deepEqual((await pass(T * 1000 + 16 * day, broken)).pending, ['m']);
  assert.deepEqual(alerts(), []);
});

test('finding a pending message clears the time of its first miss', async t => {
  const { pass, stateDirectory } = await pendingFixture(t);
  await pass(T * 1000, absent);
  assert.deepEqual(JSON.parse(await readFile(join(stateDirectory, RECOVERY_MISSING_FILE), 'utf8')), { m: T * 1000 });
  const recovery = await InboundRecovery.open({ accountId: 'fixture', stateDirectory, cutCursor: null, maxMessagesPerChat: 5, log() {} });
  const fake = session(new Map([[group, []]]), new Set());
  fake.replay.fetchById = async () => message('m', T - 1);
  recovery.ready(fake.replay);
  await recovery.flush();
  // Core did not confirm it, so it stays pending with a fresh time.
  assert.deepEqual(fake.replayed, ['m']);
  assert.deepEqual((await pass(T * 1000 + 8 * day, absent)).pending, ['m']);
});

test('a pending message found when it is older than seven days is logged and not handed over', async t => {
  const { pass, alerts } = await pendingFixture(t);
  assert.deepEqual(await pass(T * 1000 + 7 * day, async () => message('m', T - 1)), { failed: 0, replayed: [], pending: undefined });
  assert.equal(alerts().length, 1);
  assert.match(alerts()[0]!, /^ALERT whatsapp_leaf recovery_message_old /);
});

test('the time of the first miss stays out of the state file, so an older leaf still reads it', async t => {
  const { pass, state, stateDirectory } = await pendingFixture(t);
  await writeFile(join(stateDirectory, RECOVERY_MISSING_FILE), 'damaged');
  await pass(T * 1000, absent);
  assert.deepEqual(await state(), {
    format: RECOVERY_STATE_FORMAT, account_id: 'fixture', generation: null,
    chats: { [group]: { after_ms: T * 1000, boundary_ids: [], pending_ids: ['m'] } },
  });
});

test('retries wait until every other chat is done and hold only their own live messages', async t => {
  const stateDirectory = await temporaryDirectory(t);
  await chmod(stateDirectory, 0o700);
  const recovery = await InboundRecovery.open({ accountId: 'fixture', stateDirectory, cutCursor: null, maxMessagesPerChat: 5, log() {} });
  // As many failing chats as fetches run at once, then a healthy one.
  const broken = [1, 2, 3, 4].map(n => `${n}-1@g.us`);
  for (const chat of [...broken, group]) await recovery.bound(chat, message(`first-${chat}`, T, chat));
  const fake = session(new Map([[group, []]]), new Set());
  const { fetchRecent } = fake.replay;
  const steps: string[] = [];
  fake.replay.fetchRecent = async (chat, limit) => {
    steps.push(`read ${chat}`);
    return fetchRecent(chat, limit);
  };
  fake.replay.release = chat => { steps.push(`release ${chat}`); };
  recovery.ready(fake.replay);
  assert.equal((await recovery.lastPass)?.failed, 4);
  const reads = broken.map(chat => `read ${chat}`);
  assert.deepEqual(steps.slice(0, 6), [...reads, `read ${group}`, `release ${group}`]);
  assert.deepEqual(steps.slice(6).sort(), [...reads, ...broken.map(chat => `release ${chat}`)].sort());
});

test('an unmatched sender is logged once per chat and sender without its ID', async t => {
  const stateDirectory = await temporaryDirectory(t);
  await chmod(stateDirectory, 0o700);
  const lines: string[] = [];
  const recovery = await InboundRecovery.open({ accountId: 'fixture', stateDirectory, cutCursor: null, maxMessagesPerChat: 5,
    log: line => lines.push(line) });
  recovery.senderUnmatched('unknown', 'binding-one', '456@lid');
  recovery.senderUnmatched('unknown', 'binding-one', '456@lid');
  recovery.senderUnmatched('unknown', 'another-binding', '456@lid');
  recovery.senderUnmatched('lookup_failed', 'binding-one', '456@lid');
  assert.equal(lines.length, 3);
  assert.match(lines[0]!, /^ALERT whatsapp_leaf recovery_sender_unknown chat=binding- sender=[0-9a-f]{12}$/);
  assert.match(lines[2]!, /^ALERT whatsapp_leaf recovery_sender_lookup_failed chat=binding- sender=[0-9a-f]{12}$/);
  assert(lines.every(line => !line.includes('456')));
});
