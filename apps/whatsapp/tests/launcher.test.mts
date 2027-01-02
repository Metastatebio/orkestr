import assert from 'node:assert/strict';
import { EventEmitter, once } from 'node:events';
import { chmod, lstat, mkdir, readdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { test, type TestContext } from 'node:test';
import whatsapp from 'whatsapp-web.js';
import type { Chat } from 'whatsapp-web.js';
import { browserGroupCreate, browserImageDraws, browserPhoneNumberIds } from '../src/group-page.mjs';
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

function run(t: TestContext, configPath: string) {
  const lines: string[] = [];
  const logged = new EventEmitter();
  const shutdown = new AbortController();
  t.after(() => shutdown.abort());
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
  const leafRun = run(t, fixture.configPath);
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
  const leafRun = run(t, fixture.configPath);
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

async function until(check: () => boolean | Promise<boolean>) {
  while (!await check()) await delay(10);
}

test('recovery replays history before live messages, confirms each by receipt and replays nothing later', { timeout: 30_000 }, async t => {
  const fixture = await leaf(t, {
    format: CUT_CURSOR_FORMAT, generation: T * 1000,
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
  let fetching: (() => void) | undefined;
  let release: (() => void) | undefined;
  const started = new Promise<void>(resolve => { fetching = resolve; });
  const held = new Promise<void>(resolve => { release = resolve; });
  t.mock.method(whatsapp.Client.prototype, 'getChatById', async (chat: string) => ({
    fetchMessages: async ({ limit }: { limit: number }) => {
      if (chat === group && fetching) {
        fetching();
        fetching = undefined;
        await held;
      }
      return (history.get(chat) ?? []).slice(-limit);
    },
  }) as unknown as Chat);
  const initial = (requests: Record<string, unknown>[]) => requests.filter(r => r.replay_only !== true).map(r => r.provider_message_id);
  const lookups = (requests: Record<string, unknown>[]) => requests.filter(r => r.replay_only === true).map(r => r.provider_message_id);
  const cursor = async () => JSON.parse(await readFile(fixture.stateFile, 'utf8')).chats;
  const leafRun = run(t, fixture.configPath);

  // A live message arrives after the history snapshot, while the fetch is still running. It waits.
  await started;
  const live = providerMessage('L1', T + 9);
  browser.clients[0]!.emit('message_create', live);
  await delay(50);
  const [first] = fixture.core.connections;
  assert.deepEqual(fixture.core.observed(first!), []);
  release!();
  await leafRun.line(/^whatsapp_leaf recovery /);
  history.get(group)!.push(live);
  await until(() => lookups(fixture.core.observed(first!)).includes('L1'));
  assert.deepEqual(initial(fixture.core.observed(first!)), ['b2', 'g1', 'g2', 'L1']);
  assert.deepEqual(fixture.core.inboundEvents(first!).map(r => r.provider_message_id), ['b2', 'g1', 'g2', 'L1']);
  // Each completion is confirmed by its receipt in the same session.
  assert.deepEqual(lookups(fixture.core.observed(first!)).sort(), ['L1', 'b2', 'g1', 'g2']);
  await until(async () => (await cursor())[group].after_ms === (T + 9) * 1000);
  assert.deepEqual(await cursor(), {
    [direct]: { after_ms: (T + 10) * 1000, boundary_ids: ['d2'] }, [group]: { after_ms: (T + 9) * 1000, boundary_ids: ['L1'] },
  });

  first!.socket.destroy();
  await leafRun.line(/^whatsapp_leaf recovery /, 2);
  const second = fixture.core.connections[1]!;
  assert.deepEqual(fixture.core.observed(second), []);
  assert(leafRun.lines.includes('whatsapp_leaf recovery chats=2 replayed=0 settled=0 failed=0 window_exceeded=0'));

  // A live callback for a replayed message uses the same event ID, and Core's receipt skips the completion.
  const replayed = new Map(fixture.core.observed(first!).map(r => [r.provider_message_id, r.event_id]));
  const observed = once(fixture.core, 'request');
  browser.clients[1]!.emit('message_create', providerMessage('g1', T + 1));
  await observed;
  await delay(50);
  assert.deepEqual(fixture.core.observed(second).map(r => [r.provider_message_id, r.event_id]), [['g1', replayed.get('g1')]]);
  assert.deepEqual(fixture.core.inboundEvents(second), []);

  const events = fixture.core.connections.flatMap(connection => fixture.core.inboundEvents(connection));
  assert.equal(new Set(events.map(e => e.event_id)).size, events.length);
  assert.equal(((await stat(fixture.stateFile)).mode & 0o777), 0o600);
  assert.equal(browser.maxActive, 1);
  leafRun.shutdown.abort();
  assert.equal(await leafRun.exit, EXIT_OK);
});

test('live traffic advances the cursor, so a reconnect after many live messages raises no window alert', { timeout: 30_000 }, async t => {
  const fixture = await leaf(t, { format: CUT_CURSOR_FORMAT, generation: T * 1000, chats: { [group]: { after_ms: T * 1000, boundary_ids: [] } } });
  const browser = mockBrowser(t, fixture.events);
  const history: ProviderMessage[] = [];
  t.mock.method(whatsapp.Client.prototype, 'getChatById', async () => ({
    fetchMessages: async ({ limit }: { limit: number }) => history.slice(-limit),
  }) as unknown as Chat);
  const leafRun = run(t, fixture.configPath);
  await leafRun.line(/^whatsapp_leaf recovery /);
  // More live messages than one recovery window holds.
  for (let n = 1; n <= 120; n++) {
    const message = providerMessage(`live-${n}`, T + n);
    history.push(message);
    browser.clients[0]!.emit('message_create', message);
  }
  await until(async () => JSON.parse(await readFile(fixture.stateFile, 'utf8')).chats[group].after_ms === (T + 120) * 1000);
  fixture.core.connections[0]!.socket.destroy();
  await leafRun.line(/^whatsapp_leaf recovery /, 2);
  assert.equal(leafRun.lines.filter(line => line.startsWith('whatsapp_leaf recovery ')).at(-1),
    'whatsapp_leaf recovery chats=1 replayed=0 settled=0 failed=0 window_exceeded=0');
  assert(!leafRun.lines.some(line => line.includes('recovery_window_exceeded')));
  assert.equal(fixture.core.inboundEvents(fixture.core.connections[0]!).length, 120);
  leafRun.shutdown.abort();
  assert.equal(await leafRun.exit, EXIT_OK);
});

test('group commands reach the session and each gets one result with its command ID', { timeout: 20_000 }, async t => {
  const fixture = await leaf(t);
  const chatId = '120000000000000001@g.us';
  const member = '10000000001@c.us';
  const title = 'Synthetic new chat';
  const creates: unknown[] = [];
  const pictures: unknown[] = [];
  const participants = [
    { id: { _serialized: ownId }, isAdmin: false, isSuperAdmin: true },
    { id: { _serialized: member }, isAdmin: false, isSuperAdmin: false },
  ];
  const groupChat = {
    isGroup: true, id: { _serialized: chatId }, name: title, owner: { _serialized: ownId }, createdAt: new Date(T * 1000), participants,
    promoteParticipants: async (ids: string[]) => {
      for (const entry of participants) if (ids.includes(entry.id._serialized)) entry.isAdmin = true;
      return { status: 200 };
    },
    setMessagesAdminsOnly: async () => true,
    setSubject: async (name: string) => { groupChat.name = name; return true; },
    setPicture: async (media: whatsapp.MessageMedia) => { pictures.push([media.mimetype, media.data]); return true; },
  };
  mockBrowser(t, fixture.events, client => {
    Object.assign(client, {
      pupPage: {
        evaluate: async (page: unknown, argument: unknown) => {
          if (page === browserPhoneNumberIds) return argument;
          if (page === browserImageDraws) return argument === 'data:image/png;base64,QQ==';
          assert.equal(page, browserGroupCreate);
          creates.push(argument);
          return { ok: true, gid: chatId, protocol: {} };
        },
      },
    });
    ready(client);
  });
  t.mock.method(whatsapp.Client.prototype, 'getChatById', async (id: string) =>
    (id === chatId ? groupChat : { isGroup: false }) as unknown as Chat);
  const leafRun = run(t, fixture.configPath);
  await leafRun.line(/^whatsapp_leaf state=ready epoch=1$/);
  const connection = fixture.core.connections[0]!;
  const result = async (commandId: string, command: unknown, epoch = connection.epoch) => {
    const answered = new Promise<Record<string, unknown>>(resolve => {
      const check = (value: Record<string, unknown>) => {
        if (value.kind !== 'group_result' || value.command_id !== commandId) return;
        fixture.core.off('report', check);
        resolve(value);
      };
      fixture.core.on('report', check);
    });
    fixture.core.send(connection, {
      schema_version: 1, kind: 'group_command', account_id: accountId, session_epoch: epoch, command_id: commandId, command,
    });
    const { observed_at_ms: observed, ...rest } = await answered;
    assert.match(String(observed), /^[1-9][0-9]*$/);
    return rest;
  };
  const create = { type: 'create_group', request_id: 'synthetic-request', title, participants: [member], admins: [member] };
  const members = [{ participant_id: ownId, admin: true }, { participant_id: member, admin: true }];
  const envelope = { schema_version: 1, kind: 'group_result', account_id: accountId, session_epoch: connection.epoch };
  assert.deepEqual(await result('group-1', create), {
    ...envelope, command_id: 'group-1', result: { state: 'created', request_id: 'synthetic-request', chat_id: chatId, source: 'provider', members },
  });
  assert.deepEqual(await result('group-2', create), {
    ...envelope, command_id: 'group-2', result: { state: 'created', request_id: 'synthetic-request', chat_id: chatId, source: 'journal', members },
  });
  assert.deepEqual(await result('group-3', { type: 'group_metadata', chat_id: chatId }), {
    ...envelope, command_id: 'group-3', result: { state: 'metadata', chat_id: chatId, creator_id: ownId, members },
  });
  assert.deepEqual(await result('group-4', create, '999'), {
    ...envelope, session_epoch: '999', command_id: 'group-4',
    result: { state: 'failed', code: 'session_fence_mismatch', dispatch: 'not_attempted' },
  });
  const updated = { state: 'updated', chat_id: chatId };
  assert.deepEqual((await result('group-5', { type: 'set_group_subject', chat_id: chatId, title: 'Synthetic new name' })).result, updated);
  assert.equal(groupChat.name, 'Synthetic new name');
  assert.deepEqual((await result('group-6', { type: 'set_group_picture', chat_id: chatId, mime: 'image/png', data: 'QQ==' })).result, updated);
  const broken = await result('group-7', { type: 'set_group_picture', chat_id: chatId, mime: 'image/png', data: 'QUE=' });
  assert.deepEqual(broken.result, { state: 'failed', code: 'provider_rejected', dispatch: 'not_attempted' });
  assert.deepEqual(pictures, [['image/png', 'QQ==']]);
  assert.deepEqual(creates, [{ title, participantIds: [member] }]);
  const journal = join(fixture.dir, 'state', 'group-journal');
  assert.equal((await lstat(journal)).mode & 0o777, 0o700);
  const files = await readdir(journal);
  assert.equal(files.length, 1);
  assert.equal((await lstat(join(journal, files[0]!))).mode & 0o777, 0o600);
  assert(!leafRun.lines.some(line => line.includes(chatId) || line.includes(member) || line.includes(title)));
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
    const leafRun = run(t, fixture.configPath);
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

test('a group journal directory that others can access exits 78 before Core is asked', { timeout: 20_000 }, async t => {
  const fixture = await leaf(t);
  await mkdir(join(fixture.dir, 'state', 'group-journal'), { mode: 0o700 });
  await chmod(join(fixture.dir, 'state', 'group-journal'), 0o750);
  mockBrowser(t, fixture.events);
  const leafRun = run(t, fixture.configPath);
  assert.equal(await leafRun.exit, EXIT_CONFIG);
  assert(leafRun.lines.includes('ALERT whatsapp_leaf config_invalid reason=invalid_group_journal_directory'));
  assert.deepEqual(fixture.events, []);
});

test('a missing LocalAuth profile exits 78 before Chrome starts and without reopening', { timeout: 20_000 }, async t => {
  const fixture = await leaf(t);
  await rm(join(fixture.dir, 'profile', 'session-fixture'), { recursive: true });
  mockBrowser(t, fixture.events, ready, false);
  const leafRun = run(t, fixture.configPath);
  assert.equal(await leafRun.exit, EXIT_CONFIG);
  assert.deepEqual(fixture.events, ['grant:1', 'destroy:0']);
  assert(leafRun.lines.includes('ALERT whatsapp_leaf authentication_required'));
  await fixture.core.drained(fixture.core.connections[0]!);
  const reports = fixture.core.connections[0]!.reports;
  assert.deepEqual(reports.filter(r => r.kind === 'failure').map(r => r.code), ['authentication_required']);
  assert.equal(fixture.core.connections.length, 1);
});

test('a Chrome launch failure logs its error and reconnects under the next epoch', { timeout: 20_000 }, async t => {
  const fixture = await leaf(t);
  mockBrowser(t, fixture.events, ready, false);
  // The error puppeteer raised for each session when the leaf ran as root without --no-sandbox.
  const launchError = [
    'Failed to launch the browser process:  Code: 1', '', 'stderr:',
    '[974859:974859:1223/052620.455802:ERROR:content/browser/zygote_host/zygote_host_impl_linux.cc:101] ' +
    'Running as root without --no-sandbox is not supported. See https://crbug.com/638180.',
    '', 'TROUBLESHOOTING: https://pptr.dev/troubleshooting', '',
  ].join('\n');
  t.mock.method(whatsapp.Client.prototype, 'initialize', async function (this: Client) {
    fixture.events.push('initialize');
    // Chrome started and exited within 40 to 110 ms of each grant.
    await delay(50);
    throw new Error(launchError);
  });
  const leafRun = run(t, fixture.configPath);
  await leafRun.line(/^ALERT whatsapp_leaf provider_failed epoch=2 /);
  const alerts = leafRun.lines.filter(line => line.startsWith('ALERT whatsapp_leaf provider_failed'));
  assert.equal(alerts[0], 'ALERT whatsapp_leaf provider_failed epoch=1 code=session_unavailable detail=' +
    JSON.stringify('Error: Failed to launch the browser process: Code: 1 stderr: [974859:974859:1223/052620.455802:ERROR:' +
      'content/browser/zygote_host/zygote_host_impl_linux.cc:101] Running as root without --no-sandbox is not supported. ' +
      'See https://crbug.com/638180. TROUBLESHOOTING: https://pptr.dev/troubleshooting'));
  assert(leafRun.lines.includes('whatsapp_leaf state=reconnecting delay_ms=20 reason=provider_disconnected'));
  leafRun.shutdown.abort();
  assert.equal(await leafRun.exit, EXIT_OK);
  assert.deepEqual(fixture.events.slice(0, 4), ['grant:1', 'initialize', 'destroy:0', 'grant:2']);
});
