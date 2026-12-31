import { setTimeout as delay } from 'node:timers/promises';
import type { SessionState } from '../../../checks/tests/contracts/whatsapp/v1/bindings.mjs';

/** One open Core grant and browser session, as returned by `openWhatsAppWeb`. */
export interface SupervisedSession {
  readonly signal: AbortSignal;
  readonly epoch: string;
  readonly state: SessionState | undefined;
  close(): Promise<void>;
}

export interface SupervisorOptions {
  open(): Promise<SupervisedSession>;
  /** Aborts on SIGTERM or SIGINT. */
  signal: AbortSignal;
  log(line: string): void;
  backoffMs?: readonly number[];
  healthyMs?: number;
  coreStartMs?: number;
  closeTimeoutMs: number;
}

export const BACKOFF_MS: readonly number[] = [1_000, 2_000, 5_000, 10_000, 30_000];
const HEALTHY_MS = 5 * 60_000;
/**
 * The leaf starts together with Core, which listens about 20 s later. Until then an open fails
 * at Core's local socket, before any browser or WhatsApp contact, so quick retries cost nothing.
 * For this long after the first such failure the delay stays within the ladder's first two steps.
 */
const CORE_START_MS = 10 * 60_000;
const CORE_AWAY = 'core_peer_not_authenticated';

/** A stable snake_case code for logs. Other error text can carry paths or provider detail. */
export function failureCode(error: unknown) {
  if (error instanceof Error && /^[a-z][a-z0-9_]{0,63}$(?![\s\S])/.test(error.message)) return error.message;
  const code = (error as { code?: unknown } | null)?.code;
  return typeof code === 'string' && /^E[A-Z]{1,31}$(?![\s\S])/.test(code) ? code : 'unexpected_error';
}

export const FAILURE_DETAIL_LIMIT = 1000;

/**
 * An unexpected error's name and message as one quoted log value of at most
 * `FAILURE_DETAIL_LIMIT` characters before quoting. WhatsApp IDs and runs of seven or
 * more digits are replaced, so phone numbers stay out of the log. Stack traces are left out.
 */
export function failureDetail(error: unknown) {
  const text = error instanceof Error ? `${error.name}: ${error.message}` : String(error);
  const line = text
    .replace(/[^\s"'@]*@(?:c\.us|g\.us|lid|s\.whatsapp\.net|broadcast|newsletter)\b/g, '<wid>')
    .replace(/\d{7,}/g, '<digits>')
    .replace(/[\s\p{Cc}\u2028\u2029]+/gu, ' ')
    .trim();
  return JSON.stringify(line.length > FAILURE_DETAIL_LIMIT ? `${line.slice(0, FAILURE_DETAIL_LIMIT)}...` : line);
}

function ended(...signals: AbortSignal[]) {
  const any = AbortSignal.any(signals);
  return any.aborted ? Promise.resolve() : new Promise<void>(resolve => {
    any.addEventListener('abort', () => resolve(), { once: true });
  });
}

async function closeWithin(session: SupervisedSession, timeoutMs: number) {
  let timer: NodeJS.Timeout | undefined;
  try {
    await Promise.race([
      session.close(),
      new Promise((_, reject) => { timer = setTimeout(() => reject(new Error('session_close_timeout')), timeoutMs); }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

/**
 * Keeps at most one session open. Each session is closed, including browser
 * cleanup, before the next open asks Core for a new epoch. Resolves
 * `authentication_required` when the provider needs pairing and `stopped`
 * after the shutdown signal. Rejects when a session does not close in time,
 * so the service manager can stop the remaining processes.
 */
export async function supervise(options: SupervisorOptions): Promise<'stopped' | 'authentication_required'> {
  const ladder = options.backoffMs ?? BACKOFF_MS;
  const healthyMs = options.healthyMs ?? HEALTHY_MS;
  const coreStartMs = options.coreStartMs ?? CORE_START_MS;
  let step = 0;
  let coreAway: { since: number; tries: number } | undefined;
  while (!options.signal.aborted) {
    let reason = 'open_failed';
    let session: SupervisedSession | undefined;
    try {
      session = await options.open();
    } catch (error) {
      reason = failureCode(error);
    }
    if (session) {
      const opened = Date.now();
      await ended(session.signal, options.signal);
      const state = session.state;
      await closeWithin(session, options.closeTimeoutMs);
      if (state === 'authentication_required') return state;
      if (Date.now() - opened >= healthyMs) step = 0;
      reason = state === 'disconnected' ? 'provider_disconnected' : 'core_closed';
    }
    if (options.signal.aborted) break;
    if (reason === CORE_AWAY) coreAway ??= { since: Date.now(), tries: 0 };
    else coreAway = undefined;
    const starting = coreAway !== undefined && Date.now() - coreAway.since < coreStartMs;
    const position = starting ? Math.min(coreAway!.tries++, 1) : step++;
    const delayMs = ladder[Math.min(position, ladder.length - 1)] ?? 30_000;
    options.log(`whatsapp_leaf state=reconnecting delay_ms=${delayMs} reason=${reason}`);
    await delay(delayMs, undefined, { signal: options.signal }).catch(() => {});
  }
  return 'stopped';
}
