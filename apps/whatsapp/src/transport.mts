import type { MessageSendOptions } from 'whatsapp-web.js';
import { setTimeout as delay } from 'node:timers/promises';
import type {
  Attachment, DispatchState, EnvelopeV1Failure, EnvelopeV1InboundEvent, EnvelopeV1Receipt,
  EnvelopeV1Send, EnvelopeV1Session, FailureCode, MediaKind, Quote, Scope, SessionState, SkippedAttachment,
} from '../../../checks/tests/contracts/whatsapp/v1/bindings.mjs';
import type {
  GroupEnvelopeV1GroupCommand, GroupEnvelopeV1GroupResult, GroupResult,
} from '../../../checks/tests/contracts/whatsapp/v1/group-bindings.mjs';
import type { AckCorrelations, SendCorrelation } from './ack-correlations.mjs';
import type { CorePort } from './core-peer.mjs';
import type { GroupJournal } from './group-journal.mjs';
import { GroupCommands } from './groups.mjs';
import { editTime } from './gap-changes.mjs';
import { droppedType, readableText } from './message-text.mjs';
import { ACK_PLAYED, ACK_SERVER, createMessageMedia, type Provider, type ProviderMessage } from './provider.mjs';
import { MAX_CONTROL_BYTES, MAX_MEDIA_BYTES, record, sameChat, sequence, sha256, stableId, timed, wireId } from './wire.mjs';

const MEDIA_CLASS = new Map<string, MediaKind>([
  ['image', 'image'], ['document', 'document'], ['audio', 'audio'], ['ptt', 'voice_note'],
  ['video', 'video'], ['ptv', 'video'], ['sticker', 'sticker'],
]);
/** Core keeps this many characters of a quoted message. */
const QUOTE_CHARS = 500;
const MEDIA_TRIES = 3;
const MEDIA_RETRY_MS = 1_000;
/** Files fetched and stored at the same time, over all chats. */
const MEDIA_SLOTS = 3;
/** From the start of its download, one file takes at most this many provider timeouts. */
const MEDIA_TIMEOUTS = 2;
const MAX_EARLY_ACK_IDS = 256;
// Core holds the chat this long after an unclear send (UNKNOWN_RELEASE_TIMEOUT_MS).
const UNCLEAR_SEND_MS = 60_000;
const FINAL_RECEIPTS = new Set(['admitted', 'revised', 'refused']);
const CORRELATION_RETENTION_MS = 7 * 24 * 60 * 60 * 1000;

/**
 * Whether Core's result for a message is final. `held`: its sender could not be looked up. The
 * message must be offered again by its ID, but it does not hold up the rest of the chat.
 */
export type Final = boolean | 'held';

/** The ready session's entry points for replaying provider history. */
export interface ReplaySession {
  readonly signal: AbortSignal;
  readonly epoch: string;
  /** Feeds a message through the live inbound path. Resolves true once Core's result for it is final. */
  replay(message: ProviderMessage): Promise<Final>;
  fetchById?(messageId: string): Promise<ProviderMessage | undefined>;
  fetchRecent(chatId: string, limit: number): Promise<ProviderMessage[]>;
  /** Queues live callbacks for these chats until `release`, so replayed history keeps its place before them. */
  hold(chatIds: Iterable<string>): void;
  release(chatId: string): void;
}

/** Optional launcher hooks. They must not throw. */
export interface SessionObserver {
  state?(state: SessionState, epoch: string): void;
  ready?(session: ReplaySession): void;
  /** Core serves this chat: it returned a scope or a sender match for an initial message in it. */
  bound?(chatId: string, message: ProviderMessage): void;
  /** A live initial message. `final` resolves true once Core's result for it is final. */
  inbound?(chatId: string, message: ProviderMessage, final: Promise<Final>): void;
  /**
   * The provider failed to start, or did not report ready or authentication required within
   * the deadline, for a reason other than a missing profile. Core received `code`.
   */
  providerFailed?(code: FailureCode, error: unknown, epoch: string): void;
  /**
   * A group message's sender is not listed in the chat (`unknown`, the message is dropped), or
   * the lookup of the sender kept failing (`lookup_failed`, the message stays unconfirmed).
   */
  senderUnmatched?(problem: 'unknown' | 'lookup_failed', bindingId: string, senderId: string): void;
  /** A message somebody sent is of a type that nobody passes on. `type` carries no message content. */
  messageDropped?(type: string, chatId: string): void;
  /** A provider send call ended without a usable message. `reason` carries no message content. */
  sendUnclear?(reason: string, epoch: string): void;
  /** Read receipts, "typing…" or Core's list for them started to fail. */
  signalFailed?(operation: string, epoch: string): void;
}

/** A text send whose provider call ended without a usable message ID. */
type UnclearSend = {
  text: string; startedMs: number; endedMs: number; correlation: SendCorrelation;
  providerId?: string; stored?: Promise<void>;
};

/** Fixed texts of Chrome and puppeteer for a failed page call, by their code in the log. */
const PAGE_CALL_ERRORS = new Map([
  ['Protocol error (Runtime.callFunctionOn): Internal error', 'internal_error'],
  ['Protocol error (Runtime.callFunctionOn): Promise was collected', 'promise_collected'],
  ['Protocol error (Runtime.callFunctionOn): Execution context was destroyed.', 'context_destroyed'],
  ['Execution context was destroyed, most likely because of a navigation.', 'context_destroyed'],
  ["Runtime.callFunctionOn timed out. Increase the 'protocolTimeout' setting in launch/connect calls for a higher timeout if needed.",
    'protocol_timeout'],
]);

/** The error's class and a fixed code, never its message: the browser's error text can quote page data. */
function errorClass(error: unknown) {
  const name = error instanceof Error ? error.name : typeof error;
  const code = (error instanceof Error && PAGE_CALL_ERRORS.get(error.message)) || (name === 'ProtocolError' && 'other');
  return (/^[A-Za-z]{1,64}$(?![\s\S])/.test(name) ? name : 'Error') + (code ? `:${code}` : '');
}

/**
 * Core holds this event's outcome: admitted, revised or refused, or held with
 * its completed payload. An event held for media still needs the leaf.
 */
function finalReceipt(receipt: unknown, eventId: string, sequenceValue: string) {
  if (!record(receipt) || receipt.event_id !== eventId || receipt.sequence !== sequenceValue || !record(receipt.disposition)) {
    return false;
  }
  const { state, reason } = receipt.disposition;
  return FINAL_RECEIPTS.has(String(state)) || (state === 'held' && typeof reason === 'string' && reason !== 'media_pending');
}

function chatOf(message: ProviderMessage) {
  return message.fromMe ? message.to : message.from;
}

export function chatKind(chatId: string): Scope['chat_kind'] | undefined {
  if (chatId.endsWith('@g.us')) return 'group';
  if (chatId.endsWith('@c.us') || chatId.endsWith('@lid')) return 'direct';
  return undefined;
}

function boundScope(value: unknown): value is Scope {
  return record(value) && Object.keys(value).length === 4 && wireId(value.binding_id) &&
    wireId(value.account_id) && wireId(value.chat_id) && chatKind(value.chat_id) === value.chat_kind &&
    (value.chat_kind === 'group' || value.chat_kind === 'direct');
}

type InboundObservation = {
  account_id: string; chat_id: string; chat_kind: Scope['chat_kind'];
  session_epoch: string; event_id: string; provider_message_id: string;
  sender_id: string | null; from_me: boolean; observed_at_ms: string;
  change: 'message' | 'edit' | 'delete'; provider_class: string; media_kind: MediaKind | null;
};
type InboundRoute = { scope: Scope; sequence: string; media_limits: unknown; quoteText: boolean; settled: boolean };
type Backpressure = { state: 'backpressure'; scope: Scope; retry_after_ms: number };
// Nobody could say yet whether Core serves this sender. The message is not final.
type Unresolved = { unresolved: true };
type ChatObservations = { probing?: Promise<unknown>; tail?: Promise<InboundRoute | Unresolved | null> };

/** What a reply shows of the message it quotes. The library gives a file's small picture as its body, so that is left out. */
function quotedText(quote: ProviderMessage) {
  const raw = record(quote.rawData) ? quote.rawData : {};
  const kind = MEDIA_CLASS.get(quote.type);
  const text = kind ? [raw.caption, raw.filename].find(value => typeof value === 'string' && value.trim()) ?? kind.replace('_', ' ')
    : readableText(quote) ?? (quote.type === 'chat' ? quote.body : '');
  return typeof text === 'string' ? [...text.slice(0, 2 * QUOTE_CHARS)].slice(0, QUOTE_CHARS).join('') : '';
}

const SENDER_TRIES = 3;
const SENDER_RETRY_MS = 1_000;
const NO_NUMBER_KEPT_MS = 10 * 60_000;

export class WhatsAppTransport implements ReplaySession {
  readonly #session = new AbortController();
  readonly #pendingSends = new Map<string, Set<Promise<unknown>>>();
  readonly #providerCalls = new Set<Promise<unknown>>();
  readonly #earlyAcks = new Map<string, Map<number, string>>();
  readonly #unclearSends = new Map<string, UnclearSend[]>();
  readonly #observations = new Map<string, ChatObservations>();
  readonly #held = new Map<string, (() => void)[]>();
  readonly #votedChats = new Set<string>();
  readonly #groups: GroupCommands;
  readonly #mediaQueue: (() => void)[] = [];
  #mediaActive = 0;
  #providerSends = 0;
  #state: SessionState | undefined;
  #sessionSequence = 0n;
  #closing: Promise<void> | undefined;
  #startupTimer: NodeJS.Timeout | undefined;

  readonly #phones = new Map<string, { phone: string | undefined; until: number }>();

  constructor(
    private readonly core: CorePort,
    private readonly provider: Provider,
    private readonly physical: { accountId: string; epoch: string; ownId: string },
    private readonly timeoutMs: number,
    private readonly cancelBrowser: () => void,
    private readonly correlations: AckCorrelations,
    groupJournal: GroupJournal,
    private readonly observer: SessionObserver = {},
  ) {
    this.#groups = new GroupCommands({
      provider, journal: groupJournal, accountId: physical.accountId, ownId: physical.ownId, timeoutMs,
      track: call => {
        this.#providerCalls.add(call);
        const forget = () => { this.#providerCalls.delete(call); };
        void call.then(forget, forget);
      },
    });
    core.signal.addEventListener('abort', () => { void this.close().catch(() => {}); }, { once: true });
    provider.on('ready', () => this.#observe(() => {
      if (provider.ownId() === physical.ownId) this.#status('ready');
      else this.#terminal('authentication_required');
    }));
    provider.on('auth_failure', () => this.#observe(() => this.#terminal('authentication_required')));
    provider.on('qr', () => this.#observe(() => this.#terminal('authentication_required')));
    provider.on('code', () => this.#observe(() => this.#terminal('authentication_required')));
    provider.on('disconnected', (reason) => this.#observe(() => {
      this.#terminal(reason === 'LOGOUT' ? 'authentication_required' : 'disconnected');
    }));
    provider.on('message_create', message => this.#observe(() => this.#gated(chatOf(message), () => {
      const final = this.#inbound(message, 'message');
      this.observer.inbound?.(chatOf(message), message, final.catch(() => false));
      return final;
    })));
    provider.on('message_edit', (message, text) => this.#observe(() => this.#gated(chatOf(message), () => this.#inbound(message, 'edit', text))));
    provider.on('message_revoke_everyone', (message, previous) => this.#observe(() => this.#gated(chatOf(previous ?? message),
      () => this.#inbound(previous ?? message, 'delete', undefined, message))));
    // The library reports what this device cannot read here, such as a view-once photo, and not as a message.
    provider.on('message_ciphertext', message => {
      const { subtype } = record(message.rawData) ? message.rawData : {};
      if (typeof subtype === 'string' && subtype.endsWith('_unavailable_fanout')) this.#dropped(message, subtype);
    });
    provider.on('message_ciphertext_failed', message => this.#dropped(message, message.type));
    provider.on('vote_update', ({ parentMessage }) => {
      // A poll can bring many votes, and every change of mind is one more.
      const chat = chatOf(parentMessage);
      if (this.#votedChats.has(chat)) return;
      this.#votedChats.add(chat);
      this.observer.messageDropped?.('poll_vote', chat);
    });
    provider.on('message_ack', (message, ack) => this.#observe(() => this.#ack(message, ack)));
  }

  get signal() { return this.#session.signal; }

  /** The last reported session state. */
  get state() { return this.#state; }

  get epoch() { return this.physical.epoch; }

  #observe(observe: () => unknown) {
    if (this.#session.signal.aborted || this.core.signal.aborted) return;
    void Promise.resolve().then(() => {
      if (!this.#session.signal.aborted && !this.core.signal.aborted) return observe();
    }).catch(() => {
      if (!this.signal.aborted) this.core.close();
    });
  }

  #dropped(message: ProviderMessage, type: unknown) {
    const dropped = message.fromMe ? undefined : droppedType(type);
    if (dropped) this.observer.messageDropped?.(dropped, chatOf(message));
  }

  #status(state: SessionState) {
    if (this.#state === state) return;
    this.#state = state;
    if (state !== 'connecting') clearTimeout(this.#startupTimer);
    this.core.report({
      schema_version: 1, kind: 'session', account_id: this.physical.accountId,
      session_epoch: this.physical.epoch, sequence: String(++this.#sessionSequence),
      observed_at_ms: String(Date.now()), state,
    } satisfies EnvelopeV1Session);
    this.observer.state?.(state, this.physical.epoch);
    if (state === 'ready') {
      this.observer.ready?.(this);
      this.#observe(() => this.#reportStoredAcks());
    }
  }

  #gated(chatId: string, observe: () => Promise<unknown>) {
    const queued = this.#held.get(chatId);
    if (!queued) return observe();
    queued.push(() => this.#observe(observe));
  }

  hold(chatIds: Iterable<string>) {
    for (const chat of chatIds) if (!this.#held.has(chat)) this.#held.set(chat, []);
  }

  release(chatId: string) {
    const queued = this.#held.get(chatId) ?? [];
    this.#held.delete(chatId);
    for (const observe of queued) observe();
  }

  // A provider ACK lost with an earlier connection would leave Core's attempt
  // unresolved. Each ready session re-reports the provider's current ACK with
  // the original Core IDs. A server-accepted ACK reported by two sessions, or
  // a record older than the retention, is removed.
  async #reportStoredAcks() {
    for (const stored of await this.correlations.list()) {
      if (this.signal.aborted || this.core.signal.aborted) return;
      if (stored.ageMs > CORRELATION_RETENTION_MS) {
        await this.correlations.forget(stored.identity ?? stored.path);
        continue;
      }
      if (!stored.identity) continue;
      const { identity, correlation, reportedEpoch } = stored;
      const kind = chatKind(identity.chat_id);
      if (identity.account_id !== this.physical.accountId || !kind || correlation.dispatchEpoch === this.physical.epoch) continue;
      let ack: number | undefined;
      try {
        ack = await timed(() => this.provider.currentAck(identity.provider_message_id), this.signal, this.timeoutMs);
      } catch {
        continue;
      }
      if (ack === undefined || !Number.isSafeInteger(ack) || this.signal.aborted || this.core.signal.aborted) continue;
      this.#reportAck(identity.chat_id, kind, identity.provider_message_id, ack, String(Date.now()), correlation);
      if (ack < ACK_SERVER) continue;
      if (reportedEpoch && reportedEpoch !== this.physical.epoch) await this.correlations.forget(identity);
      else await this.correlations.markReported(identity, this.physical.epoch);
    }
  }

  #terminal(state: 'disconnected' | 'authentication_required') {
    try {
      this.#status(state);
    } finally {
      void this.close().catch(() => this.core.close());
    }
  }

  async start() {
    if (this.#state || this.#session.signal.aborted || this.core.signal.aborted) throw new Error('session_unavailable');
    this.#status('connecting');
    this.#startupTimer = setTimeout(() => this.#observe(() => {
      if (this.#state === 'connecting') {
        this.#failure({ operation: 'session' }, 'transport_timeout');
        this.observer.providerFailed?.('transport_timeout',
          new Error(`session_not_ready_within_timeout timeout_ms=${this.timeoutMs}`), this.physical.epoch);
        this.#terminal('disconnected');
      }
    }), this.timeoutMs);
    try {
      await this.provider.initialize();
    } catch (error) {
      if (this.#session.signal.aborted) return;
      // A missing LocalAuth session needs pairing, which this leaf never performs.
      if (error instanceof Error && error.message === 'existing_whatsapp_profile_required') {
        this.#failure({ operation: 'session' }, 'authentication_required');
        this.#terminal('authentication_required');
        return;
      }
      const code: FailureCode = error instanceof Error && error.name === 'TimeoutError'
        ? 'transport_timeout' : 'session_unavailable';
      this.#failure({ operation: 'session' }, code);
      this.observer.providerFailed?.(code, error, this.physical.epoch);
      this.#terminal('disconnected');
    }
  }

  close(): Promise<void> {
    clearTimeout(this.#startupTimer);
    this.#earlyAcks.clear();
    this.#closing ??= Promise.resolve()
      .then(() => this.#settleProviderCalls())
      .then(() => this.provider.destroy())
      .finally(this.cancelBrowser);
    this.#session.abort();
    return this.#closing;
  }

  // An in-flight provider send gets one deadline to return its message ID, so
  // its ACK correlation is stored before the browser closes. An in-flight
  // group create gets the same deadline.
  async #settleProviderCalls() {
    if (!this.#providerCalls.size) return;
    let timer: NodeJS.Timeout | undefined;
    await Promise.race([
      Promise.allSettled(this.#providerCalls),
      new Promise(resolve => { timer = setTimeout(resolve, this.timeoutMs); }),
    ]);
    clearTimeout(timer);
  }

  async replay(message: ProviderMessage): Promise<Final> {
    if (this.signal.aborted || this.core.signal.aborted) return false;
    try {
      return await this.#inbound(message, 'message');
    } catch {
      if (!this.signal.aborted) this.core.close();
      return false;
    }
  }

  fetchById(messageId: string) {
    return timed(() => this.provider.fetchById?.(messageId) ?? Promise.resolve(undefined), this.signal, this.timeoutMs);
  }

  fetchRecent(chatId: string, limit: number) {
    return timed(() => this.provider.fetchRecent(chatId, limit), this.signal, this.timeoutMs);
  }

  #failure(failed: EnvelopeV1Failure['failed'], code: FailureCode) {
    if (this.core.signal.aborted) return;
    this.core.report({
      schema_version: 1, kind: 'failure', account_id: this.physical.accountId,
      session_epoch: this.physical.epoch, observed_at_ms: String(Date.now()), code, failed,
    } satisfies EnvelopeV1Failure);
  }

  async #ack(message: ProviderMessage, ack: number) {
    const chat = message.to;
    const kind = chatKind(chat);
    const providerId = message.id?._serialized;
    if (this.#state !== 'ready' || !message.fromMe || !wireId(chat) || !kind ||
        !wireId(providerId) || !Number.isSafeInteger(ack)) return;
    const observed = String(Date.now());
    const pending = [...(this.#pendingSends.get(chat) ?? [])];
    const identity = this.#providerIdentity(chat, providerId);
    if (this.#providerSends && ack >= ACK_SERVER && ack <= ACK_PLAYED) {
      // Capture evidence before the lookup can race the provider result. The
      // bounded buffer is only used while a provider call is still unresolved.
      const key = stableId(chat, providerId);
      const acks = this.#earlyAcks.get(key) ?? new Map<number, string>();
      acks.set(ack, observed);
      this.#earlyAcks.set(key, acks);
      if (this.#earlyAcks.size > MAX_EARLY_ACK_IDS) this.#earlyAcks.delete(this.#earlyAcks.keys().next().value!);
    }
    let correlation = await this.correlations.get(identity);
    // The browser can emit an ACK before sendMessage returns its generated ID.
    if (!correlation && pending.length) {
      await Promise.allSettled(pending);
      correlation = await this.correlations.get(identity);
    }
    correlation ??= await this.#settleUnclear(message, chat, providerId, ack);
    this.#reportAck(chat, kind, providerId, ack, observed, correlation);
  }

  /**
   * Joins a server-confirmed own message to the chat's unclear send. It must be the only
   * unclear send there, with the same text, and the message must not predate the call.
   */
  async #settleUnclear(message: ProviderMessage, chat: string, providerId: string, ack: number) {
    const open = this.#unclearSends.get(chat)?.filter(send => Date.now() - send.endedMs < UNCLEAR_SEND_MS) ?? [];
    if (open.length) this.#unclearSends.set(chat, open);
    else this.#unclearSends.delete(chat);
    const [unclear] = open;
    if (!unclear || open.length > 1 || ack < ACK_SERVER || ack > ACK_PLAYED || message.body !== unclear.text ||
        message.timestamp < Math.floor(unclear.startedMs / 1000) ||
        (unclear.providerId ?? providerId) !== providerId) return;
    unclear.providerId = providerId;
    // Without the record Core still learns the provider ID from this report.
    unclear.stored ??= this.correlations.remember(this.#providerIdentity(chat, providerId), unclear.correlation).catch(() => {});
    await unclear.stored;
    return unclear.correlation;
  }

  #providerIdentity(chat: string, providerId: string) {
    return { account_id: this.physical.accountId, chat_id: chat, provider_message_id: providerId };
  }

  #reportAck(chat: string, kind: Scope['chat_kind'], providerId: string, ack: number, observed: string, correlation?: SendCorrelation) {
    if (this.signal.aborted || this.core.signal.aborted) return;
    if (correlation && correlation.dispatchEpoch === this.physical.epoch && ack >= ACK_SERVER && ack <= ACK_PLAYED) {
      this.core.report({
        schema_version: 1, kind: 'receipt',
        scope: { account_id: this.physical.accountId, chat_id: chat, chat_kind: kind, binding_id: correlation.binding_id },
        session_epoch: this.physical.epoch, attempt_id: correlation.attempt_id, send_id: correlation.send_id,
        receipt_id: stableId(correlation.attempt_id, 'accepted', providerId), observed_at_ms: observed,
        result: { state: 'accepted', provider_message_id: providerId },
      } satisfies EnvelopeV1Receipt);
    }
    this.core.report({
      kind: 'provider_ack', ...this.#providerIdentity(chat, providerId), session_epoch: this.physical.epoch,
      observed_at_ms: observed, ack,
      ...(correlation && { binding_id: correlation.binding_id, send_id: correlation.send_id, attempt_id: correlation.attempt_id }),
    });
  }

  async dispatch(send: EnvelopeV1Send) {
    const fail = (code: FailureCode, dispatch: DispatchState) => {
      // This operation describes the request's epoch and scope, even when stale.
      this.core.report({
        schema_version: 1, kind: 'failure', account_id: send.scope.account_id, session_epoch: send.session_epoch,
        observed_at_ms: String(Date.now()), code,
        failed: { operation: 'send', scope: send.scope, attempt_id: send.attempt_id, send_id: send.send_id, dispatch },
      } satisfies EnvelopeV1Failure);
    };
    if (send.scope.account_id !== this.physical.accountId || send.session_epoch !== this.physical.epoch ||
        chatKind(send.scope.chat_id) !== send.scope.chat_kind) {
      return fail('session_fence_mismatch', 'not_attempted');
    }
    if (this.#state !== 'ready' || this.#session.signal.aborted) return fail('session_unavailable', 'not_attempted');
    const { action } = send;
    // Read receipts are not sends: see `runChatSignals`.
    if (action.type === 'mark_read') return fail('unsupported_message_class', 'not_attempted');
    const options: MessageSendOptions = { sendSeen: false, parseVCards: false, ignoreQuoteErrors: false, linkPreview: false };
    if (action.quoted_provider_message_id) options.quotedMessageId = action.quoted_provider_message_id;
    let content: Parameters<Provider['sendMessage']>[1] = action.text;
    const attachment = action.attachment;
    if (attachment) {
      // Sticker conversion rewrites the supplied bytes. Core can choose a document instead.
      if (attachment.media_kind === 'sticker') return fail('unsupported_message_class', 'not_attempted');
      if (attachment.size_bytes === '0' || BigInt(attachment.size_bytes) > MAX_MEDIA_BYTES || !attachment.media_type) {
        return fail('invalid_attachment', 'not_attempted');
      }
      let bytes: Buffer;
      try {
        const frame = await this.core.request('read_attachment', {
          scope: send.scope, session_epoch: send.session_epoch, attempt_id: send.attempt_id, attachment,
        });
        if (frame.value !== attachment.content_ref || String(frame.bytes.length) !== attachment.size_bytes ||
            sha256(frame.bytes) !== attachment.sha256) return fail('invalid_attachment', 'not_attempted');
        bytes = frame.bytes;
      } catch {
        if (this.core.signal.aborted) return;
        return fail('transport_unavailable', 'not_attempted');
      }
      content = createMessageMedia(attachment.media_type, attachment.filename, bytes);
      options.caption = action.text;
      options.sendMediaAsDocument = attachment.media_kind === 'document';
      options.sendAudioAsVoice = attachment.media_kind === 'voice_note';
    }
    if (this.#state !== 'ready' || this.#session.signal.aborted || this.core.signal.aborted) {
      if (!this.core.signal.aborted) fail('session_unavailable', 'not_attempted');
      return;
    }
    const chat = send.scope.chat_id;
    const correlation = {
      binding_id: send.scope.binding_id, send_id: send.send_id, attempt_id: send.attempt_id, dispatchEpoch: send.session_epoch,
    };
    const unclear = (reason: string, startedMs: number) => {
      this.observer.sendUnclear?.(reason, this.physical.epoch);
      if (attachment) return;
      const sends = this.#unclearSends.get(chat) ?? [];
      sends.push({ text: action.text, startedMs, endedMs: Date.now(), correlation });
      this.#unclearSends.set(chat, sends);
    };
    const invokeProvider = async () => {
      const startedMs = Date.now();
      this.#providerSends += 1;
      try {
        const result = await this.provider.sendMessage(chat, content, options).catch(error => {
          unclear(errorClass(error), startedMs);
          throw error;
        });
        const providerId = result?.id?._serialized;
        if (!result?.fromMe || result.to !== chat || !wireId(providerId)) {
          unclear(result ? 'unusable_message' : 'no_message', startedMs);
          return;
        }
        // Capture the join even if the Core socket has closed before the provider returns.
        await this.correlations.remember(this.#providerIdentity(chat, providerId), correlation);
        const key = stableId(chat, providerId);
        const earlyAcks = this.#earlyAcks.get(key);
        this.#earlyAcks.delete(key);
        return { providerId, ack: result.ack, earlyAcks };
      } finally {
        this.#providerSends -= 1;
        if (!this.#providerSends) this.#earlyAcks.clear();
      }
    };
    let providerResult: ReturnType<typeof invokeProvider> | undefined;
    const dispatch = timed(() => {
      const call = providerResult = invokeProvider();
      this.#providerCalls.add(call);
      const forget = () => { this.#providerCalls.delete(call); };
      void call.then(forget, forget);
      return call;
    }, this.signal, this.timeoutMs);
    const pending = this.#pendingSends.get(chat) ?? new Set();
    this.#pendingSends.set(chat, pending);
    pending.add(dispatch);
    let result: Awaited<typeof dispatch>;
    try {
      result = await dispatch;
    } catch (error) {
      const timedOut = error instanceof Error && error.name === 'TimeoutError';
      if (!this.core.signal.aborted) fail(timedOut ? 'transport_timeout' : 'transport_unavailable', 'unknown');
      if (timedOut && providerResult) {
        const late = providerResult.catch(() => undefined);
        this.#observe(async () => {
          const settled = await late;
          if (!settled) return;
          const { providerId, ack, earlyAcks } = settled;
          if (earlyAcks) {
            for (const [value, observed] of earlyAcks) {
              this.#reportAck(chat, send.scope.chat_kind, providerId, value, observed, correlation);
            }
          }
          if (Number.isSafeInteger(ack) && !earlyAcks?.has(ack)) {
            this.#reportAck(chat, send.scope.chat_kind, providerId, ack, String(Date.now()), correlation);
          }
        });
      }
      return;
    } finally {
      pending.delete(dispatch);
      if (!pending.size) this.#pendingSends.delete(chat);
    }
    if (this.core.signal.aborted) return;
    if (!result || !Number.isSafeInteger(result.ack)) return fail('transport_unavailable', 'unknown');
    this.#reportAck(chat, send.scope.chat_kind, result.providerId, result.ack, String(Date.now()), correlation);
    if (result.ack < 0) return fail('provider_rejected', 'unknown');
  }

  /** Answers one `group_command` with exactly one `group_result` under the command's account and epoch. */
  async dispatchGroup(envelope: GroupEnvelopeV1GroupCommand) {
    const answer = (result: GroupResult) => {
      if (this.core.signal.aborted) return;
      this.core.report({
        schema_version: 1, kind: 'group_result', account_id: envelope.account_id, session_epoch: envelope.session_epoch,
        command_id: envelope.command_id, observed_at_ms: String(Date.now()), result,
      } satisfies GroupEnvelopeV1GroupResult);
    };
    if (envelope.account_id !== this.physical.accountId || envelope.session_epoch !== this.physical.epoch) {
      return answer({ state: 'failed', code: 'session_fence_mismatch', dispatch: 'not_attempted' });
    }
    if (this.#state !== 'ready' || this.#session.signal.aborted) {
      return answer({ state: 'failed', code: 'session_unavailable', dispatch: 'not_attempted' });
    }
    answer(await this.#groups.handle(envelope.command, this.signal));
  }

  // Resolves true when Core's result is final: no route, a final receipt, or
  // a provider message that has no forwardable identity.
  async #inbound(message: ProviderMessage, type: 'message' | 'edit' | 'delete', editText?: string, revoked?: ProviderMessage): Promise<Final> {
    if (this.#state !== 'ready') return false;
    const chatId = message.fromMe ? message.to : message.from;
    const kind = chatKind(chatId);
    const senderId = message.fromMe ? this.physical.ownId : kind === 'group' ? message.author : message.from;
    const providerId = revoked?.protocolMessageKey?._serialized ?? message.id._serialized;
    if (!wireId(chatId) || !kind || !wireId(providerId)) return true;
    const editKey = message.latestEditMsgKey?._serialized ?? message.latestEditMsgKey?.id;
    const missingMutationKey = type === 'edit' && !wireId(editKey);
    const eventId = stableId(this.physical.accountId, chatId, providerId, type, type === 'edit' ? editKey ?? '' : '');
    // A replay after an outage keeps the second in which WhatsApp received the message.
    const received = type === 'edit' ? editTime(message) : type === 'message' ? message.timestamp * 1000 : undefined;
    const observed = String(Math.min(Date.now(), received || Date.now()));
    const mediaKind = MEDIA_CLASS.get(message.type);
    const chat = { account_id: this.physical.accountId, chat_id: chatId, chat_kind: kind };
    const raw = record(message.rawData) ? message.rawData : {};
    // The library shows no caption for a file it cannot download.
    const caption = mediaKind && !message.hasMedia ? (typeof raw.caption === 'string' ? raw.caption : '') : message.body;
    // Core takes contact cards, locations and polls as the text they are turned into.
    const readable = type === 'message' ? readableText(message) : undefined;
    const providerClass = readable === undefined ? message.type : 'chat';
    const text = editText ?? readable ?? caption;
    const observation: InboundObservation = {
      ...chat, session_epoch: this.physical.epoch, event_id: eventId, provider_message_id: providerId,
      sender_id: wireId(senderId) ? senderId : null, from_me: message.fromMe, observed_at_ms: observed, change: type,
      provider_class: providerClass, media_kind: mediaKind ?? null,
    };
    const route = await this.#routeInbound(observation, () => { if (type === 'message') this.observer.bound?.(chatId, message); });
    // An aborted session yields null without asking Core, so check it first.
    if (this.signal.aborted) return false;
    if (!route) {
      if (type === 'message' && providerClass !== 'chat' && !mediaKind) this.#dropped(message, message.type);
      return true;
    }
    if ('unresolved' in route) return this.core.signal.aborted ? false : 'held';
    // Core already holds this event's outcome. A held event can still need its media.
    if (route.settled) return true;
    const { scope } = route;
    const fail = (code: FailureCode) => { this.#failure({ operation: 'inbound', scope, event_id: eventId }, code); };
    if (!wireId(senderId) || missingMutationKey || (type !== 'delete' && providerClass !== 'chat' && !mediaKind)) {
      fail('unsupported_message_class');
      return this.#confirmed(observation);
    }
    const envelope = {
      schema_version: 1, kind: 'inbound_event', scope, session_epoch: this.physical.epoch,
      event_id: eventId, provider_message_id: providerId, observed_at_ms: observed, sequence: route.sequence,
      from_me: message.fromMe, sender_id: senderId,
    } as const;
    if (type === 'delete') {
      this.core.report({ ...envelope, change: { type } } satisfies EnvelopeV1InboundEvent);
      return false;
    }
    const [media, quote] = await Promise.all([
      mediaKind ? this.#inboundMedia(scope, eventId, message, mediaKind, type === 'edit', route.media_limits, fail) : undefined,
      type === 'message' && message.hasQuotedMsg ? this.#quote(message, route.quoteText) : undefined,
    ]);
    if (this.#session.signal.aborted) return false;
    const files = {
      attachments: media && 'content_ref' in media ? [media] : [],
      ...(media && 'reason' in media && { skipped: [media] }),
    };
    const completion = {
      ...envelope,
      change: type === 'edit' ? { type, ...files, text } : { type, ...files, text, ...(quote && { quote }) },
    } satisfies EnvelopeV1InboundEvent;
    if (Buffer.byteLength(JSON.stringify(completion)) > MAX_CONTROL_BYTES) fail('unsupported_message_class');
    else this.core.report(completion);
    return this.#confirmed(observation);
  }

  // When a launcher tracks inbound cursors, look up the initial message's
  // receipt after its report. Core reads frames in order, so the lookup sees
  // the completion. Without a final receipt the message stays unconfirmed.
  async #confirmed(observation: InboundObservation) {
    if (observation.change !== 'message' || !this.observer.inbound || this.signal.aborted || this.core.signal.aborted) return false;
    try {
      const route = await this.#requestInboundRoute(observation, true, () => {});
      return !this.signal.aborted && !!route && 'sequence' in route && route.settled;
    } catch {
      return false;
    }
  }

  async #routeInbound(observation: InboundObservation, bound: () => void): Promise<InboundRoute | Unresolved | null> {
    const chat = observation.chat_id;
    const lane = this.#observations.get(chat) ?? {};
    this.#observations.set(chat, lane);
    const prune = () => {
      if (!lane.probing && !lane.tail && this.#observations.get(chat) === lane) {
        this.#observations.delete(chat);
      }
    };
    const probe = Promise.resolve(lane.probing).then(async () => {
      if (this.signal.aborted) return { route: null };
      const previous = lane.tail;
      // While a new observation waits, let existing reservations resume
      // immediately so they can free capacity for the deferred observations.
      const result = await this.#requestInboundRoute(observation, !!previous, bound);
      if (result && ('sequence' in result || 'unresolved' in result)) return { route: result };
      if (!result && !previous) return { route: null };

      const retry = this.#retryInbound(observation, previous, result, bound);
      lane.tail = retry;
      const release = () => {
        if (lane.tail === retry) delete lane.tail;
        prune();
      };
      void retry.then(release, release);
      return { route: retry };
    });
    lane.probing = probe;
    const release = () => {
      if (lane.probing === probe) delete lane.probing;
      prune();
    };
    void probe.then(release, release);
    return await (await probe).route;
  }

  async #retryInbound(observation: InboundObservation, previous: ChatObservations['tail'], first: Backpressure | null, bound: () => void) {
    await previous;
    let result: InboundRoute | Backpressure | Unresolved | null = first;
    do {
      if (result && 'retry_after_ms' in result) {
        await delay(result.retry_after_ms, undefined, { signal: this.signal });
      }
      if (this.signal.aborted) return null;
      result = await this.#requestInboundRoute(observation, false, bound);
    } while (result && 'retry_after_ms' in result);
    return result;
  }

  async #requestInboundRoute(
    observation: InboundObservation, replayOnly: boolean, bound: () => void, matched = false,
  ): Promise<InboundRoute | Backpressure | Unresolved | null> {
    const { value, bytes } = await this.core.request('observe_inbound',
      replayOnly ? { ...observation, replay_only: true } : observation);
    if (bytes.length === 0 && value === null) {
      const sender = observation.sender_id;
      if (replayOnly || matched || observation.change !== 'message' || observation.chat_kind !== 'group' ||
          observation.from_me || !sender || (observation.provider_class !== 'chat' && !observation.media_kind)) return null;
      // This runs in the chat's lane, so later messages keep their place behind this one.
      const match = await this.#matchSender(observation, sender, bound);
      if (match === 'unresolved') return { unresolved: true };
      return match === 'known' ? this.#requestInboundRoute(observation, false, bound, true) : null;
    }
    if (bytes.length || !record(value) || !boundScope(value.scope) || !sameChat(value.scope, observation)) {
      throw new Error('invalid_core_inbound_scope');
    }
    bound();
    if (value.state === 'backpressure' && !replayOnly && Object.keys(value).length === 3 &&
        typeof value.retry_after_ms === 'number' && Number.isInteger(value.retry_after_ms) &&
        value.retry_after_ms >= 1 && value.retry_after_ms <= 65_535) {
      return { state: value.state, scope: value.scope, retry_after_ms: value.retry_after_ms };
    }
    if ('state' in value || !sequence(value.sequence)) throw new Error('invalid_core_inbound_route');
    const settled = finalReceipt(value.receipt, observation.event_id, value.sequence);
    return { scope: value.scope, sequence: value.sequence, media_limits: value.media_limits, quoteText: value.quote_text === true, settled };
  }

  // A number stays with its private ID. That WhatsApp has none is asked again after some minutes.
  async #phoneOf(sender: string): Promise<string | undefined> {
    const kept = this.#phones.get(sender);
    if (kept && (kept.phone || Date.now() < kept.until)) return kept.phone;
    const phone = await timed(() => this.provider.phoneNumberId(sender), this.signal, this.timeoutMs);
    this.#phones.set(sender, { phone, until: Date.now() + NO_NUMBER_KEPT_MS });
    return phone;
  }

  // WhatsApp names a group sender by a private ID that Core may not know yet. Core first says
  // whether it serves the chat, so WhatsApp is only asked for the phone number of its senders.
  async #matchSender(
    observation: InboundObservation, sender: string, bound: () => void,
  ): Promise<'known' | 'none' | 'unresolved'> {
    const ask = async (phone: string | null) => {
      const { value, bytes } = await this.core.request('match_sender', {
        account_id: observation.account_id, session_epoch: observation.session_epoch, chat_id: observation.chat_id,
        sender_id: sender, phone_id: phone,
      });
      if (!bytes.length && value === null) return null;
      if (bytes.length || !record(value) || !wireId(value.binding_id) || (value.state !== 'known' && value.state !== 'unknown')) {
        throw new Error('invalid_core_sender_match');
      }
      return { known: value.state === 'known', bindingId: value.binding_id };
    };
    let bindingId: string | undefined;
    for (let left = SENDER_TRIES; left > 0 && !this.signal.aborted && !this.core.signal.aborted; left -= 1) {
      try {
        let match = await ask(null);
        // Core serves the chat: track it from this message, so that a failed lookup is replayed.
        if (match) bound();
        if (match && !match.known) {
          bindingId = match.bindingId;
          const phone = sender.endsWith('@lid') ? await this.#phoneOf(sender) : undefined;
          if (phone) match = await ask(phone);
        }
        if (!match) return 'none';
        if (match.known) return 'known';
        this.observer.senderUnmatched?.('unknown', match.bindingId, sender);
        return 'none';
      } catch { /* A failed lookup proves nothing about the sender. */ }
      if (left > 1) await delay(SENDER_RETRY_MS, undefined, { signal: this.signal }).catch(() => {});
    }
    if (bindingId && !this.signal.aborted && !this.core.signal.aborted) {
      this.observer.senderUnmatched?.('lookup_failed', bindingId, sender);
    }
    return 'unresolved';
  }

  async #quote(message: ProviderMessage, withText: boolean): Promise<Quote> {
    try {
      const quote = await timed(() => message.getQuotedMessage(), this.#session.signal, this.timeoutMs);
      // The library rebuilds a quoted message from the reply. Its ID names the chat; `from` and `to` can be a member or missing.
      if (quote && quote.id.remote === message.id.remote && wireId(quote.id._serialized)) {
        // Core does not know every message, such as one from before it sent to this chat.
        const text = withText ? quotedText(quote) : '';
        return { state: 'resolved', provider_message_id: quote.id._serialized, ...(text && { text }) };
      }
    } catch { /* The contract carries an unavailable quote without guessing the ID. */ }
    return { state: 'unavailable' };
  }

  async #inboundMedia(
    scope: Scope, eventId: string, message: ProviderMessage, kind: MediaKind, edit: boolean, limits: unknown, fail: (code: FailureCode) => void,
  ): Promise<Attachment | SkippedAttachment | undefined> {
    if (limits === null) {
      fail('unsupported_message_class');
      return;
    }
    // Core supplies the effective MIME allowlist and byte limit for this observation.
    if (!record(limits) || typeof limits.max_bytes !== 'number' || !Number.isSafeInteger(limits.max_bytes) ||
        limits.max_bytes < 1 || limits.max_bytes > MAX_MEDIA_BYTES || !Array.isArray(limits.mime_types) ||
        !limits.mime_types.every(value => typeof value === 'string')) throw new Error('invalid_core_media_limits');
    const { max_bytes: max, mime_types: types } = limits;
    // A Core that takes every type also takes the name of a file it cannot get.
    const any = types.includes('*/*');
    const raw = record(message.rawData) ? message.rawData : {};
    const size = typeof raw.size === 'number' && Number.isSafeInteger(raw.size) && raw.size >= 0 ? raw.size : undefined;
    const label = (value: unknown) => typeof value === 'string' ? value.slice(0, 1024) : '';
    let media: Awaited<ReturnType<ProviderMessage['downloadMedia']>> | undefined;
    const lost = (reason: SkippedAttachment['reason'], code: FailureCode) => {
      if (this.#session.signal.aborted) return;
      if (!any) {
        fail(code);
        return;
      }
      return {
        filename: label(raw.filename) || label(media?.filename), media_type: label(raw.mimetype) || label(media?.mimetype), reason,
        ...(size !== undefined && { size_bytes: String(size) }),
      };
    };
    // An edit changes the caption only. Core has the file of the original.
    if (any && edit) return lost('unavailable', 'transport_unavailable');
    if (size !== undefined && size > max) return lost('too_large', 'invalid_attachment');
    if (!any && typeof raw.mimetype === 'string' && !types.includes(raw.mimetype)) return lost('unavailable', 'invalid_attachment');
    if (!await this.#mediaSlot()) return;
    const signal = AbortSignal.any([this.#session.signal, AbortSignal.timeout(MEDIA_TIMEOUTS * this.timeoutMs)]);
    let download: Promise<unknown> = Promise.resolve();
    const tries = any ? MEDIA_TRIES : 1;
    let code: FailureCode = 'transport_unavailable';
    const attempt = async <T,>(operation: () => Promise<T | undefined>): Promise<T | undefined> => {
      for (let left = tries; left > 0 && !signal.aborted && !this.core.signal.aborted; left -= 1) {
        try {
          const result = await timed(operation, signal, this.timeoutMs);
          if (result !== undefined) return result;
          code = 'transport_unavailable';
        } catch (error) {
          code = error instanceof Error && error.name === 'TimeoutError' ? 'transport_timeout' : 'transport_unavailable';
          // The provider call cannot be cancelled, so do not start a second one beside it.
          if (code === 'transport_timeout') return;
        }
        if (left > 1) await delay(MEDIA_RETRY_MS, undefined, { signal }).catch(() => {});
      }
      return;
    };
    try {
      media = await attempt(() => {
        const call = message.downloadMedia();
        download = call.catch(() => {});
        return call;
      });
      if (media === undefined) return lost('unavailable', code);
      if (!media || !(any || types.includes(media.mimetype)) || !media.data) return lost('unavailable', 'invalid_attachment');
      if (media.data.length > Math.ceil(max / 3) * 4) return lost('too_large', 'invalid_attachment');
      const bytes = Buffer.from(media.data, 'base64');
      if (!bytes.length || bytes.toString('base64') !== media.data) return lost('unavailable', 'invalid_attachment');
      if (bytes.length > max) return lost('too_large', 'invalid_attachment');
      if (this.#session.signal.aborted) return;
      const content = {
        attachment_id: stableId(eventId, 'attachment'), filename: media.filename ?? '', media_kind: kind,
        media_type: media.mimetype, size_bytes: String(bytes.length), sha256: sha256(bytes),
      };
      const reference = await attempt(async () => {
        const staged = await this.core.request('stage_attachment', {
          scope, session_epoch: this.physical.epoch, event_id: eventId, attachment: content,
        }, bytes, signal);
        if (staged.bytes.length || !wireId(staged.value)) throw new Error('invalid_core_attachment_reference');
        return staged.value;
      });
      return reference === undefined ? lost('unavailable', code) : { ...content, content_ref: reference };
    } finally {
      // A timed-out provider call goes on, so it keeps the slot until it returns.
      void download.then(() => {
        const next = this.#mediaQueue.shift();
        if (next) next();
        else this.#mediaActive -= 1;
      });
    }
  }

  /** Resolves true with one of the media slots, or false once the session ends. */
  #mediaSlot() {
    const signal = this.#session.signal;
    if (signal.aborted) return Promise.resolve(false);
    if (this.#mediaActive < MEDIA_SLOTS) {
      this.#mediaActive += 1;
      return Promise.resolve(true);
    }
    return new Promise<boolean>(resolve => {
      const take = () => {
        signal.removeEventListener('abort', abort);
        resolve(true);
      };
      const abort = () => {
        this.#mediaQueue.splice(this.#mediaQueue.indexOf(take), 1);
        resolve(false);
      };
      this.#mediaQueue.push(take);
      signal.addEventListener('abort', abort, { once: true });
    });
  }
}
