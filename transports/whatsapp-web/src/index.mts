import { AckCorrelations } from './ack-correlations.mjs';
import { runChatSignals } from './chat-signals.mjs';
import { connectCore, type CoreIdentity } from './core-peer.mjs';
import { GroupJournal } from './group-journal.mjs';
import { createProvider, type ExistingProfile } from './provider.mjs';
import { WhatsAppTransport, type SessionObserver } from './transport.mjs';
import { record, sequence, wireId } from './wire.mjs';

export type { ReplaySession, SessionObserver } from './transport.mjs';

export interface WhatsAppWebOptions {
  core: CoreIdentity;
  profile: ExistingProfile;
  ackCorrelationDirectory: string;
  /** Owner-only directory for the `create_group` journal. Created with mode 0700 when missing. */
  groupJournalDirectory: string;
  accountId: string;
  ownId: string;
  timeoutMs: number;
  observer?: SessionObserver;
}

export async function openWhatsAppWeb(options: WhatsAppWebOptions) {
  if (!wireId(options.accountId) || !wireId(options.ownId) || !Number.isSafeInteger(options.timeoutMs) ||
      options.timeoutMs < 1 || options.timeoutMs > 2_147_483_647) throw new Error('invalid_whatsapp_options');
  const correlations = await AckCorrelations.open(options.ackCorrelationDirectory);
  const groupJournal = await GroupJournal.open(options.groupJournalDirectory);
  const core = await connectCore(options.core, options.timeoutMs);
  const browser = new AbortController();
  let transport: WhatsAppTransport | undefined;
  try {
    core.start(async command => {
      if (!transport) throw new Error('whatsapp_session_not_granted');
      if (command.kind === 'send') await transport.dispatch(command);
      else await transport.dispatchGroup(command);
    });
    const grant = await core.request('grant_session', { account_id: options.accountId });
    if (core.signal.aborted || grant.bytes.length || !record(grant.value) ||
        grant.value.account_id !== options.accountId || !sequence(grant.value.session_epoch)) {
      throw new Error('whatsapp_session_not_granted');
    }
    const epoch = grant.value.session_epoch;
    const provider = createProvider(options.profile, browser.signal);
    transport = new WhatsAppTransport(core, provider, {
      accountId: options.accountId, ownId: options.ownId, epoch,
    }, options.timeoutMs, () => browser.abort(), correlations, groupJournal, options.observer);
    const session = transport;
    void session.start().catch(() => core.close());
    void runChatSignals({
      core, provider, session: { account_id: options.accountId, session_epoch: epoch },
      signal: AbortSignal.any([session.signal, core.signal]),
      ready: () => session.state === 'ready',
      failed: operation => options.observer?.signalFailed?.(operation, epoch),
    }).catch(() => {});
    return {
      signal: session.signal,
      epoch,
      /** The last reported session state, such as `authentication_required` after the signal aborts. */
      get state() { return session.state; },
      async close() {
        core.close();
        await session.close();
      },
    };
  } catch (error) {
    core.close();
    await transport?.close();
    throw error;
  }
}
