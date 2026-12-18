import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { X509Certificate } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createServer, type TLSSocket } from 'node:tls';
import { test } from 'node:test';
import { connectCore, type CoreIdentity } from '../src/core-peer.mjs';

function frame(value: unknown, bytes: Buffer = Buffer.alloc(0)) {
  const control = Buffer.from(JSON.stringify(value));
  const lengths = Buffer.alloc(8);
  lengths.writeUInt32BE(control.length);
  lengths.writeUInt32BE(bytes.length, 4);
  return Buffer.concat([lengths, control, bytes]);
}

test('local mutual TLS binds the service identity and carries bounded frames on that connection', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'orkestr-wa-'));
  const serverName = 'core.example.invalid';
  const sockets = new Set<TLSSocket>();
  const openssl = (...args: string[]) => execFileSync('openssl', args, { cwd: dir, stdio: 'ignore' });
  try {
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
    let dispatches = 0;
    endpoint.on('secureConnection', socket => {
      sockets.add(socket);
      socket.on('error', () => {});
      socket.once('close', () => sockets.delete(socket));
      assert.equal(socket.getPeerCertificate().fingerprint256, new X509Certificate(leafCert).fingerprint256);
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
    endpoint.listen(socketPath);
    await once(endpoint, 'listening');
    try {
      const identity: CoreIdentity = { socketPath, serverName, fingerprint256: new X509Certificate(coreCert).fingerprint256,
        ca, cert: leafCert, key: leafKey };
      await assert.rejects(connectCore({ ...identity, fingerprint256: new X509Certificate(leafCert).fingerprint256 }, 1000),
        /core_peer_not_authenticated/);
      await assert.rejects(connectCore({ ...identity, serverName: 'wrong.example.invalid' }, 1000), /core_peer_not_authenticated/);
      const peer = await connectCore(identity, 1000);
      const closed = once(peer.signal, 'abort');
      peer.start(async () => { dispatches += 1; });
      assert.deepEqual(await peer.request('test_media_bytes', {}), { value: 'synthetic-content', bytes: Buffer.from([0, 0xff]) });
      await closed;
      assert.equal(dispatches, 0);
    } finally {
      for (const socket of sockets) socket.destroy();
      endpoint.close();
      await once(endpoint, 'close');
    }
  } finally {
    await rm(dir, { recursive: true });
  }
});
