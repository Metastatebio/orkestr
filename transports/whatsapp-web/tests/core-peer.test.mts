import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { X509Certificate } from 'node:crypto';
import { EventEmitter, once } from 'node:events';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createServer, type TLSSocket } from 'node:tls';
import { test, type TestContext } from 'node:test';
import whatsapp from 'whatsapp-web.js';
import { connectCore, type CoreIdentity } from '../src/core-peer.mjs';
import { openWhatsAppWeb } from '../src/index.mjs';

function frame(value: unknown, bytes: Buffer = Buffer.alloc(0)) {
  const control = Buffer.from(JSON.stringify(value));
  const lengths = Buffer.alloc(8);
  lengths.writeUInt32BE(control.length);
  lengths.writeUInt32BE(bytes.length, 4);
  return Buffer.concat([lengths, control, bytes]);
}

async function coreEndpoint(t: TestContext) {
  const dir = await mkdtemp(join(tmpdir(), 'orkestr-wa-'));
  t.after(() => rm(dir, { recursive: true }));
  const serverName = 'core.example.invalid';
  const sockets = new Set<TLSSocket>();
  const openssl = (...args: string[]) => execFileSync('openssl', args, { cwd: dir, stdio: 'ignore' });
  openssl('req', '-new', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes',
    '-days', '1', '-subj', '/CN=Fixture CA', '-keyout', 'ca.key', '-out', 'ca.pem');
  for (const [service, name] of [['core', serverName], ['leaf', 'leaf.example.invalid']] as const) {
    openssl('req', '-new', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes',
      '-subj', `/CN=${name}`, '-addext', `subjectAltName=DNS:${name}`, '-keyout', `${service}.key`, '-out', `${service}.csr`);
    openssl('x509', '-req', '-in', `${service}.csr`, '-CA', 'ca.pem', '-CAkey', 'ca.key', '-CAcreateserial',
      '-copy_extensions', 'copy', '-days', '1', '-out', `${service}.pem`);
  }
  const [ca, coreCert, coreKey, leafCert, leafKey] = await Promise.all(
    ['ca.pem', 'core.pem', 'core.key', 'leaf.pem', 'leaf.key'].map(file => readFile(join(dir, file))),
  ) as [Buffer, Buffer, Buffer, Buffer, Buffer];
  const endpoint = createServer({ cert: coreCert, key: coreKey, ca, minVersion: 'TLSv1.3', requestCert: true, rejectUnauthorized: true });
  const socketPath = join(dir, 'core.sock');
  const leafFingerprint = new X509Certificate(leafCert).fingerprint256;
  endpoint.on('secureConnection', socket => {
    sockets.add(socket);
    socket.on('error', () => {});
    socket.once('close', () => sockets.delete(socket));
    assert.equal(socket.getPeerCertificate().fingerprint256, leafFingerprint);
  });
  endpoint.listen(socketPath);
  await once(endpoint, 'listening');
  t.after(async () => {
    for (const socket of sockets) socket.destroy();
    endpoint.close();
    await once(endpoint, 'close');
  });
  const identity: CoreIdentity = {
    socketPath, serverName, fingerprint256: new X509Certificate(coreCert).fingerprint256, ca, cert: leafCert, key: leafKey,
  };
  return { dir, endpoint, identity, leafFingerprint };
}

test('local mutual TLS binds the service identity and carries bounded frames on that connection', async t => {
  const { endpoint, identity, leafFingerprint } = await coreEndpoint(t);
  let dispatches = 0;
  endpoint.on('secureConnection', socket => {
    let pending: Buffer = Buffer.alloc(0);
    socket.on('data', chunk => {
      pending = Buffer.concat([pending, chunk]);
      if (pending.length < 8 || pending.length < 8 + pending.readUInt32BE()) return;
      assert.equal(pending.readUInt32BE(4), 0);
      const { id, method } = JSON.parse(pending.subarray(8).toString());
      assert.equal(method, 'test_media_bytes');
      const response = frame({ kind: 'response', id, ok: true, value: 'synthetic-content' }, Buffer.from([0, 0xff]));
      socket.write(response.subarray(0, 3));
      socket.write(response.subarray(3));
      socket.write(frame({ kind: 'send', schema_version: 2 }));
    });
  });
  await assert.rejects(connectCore({ ...identity, fingerprint256: leafFingerprint }, 1000), /core_peer_not_authenticated/);
  await assert.rejects(connectCore({ ...identity, serverName: 'wrong.example.invalid' }, 1000), /core_peer_not_authenticated/);
  const peer = await connectCore(identity, 1000);
  const closed = once(peer.signal, 'abort');
  peer.start(async () => { dispatches += 1; });
  assert.deepEqual(await peer.request('test_media_bytes', {}), { value: 'synthetic-content', bytes: Buffer.from([0, 0xff]) });
  await closed;
  assert.equal(dispatches, 0);
});

test('large files wait for the socket instead of being refused', async t => {
  const { endpoint, identity } = await coreEndpoint(t);
  const file = Buffer.alloc(16 * 1024 * 1024);
  endpoint.on('secureConnection', socket => {
    // A slow reader: the first file fills the socket long before it is read.
    socket.pause();
    setTimeout(() => socket.resume(), 200);
    let head: Buffer = Buffer.alloc(0);
    let rest = 0;
    socket.on('data', (chunk: Buffer) => {
      while (chunk.length) {
        const skipped = Math.min(rest, chunk.length);
        rest -= skipped;
        chunk = chunk.subarray(skipped);
        if (!chunk.length) return;
        head = Buffer.concat([head, chunk]);
        chunk = Buffer.alloc(0);
        if (head.length < 8 || head.length < 8 + head.readUInt32BE()) return;
        const end = 8 + head.readUInt32BE();
        const { id, value } = JSON.parse(head.subarray(8, end).toString());
        rest = head.readUInt32BE(4);
        chunk = head.subarray(end);
        head = Buffer.alloc(0);
        socket.write(frame({ kind: 'response', id, ok: true, value }));
      }
    });
  });
  const peer = await connectCore(identity, 20_000);
  peer.start(async () => {});
  const given = AbortSignal.abort(new Error('given_up'));
  const [answers, dropped] = await Promise.all([
    Promise.all([1, 2, 3, 4, 5].map(async index => (await peer.request('stage', index, file)).value)),
    peer.request('stage', 6, file, given).catch(error => error.message),
  ]);
  assert.deepEqual(answers, [1, 2, 3, 4, 5]);
  assert.equal(dropped, 'given_up');
  const closed = once(peer.signal, 'abort');
  peer.close();
  await closed;
});

test('a valid group command is routed and an invalid one closes the connection', async t => {
  const { endpoint, identity } = await coreEndpoint(t);
  const valid = {
    schema_version: 1, kind: 'group_command', account_id: 'synthetic-account', session_epoch: '7', command_id: 'command-1',
    command: {
      type: 'create_group', request_id: 'request-1', title: 'Synthetic new chat',
      participants: ['10000000001@c.us', '10000000002@c.us'], admins: ['10000000001@c.us'],
    },
  };
  const invalid = [
    { ...valid, command: { ...valid.command, title: 'Synthetic new chat ' } },
    { ...valid, command: { ...valid.command, admins: ['10000000009@c.us'] } },
    { ...valid, command: { ...valid.command, participants: ['10000000001@c.us', '10000000001@c.us'] } },
    { ...valid, command: { type: 'group_metadata', chat_id: '120000000000000001@g.us', unexpected: true } },
    { ...valid, session_epoch: 7 },
  ];
  let next: unknown;
  endpoint.on('secureConnection', socket => {
    socket.write(frame(valid));
    socket.write(frame({ ...valid, command_id: 'command-2', command: { type: 'group_metadata', chat_id: '120000000000000001@g.us' } }));
    socket.write(frame(next));
  });
  for (const wire of invalid) {
    next = wire;
    const routed: unknown[] = [];
    const peer = await connectCore(identity, 1000);
    const closed = once(peer.signal, 'abort');
    peer.start(async command => { routed.push(command); });
    await closed;
    assert.deepEqual(routed.map(command => (command as { command_id: string }).command_id), ['command-1', 'command-2'], JSON.stringify(wire));
  }
});

for (const terminalState of ['disconnected', 'authentication_required']) {
  test(`public handle signals ${terminalState} while Core still holds the old grant`, { timeout: 5000 }, async t => {
    const { dir, endpoint, identity } = await coreEndpoint(t);
    const accountId = 'fixture-account';
    let grantSocket: TLSSocket | undefined;
    const reports = new EventEmitter();
    endpoint.on('secureConnection', socket => {
      grantSocket = socket;
      let pending: Buffer = Buffer.alloc(0);
      socket.on('data', chunk => {
        pending = Buffer.concat([pending, chunk]);
        while (pending.length >= 8) {
          const length = pending.readUInt32BE();
          if (pending.length < 8 + length) return;
          assert.equal(pending.readUInt32BE(4), 0);
          const value = JSON.parse(pending.subarray(8, 8 + length).toString());
          pending = pending.subarray(8 + length);
          if (value.kind === 'request') {
            assert.equal(value.method, 'grant_session');
            socket.write(frame({ kind: 'response', id: value.id, ok: true, value: { account_id: accountId, session_epoch: '7' } }));
          } else if (value.kind === 'session' && value.state !== 'connecting') {
            reports.emit('terminal', value.state);
          }
        }
      });
    });

    const browser = Object.assign(new EventEmitter(), { connected: true });
    let client: InstanceType<typeof whatsapp.Client> | undefined;
    t.mock.method(whatsapp.Client.prototype, 'initialize', async function (this: InstanceType<typeof whatsapp.Client>) {
      client = this;
      this.pupBrowser = browser as unknown as NonNullable<typeof this.pupBrowser>;
    });
    const destroy = t.mock.method(whatsapp.Client.prototype, 'destroy', async () => {});
    const handle = await openWhatsAppWeb({
      core: identity, ackCorrelationDirectory: dir, groupJournalDirectory: join(dir, 'group-journal'),
      accountId, ownId: '123@c.us', timeoutMs: 2000,
      profile: { directory: dir, clientId: 'fixture', chromeExecutable: join(dir, 'missing-browser') },
    });
    t.after(() => handle.close());
    assert(client && grantSocket);
    assert.equal(handle.signal.aborted, false);
    const ended = once(handle.signal, 'abort', { signal: AbortSignal.timeout(1000) });
    const terminalReport = once(reports, 'terminal', { signal: AbortSignal.timeout(1000) });
    if (terminalState === 'disconnected') browser.emit('disconnected');
    else client.emit('auth_failure', 'synthetic');
    await ended;
    assert.deepEqual(await terminalReport, [terminalState]);
    assert.equal(grantSocket.destroyed, false);
    const closed = once(grantSocket, 'close');
    await handle.close();
    await closed;
    assert.equal(destroy.mock.callCount(), 1);
  });
}
