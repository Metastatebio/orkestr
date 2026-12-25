import assert from 'node:assert/strict';
import { setTimeout as delay } from 'node:timers/promises';
import { afterEach, test } from 'node:test';
import type { CorePort } from '../src/core-peer.mjs';
import { browserActiveGroups, browserMarkRead, browserTyping } from '../src/chat-page.mjs';
import { runChatSignals } from '../src/chat-signals.mjs';

const chat = '100-200@g.us';
const other = '300-400@g.us';

async function until(done: () => boolean) {
  for (let left = 500; !done(); left -= 1) {
    assert(left > 0, 'condition not reached');
    await delay(10);
  }
}

function start(t: { after(fn: () => unknown): void }, list: () => unknown, page: (call: string) => Promise<void> = async () => {}) {
  const session = new AbortController();
  const calls: string[] = [];
  const failed: string[] = [];
  const requests: unknown[] = [];
  let ready = false;
  const core: CorePort = {
    signal: session.signal,
    request: async (method, value) => {
      requests.push([method, value]);
      return { value: list(), bytes: Buffer.alloc(0) };
    },
    report: () => assert.fail('chat signals never reach the send ledger'),
    close: () => assert.fail('chat signals never close the session'),
  };
  const record = (call: string) => { calls.push(call); return page(call); };
  const done = runChatSignals({
    core, session: { account_id: 'a', session_epoch: '7' }, signal: session.signal, ready: () => ready,
    provider: {
      markRead: (id, messages) => record(`read ${id} ${messages.join(',')}`),
      typing: (id, active) => record(`typing ${id} ${active}`),
      offline: () => record('offline'),
    },
    failed: operation => failed.push(operation),
    times: { pollMs: 5, typingMs: 60, spacingMs: 1, callTimeoutMs: 20, pauseMs: 100 },
  });
  const stop = () => { session.abort(); return done; };
  t.after(stop);
  return { calls, failed, requests, stop, begin: () => { ready = true; } };
}

test('accepted messages are marked once and typing repeats until the work ends', async t => {
  let chats = [
    { chat_id: chat, chat_kind: 'group', accepted: ['m1'], working: true },
    { chat_id: other, chat_kind: 'group', accepted: ['n1'], working: false },
  ];
  const run = start(t, () => ({ chats }));
  await delay(30);
  assert.deepEqual(run.requests, []);
  run.begin();
  const typed = () => run.calls.filter(call => call === `typing ${chat} true`).length;
  await until(() => typed() >= 3);
  assert.deepEqual(run.requests[0], ['chat_signals', { account_id: 'a', session_epoch: '7' }]);
  assert.deepEqual(run.calls.slice(0, 3), [`read ${chat} m1`, `typing ${chat} true`, `read ${other} n1`]);
  chats = [{ chat_id: chat, chat_kind: 'group', accepted: ['m2', 'm1'], working: false }];
  await until(() => run.calls.includes(`read ${chat} m2`));
  await delay(50);
  // The chat's own end comes first; the account goes offline after the last one.
  assert.deepEqual(run.calls.slice(-3), [`typing ${chat} false`, 'offline', `read ${chat} m2`]);
  assert.equal(run.calls.filter(call => call.startsWith('read')).length, 3);
  assert.deepEqual(run.failed, []);
  await run.stop();
});

test('failing page calls are reported once, bounded and never thrown', async t => {
  const chats = [{ chat_id: chat, chat_kind: 'group', accepted: ['m1'], working: false }];
  const run = start(t, () => ({ chats }), () => Promise.reject(new Error('page')));
  run.begin();
  await delay(400);
  assert.deepEqual(run.calls, Array(3).fill(`read ${chat} m1`));
  assert.deepEqual(run.failed, ['mark_read']);
  await run.stop();
});

test('a slow receipt runs alone until it returns while typing goes on', async t => {
  const chats = [
    { chat_id: chat, chat_kind: 'group', accepted: ['m1'], working: true },
    { chat_id: other, chat_kind: 'group', accepted: ['n1'], working: false },
  ];
  let answer = () => {};
  const run = start(t, () => ({ chats }), call =>
    call.startsWith('read') ? new Promise(resolve => { answer = resolve; }) : Promise.resolve());
  run.begin();
  const reads = () => run.calls.filter(call => call.startsWith('read'));
  await until(() => run.failed.length > 0 && run.calls.filter(call => call === `typing ${chat} true`).length >= 3);
  assert.deepEqual(reads(), [`read ${chat} m1`]);
  assert.deepEqual(run.failed, ['mark_read']);
  answer();
  await until(() => reads().length > 1);
  // The late success counts: the next one is another message.
  assert.deepEqual(reads(), [`read ${chat} m1`, `read ${other} n1`]);
  await run.stop();
});

test('work that ended is never shown again, however many chats wait', async t => {
  const many = Array.from({ length: 30 }, (_, index) => `${index}-1@g.us`);
  let working = true;
  const run = start(t, () => ({
    chats: many.map(id => ({ chat_id: id, chat_kind: 'group', accepted: [], working })),
  }), () => delay(2));
  run.begin();
  await until(() => run.calls.length >= 3);
  working = false;
  await until(() => run.calls.some(call => call.endsWith(' false')));
  const before = run.calls.length;
  await until(() => run.calls.includes('offline'));
  await delay(100);
  const shown = run.calls.filter(call => call.endsWith(' true'));
  assert(shown.length > 0 && shown.length < many.length, String(shown.length));
  assert(run.calls.slice(before).every(call => !call.endsWith(' true')));
  assert.deepEqual(new Set(run.calls.filter(call => call.endsWith(' false'))),
    new Set(shown.map(call => call.replace(' true', ' false'))));
  assert.equal(run.calls.at(-1), 'offline');
  assert.equal(run.calls.filter(call => call === 'offline').length, 1);
  await run.stop();
});

test('a Core without chat signals is asked rarely and touches nothing', async t => {
  const run = start(t, () => { throw new Error('core_request_incomplete'); });
  run.begin();
  await delay(180);
  assert.equal(run.requests.length, 2);
  assert.deepEqual([run.calls, run.failed], [[], ['poll']]);
  await run.stop();
});

const page = globalThis as { require?: unknown };
afterEach(() => { delete page.require; });

test('the page sends the receipt for the named messages only, grouped by sender', async () => {
  const sent: any[] = [];
  const wid = (id: string) => ({ toString: () => id });
  const modules: Record<string, unknown> = {
    WAWebWidFactory: { createWid: wid },
    WAWebMsgKey: { fromString: (text: string) => { const [, , id, participant] = text.split('_'); return { id, participant: wid(participant!) }; } },
    WAWebSendReadReceiptJob: { getReadReceiptType: (id: unknown) => String(id).endsWith('@g.us') ? 'read' : 'read-self' },
    WAWebSendReceiptJobCommon: { sendAggregateReceipts: async (receipt: unknown) => { sent.push(receipt); } },
  };
  page.require = (name: string) => modules[name];
  await browserMarkRead({ chatId: chat, messageIds: [`false_${chat}_A_1@lid`, `false_${chat}_B_2@lid`, `false_${chat}_C_1@lid`] });
  assert.equal(sent.length, 1);
  assert.equal(String(sent[0].to), chat);
  assert.equal(sent[0].type, 'read');
  assert.match(sent[0].t, /^\d{13}$/);
  assert.deepEqual([...sent[0].groupedReceipt].map(([sender, ids]) => [String(sender), ids]), [['1@lid', ['A', 'C']], ['2@lid', ['B']]]);
});

test('typing makes the account available first and clears with a pause', async () => {
  const calls: string[] = [];
  const modules: Record<string, unknown> = {
    WAWebWidFactory: { createWid: (id: string) => id },
    WAWebPresenceChatAction: { sendPresenceAvailable: async () => { calls.push('available'); } },
    WAWebChatStateBridge: {
      sendChatStateComposing: async (id: string) => { calls.push(`composing ${id}`); },
      sendChatStatePaused: async (id: string) => { calls.push(`paused ${id}`); },
    },
  };
  page.require = (name: string) => modules[name];
  await browserTyping({ chatId: chat, active: true });
  await browserTyping({ chatId: chat, active: false });
  assert.deepEqual(calls, ['available', `composing ${chat}`, `paused ${chat}`]);
});

test('the page names the groups with a message since a time', async () => {
  const rows = [
    { id: { _serialized: '1@g.us' }, t: 10 }, { id: { $1: '2@g.us' }, t: 11 }, { id: { _serialized: '3@g.us' }, t: 9 },
    { id: { _serialized: '4@c.us' }, t: 11 }, { id: { _serialized: '5@g.us' } },
  ];
  page.require = () => ({ Chat: { getModelsArray: () => rows } });
  assert.deepEqual(await browserActiveGroups(10_000), ['1@g.us', '2@g.us']);
});
