import { AckCorrelations } from './ack-correlations.mjs';
import { connectCore, type CoreIdentity } from './core-peer.mjs';
import { createProvider, type ExistingProfile } from './provider.mjs';
import { WhatsAppTransport } from './transport.mjs';
import { record, sequence, wireId } from './wire.mjs';

export interface WhatsAppWebOptions {
  core: CoreIdentity;
  profile: ExistingProfile;
  ackCorrelationDirectory: string;
  accountId: string;
  ownId: string;
  timeoutMs: number;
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
    const provider = createProvider(options.profile, browser.signal);
    transport = new WhatsAppTransport(core, provider, {
      accountId: options.accountId, ownId: options.ownId, epoch: grant.value.session_epoch,
    }, options.timeoutMs, () => browser.abort(), correlations);
    const session = transport;
    void session.start().catch(() => core.close());
    return {
      signal: session.signal,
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
