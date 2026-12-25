// Synthetic Core endpoint and TLS identities for launcher tests. No real accounts or keys.
import { execFileSync } from 'node:child_process';
import { X509Certificate } from 'node:crypto';
import { EventEmitter, once } from 'node:events';
import { chmod, mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createServer, type TLSSocket } from 'node:tls';
import type { TestContext } from 'node:test';
import type { CorePort } from '../src/core-peer.mjs';
import { record } from '../src/wire.mjs';

export const serverName = 'core.whatsapp.example.invalid';

export async function temporaryDirectory(t: TestContext, prefix = 'orkestr-wa-leaf-') {
  const directory = await mkdtemp(join(tmpdir(), prefix));
  t.after(() => rm(directory, { recursive: true, force: true }));
  return directory;
}

/** Writes a throwaway CA, Core server and leaf client identity into `directory`. */
export async function syntheticTls(directory: string) {
  const openssl = (...args: string[]) => execFileSync('openssl', args, { cwd: directory, stdio: 'ignore' });
  openssl('req', '-new', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes',
    '-days', '1', '-subj', '/CN=Synthetic CA', '-keyout', 'ca.key', '-out', 'ca.pem');
  for (const [service, name] of [['core', serverName], ['leaf', 'leaf.example.invalid']] as const) {
    openssl('req', '-new', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes',
      '-subj', `/CN=${name}`, '-addext', `subjectAltName=DNS:${name}`, '-keyout', `${service}.key`, '-out', `${service}.csr`);
    openssl('x509', '-req', '-in', `${service}.csr`, '-CA', 'ca.pem', '-CAkey', 'ca.key', '-CAcreateserial',
      '-copy_extensions', 'copy', '-days', '1', '-out', `${service}.pem`);
  }
  for (const key of ['ca.key', 'core.key', 'leaf.key']) await chmod(join(directory, key), 0o600);
  const coreCert = await readFile(join(directory, 'core.pem'));
  return {
    ca: join(directory, 'ca.pem'), coreCert: join(directory, 'core.pem'), coreKey: join(directory, 'core.key'),
    leafCert: join(directory, 'leaf.pem'), leafKey: join(directory, 'leaf.key'),
    coreFingerprint: new X509Certificate(coreCert).fingerprint256,
  };
}

export function frame(value: unknown, bytes: Buffer = Buffer.alloc(0)) {
  const control = Buffer.from(JSON.stringify(value));
  const lengths = Buffer.alloc(8);
  lengths.writeUInt32BE(control.length);
  lengths.writeUInt32BE(bytes.length, 4);
  return Buffer.concat([lengths, control, bytes]);
}

export interface CoreConnection {
  socket: TLSSocket;
  epoch?: string;
  requests: { method: string; value: Record<string, unknown> }[];
  reports: Record<string, unknown>[];
}

/**
 * Grants increasing epochs, routes every authored inbound message and returns
 * an admitted receipt once the event's completion has arrived.
 */
export class FakeCore extends EventEmitter {
  readonly connections: CoreConnection[] = [];
  readonly completed = new Set<string>();
  readonly heldForMedia = new Set<string>();
  mediaLimits: unknown = null;
  readonly #sequences = new Map<string, string>();
  #epoch = 0;

  constructor(readonly events: string[]) { super(); }

  /** An in-process connection for tests of the transport's inbound path. */
  port() {
    const controller = new AbortController();
    const requests: CoreConnection['requests'] = [];
    const reports: CoreConnection['reports'] = [];
    const port: CorePort = {
      signal: controller.signal,
      request: async (method, value) => {
        controller.signal.throwIfAborted();
        if (method !== 'observe_inbound' || !record(value)) throw new Error('unexpected_core_request');
        requests.push({ method, value });
        return { value: this.#observe(value), bytes: Buffer.alloc(0) };
      },
      report: value => {
        controller.signal.throwIfAborted();
        if (!record(value)) throw new Error('invalid_core_report');
        reports.push(value);
        this.#complete(value);
      },
      close: () => controller.abort(),
    };
    return { port, requests, reports };
  }

  static async start(t: TestContext, directory: string, tls: Awaited<ReturnType<typeof syntheticTls>>, events: string[]) {
    const core = new FakeCore(events);
    const [ca, cert, key] = await Promise.all([tls.ca, tls.coreCert, tls.coreKey].map(path => readFile(path)));
    const server = createServer({ cert, key, ca, minVersion: 'TLSv1.3', requestCert: true, rejectUnauthorized: true });
    server.on('secureConnection', socket => core.#accept(socket));
    const socketPath = join(directory, 'core.sock');
    server.listen(socketPath);
    await once(server, 'listening');
    t.after(async () => {
      for (const { socket } of core.connections) socket.destroy();
      server.close();
      await once(server, 'close');
    });
    return { core, socketPath };
  }

  #accept(socket: TLSSocket) {
    const connection: CoreConnection = { socket, requests: [], reports: [] };
    this.connections.push(connection);
    socket.on('error', () => {});
    let pending = Buffer.alloc(0);
    socket.on('data', chunk => {
      pending = Buffer.concat([pending, chunk]);
      while (pending.length >= 8) {
        const control = pending.readUInt32BE();
        const length = 8 + control + pending.readUInt32BE(4);
        if (pending.length < length) return;
        const value: unknown = JSON.parse(pending.subarray(8, 8 + control).toString());
        pending = pending.subarray(length);
        if (record(value)) this.#receive(connection, value);
      }
    });
  }

  #receive(connection: CoreConnection, value: Record<string, unknown>) {
    if (value.kind !== 'request') {
      connection.reports.push(value);
      this.#complete(value);
      this.emit(value.kind === 'provider_ack' ? 'ack' : 'report', value, connection);
      return;
    }
    const { id, method } = value;
    const request = record(value.value) ? value.value : {};
    connection.requests.push({ method: String(method), value: request });
    this.emit('request', method, connection);
    let result: unknown;
    if (method === 'grant_session') {
      connection.epoch = String(++this.#epoch);
      this.events.push(`grant:${connection.epoch}`);
      result = { account_id: request.account_id, session_epoch: connection.epoch };
    } else if (method === 'observe_inbound') {
      result = this.#observe(request);
    } else {
      connection.socket.write(frame({ kind: 'response', id, ok: false }));
      return;
    }
    connection.socket.write(frame({ kind: 'response', id, ok: true, value: result }));
  }

  #complete(report: Record<string, unknown>) {
    if (report.kind === 'inbound_event' && typeof report.event_id === 'string') this.completed.add(report.event_id);
  }

  #observe(request: Record<string, unknown>) {
    if (request.from_me !== false || typeof request.sender_id !== 'string' || typeof request.event_id !== 'string') return null;
    const eventId = request.event_id;
    if (request.replay_only && !this.#sequences.has(eventId)) return null;
    const sequence = this.#sequences.get(eventId) ?? String(this.#sequences.size + 1);
    this.#sequences.set(eventId, sequence);
    const scope = { account_id: request.account_id, chat_id: request.chat_id, chat_kind: request.chat_kind, binding_id: 'synthetic-binding' };
    const receipt = this.completed.has(eventId)
      ? { event_id: eventId, sequence, disposition: { state: 'admitted', event_id: eventId, message_id: `message-${sequence}` } }
      : this.heldForMedia.has(eventId) ? { event_id: eventId, sequence, disposition: { state: 'held', reason: 'media_pending' } } : null;
    return { scope, sequence, media_limits: this.mediaLimits, receipt };
  }

  /** A reservation that an earlier session left without a completion. */
  reserve(eventId: string) { this.#sequences.set(eventId, String(this.#sequences.size + 1)); }

  /** Resolves after the leaf closed the connection and every frame it wrote was read. */
  async drained(connection: CoreConnection) {
    if (!connection.socket.closed) await once(connection.socket, 'close');
  }

  send(connection: CoreConnection, value: unknown) { connection.socket.write(frame(value)); }

  observed(connection: CoreConnection) {
    return connection.requests.filter(r => r.method === 'observe_inbound').map(r => r.value);
  }

  inboundEvents(connection: CoreConnection) {
    return connection.reports.filter(r => r.kind === 'inbound_event');
  }
}
