import { lstat, readFile } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import timers from 'node:timers/promises';
import { countChanges, editTime, writeGapReport, writePrivateFile, type GapChange, type GapChangeCounts } from './gap-changes.mjs';
import type { ProviderMessage } from './provider.mjs';
import { chatKind, type ReplaySession, type SessionObserver } from './transport.mjs';
import { record, timed, wireId } from './wire.mjs';

export const RECOVERY_STATE_FORMAT = 'orkestr-whatsapp-recovery-v1';
export const CUT_CURSOR_FORMAT = 'orkestr-whatsapp-cut-cursor-v1';
export const RECOVERY_STATE_FILE = 'inbound-cursor.json';
const FETCH_CONCURRENCY = 4;
const FETCH_LIMIT = 2_000;
const FETCH_RETRY_MS = [2_000, 10_000];
// From a chat's first read. Its live messages wait no longer than this.
const CHAT_DEADLINE_MS = 30_000;
// No further chat is read while this many replayed messages wait for Core.
const MAX_WAITING_REPLAYS = 500;
// A pending message that WhatsApp did not find in this many sessions is given up with an alert.
const MAX_PENDING_MISSES = 3;
const PENDING_MISSES_FILE = 'pending-misses.json';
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
type Tracked = { id: string; time: number; final?: boolean };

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
  pendingMissing: number;
  windowExceeded: number;
  changes: GapChangeCounts;
}

function providerTime(message: ProviderMessage) {
  const seconds = message.timestamp;
  return Number.isSafeInteger(seconds) && seconds > 0 ? seconds * 1000 : undefined;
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
  #generation: number | null;
  #tracked = new Map<string, Tracked[]>();
  #awaitingHistory = new Set<string>();
  #writing: Promise<void> = Promise.resolve();
  #reporting: Promise<unknown> = Promise.resolve();
  #queued: Promise<void> | undefined;
  // A file of its own: an older leaf refuses unknown keys in its state.
  #misses = new Map<string, number>();
  // The newest settled message at the start of the first session whose new groups are not all read yet.
  #newSince: number | undefined;
  /** The latest replay pass, for diagnostics and tests. */
  lastPass: Promise<RecoveryPass> | undefined;

  private constructor(private readonly options: RecoveryOptions, chats: Map<string, Cursor>, cutGeneration: number | null) {
    this.#chats = chats;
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
    const misses = await readJson(join(directory, PENDING_MISSES_FILE));
    const counted = new Map(Object.entries(record(misses) ? misses : {}).filter((entry): entry is [string, number] => millis(entry[1])));
    const raw = options.cutCursor === null ? undefined : await readJson(options.cutCursor);
    if (!state && options.cutCursor !== null && raw === undefined) throw new Error('cut_cursor_missing');
    const cut = raw === undefined ? undefined : parseCut(raw);
    if (raw !== undefined && !cut) throw new Error('invalid_cut_cursor');
    if (!state) {
      const recovery = new InboundRecovery(options, cut?.chats ?? new Map(), cut?.generation ?? null);
      await recovery.#persist();
      return recovery;
    }
    const recovery = new InboundRecovery(options, state.chats, state.generation);
    recovery.#misses = counted;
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

  inbound(chatId: string, message: ProviderMessage, final: Promise<boolean>) {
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

  ready(session: ReplaySession) {
    if (this.#chats.size) this.#newSince ??= Math.max(...[...this.#chats.values()].map(cursor => cursor.after));
    // Live callbacks for tracked chats wait until each chat's history is queued.
    const chats = [...this.#chats.keys()];
    session.hold(chats);
    this.#tracked = new Map();
    this.#awaitingHistory = new Set(chats);
    const pass = this.#replay(session, chats, this.#tracked);
    this.lastPass = pass;
    pass.then(result => {
      this.options.log(`whatsapp_leaf recovery chats=${result.chats} replayed=${result.replayed} ` +
        `settled=${result.settled} failed=${result.failed} pending_missing=${result.pendingMissing} window_exceeded=${result.windowExceeded}`);
      if (result.windowExceeded && !session.signal.aborted) {
        this.options.log(`ALERT whatsapp_leaf recovery_window_exceeded chats=${result.windowExceeded}`);
      }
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
    const firstLimit = this.options.maxMessagesPerChat;
    const maxLimit = Math.max(firstLimit, FETCH_LIMIT);
    const pass = { chats: 0, replayed: 0, settled: 0, failed: 0, pendingMissing: 0, windowExceeded: 0 };
    const outcomes: Promise<boolean>[] = [];
    const changes = new Map<string, ObservedChange[]>();
    let resolveReport!: (written: boolean) => void;
    const reportWritten = new Promise<boolean>(resolve => { resolveReport = resolve; });
    const deadlines = new Map<string, number>();
    const waiting = new Set<Promise<boolean>>();
    let givenUp = 0;
    // `retry`: failed and may work later in this pass. `unread`: given up until the next ready session.
    const replayChat = async (chat: string): Promise<'read' | 'retry' | 'unread'> => {
      const cursor = this.#chats.get(chat)!;
      const { after, recent, editsChecked } = cursor;
      let messages: ProviderMessage[];
      const deadline = deadlines.get(chat) ?? Date.now() + CHAT_DEADLINE_MS;
      deadlines.set(chat, deadline);
      for (let limit = firstLimit; ; limit = Math.min(limit * 2, maxLimit)) {
        const left = deadline - Date.now();
        if (left <= 0) return 'unread';
        try {
          messages = await timed(() => session.fetchRecent(chat, limit), session.signal, left);
        } catch (error) {
          // The page cannot cancel a read. One that timed out still runs, so it is not repeated.
          return error instanceof DOMException && error.name === 'TimeoutError' ? 'unread' : 'retry';
        }
        if (!messages || session.signal.aborted) return 'retry';
        // A full window needs to reach before the cursor. Exact pending-ID
        // lookups cannot prove coverage for the gap.
        if (messages.length < limit || messages.some(message => {
          const time = providerTime(message);
          return time !== undefined && time < after && wireId(message.id?._serialized) && chatOf(message) === chat;
        })) break;
        if (limit === maxLimit) {
          pass.chats += 1;
          pass.windowExceeded += 1;
          return 'read';
        }
      }
      pass.chats += 1;
      const fetched = new Set(messages.map(message => message.id?._serialized));
      for (const id of cursor.pending) {
        if (session.signal.aborted) return 'retry';
        if (fetched.has(id) || !session.fetchById) continue;
        try {
          const message = await timed(() => session.fetchById!(id), session.signal, Math.max(1, deadline - Date.now()));
          if (session.signal.aborted) return 'retry';
          if (message === undefined) {
            pass.pendingMissing += 1;
            const misses = (this.#misses.get(id) ?? 0) + 1;
            this.#misses.set(id, misses);
            if (misses >= MAX_PENDING_MISSES) {
              givenUp += 1;
              this.#misses.delete(id);
              cursor.pending.delete(id);
              cursor.reportedEdits.delete(id);
            }
          } else if (message.id?._serialized === id && chatOf(message) === chat) {
            this.#misses.delete(id);
            messages.push(message);
          } else {
            pass.failed += 1;
          }
        } catch {
          if (!session.signal.aborted) pass.failed += 1;
        }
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
      if (session.signal.aborted) return 'retry';
      this.#awaitingHistory.delete(chat);
      for (const { message } of items) {
        // Self-sent messages are not owner input and are never replayed.
        let final = Promise.resolve(true);
        if (!message.fromMe) {
          // An edited message is replayed with its current text. The event ID does not
          // depend on the text, so Core starts nothing for a message it already has.
          final = session.replay(message);
          const waits = final;
          waiting.add(waits);
          void waits.finally(() => waiting.delete(waits));
          pass.replayed += 1;
          const edited = editTime(message) !== undefined || !!message.latestEditMsgKey;
          // Keep the edit eligible for the report until it is stored.
          if (edited) final = Promise.all([final, reportWritten]).then(([confirmed, written]) => confirmed && written);
        }
        this.#track(tracked, chat, message, final);
        outcomes.push(final);
      }
      return 'read';
    };
    const added = this.#replayNew(session, new Set(chats), tracked);
    // A few fetches run at once to bound browser work. Each chat is released
    // as soon as its history is queued.
    const round = async (queue: string[], retry?: string[]) => {
      const worker = async () => {
        for (let chat = queue.shift(); chat !== undefined; chat = queue.shift()) {
          let result: 'read' | 'retry' | 'unread' = 'unread';
          try {
            if (waiting.size >= MAX_WAITING_REPLAYS) {
              await timed(() => Promise.race(waiting), session.signal, CHAT_DEADLINE_MS).catch(() => {});
            }
            if (!session.signal.aborted && waiting.size < MAX_WAITING_REPLAYS) result = await replayChat(chat);
          } finally {
            if (result === 'retry' && retry && !session.signal.aborted) retry.push(chat);
            else {
              if (result !== 'read' && !session.signal.aborted) unread += 1;
              session.release(chat);
            }
          }
        }
      };
      await Promise.all(Array.from({ length: Math.min(FETCH_CONCURRENCY, queue.length) }, worker));
    };
    // Retry only unread chats after the other reads in each round finish.
    let unread = 0;
    let queue = [...chats];
    for (const [attempt, wait] of [0, ...FETCH_RETRY_MS].entries()) {
      if (!queue.length) break;
      if (wait) await timers.setTimeout(wait, undefined, { signal: session.signal }).catch(() => {});
      const retry: string[] = [];
      await round(queue, attempt < FETCH_RETRY_MS.length ? retry : undefined);
      queue = retry;
    }
    pass.failed += unread;
    if (unread && !session.signal.aborted) this.options.log(`ALERT whatsapp_leaf recovery_history_unread chats=${unread}`);
    if (givenUp) this.options.log(`ALERT whatsapp_leaf recovery_pending_missing messages=${givenUp}`);
    if (pass.pendingMissing) {
      await writePrivateFile(this.options.stateDirectory, PENDING_MISSES_FILE, JSON.stringify(Object.fromEntries(this.#misses)))
        .catch(() => this.options.log('ALERT whatsapp_leaf recovery_state_write_failed'));
    }
    // Consecutive sessions can finish fetching together. Compare against the latest report before writing.
    const reporting = this.#reporting.then(() => this.#report(session.epoch, changes));
    this.#reporting = reporting;
    const { written, counts } = await reporting;
    resolveReport(written);
    for (const final of await Promise.all(outcomes)) if (final) pass.settled += 1;
    await added;
    await this.#persist();
    return { ...pass, changes: counts };
  }

  // A group bound since the last session has no cursor yet, and only Core knows the
  // binding. Its messages since then are offered like live ones: Core returns no route
  // for a group it does not have, and `bound` adds the cursor for one it has.
  async #replayNew(session: ReplaySession, known: Set<string>, tracked: Map<string, Tracked[]>) {
    const since = this.#newSince;
    if (since === undefined || !session.activeGroups) return;
    const deadline = Date.now() + CHAT_DEADLINE_MS;
    const limit = this.options.maxMessagesPerChat;
    const finals: Promise<unknown>[] = [];
    let groups: string[] = [];
    let unread = 0;
    try {
      groups = (await session.activeGroups(since)).filter(chat => !known.has(chat));
      session.hold(groups);
    } catch {
      unread = 1;
    }
    for (const chat of groups) {
      try {
        const messages = await timed(() => session.fetchRecent(chat, limit), session.signal, Math.max(1, deadline - Date.now()));
        const gap = messages.filter(message => (providerTime(message) ?? 0) >= since && chatOf(message) === chat && !message.fromMe);
        const sent = gap.map(message => {
          const final = session.replay(message);
          this.#track(tracked, chat, message, final);
          return final;
        });
        finals.push(Promise.all(sent).then(() => {
          if (messages.length === limit && messages.every(message => (providerTime(message) ?? since) >= since) && this.#chats.has(chat)) {
            this.options.log('ALERT whatsapp_leaf recovery_window_exceeded chats=1');
          }
        }));
      } catch {
        unread += 1;
      } finally {
        session.release(chat);
      }
    }
    await Promise.all(finals);
    if (session.signal.aborted) return;
    if (unread) this.options.log(`ALERT whatsapp_leaf recovery_new_groups_unread groups=${unread}`);
    else this.#newSince = undefined;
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
  #track(tracked: Map<string, Tracked[]>, chat: string, message: ProviderMessage, final: Promise<boolean>) {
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
        if (first.final !== true) break;
        if (first.time > cursor.after) {
          cursor.after = first.time;
          cursor.boundary = new Set([first.id]);
        } else if (first.time === cursor.after) {
          cursor.boundary.add(first.id);
        }
        cursor.pending.delete(first.id);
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
