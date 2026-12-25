// Chromium against a fresh Core and a synthetic client on separate loopback sites.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as pause } from 'node:timers/promises';
import puppeteer from 'puppeteer';

assert.equal(process.env.CI, 'true', 'Run only in an isolated test environment');
const home = await mkdtemp(join(tmpdir(), 'orkestr-mcp-oauth-browser-'));
const bootstrap = 'synthetic-browser-bootstrap-000000000000';
const credentials = JSON.stringify({ username: 'fixture-owner', password: 'synthetic-browser-password' });
const verifier = 'synthetic-pkce-verifier-ABCDEFGHIJKLMNOPQRSTUVWXYZ';
let authorize, callback, core, browser;
const client = createServer((request, response) => {
  const url = new URL(request.url, 'http://127.0.0.1');
  if (url.pathname === '/') {
    response.writeHead(200, { 'Content-Type': 'text/html' }).end('<a href="/start">Connect</a>');
  } else if (url.pathname === '/start') {
    response.writeHead(302, { Location: authorize }).end();
  } else if (url.pathname === '/callback') {
    callback = {
      params: url.searchParams,
      method: request.method,
      hasCookie: Boolean(request.headers.cookie),
      hasReferrer: Boolean(request.headers.referer),
    };
    response.end('Synthetic callback');
  } else {
    response.writeHead(404).end();
  }
});

async function listen(server) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server.address().port;
}

async function close(server) {
  await new Promise((resolve, reject) => server.close(error => error ? reject(error) : resolve()));
}

try {
  const clientOrigin = `http://127.0.0.1:${await listen(client)}`;
  const redirect = `${clientOrigin}/callback`;
  const reservation = createServer();
  const port = await listen(reservation);
  const origin = `http://localhost:${port}`;
  await writeFile(join(home, 'mcp-oauth.json'), JSON.stringify({ allow_loopback: true }), { mode: 0o600 });
  await close(reservation);
  core = spawn(process.env.V2_SERVER, [], { env: {
    PATH: process.env.PATH, LANG: 'C.UTF-8', ORKESTR_V2_HOME: home,
    ORKESTR_V2_BIND: `127.0.0.1:${port}`, ORKESTR_V2_ORIGIN: origin,
    ORKESTR_V2_BOOTSTRAP_TOKEN: bootstrap,
  }, stdio: 'ignore' });
  for (let attempt = 0; ; attempt++) {
    assert.equal(core.exitCode, null, 'Synthetic Core exited');
    const health = await fetch(`${origin}/api/v2/health`).catch(() => null);
    if (health?.ok) break;
    assert.ok(attempt < 100, 'Synthetic Core readiness timeout');
    await pause(100);
  }

  const setup = await fetch(`${origin}/api/v2/setup`, {
    method: 'POST', headers: { 'Content-Type': 'application/json', 'x-orkestr-bootstrap': bootstrap },
    body: credentials,
  });
  assert.equal(setup.status, 201);
  const registration = await fetch(`${origin}/mcp-oauth/register`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ client_name: 'Synthetic client', redirect_uris: [redirect], token_endpoint_auth_method: 'none' }),
  });
  assert.equal(registration.status, 201);
  const { client_id: clientId } = await registration.json();
  const resource = `${origin}/mcp`;
  const request = new URLSearchParams({
    client_id: clientId, response_type: 'code', redirect_uri: redirect, state: 'fixture-state',
    code_challenge_method: 'S256', code_challenge: createHash('sha256').update(verifier).digest('base64url'),
    resource,
  });
  authorize = `${origin}/mcp-oauth/authorize?${request}`;

  browser = await puppeteer.launch({ headless: true, args: ['--no-sandbox'] });
  const page = await browser.newPage();
  await page.goto(`${origin}/api/v2/health`);
  const login = await page.evaluate(async body => (await fetch('/api/v2/browser/session', {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body,
  })).status, credentials);
  assert.equal(login, 200);
  assert.ok((await browser.cookies()).some(cookie => cookie.name === 'orkestr_v2_session' && cookie.sameSite === 'Strict'));

  async function clickAndNavigate(selector) {
    const [response] = await Promise.all([page.waitForNavigation(), page.click(selector)]);
    return response;
  }
  for (const decision of ['deny', 'approve']) {
    callback = undefined;
    await page.goto(clientOrigin);
    assert.equal(new URL((await clickAndNavigate('a')).url()).pathname, '/mcp-oauth/authorize');
    const consent = await clickAndNavigate('a');
    assert.equal(new URL(consent.url()).pathname, '/api/v2/mcp-oauth/authorize');
    assert.equal(consent.status(), 200);
    assert.equal(consent.headers()['content-security-policy'].split('; ').at(-1), `form-action 'self' ${clientOrigin}`);
    const completed = await clickAndNavigate(`button[value="${decision}"]`);
    assert.equal(completed.status(), 200);
    assert.deepEqual([callback.method, callback.hasCookie, callback.hasReferrer], ['GET', false, false]);
    assert.equal(callback.params.get('state'), 'fixture-state');
    if (decision === 'deny') {
      assert.deepEqual([...callback.params.keys()].sort(), ['error', 'state']);
      assert.equal(callback.params.get('error'), 'access_denied');
    } else {
      assert.deepEqual([...callback.params.keys()].sort(), ['code', 'iss', 'state']);
      assert.equal(callback.params.get('iss'), origin);
      const exchange = await fetch(`${origin}/mcp-oauth/token`, {
        method: 'POST', body: new URLSearchParams({
          grant_type: 'authorization_code', client_id: clientId, code: callback.params.get('code'),
          redirect_uri: redirect, code_verifier: verifier, resource,
        }),
      });
      assert.equal(exchange.status, 200);
      const tokens = await exchange.json();
      assert.ok(tokens.access_token && tokens.refresh_token, 'Synthetic code exchange issued both tokens');
    }
  }

  await page.goto(`${origin}/api/v2/mcp-oauth/connections`);
  await page.click('summary');
  for (const [name, value] of Object.entries(JSON.parse(credentials))) await page.type(`input[name="${name}"]`, value);
  for (const [action, done] of [['renew', 'renewed'], ['revoke', 'revoked']]) {
    const answer = await clickAndNavigate(`form[action$="/${action}"] button`);
    assert.equal(answer.status(), 200, `${action} form of the connections page`);
    assert.equal(new URL(answer.url()).search, `?${done}=1`);
  }
  console.log('PASS: Chromium cross-site authorize, Strict owner session, consent decisions, callback, PKCE exchange, Renew and Disconnect');
} finally {
  if (browser) await browser.close();
  if (core?.pid && core.exitCode === null && core.signalCode === null) {
    const exited = once(core, 'exit');
    core.kill('SIGTERM');
    await exited;
  }
  if (client.listening) await close(client);
  await rm(home, { recursive: true, force: true });
}
