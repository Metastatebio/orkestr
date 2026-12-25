import { setTimeout as delay } from 'node:timers/promises';
import type { CorePort } from './core-peer.mjs';
import { record, timed, wireId } from './wire.mjs';

export interface ChatSignalProvider {
  /** Sends the read receipt for exactly these messages. */
  markRead(chatId: string, messageIds: readonly string[]): Promise<void>;
  typing(chatId: string, active: boolean): Promise<void>;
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
const MAX_REMEMBERED = 10_000;

type Operation = 'mark_read' | 'typing' | 'poll';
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
 * the session ends. Best effort: page calls run one at a time, a failure is
 * reported and never reaches the session, a message or an answer.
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
  /** Attempts per message; settled ones stay at the limit. */
  const read = new Map<string, number>();
  const typing = new Map<string, number>();
  const reported = new Set<Operation>();
  const report = (operation: Operation) => {
    if (!reported.has(operation)) failed(operation);
    reported.add(operation);
  };
  let failures = 0;
  const call = async (operation: 'mark_read' | 'typing', run: () => Promise<void>) => {
    let done = true;
    try {
      await timed(run, signal, times.callTimeoutMs);
      failures = 0;
      reported.delete(operation);
    } catch {
      if (signal.aborted) return false;
      done = false;
      failures += 1;
      report(operation);
    }
    await delay(times.spacingMs, undefined, { signal });
    return done;
  };
  try {
    for (;;) {
      await delay(times.pollMs, undefined, { signal });
      if (!ready()) continue;
      let chats: Signal[];
      try {
        const { value, bytes } = await core.request('chat_signals', session);
        if (bytes.length) throw new Error('invalid_core_chat_signals');
        chats = signals(value);
        reported.delete('poll');
      } catch {
        if (signal.aborted) return;
        // WhatsApp clears a running "typing…" itself.
        typing.clear();
        report('poll');
        await delay(times.pauseMs, undefined, { signal });
        continue;
      }
      const working = new Set(chats.filter(chat => chat.working).map(chat => chat.chat));
      for (const chat of [...typing.keys()].filter(chat => !working.has(chat))) {
        typing.delete(chat);
        await call('typing', () => provider.typing(chat, false));
      }
      for (const { chat, accepted } of chats) {
        const fresh = accepted.filter(id => (read.get(id) ?? 0) < READ_ATTEMPTS);
        if (fresh.length) {
          const done = await call('mark_read', () => provider.markRead(chat, fresh));
          for (const id of fresh) read.set(id, done ? READ_ATTEMPTS : (read.get(id) ?? 0) + 1);
        }
        if (working.has(chat) && Date.now() - (typing.get(chat) ?? 0) >= times.typingMs) {
          typing.set(chat, Date.now());
          await call('typing', () => provider.typing(chat, true));
        }
        if (failures >= FAILURES_BEFORE_PAUSE) break;
      }
      for (const id of read.keys()) if (read.size > MAX_REMEMBERED) read.delete(id); else break;
      if (failures >= FAILURES_BEFORE_PAUSE) {
        failures = 0;
        await delay(times.pauseMs, undefined, { signal });
      }
    }
  } catch (error) {
    // Only an ended session stops the loop.
    if (!signal.aborted) throw error;
  }
}
