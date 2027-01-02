import assert from 'node:assert/strict';
import { EventEmitter, once } from 'node:events';
import { existsSync } from 'node:fs';
import { mkdtemp, readdir, readFile, readlink, rm, utimes } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setImmediate } from 'node:timers/promises';
import { after, test } from 'node:test';
import puppeteer, { type Browser, type LaunchOptions } from 'puppeteer';
import whatsapp from 'whatsapp-web.js';
import type { MessageMedia, MessageSendOptions } from 'whatsapp-web.js';
import exchange from '../../../checks/tests/contracts/whatsapp/v1/exchange.json' with { type: 'json' };
import backpressure from '../../../checks/tests/contracts/whatsapp/v1/ingress-backpressure.json' with { type: 'json' };
import type { EnvelopeV1, EnvelopeV1Send, Scope } from '../../../checks/tests/contracts/whatsapp/v1/bindings.mjs';
import { AckCorrelations } from '../src/ack-correlations.mjs';
import { GroupJournal } from '../src/group-journal.mjs';
import type { CorePort, Frame } from '../src/core-peer.mjs';
import { chromeArgs, createProvider, type Provider, type ProviderEvents, type ProviderMessage } from '../src/provider.mjs';
import { InboundRecovery } from '../src/recovery.mjs';
import { WhatsAppTransport, type Final, type SessionObserver } from '../src/transport.mjs';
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
    body: text, type: whatsapp.MessageTypes.TEXT, hasMedia: false, hasQuotedMsg: false, rawData: {}, timestamp: 1_700_000_000,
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
  async fetchRecent(): Promise<ProviderMessage[]> { return []; }
  acks = new Map<string, number>();
  async currentAck(id: string) { return this.acks.get(id); }
  phoneCalls: string[] = [];
  phones = new Map<string, string>();
  async phoneNumberId(id: string): Promise<string | undefined> { this.phoneCalls.push(id); return this.phones.get(id); }
  async markRead() {}
  async typing() {}
  async offline() {}
  groupCalls: string[] = [];
  async createGroup() { this.groupCalls.push('createGroup'); return { ok: false, stage: 'prepared' }; }
  async listGroups() { this.groupCalls.push('listGroups'); return []; }
  async getGroup() { this.groupCalls.push('getGroup'); return undefined; }
  async promoteParticipants() { this.groupCalls.push('promoteParticipants'); }
  async setMessagesAdminsOnly() { this.groupCalls.push('setMessagesAdminsOnly'); return true; }
  async setGroupSubject() { this.groupCalls.push('setGroupSubject'); return true; }
  async setGroupPicture() { this.groupCalls.push('setGroupPicture'); return true; }
}

class MockCore extends EventEmitter implements CorePort {
  #controller = new AbortController();
  get signal() { return this.#controller.signal; }
  reports: EnvelopeV1[] = [];
  acks: unknown[] = [];
  requests: { method: string; value: unknown; bytes?: Buffer }[] = [];
  mediaLimits: { max_bytes: number; mime_types: string[] } | null = { max_bytes: 10, mime_types: ['image/png'] };
  download = bytes;
  refuseStage = false;
  async request(method: string, value: unknown, payload?: Buffer): Promise<Frame> {
    this.requests.push({ method, value, ...(payload && { bytes: payload }) });
    switch (method) {
      case 'observe_inbound': return { value: { scope, sequence: epoch, media_limits: this.mediaLimits }, bytes: Buffer.alloc(0) };
      case 'stage_attachment':
        if (this.refuseStage) throw new Error('core_request_incomplete');
        return { value: 'synthetic-content', bytes: Buffer.alloc(0) };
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

async function setup(core = new MockCore(), sessionEpoch = epoch, directory?: string, timeoutMs = 1000, observer?: SessionObserver) {
  if (!directory) {
    directory = await mkdtemp(join(tmpdir(), 'orkestr-wa-acks-'));
    temporaryDirectories.push(directory);
  }
  const correlations = await AckCorrelations.open(directory);
  const groupDirectory = await mkdtemp(join(tmpdir(), 'orkestr-wa-groups-'));
  temporaryDirectories.push(groupDirectory);
  const groupJournal = await GroupJournal.open(groupDirectory);
  const provider = new MockProvider();
  const transport = new WhatsAppTransport(core, provider, { accountId: scope.account_id, epoch: sessionEpoch, ownId },
    timeoutMs, () => {}, correlations, groupJournal, observer);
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

test('a message that arrives after an outage keeps the time WhatsApp received it', async () => {
  const fixture = await setup();
  await ready(fixture);
  const { core, provider, transport } = fixture;
  const started = Date.now();
  provider.emit('message_create', message());
  provider.emit('message_create', message({
    id: { fromMe: false, remote: scope.chat_id, id: 'live', _serialized: 'live-message' }, timestamp: Math.floor(started / 1000),
  }));
  await setImmediate();
  const times = core.reports.filter(r => r.kind === 'inbound_event').map(r => Number(r.observed_at_ms));
  assert.equal(times[0], 1_700_000_000_000);
  assert.equal(times[1], Math.floor(started / 1000) * 1000);
  await transport.close();
});

test('a full binding retries in order while a reserved replay and another chat can advance', async () => {
  const fixture = await setup();
  const { core, provider, transport } = fixture;
  const direct = backpressure.value.scope;
  const accepted = new Map<string, string>();
  const defaultRequest = core.request.bind(core);
  let full = true;
  core.request = async (method, value, payload) => {
    if (method !== 'observe_inbound' || !record(value) || value.chat_id !== direct.chat_id) {
      return defaultRequest(method, value, payload);
    }
    core.requests.push({ method, value });
    const source = value.provider_message_id;
    assert(typeof source === 'string');
    let sequence = accepted.get(source);
    if (sequence && value.replay_only === true && source === 'source-1') full = false;
    if (!sequence && value.replay_only === true) return { value: null, bytes: Buffer.alloc(0) };
    if (!sequence && full && accepted.size === 8) {
      core.emit('full');
      return { value: backpressure.value, bytes: Buffer.alloc(0) };
    }
    if (!sequence) {
      sequence = String(accepted.size + 1);
      accepted.set(source, sequence);
    }
    if (source === 'source-10') core.emit('drained');
    return { value: { scope: direct, sequence, media_limits: null }, bytes: Buffer.alloc(0) };
  };
  await ready(fixture);
  try {
    const receive = (index: number) => provider.emit('message_create', message({
      from: direct.chat_id, body: `original ${index}`, id: { ...message().id, _serialized: `source-${index}` },
    }));
    const wait = AbortSignal.timeout(8_000);
    const blocked = once(core, 'full', { signal: wait });
    for (let index = 1; index <= 9; index++) receive(index);
    await blocked;
    await setImmediate();
    assert.equal(transport.signal.aborted, false);
    assert.equal(core.signal.aborted, false);
    assert.equal(provider.closes, 0);

    receive(10);
    provider.emit('message_create', message());
    await setImmediate();
    assert(core.reports.some(r => r.kind === 'inbound_event' && r.scope.binding_id === scope.binding_id));
    assert(!core.reports.some(r => r.kind === 'inbound_event' && r.provider_message_id === 'source-9'));
    assert.equal(accepted.size, 8);

    const drained = once(core, 'drained', { signal: wait });
    receive(1);
    await drained;
    await setImmediate();
    const requests = core.requests.map(request => request.value).filter(record);
    const ninth = requests.filter(request => request.provider_message_id === 'source-9');
    assert(ninth.length >= 2);
    assert(ninth.every(request => JSON.stringify(request) === JSON.stringify(ninth[0])));
    assert(requests.some(request => request.provider_message_id === 'source-1' && request.replay_only === true));
    assert(requests.some(request => request.provider_message_id === 'source-10' && request.replay_only === true));
    const resumed = core.reports.filter(r => r.kind === 'inbound_event').filter(r => r.scope.binding_id === direct.binding_id &&
      ['source-9', 'source-10'].includes(r.provider_message_id));
    assert.deepEqual(resumed.map(r => [r.provider_message_id, r.sequence, r.change]), [
      ['source-9', '9', { type: 'message', attachments: [], text: 'original 9' }],
      ['source-10', '10', { type: 'message', attachments: [], text: 'original 10' }],
    ]);
    assert.equal(provider.starts, 1);
    assert.equal(provider.closes, 0);
    assert.equal(core.signal.aborted, false);
    assert(!core.reports.some(r => r.kind === 'failure'));
  } finally {
    await transport.close();
  }
});

test('a quoted message is named by its ID, whatever sender and recipient the library gives it', async () => {
  const quoted = (fromMe: boolean, remote: string, overrides: object): ProviderMessage =>
    message({ fromMe, id: { fromMe, remote, id: 'q', _serialized: `${fromMe}_${remote}_q` }, ...overrides });
  const nobody = undefined as unknown as string;
  const resolved = (id: string) => ({ state: 'resolved', provider_message_id: id });
  const cases: [() => Promise<ProviderMessage | undefined>, object][] = [
    [async () => quoted(true, scope.chat_id, { from: ownId, to: nobody }), resolved(`true_${scope.chat_id}_q`)],
    [async () => quoted(true, scope.chat_id, { from: ownId, to: scope.chat_id }), resolved(`true_${scope.chat_id}_q`)],
    [async () => quoted(false, scope.chat_id, { from: '456@lid', to: nobody }), resolved(`false_${scope.chat_id}_q`)],
    [async () => quoted(true, '900-901@g.us', { from: ownId, to: scope.chat_id }), { state: 'unavailable' }],
    [async () => undefined, { state: 'unavailable' }],
    [async () => { throw new Error('synthetic_failure'); }, { state: 'unavailable' }],
  ];
  for (const [getQuotedMessage, quote] of cases) {
    const fixture = await setup();
    await ready(fixture);
    try {
      fixture.provider.emit('message_create', message({ hasQuotedMsg: true, getQuotedMessage }));
      await setImmediate();
      await setImmediate();
      const report = fixture.core.reports.find(r => r.kind === 'inbound_event');
      assert(report?.kind === 'inbound_event' && report.change.type === 'message');
      assert.deepEqual(report.change.quote, quote);
    } finally {
      await fixture.transport.close();
    }
  }
});

test('closing the session cancels an outstanding Core backpressure timer', async () => {
  const fixture = await setup();
  const { core, provider, transport } = fixture;
  let requests = 0;
  core.request = async () => {
    requests++;
    core.emit('full');
    return { value: { ...backpressure.value, scope, retry_after_ms: 20 }, bytes: Buffer.alloc(0) };
  };
  await ready(fixture);
  const blocked = once(core, 'full', { signal: AbortSignal.timeout(1_000) });
  provider.emit('message_create', message());
  await blocked;
  await setImmediate();
  await transport.close();
  await new Promise(resolve => setTimeout(resolve, 40));
  assert.equal(requests, 1);
  assert.equal(provider.closes, 1);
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

test('Core that takes every type also gets the name of a file the leaf cannot hand over', async () => {
  // Three tries take two seconds of pauses.
  const fixture = await setup(new MockCore(), epoch, undefined, 5000);
  await ready(fixture);
  const { core, provider, transport } = fixture;
  core.mediaLimits = { max_bytes: 10, mime_types: ['image/png', '*/*'] };
  let downloads = 0;
  const receive = async (id: string, rawData: object, media?: MessageMedia, extra: Partial<ProviderMessage> = {}) => {
    provider.emit('message_create', message({
      id: { ...message().id, _serialized: id }, type: whatsapp.MessageTypes.DOCUMENT, hasMedia: true, rawData,
      downloadMedia: async () => { downloads += 1; return media as MessageMedia; }, ...extra,
    }));
    for (;;) {
      const event = core.reports.find(r => r.kind === 'inbound_event' && r.provider_message_id === id);
      if (event?.kind === 'inbound_event' && event.change.type === 'message') return event.change;
      await new Promise(resolve => setTimeout(resolve, 20));
    }
  };
  const small = Buffer.from('zip');
  const zip = new whatsapp.MessageMedia('application/zip', small.toString('base64'), 'a.zip');
  const taken = await receive('taken', { mimetype: 'application/zip', size: small.length }, zip);
  assert.equal(taken.attachments[0]?.media_type, 'application/zip');
  assert.equal(taken.skipped, undefined);
  const large = await receive('large', { mimetype: 'video/mp4', size: 41_943_040, filename: 'holiday.mp4' }, zip);
  assert.equal(downloads, 1);
  assert.equal(large.text, text);
  assert.deepEqual(large.attachments, []);
  assert.deepEqual(large.skipped, [
    { filename: 'holiday.mp4', media_type: 'video/mp4', size_bytes: '41943040', reason: 'too_large' }]);
  const gone = await receive('gone', {});
  assert.equal(downloads, 4);
  assert.deepEqual(gone.skipped, [{ filename: '', media_type: '', reason: 'unavailable' }]);
  // Without a download path the library shows no caption. The raw message has it.
  const pathless = await receive('pathless', { filename: 'plan.docx', caption: 'the plan' }, undefined,
    { hasMedia: false, body: 'thumbnail' });
  assert.equal(pathless.text, 'the plan');
  assert.equal(pathless.skipped?.[0]?.filename, 'plan.docx');
  // Core refuses to store it: one download, and the name comes from the download.
  downloads = 0;
  core.refuseStage = true;
  const refused = await receive('refused', { size: small.length }, zip);
  assert.equal(downloads, 1);
  assert.deepEqual(refused.skipped, [
    { filename: 'a.zip', media_type: 'application/zip', size_bytes: '3', reason: 'unavailable' }]);
  // An edit changes the caption only.
  downloads = 0;
  provider.emit('message_edit', message({ type: whatsapp.MessageTypes.DOCUMENT, hasMedia: true,
    latestEditMsgKey: { ...message().id, _serialized: 'edit-1' },
    downloadMedia: async () => { downloads += 1; return zip; } }), 'new caption');
  await setImmediate();
  const edit = core.reports.filter(r => r.kind === 'inbound_event').at(-1);
  assert(edit?.kind === 'inbound_event' && edit.change.type === 'edit');
  assert.equal(edit.change.text, 'new caption');
  assert.equal(downloads, 0);
  assert(!core.reports.some(r => r.kind === 'failure'));
  await transport.close();
});

test('a burst downloads few files at a time, skips none, and a stuck download keeps its slot', async () => {
  const fixture = await setup(new MockCore(), epoch, undefined, 200);
  await ready(fixture);
  const { core, provider, transport } = fixture;
  core.mediaLimits = { max_bytes: 10, mime_types: ['*/*'] };
  const zip = new whatsapp.MessageMedia('application/zip', Buffer.from('zip').toString('base64'), 'a.zip');
  let active = 0;
  let most = 0;
  let calls = 0;
  const receive = (id: string, downloadMedia: ProviderMessage['downloadMedia']) => {
    provider.emit('message_create', message({ id: { ...message().id, _serialized: id },
      type: whatsapp.MessageTypes.DOCUMENT, hasMedia: true, downloadMedia }));
  };
  const changes = async (count: number) => {
    for (;;) {
      const found = core.reports.flatMap(r => r.kind === 'inbound_event' && r.change.type === 'message' ? [r.change] : []);
      if (found.length >= count) return found;
      await new Promise(resolve => setTimeout(resolve, 5));
    }
  };
  // Together they take longer than one file may: only its own download counts.
  const healthy = async () => {
    active += 1;
    most = Math.max(most, active);
    await new Promise(resolve => setTimeout(resolve, 60));
    active -= 1;
    return zip;
  };
  for (let index = 0; index < 30; index += 1) receive(`burst-${index}`, healthy);
  const burst = await changes(30);
  assert.equal(most, 3);
  assert(burst.every(change => change.attachments.length === 1));
  const returns: (() => void)[] = [];
  for (let index = 0; index < 3; index += 1) {
    receive(`stuck-${index}`, () => { calls += 1; return new Promise((_, reject) => { returns.push(() => reject(new Error('late'))); }); });
  }
  receive('behind', healthy);
  const stuck = (await changes(33)).slice(30);
  assert(stuck.every(change => change.skipped?.[0]?.reason === 'unavailable'));
  assert.equal(calls, 3);
  await new Promise(resolve => setTimeout(resolve, 100));
  assert.equal(active, 0);
  returns[0]!();
  assert.equal((await changes(34))[33]?.attachments.length, 1);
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

test('a send and its later ACK join when the message ID names the chat differently', async () => {
  const { core, provider, transport, ...fixture } = await setup();
  await ready({ core, provider, transport, ...fixture });
  const id = `true_777@lid_value_${ownId}`;
  const split = message({ fromMe: true, to: scope.chat_id, id: { ...message().id, fromMe: true, remote: '777@lid', _serialized: id } });
  provider.result = async () => split;
  await transport.dispatch(send);
  assert.deepEqual(core.reports.find(r => r.kind === 'receipt')?.result, { state: 'accepted', provider_message_id: id });
  const observed = once(core, 'ack', { signal: AbortSignal.timeout(1000) });
  provider.emit('message_ack', split, whatsapp.MessageAck.ACK_DEVICE);
  assert.equal((await observed)[0].attempt_id, send.attempt_id);
  assert.equal(provider.calls.length, 1);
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

test('a late provider result joins an early ACK without repeating the send', { timeout: 3000 }, async t => {
  const fixture = await setup(new MockCore(), epoch, undefined, 30);
  const { core, provider, transport } = fixture;
  t.after(() => transport.close());
  const keepAlive = setTimeout(() => {}, 2500);
  t.after(() => clearTimeout(keepAlive));
  await ready(fixture);

  const outgoing = message({ fromMe: true, to: scope.chat_id, ack: whatsapp.MessageAck.ACK_PENDING });
  const outside = { ...outgoing, id: { ...outgoing.id, _serialized: 'manual-send' } };
  let release: ((result: ProviderMessage) => void) | undefined;
  provider.result = () => new Promise(resolve => {
    release = resolve;
    provider.emit('message_ack', outgoing, whatsapp.MessageAck.ACK_SERVER);
    provider.emit('message_ack', outside, whatsapp.MessageAck.ACK_READ);
  });
  const observed = (predicate: (ack: Record<string, unknown>) => boolean) => new Promise<Record<string, unknown>>(resolve => {
    const listener = (ack: unknown) => {
      if (!record(ack) || !predicate(ack)) return;
      core.off('ack', listener);
      resolve(ack);
    };
    core.on('ack', listener);
  });
  const early = observed(ack => ack.provider_message_id === outgoing.id._serialized && !ack.attempt_id);
  const manual = observed(ack => ack.provider_message_id === outside.id._serialized);
  await transport.dispatch(send);
  const [unjoined, external] = await Promise.all([early, manual]);
  assert.equal(external.attempt_id, undefined);
  assert.equal(core.reports.find(r => r.kind === 'failure')?.code, 'transport_timeout');
  assert(!core.reports.some(r => r.kind === 'receipt'));

  const joined = observed(ack => ack.provider_message_id === outgoing.id._serialized && ack.ack === whatsapp.MessageAck.ACK_SERVER);
  assert(release);
  release(outgoing);
  assert.deepEqual(await joined, { ...unjoined, binding_id: scope.binding_id, send_id: send.send_id, attempt_id: send.attempt_id });
  assert.deepEqual(core.reports.find(r => r.kind === 'receipt')?.result,
    { state: 'accepted', provider_message_id: outgoing.id._serialized });
  assert.equal(core.acks.filter(ack => record(ack) && ack.provider_message_id === outside.id._serialized).length, 1);
  assert.equal(provider.calls.length, 1);
  assert.equal(transport.signal.aborted, false);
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

test('WhatsApp\'s own ACK settles the chat\'s only unclear text send, and nothing else', async t => {
  const now = Math.floor(Date.now() / 1000);
  const own = (overrides: Partial<ProviderMessage> = {}) => message({
    fromMe: true, to: scope.chat_id, from: ownId, timestamp: now + 1, ack: whatsapp.MessageAck.ACK_PENDING, ...overrides,
  });
  const run = async (outgoing: ProviderMessage, prepare?: (fixture: Awaited<ReturnType<typeof setup>>) => Promise<void>,
    ack: number = whatsapp.MessageAck.ACK_DEVICE) => {
    const reasons: string[] = [];
    const fixture = await setup(new MockCore(), epoch, undefined, 1000, { sendUnclear: reason => { reasons.push(reason); } });
    await ready(fixture);
    fixture.provider.result = async () => { throw new TypeError('private_provider_diagnostic'); };
    await fixture.transport.dispatch(send);
    await prepare?.(fixture);
    const observed = once(fixture.core, 'ack', { signal: AbortSignal.timeout(1000) });
    fixture.provider.emit('message_ack', outgoing, ack);
    const [reported] = await observed;
    return { ...fixture, reported, reasons };
  };

  const settled = await run(own());
  assert.deepEqual(settled.reasons, ['TypeError']);
  assert.deepEqual([settled.reported.binding_id, settled.reported.send_id, settled.reported.attempt_id],
    [scope.binding_id, send.send_id, send.attempt_id]);
  assert.deepEqual(settled.core.reports.filter(r => r.kind === 'failure' || r.kind === 'receipt').map(r => r.kind), ['failure', 'receipt']);
  // The stored correlation keeps joining this message, and a second identical message stays apart.
  for (const [id, attempt] of [['original-message', send.attempt_id], ['typed-by-hand', undefined]] as const) {
    const observed = once(settled.core, 'ack', { signal: AbortSignal.timeout(1000) });
    settled.provider.emit('message_ack', own({ id: { ...own().id, _serialized: id } }), whatsapp.MessageAck.ACK_READ);
    assert.equal((await observed)[0].attempt_id, attempt);
  }
  assert.equal(settled.provider.calls.length, 1);
  await settled.transport.close();

  for (const [name, outgoing, prepare, ack] of [
    ['other text', own({ body: 'other' })],
    ['older message', own({ timestamp: now - 60 })],
    ['not accepted by the server', own(), undefined, whatsapp.MessageAck.ACK_PENDING],
    ['two unclear sends', own(), ({ transport }: Awaited<ReturnType<typeof setup>>) =>
      transport.dispatch({ ...send, attempt_id: 'second-attempt', send_id: 'second-send' })],
    ['more than 60 seconds later', own(), async () => {
      const later = Date.now() + 60_000;
      t.mock.method(Date, 'now', () => later);
    }],
  ] as [string, ProviderMessage, Parameters<typeof run>[1]?, number?][]) {
    const { reported, core, transport } = await run(outgoing, prepare, ack);
    t.mock.restoreAll();
    assert.equal(reported.attempt_id, undefined, name);
    assert(!core.reports.some(r => r.kind === 'receipt'), name);
    await transport.close();
  }
});

test('an unclear send logs a fixed code for a known page call error and never its text', async () => {
  const reasons: string[] = [];
  const fixture = await setup(new MockCore(), epoch, undefined, 1000, { sendUnclear: reason => { reasons.push(reason); } });
  await ready(fixture);
  const failed = (name: string, message: string) => Object.assign(new Error(message), { name });
  const call = 'Protocol error (Runtime.callFunctionOn): ';
  for (const error of [
    failed('ProtocolError', `${call}Internal error`), failed('ProtocolError', `${call}Promise was collected`),
    failed('ProtocolError', `${call}Execution context was destroyed.`),
    failed('Error', 'Execution context was destroyed, most likely because of a navigation.'),
    failed('ProtocolError', "Runtime.callFunctionOn timed out. Increase the 'protocolTimeout' setting in launch/connect calls for a higher timeout if needed."),
    failed('ProtocolError', `${call}Internal error private_page_text`), failed('TargetCloseError', `${call}Target closed`),
    failed('Error', 'private_page_text'),
  ]) {
    fixture.provider.result = async () => { throw error; };
    await fixture.transport.dispatch(send);
  }
  assert.deepEqual(reasons, ['ProtocolError:internal_error', 'ProtocolError:promise_collected', 'ProtocolError:context_destroyed',
    'Error:context_destroyed', 'ProtocolError:protocol_timeout', 'ProtocolError:other', 'TargetCloseError', 'Error']);
  await fixture.transport.close();
});

test('an ACK emitted inside a send call that returns no message settles the send', async () => {
  const reasons: string[] = [];
  const fixture = await setup(new MockCore(), epoch, undefined, 1000, { sendUnclear: reason => { reasons.push(reason); } });
  await ready(fixture);
  const { core, provider, transport } = fixture;
  provider.result = async () => {
    provider.emit('message_ack', message({ fromMe: true, to: scope.chat_id, timestamp: Math.floor(Date.now() / 1000) }),
      whatsapp.MessageAck.ACK_SERVER);
    return undefined;
  };
  const observed = once(core, 'ack', { signal: AbortSignal.timeout(1000) });
  await transport.dispatch(send);
  assert.equal((await observed)[0].attempt_id, send.attempt_id);
  assert.deepEqual(reasons, ['no_message']);
  assert.deepEqual(core.reports.filter(r => r.kind === 'failure' || r.kind === 'receipt').map(r => r.kind), ['failure', 'receipt']);
  await transport.close();
});

// The pinned provider's trimming sort returns two messages of one second in
// reverse. This needs no retry: a first read that sees both is enough.
test('live messages of one second keep their order when the first history read already holds them',
  { todo: 'known: replay takes the provider order on a timestamp tie' }, async () => {
    const stateDirectory = await mkdtemp(join(tmpdir(), 'orkestr-wa-recovery-'));
    temporaryDirectories.push(stateDirectory);
    const recovery = await InboundRecovery.open({
      accountId: scope.account_id, stateDirectory, cutCursor: null, maxMessagesPerChat: 3, log() {},
    });
    // The window reaches before the cursor, so it is complete.
    const [before, a, b] = ['before', 'a', 'b'].map((id, index) => message({
      id: { fromMe: false, remote: scope.chat_id, id, _serialized: id }, timestamp: 1_700_000_000 + Math.min(index, 1) * 10,
    })) as [ProviderMessage, ProviderMessage, ProviderMessage];
    await recovery.bound(scope.chat_id, message({ timestamp: 1_700_000_005 }));
    const fixture = await setup(new MockCore(), epoch, undefined, 1000, recovery);
    const { core, provider, transport } = fixture;
    provider.fetchRecent = async () => {
      provider.emit('message_create', a);
      provider.emit('message_create', b);
      await setImmediate();
      return [before, a, b].sort((x, y) => (x.timestamp > y.timestamp ? 1 : -1));
    };
    await ready(fixture);
    await recovery.flush();
    const seen = core.requests.filter(r => r.method === 'observe_inbound')
      .map(r => record(r.value) && r.value.provider_message_id);
    await transport.close();
    assert.deepEqual([...new Set(seen)], ['a', 'b']);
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
    await assert.rejects(provider.initialize(), { message: 'existing_whatsapp_profile_required' });
    assert.deepEqual(await readdir(directory), []);
  } finally {
    await rm(directory, { recursive: true });
  }
});

test('a provider start failure reports its code to Core and hands the error to the observer', async () => {
  for (const [error, code] of [
    [new Error('Failed to launch the browser process:  Code: 1'), 'session_unavailable'],
    [Object.assign(new Error('Navigation timeout'), { name: 'TimeoutError' }), 'transport_timeout'],
  ] as const) {
    const core = new MockCore();
    const failures: unknown[][] = [];
    const directory = await mkdtemp(join(tmpdir(), 'orkestr-wa-acks-'));
    temporaryDirectories.push(directory);
    const groupDirectory = await mkdtemp(join(tmpdir(), 'orkestr-wa-groups-'));
    temporaryDirectories.push(groupDirectory);
    const provider = new MockProvider();
    provider.initialize = async () => { provider.starts += 1; throw error; };
    const transport = new WhatsAppTransport(core, provider, { accountId: scope.account_id, epoch, ownId }, 1000, () => {},
      await AckCorrelations.open(directory), await GroupJournal.open(groupDirectory),
      { providerFailed: (...args) => { failures.push(args); } });
    await transport.start();
    await setImmediate();
    assert.deepEqual(failures, [[code, error, epoch]]);
    assert.deepEqual(core.reports.filter(r => r.kind === 'failure').map(r => r.code), [code]);
    assert.deepEqual(core.reports.filter(r => r.kind === 'session').map(r => r.state), ['connecting', 'disconnected']);
    assert.equal(transport.state, 'disconnected');
    assert.equal(provider.closes, 1);
  }
});

test('a provider that never reports ready within the deadline is reported as a startup timeout', async () => {
  const core = new MockCore();
  const failures: unknown[][] = [];
  const directory = await mkdtemp(join(tmpdir(), 'orkestr-wa-acks-'));
  temporaryDirectories.push(directory);
  const groupDirectory = await mkdtemp(join(tmpdir(), 'orkestr-wa-groups-'));
  temporaryDirectories.push(groupDirectory);
  const provider = new MockProvider();
  const transport = new WhatsAppTransport(core, provider, { accountId: scope.account_id, epoch, ownId }, 20, () => {},
    await AckCorrelations.open(directory), await GroupJournal.open(groupDirectory),
    { providerFailed: (...args) => { failures.push(args); } });
  await transport.start();
  await once(transport.signal, 'abort');
  await setImmediate();
  assert.equal(failures.length, 1);
  assert.equal(failures[0]![0], 'transport_timeout');
  assert.equal((failures[0]![1] as Error).message, 'session_not_ready_within_timeout timeout_ms=20');
  assert.equal(failures[0]![2], epoch);
  assert.deepEqual(core.reports.filter(r => r.kind === 'failure').map(r => r.code), ['transport_timeout']);
  assert.deepEqual(core.reports.filter(r => r.kind === 'session').map(r => r.state), ['connecting', 'disconnected']);
});

test('the pinned provider disables Chrome\'s own sandbox only when it runs as root', async t => {
  assert.deepEqual(chromeArgs(0), ['--no-sandbox']);
  assert.deepEqual(chromeArgs(1000), []);
  assert.deepEqual(chromeArgs(undefined), []);
  const directory = await mkdtemp(join(tmpdir(), 'orkestr-wa-profile-'));
  t.after(() => rm(directory, { recursive: true }));
  let launch: { args?: string[]; executablePath?: string; headless?: unknown } | undefined;
  t.mock.method(whatsapp.Client.prototype, 'initialize', async function (this: { options: { puppeteer: typeof launch } }) {
    launch = this.options.puppeteer;
  });
  const provider = createProvider({ directory, clientId: 'fixture', chromeExecutable: '/usr/bin/fixture-chrome' },
    new AbortController().signal);
  await provider.initialize();
  assert.deepEqual(launch?.args, chromeArgs(process.getuid?.()));
  assert.equal(launch?.executablePath, '/usr/bin/fixture-chrome');
  assert.equal(launch?.headless, true);
});

test('the account\'s Chrome opens no network port', { skip: process.platform !== 'linux', timeout: 60_000 }, async t => {
  const chrome = [await puppeteer.executablePath(), '/usr/bin/google-chrome'].find(path => existsSync(path));
  assert(chrome, 'this test needs Chrome');
  const directory = await mkdtemp(join(tmpdir(), 'orkestr-wa-profile-'));
  let browser: Browser | undefined;
  t.after(async () => {
    // Chrome writes to the directory until it has ended.
    await browser?.close();
    await rm(directory, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  });
  let launch: LaunchOptions | undefined;
  t.mock.method(whatsapp.Client.prototype, 'initialize', async function (this: { options: { puppeteer: LaunchOptions } }) {
    launch = this.options.puppeteer;
  });
  await createProvider({ directory, clientId: 'fixture', chromeExecutable: chrome }, new AbortController().signal).initialize();
  // The options are the leaf's. Chrome's own sandbox is off because CI machines may not allow it.
  browser = await puppeteer.launch({ ...launch, args: ['--no-sandbox'], userDataDir: directory });
  assert.equal((await browser.pages()).length, 1);
  const process = browser.process()!;
  assert(!process.spawnargs.some(arg => arg.startsWith('--remote-debugging-port')), process.spawnargs.join(' '));
  const listening = new Set<string>();
  for (const table of ['tcp', 'tcp6']) {
    for (const row of (await readFile(`/proc/${process.pid}/net/${table}`, 'utf8')).split('\n')) {
      const [, , , state, , , , , , inode] = row.trim().split(/\s+/);
      if (state === '0A') listening.add(`socket:[${inode}]`);
    }
  }
  const files = await readdir(`/proc/${process.pid}/fd`);
  const open = await Promise.all(files.map(file => readlink(`/proc/${process.pid}/fd/${file}`).catch(() => '')));
  assert(open.some(file => file.startsWith('socket:')));
  assert.deepEqual(open.filter(file => listening.has(file)), []);
});

test('each ready re-reports a stored correlation with its Core IDs until two sessions saw it accepted', async () => {
  const first = await setup();
  await ready(first);
  const outgoing = message({ fromMe: true, to: scope.chat_id, ack: whatsapp.MessageAck.ACK_PENDING,
    id: { ...message().id, fromMe: true, _serialized: 'stored-outgoing' } });
  first.provider.result = async () => outgoing;
  // Core never receives an ACK for this attempt.
  const report = first.core.report.bind(first.core);
  first.core.report = value => { if (!record(value) || value.kind !== 'provider_ack') report(value); };
  await first.transport.dispatch(send);
  await first.transport.close();
  assert.deepEqual(first.core.acks, []);
  assert.equal((await readdir(first.directory)).length, 1);

  for (const [sessionEpoch, files] of [[nextEpoch, 2], ['9007199254740995', 0]] as const) {
    const next = await setup(new MockCore(), sessionEpoch, first.directory);
    next.provider.acks.set('stored-outgoing', whatsapp.MessageAck.ACK_SERVER);
    const acked = once(next.core, 'ack', { signal: AbortSignal.timeout(1000) });
    await ready(next);
    const [ack] = await acked;
    const { observed_at_ms: _, ...rest } = ack;
    assert.deepEqual(rest, {
      kind: 'provider_ack', account_id: scope.account_id, chat_id: scope.chat_id, provider_message_id: 'stored-outgoing',
      session_epoch: sessionEpoch, ack: whatsapp.MessageAck.ACK_SERVER,
      binding_id: scope.binding_id, send_id: send.send_id, attempt_id: send.attempt_id,
    });
    await new Promise(resolve => setTimeout(resolve, 30));
    assert.equal(next.core.acks.length, 1);
    assert(!next.core.reports.some(r => r.kind === 'receipt'));
    assert.equal(next.provider.calls.length, 0);
    await next.transport.close();
    assert.equal((await readdir(first.directory)).length, files);
  }

  const last = await setup(new MockCore(), '9007199254740996', first.directory);
  last.provider.acks.set('stored-outgoing', whatsapp.MessageAck.ACK_READ);
  await ready(last);
  await new Promise(resolve => setTimeout(resolve, 30));
  assert.deepEqual(last.core.acks, []);
  await last.transport.close();
});

test('a stored correlation older than seven days is removed without a report', async () => {
  const first = await setup();
  await ready(first);
  first.provider.result = async () => message({ fromMe: true, to: scope.chat_id, ack: whatsapp.MessageAck.ACK_PENDING });
  await first.transport.dispatch(send);
  await first.transport.close();
  const [name] = await readdir(first.directory);
  const old = new Date(Date.now() - 8 * 24 * 60 * 60 * 1000);
  await utimes(join(first.directory, name!), old, old);
  const next = await setup(new MockCore(), nextEpoch, first.directory);
  next.provider.acks.set('original-message', whatsapp.MessageAck.ACK_SERVER);
  await ready(next);
  await new Promise(resolve => setTimeout(resolve, 30));
  assert.deepEqual(next.core.acks, []);
  assert.deepEqual(await readdir(first.directory), []);
  await next.transport.close();
});

/** A Core that lists the member's phone number only, and keeps what it accepted and learned across sessions. */
function listedByPhone(phone: string) {
  const senders = new Set([phone]);
  const taken = new Map<string, string>();
  const matches: unknown[] = [];
  const attach = (core: MockCore) => {
    core.request = async (method, value) => {
      assert(record(value));
      core.requests.push({ method, value });
      const answer = (result: unknown) => ({ value: result, bytes: Buffer.alloc(0) });
      if (method === 'match_sender') {
        matches.push(value.phone_id);
        if (value.chat_id !== scope.chat_id) return answer(null);
        if (typeof value.phone_id === 'string' && senders.has(value.phone_id)) senders.add(String(value.sender_id));
        return answer({ state: senders.has(String(value.sender_id)) ? 'known' : 'unknown', binding_id: scope.binding_id });
      }
      assert.equal(method, 'observe_inbound');
      if (value.chat_id !== scope.chat_id || !senders.has(String(value.sender_id))) return answer(null);
      const id = String(value.provider_message_id);
      const sequence = taken.get(id) ?? String(taken.size + 1);
      taken.set(id, sequence);
      return answer({ scope, sequence, media_limits: null });
    };
    return core;
  };
  return { attach, taken, matches };
}

function watched() {
  const finals: Promise<Final>[] = [];
  const problems: string[][] = [];
  const dropped: string[][] = [];
  const observer: SessionObserver = {
    inbound: (_chat, _message, final) => { finals.push(final); },
    senderUnmatched: (...problem) => { problems.push(problem); },
    messageDropped: (...message) => { dropped.push(message); },
  };
  return { finals, problems, dropped, observer };
}

const named = (id: string) => message({ id: { ...message().id, _serialized: id } });
const reported = (core: MockCore) => core.reports.filter(r => r.kind === 'inbound_event').map(r => r.provider_message_id);

test('a listed member behind a private ID is matched by phone number, in order and once', async () => {
  const listed = listedByPhone('10000000001@c.us');
  const seen = watched();
  const first = await setup(listed.attach(new MockCore()), epoch, undefined, 1000, seen.observer);
  first.provider.phones.set('456@lid', '10000000001@c.us');
  await ready(first);
  for (const id of ['first', 'second', 'first']) first.provider.emit('message_create', named(id));
  await setImmediate();
  assert.equal(seen.finals.length, 3);
  await Promise.all(seen.finals);
  assert.deepEqual([...listed.taken], [['first', '1'], ['second', '2']]);
  assert.deepEqual(reported(first.core), ['first', 'second', 'first']);
  assert.deepEqual(first.provider.phoneCalls, ['456@lid']);
  assert.deepEqual(listed.matches, [null, '10000000001@c.us']);
  assert.deepEqual(seen.problems, []);
  await first.transport.close();

  // A new session replays the message under the same sequence and asks nothing again.
  const second = await setup(listed.attach(new MockCore()), nextEpoch);
  await ready(second);
  await second.transport.replay(named('first'));
  assert.equal(listed.taken.size, 2);
  assert.deepEqual(second.provider.phoneCalls, []);
  await second.transport.close();
});

test('an unlisted sender is reported and final, and WhatsApp is not asked about chats Core does not serve', async () => {
  const listed = listedByPhone('10000000001@c.us');
  const seen = watched();
  const fixture = await setup(listed.attach(new MockCore()), epoch, undefined, 1000, seen.observer);
  fixture.provider.phones.set('456@lid', '10000000002@c.us');
  await ready(fixture);
  fixture.provider.emit('message_create', named('other-number'));
  fixture.provider.emit('message_create', message({ author: '789@lid', id: { ...message().id, _serialized: 'no-number' } }));
  fixture.provider.emit('message_create', message({ author: '10000000003@c.us', id: { ...message().id, _serialized: 'phone' } }));
  fixture.provider.emit('message_create', message({ from: '900-901@g.us', id: { ...message().id, _serialized: 'foreign' } }));
  await setImmediate();
  assert.deepEqual(await Promise.all(seen.finals), [true, true, true, true]);
  assert.deepEqual(seen.problems.map(([problem, , sender]) => [problem, sender]).sort(),
    [['unknown', '10000000003@c.us'], ['unknown', '456@lid'], ['unknown', '789@lid']]);
  assert.deepEqual(fixture.provider.phoneCalls, ['456@lid', '789@lid']);
  assert.deepEqual(reported(fixture.core), []);
  assert.equal(listed.taken.size, 0);
  await fixture.transport.close();
});

test('a failed lookup holds the message until a later session matches it', async () => {
  const listed = listedByPhone('10000000001@c.us');
  const seen = watched();
  const first = await setup(listed.attach(new MockCore()), epoch, undefined, 1000, seen.observer);
  let calls = 0;
  first.provider.phoneNumberId = async () => { calls += 1; throw new Error('synthetic_page_failure'); };
  await ready(first);
  first.provider.emit('message_create', named('held'));
  await setImmediate();
  assert.deepEqual(await Promise.all(seen.finals), ['held']);
  assert.equal(calls, 3);
  assert.deepEqual(seen.problems, [['lookup_failed', scope.binding_id, '456@lid']]);
  assert.equal(first.core.signal.aborted, false);
  await first.transport.close();

  const second = await setup(listed.attach(new MockCore()), nextEpoch);
  second.provider.phones.set('456@lid', '10000000001@c.us');
  await ready(second);
  await second.transport.replay(named('held'));
  assert.deepEqual([...listed.taken], [['held', '1']]);
  await second.transport.close();
});

test('a Core without the sender match holds the message and keeps the connection open', async () => {
  const seen = watched();
  const core = new MockCore();
  core.request = async method => {
    if (method === 'match_sender') throw new Error('core_request_incomplete');
    return { value: null, bytes: Buffer.alloc(0) };
  };
  const fixture = await setup(core, epoch, undefined, 1000, seen.observer);
  await ready(fixture);
  fixture.provider.emit('message_create', message());
  await setImmediate();
  assert.deepEqual(await Promise.all(seen.finals), ['held']);
  assert.deepEqual(seen.problems, []);
  assert.equal(core.signal.aborted, false);
  await fixture.transport.close();
});

async function recovering(maxMessagesPerChat: number) {
  const stateDirectory = await mkdtemp(join(tmpdir(), 'orkestr-wa-recovery-'));
  temporaryDirectories.push(stateDirectory);
  const lines: string[] = [];
  const recovery = await InboundRecovery.open({ accountId: scope.account_id, stateDirectory, cutCursor: null,
    maxMessagesPerChat, log: line => lines.push(line) });
  const finals: Promise<Final>[] = [];
  const observer: SessionObserver = {
    ready: session => recovery.ready(session),
    bound: (chat, item) => recovery.bound(chat, item),
    inbound: (chat, item, final) => { finals.push(final); recovery.inbound(chat, item, final); },
    senderUnmatched: (...problem) => recovery.senderUnmatched(...problem),
  };
  return { recovery, observer, finals, lines, state: join(stateDirectory, 'inbound-cursor.json') };
}

test('a failed lookup in a chat without a cursor is offered again and does not hold up the chat', async () => {
  const { recovery, observer, finals, lines, state } = await recovering(5);
  const known = '10000000001@c.us';
  // Pending messages older than seven days are given up.
  const start = Math.floor(Date.now() / 1000) - 60;
  const at = (id: string, seconds: number, author = known) =>
    message({ author, id: { ...message().id, _serialized: id }, timestamp: start + seconds });
  const listed = listedByPhone(known);
  const settle = (core: MockCore) => {
    const answer = core.request;
    // Core has the outcome of every message the leaf reported.
    core.request = async (method, value) => {
      const result = await answer(method, value);
      if (method === 'observe_inbound' && record(value) && value.replay_only === true && record(result.value)) {
        const event = String(value.event_id);
        return { ...result, value: { ...result.value, receipt: { event_id: event, sequence: result.value.sequence,
          disposition: { state: 'admitted', event_id: event, message_id: 'synthetic' } } } };
      }
      return result;
    };
    return core;
  };
  const first = await setup(settle(listed.attach(new MockCore())), epoch, undefined, 1000, observer);
  first.provider.phoneNumberId = async () => { throw new Error('synthetic_page_failure'); };
  await ready(first);
  await recovery.flush();
  const history = [at('held', 0, '456@lid'), ...[1, 2, 3, 4, 5, 6].map(n => at(`good-${n}`, n))];
  for (const item of history) first.provider.emit('message_create', item);
  await setImmediate();
  assert.deepEqual(await Promise.all(finals), ['held', true, true, true, true, true, true]);
  await first.transport.close();
  await recovery.flush();
  const stored = JSON.parse(await readFile(state, 'utf8')).chats[scope.chat_id];
  assert.equal(stored.after_ms, (start + 6) * 1000);
  assert.deepEqual(stored.pending_ids, ['held']);

  // The next session finds the number, and the message that came while offline is in its window.
  const second = await setup(settle(listed.attach(new MockCore())), nextEpoch, undefined, 1000, observer);
  second.provider.phones.set('456@lid', known);
  const all = [...history, at('offline', 7)];
  second.provider.fetchRecent = async () => all.slice(-5);
  Object.assign(second.provider, { fetchById: async (id: string) => all.find(item => item.id._serialized === id) });
  await ready(second);
  await recovery.flush();
  assert(!lines.some(line => line.includes('recovery_window_exceeded')));
  assert.deepEqual(reported(second.core).sort(), ['held', 'offline']);
  assert.equal(listed.taken.size, 8);
  const after = JSON.parse(await readFile(state, 'utf8')).chats[scope.chat_id];
  assert.equal(after.after_ms, (start + 7) * 1000);
  assert.equal(after.pending_ids, undefined);
  await second.transport.close();
});

test('a missing number is not asked for with every message, and a group notice asks nothing', async () => {
  const listed = listedByPhone('10000000001@c.us');
  const seen = watched();
  const fixture = await setup(listed.attach(new MockCore()), epoch, undefined, 1000, seen.observer);
  await ready(fixture);
  fixture.provider.emit('message_create', message({ type: whatsapp.MessageTypes.GROUP_NOTIFICATION }));
  await setImmediate();
  await Promise.all(seen.finals);
  assert.deepEqual(listed.matches, []);
  for (const id of ['one', 'two']) fixture.provider.emit('message_create', named(id));
  await setImmediate();
  await Promise.all(seen.finals);
  assert.deepEqual(listed.matches, [null, null]);
  assert.deepEqual(fixture.provider.phoneCalls, ['456@lid']);
  await fixture.transport.close();
});

test('a reply brings the text of its quoted message to a Core that takes it, and to no other', async () => {
  const picture = '/9j/4AAQSkZJRgABAQAAAQABAAD';
  const quotes: [Partial<ProviderMessage>, string | undefined][] = [
    [{ body: 'All chats use the new model.' }, 'All chats use the new model.'],
    [{ body: '👍'.repeat(600) }, '👍'.repeat(500)],
    [{ body: '' }, undefined],
    [{ type: whatsapp.MessageTypes.IMAGE, body: picture, rawData: { body: picture, caption: 'The plan' } }, 'The plan'],
    [{ type: whatsapp.MessageTypes.DOCUMENT, body: picture, rawData: { body: picture, filename: 'plan.pdf' } }, 'plan.pdf'],
    [{ type: whatsapp.MessageTypes.VOICE, rawData: {} }, 'voice note'],
    [{ type: whatsapp.MessageTypes.LOCATION, body: picture, rawData: { body: picture, lat: 1, lng: 2 } }, '[Location] 1/2'],
    [{ type: whatsapp.MessageTypes.ORDER, body: 'order' }, undefined],
  ];
  for (const takes of [true, false]) {
    const core = new MockCore();
    const answer = core.request.bind(core);
    core.request = async (...call) => {
      const result = await answer(...call);
      return takes && record(result.value) ? { ...result, value: { ...result.value, quote_text: true } } : result;
    };
    const fixture = await setup(core);
    await ready(fixture);
    for (const [quoted, wanted] of quotes) {
      core.reports = [];
      await fixture.transport.replay(message({ hasQuotedMsg: true, getQuotedMessage: async () => message(quoted) }));
      const [report] = core.reports;
      assert(report?.kind === 'inbound_event' && report.change.type === 'message');
      assert.deepEqual(report.change.quote, { state: 'resolved', provider_message_id: 'original-message',
        ...(takes && wanted && { text: wanted }) });
    }
    await fixture.transport.close();
  }
});

const POLL = { type: whatsapp.MessageTypes.POLL_CREATION, body: 'Which day?',
  rawData: { pollName: 'Which day?', pollOptions: [{ name: 'Monday', localId: 0 }] } };

test('contact cards, locations and polls follow the path of a typed message, in order', async () => {
  const listed = listedByPhone('10000000001@c.us');
  const seen = watched();
  const fixture = await setup(listed.attach(new MockCore()), epoch, undefined, 1000, seen.observer);
  fixture.provider.phones.set('456@lid', '10000000001@c.us');
  await ready(fixture);
  const kinds: Partial<ProviderMessage>[] = [
    { type: whatsapp.MessageTypes.CONTACT_CARD, body: 'BEGIN:VCARD',
      rawData: { body: 'BEGIN:VCARD\nTEL:+1 000 000 0002\nEND:VCARD', vcardFormattedName: 'Ada' } },
    { type: whatsapp.MessageTypes.LOCATION, body: 'cGljdHVyZQ==', rawData: { lat: 1.5, lng: 2.5, body: 'cGljdHVyZQ==' } },
    POLL,
    {},
  ];
  kinds.forEach((kind, index) => fixture.provider.emit('message_create', { ...named(`kind-${index}`), ...kind }));
  // The same poll of somebody who is not listed.
  fixture.provider.emit('message_create', { ...named('stranger'), ...POLL, author: '789@lid' });
  await setImmediate();
  await Promise.all(seen.finals);
  assert.deepEqual(fixture.core.reports.flatMap(r => r.kind === 'inbound_event' && r.change.type === 'message' ? [r.change.text] : []), [
    '[Contact card] "Ada", +1 000 000 0002', '[Location] 1.5/2.5', '[Poll] "Which day?", options: "Monday"', text,
  ]);
  assert.deepEqual([...listed.taken.values()], ['1', '2', '3', '4']);
  assert.deepEqual(seen.problems, [['unknown', scope.binding_id, '789@lid']]);
  assert.deepEqual(seen.dropped, []);
  // WhatsApp changes the picture of a location later. That is no new message.
  const before = reported(fixture.core).length;
  fixture.provider.emit('message_edit', { ...named('kind-1'), ...kinds[1] }, 'bmV3');
  await setImmediate();
  assert.equal(reported(fixture.core).length, before);
  await fixture.transport.close();
});

test('a message of a type nobody passes on names its type once and nothing else', async () => {
  const core = new MockCore();
  core.request = async () => ({ value: null, bytes: Buffer.alloc(0) });
  const seen = watched();
  const fixture = await setup(core, epoch, undefined, 1000, seen.observer);
  await ready(fixture);
  const { provider } = fixture;
  provider.emit('message_create', { ...named('order'), type: whatsapp.MessageTypes.ORDER });
  provider.emit('message_create', { ...named('own'), type: whatsapp.MessageTypes.ORDER, fromMe: true, to: scope.chat_id });
  for (const type of [whatsapp.MessageTypes.GROUP_NOTIFICATION, whatsapp.MessageTypes.ALBUM]) {
    provider.emit('message_create', { ...named(type), type });
  }
  const unread = { ...named('unread'), type: whatsapp.MessageTypes.CIPHERTEXT };
  provider.emit('message_ciphertext', unread);
  provider.emit('message_ciphertext', { ...unread, rawData: { subtype: 'view_once_unavailable_fanout' } });
  provider.emit('message_ciphertext_failed', unread);
  for (let vote = 0; vote < 3; vote += 1) provider.emit('vote_update', { parentMessage: { ...named('poll'), ...POLL } });
  await setImmediate();
  await Promise.all(seen.finals);
  assert.deepEqual(seen.dropped.sort(), [['ciphertext', scope.chat_id], ['order', scope.chat_id], ['poll_vote', scope.chat_id],
    ['view_once_unavailable_fanout', scope.chat_id]]);
  await fixture.transport.close();
});

test('a message Core holds is not reported again when its text would differ now', async () => {
  const core = new MockCore();
  const answer = core.request.bind(core);
  const held = new Set<unknown>();
  // Core stores the text together with a held receipt.
  core.request = async (method, value) => {
    const result = await answer(method, value);
    assert(record(value) && record(result.value));
    const event = value.event_id;
    if (core.reports.some(r => r.kind === 'inbound_event' && r.event_id === event)) held.add(event);
    return held.has(event) ? { ...result, value: { ...result.value, receipt: { event_id: event, sequence: epoch,
      disposition: { state: 'held', event_id: event, reason: 'intake_held' } } } } : result;
  };
  const place = (lat: number): ProviderMessage => ({ ...named('live'), type: whatsapp.MessageTypes.LOCATION,
    rawData: { lat, lng: 2.5, isLive: true } });
  const fixture = await setup(core, epoch, undefined, 1000, { inbound: () => {} });
  await ready(fixture);
  assert.equal(await fixture.transport.replay(place(1.5)), true);
  assert.equal(await fixture.transport.replay(place(1.75)), true);
  assert.deepEqual(core.reports.flatMap(r => r.kind === 'inbound_event' && r.change.type === 'message' ? [r.change.text] : []),
    ['[Live location, only where it started] 1.5/2.5']);
  await fixture.transport.close();
});
