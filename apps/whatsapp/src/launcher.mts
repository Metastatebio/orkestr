import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { LEAF_CONFIG_ENV, LeafConfigError, loadLeafConfig } from './config.mjs';
import { GROUP_JOURNAL_DIRECTORY, GroupJournal } from './group-journal.mjs';
import { openWhatsAppWeb, type SessionObserver } from './index.mjs';
import { InboundRecovery, reference } from './recovery.mjs';
import { failureCode, failureDetail, supervise } from './supervisor.mjs';

export const EXIT_OK = 0;
/** EX_TEMPFAIL: the service manager restarts the leaf. */
export const EXIT_TEMPFAIL = 75;
/** EX_CONFIG: invalid configuration or pairing needed. The unit's RestartPreventExitStatus stops restarts. */
export const EXIT_CONFIG = 78;

export interface LeafRun {
  env: Readonly<Record<string, string | undefined>>;
  /** Aborts on SIGTERM or SIGINT. */
  signal: AbortSignal;
  /** Receives single log lines without message bodies, chat or phone identifiers, or key material. */
  log(line: string): void;
  backoffMs?: readonly number[];
}

/** Runs the leaf until shutdown or a permanent failure and returns the process exit code. */
export async function runLeaf({ env, signal, log, backoffMs }: LeafRun): Promise<number> {
  let config;
  let recovery;
  try {
    config = await loadLeafConfig(env[LEAF_CONFIG_ENV]);
    recovery = await InboundRecovery.open({ ...config.recovery, accountId: config.accountId, log });
    await GroupJournal.open(join(config.recovery.stateDirectory, GROUP_JOURNAL_DIRECTORY));
  } catch (error) {
    const detail = error instanceof LeafConfigError
      ? `field=${error.field} reason=${error.reason}` : `reason=${failureCode(error)}`;
    log(`ALERT whatsapp_leaf config_invalid ${detail}`);
    return EXIT_CONFIG;
  }
  const inbound = recovery;
  const observer: SessionObserver = {
    state: (state, epoch) => {
      if (state !== 'authentication_required') log(`whatsapp_leaf state=${state} epoch=${epoch}`);
    },
    ready: session => inbound.ready(session),
    bound: (chatId, message) => inbound.bound(chatId, message),
    inbound: (chatId, message, final) => inbound.inbound(chatId, message, final),
    senderUnmatched: (problem, bindingId, senderId) => inbound.senderUnmatched(problem, bindingId, senderId),
    providerFailed: (code, error, epoch) => {
      log(`ALERT whatsapp_leaf provider_failed epoch=${epoch} code=${code} detail=${failureDetail(error)}`);
    },
    messageDropped: (type, chatId) => log(`whatsapp_leaf message_dropped type=${type} chat=${reference(String(chatId))}`),
    sendUnclear: (reason, epoch) => log(`whatsapp_leaf send_unclear epoch=${epoch} reason=${reason}`),
    signalFailed: (operation, epoch) => log(`whatsapp_leaf chat_signal_failed epoch=${epoch} operation=${operation}`),
  };
  const { recovery: _, ...session } = config;
  // Stored cursors must reach disk before the process exits.
  const flush = () => Promise.race([inbound.flush(), delay(config.timeoutMs, undefined, { ref: false })]);
  try {
    const outcome = await supervise({
      open: () => openWhatsAppWeb({
        ...session, observer, groupJournalDirectory: join(config.recovery.stateDirectory, GROUP_JOURNAL_DIRECTORY),
      }),
      signal, log, ...(backoffMs && { backoffMs }),
      // The session waits up to one deadline for an in-flight send, then closes the browser.
      closeTimeoutMs: 2 * config.timeoutMs + 10_000,
    });
    await flush();
    if (outcome === 'authentication_required') {
      log('ALERT whatsapp_leaf authentication_required');
      return EXIT_CONFIG;
    }
    log('whatsapp_leaf state=stopped');
    return EXIT_OK;
  } catch (error) {
    await flush();
    log(`ALERT whatsapp_leaf exit reason=${failureCode(error)}`);
    return EXIT_TEMPFAIL;
  }
}
