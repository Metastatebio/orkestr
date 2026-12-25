import assert from 'node:assert/strict';
import { chmod, mkdir, readFile, readdir, rm, stat, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { setImmediate } from 'node:timers/promises';
import { test } from 'node:test';
import whatsapp from 'whatsapp-web.js';
import type { ProviderMessage } from '../src/provider.mjs';
import { CUT_CURSOR_FORMAT, InboundRecovery, RECOVERY_STATE_FILE, RECOVERY_STATE_FORMAT } from '../src/recovery.mjs';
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
    },
  });

  const history = new Map([
    [group, [message('a', T + 1), message('s', T + 2, group, true), message('b', T + 3), message('c', T + 4)]],
    // More messages arrived than one window holds.
    [busy, [1, 2, 3, 4, 5, 6].map(n => message(`x${n}`, T + n, busy))],
  ]);
  const fake = session(history, new Set(['a', 'c', 'x1', 'x2', 'x3', 'x4', 'x5', 'x6']));
  recovery.ready(fake.replay);
  assert.deepEqual(await recovery.lastPass, { chats: 2, replayed: 9, settled: 9, failed: 0, pendingMissing: 0, windowExceeded: 0,
    changes: { chats: 0, edited: 0, deleted: 0, editedBeforeReplay: 0 } });
  // b1 is in the boundary. The self-sent s is never fed, and the unfinished b holds the cursor before c.
  assert.deepEqual(fake.replayed, ['a', 'b', 'c', 'x1', 'x2', 'x3', 'x4', 'x5', 'x6']);
  assert.deepEqual(fake.fetched, [[group, 5], [busy, 5], [busy, 10]]);
  assert.deepEqual(recovery.cursors(), new Map([
    [group, { after_ms: (T + 2) * 1000, boundary_ids: ['s'] }],
    [busy, { after_ms: (T + 6) * 1000, boundary_ids: ['x6'] }],
  ]));
  assert(lines.every(line => !line.startsWith('ALERT')));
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

test('a full window keeps growing past the cursor boundary until it contains an older message', async t => {
  const stateDirectory = await temporaryDirectory(t);
  const recovery = await InboundRecovery.open({
    accountId: 'fixture', stateDirectory, cutCursor: null, maxMessagesPerChat: 2, log() {},
  });
  const boundary = message('boundary', T);
  await recovery.bound(group, boundary);
  recovery.inbound(group, boundary, Promise.resolve(true));
  await recovery.flush();
  const rows = [
    ...[4, 3, 2, 1].map(n => message(`old-${n}`, T - n)), boundary,
    ...[1, 2, 3].map(n => message(`new-${n}`, T + n)),
  ];
  const ids = ['new-1', 'new-2', 'new-3'];
  const fake = session(new Map([[group, rows]]), new Set(ids));
  recovery.ready(fake.replay);
  assert.equal((await recovery.lastPass)?.windowExceeded, 0);
  assert.deepEqual(fake.fetched, [[group, 2], [group, 4], [group, 8]]);
  assert.deepEqual(fake.replayed, ids);
});

test('a full window at the upper limit alerts and holds the cursor until missed history becomes visible', async t => {
  const stateDirectory = await temporaryDirectory(t);
  await chmod(stateDirectory, 0o700);
  const cutCursor = join(stateDirectory, 'cut.json');
  const cursor = { after_ms: T * 1000, boundary_ids: [] };
  await writeFile(cutCursor, JSON.stringify({ format: CUT_CURSOR_FORMAT, generation: 1, chats: { [group]: cursor } }));
  const lines: string[] = [];
  const options = { accountId: 'fixture', stateDirectory, cutCursor, maxMessagesPerChat: 100, log: (line: string) => lines.push(line) };
  const missed = message('first-parked-inbound', T + 1);
  const parked = Array.from({ length: 2_000 }, (_, index) => message(`parked-${index}`, T + 2 + index));
  const live = message('live', T + 2_002);
  const recovery = await InboundRecovery.open(options);
  const full = session(new Map([[group, [missed, ...parked]]]), new Set(parked.map(row => row.id._serialized)));
  recovery.ready(full.replay);
  await recovery.flush();
  assert.deepEqual(full.fetched, [100, 200, 400, 800, 1_600, 2_000].map(limit => [group, limit]));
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
  assert.deepEqual(reopened.cursors().get(group), { after_ms: (T + 2_002) * 1000, boundary_ids: ['live'] });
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

test('messages of a group bound while the leaf was away are offered, older ones and other chats are not', async t => {
  const lines: string[] = [];
  const recovery = await InboundRecovery.open({
    accountId: 'fixture', stateDirectory: await temporaryDirectory(t), cutCursor: null, maxMessagesPerChat: 5, log: line => lines.push(line),
  });
  const known = message('known', T);
  await recovery.bound(group, known);
  recovery.inbound(group, known, Promise.resolve(true));
  await recovery.flush();
  const unbound = '500-600@g.us';
  const rows = [message('before', T - 1, busy), message('own', T + 1, busy, true), message('n1', T + 2, busy), message('n2', T + 3, busy)];
  const fake = session(new Map([[group, [known]], [busy, rows], [unbound, [message('other', T + 1, unbound)]]]), new Set(['n1', 'other']));
  const { replay } = fake.replay;
  // Core names a binding for the one group only.
  fake.replay.replay = async item => {
    if (item.from === busy) void recovery.bound(busy, item);
    return replay(item);
  };
  const gates: string[] = [];
  fake.replay.hold = chats => gates.push(`hold ${[...chats]}`);
  fake.replay.release = chat => gates.push(`release ${chat}`);
  const asked: number[] = [];
  let failing = true;
  fake.replay.activeGroups = async since => {
    asked.push(since);
    if (failing) throw new Error('synthetic');
    return [group, busy, unbound];
  };
  recovery.ready(fake.replay);
  await recovery.flush();
  assert.deepEqual(fake.replayed, []);
  assert(lines.includes('ALERT whatsapp_leaf recovery_new_groups_unread groups=1'));

  // A later message elsewhere does not hide the gap from the next session.
  failing = false;
  gates.length = lines.length = 0;
  const later = message('later', T + 10);
  recovery.inbound(group, later, Promise.resolve(true));
  await recovery.flush();
  recovery.ready(fake.replay);
  await recovery.flush();
  assert.deepEqual(asked, [T * 1000, T * 1000]);
  assert.deepEqual(fake.replayed, ['n1', 'n2', 'other']);
  assert.deepEqual(gates.filter(line => !line.includes(group)), [`hold ${busy},${unbound}`, `release ${busy}`, `release ${unbound}`]);
  // The unfinished n2 is read again as part of a tracked chat.
  assert.deepEqual(recovery.cursors().get(busy), { after_ms: (T + 2) * 1000, boundary_ids: ['n1'] });
  assert.equal(recovery.cursors().has(unbound), false);
  assert(lines.every(line => !line.startsWith('ALERT')));
});

test('a late unconfirmed live input behind the cursor is fetched by ID on reconnect', async t => {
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

test('a successful history retry looks up pending IDs and keeps a missing one for the next sessions', async t => {
  const stateDirectory = await temporaryDirectory(t);
  await chmod(stateDirectory, 0o700);
  const lines: string[] = [];
  const options = { accountId: 'fixture', stateDirectory, cutCursor: null, maxMessagesPerChat: 5, log: (line: string) => lines.push(line) };
  const recovery = await InboundRecovery.open(options);
  await recovery.bound(group, message('first', T));
  recovery.inbound(group, message('gone', T - 1), Promise.resolve(false));
  recovery.inbound(group, message('lookup-failed', T - 2), Promise.resolve(false));
  await recovery.flush();
  const fake = session(new Map([[group, [message('gap', T + 1)]]]), new Set(['gap']));
  const { fetchRecent } = fake.replay;
  let calls = 0;
  fake.replay.fetchRecent = async (chat, limit) => {
    if (++calls === 1) throw new Error('synthetic_failure');
    return fetchRecent(chat, limit);
  };
  const lookedUp: string[] = [];
  fake.replay.fetchById = async id => {
    lookedUp.push(id);
    if (id === 'lookup-failed') throw new Error('synthetic_lookup_failure');
    return undefined;
  };
  t.mock.timers.enable({ apis: ['setTimeout'] });
  recovery.ready(fake.replay);
  await setImmediate();
  assert.equal(calls, 1);
  assert.deepEqual(lookedUp, []);
  t.mock.timers.tick(2_000);
  const pass = await recovery.lastPass;
  assert.deepEqual([calls, pass?.chats, pass?.failed, pass?.pendingMissing], [2, 1, 1, 1]);
  assert.deepEqual(lookedUp, ['gone', 'lookup-failed']);
  assert.deepEqual(fake.replayed, ['gap']);
  const state = JSON.parse(await readFile(join(stateDirectory, RECOVERY_STATE_FILE), 'utf8'));
  assert.deepEqual(state.chats[group].pending_ids, ['gone', 'lookup-failed']);
  assert(lines.includes('whatsapp_leaf recovery chats=1 replayed=1 settled=1 failed=1 pending_missing=1 window_exceeded=0'));
  assert(lines.every(line => !line.startsWith('ALERT')));
  t.mock.timers.reset();
  // The count survives a restart. The third session without the message gives it up with an alert.
  for (const [expected, alerts] of [[['gone', 'lookup-failed'], 0], [['lookup-failed'], 1], [['lookup-failed'], 1]] as const) {
    const next = await InboundRecovery.open(options);
    next.ready(fake.replay);
    await next.flush();
    const kept = JSON.parse(await readFile(join(stateDirectory, RECOVERY_STATE_FILE), 'utf8'));
    assert.deepEqual(kept.chats[group].pending_ids, expected);
    assert.equal(lines.filter(line => line === 'ALERT whatsapp_leaf recovery_pending_missing messages=1').length, alerts);
  }
});

test('a timed-out read is not repeated and the chat gets its live messages back', async t => {
  const stateDirectory = await temporaryDirectory(t);
  const lines: string[] = [];
  const recovery = await InboundRecovery.open({
    accountId: 'fixture', stateDirectory, cutCursor: null, maxMessagesPerChat: 5, log: line => lines.push(line),
  });
  await recovery.bound(group, message('first', T));
  const fake = session(new Map(), new Set());
  let reads = 0;
  const released: string[] = [];
  fake.replay.fetchRecent = async () => { reads += 1; throw new DOMException('synthetic', 'TimeoutError'); };
  fake.replay.release = chat => { released.push(chat); };
  recovery.ready(fake.replay);
  assert.equal((await recovery.lastPass)?.failed, 1);
  assert.deepEqual([reads, released], [1, [group]]);
  assert(lines.includes('ALERT whatsapp_leaf recovery_history_unread chats=1'));
});

test('few chats are read while many replays wait for Core', async t => {
  const stateDirectory = await temporaryDirectory(t);
  const recovery = await InboundRecovery.open({
    accountId: 'fixture', stateDirectory, cutCursor: null, maxMessagesPerChat: 300, log() {},
  });
  const chats = Array.from({ length: 20 }, (_, n) => `${n}-7@g.us`);
  for (const chat of chats) await recovery.bound(chat, message(`first-${chat}`, T, chat));
  const answers: (() => void)[] = [];
  const history = new Map(chats.map(chat => [chat, Array.from({ length: 200 }, (_, n) => message(`${chat}-${n}`, T + n, chat))]));
  const fake = session(history, new Set());
  let most = 0;
  fake.replay.replay = () => new Promise(resolve => {
    answers.push(() => resolve(true));
    most = Math.max(most, answers.length);
  });
  recovery.ready(fake.replay);
  let answered = 0;
  while (answered < 4_000) {
    await setImmediate();
    answered += answers.length;
    for (const answer of answers.splice(0)) answer();
  }
  assert.equal((await recovery.lastPass)?.settled, 4_000);
  assert(most <= 500 + 4 * 200, `${most} replays waited at once`);
});

test('retries wait until every other chat is done and hold only their own live messages', async t => {
  const stateDirectory = await temporaryDirectory(t);
  await chmod(stateDirectory, 0o700);
  const lines: string[] = [];
  const recovery = await InboundRecovery.open({
    accountId: 'fixture', stateDirectory, cutCursor: null, maxMessagesPerChat: 5, log: line => lines.push(line),
  });
  // Failing chats first, then a healthy one.
  const broken = [1, 2, 3].map(n => `${n}-1@g.us`);
  for (const chat of [...broken, group]) await recovery.bound(chat, message(`first-${chat}`, T, chat));
  const fake = session(new Map(), new Set());
  const failures = new Map(broken.map((chat, index) => [chat, index + 1]));
  const steps: string[] = [];
  fake.replay.fetchRecent = async chat => {
    steps.push(`read ${chat}`);
    const remaining = failures.get(chat) ?? 0;
    if (remaining > 0) {
      failures.set(chat, remaining - 1);
      throw new Error('synthetic_history_failure');
    }
    return [];
  };
  fake.replay.release = chat => { steps.push(`release ${chat}`); };
  t.mock.timers.enable({ apis: ['setTimeout'] });
  recovery.ready(fake.replay);
  const reads = broken.map(chat => `read ${chat}`);
  await setImmediate();
  assert.deepEqual(steps.splice(0), [...reads, `read ${group}`, `release ${group}`]);
  for (const [index, wait] of [2_000, 10_000].entries()) {
    t.mock.timers.tick(wait - 1);
    await setImmediate();
    assert.deepEqual(steps, []);
    assert(lines.every(line => !line.startsWith('ALERT')));
    t.mock.timers.tick(1);
    await setImmediate();
    assert.deepEqual(steps.splice(0), [...reads.slice(index), `release ${broken[index]}`,
      ...(index === 1 ? [`release ${broken[2]}`] : [])]);
  }
  const pass = await recovery.lastPass;
  assert.deepEqual([pass?.chats, pass?.failed], [3, 1]);
  assert.deepEqual(lines.filter(line => line.startsWith('ALERT')), ['ALERT whatsapp_leaf recovery_history_unread chats=1']);
});

test('aborting an unread chat during backoff ends the pass without an alert', async t => {
  const stateDirectory = await temporaryDirectory(t);
  const lines: string[] = [];
  const recovery = await InboundRecovery.open({
    accountId: 'fixture', stateDirectory, cutCursor: null, maxMessagesPerChat: 5, log: line => lines.push(line),
  });
  await recovery.bound(group, message('first', T));
  const controller = new AbortController();
  const fake = session(new Map(), new Set());
  const released: string[] = [];
  fake.replay.release = chat => { released.push(chat); };
  t.mock.timers.enable({ apis: ['setTimeout'] });
  recovery.ready({ ...fake.replay, signal: controller.signal });
  await setImmediate();
  t.mock.timers.tick(2_000);
  await setImmediate();
  assert.equal(fake.fetched.length, 2);
  assert.deepEqual(released, []);
  controller.abort();
  assert.equal((await recovery.lastPass)?.failed, 0);
  assert.equal(fake.fetched.length, 2);
  assert.deepEqual(released, [group]);
  assert(lines.every(line => !line.startsWith('ALERT')));
});
