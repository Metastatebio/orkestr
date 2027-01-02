import { lstat } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import whatsapp from 'whatsapp-web.js';
import type { LaunchOptions } from 'puppeteer';
import type { Chat, GroupChat, Message, MessageMedia, MessageSendOptions } from 'whatsapp-web.js';
import { browserMarkRead, browserTyping } from './chat-page.mjs';
import type { ChatSignalProvider } from './chat-signals.mjs';
import { browserGroupCreate, browserImageDraws, browserLogout, browserPhoneNumberIds } from './group-page.mjs';

export const { ACK_SERVER, ACK_PLAYED } = whatsapp.MessageAck;

export interface ProviderMessage extends Pick<Message,
  'id' | 'from' | 'to' | 'author' | 'fromMe' | 'body' | 'type' | 'ack' | 'hasMedia' | 'hasQuotedMsg' |
  'latestEditMsgKey' | 'latestEditSenderTimestampMs' | 'protocolMessageKey' | 'rawData' | 'downloadMedia' | 'timestamp'> {
  getQuotedMessage(): Promise<ProviderMessage | undefined>;
}

export interface ProviderEvents {
  ready: [];
  authenticated: [];
  auth_failure: [];
  qr: [text: string];
  code: [];
  disconnected: [reason: string];
  message_create: [message: ProviderMessage];
  message_edit: [message: ProviderMessage, text: string];
  message_revoke_everyone: [message: ProviderMessage, previous?: ProviderMessage];
  message_ack: [message: ProviderMessage, ack: number];
  message_ciphertext: [message: ProviderMessage];
  message_ciphertext_failed: [message: ProviderMessage];
  vote_update: [vote: { parentMessage: ProviderMessage }];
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
  /** Resolves false when WhatsApp refuses the name. */
  setGroupSubject(chatId: string, title: string): Promise<boolean>;
  /** Resolves false when the page cannot draw the image or WhatsApp refuses it. The page turns the base64 image into a JPEG. */
  setGroupPicture(chatId: string, mime: string, data: string): Promise<boolean>;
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
  /** The phone number's `@c.us` ID behind a private `@lid` ID, or undefined when WhatsApp gives none. */
  phoneNumberId(id: string): Promise<string | undefined>;
  /** The provider's current ACK for a message ID, or undefined when the browser cannot find it. */
  currentAck(messageId: string): Promise<number | undefined>;
}

export interface ExistingProfile {
  directory: string;
  clientId: string;
  chromeExecutable: string;
}

class ExistingProfileAuth extends whatsapp.LocalAuth {
  constructor(profile: ExistingProfile, private readonly signal: AbortSignal, private readonly pairing: boolean) {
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
    failed: !this.pairing,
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

function createClient(profile: ExistingProfile, signal: AbortSignal, pairing: boolean) {
  if (!isAbsolute(profile.directory) || !isAbsolute(profile.chromeExecutable) ||
      !/^[-_a-zA-Z0-9]+$(?![\s\S])/.test(profile.clientId)) {
    throw new Error('invalid_whatsapp_profile');
  }
  const launch = {
    executablePath: profile.chromeExecutable, headless: true, signal, args: chromeArgs(),
    // Any local user could control the account through a debugging port.
    pipe: true,
  } satisfies LaunchOptions;
  return new whatsapp.Client({
    authStrategy: new ExistingProfileAuth(profile, signal, pairing),
    puppeteer: launch,
    takeoverOnConflict: false,
    webVersionCache: { type: 'none' },
    // A signed-out profile loads the whole page first.
    ...(pairing && { authTimeoutMs: 120_000 }),
  });
}

/** The phone number's ID without a device suffix, or undefined for any other kind of ID. */
export function phoneWid(id: string | undefined): string | undefined {
  const match = /^([0-9]{1,32})(?::[0-9]{1,5})?@(?:c\.us|s\.whatsapp\.net)$(?![\s\S])/.exec(id ?? '');
  return match ? `${match[1]}@c.us` : undefined;
}

/** Starts the browser. A browser that closes by itself is reported as `BROWSER_CLOSED`. */
async function initialize(client: InstanceType<typeof whatsapp.Client>) {
  await client.initialize();
  const browser = client.pupBrowser;
  if (!browser?.connected) client.emit('disconnected', 'BROWSER_CLOSED');
  else browser.once('disconnected', () => client.emit('disconnected', 'BROWSER_CLOSED'));
}

/** What linking an account needs. The profile must exist, but it may be signed out. */
export interface PairingProvider extends Pick<Provider, 'on' | 'initialize' | 'destroy'> {
  /** The linked phone number's `@c.us` ID, or undefined while WhatsApp names only another kind of ID. */
  phoneId(): Promise<string | undefined>;
  requestPairingCode(phoneNumber: string): Promise<string>;
  /** Asks WhatsApp to end this link. `disconnected` with `LOGOUT` confirms it. Keeps the profile. */
  logout(): Promise<void>;
}

export function createPairingProvider(profile: ExistingProfile, signal: AbortSignal): PairingProvider {
  const client = createClient(profile, signal, true);
  return {
    on: (event, handler) => { client.on(event, handler); },
    phoneId: async () => {
      const id = client.info?.wid?._serialized;
      if (!id?.endsWith('@lid')) return phoneWid(id);
      const [mapped] = await client.pupPage!.evaluate(browserPhoneNumberIds, [id]);
      return phoneWid(mapped);
    },
    initialize: () => initialize(client),
    destroy: () => client.destroy(),
    requestPairingCode: phoneNumber => client.requestPairingCode(phoneNumber),
    logout: () => client.pupPage!.evaluate(browserLogout),
  };
}

export function createProvider(profile: ExistingProfile, signal: AbortSignal): Provider {
  const client = createClient(profile, signal, false);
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
    initialize: () => initialize(client),
    destroy: () => client.destroy(),
    sendMessage: (chat, content, options) => client.sendMessage(chat, content, options),
    fetchRecent: async (chat, limit) => (await client.getChatById(chat)).fetchMessages({ limit }),
    fetchById: messageId => client.getMessageById(messageId),
    phoneNumberId: async id => {
      if (!client.pupPage) throw new Error('whatsapp_page_unavailable');
      const [stored] = await client.pupPage.evaluate(browserPhoneNumberIds, [id]);
      const phone = phoneWid(stored);
      if (phone) return phone;
      // This also asks WhatsApp when the browser has no number stored.
      const [found] = await client.getContactLidAndPhone([id]);
      return found?.lid === id ? phoneWid(found.pn) : undefined;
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
    setGroupSubject: async (chatId, title) => {
      const chat = await groupChat(chatId);
      if (!chat) throw new Error('whatsapp_group_missing');
      return chat.setSubject(title);
    },
    setGroupPicture: async (chatId, mime, data) => {
      const chat = await groupChat(chatId);
      if (!chat) throw new Error('whatsapp_group_missing');
      if (!client.pupPage) throw new Error('whatsapp_page_unavailable');
      if (!await client.pupPage.evaluate(browserImageDraws, `data:${mime};base64,${data}`)) return false;
      return chat.setPicture(new whatsapp.MessageMedia(mime, data));
    },
  };
}

export function createMessageMedia(mime: string, filename: string, bytes: Buffer) {
  return new whatsapp.MessageMedia(mime, bytes.toString('base64'), filename, bytes.length);
}
