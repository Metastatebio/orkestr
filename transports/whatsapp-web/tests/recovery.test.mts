import assert from 'node:assert/strict';
import { chmod, mkdir, readFile, readdir, rm, stat, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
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
    signal: new AbortController().signal,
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
    format: RECOVERY_STATE_FORMAT, account_id: 'synthetic-account',
    chats: {
      [busy]: { after_ms: T * 1000, boundary_ids: [] }, [group]: { after_ms: T * 1000, boundary_ids: ['b1'] },
      '777@c.us': { after_ms: 0, boundary_ids: [] },
    },
  });

  const history = new Map([
    [group, [message('b1', T), message('a', T + 1), message('s', T + 2, group, true), message('b', T + 3), message('c', T + 4)]],
    // More messages arrived than one window holds.
    [busy, [1, 2, 3, 4, 5, 6].map(n => message(`x${n}`, T + n, busy))],
  ]);
  const fake = session(history, new Set(['a', 'c', 'x2', 'x3', 'x4', 'x5', 'x6']));
  recovery.ready(fake.replay);
  assert.deepEqual(await recovery.lastPass, { chats: 2, replayed: 8, settled: 7, failed: 1, windowExceeded: 1 });
  // b1 is in the boundary. The self-sent s is never fed, and the unfinished b holds the cursor before c.
  assert.deepEqual(fake.replayed, ['a', 'b', 'c', 'x2', 'x3', 'x4', 'x5', 'x6']);
  assert.deepEqual(fake.fetched, [[group, 5], [busy, 5], ['777@c.us', 5]]);
  assert.deepEqual(recovery.cursors(), new Map([
    [group, { after_ms: (T + 2) * 1000, boundary_ids: ['s'] }],
    [busy, { after_ms: (T + 6) * 1000, boundary_ids: ['x6'] }],
    ['777@c.us', { after_ms: 0, boundary_ids: [] }],
  ]));
  assert(lines.includes('ALERT whatsapp_leaf recovery_window_exceeded chats=1'));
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
