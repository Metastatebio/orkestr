import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { isAbsolute } from 'node:path';
import { connect, type ConnectionOptions, type TLSSocket } from 'node:tls';
import { TextDecoder } from 'node:util';
import { groupCommand, MAX_CONTROL_BYTES, MAX_MEDIA_BYTES, record, validateEnvelope } from './wire.mjs';
import type { EnvelopeV1Send } from '../../../checks/tests/contracts/whatsapp/v1/bindings.mjs';
import type { GroupEnvelopeV1GroupCommand } from '../../../checks/tests/contracts/whatsapp/v1/group-bindings.mjs';

/** A frame Core writes without expecting a response: a v1 `send` or a `group_command`. */
export type CoreCommand = EnvelopeV1Send | GroupEnvelopeV1GroupCommand;

export interface CoreIdentity {
  socketPath: string;
  serverName: string;
  fingerprint256: string;
  ca: NonNullable<ConnectionOptions['ca']>;
  cert: NonNullable<ConnectionOptions['cert']>;
  key: NonNullable<ConnectionOptions['key']>;
}

export interface Frame {
  value: unknown;
  bytes: Buffer;
}

export interface CorePort {
  readonly signal: AbortSignal;
  /** A request with bytes waits its turn. `signal` drops it while it waits. */
  request(method: string, value: unknown, bytes?: Buffer, signal?: AbortSignal): Promise<Frame>;
  report(value: unknown): void;
  close(): void;
}

async function* readFrames(socket: TLSSocket): AsyncGenerator<Frame> {
  const decoder = new TextDecoder('utf-8', { fatal: true });
  let header = Buffer.alloc(8);
  let body: Buffer | undefined;
  let controlLength = 0;
  let filled = 0;
  for await (const chunk of socket as AsyncIterable<Buffer>) {
    let offset = 0;
    while (offset < chunk.length) {
      const target = body ?? header;
      const copied = chunk.copy(target, filled, offset, offset + target.length - filled);
      filled += copied;
      offset += copied;
      if (filled !== target.length) continue;
      filled = 0;
      if (!body) {
        controlLength = header.readUInt32BE();
        const mediaLength = header.readUInt32BE(4);
        if (!controlLength || controlLength > MAX_CONTROL_BYTES || mediaLength > MAX_MEDIA_BYTES) {
          throw new Error('invalid_core_frame');
        }
        body = Buffer.allocUnsafe(controlLength + mediaLength);
        continue;
      }
      const value: unknown = JSON.parse(decoder.decode(body.subarray(0, controlLength)));
      const bytes = body.subarray(controlLength);
      body = undefined;
      header = Buffer.alloc(8);
      yield { value, bytes };
    }
  }
  if (body || filled !== 0) throw new Error('truncated_core_frame');
}

class LocalCore implements CorePort {
  readonly #closed = new AbortController();
  readonly #pending = new Map<string, (frame: Frame | undefined) => void>();
  #started = false;

  constructor(private readonly socket: TLSSocket, private readonly timeoutMs: number) {
    socket.on('error', () => this.close());
    socket.once('close', () => this.close());
    socket.once('end', () => this.close());
  }

  get signal() { return this.#closed.signal; }

  start(dispatch: (command: CoreCommand) => Promise<void>) {
    if (this.#started) throw new Error('core_peer_already_started');
    this.#started = true;
    void this.#read(dispatch).catch(() => this.close());
  }

  async #read(dispatch: (command: CoreCommand) => Promise<void>) {
    for await (const frame of readFrames(this.socket)) {
      if (this.signal.aborted) return;
      const { value, bytes } = frame;
      if (record(value) && value.kind === 'response' && typeof value.id === 'string' && typeof value.ok === 'boolean') {
        this.#pending.get(value.id)?.(value.ok ? { value: value.value, bytes } : undefined);
      } else if (bytes.length === 0 && ((validateEnvelope(value) && value.kind === 'send') || groupCommand(value))) {
        void dispatch(value).catch(() => this.close());
      } else {
        throw new Error('invalid_core_frame');
      }
    }
    this.close();
  }

  /** Media frames go one at a time, each once the socket has taken the one before. */
  #mediaTurn: Promise<void> = Promise.resolve();

  async #drained() {
    while (!this.signal.aborted && this.socket.writableNeedDrain) {
      await once(this.socket, 'drain', { signal: this.signal }).catch(() => {});
    }
  }

  async request(method: string, value: unknown, bytes?: Buffer, signal?: AbortSignal): Promise<Frame> {
    if (!bytes) return this.#request(method, value);
    const turn = this.#mediaTurn.then(() => this.#drained());
    let sent = () => {};
    this.#mediaTurn = new Promise(resolve => { sent = resolve; });
    try {
      await turn;
      // The caller may have given up while an earlier file was on its way.
      signal?.throwIfAborted();
      return this.#request(method, value, bytes);
    } finally {
      sent();
    }
  }

  #write(value: unknown, bytes: Buffer = Buffer.alloc(0)) {
    if (this.signal.aborted) throw new Error('core_peer_closed');
    const control = Buffer.from(JSON.stringify(value));
    if (control.length > MAX_CONTROL_BYTES || bytes.length > MAX_MEDIA_BYTES ||
        this.socket.writableLength + bytes.length + control.length > MAX_MEDIA_BYTES + MAX_CONTROL_BYTES) {
      throw new Error('core_frame_limit');
    }
    const header = Buffer.alloc(8);
    header.writeUInt32BE(control.length);
    header.writeUInt32BE(bytes.length, 4);
    this.socket.cork();
    try {
      this.socket.write(header);
      this.socket.write(control);
      if (bytes.length) this.socket.write(bytes);
    } finally {
      this.socket.uncork();
    }
  }

  #request(method: string, value: unknown, bytes?: Buffer): Promise<Frame> {
    const id = randomUUID();
    return new Promise((resolve, reject) => {
      const finish = (frame: Frame | undefined) => {
        this.#pending.delete(id);
        clearTimeout(timer);
        if (frame) resolve(frame);
        else reject(new Error('core_request_incomplete'));
      };
      const timer = setTimeout(() => finish(undefined), this.timeoutMs);
      this.#pending.set(id, finish);
      try {
        this.#write({ kind: 'request', id, method, value }, bytes);
      } catch {
        finish(undefined);
      }
    });
  }

  report(value: unknown) { this.#write(value); }

  close() {
    this.#closed.abort();
    for (const finish of this.#pending.values()) finish(undefined);
    this.socket.destroy();
  }
}

export async function connectCore(identity: CoreIdentity, timeoutMs: number) {
  if (!isAbsolute(identity.socketPath) || !identity.serverName || !identity.ca || !identity.cert || !identity.key ||
      !/^(?:[0-9A-F]{2}:){31}[0-9A-F]{2}$/.test(identity.fingerprint256)) {
    throw new Error('invalid_core_identity');
  }
  const socket = connect({
    path: identity.socketPath,
    servername: identity.serverName,
    ca: identity.ca,
    cert: identity.cert,
    key: identity.key,
    minVersion: 'TLSv1.3',
    rejectUnauthorized: true,
  });
  return new Promise<LocalCore>((resolve, reject) => {
    const timer = setTimeout(refuse, timeoutMs);
    function refuse() {
      clearTimeout(timer);
      socket.destroy();
      reject(new Error('core_peer_not_authenticated'));
    }
    socket.once('error', refuse);
    socket.once('close', refuse);
    socket.once('secureConnect', () => {
      if (!socket.authorized || socket.getPeerCertificate().fingerprint256 !== identity.fingerprint256) {
        refuse();
        return;
      }
      clearTimeout(timer);
      socket.off('error', refuse);
      socket.off('close', refuse);
      resolve(new LocalCore(socket, timeoutMs));
    });
  });
}
