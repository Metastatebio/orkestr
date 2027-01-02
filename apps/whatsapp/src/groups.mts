import { setTimeout as delay } from 'node:timers/promises';
import type {
  DispatchState, FailureCode, GroupCommand, GroupCommandCreateGroup, GroupCommandSetGroupPicture,
  GroupCommandSetGroupSubject, GroupMember, GroupResult, GroupResultFailed, GroupSource,
} from '../../../checks/tests/contracts/whatsapp/v1/group-bindings.mjs';
import type { GroupJournal, GroupRecord, GroupSetup } from './group-journal.mjs';
import type { GroupProvider, ProviderGroup } from './provider.mjs';
import { record, sha256, timed, wireId } from './wire.mjs';

/** A group chat ID the read-back accepts. */
export const GROUP_ID = /^\d+(?:-\d+)?@g\.us$(?![\s\S])/;
const LOOKUP_ATTEMPTS = 4;
const LOOKUP_DELAY_MS = 2_000;
/** Provider creation times have second precision and can trail the attempt start. */
const CREATION_SLACK_MS = 5_000;

export interface GroupCommandsOptions {
  provider: GroupProvider;
  journal: GroupJournal;
  accountId: string;
  /** The account's own WID, the required creator of a group found by read-back. */
  ownId: string;
  timeoutMs: number;
  lookupDelayMs?: number;
  now?: () => number;
  /** Receives each provider call that changes a group so the session can let it finish before closing the browser. */
  track?: (call: Promise<unknown>) => void;
}

type CreateOutcome =
  | { state: 'created'; chatId: string }
  | { state: 'not_dispatched' }
  | { state: 'unknown'; code: FailureCode };

const failed = (code: FailureCode, dispatch: DispatchState): GroupResultFailed => ({ state: 'failed', code, dispatch });

const failureCode = (error: unknown): FailureCode =>
  error instanceof Error && error.name === 'TimeoutError' ? 'transport_timeout' : 'transport_unavailable';

/** Classifies the page result of one provider create call. */
export function createOutcome(result: unknown): CreateOutcome {
  if (record(result) && result.ok === true && typeof result.gid === 'string' && GROUP_ID.test(result.gid)) {
    return { state: 'created', chatId: result.gid };
  }
  // Only the prepared stage proves that nothing reached WhatsApp.
  if (record(result) && result.ok === false && result.stage === 'prepared') return { state: 'not_dispatched' };
  if (record(result) && result.ok === false) return { state: 'unknown', code: 'provider_rejected' };
  return { state: 'unknown', code: 'transport_unavailable' };
}

function members(group: ProviderGroup): GroupMember[] {
  const seen = new Set<string>();
  return group.members.flatMap(({ id, admin }) =>
    wireId(id) && !seen.has(id) && seen.add(id) ? [{ participant_id: id, admin }] : []);
}

/**
 * Runs `group_command` work for one session. `create_group` is idempotent per
 * account and request ID: the attempt is journaled before the provider is
 * called, a repeat is answered from the journal, and an attempt without a
 * recorded result is settled only by reading the account's groups back. A
 * request with a journal record is never created again. Creates and changes of
 * a group run one at a time; metadata reads run concurrently.
 */
export class GroupCommands {
  #tail: Promise<unknown> = Promise.resolve();

  constructor(private readonly options: GroupCommandsOptions) {}

  /** Answers one command. Never rejects. */
  handle(command: GroupCommand, signal: AbortSignal): Promise<GroupResult> {
    if (command.type === 'group_metadata') {
      return this.#metadata(command.chat_id, signal).catch(error => failed(failureCode(error), 'not_attempted'));
    }
    const next = this.#tail.then(() => command.type === 'create_group' ? this.#create(command, signal) : this.#change(command, signal))
      .catch(() => failed('transport_unavailable', 'unknown'));
    this.#tail = next;
    return next;
  }

  async #metadata(chatId: string, signal: AbortSignal): Promise<GroupResult> {
    if (!GROUP_ID.test(chatId)) return failed('provider_rejected', 'not_attempted');
    const group = await timed(() => this.options.provider.getGroup(chatId), signal, this.options.timeoutMs);
    if (!group || group.id !== chatId) return failed('provider_rejected', 'not_attempted');
    return { state: 'metadata', chat_id: chatId, creator_id: wireId(group.ownerId) ? group.ownerId : null, members: members(group) };
  }

  // Sets a name or picture once. Both only set a value, so nothing is journaled
  // and Core may repeat an unclear one. A name is settled by reading it back.
  async #change(command: GroupCommandSetGroupSubject | GroupCommandSetGroupPicture, signal: AbortSignal): Promise<GroupResult> {
    const { provider, timeoutMs } = this.options;
    const chatId = command.chat_id;
    const updated: GroupResult = { state: 'updated', chat_id: chatId };
    const read = () => timed(() => provider.getGroup(chatId), signal, timeoutMs);
    const named = (group?: ProviderGroup) => command.type === 'set_group_subject' && group?.name === command.title;
    let called = false;
    try {
      const group = await read();
      if (!GROUP_ID.test(chatId) || group?.id !== chatId) return failed('provider_rejected', 'not_attempted');
      if (named(group)) return updated;
      const accepted = await timed(() => {
        called = true;
        const call = command.type === 'set_group_subject' ? provider.setGroupSubject(chatId, command.title)
          : provider.setGroupPicture(chatId, command.mime, command.data);
        this.options.track?.(call);
        return call;
      }, signal, timeoutMs);
      return accepted ? updated : failed('provider_rejected', 'not_attempted');
    } catch (error) {
      if (!called) return failed(failureCode(error), 'not_attempted');
      return named(await read().catch(() => undefined)) ? updated : failed(failureCode(error), 'unknown');
    }
  }

  async #create(command: GroupCommandCreateGroup, signal: AbortSignal): Promise<GroupResult> {
    const { journal, accountId } = this.options;
    const participants = [...command.participants].sort();
    const admins = [...command.admins].sort();
    const material = sha256(JSON.stringify([command.title, participants, admins]));
    // An unreadable record can belong to an earlier attempt, so it never leads to a create.
    const previous = await journal.get(accountId, command.request_id);
    if (previous) {
      // Older records included admins separately. Preserve retry compatibility
      // only when the older record also proves the requested admin set.
      const legacyMatch = previous.material === sha256(JSON.stringify([command.title, participants])) &&
        JSON.stringify([...previous.admins].sort()) === JSON.stringify(admins);
      if (previous.material !== material && !legacyMatch) return failed('provider_rejected', 'not_attempted');
      if (previous.state === 'created') {
        return this.#created(command, previous.chat_id!, 'journal', previous.members ?? this.#requested(command, previous.setup));
      }
      // The earlier attempt's result is unknown. Only a read-back can settle it.
      const found = await this.#readBack(command, previous.started_at_ms, signal);
      return found ? this.#settle(command, previous, found, 'lookup', signal) : failed('transport_unavailable', 'unknown');
    }

    if (signal.aborted) return failed('session_unavailable', 'not_attempted');
    const entry: GroupRecord = {
      account_id: accountId, request_id: command.request_id, material, admins: [...command.admins], state: 'creating',
      started_at_ms: (this.options.now ?? Date.now)(), chat_id: null, members: null, setup: null,
    };
    try {
      await journal.begin(entry);
    } catch (error) {
      if (error instanceof Error && error.message === 'group_journal_conflict') return failed('transport_unavailable', 'unknown');
      // The provider was not called. Remove a record that may have been published.
      await journal.remove(accountId, command.request_id).catch(() => {});
      return failed('transport_unavailable', 'not_attempted');
    }

    let outcome: CreateOutcome;
    let called = false;
    try {
      outcome = createOutcome(await timed(() => {
        called = true;
        const call = this.options.provider.createGroup(command.title, command.participants);
        this.options.track?.(call);
        return call;
      }, signal, this.options.timeoutMs));
    } catch (error) {
      outcome = { state: 'unknown', code: failureCode(error) };
    }
    if (!called || outcome.state === 'not_dispatched') {
      await journal.remove(accountId, command.request_id).catch(() => {});
      return failed(called ? 'provider_rejected' : 'session_unavailable', 'not_attempted');
    }
    if (outcome.state === 'created') return this.#settle(command, entry, outcome.chatId, 'provider', signal);
    const found = await this.#readBack(command, entry.started_at_ms, signal);
    return found ? this.#settle(command, entry, found, 'lookup', signal) : failed(outcome.code, 'unknown');
  }

  // Exactly one group with the request's title and participants that this
  // account created after the attempt started and that no other request holds.
  // Several matches settle nothing. A failed read proves nothing and is retried.
  async #readBack(command: GroupCommandCreateGroup, startedAtMs: number, signal: AbortSignal) {
    const { provider, journal, accountId, ownId, timeoutMs } = this.options;
    for (let attempt = 0; attempt < LOOKUP_ATTEMPTS; attempt += 1) {
      try {
        if (attempt) await delay(this.options.lookupDelayMs ?? LOOKUP_DELAY_MS, undefined, { signal });
        const groups = await timed(() => provider.listGroups(), signal, timeoutMs);
        const found = new Set<string>();
        for (const group of groups) {
          const memberIds = new Set(group.members.map(member => member.id));
          if (GROUP_ID.test(group.id) && group.name === command.title && group.ownerId === ownId &&
              group.creationMs !== null && group.creationMs >= startedAtMs - CREATION_SLACK_MS &&
              command.participants.every(id => memberIds.has(id)) &&
              !await journal.recordedElsewhere(group.id, accountId, command.request_id)) {
            found.add(group.id);
          }
        }
        if (found.size === 1) return [...found][0];
        if (found.size > 1) return;
      } catch {
        if (signal.aborted) return;
      }
    }
    return;
  }

  async #settle(command: GroupCommandCreateGroup, entry: GroupRecord, chatId: string, source: GroupSource, signal: AbortSignal) {
    const created: GroupRecord = {
      ...entry, state: 'created', chat_id: chatId, members: this.#requested(command, null), setup: null,
    };
    // The answer follows the durable record. Without it, a retry settles by read-back.
    await this.options.journal.update(created);
    const setup = await this.#finish(chatId, command.admins, signal);
    let reported: GroupMember[] | undefined;
    try {
      const group = await timed(() => this.options.provider.getGroup(chatId), signal, this.options.timeoutMs);
      if (group?.id === chatId) reported = members(group);
    } catch { /* The requested participants stand in. */ }
    const final = reported ?? this.#requested(command, setup);
    await this.options.journal.update({ ...created, members: final, setup }).catch(() => {});
    return this.#created(command, chatId, source, final);
  }

  // Promotes the requested admins and lets every member post. Each step is
  // tried once, its outcome is recorded, and it never changes the result.
  async #finish(chatId: string, admins: string[], signal: AbortSignal): Promise<GroupSetup> {
    const { provider, timeoutMs } = this.options;
    const setup = { admins: false, open: false };
    try {
      if (admins.length) {
        await timed(() => provider.promoteParticipants(chatId, admins), signal, timeoutMs);
        setup.admins = true;
      }
      setup.open = await timed(() => provider.setMessagesAdminsOnly(chatId, false), signal, timeoutMs);
    } catch { /* Recorded in `setup`. */ }
    return setup;
  }

  // The requested participants, used when the group's members cannot be read.
  #requested(command: GroupCommandCreateGroup, setup: GroupSetup | null): GroupMember[] {
    return command.participants.map(id => ({
      participant_id: id, admin: id === this.options.ownId || (setup?.admins === true && command.admins.includes(id)),
    }));
  }

  #created(command: GroupCommandCreateGroup, chatId: string, source: GroupSource, list: GroupMember[]): GroupResult {
    return { state: 'created', request_id: command.request_id, chat_id: chatId, source, members: list };
  }
}
