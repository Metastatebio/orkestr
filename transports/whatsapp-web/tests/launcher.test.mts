import assert from 'node:assert/strict';
import { EventEmitter, once } from 'node:events';
import { mkdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { test, type TestContext } from 'node:test';
import whatsapp from 'whatsapp-web.js';
import type { Chat } from 'whatsapp-web.js';
import { EXIT_CONFIG, EXIT_OK, runLeaf } from '../src/launcher.mjs';
import type { ProviderMessage } from '../src/provider.mjs';
import { CUT_CURSOR_FORMAT, RECOVERY_STATE_FILE } from '../src/recovery.mjs';
import { FakeCore, syntheticTls, temporaryDirectory } from './harness.mjs';

type Client = InstanceType<typeof whatsapp.Client>;
const accountId = 'synthetic-account';
const ownId = '123@c.us';
const group = '100-200@g.us';
const direct = '2000@c.us';
const author = '456@c.us';
const scope = { account_id: accountId, chat_id: group, chat_kind: 'group', binding_id: 'synthetic-binding' };
const T = 1_700_000_000;

function providerMessage(id: string, time: number, { chat = group, fromMe = false, ack = 1 } = {}): ProviderMessage {
  return {
    id: { fromMe, remote: chat, id, _serialized: id }, from: fromMe ? ownId : chat, to: fromMe ? chat : ownId,
    ...(!fromMe && { author }), fromMe, ack, body: 'synthetic body', type: whatsapp.MessageTypes.TEXT, timestamp: time,
    hasMedia: false, hasQuotedMsg: false, rawData: {},
    downloadMedia: async () => { throw new Error('unexpected_download'); }, getQuotedMessage: async () => undefined,
  };
}

async function leaf(t: TestContext, cut?: unknown) {
  const dir = await temporaryDirectory(t);
  const tls = await syntheticTls(dir);
  const events: string[] = [];
  const { core, socketPath } = await FakeCore.start(t, dir, tls, events);
  for (const name of ['acks', 'state', 'profile/session-fixture']) await mkdir(join(dir, name), { recursive: true, mode: 0o700 });
  const cutCursor = cut ? join(dir, 'cut-cursor.json') : null;
  if (cutCursor) await writeFile(cutCursor, JSON.stringify(cut));
  const configPath = join(dir, 'leaf.json');
  await writeFile(configPath, JSON.stringify({
    format: 'orkestr-whatsapp-leaf-v1', account_id: accountId, own_id: ownId, timeout_ms: 5_000,
    core: {
      socket: socketPath, server_name: 'core.whatsapp.example.invalid',
      server_certificate_sha256: tls.coreFingerprint.replaceAll(':', '').toLowerCase(),
      ca_certificate: tls.ca, client_certificate: tls.leafCert, client_private_key: tls.leafKey,
    },
    profile: { directory: join(dir, 'profile'), client_id: 'fixture', chrome_executable: process.execPath },
    ack_correlation_directory: join(dir, 'acks'),
    recovery: { state_directory: join(dir, 'state'), cut_cursor: cutCursor, max_messages_per_chat: 50 },
  }));
  return { dir, core, events, configPath, stateFile: join(dir, 'state', RECOVERY_STATE_FILE) };
}

const ready = (client: Client) => { setImmediate(() => client.emit('ready')); };

// Stands in for the browser. Counts sessions that initialized and have not been destroyed.
function mockBrowser(t: TestContext, events: string[], start: (client: Client) => void = ready, initialize = true) {
  const browser = { clients: [] as Client[], active: 0, maxActive: 0 };
  if (initialize) {
    t.mock.method(whatsapp.Client.prototype, 'initialize', async function (this: Client) {
      browser.clients.push(this);
      browser.maxActive = Math.max(browser.maxActive, ++browser.active);
      events.push(`initialize:${browser.clients.length}`);
      Object.assign(this, { info: { wid: { _serialized: ownId } }, pupBrowser: Object.assign(new EventEmitter(), { connected: true }) });
      start(this);
    });
  }
  t.mock.method(whatsapp.Client.prototype, 'destroy', async function (this: Client) {
    if (initialize) browser.active -= 1;
    events.push(`destroy:${browser.clients.indexOf(this) + 1}`);
  });
  return browser;
}

function run(configPath: string) {
  const lines: string[] = [];
  const logged = new EventEmitter();
  const shutdown = new AbortController();
  const exit = runLeaf({
    env: { ORKESTR_WA_LEAF_CONFIG: configPath }, signal: shutdown.signal, backoffMs: [20],
    log: line => { lines.push(line); logged.emit('line'); },
  });
  const line = (pattern: RegExp, count = 1) => new Promise<void>(resolve => {
    const check = () => {
      if (lines.filter(entry => pattern.test(entry)).length < count) return;
      logged.off('line', check);
      resolve();
    };
    logged.on('line', check);
    check();
  });
  return { lines, exit, shutdown, line };
}

test('the supervisor closes the old session before Core grants a higher epoch', { timeout: 20_000 }, async t => {
  const fixture = await leaf(t);
  const browser = mockBrowser(t, fixture.events);
  const leafRun = run(fixture.configPath);
  await leafRun.line(/^whatsapp_leaf state=ready epoch=1$/);
  fixture.core.connections[0]!.socket.destroy();
  await leafRun.line(/^whatsapp_leaf state=ready epoch=2$/);
  assert.deepEqual(fixture.events, ['grant:1', 'initialize:1', 'destroy:1', 'grant:2', 'initialize:2']);
  const [first, second] = fixture.core.connections;
  assert(BigInt(second!.epoch!) > BigInt(first!.epoch!));
  assert.equal(browser.maxActive, 1);
  assert(leafRun.lines.includes('whatsapp_leaf state=reconnecting delay_ms=20 reason=core_closed'));
  leafRun.shutdown.abort();
  assert.equal(await leafRun.exit, EXIT_OK);
  assert.equal(fixture.events.at(-1), 'destroy:2');
  assert.equal(browser.active, 0);
  assert.equal(fixture.core.connections.length, 2);
});

test('an ACK under epoch 2 carries the Core IDs of a send whose result Core lost under epoch 1', { timeout: 20_000 }, async t => {
  const fixture = await leaf(t);
  const browser = mockBrowser(t, fixture.events);
  const outgoing = providerMessage('synthetic-outgoing', T, { fromMe: true, ack: 0 });
  let release: ((message: ProviderMessage) => void) | undefined;
  let notify: (() => void) | undefined;
  const dispatched = new Promise<void>(resolve => { notify = resolve; });
  const sendMessage = t.mock.method(whatsapp.Client.prototype, 'sendMessage', () => {
    fixture.events.push('send');
    notify!();
    return new Promise<ProviderMessage>(settle => { release = settle; });
  });
  const leafRun = run(fixture.configPath);
  await leafRun.line(/^whatsapp_leaf state=ready epoch=1$/);
  const first = fixture.core.connections[0]!;
  fixture.core.send(first, {
    schema_version: 1, kind: 'send', scope, session_epoch: first.epoch, attempt_id: 'attempt-1', send_id: 'send-1',
    sequence: '1', action: { type: 'message', text: 'synthetic text' },
  });
  await dispatched;
  first.socket.destroy();
  await delay(100);
  // The old browser stays open while its provider call can still return the message ID.
  assert(!fixture.events.includes('destroy:1'));
  assert(!fixture.events.includes('grant:2'));
  fixture.events.push('result');
  release!(outgoing);
  await leafRun.line(/^whatsapp_leaf state=ready epoch=2$/);
  const acked = once(fixture.core, 'ack');
  browser.clients[1]!.emit('message_ack', outgoing, whatsapp.MessageAck.ACK_READ);
  const [ack, connection] = await acked;
  assert.equal(connection, fixture.core.connections[1]);
  const { observed_at_ms: observed, ...rest } = ack;
  assert.match(observed, /^[1-9][0-9]*$/);
  assert.deepEqual(rest, {
    kind: 'provider_ack', account_id: accountId, chat_id: group, provider_message_id: 'synthetic-outgoing',
    session_epoch: '2', ack: whatsapp.MessageAck.ACK_READ,
    binding_id: 'synthetic-binding', send_id: 'send-1', attempt_id: 'attempt-1',
  });
  assert.equal(sendMessage.mock.callCount(), 1);
  assert.deepEqual(fixture.events, ['grant:1', 'initialize:1', 'send', 'result', 'destroy:1', 'grant:2', 'initialize:2']);
  assert.equal(first.reports.filter(r => r.kind === 'provider_ack' || r.kind === 'receipt').length, 0);
  assert.equal(browser.maxActive, 1);
  leafRun.shutdown.abort();
  assert.equal(await leafRun.exit, EXIT_OK);
});

test('recovery replays messages after the cut once, with live event IDs, and nothing on later reconnects', { timeout: 30_000 }, async t => {
  const fixture = await leaf(t, {
    format: CUT_CURSOR_FORMAT,
    chats: { [group]: { after_ms: T * 1000, boundary_ids: ['b1'] }, [direct]: { after_ms: (T + 10) * 1000, boundary_ids: ['d2'] } },
  });
  const browser = mockBrowser(t, fixture.events);
  const history = new Map<string, ProviderMessage[]>([
    [group, [
      providerMessage('old', T - 5), providerMessage('b1', T), providerMessage('b2', T), providerMessage('g1', T + 1),
      providerMessage('s1', T + 2, { fromMe: true }), providerMessage('g2', T + 3),
    ]],
    [direct, [providerMessage('d1', T + 9, { chat: direct }), providerMessage('d2', T + 10, { chat: direct })]],
  ]);
  t.mock.method(whatsapp.Client.prototype, 'getChatById', async (chat: string) => ({
    fetchMessages: async ({ limit }: { limit: number }) => (history.get(chat) ?? []).slice(-limit),
  }) as unknown as Chat);
  const providerIds = (requests: Record<string, unknown>[]) => requests.map(r => r.provider_message_id);
  const cursor = async () => JSON.parse(await readFile(fixture.stateFile, 'utf8')).chats;
  const seeded = { [direct]: { after_ms: (T + 10) * 1000, boundary_ids: ['d2'] }, [group]: { after_ms: T * 1000, boundary_ids: ['b1'] } };
  const leafRun = run(fixture.configPath);

  await leafRun.line(/^whatsapp_leaf recovery /);
  const [first] = fixture.core.connections;
  assert.deepEqual(providerIds(fixture.core.observed(first!)), ['b2', 'g1', 'g2']);
  assert.deepEqual(providerIds(fixture.core.inboundEvents(first!)), ['b2', 'g1', 'g2']);
  // Core reserved them, but the completions are not yet confirmed by a receipt.
  assert.deepEqual(await cursor(), seeded);

  first!.socket.destroy();
  await leafRun.line(/^whatsapp_leaf recovery /, 2);
  const second = fixture.core.connections[1]!;
  assert.deepEqual(providerIds(fixture.core.observed(second)), ['b2', 'g1', 'g2']);
  assert.deepEqual(fixture.core.inboundEvents(second), []);
  assert.deepEqual(await cursor(), { ...seeded, [group]: { after_ms: (T + 3) * 1000, boundary_ids: ['g2'] } });

  second.socket.destroy();
  await leafRun.line(/^whatsapp_leaf recovery /, 3);
  const third = fixture.core.connections[2]!;
  assert.deepEqual(fixture.core.observed(third), []);
  assert(leafRun.lines.includes('whatsapp_leaf recovery chats=2 replayed=0 settled=0 failed=0 window_exceeded=0'));

  // A live callback for a replayed message uses the same event ID.
  const replayed = new Map(fixture.core.observed(first!).map(r => [r.provider_message_id, r.event_id]));
  const observed = once(fixture.core, 'request');
  browser.clients[2]!.emit('message_create', providerMessage('g1', T + 1));
  await observed;
  await delay(50);
  const live = fixture.core.observed(third);
  assert.deepEqual(live.map(r => [r.provider_message_id, r.event_id]), [['g1', replayed.get('g1')]]);
  assert.deepEqual(fixture.core.inboundEvents(third), []);

  const events = fixture.core.connections.flatMap(connection => fixture.core.inboundEvents(connection));
  assert.equal(events.length, 3);
  assert.equal(new Set(events.map(e => e.event_id)).size, 3);
  assert.equal(((await stat(fixture.stateFile)).mode & 0o777), 0o600);
  assert.equal(browser.maxActive, 1);
  leafRun.shutdown.abort();
  assert.equal(await leafRun.exit, EXIT_OK);
});

for (const [name, start] of [
  ['auth_failure', (client: Client) => { setImmediate(() => client.emit('auth_failure', 'existing_whatsapp_authentication_required')); }],
  ['qr', (client: Client) => { setImmediate(() => client.emit('qr', 'synthetic-qr')); }],
] as const) {
  test(`authentication required after ${name} exits 78 without reopening`, { timeout: 20_000 }, async t => {
    const fixture = await leaf(t);
    const browser = mockBrowser(t, fixture.events, start);
    const leafRun = run(fixture.configPath);
    assert.equal(await leafRun.exit, EXIT_CONFIG);
    assert.deepEqual(fixture.events, ['grant:1', 'initialize:1', 'destroy:1']);
    assert.equal(browser.active, 0);
    assert(leafRun.lines.includes('ALERT whatsapp_leaf authentication_required'));
    assert(!leafRun.lines.some(line => line.includes('reconnecting')));
    await fixture.core.drained(fixture.core.connections[0]!);
    const sessions = fixture.core.connections[0]!.reports.filter(r => r.kind === 'session').map(r => r.state);
    assert.deepEqual(sessions, ['connecting', 'authentication_required']);
  });
}

test('a missing LocalAuth profile exits 78 before Chrome starts and without reopening', { timeout: 20_000 }, async t => {
  const fixture = await leaf(t);
  await rm(join(fixture.dir, 'profile', 'session-fixture'), { recursive: true });
  mockBrowser(t, fixture.events, ready, false);
  const leafRun = run(fixture.configPath);
  assert.equal(await leafRun.exit, EXIT_CONFIG);
  assert.deepEqual(fixture.events, ['grant:1', 'destroy:0']);
  assert(leafRun.lines.includes('ALERT whatsapp_leaf authentication_required'));
  await fixture.core.drained(fixture.core.connections[0]!);
  const reports = fixture.core.connections[0]!.reports;
  assert.deepEqual(reports.filter(r => r.kind === 'failure').map(r => r.code), ['authentication_required']);
  assert.equal(fixture.core.connections.length, 1);
});
