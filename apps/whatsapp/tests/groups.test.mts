// Group commands against a mock provider. Synthetic numbers, titles and group IDs only.
import assert from 'node:assert/strict';
import { EventEmitter } from 'node:events';
import { chmod, lstat, readdir, readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { setImmediate } from 'node:timers/promises';
import { test, type TestContext } from 'node:test';
import type {
  GroupCommand, GroupCommandCreateGroup, GroupEnvelopeV1GroupCommand, GroupResult,
} from '../../../checks/tests/contracts/whatsapp/v1/group-bindings.mjs';
import { AckCorrelations } from '../src/ack-correlations.mjs';
import type { CorePort, Frame } from '../src/core-peer.mjs';
import { GROUP_JOURNAL_FORMAT, GroupJournal, type GroupRecord } from '../src/group-journal.mjs';
import { browserGroupCreate } from '../src/group-page.mjs';
import { createOutcome, GroupCommands } from '../src/groups.mjs';
import type { Provider, ProviderEvents, ProviderGroup } from '../src/provider.mjs';
import { WhatsAppTransport } from '../src/transport.mjs';
import { groupCommand, sha256, validateGroupEnvelope } from '../src/wire.mjs';
import { temporaryDirectory } from './harness.mjs';

const accountId = 'synthetic-account';
const ownId = '10000000009@c.us';
const otherCreator = '10000000008@c.us';
const first = '10000000001@c.us';
const second = '10000000002@c.us';
const groupA = '120000000000000001@g.us';
const groupB = '120000000000000002@g.us';
const groupC = '120000000000000003@g.us';
const T = 1_766_145_600_000;
const title = 'Synthetic new chat';
const create: GroupCommandCreateGroup = {
  type: 'create_group', request_id: '00000000-0000-4000-8000-000000000001', title, participants: [first, second], admins: [first],
};

function providerGroup(id: string, overrides: Partial<ProviderGroup> = {}): ProviderGroup {
  return {
    id, name: title, creationMs: T, ownerId: ownId,
    members: [{ id: ownId, admin: true }, { id: first, admin: false }, { id: second, admin: false }],
    ...overrides,
  };
}

/** Records every call. A created group is listed once `visible` holds its ID. */
class FakeProvider extends EventEmitter<ProviderEvents> implements Provider {
  groups: ProviderGroup[] = [];
  hidden = new Set<string>();
  creates: [string, readonly string[]][] = [];
  calls: string[] = [];
  listFailures = 0;
  next = groupA;
  createResult: (title: string, participants: readonly string[]) => Promise<unknown> = async (name, participants) => {
    const id = this.next;
    this.groups.push(providerGroup(id, { name, members: [{ id: ownId, admin: true }, ...participants.map(p => ({ id: p, admin: false }))] }));
    return { ok: true, gid: id, protocol: {} };
  };

  ownId() { return ownId; }
  async initialize() {}
  async destroy() {}
  async markRead() {}
  async typing() {}
  async offline() {}
  async sendMessage(): Promise<undefined> { throw new Error('unexpected_send'); }
  async fetchRecent() { return []; }
  async currentAck() { return undefined; }
  async phoneNumberId() { return undefined; }
  async createGroup(name: string, participants: readonly string[]) {
    this.calls.push('createGroup');
    this.creates.push([name, participants]);
    return this.createResult(name, participants);
  }
  async listGroups() {
    this.calls.push('listGroups');
    if (this.listFailures > 0) {
      this.listFailures -= 1;
      throw new Error('synthetic_read_failure');
    }
    return structuredClone(this.groups.filter(group => !this.hidden.has(group.id)));
  }
  async getGroup(chatId: string) {
    this.calls.push('getGroup');
    const group = this.groups.find(entry => entry.id === chatId);
    return group && structuredClone(group);
  }
  async promoteParticipants(chatId: string, participantIds: readonly string[]) {
    this.calls.push('promoteParticipants');
    for (const member of this.groups.find(entry => entry.id === chatId)?.members ?? []) {
      if (participantIds.includes(member.id)) member.admin = true;
    }
  }
  async setMessagesAdminsOnly() {
    this.calls.push('setMessagesAdminsOnly');
    return true;
  }
  change: (chatId: string, title?: string) => Promise<boolean> = async (chatId, title) => {
    const group = this.groups.find(entry => entry.id === chatId);
    if (group && title) group.name = title;
    return true;
  };
  setGroupSubject(chatId: string, name: string) {
    this.calls.push('setGroupSubject');
    return this.change(chatId, name);
  }
  setGroupPicture(chatId: string, mime: string, data: string) {
    this.calls.push(`setGroupPicture ${mime} ${data}`);
    return this.change(chatId);
  }
}

// Provider deadlines use unreferenced timers, so hold the event loop open while a test waits on one.
function keepAlive(t: TestContext) {
  const timer = setInterval(() => {}, 1_000);
  t.after(() => clearInterval(timer));
}

async function fixture(t: TestContext, directory?: string, provider = new FakeProvider()) {
  const journalDirectory = directory ?? join(await temporaryDirectory(t), 'group-journal');
  const journal = await GroupJournal.open(journalDirectory);
  const commands = new GroupCommands({
    provider, journal, accountId, ownId, timeoutMs: 100, lookupDelayMs: 0, now: () => T,
  });
  const signal = new AbortController().signal;
  return { provider, journal, commands, journalDirectory, run: (command: GroupCommand = create) => commands.handle(command, signal) };
}

const creating = (overrides: Partial<GroupRecord> = {}): GroupRecord => ({
  account_id: accountId, request_id: create.request_id, material: sha256(JSON.stringify([title, [first, second]])),
  admins: [first], state: 'creating', started_at_ms: T, chat_id: null, members: null, setup: null, ...overrides,
});

const createdMembers = [
  { participant_id: ownId, admin: true }, { participant_id: first, admin: true }, { participant_id: second, admin: false },
];

test('a fresh create calls the provider once, finishes setup and journals the group', async t => {
  const { provider, journal, run, journalDirectory } = await fixture(t);
  const result = await run();
  assert.deepEqual(result, { state: 'created', request_id: create.request_id, chat_id: groupA, source: 'provider', members: createdMembers });
  assert.deepEqual(provider.creates, [[title, [first, second]]]);
  assert.deepEqual(provider.calls, ['createGroup', 'promoteParticipants', 'setMessagesAdminsOnly', 'getGroup']);
  const entry = await journal.get(accountId, create.request_id);
  assert.equal(entry?.state, 'created');
  assert.equal(entry?.chat_id, groupA);
  assert.equal(entry?.started_at_ms, T);
  assert.deepEqual(entry?.setup, { admins: true, open: true });
  const [file, ...rest] = await readdir(journalDirectory);
  assert.deepEqual(rest, []);
  assert.equal(file, sha256(JSON.stringify([accountId, create.request_id])));
  assert.equal((await lstat(join(journalDirectory, file!))).mode & 0o777, 0o600);
  assert.equal((await lstat(journalDirectory)).mode & 0o777, 0o700);
  const stored = JSON.parse(await readFile(join(journalDirectory, file!), 'utf8'));
  assert.equal(stored.format, GROUP_JOURNAL_FORMAT);
  assert(!JSON.stringify(stored).includes(title), 'the journal holds a digest of the title');
});

test('a repeated request is answered from the journal without another provider call', async t => {
  const { provider, run } = await fixture(t);
  const original = await run();
  provider.calls.length = 0;
  const repeat = await run({ ...create, participants: [second, first] });
  assert.deepEqual(repeat, { ...original, source: 'journal' });
  assert.deepEqual(provider.calls, []);
  assert.equal(provider.creates.length, 1);
});

test('the same request ID with another title, participants or admins is refused without a create', async t => {
  const { provider, run } = await fixture(t);
  await run();
  for (const changed of [{ ...create, title: 'Synthetic other chat' }, { ...create, participants: [first], admins: [] }, { ...create, admins: [second] }]) {
    assert.deepEqual(await run(changed), { state: 'failed', code: 'provider_rejected', dispatch: 'not_attempted' });
  }
  assert.equal(provider.creates.length, 1);
});

for (const [name, lose, code] of [
  ['throws', async () => { throw new Error('synthetic_lost_response'); }, 'transport_unavailable'],
  ['hangs past the deadline', () => new Promise<never>(() => {}), 'transport_timeout'],
  ['reports an external failure', async () => ({ ok: false, stage: 'external_create', code: 'whatsapp_group_protocol_error' }), 'provider_rejected'],
] as const) {
  test(`a created group whose provider call ${name} is found by read-back on retry and never created twice`, async t => {
    keepAlive(t);
    const { provider, journal, run } = await fixture(t);
    provider.createResult = (name, participants) => {
      // The group exists, but the read-back cannot see it yet.
      provider.groups.push(providerGroup(groupA, { name, members: participants.map(id => ({ id, admin: false })) }));
      provider.hidden.add(groupA);
      return lose();
    };
    assert.deepEqual(await run(), { state: 'failed', code, dispatch: 'unknown' });
    assert.equal((await journal.get(accountId, create.request_id))?.state, 'creating');
    assert.equal(provider.calls.filter(call => call === 'listGroups').length, 4);
    provider.hidden.clear();
    const retry = await run();
    assert.equal(retry.state === 'created' && retry.source, 'lookup');
    assert.equal(retry.state === 'created' && retry.chat_id, groupA);
    assert.equal(provider.creates.length, 1);
    assert.equal((await journal.get(accountId, create.request_id))?.chat_id, groupA);
    const repeat = await run();
    assert.equal(repeat.state === 'created' && repeat.source, 'journal');
    assert.equal(provider.creates.length, 1);
  });
}

test('a failed create that the read-back finds right away is answered from the lookup', async t => {
  const { provider, run } = await fixture(t);
  const succeed = provider.createResult;
  provider.createResult = async (name, participants) => {
    await succeed(name, participants);
    return { ok: true, gid: 'not-a-group-id' };
  };
  provider.listFailures = 1;
  const result = await run();
  assert.equal(result.state === 'created' && result.source, 'lookup');
  assert.equal(provider.creates.length, 1);
});

test('after a crash past the journal write, a new handler settles by read-back and never creates', async t => {
  const directory = join(await temporaryDirectory(t), 'group-journal');
  const before = await fixture(t, directory);
  await before.journal.begin(creating());
  const provider = new FakeProvider();
  provider.createResult = async () => { throw new Error('unexpected_create'); };
  const after = await fixture(t, directory, provider);
  // Nothing to find yet: the outcome stays unknown and the record stays.
  assert.deepEqual(await after.run(), { state: 'failed', code: 'transport_unavailable', dispatch: 'unknown' });
  assert.equal((await after.journal.get(accountId, create.request_id))?.state, 'creating');
  provider.groups.push(providerGroup(groupA));
  const result = await after.run();
  assert.deepEqual(result, { state: 'created', request_id: create.request_id, chat_id: groupA, source: 'lookup', members: createdMembers });
  assert.equal(provider.creates.length, 0);
  assert.equal((await after.journal.get(accountId, create.request_id))?.state, 'created');
});

test('the read-back needs exactly one own, recent, unclaimed group with the title and participants', async t => {
  const { provider, journal, run } = await fixture(t);
  await journal.begin(creating());
  await journal.begin(creating({
    request_id: 'synthetic-other-request', state: 'created', chat_id: groupC, members: [], setup: { admins: false, open: false },
  }));
  provider.createResult = async () => { throw new Error('unexpected_create'); };
  const unknown = { state: 'failed', code: 'transport_unavailable', dispatch: 'unknown' } as const;

  // No match at all.
  assert.deepEqual(await run(), unknown);
  // Near misses never match.
  provider.groups = [
    providerGroup(groupA, { ownerId: otherCreator }),
    providerGroup(groupA, { ownerId: null }),
    providerGroup(groupA, { creationMs: T - 5_001 }),
    providerGroup(groupA, { creationMs: null }),
    providerGroup(groupA, { name: `${title} 2` }),
    providerGroup(groupA, { members: [{ id: ownId, admin: true }, { id: first, admin: false }] }),
    providerGroup('120000000000000001@broadcast'),
    providerGroup(groupC),
  ];
  assert.deepEqual(await run(), unknown);
  // Two candidates are ambiguous and stop the lookup.
  provider.calls.length = 0;
  provider.groups = [providerGroup(groupA), providerGroup(groupB, { creationMs: T - 5_000 })];
  assert.deepEqual(await run(), unknown);
  assert.deepEqual(provider.calls, ['listGroups']);
  // Failed reads are retried up to four times, then prove nothing.
  provider.calls.length = 0;
  provider.groups = [providerGroup(groupB)];
  provider.listFailures = 4;
  assert.deepEqual(await run(), unknown);
  assert.equal(provider.calls.filter(call => call === 'listGroups').length, 4);
  assert.equal(provider.creates.length, 0);
  assert.equal((await journal.get(accountId, create.request_id))?.state, 'creating');
  // One remaining candidate settles the request.
  provider.listFailures = 3;
  const result = await run();
  assert.equal(result.state === 'created' && result.chat_id, groupB);
  assert.equal(provider.creates.length, 0);
});

test('a failure before dispatch removes the record and a retry may create once', async t => {
  const { provider, journal, run } = await fixture(t);
  const succeed = provider.createResult;
  provider.createResult = async () => ({ ok: false, stage: 'prepared', code: 'whatsapp_group_participant_unresolved', protocol: {} });
  assert.deepEqual(await run(), { state: 'failed', code: 'provider_rejected', dispatch: 'not_attempted' });
  assert.equal(await journal.get(accountId, create.request_id), undefined);
  assert.deepEqual(provider.calls, ['createGroup']);
  provider.createResult = succeed;
  provider.calls.length = 0;
  const retry = await run();
  assert.equal(retry.state === 'created' && retry.source, 'provider');
  assert.equal(provider.calls.filter(call => call === 'createGroup').length, 1);
  assert.equal(provider.groups.length, 1);
});

test('setup failures are recorded and the requested participants stand in for unreadable members', async t => {
  const { provider, journal, run } = await fixture(t);
  provider.promoteParticipants = async () => { provider.calls.push('promoteParticipants'); throw new Error('synthetic_setup_failure'); };
  provider.getGroup = async () => { provider.calls.push('getGroup'); throw new Error('synthetic_read_failure'); };
  const result = await run();
  assert.deepEqual(result, {
    state: 'created', request_id: create.request_id, chat_id: groupA, source: 'provider',
    members: [{ participant_id: first, admin: false }, { participant_id: second, admin: false }],
  });
  // The open step is skipped once promotion fails.
  assert.deepEqual(provider.calls, ['createGroup', 'promoteParticipants', 'getGroup']);
  assert.deepEqual((await journal.get(accountId, create.request_id))?.setup, { admins: false, open: false });
  assert.equal(provider.creates.length, 1);
});

test('creates run one at a time while metadata reads do not wait', async t => {
  const { provider, run } = await fixture(t);
  let release: (() => void) | undefined;
  let entered: (() => void) | undefined;
  const started = new Promise<void>(resolve => { entered = resolve; });
  const succeed = provider.createResult;
  provider.createResult = async (name, participants) => {
    entered!();
    await new Promise<void>(resolve => { release = resolve; });
    return succeed(name, participants);
  };
  provider.groups.push(providerGroup(groupB));
  const firstCreate = run();
  const repeat = run();
  await started;
  // The create is still in the provider: a metadata read answers, the repeat waits.
  const metadata = await run({ type: 'group_metadata', chat_id: groupB });
  assert.equal(metadata.state, 'metadata');
  await setImmediate();
  assert.equal(provider.creates.length, 1);
  release!();
  assert.equal(((await firstCreate) as GroupResult & { source: string }).source, 'provider');
  assert.equal(((await repeat) as GroupResult & { source: string }).source, 'journal');
  assert.equal(provider.creates.length, 1);
});

test('group_metadata reports members and creator, and refuses unknown or non-group chats', async t => {
  keepAlive(t);
  const { provider, commands } = await fixture(t);
  const signal = new AbortController().signal;
  provider.groups.push(providerGroup(groupA), providerGroup(groupB, { ownerId: null }));
  assert.deepEqual(await commands.handle({ type: 'group_metadata', chat_id: groupA }, signal), {
    state: 'metadata', chat_id: groupA, creator_id: ownId,
    members: [{ participant_id: ownId, admin: true }, { participant_id: first, admin: false }, { participant_id: second, admin: false }],
  });
  assert.equal((await commands.handle({ type: 'group_metadata', chat_id: groupB }, signal) as { creator_id: unknown }).creator_id, null);
  const refused = { state: 'failed', code: 'provider_rejected', dispatch: 'not_attempted' };
  assert.deepEqual(await commands.handle({ type: 'group_metadata', chat_id: groupC }, signal), refused);
  provider.calls.length = 0;
  assert.deepEqual(await commands.handle({ type: 'group_metadata', chat_id: first }, signal), refused);
  assert.deepEqual(provider.calls, []);
  provider.getGroup = () => new Promise(() => {});
  assert.deepEqual(await commands.handle({ type: 'group_metadata', chat_id: groupA }, signal),
    { state: 'failed', code: 'transport_timeout', dispatch: 'not_attempted' });
});

test('the journal refuses a directory that others can access', async t => {
  const directory = await temporaryDirectory(t);
  await chmod(directory, 0o750);
  await assert.rejects(GroupJournal.open(directory), { message: 'invalid_group_journal_directory' });
  await assert.rejects(GroupJournal.open('relative/group-journal'), { message: 'invalid_group_journal_directory' });
});

test('the page outcome is classified by stage', () => {
  assert.deepEqual(createOutcome({ ok: true, gid: groupA }), { state: 'created', chatId: groupA });
  assert.deepEqual(createOutcome({ ok: false, stage: 'prepared' }), { state: 'not_dispatched' });
  assert.deepEqual(createOutcome({ ok: false, stage: 'external_create' }), { state: 'unknown', code: 'provider_rejected' });
  assert.deepEqual(createOutcome({ ok: true, gid: 'abc@g.us' }), { state: 'unknown', code: 'transport_unavailable' });
  assert.deepEqual(createOutcome(undefined), { state: 'unknown', code: 'transport_unavailable' });
});

test('the page function resolves participants before it creates and reports the stage of a failure', async t => {
  const page = globalThis as unknown as { require?: (name: string) => unknown };
  t.after(() => { delete page.require; });
  const wid = (id: string) => ({ _serialized: id });
  const jobs: unknown[][] = [];
  let createGroup: ((options: unknown, participants: unknown) => Promise<unknown>) | undefined;
  let known = new Set([first, second]);
  const modules: Record<string, unknown> = {
    WAWebGroupCreateJob: { createGroup: (options: unknown, participants: unknown) => createGroup!(options, participants) },
    WAWebWidFactory: { createWid: wid },
    WAWebQueryExistsJob: { queryWidExists: async (value: { _serialized: string }) => known.has(value._serialized) ? { wid: value } : null },
    WAWebUserPrefsMeUser: { getMaybeMePnUser: () => wid(ownId), getMaybeMeLidUser: () => undefined },
  };
  page.require = name => {
    if (!(name in modules)) throw new Error('missing_module');
    return modules[name];
  };
  createGroup = async (options, participants) => {
    jobs.push([options, participants]);
    return { wid: wid(groupA) };
  };
  const result = await browserGroupCreate({ title, participantIds: [ownId, first, second, first] });
  assert.equal(result.ok && result.gid, groupA);
  assert.deepEqual(jobs, [[
    { title, ephemeralDuration: 0, announce: true, restrict: false, membershipApprovalMode: false, memberAddMode: false },
    [{ phoneNumber: wid(first) }, { phoneNumber: wid(second) }],
  ]]);
  known = new Set([first]);
  const unresolved = await browserGroupCreate({ title, participantIds: [first, second] });
  assert.deepEqual([unresolved.ok, !unresolved.ok && unresolved.stage, !unresolved.ok && unresolved.code],
    [false, 'prepared', 'whatsapp_group_participant_unresolved']);
  known = new Set([first, second]);
  createGroup = async () => { throw new Error('synthetic upstream failure'); };
  const thrown = await browserGroupCreate({ title, participantIds: [first] });
  assert.equal(!thrown.ok && thrown.stage, 'external_create');
  delete modules.WAWebGroupCreateJob;
  const missing = await browserGroupCreate({ title, participantIds: [first] });
  assert.deepEqual([!missing.ok && missing.stage, !missing.ok && missing.code], ['prepared', 'whatsapp_group_protocol_unavailable']);
  assert.equal(jobs.length, 1);
});

const rename: GroupCommand = { type: 'set_group_subject', chat_id: groupA, title: 'Synthetic new name' };
const picture: GroupCommand = { type: 'set_group_picture', chat_id: groupA, mime: 'image/png', data: 'c3ludGhldGlj' };
const updated = { state: 'updated', chat_id: groupA };

test('a name and a picture are set once, and a name the group already has is not sent', async t => {
  const { provider, run } = await fixture(t);
  provider.groups = [providerGroup(groupA)];
  assert.deepEqual(await run(rename), updated);
  assert.equal(provider.groups[0]!.name, rename.title);
  assert.deepEqual(await run(rename), updated);
  assert.deepEqual(await run(picture), updated);
  assert.deepEqual(provider.calls, ['getGroup', 'setGroupSubject', 'getGroup', 'getGroup', 'setGroupPicture image/png c3ludGhldGlj']);
});

test('a refused change, an unknown group and a failed read send nothing more', async t => {
  const { provider, run } = await fixture(t);
  const refused = { state: 'failed', code: 'provider_rejected', dispatch: 'not_attempted' };
  for (const command of [rename, picture]) assert.deepEqual(await run(command), refused);
  assert.deepEqual(provider.calls, ['getGroup', 'getGroup']);
  provider.groups = [providerGroup(groupA)];
  provider.change = async () => false;
  for (const command of [rename, picture]) assert.deepEqual(await run(command), refused);
  provider.calls.length = 0;
  provider.getGroup = async () => { throw new Error('synthetic_read_failure'); };
  assert.deepEqual(await run(rename), { state: 'failed', code: 'transport_unavailable', dispatch: 'not_attempted' });
  assert.deepEqual(provider.calls, []);
});

test('an unclear name change is settled by reading the name, an unclear picture stays unknown', async t => {
  keepAlive(t);
  const { provider, run } = await fixture(t);
  provider.groups = [providerGroup(groupA)];
  provider.change = async () => { throw new Error('synthetic_lost_response'); };
  const unknown = { state: 'failed', code: 'transport_unavailable', dispatch: 'unknown' };
  assert.deepEqual(await run(rename), unknown);
  assert.deepEqual(await run(picture), unknown);
  provider.change = async (_chatId, name) => {
    provider.groups[0]!.name = name!;
    return new Promise<never>(() => {});
  };
  assert.deepEqual(await run(rename), updated);
  assert.equal(provider.calls.filter(call => call === 'setGroupSubject').length, 2);
});

test('the frame check enforces the command rules beyond the schema', () => {
  const frame = { schema_version: 1, kind: 'group_command', account_id: accountId, session_epoch: '7', command_id: 'command-1', command: create };
  assert(groupCommand(frame));
  assert(groupCommand({ ...frame, command: { type: 'group_metadata', chat_id: groupA } }));
  for (const command of [rename, picture]) {
    assert(groupCommand({ ...frame, command }));
    assert(!groupCommand({ ...frame, command: { ...command, chat_id: first } }));
  }
  assert(!groupCommand({ ...frame, command: { ...rename, title: ' Synthetic' } }));
  for (const data of ['', 'not base64!', 'A'.repeat(200 * 1024 + 1)]) assert(!groupCommand({ ...frame, command: { ...picture, data } }));
  assert(!groupCommand({ ...frame, command: { ...picture, mime: 'image/gif' } }));
  assert(groupCommand({ ...frame, command: { ...create, title: 'x'.repeat(100), admins: [] } }));
  for (const command of [
    { ...create, title: '' }, { ...create, title: ' Synthetic' }, { ...create, title: 'Synthetic ' },
    { ...create, title: 'Synthetic\u0007chat' }, { ...create, title: 'x'.repeat(101) },
    { ...create, participants: [] , admins: [] },
    { ...create, participants: ['custom:participant'], admins: [] },
    { ...create, participants: ['12345@g.us'], admins: [] }, { ...create, participants: [first, first] },
    { ...create, participants: Array.from({ length: 17 }, (_, i) => `1000000010${String(i).padStart(2, '0')}@c.us`), admins: [] },
    { ...create, admins: [ownId] }, { ...create, admins: [first, first] }, { ...create, unexpected: true },
  ]) assert(!groupCommand({ ...frame, command }), JSON.stringify(command));
  assert(!groupCommand({ ...frame, schema_version: 2 }));
  assert(!groupCommand({ ...frame, kind: 'group_result' }));
});

class MockCore implements CorePort {
  #controller = new AbortController();
  reports: unknown[] = [];
  get signal() { return this.#controller.signal; }
  async request(): Promise<Frame> { throw new Error('unexpected_core_request'); }
  report(value: unknown) {
    if ((value as { kind?: unknown }).kind !== 'group_result') return;
    assert(validateGroupEnvelope(value), JSON.stringify(validateGroupEnvelope.errors));
    this.reports.push(value);
  }
  close() { this.#controller.abort(); }
}

test('the session fences group commands by account, epoch and readiness before any provider call', async t => {
  const directory = await temporaryDirectory(t);
  const core = new MockCore();
  const provider = new FakeProvider();
  provider.groups.push(providerGroup(groupA));
  const transport = new WhatsAppTransport(core, provider, { accountId, epoch: '7', ownId }, 1000, () => {},
    await AckCorrelations.open(directory), await GroupJournal.open(join(directory, 'group-journal')));
  t.after(() => transport.close());
  const envelope = (command_id: string, overrides: Partial<GroupEnvelopeV1GroupCommand> = {}): GroupEnvelopeV1GroupCommand => ({
    schema_version: 1, kind: 'group_command', account_id: accountId, session_epoch: '7', command_id, command: create, ...overrides,
  });
  await transport.dispatchGroup(envelope('before-ready'));
  await transport.start();
  provider.emit('ready');
  await setImmediate();
  await transport.dispatchGroup(envelope('old-epoch', { session_epoch: '6' }));
  await transport.dispatchGroup(envelope('other-account', { account_id: 'synthetic-other-account' }));
  assert.deepEqual(provider.calls, []);
  await transport.dispatchGroup(envelope('metadata', { command: { type: 'group_metadata', chat_id: groupA } }));
  const results = core.reports as { command_id: string; session_epoch: string; account_id: string; result: GroupResult }[];
  assert.deepEqual(results.map(r => [r.command_id, r.account_id, r.session_epoch, r.result.state === 'failed' ? r.result.code : r.result.state]), [
    ['before-ready', accountId, '7', 'session_unavailable'],
    ['old-epoch', accountId, '6', 'session_fence_mismatch'],
    ['other-account', 'synthetic-other-account', '7', 'session_fence_mismatch'],
    ['metadata', accountId, '7', 'metadata'],
  ]);
  assert(results.slice(0, 3).every(r => r.result.state === 'failed' && r.result.dispatch === 'not_attempted'));
  assert.deepEqual(provider.calls, ['getGroup']);
});
