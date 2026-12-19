import { AckCorrelations } from './ack-correlations.mjs';
import { connectCore, type CoreIdentity } from './core-peer.mjs';
import { createProvider, type ExistingProfile } from './provider.mjs';
import { WhatsAppTransport, type SessionObserver } from './transport.mjs';
import { record, sequence, wireId } from './wire.mjs';

export type { ReplaySession, SessionObserver } from './transport.mjs';

export interface WhatsAppWebOptions {
  core: CoreIdentity;
  profile: ExistingProfile;
  ackCorrelationDirectory: string;
  accountId: string;
  ownId: string;
  timeoutMs: number;
  observer?: SessionObserver;
}

export async function openWhatsAppWeb(options: WhatsAppWebOptions) {
  if (!wireId(options.accountId) || !wireId(options.ownId) || !Number.isSafeInteger(options.timeoutMs) ||
      options.timeoutMs < 1 || options.timeoutMs > 2_147_483_647) throw new Error('invalid_whatsapp_options');
  const correlations = await AckCorrelations.open(options.ackCorrelationDirectory);
  const core = await connectCore(options.core, options.timeoutMs);
  const browser = new AbortController();
  let transport: WhatsAppTransport | undefined;
  try {
    core.start(async send => {
      if (!transport) throw new Error('whatsapp_session_not_granted');
      await transport.dispatch(send);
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
    }, options.timeoutMs, () => browser.abort(), correlations, options.observer);
    const session = transport;
    void session.start().catch(() => core.close());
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
