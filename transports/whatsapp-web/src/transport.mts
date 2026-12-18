import type { MessageSendOptions } from 'whatsapp-web.js';
import type {
  Attachment, DispatchState, EnvelopeV1Failure, EnvelopeV1InboundEvent, EnvelopeV1Receipt,
  EnvelopeV1Send, EnvelopeV1Session, FailureCode, MediaKind, Quote, Scope, SessionState,
} from '../../../tests/contracts/whatsapp/v1/bindings.mjs';
import type { CorePort } from './core-peer.mjs';
import { createMessageMedia, type Provider, type ProviderMessage } from './provider.mjs';
import { MAX_MEDIA_BYTES, record, sameChat, sequence, sha256, stableId, wireId } from './wire.mjs';

const MEDIA_CLASS = new Map<string, MediaKind>([
  ['image', 'image'], ['document', 'document'], ['audio', 'audio'], ['ptt', 'voice_note'],
  ['video', 'video'], ['ptv', 'video'], ['sticker', 'sticker'],
]);

function chatKind(chatId: string) {
  if (chatId.endsWith('@g.us')) return 'group';
  if (chatId.endsWith('@c.us') || chatId.endsWith('@lid')) return 'direct';
  return undefined;
}

function timed<T>(operation: () => Promise<T>, session: AbortSignal, timeoutMs: number): Promise<T> {
  const signal = AbortSignal.any([session, AbortSignal.timeout(timeoutMs)]);
  return new Promise((resolve, reject) => {
    signal.throwIfAborted();
    const abort = () => reject(signal.reason);
    signal.addEventListener('abort', abort, { once: true });
    void Promise.resolve().then(() => {
      signal.throwIfAborted();
      return operation();
    }).then(resolve, reject).finally(() => signal.removeEventListener('abort', abort));
  });
}

function boundScope(value: unknown): value is Scope {
  return record(value) && Object.keys(value).length === 4 && wireId(value.binding_id) &&
    wireId(value.account_id) && wireId(value.chat_id) && chatKind(value.chat_id) === value.chat_kind &&
    (value.chat_kind === 'group' || value.chat_kind === 'direct');
}

export class WhatsAppTransport {
  readonly #session = new AbortController();
  #state: SessionState | undefined;
  #sessionSequence = 0n;
  #closing: Promise<void> | undefined;
  #startupTimer: NodeJS.Timeout | undefined;

  constructor(
    private readonly core: CorePort,
    private readonly provider: Provider,
    private readonly physical: { accountId: string; epoch: string; ownId: string },
    private readonly timeoutMs: number,
    private readonly cancelBrowser: () => void,
  ) {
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
    provider.on('message_create', message => this.#observe(() => this.#inbound(message, 'message')));
    provider.on('message_edit', (message, text) => this.#observe(() => this.#inbound(message, 'edit', text)));
    provider.on('message_revoke_everyone', (message, previous) => this.#observe(() => this.#inbound(previous ?? message, 'delete', undefined, message)));
    provider.on('message_ack', (message, ack) => this.#observe(() => this.#ack(message, ack)));
  }

  #observe(observe: () => void | Promise<void>) {
    if (this.#session.signal.aborted || this.core.signal.aborted) return;
    void Promise.resolve().then(() => {
      if (!this.#session.signal.aborted && !this.core.signal.aborted) return observe();
    }).catch(() => this.core.close());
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
        this.#terminal('disconnected');
      }
    }), this.timeoutMs);
    try {
      await this.provider.initialize();
    } catch (error) {
      if (!this.#session.signal.aborted) {
        this.#failure({ operation: 'session' }, error instanceof Error && error.name === 'TimeoutError'
          ? 'transport_timeout' : 'session_unavailable');
        this.#terminal('disconnected');
      }
    }
  }

  close(): Promise<void> {
    clearTimeout(this.#startupTimer);
    this.#session.abort();
    return this.#closing ??= this.provider.destroy().finally(this.cancelBrowser);
  }

  #failure(failed: EnvelopeV1Failure['failed'], code: FailureCode) {
    if (this.core.signal.aborted) return;
    this.core.report({
      schema_version: 1, kind: 'failure', account_id: this.physical.accountId,
      session_epoch: this.physical.epoch, observed_at_ms: String(Date.now()), code, failed,
    } satisfies EnvelopeV1Failure);
  }

  #ack(message: ProviderMessage, ack: number, send?: EnvelopeV1Send) {
    const chat = message.to;
    if (this.#state !== 'ready' || !message.fromMe || !wireId(chat) || !chatKind(chat) ||
        !wireId(message.id._serialized) || !Number.isSafeInteger(ack)) return;
    // Core correlates raw library observations to recorded attempts by provider ID.
    this.core.report({
      kind: 'provider_ack', account_id: this.physical.accountId, chat_id: chat, session_epoch: this.physical.epoch,
      provider_message_id: message.id._serialized, observed_at_ms: String(Date.now()), ack,
      ...(send && { binding_id: send.scope.binding_id, attempt_id: send.attempt_id, send_id: send.send_id }),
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
    // The pinned provider's sendSeen acts on the entire chat and cannot honor a through-message proof.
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
    let result: ProviderMessage | undefined;
    try {
      result = await timed(() => this.provider.sendMessage(send.scope.chat_id, content, options), this.#session.signal, this.timeoutMs);
    } catch (error) {
      if (!this.core.signal.aborted) fail(error instanceof Error && error.name === 'TimeoutError'
        ? 'transport_timeout' : 'transport_unavailable', 'unknown');
      return;
    }
    if (this.core.signal.aborted) return;
    if (!result?.fromMe || result.to !== send.scope.chat_id || !wireId(result.id?._serialized)) {
      return fail('transport_unavailable', 'unknown');
    }
    if (result.ack < 0) {
      this.#ack(result, result.ack, send);
      return fail('provider_rejected', 'unknown');
    }
    const providerId = result.id._serialized;
    this.core.report({
      schema_version: 1, kind: 'receipt', scope: send.scope, session_epoch: send.session_epoch,
      attempt_id: send.attempt_id, send_id: send.send_id,
      receipt_id: stableId(send.attempt_id, 'accepted', providerId), observed_at_ms: String(Date.now()),
      result: { state: 'accepted', provider_message_id: providerId },
    } satisfies EnvelopeV1Receipt);
    this.#ack(result, result.ack, send);
  }

  async #inbound(message: ProviderMessage, type: 'message' | 'edit' | 'delete', editText?: string, revoked?: ProviderMessage) {
    if (this.#state !== 'ready') return;
    const chatId = message.fromMe ? message.to : message.from;
    const kind = chatKind(chatId);
    const senderId = message.fromMe ? this.physical.ownId : kind === 'group' ? message.author : message.from;
    const providerId = revoked?.protocolMessageKey?._serialized ?? message.id._serialized;
    if (!wireId(chatId) || !kind || !wireId(providerId)) return;
    const editKey = message.latestEditMsgKey?._serialized ?? message.latestEditMsgKey?.id;
    const missingMutationKey = type === 'edit' && !wireId(editKey);
    const eventId = stableId(this.physical.accountId, chatId, providerId, type, type === 'edit' ? editKey ?? '' : '');
    const observed = String(Date.now());
    const mediaKind = MEDIA_CLASS.get(message.type);
    const chat = { account_id: this.physical.accountId, chat_id: chatId, chat_kind: kind };
    const route = await this.core.request('observe_inbound', {
      ...chat, session_epoch: this.physical.epoch, event_id: eventId, provider_message_id: providerId,
      sender_id: wireId(senderId) ? senderId : null, from_me: message.fromMe, observed_at_ms: observed, change: type,
      provider_class: message.type, media_kind: mediaKind ?? null,
    });
    if (route.value === null || this.#session.signal.aborted) return;
    if (route.bytes.length || !record(route.value) || !boundScope(route.value.scope) ||
        !sameChat(route.value.scope, chat) || !sequence(route.value.sequence)) throw new Error('invalid_core_inbound_scope');
    const { scope } = route.value;
    const fail = (code: FailureCode) => this.#failure({ operation: 'inbound', scope, event_id: eventId }, code);
    if (!wireId(senderId) || missingMutationKey || (type !== 'delete' && message.type !== 'chat' && !mediaKind)) {
      return fail('unsupported_message_class');
    }
    const envelope = {
      schema_version: 1, kind: 'inbound_event', scope, session_epoch: this.physical.epoch,
      event_id: eventId, provider_message_id: providerId, observed_at_ms: observed, sequence: route.value.sequence,
      from_me: message.fromMe, sender_id: senderId,
    } as const;
    if (type === 'delete') {
      this.core.report({ ...envelope, change: { type } } satisfies EnvelopeV1InboundEvent);
      return;
    }
    const [attachment, quote] = await Promise.all([
      mediaKind ? this.#inboundMedia(scope, eventId, message, mediaKind, route.value.media_limits, fail) : undefined,
      type === 'message' && message.hasQuotedMsg ? this.#quote(message, chatId) : undefined,
    ]);
    if (this.#session.signal.aborted) return;
    const attachments = attachment ? [attachment] : [];
    const text = editText ?? message.body;
    this.core.report({
      ...envelope,
      change: type === 'edit' ? { type, attachments, text } : { type, attachments, text, ...(quote && { quote }) },
    } satisfies EnvelopeV1InboundEvent);
  }

  async #quote(message: ProviderMessage, chat: string): Promise<Quote> {
    try {
      const quote = await timed(() => message.getQuotedMessage(), this.#session.signal, this.timeoutMs);
      if (quote && (quote.fromMe ? quote.to : quote.from) === chat && wireId(quote.id._serialized)) {
        return { state: 'resolved', provider_message_id: quote.id._serialized };
      }
    } catch { /* The contract carries an unavailable quote without guessing the ID. */ }
    return { state: 'unavailable' };
  }

  async #inboundMedia(
    scope: Scope, eventId: string, message: ProviderMessage, kind: MediaKind, limits: unknown, fail: (code: FailureCode) => void,
  ): Promise<Attachment | undefined> {
    if (limits === null) {
      fail('unsupported_message_class');
      return;
    }
    // Core supplies the effective MIME allowlist and byte limit for this observation.
    if (!record(limits) || typeof limits.max_bytes !== 'number' || !Number.isSafeInteger(limits.max_bytes) ||
        limits.max_bytes < 1 || limits.max_bytes > MAX_MEDIA_BYTES || !Array.isArray(limits.mime_types) ||
        !limits.mime_types.every(value => typeof value === 'string')) throw new Error('invalid_core_media_limits');
    const max = limits.max_bytes;
    if (record(message.rawData)) {
      const { mimetype, size } = message.rawData;
      if ((typeof mimetype === 'string' && !limits.mime_types.includes(mimetype)) ||
          (typeof size === 'number' && size > max)) {
        fail('invalid_attachment');
        return;
      }
    }
    try {
      const media = await timed(() => message.downloadMedia(), this.#session.signal, this.timeoutMs);
      if (media === undefined) {
        fail('transport_unavailable');
        return;
      }
      if (!media || !limits.mime_types.includes(media.mimetype) || !media.data || media.data.length > Math.ceil(max / 3) * 4) {
        fail('invalid_attachment');
        return;
      }
      const bytes = Buffer.from(media.data, 'base64');
      if (!bytes.length || bytes.length > max || bytes.toString('base64') !== media.data) {
        fail('invalid_attachment');
        return;
      }
      if (this.#session.signal.aborted) return;
      const content = {
        attachment_id: stableId(eventId, 'attachment'), filename: media.filename ?? '', media_kind: kind,
        media_type: media.mimetype, size_bytes: String(bytes.length), sha256: sha256(bytes),
      };
      const staged = await this.core.request('stage_attachment', {
        scope, session_epoch: this.physical.epoch, event_id: eventId, attachment: content,
      }, bytes);
      if (staged.bytes.length || !wireId(staged.value)) throw new Error('invalid_core_attachment_reference');
      return { ...content, content_ref: staged.value };
    } catch (error) {
      if (!this.#session.signal.aborted) fail(error instanceof Error && error.name === 'TimeoutError'
        ? 'transport_timeout' : 'transport_unavailable');
      return;
    }
  }
}
