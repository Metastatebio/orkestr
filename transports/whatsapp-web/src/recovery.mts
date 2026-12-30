import { lstat, readFile } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { countChanges, editTime, writeGapReport, writePrivateFile, type GapChange, type GapChangeCounts } from './gap-changes.mjs';
import type { ProviderMessage } from './provider.mjs';
import { chatKind, type Final, type ReplaySession, type SessionObserver } from './transport.mjs';
import { record, sha256, wireId } from './wire.mjs';

export const RECOVERY_STATE_FORMAT = 'orkestr-whatsapp-recovery-v1';
export const CUT_CURSOR_FORMAT = 'orkestr-whatsapp-cut-cursor-v1';
export const RECOVERY_STATE_FILE = 'inbound-cursor.json';
// First time WhatsApp did not have a pending message, by message ID. A file of its own,
// because an older leaf refuses unknown keys in the state file and ignores this one.
export const RECOVERY_MISSING_FILE = 'pending-missing.json';
/** A pending message is given up after this long, and is no longer new input when it is this old. */
const PENDING_KEPT_MS = 7 * 24 * 60 * 60_000;
const FETCH_CONCURRENCY = 4;
const FETCH_RETRY_MS = 2_000;
export const MAX_RECENT_IDS = 200;

// Messages at or before `after` are settled. Of the messages carrying exactly
// `after`, only those in `boundary` are settled. `recent` holds the previous
// transport's last provider IDs, so a later revoke of one is a gap deletion.
// For unsettled messages, keep each reported edit version until the replay cursor settles its message.
type EditVersion = string | number;
type Cursor = {
  after: number; boundary: Set<string>; recent: Set<string>; editsChecked: number; pending: Set<string>;
  reportedEdits: Map<string, EditVersion>;
};
type ObservedChange = { change: GapChange; version?: EditVersion };
// One session's unconfirmed messages in a chat, oldest first.
type Tracked = { id: string; time: number; final?: Final };

export interface RecoveryOptions {
  accountId: string;
  stateDirectory: string;
  cutCursor: string | null;
  maxMessagesPerChat: number;
  log(line: string): void;
}

export interface RecoveryPass {
  chats: number;
  replayed: number;
  settled: number;
  failed: number;
  windowExceeded: number;
  changes: GapChangeCounts;
}

function providerTime(message: ProviderMessage) {
  const seconds = message.timestamp;
  return Number.isSafeInteger(seconds) && seconds > 0 ? seconds * 1000 : undefined;
}

/** Names a chat or message in the log without its WhatsApp ID, which can hold a phone number. */
export function reference(id: string) {
  return sha256(id).slice(0, 12);
}

function chatOf(message: ProviderMessage) {
  return message.fromMe ? message.to : message.from;
}

function fresh(cursor: Cursor, time: number, id: string) {
  return cursor.pending.has(id) || time > cursor.after || (time === cursor.after && !cursor.boundary.has(id));
}

const millis = (value: unknown): value is number => typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;

// Edit bookkeeping only appears in the leaf's state.
function parseChats(value: unknown, state: boolean): Map<string, Cursor> | undefined {
  if (!record(value)) return;
  const allowed = new Set(['after_ms', 'boundary_ids', 'recent_ids', 'pending_ids',
    ...(state ? ['edits_checked_ms', 'reported_edits'] : [])]);
  const chats = new Map<string, Cursor>();
  for (const [chat, cursor] of Object.entries(value)) {
    if (!wireId(chat) || !chatKind(chat) || !record(cursor) || !('after_ms' in cursor) || !('boundary_ids' in cursor) ||
        !Object.keys(cursor).every(key => allowed.has(key))) return;
    const { after_ms: after, boundary_ids: boundary, recent_ids: recent = [], edits_checked_ms: checked = 0,
      pending_ids: pending = [], reported_edits: reported = {} } = cursor;
    if (!millis(after) || !Array.isArray(boundary) || !boundary.every(wireId) || !millis(checked) ||
        !Array.isArray(pending) || !pending.every(wireId) ||
        !Array.isArray(recent) || recent.length > MAX_RECENT_IDS || !recent.every(wireId) || !record(reported)) return;
    const reportedEdits = new Map<string, EditVersion>();
    for (const [id, version] of Object.entries(reported)) {
      if (!wireId(id) || !(wireId(version) || millis(version))) return;
      reportedEdits.set(id, version);
    }
    chats.set(chat, { after, boundary: new Set(boundary), recent: new Set(recent), editsChecked: checked,
      pending: new Set(pending), reportedEdits });
  }
  return chats;
}

// A cut generation is the host's cut time in milliseconds.
function generation(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0;
}

function parseCut(value: unknown) {
  if (!record(value) || value.format !== CUT_CURSOR_FORMAT ||
      !Object.keys(value).every(key => ['format', 'generation', 'chats'].includes(key)) ||
      ('generation' in value && !generation(value.generation))) return;
  const chats = parseChats(value.chats, false);
  return chats && { generation: generation(value.generation) ? value.generation : null, chats };
}

function parseState(value: unknown, accountId: string) {
  if (!record(value) || Object.keys(value).length !== 4 || value.format !== RECOVERY_STATE_FORMAT ||
      value.account_id !== accountId || (value.generation !== null && !generation(value.generation))) return;
  const chats = parseChats(value.chats, true);
  return chats && { generation: value.generation as number | null, chats };
}

async function readJson(path: string) {
  let text: string;
  try {
    text = await readFile(path, 'utf8');
  } catch (error) {
    if (record(error) && error.code === 'ENOENT') return undefined;
    throw error;
  }
  try {
    return JSON.parse(text) as unknown;
  } catch {
    return null;
  }
}

/**
 * Persists per-chat inbound cursors and replays provider history after each
 * ready session. A cursor advances over replayed and live messages whose Core
 * result is final, in provider timestamp order, so an unfinished observation
 * is replayed on the next ready session under the same event ID.
 */
export class InboundRecovery implements SessionObserver {
  readonly #chats: Map<string, Cursor>;
  readonly #missing: Map<string, number>;
  readonly #unmatched = new Set<string>();
  #missingStored: string;
  #generation: number | null;
  #tracked = new Map<string, Tracked[]>();
  #awaitingHistory = new Set<string>();
  #writing: Promise<void> = Promise.resolve();
  #reporting: Promise<unknown> = Promise.resolve();
  #queued: Promise<void> | undefined;
  /** The latest replay pass, for diagnostics and tests. */
  lastPass: Promise<RecoveryPass> | undefined;

  private constructor(private readonly options: RecoveryOptions, chats: Map<string, Cursor>, cutGeneration: number | null,
    missing: Map<string, number>) {
    this.#chats = chats;
    this.#missing = missing;
    this.#missingStored = JSON.stringify(Object.fromEntries(missing));
    this.#generation = cutGeneration;
  }

  /**
   * Loads the stored cursors. A cut cursor seeds an empty state. Over existing
   * state, a cut with a higher generation replaces the chats it lists and a
   * lower or equal one is ignored. A cut without a generation is refused then.
   */
  static async open(options: RecoveryOptions) {
    const directory = options.stateDirectory;
    if (!isAbsolute(directory) || !Number.isSafeInteger(options.maxMessagesPerChat) || options.maxMessagesPerChat < 1) {
      throw new Error('invalid_recovery_options');
    }
    const info = await lstat(directory);
    if (!info.isDirectory() || (info.mode & 0o077) !== 0) throw new Error('invalid_recovery_state_directory');
    const stored = await readJson(join(directory, RECOVERY_STATE_FILE));
    const state = stored === undefined ? undefined : parseState(stored, options.accountId);
    if (stored !== undefined && !state) throw new Error('invalid_recovery_state');
    const raw = options.cutCursor === null ? undefined : await readJson(options.cutCursor);
    if (!state && options.cutCursor !== null && raw === undefined) throw new Error('cut_cursor_missing');
    const cut = raw === undefined ? undefined : parseCut(raw);
    if (raw !== undefined && !cut) throw new Error('invalid_cut_cursor');
    // An unreadable file only starts the time again.
    const noted = await readJson(join(directory, RECOVERY_MISSING_FILE));
    const missing = new Map(Object.entries(record(noted) ? noted : {})
      .filter((entry): entry is [string, number] => wireId(entry[0]) && millis(entry[1])));
    if (!state) {
      const recovery = new InboundRecovery(options, cut?.chats ?? new Map(), cut?.generation ?? null, missing);
      await recovery.#persist();
      return recovery;
    }
    const recovery = new InboundRecovery(options, state.chats, state.generation, missing);
    if (cut && cut.generation === null) throw new Error('cut_cursor_generation_required');
    if (cut && (state.generation === null || cut.generation! > state.generation)) {
      for (const [chat, cursor] of cut.chats) state.chats.set(chat, cursor);
      recovery.#generation = cut.generation;
      options.log(`whatsapp_leaf recovery_cut_applied chats=${cut.chats.size}`);
      await recovery.#persist();
    }
    return recovery;
  }

  /** A copy of the persisted cursors. */
  cursors() {
    return new Map([...this.#chats].map(([chat, { after, boundary, recent, editsChecked }]) => [chat, {
      after_ms: after, boundary_ids: [...boundary].sort(),
      ...(recent.size && { recent_ids: [...recent].sort() }),
      ...(editsChecked && { edits_checked_ms: editsChecked }),
    }]));
  }

  get generation() { return this.#generation; }

  /** Starts tracking a newly bound chat at this message. Resolves once the cursor is stored. */
  async bound(chatId: string, message: ProviderMessage) {
    const time = providerTime(message);
    if (this.#chats.has(chatId) || time === undefined) return;
    // Earlier history in a new chat is not synthesized.
    this.#chats.set(chatId, { after: time - 1, boundary: new Set(), recent: new Set(), editsChecked: 0,
      pending: new Set(), reportedEdits: new Map() });
    await this.#persist().catch(() => this.options.log('ALERT whatsapp_leaf recovery_state_write_failed'));
  }

  inbound(chatId: string, message: ProviderMessage, final: Promise<Final>) {
    const cursor = this.#chats.get(chatId);
    const time = providerTime(message);
    const id = message.id?._serialized;
    // Provider callbacks can arrive behind the cursor. Keep their exact IDs
    // eligible for reconnect replay until Core confirms them.
    if (cursor && time !== undefined && wireId(id) && !fresh(cursor, time, id)) {
      cursor.pending.add(id);
      this.#persist().catch(() => this.options.log('ALERT whatsapp_leaf recovery_state_write_failed'));
    }
    if (!this.#awaitingHistory.has(chatId)) this.#track(this.#tracked, chatId, message, final);
  }

  /** Reports a sender Core does not list, once per chat, sender and problem while this process runs. */
  senderUnmatched(problem: 'unknown' | 'lookup_failed', bindingId: string, senderId: string) {
    const line = `ALERT whatsapp_leaf recovery_sender_${problem} chat=${bindingId.slice(0, 8)} sender=${reference(senderId)}`;
    if (this.#unmatched.has(line)) return;
    this.#unmatched.add(line);
    this.options.log(line);
  }

  ready(session: ReplaySession) {
    // Live callbacks for tracked chats wait until each chat's history is queued.
    const chats = [...this.#chats.keys()];
    session.hold(chats);
    this.#tracked = new Map();
    this.#awaitingHistory = new Set(chats);
    const pass = this.#replay(session, chats, this.#tracked);
    this.lastPass = pass;
    pass.then(result => {
      this.options.log(`whatsapp_leaf recovery chats=${result.chats} replayed=${result.replayed} ` +
        `settled=${result.settled} failed=${result.failed} window_exceeded=${result.windowExceeded}`);
      if (result.windowExceeded) this.options.log(`ALERT whatsapp_leaf recovery_window_exceeded chats=${result.windowExceeded}`);
      const { chats: changed, edited, deleted, editedBeforeReplay } = result.changes;
      this.options.log(`whatsapp_leaf recovery_changes chats=${changed} edited=${edited} deleted=${deleted} ` +
        `edited_before_replay=${editedBeforeReplay}`);
    }, () => this.options.log('ALERT whatsapp_leaf recovery_state_write_failed'));
  }

  /** Resolves after the latest pass and every queued state write. */
  async flush() {
    await this.lastPass?.catch(() => {});
    await this.#writing.catch(() => {});
  }

  async #replay(session: ReplaySession, chats: string[], tracked: Map<string, Tracked[]>): Promise<RecoveryPass> {
    const limit = this.options.maxMessagesPerChat;
    const pass = { chats: 0, replayed: 0, settled: 0, failed: 0, windowExceeded: 0 };
    const outcomes: Promise<Final>[] = [];
    const changes = new Map<string, ObservedChange[]>();
    let resolveReport!: (written: boolean) => void;
    const reportWritten = new Promise<boolean>(resolve => { resolveReport = resolve; });
    // Resolves false when the chat's history could not be read.
    const replayChat = async (chat: string) => {
      const cursor = this.#chats.get(chat)!;
      const { after, recent, editsChecked } = cursor;
      const messages = await session.fetchRecent(chat, limit).catch(() => undefined);
      if (!messages) return false;
      pass.chats += 1;
      // Only a recent window reaching before the cursor proves coverage at
      // capacity. An exact pending-ID lookup cannot fill a gap in that window.
      if (messages.length >= limit && !messages.some(message => {
        const time = providerTime(message);
        return time !== undefined && time < after && wireId(message.id?._serialized) && chatOf(message) === chat;
      })) {
        pass.windowExceeded += 1;
        return true;
      }
      const fetched = new Set(messages.map(message => message.id?._serialized));
      for (const id of cursor.pending) {
        if (fetched.has(id) || !session.fetchById || session.signal.aborted) continue;
        let message: ProviderMessage | null | undefined;
        try {
          message = await session.fetchById(id);
        } catch {
          if (!session.signal.aborted) pass.failed += 1;
          continue;
        }
        if (message?.id?._serialized === id && chatOf(message) === chat) messages.push(message);
        else if (!session.signal.aborted) {
          // WhatsApp Web may not have synced yet, so one miss proves nothing.
          pass.failed += 1;
          const since = this.#missing.get(id) ?? Date.now();
          this.#missing.set(id, since);
          if (Date.now() - since >= PENDING_KEPT_MS) this.#giveUp(cursor, chat, id, 'gone');
        }
      }
      for (const message of messages) {
        const id = message.id?._serialized;
        const time = providerTime(message);
        if (!wireId(id) || !cursor.pending.has(id)) continue;
        this.#missing.delete(id);
        if (time !== undefined && time <= after && Date.now() - time >= PENDING_KEPT_MS) this.#giveUp(cursor, chat, id, 'old');
      }
      const seen = new Set<string>();
      const window = messages
        .map((message, index) => ({ message, index, time: providerTime(message), id: message.id?._serialized }))
        .filter((item): item is typeof item & { time: number; id: string } => item.time !== undefined &&
          wireId(item.id) && chatOf(item.message) === chat && !seen.has(item.id) && !!seen.add(item.id))
        .sort((a, b) => a.time - b.time || a.index - b.index);
      const items = window.filter(({ time, id }) => fresh(cursor, time, id));
      changes.set(chat, window.flatMap(({ message, id, time }) => {
        const isFresh = fresh(cursor, time, id);
        const change = classify(message, id, time, isFresh, recent, Math.max(after, editsChecked));
        if (!change) return [];
        const key = message.latestEditMsgKey?._serialized ?? message.latestEditMsgKey?.id;
        return [{ change, ...(change.kind === 'edited_before_replay' && {
          version: wireId(key) ? key : change.edited_at_ms ?? 0,
        }) }];
      }));
      if (session.signal.aborted) return true;
      this.#awaitingHistory.delete(chat);
      for (const { message } of items) {
        // Self-sent messages are not owner input and are never replayed.
        const edited = editTime(message) !== undefined || !!message.latestEditMsgKey;
        const final = message.fromMe ? Promise.resolve(true) : edited ? reportWritten : session.replay(message);
        if (!message.fromMe && !edited) pass.replayed += 1;
        this.#track(tracked, chat, message, final);
        outcomes.push(final);
      }
      return true;
    };
    // A few fetches run at once to bound browser work. Each chat is released
    // as soon as its history is queued.
    const round = async (queue: string[], retry?: string[]) => {
      const worker = async () => {
        for (let chat = queue.shift(); chat !== undefined; chat = queue.shift()) {
          let read = false;
          try {
            if (!session.signal.aborted) read = await replayChat(chat);
          } finally {
            if (!read && retry && !session.signal.aborted) retry.push(chat);
            else {
              if (!read && !session.signal.aborted) unread += 1;
              session.release(chat);
            }
          }
        }
      };
      await Promise.all(Array.from({ length: Math.min(FETCH_CONCURRENCY, queue.length) }, worker));
    };
    // Nothing else reads a chat's gap before the next ready session. A failed
    // read is tried again once every other chat is done, and its live callbacks
    // wait until then so that they do not overtake the gap.
    let unread = 0;
    const retry: string[] = [];
    await round([...chats], retry);
    if (retry.length) {
      await delay(FETCH_RETRY_MS, undefined, { signal: session.signal }).catch(() => {});
      await round(retry);
    }
    pass.failed += unread;
    // `failed` also counts pending IDs the provider no longer finds, so it cannot show this alone.
    if (unread) this.options.log(`ALERT whatsapp_leaf recovery_history_unread chats=${unread}`);
    // Consecutive sessions can finish fetching together. Compare against the latest report before writing.
    const reporting = this.#reporting.then(() => this.#report(session.epoch, changes));
    this.#reporting = reporting;
    const { written, counts } = await reporting;
    resolveReport(written);
    for (const final of await Promise.all(outcomes)) if (final === true) pass.settled += 1;
    await this.#persist();
    await this.#persistMissing();
    return { ...pass, changes: counts };
  }

  async #persistMissing() {
    const pending = new Set([...this.#chats.values()].flatMap(cursor => [...cursor.pending]));
    for (const id of this.#missing.keys()) if (!pending.has(id)) this.#missing.delete(id);
    const body = JSON.stringify(Object.fromEntries(this.#missing));
    if (body === this.#missingStored) return;
    await writePrivateFile(this.options.stateDirectory, RECOVERY_MISSING_FILE, body);
    this.#missingStored = body;
  }

  #giveUp(cursor: Cursor, chat: string, id: string, reason: 'gone' | 'old') {
    cursor.pending.delete(id);
    this.options.log(`ALERT whatsapp_leaf recovery_message_${reason} chat=${reference(chat)} message=${reference(id)}`);
  }

  async #report(epoch: string, observed: Map<string, ObservedChange[]>) {
    const changes = new Map<string, GapChange[]>();
    const versions = new Map<string, ObservedChange[]>();
    for (const [chat, list] of observed) {
      const cursor = this.#chats.get(chat)!;
      const unreported = list.filter(({ change, version }) => {
        const id = change.provider_message_id;
        if (version !== undefined) {
          return fresh(cursor, change.sent_at_ms, id) && cursor.reportedEdits.get(id) !== version;
        }
        if (change.kind === 'deleted') return cursor.recent.has(id);
        return (change.edited_at_ms ?? 0) > cursor.editsChecked;
      });
      versions.set(chat, unreported);
      changes.set(chat, unreported.map(({ change }) => change));
    }
    const counts = countChanges(changes);
    if (!counts.chats) return { written: true, counts };
    try {
      await writeGapReport(this.options.stateDirectory, this.options.accountId, epoch, changes);
    } catch {
      this.options.log('ALERT whatsapp_leaf recovery_report_write_failed');
      return { written: false, counts };
    }
    for (const [chat, list] of versions) {
      const cursor = this.#chats.get(chat)!;
      for (const { change, version } of list) {
        if (change.kind === 'deleted') cursor.recent.delete(change.provider_message_id);
        else cursor.editsChecked = Math.max(cursor.editsChecked, change.edited_at_ms ?? 0);
        if (version !== undefined && fresh(cursor, change.sent_at_ms, change.provider_message_id)) {
          cursor.reportedEdits.set(change.provider_message_id, version);
        }
      }
    }
    return { written: true, counts };
  }

  // A message in a chat without a cursor stays listed until its result, so the
  // first message of a newly bound chat is covered once `bound` adds the cursor.
  #track(tracked: Map<string, Tracked[]>, chat: string, message: ProviderMessage, final: Promise<Final>) {
    const cursor = this.#chats.get(chat);
    const time = providerTime(message);
    const id = message.id?._serialized;
    if (time === undefined || !wireId(id) || (cursor && !fresh(cursor, time, id))) return;
    const list = tracked.get(chat) ?? [];
    tracked.set(chat, list);
    if (list.some(entry => entry.id === id)) return;
    const entry: Tracked = { id, time };
    const at = list.findIndex(other => other.time > time);
    list.splice(at < 0 ? list.length : at, 0, entry);
    void final.then(value => {
      entry.final = value;
      if (this.#chats.has(chat)) {
        this.#advance(chat, list);
        return;
      }
      list.splice(list.indexOf(entry), 1);
      if (!list.length && tracked.get(chat) === list) tracked.delete(chat);
    });
  }

  // The cursor moves over the oldest consecutive final messages. Cursors only
  // move forward, so an older session's results cannot undo a newer one.
  #advance(chat: string, list: Tracked[]) {
    const cursor = this.#chats.get(chat);
    if (!cursor || this.#awaitingHistory.has(chat)) return;
    let moved = false;
    while (list.length) {
      const [first] = list as [Tracked];
      if (fresh(cursor, first.time, first.id)) {
        if (!first.final) break;
        if (first.time > cursor.after) {
          cursor.after = first.time;
          cursor.boundary = new Set([first.id]);
        } else if (first.time === cursor.after) {
          cursor.boundary.add(first.id);
        }
        // A held message is offered again by its ID, stored together with the cursor that passes it.
        if (first.final === 'held') cursor.pending.add(first.id);
        else cursor.pending.delete(first.id);
        cursor.reportedEdits.delete(first.id);
        moved = true;
      }
      list.shift();
    }
    if (moved) this.#persist().catch(() => this.options.log('ALERT whatsapp_leaf recovery_state_write_failed'));
  }

  #persist() {
    this.#queued ??= this.#writing.catch(() => {}).then(() => {
      this.#queued = undefined;
      return this.#write();
    });
    this.#writing = this.#queued;
    return this.#queued;
  }

  #write() {
    const chats = Object.fromEntries([...this.cursors()].sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
      .map(([chat, cursor]) => {
        const { pending, reportedEdits } = this.#chats.get(chat)!;
        return [chat, { ...cursor, ...(pending.size && { pending_ids: [...pending].sort() }),
          ...(reportedEdits.size && { reported_edits: Object.fromEntries(reportedEdits) }) }];
      }));
    const body = JSON.stringify({ format: RECOVERY_STATE_FORMAT, account_id: this.options.accountId, generation: this.#generation, chats });
    return writePrivateFile(this.options.stateDirectory, RECOVERY_STATE_FILE, body);
  }
}

// Changes found in a fetched window. Edits count once their sender time is
// newer than `edited`, the larger of the cursor and the last reported edit.
function classify(message: ProviderMessage, id: string, time: number, isFresh: boolean, recent: Set<string>, edited: number): GapChange | undefined {
  const base = { provider_message_id: id, from_me: message.fromMe, sent_at_ms: time };
  if (message.type === 'revoked') return recent.has(id) ? { ...base, kind: 'deleted' } : undefined;
  const at = editTime(message);
  if (at === undefined) {
    return isFresh && !message.fromMe && message.latestEditMsgKey ? { ...base, kind: 'edited_before_replay' } : undefined;
  }
  // A fresh self-sent message is not replayed, so its edit loses nothing.
  if (isFresh) return message.fromMe ? undefined : { ...base, kind: 'edited_before_replay', edited_at_ms: at };
  if (at <= edited) return;
  return { ...base, kind: 'edited', edited_at_ms: at };
}
