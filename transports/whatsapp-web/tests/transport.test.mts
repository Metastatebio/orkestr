import assert from 'node:assert/strict';
import { EventEmitter, once } from 'node:events';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setImmediate } from 'node:timers/promises';
import { after, test } from 'node:test';
import whatsapp from 'whatsapp-web.js';
import type { MessageMedia, MessageSendOptions } from 'whatsapp-web.js';
import exchange from '../../../tests/contracts/whatsapp/v1/exchange.json' with { type: 'json' };
import type { EnvelopeV1, EnvelopeV1Send, Scope } from '../../../tests/contracts/whatsapp/v1/bindings.mjs';
import { AckCorrelations } from '../src/ack-correlations.mjs';
import type { CorePort, Frame } from '../src/core-peer.mjs';
import { createProvider, type Provider, type ProviderEvents, type ProviderMessage } from '../src/provider.mjs';
import { WhatsAppTransport } from '../src/transport.mjs';
import { MAX_CONTROL_BYTES, record, sha256, validateEnvelope } from '../src/wire.mjs';

const scope: Scope = { account_id: 'fixture-account', chat_id: '100-200@g.us', chat_kind: 'group', binding_id: 'fixture-binding' };
const ownId = '123@c.us';
const epoch = '9007199254740993';
const nextEpoch = '9007199254740994';
const text = '  Grüße 👎\r\n\n';
const bytes = Buffer.from([0, 0x80, 0xff, 13, 10]);
const send: EnvelopeV1Send = {
  schema_version: 1, kind: 'send', scope, session_epoch: epoch, attempt_id: 'attempt-fixture', send_id: 'send-fixture',
  sequence: epoch, action: { type: 'message', text, quoted_provider_message_id: 'quoted-provider-id' },
};

function message(overrides: Partial<ProviderMessage> = {}): ProviderMessage {
  return {
    id: { fromMe: false, remote: scope.chat_id, id: 'value', _serialized: 'original-message' },
    from: scope.chat_id, to: ownId, author: '456@lid', fromMe: false, ack: whatsapp.MessageAck.ACK_SERVER,
    body: text, type: whatsapp.MessageTypes.TEXT, hasMedia: false, hasQuotedMsg: false, rawData: {},
    downloadMedia: async () => { throw new Error('unexpected_download'); },
    getQuotedMessage: async () => undefined,
    ...overrides,
  };
}

class MockProvider extends EventEmitter<ProviderEvents> implements Provider {
  starts = 0;
  closes = 0;
  account = ownId;
  calls: [string, string | MessageMedia, MessageSendOptions][] = [];
  result = async (): Promise<ProviderMessage | undefined> => message({ fromMe: true, to: scope.chat_id });
  ownId() { return this.account; }
  async initialize() { this.starts += 1; }
  async destroy() { this.closes += 1; }
  async sendMessage(chat: string, content: string | MessageMedia, options: MessageSendOptions) {
    this.calls.push([chat, content, options]);
    return this.result();
  }
}

class MockCore extends EventEmitter implements CorePort {
  #controller = new AbortController();
  get signal() { return this.#controller.signal; }
  reports: EnvelopeV1[] = [];
  acks: unknown[] = [];
  requests: { method: string; value: unknown; bytes?: Buffer }[] = [];
  mediaLimits: { max_bytes: number; mime_types: string[] } | null = { max_bytes: 10, mime_types: ['image/png'] };
  download = bytes;
  async request(method: string, value: unknown, payload?: Buffer): Promise<Frame> {
    this.requests.push({ method, value, ...(payload && { bytes: payload }) });
    switch (method) {
      case 'observe_inbound': return { value: { scope, sequence: epoch, media_limits: this.mediaLimits }, bytes: Buffer.alloc(0) };
      case 'stage_attachment': return { value: 'synthetic-content', bytes: Buffer.alloc(0) };
      case 'read_attachment': return { value: 'synthetic-content', bytes: this.download };
      default: throw new Error('unexpected_core_request');
    }
  }
  report(value: unknown) {
    assert(Buffer.byteLength(JSON.stringify(value)) <= MAX_CONTROL_BYTES);
    if (record(value) && value.kind === 'provider_ack') {
      this.acks.push(value);
      this.emit('ack', value);
      return;
    }
    assert(validateEnvelope(value), JSON.stringify(validateEnvelope.errors));
    this.reports.push(value);
  }
  close() { this.#controller.abort(); }
}

const temporaryDirectories: string[] = [];
after(() => Promise.all(temporaryDirectories.map(directory => rm(directory, { recursive: true }))));

async function setup(core = new MockCore(), sessionEpoch = epoch, directory?: string) {
  if (!directory) {
    directory = await mkdtemp(join(tmpdir(), 'orkestr-wa-acks-'));
    temporaryDirectories.push(directory);
  }
  const correlations = await AckCorrelations.open(directory);
  const provider = new MockProvider();
  const transport = new WhatsAppTransport(core, provider, { accountId: scope.account_id, epoch: sessionEpoch, ownId },
    1000, () => {}, correlations);
  return { core, provider, transport, directory };
}

async function ready({ transport, provider }: Awaited<ReturnType<typeof setup>>) {
  await transport.start();
  provider.emit('ready');
  await setImmediate();
}

test('disconnect fences the old client and a fresh Core epoch explicitly reconnects', async () => {
  const first = await setup();
  await ready(first);
  first.provider.emit('disconnected', 'CONFLICT');
  await setImmediate();
  first.provider.emit('ready');
  first.provider.emit('message_create', message());
  await first.transport.dispatch(send);
  assert.equal(first.provider.starts, 1);
  assert.equal(first.provider.closes, 1);
  assert.equal(first.core.requests.length, 0);
  assert.equal(first.provider.calls.length, 0);
  assert.deepEqual(first.core.reports.filter(r => r.kind === 'session').map(r => [r.state, r.sequence]),
    [['connecting', '1'], ['ready', '2'], ['disconnected', '3']]);
  const second = await setup(new MockCore(), nextEpoch);
  await ready(second);
  await second.transport.dispatch(send);
  assert.equal(second.provider.calls.length, 0);
  assert.equal(second.core.reports.find(r => r.kind === 'failure')?.code, 'session_fence_mismatch');
  await second.transport.dispatch({ ...send, session_epoch: nextEpoch });
  assert.equal(second.provider.calls.length, 1);
  await second.transport.close();
});

test('an authentication failure fences sends and a later ready callback', async () => {
  for (const event of ['auth_failure', 'qr', 'ready'] as const) {
    const { core, provider, transport } = await setup();
    await transport.start();
    provider.account = '999@c.us';
    provider.emit(event);
    await setImmediate();
    provider.emit('ready');
    await transport.dispatch(send);
    assert.deepEqual(core.reports.filter(r => r.kind === 'session').map(r => r.state), ['connecting', 'authentication_required']);
    assert.equal(provider.starts, 1);
    assert.equal(provider.closes, 1);
    assert.equal(provider.calls.length, 0);
  }
});

test('duplicates retain stable identity and Core sequence across sessions', async () => {
  const first = await setup();
  await ready(first);
  first.provider.emit('message_create', message());
  first.provider.emit('message_create', message());
  await setImmediate();
  await first.transport.close();
  const second = await setup(new MockCore(), nextEpoch);
  await ready(second);
  second.provider.emit('message_create', message());
  await setImmediate();
  const events = [...first.core.reports, ...second.core.reports].filter(r => r.kind === 'inbound_event');
  assert.equal(events.length, 3);
  assert.equal(new Set(events.map(r => r.event_id)).size, 1);
  assert.deepEqual(events.map(r => r.sequence), [epoch, epoch, epoch]);
  assert.deepEqual(events.map(r => r.sender_id), ['456@lid', '456@lid', '456@lid']);
  assert.deepEqual(events[0]?.change, { type: 'message', attachments: [], text });
  await second.transport.close();
});

test('edits require a provider mutation key and deletes refer to the original message', async () => {
  const fixture = await setup();
  await ready(fixture);
  const { core, provider, transport } = fixture;
  const original = message();
  provider.emit('message_create', original);
  provider.emit('message_edit', original, 'missing revision key');
  provider.emit('message_edit', message({ latestEditMsgKey: { ...original.id, _serialized: 'edit-key' } }), ' edited ');
  provider.emit('message_revoke_everyone', message({ protocolMessageKey: original.id }));
  await setImmediate();
  const events = core.reports.filter(r => r.kind === 'inbound_event');
  assert.deepEqual(events.map(r => r.change.type).sort(), ['delete', 'edit', 'message']);
  assert(events.some(r => r.change.type === 'edit' && r.change.text === ' edited '));
  assert.equal(new Set(events.map(r => r.provider_message_id)).size, 1);
  assert.equal(new Set(events.map(r => r.event_id)).size, 3);
  assert.equal(core.reports.find(r => r.kind === 'failure')?.code, 'unsupported_message_class');
  await transport.close();
});

test('an oversized inbound completion reports a bounded failure and the next event is forwarded', async () => {
  const fixture = await setup();
  await ready(fixture);
  const { core, provider, transport } = fixture;
  // The text alone fits as UTF-8. JSON escapes push the framed completion over the limit.
  provider.emit('message_create', message({ body: 'ä\u0000'.repeat(35_000) }));
  await setImmediate();
  const observation = core.requests.find(r => r.method === 'observe_inbound')?.value;
  assert(record(observation));
  const failure = core.reports.find(r => r.kind === 'failure');
  assert.equal(failure?.code, 'unsupported_message_class');
  assert.deepEqual(failure.failed, { operation: 'inbound', scope, event_id: observation.event_id });
  assert(!core.reports.some(r => r.kind === 'inbound_event'));
  assert.equal(core.signal.aborted, false);
  provider.emit('message_create', message({ id: { ...message().id, _serialized: 'next-message' } }));
  await setImmediate();
  assert.deepEqual(core.reports.filter(r => r.kind === 'inbound_event').map(r => r.provider_message_id), ['next-message']);
  await transport.close();
});

test('media stages separate binary bytes, preserves caption and checks the send digest', async () => {
  const fixture = await setup();
  await ready(fixture);
  const { core, provider, transport } = fixture;
  const media = new whatsapp.MessageMedia('image/png', bytes.toString('base64'), 'synthetic.png');
  provider.emit('message_create', message({ type: whatsapp.MessageTypes.IMAGE, hasMedia: true, downloadMedia: async () => media }));
  await setImmediate();
  const observed = core.reports.find(r => r.kind === 'inbound_event');
  assert(observed?.change.type === 'message');
  assert.equal(observed.change.text, text);
  const [attachment] = observed.change.attachments;
  assert(attachment);
  assert.equal(attachment.sha256, sha256(bytes));
  assert.equal(attachment.size_bytes, String(bytes.length));
  assert.deepEqual(core.requests.find(r => r.method === 'stage_attachment')?.bytes, bytes);
  assert(send.action.type === 'message');
  const dispatch = { ...send, action: { ...send.action, attachment } };
  await transport.dispatch(dispatch);
  const [call] = provider.calls;
  assert(call && call[1] instanceof whatsapp.MessageMedia);
  assert.deepEqual(Buffer.from(call[1].data, 'base64'), bytes);
  assert.equal(call[2].caption, text);
  core.download = Buffer.from('wrong');
  await transport.dispatch({ ...dispatch, attempt_id: 'mismatched' });
  assert.equal(provider.calls.length, 1);
  assert.equal(core.reports.find(r => r.kind === 'failure')?.code, 'invalid_attachment');
  core.mediaLimits = null;
  let downloads = 0;
  provider.emit('message_create', message({ type: whatsapp.MessageTypes.VIDEO, hasMedia: true,
    downloadMedia: async () => { downloads += 1; return media; } }));
  await setImmediate();
  assert.equal(downloads, 0);
  assert(core.reports.some(r => r.kind === 'failure' && r.code === 'unsupported_message_class'));
  await transport.close();
});

test('byte-exact send forwards raw ack values and reports acceptance separately', async () => {
  const fixture = await setup();
  await ready(fixture);
  const { core, provider, transport } = fixture;
  await transport.dispatch(send);
  const [call] = provider.calls;
  assert(call && typeof call[1] === 'string');
  assert.deepEqual(Buffer.from(call[1]), Buffer.from(text));
  assert.deepEqual(call[2], { sendSeen: false, parseVCards: false, ignoreQuoteErrors: false, linkPreview: false, quotedMessageId: 'quoted-provider-id' });
  const accepted = core.reports.find(r => r.kind === 'receipt');
  assert.deepEqual(accepted?.result, { state: 'accepted', provider_message_id: 'original-message' });
  assert.equal(accepted?.attempt_id, send.attempt_id);
  const observed = once(core, 'ack', { signal: AbortSignal.timeout(1000) });
  provider.emit('message_ack', message({ fromMe: true, to: scope.chat_id }), 3);
  const [delivery] = await observed;
  assert.equal(delivery.send_id, send.send_id);
  assert.equal(delivery.attempt_id, send.attempt_id);
  assert.deepEqual(core.acks.map(a => record(a) && a.ack), [1, 3]);
  await transport.dispatch({ ...send, action: { type: 'mark_read', through_provider_message_id: 'proof' } });
  assert.equal(provider.calls.length, 1);
  assert.equal(core.reports.find(r => r.kind === 'failure')?.code, 'unsupported_message_class');
  await transport.close();
});

test('a pending send keeps its raw ID and only a positive async ack yields acceptance', async () => {
  const fixture = await setup();
  await ready(fixture);
  const { core, provider, transport } = fixture;
  const localMessage = message({ fromMe: true, to: scope.chat_id, ack: whatsapp.MessageAck.ACK_PENDING });
  provider.result = async () => localMessage;
  await transport.dispatch(send);
  assert(!core.reports.some(r => r.kind === 'receipt'));
  assert.deepEqual(core.acks.map(a => record(a) && [a.ack, a.provider_message_id, a.send_id, a.attempt_id]),
    [[0, localMessage.id._serialized, send.send_id, send.attempt_id]]);
  const observed = once(core, 'ack', { signal: AbortSignal.timeout(1000) });
  provider.emit('message_ack', localMessage, whatsapp.MessageAck.ACK_SERVER);
  await observed;
  assert.deepEqual(core.reports.find(r => r.kind === 'receipt')?.result,
    { state: 'accepted', provider_message_id: localMessage.id._serialized });
  await transport.close();
});

test('a fresh epoch correlates replayed acks even when the previous Core socket lost the whole send result', async () => {
  const first = await setup();
  await ready(first);
  const outgoing = message({ fromMe: true, to: scope.chat_id, ack: whatsapp.MessageAck.ACK_PENDING });
  first.provider.result = async () => outgoing;
  const report = first.core.report.bind(first.core);
  first.core.report = value => {
    if (record(value) && (value.kind === 'receipt' || value.kind === 'provider_ack')) first.core.close();
    else report(value);
  };
  await first.transport.dispatch(send);
  await first.transport.close();
  assert(first.core.signal.aborted);
  assert.deepEqual(first.core.acks, []);
  assert(!first.core.reports.some(r => r.kind === 'receipt'));

  const second = await setup(new MockCore(), nextEpoch, first.directory);
  await ready(second);
  for (const chat of ['999@g.us', scope.chat_id, scope.chat_id]) {
    const observed = once(second.core, 'ack', { signal: AbortSignal.timeout(1000) });
    second.provider.emit('message_ack', { ...outgoing, to: chat }, whatsapp.MessageAck.ACK_READ);
    const [ack] = await observed;
    assert.equal(ack.session_epoch, nextEpoch);
    assert.equal(ack.provider_message_id, outgoing.id._serialized);
    assert.equal(ack.chat_id, chat);
    assert.deepEqual([ack.binding_id, ack.send_id, ack.attempt_id], chat === scope.chat_id
      ? [scope.binding_id, send.send_id, send.attempt_id] : [undefined, undefined, undefined]);
  }
  assert.equal(second.provider.calls.length, 0);
  assert(!second.core.reports.some(r => r.kind === 'receipt'));
  await second.transport.close();
});

test('an ack emitted inside the provider send call uses the exact returned ID', { timeout: 2000 }, async () => {
  const fixture = await setup();
  await ready(fixture);
  const { core, provider, transport } = fixture;
  const outgoing = message({ fromMe: true, to: scope.chat_id, ack: whatsapp.MessageAck.ACK_PENDING });
  provider.result = async () => {
    provider.emit('message_ack', outgoing, whatsapp.MessageAck.ACK_DEVICE);
    return outgoing;
  };
  const observed = new Promise<unknown>(resolve => core.on('ack', ack => {
    if (ack.ack === whatsapp.MessageAck.ACK_DEVICE) resolve(ack);
  }));
  await transport.dispatch(send);
  const ack = await observed;
  assert(record(ack));
  assert.equal(ack.provider_message_id, outgoing.id._serialized);
  assert.equal(ack.binding_id, scope.binding_id);
  assert.equal(ack.send_id, send.send_id);
  assert.equal(ack.attempt_id, send.attempt_id);
  await transport.close();
});

test('a missing result, a raw negative ack and a disconnect after dispatch stay unknown', async () => {
  const fixture = await setup();
  await ready(fixture);
  const { core, provider, transport } = fixture;
  provider.result = async () => undefined;
  await transport.dispatch(send);
  provider.result = async () => message({ fromMe: true, to: scope.chat_id, ack: whatsapp.MessageAck.ACK_ERROR });
  await transport.dispatch({ ...send, attempt_id: 'negative-ack' });
  provider.result = async () => {
    provider.emit('disconnected', 'CONFLICT');
    throw new Error('private_provider_diagnostic');
  };
  await transport.dispatch({ ...send, attempt_id: 'disconnect' });
  const results = core.reports.filter(r => r.kind === 'failure');
  assert.deepEqual(results.map(r => r.failed.operation === 'send' && r.failed.dispatch), ['unknown', 'unknown', 'unknown']);
  assert.deepEqual(core.acks.map(a => record(a) && a.ack), [-1]);
  assert(!JSON.stringify(core.reports).includes('private_provider_diagnostic'));
  assert.equal(core.reports.filter(r => r.kind === 'receipt').length, 0);
  assert.equal(provider.calls.length, 3);
});

test('the closed runtime validator accepts the shared Rust-owned exchange fixtures', () => {
  for (const row of exchange) {
    assert(validateEnvelope(row));
    assert(!validateEnvelope({ ...row, unexpected: true }));
  }
});


test('the pinned provider refuses a missing profile before trying to start Chrome', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'orkestr-wa-profile-'));
  try {
    const provider = createProvider({ directory, clientId: 'fixture', chromeExecutable: join(directory, 'missing-browser') },
      new AbortController().signal);
    await assert.rejects(provider.initialize(), { code: 'ENOENT', path: join(directory, 'session-fixture') });
    assert.deepEqual(await readdir(directory), []);
  } finally {
    await rm(directory, { recursive: true });
  }
});
