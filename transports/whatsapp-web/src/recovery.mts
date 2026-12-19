import { randomUUID } from 'node:crypto';
import { lstat, open, readFile, rename, unlink } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import type { ProviderMessage } from './provider.mjs';
import { chatKind, type ReplaySession, type SessionObserver } from './transport.mjs';
import { record, wireId } from './wire.mjs';

export const RECOVERY_STATE_FORMAT = 'orkestr-whatsapp-recovery-v1';
export const CUT_CURSOR_FORMAT = 'orkestr-whatsapp-cut-cursor-v1';
export const RECOVERY_STATE_FILE = 'inbound-cursor.json';
const FETCH_CONCURRENCY = 4;
export const MAX_RECENT_IDS = 200;

// Messages at or before `after` are settled. Of the messages carrying exactly
// `after`, only those in `boundary` are settled.
type Cursor = { after: number; boundary: Set<string>; pending: Set<string> };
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
  windowExceeded: number;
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

function parseChats(value: unknown, state: boolean): Map<string, Cursor> | undefined {
  if (!record(value)) return;
  const allowed = new Set(['after_ms', 'boundary_ids', 'pending_ids', ...(!state ? ['recent_ids'] : [])]);
  const chats = new Map<string, Cursor>();
  for (const [chat, cursor] of Object.entries(value)) {
    if (!wireId(chat) || !chatKind(chat) || !record(cursor) ||
        !Object.keys(cursor).every(key => allowed.has(key))) return;
    const { after_ms: after, boundary_ids: boundary, pending_ids: pending = [], recent_ids: recent = [] } = cursor;
    if (typeof after !== 'number' || !Number.isSafeInteger(after) || after < 0 ||
        !Array.isArray(boundary) || !boundary.every(wireId) || !Array.isArray(pending) || !pending.every(wireId) ||
        !Array.isArray(recent) || recent.length > MAX_RECENT_IDS || !recent.every(wireId)) return;
    chats.set(chat, { after, boundary: new Set(boundary), pending: new Set(pending) });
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
  #writing: Promise<void> = Promise.resolve();
  #queued: Promise<void> | undefined;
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
    return new Map([...this.#chats].map(([chat, { after, boundary }]) => [chat, { after_ms: after, boundary_ids: [...boundary].sort() }]));
  }

  get generation() { return this.#generation; }

  /** Starts tracking a newly bound chat at this message. Resolves once the cursor is stored. */
  async bound(chatId: string, message: ProviderMessage) {
    const time = providerTime(message);
    if (this.#chats.has(chatId) || time === undefined) return;
    // Earlier history in a new chat is not synthesized.
    this.#chats.set(chatId, { after: time - 1, boundary: new Set(), pending: new Set() });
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
    this.#track(this.#tracked, chatId, message, final);
  }

  ready(session: ReplaySession) {
    // Live callbacks for tracked chats wait until each chat's history is queued.
    const chats = [...this.#chats.keys()];
    session.hold(chats);
    this.#tracked = new Map();
    const pass = this.#replay(session, chats, this.#tracked);
    this.lastPass = pass;
    pass.then(result => {
      this.options.log(`whatsapp_leaf recovery chats=${result.chats} replayed=${result.replayed} ` +
        `settled=${result.settled} failed=${result.failed} window_exceeded=${result.windowExceeded}`);
      if (result.windowExceeded) this.options.log(`ALERT whatsapp_leaf recovery_window_exceeded chats=${result.windowExceeded}`);
    }, () => this.options.log('ALERT whatsapp_leaf recovery_state_write_failed'));
  }

  /** Resolves after the latest pass and every queued state write. */
  async flush() {
    await this.lastPass?.catch(() => {});
    await this.#writing.catch(() => {});
  }

  async #replay(session: ReplaySession, chats: string[], tracked: Map<string, Tracked[]>): Promise<RecoveryPass> {
    const limit = this.options.maxMessagesPerChat;
    const pass: RecoveryPass = { chats: 0, replayed: 0, settled: 0, failed: 0, windowExceeded: 0 };
    const outcomes: Promise<boolean>[] = [];
    const replayChat = async (chat: string) => {
      const cursor = this.#chats.get(chat)!;
      let messages: ProviderMessage[];
      try {
        messages = await session.fetchRecent(chat, limit);
      } catch {
        if (!session.signal.aborted) pass.failed += 1;
        return;
      }
      pass.chats += 1;
      const windowSize = messages.length;
      const fetched = new Set(messages.map(message => message.id?._serialized));
      for (const id of cursor.pending) {
        if (fetched.has(id) || !session.fetchById || session.signal.aborted) continue;
        const message = await session.fetchById(id).catch(() => undefined);
        if (message?.id?._serialized === id && chatOf(message) === chat) messages.push(message);
        else if (!session.signal.aborted) pass.failed += 1;
      }
      const seen = new Set<string>();
      const items = messages
        .map((message, index) => ({ message, index, time: providerTime(message), id: message.id?._serialized }))
        .filter((item): item is typeof item & { time: number; id: string } => item.time !== undefined &&
          wireId(item.id) && chatOf(item.message) === chat && !seen.has(item.id) && !!seen.add(item.id))
        .sort((a, b) => a.time - b.time || a.index - b.index)
        .filter(({ time, id }) => fresh(cursor, time, id));
      // A full window that starts after the cursor may have missed older messages.
      if (windowSize >= limit && items.length && items.length === seen.size && items[0]!.time > cursor.after) {
        pass.windowExceeded += 1;
      }
      for (const { message } of items) {
        // Self-sent messages are not owner input and are never replayed.
        const final = message.fromMe ? Promise.resolve(true) : session.replay(message);
        if (!message.fromMe) pass.replayed += 1;
        this.#track(tracked, chat, message, final);
        outcomes.push(final);
      }
    };
    // A few fetches run at once to bound browser work. Each chat is released
    // as soon as its history is queued.
    const queue = [...chats];
    const worker = async () => {
      for (let chat = queue.shift(); chat !== undefined; chat = queue.shift()) {
        try {
          if (!session.signal.aborted) await replayChat(chat);
        } finally {
          session.release(chat);
        }
      }
    };
    await Promise.all(Array.from({ length: Math.min(FETCH_CONCURRENCY, queue.length) }, worker));
    for (const final of await Promise.all(outcomes)) if (final) pass.settled += 1;
    await this.#persist();
    return pass;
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
    if (!cursor) return;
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

  async #write() {
    const directory = this.options.stateDirectory;
    const chats = Object.fromEntries([...this.cursors()].sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
      .map(([chat, cursor]) => {
        const pending = this.#chats.get(chat)!.pending;
        return [chat, { ...cursor, ...(pending.size && { pending_ids: [...pending].sort() }) }];
      }));
    const body = JSON.stringify({ format: RECOVERY_STATE_FORMAT, account_id: this.options.accountId, generation: this.#generation, chats });
    const temporary = join(directory, `.${RECOVERY_STATE_FILE}.${randomUUID()}`);
    const file = await open(temporary, 'wx', 0o600);
    try {
      try {
        await file.writeFile(body);
        await file.sync();
      } finally {
        await file.close();
      }
      await rename(temporary, join(directory, RECOVERY_STATE_FILE));
    } catch (error) {
      await unlink(temporary).catch(() => {});
      throw error;
    }
    const handle = await open(directory, 'r');
    try {
      await handle.sync();
    } finally {
      await handle.close();
    }
  }
}
