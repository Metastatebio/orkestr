import { setTimeout as delay } from 'node:timers/promises';
import type { CorePort } from './core-peer.mjs';
import { record, timed, wireId } from './wire.mjs';

export interface ChatSignalProvider {
  /** Sends the read receipt for exactly these messages. */
  markRead(chatId: string, messageIds: readonly string[]): Promise<void>;
  typing(chatId: string, active: boolean): Promise<void>;
  /** Takes back the online status that "typing…" needs. */
  offline(): Promise<void>;
}

export interface ChatSignalTimes {
  pollMs: number;
  /** WhatsApp clears "typing…" by itself after some seconds. */
  typingMs: number;
  /** Pause between two page calls, over all chats. */
  spacingMs: number;
  callTimeoutMs: number;
  /** Pause after Core refuses the request (an older Core) or the page fails repeatedly. */
  pauseMs: number;
}

const TIMES: ChatSignalTimes = { pollMs: 2_000, typingMs: 8_000, spacingMs: 300, callTimeoutMs: 4_000, pauseMs: 60_000 };
const FAILURES_BEFORE_PAUSE = 3;
/** A message whose receipt keeps failing is left alone. */
const READ_ATTEMPTS = 3;

type PageOperation = 'mark_read' | 'typing';
type Operation = PageOperation | 'poll';
type Signal = { chat: string; accepted: string[]; working: boolean };

function signals(value: unknown): Signal[] {
  if (!record(value) || !Array.isArray(value.chats)) throw new Error('invalid_core_chat_signals');
  return value.chats.map((chat: unknown) => {
    if (!record(chat) || !wireId(chat.chat_id) || !Array.isArray(chat.accepted) ||
        !chat.accepted.every(wireId) || typeof chat.working !== 'boolean') throw new Error('invalid_core_chat_signals');
    return { chat: chat.chat_id, accepted: chat.accepted, working: chat.working };
  });
}

/**
 * Blue ticks and "typing…". Core lists the messages it accepted and the chats
 * where one of them waits for its answer; this shows both in WhatsApp until
 * the session ends. Every step is chosen from Core's latest list, and what
 * ended goes first. Best effort: a failure is reported and never reaches the
 * session, a message or an answer.
 */
export async function runChatSignals(options: {
  core: CorePort;
  provider: ChatSignalProvider;
  session: { account_id: string; session_epoch: string };
  signal: AbortSignal;
  /** False until the browser session is ready. */
  ready(): boolean;
  /** Called once until the operation works again. */
  failed(operation: Operation): void;
  times?: Partial<ChatSignalTimes>;
}): Promise<void> {
  const { core, provider, session, signal, ready, failed } = options;
  const times = { ...TIMES, ...options.times };
  let chats: Signal[] = [];
  /** Attempts per listed message; settled ones stay at the limit. */
  const read = new Map<string, number>();
  /** When "typing…" was last sent, per chat that shows it. */
  const shown = new Map<string, number>();
  let online = false;
  /** The two signals take turns, so neither waits for all of the other. */
  let readFirst = true;
  // The page cannot cancel a call: one that timed out stays open until it
  // returns, and its operation waits for it.
  const lanes = {
    mark_read: { open: false, failures: 0, resumeAt: 0 },
    typing: { open: false, failures: 0, resumeAt: 0 },
  };
  const reported = new Set<Operation>();
  const report = (operation: Operation) => {
    if (signal.aborted) return;
    if (!reported.has(operation)) failed(operation);
    reported.add(operation);
  };
  const free = (operation: PageOperation) => !lanes[operation].open && Date.now() >= lanes[operation].resumeAt;
  const call = async (operation: PageOperation, run: () => Promise<void>, settled: (done: boolean) => void) => {
    const lane = lanes[operation];
    lane.open = true;
    const finished = Promise.resolve().then(run).then(() => true, () => false).then(done => {
      lane.open = false;
      settled(done);
      if (done) {
        lane.failures = 0;
        reported.delete(operation);
        return;
      }
      report(operation);
      lane.failures += 1;
      if (lane.failures < FAILURES_BEFORE_PAUSE) return;
      lane.failures = 0;
      lane.resumeAt = Date.now() + times.pauseMs;
    });
    await timed(() => finished, signal, times.callTimeoutMs).catch(() => report(operation));
  };

  const markRead = () => {
    if (!free('mark_read')) return undefined;
    for (const { chat, accepted } of chats) {
      const fresh = accepted.filter(id => (read.get(id) ?? 0) < READ_ATTEMPTS);
      if (!fresh.length) continue;
      readFirst = false;
      return call('mark_read', () => provider.markRead(chat, fresh), done => {
        for (const id of fresh) read.set(id, done ? READ_ATTEMPTS : (read.get(id) ?? 0) + 1);
      });
    }
    return undefined;
  };
  const endTyping = () => {
    if (!free('typing')) return undefined;
    const working = new Set(chats.filter(chat => chat.working).map(chat => chat.chat));
    const ended = [...shown.keys()].find(chat => !working.has(chat));
    // WhatsApp clears it by itself if this fails.
    if (ended) return call('typing', () => provider.typing(ended, false), () => { shown.delete(ended); });
    if (!online || working.size) return undefined;
    return call('typing', () => provider.offline(), done => { online = !done; });
  };
  const showTyping = () => {
    if (!free('typing')) return undefined;
    const [due] = chats.filter(chat => chat.working && Date.now() - (shown.get(chat.chat) ?? 0) >= times.typingMs)
      .sort((a, b) => (shown.get(a.chat) ?? 0) - (shown.get(b.chat) ?? 0));
    if (!due) return undefined;
    shown.set(due.chat, Date.now());
    online = true;
    readFirst = true;
    return call('typing', () => provider.typing(due.chat, true), () => {});
  };

  const poll = async () => {
    for (;;) {
      await delay(times.pollMs, undefined, { signal });
      if (!ready()) continue;
      try {
        const { value, bytes } = await core.request('chat_signals', session);
        if (bytes.length) throw new Error('invalid_core_chat_signals');
        chats = signals(value);
        reported.delete('poll');
        const listed = new Set(chats.flatMap(chat => chat.accepted));
        for (const id of read.keys()) if (!listed.has(id)) read.delete(id);
      } catch {
        chats = [];
        report('poll');
        await delay(times.pauseMs, undefined, { signal });
      }
    }
  };
  const show = async () => {
    for (;;) {
      await delay(times.spacingMs, undefined, { signal });
      if (!ready()) continue;
      await (endTyping() ?? (readFirst ? markRead() ?? showTyping() : showTyping() ?? markRead()));
    }
  };
  try {
    await Promise.all([poll(), show()]);
  } catch (error) {
    // Only an ended session stops the loop.
    if (!signal.aborted) throw error;
  }
}
