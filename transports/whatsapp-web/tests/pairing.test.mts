import assert from 'node:assert/strict';
import { EventEmitter } from 'node:events';
import { access, mkdir, readdir, readFile, stat, writeFile } from 'node:fs/promises';
import { request } from 'node:http';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { test, type TestContext } from 'node:test';
import whatsapp from 'whatsapp-web.js';
import { EXIT_CONFIG, EXIT_OK, EXIT_TEMPFAIL } from '../src/launcher.mjs';
import { PAIR_DIRECTORY_ENV, PAIR_QR, PAIR_SOCKET, qrSvg, runPairing } from '../src/pairing.mjs';
import { syntheticTls, temporaryDirectory } from './harness.mjs';

type Client = InstanceType<typeof whatsapp.Client>;
const ownId = '4900000001@c.us';
// The re-link helper accepts only this shape.
const HELPER_QR = /^<svg xmlns="http:\/\/www\.w3\.org\/2000\/svg" viewBox="0 0 [0-9]{1,3} [0-9]{1,3}" shape-rendering="crispEdges"><path fill="#[fF]{6}" d="M0 0h[0-9]{1,3}v[0-9]{1,3}H0z"\/><path stroke="#000000" d="[MmHh0-9 .-]+"\/><\/svg>\n?$/;

function strategy(client: Client) {
  return (client as unknown as { authStrategy: { beforeBrowserInitialized(): Promise<void>; logout(): Promise<void> } }).authStrategy;
}

async function pairing(t: TestContext, { profile = true, before = async (_directory: string) => {}, mapped = undefined as string | undefined, confirms = true } = {}) {
  const dir = await temporaryDirectory(t, 'orkestr-wa-pair-');
  const tls = await syntheticTls(dir);
  for (const name of ['acks', 'state', 'pair', profile ? 'profile/session-fixture' : 'profile']) {
    await mkdir(join(dir, name), { recursive: true, mode: 0o700 });
  }
  if (profile) await writeFile(join(dir, 'profile/session-fixture/kept'), 'login data');
  const configPath = join(dir, 'leaf.json');
  await writeFile(configPath, JSON.stringify({
    format: 'orkestr-whatsapp-leaf-v1', account_id: 'synthetic-account', own_id: ownId, timeout_ms: 1_000,
    // Nothing listens here: pairing must not need Core.
    core: {
      socket: join(dir, 'no-core.sock'), server_name: 'core.whatsapp.example.invalid',
      server_certificate_sha256: tls.coreFingerprint,
      ca_certificate: tls.ca, client_certificate: tls.leafCert, client_private_key: tls.leafKey,
    },
    profile: { directory: join(dir, 'profile'), client_id: 'fixture', chrome_executable: process.execPath },
    ack_correlation_directory: join(dir, 'acks'),
    recovery: { state_directory: join(dir, 'state'), cut_cursor: null, max_messages_per_chat: 50 },
  }));
  const calls: string[] = [];
  let client: Client | undefined;
  // What the library does when WhatsApp ends the link. Its own LocalAuth deletes the profile here.
  const signOut = async (from: Client) => {
    from.emit('disconnected', 'LOGOUT');
    await strategy(from).logout();
    await strategy(from).beforeBrowserInitialized();
  };
  t.mock.method(whatsapp.Client.prototype, 'initialize', async function (this: Client) {
    // The real check for an existing profile runs here.
    await strategy(this).beforeBrowserInitialized();
    Object.assign(this, {
      pupBrowser: Object.assign(new EventEmitter(), { connected: true }),
      pupPage: {
        evaluate: async (work: () => unknown) => {
          if (work.name !== 'browserLogout') return [mapped];
          calls.push('logout');
          if (confirms) await signOut(this);
          return undefined;
        },
      },
    });
    client = this;
  });
  t.mock.method(whatsapp.Client.prototype, 'destroy', async () => { calls.push('destroy'); });
  t.mock.method(whatsapp.Client.prototype, 'requestPairingCode', async (phone: string) => { calls.push(`code:${phone}`); return 'ABCD1234'; });
  const lines: string[] = [];
  const shutdown = new AbortController();
  t.after(() => shutdown.abort());
  const directory = join(dir, 'pair');
  await before(directory);
  const start = () => runPairing({
    env: { ORKESTR_WA_LEAF_CONFIG: configPath, [PAIR_DIRECTORY_ENV]: directory }, signal: shutdown.signal, log: line => lines.push(line),
  });
  const exit = start();
  return {
    start, signOut, directory, calls, lines, shutdown, exit, qr: join(directory, PAIR_QR),
    ask: (method: string, path: string) => ask(join(directory, PAIR_SOCKET), method, path),
    async client() {
      while (!client) await delay(5);
      return client;
    },
    async scan(wid: string) {
      Object.assign(client!, { info: { wid: { _serialized: wid } } });
      client!.emit('authenticated');
      client!.emit('ready');
    },
    keptProfile: () => readFile(join(dir, 'profile/session-fixture/kept'), 'utf8'),
    recovery: () => readdir(join(dir, 'state')),
  };
}

function ask(socketPath: string, method: string, path: string): Promise<{ status: number | undefined; body: unknown }> {
  return new Promise((resolve, reject) => {
    const sent = request({ socketPath, method, path }, async response => {
      let text = '';
      for await (const part of response) text += part;
      resolve({ status: response.statusCode, body: JSON.parse(text) });
    });
    sent.on('error', reject);
    sent.end(method === 'POST' ? JSON.stringify({ phoneNumber: '4999999999' }) : undefined);
  });
}

const health = (authenticated: boolean, ready: boolean, hasQr: boolean) =>
  ({ status: 200, body: { ok: true, authenticated, ready, hasQr } });

async function until(check: () => Promise<boolean>) {
  for (let i = 0; i < 400; i += 1) {
    if (await check().catch(() => false)) return;
    await delay(10);
  }
  assert.fail('state not reached');
}

test('the configured number links through the QR while Core is down', { timeout: 20_000 }, async t => {
  const pair = await pairing(t);
  const client = await pair.client();
  assert.deepEqual(await pair.ask('GET', '/health'), health(false, false, false));
  assert.equal((await pair.ask('POST', '/api/accounts/main/pair-code')).status, 404);
  client.emit('qr', 'first');
  await until(async () => (await readFile(pair.qr, 'utf8')) === qrSvg('first'));
  client.emit('qr', '2@synthetic-reference,'.repeat(10));
  await until(async () => (await readFile(pair.qr, 'utf8')) !== qrSvg('first'));
  assert.match(await readFile(pair.qr, 'utf8'), HELPER_QR);
  assert.equal((await stat(pair.qr)).mode & 0o777, 0o600);
  assert.deepEqual(await pair.ask('GET', '/health'), health(false, false, true));
  // The code is for the configured number, not for the one in the request.
  assert.deepEqual(await pair.ask('POST', '/api/accounts/main/pair-code'), { status: 200, body: { ok: true, code: 'ABCD1234' } });
  assert.deepEqual(pair.calls, ['code:4900000001']);
  await pair.scan(ownId);
  // A QR that was on its way does not come back.
  client.emit('qr', 'late');
  await until(async () => !await access(pair.qr).then(() => true, () => false));
  await until(async () => pair.lines.includes('whatsapp_pair state=ready'));
  assert.deepEqual(await pair.ask('GET', '/health'), health(true, true, false));
  // A late QR stays hidden.
  client.emit('qr', 'late');
  assert.deepEqual(await pair.ask('GET', '/health'), health(true, true, false));
  pair.shutdown.abort();
  assert.equal(await pair.exit, EXIT_OK);
  await assert.rejects(access(pair.qr));
  assert.deepEqual(pair.calls, ['code:4900000001', 'destroy']);
  assert.equal(await pair.keptProfile(), 'login data');
  assert.deepEqual(await pair.recovery(), []);
  assert(!pair.lines.some(line => /49000|ABCD1234|synthetic-ref/.test(line)), pair.lines.join('\n'));
});

test('the configured number counts in every form WhatsApp uses for it', { timeout: 20_000 }, async t => {
  for (const [wid, mapped] of [
    ['4900000001:17@c.us'], ['4900000001:17@s.whatsapp.net'], ['77000000000001@lid', ownId], ['77000000000001@lid', '4900000001:3@c.us'],
  ] as [string, string?][]) {
    await t.test(`${wid} ${mapped ?? ''}`, async t => {
      const pair = await pairing(t, { mapped });
      await pair.client();
      await pair.scan(wid);
      await until(async () => pair.lines.includes('whatsapp_pair state=ready'));
      assert.deepEqual(await pair.ask('GET', '/health'), health(true, true, false));
      assert.deepEqual(pair.calls, []);
    });
  }
});

test('a number that WhatsApp does not name is neither ready nor signed out', { timeout: 20_000 }, async t => {
  const pair = await pairing(t, { mapped: '77000000000001@lid' });
  await pair.client();
  await pair.scan('77000000000001@lid');
  assert.equal(await pair.exit, EXIT_TEMPFAIL);
  assert.deepEqual(pair.calls, ['destroy']);
  assert(!pair.lines.includes('whatsapp_pair state=ready'));
});

test('another number is signed out again and never reported ready', { timeout: 20_000 }, async t => {
  for (const confirms of [true, false]) {
    await t.test(confirms ? 'confirmed' : 'not confirmed', async t => {
      const pair = await pairing(t, { confirms });
      const client = await pair.client();
      client.emit('qr', 'first');
      await until(async () => !!await stat(pair.qr));
      client.emit('authenticated');
      assert.deepEqual(await pair.ask('GET', '/health'), health(false, false, false));
      await pair.scan('4900000002@c.us');
      assert.equal(await pair.exit, EXIT_CONFIG);
      assert.deepEqual(pair.calls, ['logout', 'destroy']);
      assert.equal(pair.lines.includes('whatsapp_pair wrong_number_signed_out'), confirms);
      assert.equal(pair.lines.some(line => line.includes('wrong_phone_still_linked')), !confirms);
      assert(!pair.lines.includes('whatsapp_pair state=ready'));
      assert.equal(await pair.keptProfile(), 'login data');
    });
  }
});

test('leftovers of a crash do not block, and a second start leaves the first one alone', { timeout: 20_000 }, async t => {
  const pair = await pairing(t, {
    before: async directory => {
      for (const name of [PAIR_SOCKET, PAIR_QR]) await writeFile(join(directory, name), 'old');
      // This process ID exists, but it belongs to another process now.
      await writeFile(join(directory, 'pair.lock'), `${process.pid} 1`);
    },
  });
  (await pair.client()).emit('qr', 'first');
  await until(async () => (await readFile(pair.qr, 'utf8')) === qrSvg('first'));
  assert.equal(await pair.start(), EXIT_TEMPFAIL);
  assert(pair.lines.includes('ALERT whatsapp_pair exit reason=pairing_already_running'));
  assert.deepEqual(await pair.ask('GET', '/health'), health(false, false, true));
  assert.equal(await readFile(pair.qr, 'utf8'), qrSvg('first'));
  pair.shutdown.abort();
  assert.equal(await pair.exit, EXIT_OK);
  assert.deepEqual(await readdir(pair.directory), []);
});

test('it ends by itself after the link', { timeout: 30_000 }, async t => {
  const pair = await pairing(t);
  await pair.client();
  await pair.scan(ownId);
  await until(async () => pair.lines.includes('whatsapp_pair state=ready'));
  await pair.ask('GET', '/health');
  assert.equal(await pair.exit, EXIT_OK);
  assert.deepEqual(pair.calls, ['destroy']);
});

test('a logout during pairing keeps the profile and leads to a new QR', { timeout: 20_000 }, async t => {
  const pair = await pairing(t);
  const client = await pair.client();
  client.emit('authenticated');
  await pair.signOut(client);
  assert.equal(await pair.keptProfile(), 'login data');
  client.emit('qr', 'second');
  await until(async () => !!await stat(pair.qr));
  assert.deepEqual(await pair.ask('GET', '/health'), health(false, false, true));
});

test('a closed browser and a missing profile end the attempt', { timeout: 20_000 }, async t => {
  await t.test('closed browser', async t => {
    const pair = await pairing(t);
    (await pair.client()).emit('disconnected', 'BROWSER_CLOSED');
    assert.equal(await pair.exit, EXIT_TEMPFAIL);
  });
  await t.test('missing profile', async t => {
    const pair = await pairing(t, { profile: false });
    assert.equal(await pair.exit, EXIT_CONFIG);
  });
});
