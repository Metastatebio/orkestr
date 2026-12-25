import { lstat } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import whatsapp from 'whatsapp-web.js';
import type { LaunchOptions } from 'puppeteer';
import type { Chat, GroupChat, Message, MessageMedia, MessageSendOptions } from 'whatsapp-web.js';
import { browserActiveGroups, browserMarkRead, browserTyping } from './chat-page.mjs';
import type { ChatSignalProvider } from './chat-signals.mjs';
import { browserGroupCreate, browserPhoneNumberIds } from './group-page.mjs';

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

export interface ProviderGroupMember {
  id: string;
  admin: boolean;
}

/** A group as the provider reports it. `ownerId` is the creator as a phone-number WID when known. */
export interface ProviderGroup {
  id: string;
  name: string;
  creationMs: number | null;
  ownerId: string | null;
  members: ProviderGroupMember[];
}

export interface GroupProvider {
  /** Runs `browserGroupCreate` in the page and resolves its result. */
  createGroup(title: string, participants: readonly string[]): Promise<unknown>;
  /** Every group chat of the account. */
  listGroups(): Promise<ProviderGroup[]>;
  /** One group, or undefined when the chat is unknown or not a group. */
  getGroup(chatId: string): Promise<ProviderGroup | undefined>;
  promoteParticipants(chatId: string, participantIds: readonly string[]): Promise<void>;
  /** Resolves false when the account may not change the setting. */
  setMessagesAdminsOnly(chatId: string, adminsOnly: boolean): Promise<boolean>;
}

export interface Provider extends GroupProvider, ChatSignalProvider {
  on<K extends keyof ProviderEvents>(event: K, handler: (...args: ProviderEvents[K]) => void): void;
  ownId(): string | undefined;
  initialize(): Promise<void>;
  destroy(): Promise<void>;
  sendMessage(chat: string, content: string | MessageMedia, options: MessageSendOptions): Promise<ProviderMessage | undefined>;
  /** Returns up to `limit` of the chat's newest messages, oldest first. */
  fetchRecent(chat: string, limit: number): Promise<ProviderMessage[]>;
  fetchById?(messageId: string): Promise<ProviderMessage | undefined>;
  /** The groups with a message at `sinceMs` or later. */
  activeGroups?(sinceMs: number): Promise<string[]>;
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

/**
 * Chrome's command-line arguments for a process running as `uid`. Chrome refuses to start
 * as root with its own sandbox enabled ("Running as root without --no-sandbox is not
 * supported"). As root, the leaf therefore disables Chrome's sandbox and relies on the
 * service manager's sandbox. Any other user keeps Chrome's sandbox.
 */
export function chromeArgs(uid = process.getuid?.()): string[] {
  return uid === 0 ? ['--no-sandbox'] : [];
}

export function createProvider(profile: ExistingProfile, signal: AbortSignal): Provider {
  if (!isAbsolute(profile.directory) || !isAbsolute(profile.chromeExecutable) ||
      !/^[-_a-zA-Z0-9]+$(?![\s\S])/.test(profile.clientId)) {
    throw new Error('invalid_whatsapp_profile');
  }
  const launch = {
    executablePath: profile.chromeExecutable, headless: true, signal, args: chromeArgs(),
  } satisfies LaunchOptions;
  const client = new whatsapp.Client({
    authStrategy: new ExistingProfileAuth(profile, signal),
    puppeteer: launch,
    takeoverOnConflict: false,
    webVersionCache: { type: 'none' },
  });
  const groupChat = async (chatId: string) => {
    const chat = await client.getChatById(chatId);
    return chat?.isGroup ? chat as GroupChat : undefined;
  };
  const describe = async (chats: Chat[]): Promise<ProviderGroup[]> => {
    const groups = chats.filter((chat): chat is GroupChat => chat.isGroup);
    const owners = groups.map(group => group.owner?._serialized ?? null);
    // The library maps participants, but not the owner, from LIDs to phone-number WIDs.
    const lids = [...new Set(owners.filter((id): id is string => !!id?.endsWith('@lid')))];
    const mapped = new Map<string, string>();
    if (lids.length && client.pupPage) {
      const ids = await client.pupPage.evaluate(browserPhoneNumberIds, lids);
      lids.forEach((lid, index) => { if (typeof ids[index] === 'string') mapped.set(lid, ids[index]); });
    }
    return groups.map((group, index) => {
      const creationMs = group.createdAt.getTime();
      const owner = owners[index] ?? null;
      return {
        id: group.id._serialized, name: group.name,
        creationMs: Number.isSafeInteger(creationMs) && creationMs > 0 ? creationMs : null,
        ownerId: owner && (mapped.get(owner) ?? owner),
        members: group.participants.map(member => ({ id: member.id._serialized, admin: member.isAdmin || member.isSuperAdmin })),
      };
    });
  };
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
    fetchById: async messageId => (await client.getMessageById(messageId)) ?? undefined,
    activeGroups: async sinceMs => {
      if (!client.pupPage) throw new Error('whatsapp_page_unavailable');
      return client.pupPage.evaluate(browserActiveGroups, sinceMs);
    },
    currentAck: async messageId => (await client.getMessageById(messageId))?.ack,
    markRead: async (chatId, messageIds) => {
      if (!client.pupPage) throw new Error('whatsapp_page_unavailable');
      await client.pupPage.evaluate(browserMarkRead, { chatId, messageIds: [...messageIds] });
    },
    typing: async (chatId, active) => {
      if (!client.pupPage) throw new Error('whatsapp_page_unavailable');
      await client.pupPage.evaluate(browserTyping, { chatId, active });
    },
    offline: () => client.sendPresenceUnavailable(),
    createGroup: async (title, participants) => {
      if (!client.pupPage) return { ok: false, stage: 'prepared', code: 'whatsapp_group_page_unavailable', protocol: {} };
      return client.pupPage.evaluate(browserGroupCreate, { title, participantIds: [...participants] });
    },
    listGroups: async () => describe(await client.getChats()),
    getGroup: async chatId => {
      const chat = await groupChat(chatId);
      return chat && (await describe([chat]))[0];
    },
    promoteParticipants: async (chatId, participantIds) => {
      const chat = await groupChat(chatId);
      if (!chat) throw new Error('whatsapp_group_missing');
      await chat.promoteParticipants([...participantIds]);
    },
    setMessagesAdminsOnly: async (chatId, adminsOnly) => {
      const chat = await groupChat(chatId);
      if (!chat) throw new Error('whatsapp_group_missing');
      return chat.setMessagesAdminsOnly(adminsOnly);
    },
  };
}

export function createMessageMedia(mime: string, filename: string, bytes: Buffer) {
  return new whatsapp.MessageMedia(mime, bytes.toString('base64'), filename, bytes.length);
}
