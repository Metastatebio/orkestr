import assert from 'node:assert/strict';
import { once } from 'node:events';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import test from 'node:test';
import puppeteer from 'puppeteer';

const assets = new URL('../../server/src/whatsapp/device_link/', import.meta.url);
const pageUrl = '/settings/whatsapp-device-link';
const api = '/api/v2/whatsapp-device-link';
const csrf = 'fixture-browser-csrf';
const svg = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path d="M3 3h7v7H3z"/></svg>';

test('device link presents refreshed QR, pairing fallback, Abort and automatic finish', { timeout: 25000 }, async (t) => {
  const [html, script] = await Promise.all(['page.html', 'page.js'].map((file) => readFile(new URL(file, assets))));
  let phase = 'restricted';
  let authenticated = false;
  let qrTime = Date.now();
  const writes = [];
  const qrRequests = [];
  const server = createServer((request, response) => {
    const json = (body) => response.writeHead(200, {
      'content-type': 'application/json',
      'cache-control': 'no-store',
    }).end(JSON.stringify(body));
    if (request.url === pageUrl) {
      response.writeHead(200, { 'content-type': 'text/html',
        'content-security-policy': "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self'; img-src blob:" }).end(html);
    } else if (request.url === `${pageUrl}/page.js`) {
      response.writeHead(200, { 'content-type': 'text/javascript' }).end(script);
    } else if (request.url === '/api/v2/browser/session') {
      json({ csrf_token: csrf });
    } else if (request.url === `${api}/bridges`) {
      json({ bridges: [{ id: 'fixture', label: 'Fixture', pair_code: true }] });
    } else if (request.url === `${api}/fixture/status`) {
      json({ phase, authenticated, ready: authenticated, active: true, health_known: true,
        qr_available: phase === 'linking' && !authenticated });
    } else if (request.url === `${api}/fixture/qr`) {
      qrRequests.push(request.headers['cache-control']);
      response.writeHead(200, { 'content-type': 'image/svg+xml', 'cache-control': 'no-store',
        'x-qr-generated-at-ms': qrTime }).end(svg);
    } else if (request.url.startsWith(`${api}/fixture/`) && request.method === 'POST') {
      if (request.headers['x-orkestr-csrf'] !== csrf) {
        response.writeHead(403).end();
        return;
      }
      const op = request.url.split('/').at(-1);
      writes.push(op);
      if (op === 'pair-code') {
        json({ code: 'TEST-1234' });
      } else {
        phase = op === 'start' ? 'linking' : 'restricted';
        response.writeHead(204).end();
      }
    } else {
      response.writeHead(404).end();
    }
  }).listen(0, '127.0.0.1');
  t.after(() => server.close());
  await once(server, 'listening');

  const browser = await puppeteer.launch({ headless: true, args: ['--no-sandbox'] });
  t.after(() => browser.close());
  const page = await browser.newPage();
  const base = `http://127.0.0.1:${server.address().port}`;
  await page.goto(base + pageUrl);
  await page.waitForSelector('#start:enabled');
  await page.click('#start');
  await page.waitForFunction(() => !document.querySelector('#qr').hidden
    && document.querySelector('#image').naturalWidth > 0);
  assert.match(await page.$eval('#age', (element) => element.textContent), /QR age: \d+ s/);
  const oldSrc = await page.$eval('#image', (image) => image.src);
  qrTime = Date.now();
  await page.waitForFunction((previous) => document.querySelector('#image').src !== previous
    && document.querySelector('#image').naturalWidth > 0, {}, oldSrc);
  assert.ok(qrRequests.length >= 2 && qrRequests.every((header) => header === 'no-cache'));

  await page.click('#pair');
  await page.waitForFunction(() => document.querySelector('#code').textContent === 'TEST-1234');
  await page.click('#abort');
  await page.waitForSelector('#start:enabled');
  assert.equal(await page.$eval('#qr', (element) => element.hidden), true);
  assert.equal(await page.$eval('#code', (element) => element.textContent), '');

  await page.click('#start');
  await page.waitForFunction(() => !document.querySelector('#qr').hidden);
  authenticated = true;
  await page.waitForFunction(() => document.querySelector('#status').textContent === 'WhatsApp is linked and ready.');
  assert.deepEqual(writes, ['start', 'pair-code', 'abort', 'start', 'finish']);
  assert.equal(await page.$eval('#qr', (element) => element.hidden), true);
});
