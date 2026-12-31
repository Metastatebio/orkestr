import assert from 'node:assert/strict';
import { once } from 'node:events';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import test from 'node:test';
import puppeteer from 'puppeteer';

const assets = new URL('../../assets/owner/whatsapp-device-link/', import.meta.url);
const api = '/api/v2/whatsapp-device-link';
const csrf = 'fixture-browser-csrf';
const first = '1'.repeat(32);
const second = '2'.repeat(32);
const code = 'TEST-1234';
const svg = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path d="M3 3h7v7H3z"/></svg>';

async function browserPage(t) {
  const browser = await puppeteer.launch({ headless: true, args: ['--no-sandbox'] });
  t.after(() => browser.close());
  return browser.newPage();
}

async function fixture(t) {
  const [html, script] = await Promise.all(['page.html', 'page.js'].map((file) => readFile(new URL(file, assets))));
  const state = {
    phase: 'restricted', authenticated: false, qrTime: Date.now(),
    writes: [], qrRequests: [], attempt: first, busyAbort: false, hold: new Map(),
  };
  const server = createServer((request, response) => {
    const json = (body, status = 200) => response.writeHead(status, {
      'content-type': 'application/json',
      'cache-control': 'no-store',
    }).end(JSON.stringify(body));
    if (request.url === api) {
      response.writeHead(200, { 'content-type': 'text/html',
        'content-security-policy': "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self'; img-src blob:" }).end(html);
    } else if (request.url === `${api}/page.js`) {
      response.writeHead(200, { 'content-type': 'text/javascript' }).end(script);
    } else if (request.url === '/api/v2/browser/session') {
      json({ csrf_token: csrf });
    } else if (request.url === `${api}/bridges`) {
      json({ bridges: [{ id: 'fixture', label: 'Fixture', pair_code: true },
        { id: 'other', label: 'Other', pair_code: false, manual_start: true }] });
    } else if (request.url.startsWith(`${api}/`)) {
      const [, bridge, op] = request.url.slice(api.length).split('/');
      const attempt = request.headers['x-orkestr-relink-attempt'];
      const handle = () => {
        if (op === 'status') {
          if (state.statusError) return json({ message: 'Status unavailable' }, 503);
          const phase = bridge === 'fixture' ? state.phase : 'restricted';
          return json({ phase, attempt: phase === 'restricted' ? null : state.attempt,
            authenticated: state.authenticated, ready: state.authenticated, active: true, health_known: bridge === 'fixture',
            qr_available: phase === 'linking' && !state.authenticated });
        }
        if (op !== 'start' && attempt !== state.attempt) {
          return json({ code: 'attempt_changed' }, 409);
        }
        if (op === 'qr') {
          state.qrRequests.push(attempt);
          return response.writeHead(200, { 'content-type': 'image/svg+xml', 'cache-control': 'no-store',
            'x-qr-generated-at-ms': state.qrTime }).end(svg);
        }
        if (request.headers['x-orkestr-csrf'] !== csrf) return response.writeHead(403).end();
        state.writes.push([op, attempt]);
        if (op === 'abort' && state.busyAbort) {
          state.busyAbort = false;
          return json({ code: 'busy' }, 409);
        }
        if (op === 'pair-code') return json({ code });
        state.phase = op === 'start' ? 'linking' : 'restricted';
        return response.writeHead(204).end();
      };
      const held = state.hold.get(op);
      if (held) {
        state.hold.delete(op);
        // Deliver the old response even if server state changes before release.
        if (op === 'qr') return held(() => {
          response.writeHead(200, { 'content-type': 'image/svg+xml', 'x-qr-generated-at-ms': state.qrTime }).end(svg);
        });
        if (op === 'pair-code') return held(() => json({ code }));
        return held(handle);
      }
      return handle();
    } else {
      response.writeHead(404).end();
    }
  }).listen(0, '127.0.0.1');
  t.after(() => server.close());
  await once(server, 'listening');
  state.url = `http://127.0.0.1:${server.address().port}${api}`;
  state.next = (op) => new Promise((resolve) => state.hold.set(op, resolve));
  return state;
}

async function startLink(page) {
  await page.waitForSelector('#start:enabled');
  await page.click('#start');
  await page.waitForFunction(() => !document.querySelector('#qr').hidden
    && document.querySelector('#image').naturalWidth > 0);
}

async function assertCleared(page) {
  assert.deepEqual(await page.evaluate(() => [
    document.querySelector('#qr').hidden,
    document.querySelector('#image').getAttribute('src'),
    document.querySelector('#code').hidden,
    document.querySelector('#code').textContent,
  ]), [true, null, true, '']);
}

test('device link presents refreshed QR, pairing fallback, Abort and automatic finish', { timeout: 25000 }, async (t) => {
  const state = await fixture(t);
  const page = await browserPage(t);
  await page.goto(state.url);
  await startLink(page);
  assert.match(await page.$eval('#age', (element) => element.textContent), /QR age: \d+ s/);
  const oldSrc = await page.$eval('#image', (image) => image.src);
  state.qrTime = Date.now();
  await page.waitForFunction((previous) => document.querySelector('#image').src !== previous
    && document.querySelector('#image').naturalWidth > 0, {}, oldSrc);
  assert.ok(state.qrRequests.length >= 2 && state.qrRequests.every((id) => id === first));

  await page.click('#pair');
  await page.waitForFunction((value) => document.querySelector('#code').textContent === value, {}, code);
  await page.click('#abort');
  await page.waitForSelector('#start:enabled');
  await assertCleared(page);

  state.attempt = second;
  await startLink(page);
  state.authenticated = true;
  await page.waitForFunction(() => document.querySelector('#status').textContent === 'WhatsApp is linked and ready.');
  assert.deepEqual(state.writes, [
    ['start', undefined], ['pair-code', first], ['abort', first], ['start', undefined], ['finish', second],
  ]);
  await assertCleared(page);
});

test('Abort interrupts a slow poll and retries with the original attempt', { timeout: 18000 }, async (t) => {
  const state = await fixture(t);
  const page = await browserPage(t);
  await page.goto(state.url);
  await startLink(page);
  const release = await state.next('status');
  state.busyAbort = true;
  await page.click('#abort');
  await page.waitForFunction(() => document.querySelector('#status').textContent === 'Aborting device linking…');
  await page.waitForSelector('#start:enabled');
  release();
  assert.deepEqual(state.writes, [['start', undefined], ['abort', first], ['abort', first]]);
  await assertCleared(page);
});

test('a new attempt on the same bridge clears its previous pairing code', { timeout: 18000 }, async (t) => {
  const state = await fixture(t);
  const page = await browserPage(t);
  await page.goto(state.url);
  await startLink(page);
  await page.click('#pair');
  await page.waitForFunction((value) => document.querySelector('#code').textContent === value, {}, code);
  state.attempt = second;
  state.qrTime = Date.now();
  await page.waitForFunction(() => document.querySelector('#code').textContent === '');
  assert.equal(await page.$eval('#code', (element) => element.hidden), true);
});

test('the primary worker can re-link with unknown health after owner confirmation', { timeout: 18000 }, async (t) => {
  const state = await fixture(t);
  const page = await browserPage(t);
  await page.goto(state.url);
  await page.waitForSelector('#start:enabled');
  await page.select('#bridge', 'other');
  await page.waitForFunction(() => document.querySelector('#status').textContent === 'The WhatsApp worker is running.');
  const dialog = new Promise((resolve) => page.once('dialog', resolve));
  const click = page.click('#start');
  const prompt = await dialog;
  assert.match(prompt.message(), /temporarily stops its WhatsApp worker/);
  await prompt.dismiss();
  await click;
  assert.deepEqual(state.writes, []);
});

test('a failed poll clears displayed QR and pairing code', { timeout: 18000 }, async (t) => {
  const state = await fixture(t);
  const page = await browserPage(t);
  await page.goto(state.url);
  await startLink(page);
  await page.click('#pair');
  await page.waitForFunction((value) => document.querySelector('#code').textContent === value, {}, code);
  state.statusError = true;
  await page.waitForFunction(() => document.querySelector('#error').textContent === 'Status unavailable');
  await assertCleared(page);
});

for (const [event, endpoint] of [['pagehide', 'qr'], ['sign-out', 'pair-code'], ['bridge change', 'qr']]) {
  test(`late ${endpoint} is discarded after ${event}`, { timeout: 18000 }, async (t) => {
    const state = await fixture(t);
    const page = await browserPage(t);
    // Allow a response despite client cancellation and verify it was read.
    await page.evaluateOnNewDocument((op) => {
      const fetchOriginal = window.fetch;
      window.fetch = async (path, options) => {
        if (!path.endsWith(`/${op}`)) return fetchOriginal(path, options);
        const response = await fetchOriginal(path, { ...options, signal: undefined });
        window.lastLinkResponse = (window.lastLinkResponse || 0) + 1;
        return response;
      };
    }, endpoint);
    await page.goto(state.url);
    await startLink(page);
    const held = state.next(endpoint);
    if (endpoint === 'pair-code') await page.click('#pair');
    const release = await held;
    const before = await page.evaluate(() => window.lastLinkResponse || 0);
    if (event === 'pagehide') {
      await page.evaluate(() => window.dispatchEvent(new PageTransitionEvent('pagehide')));
    } else if (event === 'sign-out') {
      const other = await page.browser().newPage();
      await other.goto(state.url);
      await other.evaluate(() => localStorage.setItem('orkestr:browser-sign-out', 'signed-out'));
      // Puppeteer's waitForFunction polls on animation frames, which can pause in a background tab.
      await page.bringToFront();
      await page.waitForFunction(() => document.querySelector('#status').textContent.startsWith('Sign in'));
    } else {
      await page.select('#bridge', 'other');
    }
    release();
    await page.waitForFunction((prior) => window.lastLinkResponse > prior, {}, before);
    await assertCleared(page);
  });
}

const realCore = process.env.ORKESTR_DEVICE_LINK_FIXTURE_URL;
test('real Core browser login and navigation from the Settings link', { skip: !realCore, timeout: 18000 }, async (t) => {
  const page = await browserPage(t);
  assert.equal((await page.goto(realCore + api)).status(), 401);
  await page.goto(realCore + '/#settings');
  const loggedIn = await page.evaluate(async () => {
    const response = await fetch('/api/v2/browser/session', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ username: 'owner', password: 'fixture-owner-password' }),
    });
    return response.status;
  });
  assert.equal(loggedIn, 200);
  const scriptResponse = page.waitForResponse((response) => response.url().endsWith(`${api}/page.js`));
  await Promise.all([page.waitForNavigation(), page.click('a')]);
  assert.equal((await scriptResponse).status(), 200);
  await page.waitForFunction(() => document.querySelector('#status')?.textContent === 'Waiting for you to scan the QR…');
  assert.equal(page.url(), realCore + api);
});
