import { lstat } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import whatsapp from 'whatsapp-web.js';
import type { LaunchOptions } from 'puppeteer';
import type { Message, MessageMedia, MessageSendOptions } from 'whatsapp-web.js';

export const { ACK_SERVER, ACK_PLAYED } = whatsapp.MessageAck;

export interface ProviderMessage extends Pick<Message,
  'id' | 'from' | 'to' | 'author' | 'fromMe' | 'body' | 'type' | 'ack' | 'hasMedia' | 'hasQuotedMsg' |
  'latestEditMsgKey' | 'latestEditSenderTimestampMs' | 'protocolMessageKey' | 'rawData' | 'downloadMedia' | 'timestamp'> {
  getQuotedMessage(): Promise<ProviderMessage | undefined>;
}

export interface ProviderEvents {
  ready: [];
  auth_failure: [];
  qr: [];
  code: [];
  disconnected: [reason: string];
  message_create: [message: ProviderMessage];
  message_edit: [message: ProviderMessage, text: string];
  message_revoke_everyone: [message: ProviderMessage, previous?: ProviderMessage];
  message_ack: [message: ProviderMessage, ack: number];
}

export interface Provider {
  on<K extends keyof ProviderEvents>(event: K, handler: (...args: ProviderEvents[K]) => void): void;
  ownId(): string | undefined;
  initialize(): Promise<void>;
  destroy(): Promise<void>;
  sendMessage(chat: string, content: string | MessageMedia, options: MessageSendOptions): Promise<ProviderMessage | undefined>;
  /** Returns up to `limit` of the chat's newest messages, oldest first. */
  fetchRecent(chat: string, limit: number): Promise<ProviderMessage[]>;
  fetchById?(messageId: string): Promise<ProviderMessage | undefined>;
  /** The provider's current ACK for a message ID, or undefined when the browser cannot find it. */
  currentAck(messageId: string): Promise<number | undefined>;
}

export interface ExistingProfile {
  directory: string;
  clientId: string;
  chromeExecutable: string;
}

class ExistingProfileAuth extends whatsapp.LocalAuth {
  constructor(profile: ExistingProfile, private readonly signal: AbortSignal) {
    super({ clientId: profile.clientId, dataPath: profile.directory });
    const initializeProfile = this.beforeBrowserInitialized.bind(this);
    this.beforeBrowserInitialized = async () => {
      this.signal.throwIfAborted();
      const directory = await lstat(join(profile.directory, `session-${profile.clientId}`)).catch(() => undefined);
      if (!directory?.isDirectory()) throw new Error('existing_whatsapp_profile_required');
      await initializeProfile();
    };
  }

  override afterBrowserInitialized = async () => {
    this.signal.throwIfAborted();
  };

  override onAuthenticationNeeded = async () => ({
    failed: true,
    restart: false,
    failureEventPayload: 'existing_whatsapp_authentication_required',
  });

  // LocalAuth normally deletes the profile after a provider logout.
  override logout = async () => {};
}

export function createProvider(profile: ExistingProfile, signal: AbortSignal): Provider {
  if (!isAbsolute(profile.directory) || !isAbsolute(profile.chromeExecutable) ||
      !/^[-_a-zA-Z0-9]+$(?![\s\S])/.test(profile.clientId)) {
    throw new Error('invalid_whatsapp_profile');
  }
  const launch = { executablePath: profile.chromeExecutable, headless: true, signal } satisfies LaunchOptions;
  const client = new whatsapp.Client({
    authStrategy: new ExistingProfileAuth(profile, signal),
    puppeteer: launch,
    takeoverOnConflict: false,
    webVersionCache: { type: 'none' },
  });
  return {
    on: (event, handler) => { client.on(event, handler); },
    ownId: () => client.info?.wid?._serialized,
    initialize: async () => {
      await client.initialize();
      const browser = client.pupBrowser;
      if (!browser?.connected) client.emit('disconnected', 'BROWSER_CLOSED');
      else browser.once('disconnected', () => client.emit('disconnected', 'BROWSER_CLOSED'));
    },
    destroy: () => client.destroy(),
    sendMessage: (chat, content, options) => client.sendMessage(chat, content, options),
    fetchRecent: async (chat, limit) => (await client.getChatById(chat)).fetchMessages({ limit }),
    fetchById: messageId => client.getMessageById(messageId),
    currentAck: async messageId => (await client.getMessageById(messageId))?.ack,
  };
}

export function createMessageMedia(mime: string, filename: string, bytes: Buffer) {
  return new whatsapp.MessageMedia(mime, bytes.toString('base64'), filename, bytes.length);
}
