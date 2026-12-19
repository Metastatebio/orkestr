import { randomUUID } from 'node:crypto';
import { lstat, open, readFile, rename, unlink } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import type { ProviderMessage } from './provider.mjs';
import { chatKind, type ReplaySession, type SessionObserver } from './transport.mjs';
import { record, wireId } from './wire.mjs';

export const RECOVERY_STATE_FORMAT = 'orkestr-whatsapp-recovery-v1';
export const CUT_CURSOR_FORMAT = 'orkestr-whatsapp-cut-cursor-v1';
export const RECOVERY_STATE_FILE = 'inbound-cursor.json';

// Messages at or before `after` are settled. Of the messages carrying exactly
// `after`, only those in `boundary` are settled.
type Cursor = { after: number; boundary: Set<string> };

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

function parseChats(value: unknown): Map<string, Cursor> | undefined {
  if (!record(value)) return;
  const chats = new Map<string, Cursor>();
  for (const [chat, cursor] of Object.entries(value)) {
    if (!wireId(chat) || !chatKind(chat) || !record(cursor) || Object.keys(cursor).length !== 2) return;
    const { after_ms: after, boundary_ids: boundary } = cursor;
    if (typeof after !== 'number' || !Number.isSafeInteger(after) || after < 0 ||
        !Array.isArray(boundary) || !boundary.every(wireId)) return;
    chats.set(chat, { after, boundary: new Set(boundary) });
  }
  return chats;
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
 * ready session. A cursor advances only over messages whose Core result is
 * final, in provider timestamp order, so an unfinished observation is replayed
 * on the next ready session under the same event ID.
 */
export class InboundRecovery implements SessionObserver {
  readonly #chats: Map<string, Cursor>;
  #writing: Promise<void> = Promise.resolve();
  #queued: Promise<void> | undefined;
  /** The latest replay pass, for diagnostics and tests. */
  lastPass: Promise<RecoveryPass> | undefined;

  private constructor(private readonly options: RecoveryOptions, chats: Map<string, Cursor>) {
    this.#chats = chats;
  }

  static async open(options: RecoveryOptions) {
    const directory = options.stateDirectory;
    if (!isAbsolute(directory) || !Number.isSafeInteger(options.maxMessagesPerChat) || options.maxMessagesPerChat < 1) {
      throw new Error('invalid_recovery_options');
    }
    const info = await lstat(directory);
    if (!info.isDirectory() || (info.mode & 0o077) !== 0) throw new Error('invalid_recovery_state_directory');
    const state = await readJson(join(directory, RECOVERY_STATE_FILE));
    if (state !== undefined) {
      const chats = record(state) && Object.keys(state).length === 3 && state.format === RECOVERY_STATE_FORMAT &&
        state.account_id === options.accountId ? parseChats(state.chats) : undefined;
      if (!chats) throw new Error('invalid_recovery_state');
      return new InboundRecovery(options, chats);
    }
    let chats = new Map<string, Cursor>();
    if (options.cutCursor !== null) {
      const cut = await readJson(options.cutCursor);
      if (cut === undefined) throw new Error('cut_cursor_missing');
      const parsed = record(cut) && Object.keys(cut).length === 2 && cut.format === CUT_CURSOR_FORMAT
        ? parseChats(cut.chats) : undefined;
      if (!parsed) throw new Error('invalid_cut_cursor');
      chats = parsed;
    }
    const recovery = new InboundRecovery(options, chats);
    await recovery.#persist();
    return recovery;
  }

  /** A copy of the persisted cursors. */
  cursors() {
    return new Map([...this.#chats].map(([chat, { after, boundary }]) => [chat, { after_ms: after, boundary_ids: [...boundary].sort() }]));
  }

  /** Starts tracking a newly bound chat at this message. Resolves once the cursor is stored. */
  async bound(chatId: string, message: ProviderMessage) {
    const time = providerTime(message);
    if (this.#chats.has(chatId) || time === undefined) return;
    // Earlier history in a new chat is not synthesized.
    this.#chats.set(chatId, { after: time - 1, boundary: new Set() });
    await this.#persist().catch(() => this.options.log('ALERT whatsapp_leaf recovery_state_write_failed'));
  }

  ready(session: ReplaySession) {
    const pass = this.#replay(session);
    this.lastPass = pass;
    pass.then(result => {
      this.options.log(`whatsapp_leaf recovery chats=${result.chats} replayed=${result.replayed} ` +
        `settled=${result.settled} failed=${result.failed} window_exceeded=${result.windowExceeded}`);
      if (result.windowExceeded) this.options.log(`ALERT whatsapp_leaf recovery_window_exceeded chats=${result.windowExceeded}`);
    }, () => this.options.log('ALERT whatsapp_leaf recovery_state_write_failed'));
  }

  async #replay(session: ReplaySession): Promise<RecoveryPass> {
    const limit = this.options.maxMessagesPerChat;
    const pass: RecoveryPass = { chats: 0, replayed: 0, settled: 0, failed: 0, windowExceeded: 0 };
    const outcomes: Promise<void>[] = [];
    // Fetch one chat at a time to keep browser work bounded. Core requests overlap.
    for (const [chat, { after, boundary }] of [...this.#chats]) {
      if (session.signal.aborted) break;
      let messages: ProviderMessage[];
      try {
        messages = await session.fetchRecent(chat, limit);
      } catch {
        if (!session.signal.aborted) pass.failed += 1;
        continue;
      }
      pass.chats += 1;
      const seen = new Set<string>();
      const fresh = messages
        .map((message, index) => ({ message, index, time: providerTime(message), id: message.id?._serialized }))
        .filter((item): item is typeof item & { time: number; id: string } => item.time !== undefined &&
          wireId(item.id) && chatOf(item.message) === chat && !seen.has(item.id) && !!seen.add(item.id))
        .sort((a, b) => a.time - b.time || a.index - b.index)
        .filter(({ time, id }) => time > after || (time === after && !boundary.has(id)));
      // A full window that starts after the cursor may have missed older messages.
      if (messages.length >= limit && fresh.length && fresh.length === seen.size && fresh[0]!.time > after) {
        pass.windowExceeded += 1;
      }
      // Self-sent messages are not owner input and are never replayed.
      const results = fresh.map(({ message }) => {
        if (message.fromMe) return Promise.resolve(true);
        pass.replayed += 1;
        return session.replay(message);
      });
      outcomes.push(Promise.all(results).then(settled => {
        const next: Cursor = { after, boundary: new Set(boundary) };
        for (const [index, item] of fresh.entries()) {
          if (!settled[index]) break;
          pass.settled += 1;
          if (item.time > next.after) {
            next.after = item.time;
            next.boundary = new Set([item.id]);
          } else {
            next.boundary.add(item.id);
          }
        }
        this.#advance(chat, next);
      }));
    }
    await Promise.all(outcomes);
    await this.#persist();
    return pass;
  }

  // Cursors only move forward, so an older pass cannot undo a newer one.
  #advance(chat: string, next: Cursor) {
    const current = this.#chats.get(chat);
    if (!current || next.after > current.after) this.#chats.set(chat, next);
    else if (next.after === current.after) for (const id of next.boundary) current.boundary.add(id);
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
    const chats = Object.fromEntries([...this.cursors()].sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
    const body = JSON.stringify({ format: RECOVERY_STATE_FORMAT, account_id: this.options.accountId, chats });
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
