'use strict';

const api = '/api/v2/whatsapp-device-link';
const get = (id) => document.getElementById(id);
const select = get('bridge');
const start = get('start');
const pair = get('pair');
const abort = get('abort');
const qr = get('qr');
const image = get('image');
const code = get('code');
let csrf;
let bridges = [];
let bridge;
let imageUrl;
let qrTime;
let active = false;
let busy = false;
let stopped = false;
let timer;

function error(message = '') {
  get('error').hidden = !message;
  get('error').textContent = message;
}

function clearCode() {
  code.hidden = true;
  code.textContent = '';
}

function clearQr() {
  qr.hidden = true;
  image.removeAttribute('src');
  if (imageUrl) URL.revokeObjectURL(imageUrl);
  imageUrl = undefined;
  qrTime = undefined;
}

function signedOut() {
  stopped = true;
  clearTimeout(timer);
  clearQr();
  clearCode();
  start.disabled = true;
  pair.hidden = true;
  abort.hidden = true;
  get('status').textContent = 'Sign in to Orkestr to link a device.';
}

async function request(path, method = 'GET') {
  const response = await fetch(path, {
    method,
    cache: 'no-store',
    credentials: 'same-origin',
    headers: method === 'POST' ? { 'x-orkestr-csrf': csrf } : {},
  });
  if (response.status === 401) signedOut();
  if (!response.ok) {
    const body = await response.json().catch(() => ({}));
    throw Object.assign(new Error(body.message || 'The bridge could not be reached.'), {
      status: response.status,
      code: body.code,
    });
  }
  return response;
}

function endpoint(op) {
  return `${api}/${encodeURIComponent(bridge.id)}/${op}`;
}

async function refreshQr() {
  const response = await request(endpoint('qr'));
  const time = Number(response.headers.get('x-qr-generated-at-ms'));
  if (!Number.isSafeInteger(time) || time <= 0) throw new Error('The QR age is unavailable.');
  if (time !== qrTime) {
    const data = await response.blob();
    clearQr();
    imageUrl = URL.createObjectURL(data);
    image.src = imageUrl;
    qrTime = time;
  }
  get('age').textContent = `QR age: ${Math.max(0, Math.floor((Date.now() - time) / 1000))} s`;
  qr.hidden = false;
}

function showStatus(status) {
  active = status.phase !== 'restricted';
  const linking = status.phase === 'linking' && !status.authenticated;
  const labels = {
    starting: 'Preparing the bridge…',
    launching: 'Starting device linking…',
    linking: status.authenticated ? 'WhatsApp is connected. Waiting for it to be ready…' : 'Waiting for you to scan the QR…',
    restoring: 'Restoring the restricted bridge…',
    restricted: status.authenticated ? (status.ready ? 'WhatsApp is linked and ready.' : 'WhatsApp is linked. Waiting for the bridge…')
      : status.health_known ? 'WhatsApp needs to be linked.'
      : status.active ? 'The bridge is running. Checking WhatsApp status…'
      : 'The bridge is stopped.',
  };
  get('status').textContent = labels[status.phase];
  start.hidden = active;
  start.disabled = active || status.authenticated || (status.active && !status.health_known);
  abort.hidden = !active || status.phase === 'restoring';
  pair.hidden = !linking || !bridge.pair_code;
  if (!linking) clearCode();
  if (!linking || !status.qr_available) clearQr();
}

async function poll() {
  if (!bridge || stopped) return;
  if (busy) {
    schedule();
    return;
  }
  busy = true;
  select.disabled = true;
  try {
    const status = await (await request(endpoint('status'))).json();
    showStatus(status);
    if (status.phase === 'linking' && status.authenticated && status.ready) {
      await request(endpoint('finish'), 'POST');
    } else if (status.qr_available) {
      await refreshQr();
    }
  } catch (failure) {
    clearQr();
    if (!active) start.disabled = true;
    if (!stopped && !['busy', 'link_material_unavailable'].includes(failure.code)) {
      error(failure.message);
    }
  } finally {
    busy = false;
    select.disabled = false;
    schedule();
  }
}

function schedule() {
  clearTimeout(timer);
  if (!stopped) timer = setTimeout(poll, 3000);
}

async function act(op, button) {
  if (busy || stopped || !bridge) return;
  clearTimeout(timer);
  busy = true;
  button.disabled = true;
  select.disabled = true;
  error();
  clearCode();
  if (op === 'abort') clearQr();
  try {
    const response = await request(endpoint(op), 'POST');
    if (op === 'pair-code') {
      code.textContent = (await response.json()).code;
      code.hidden = false;
    }
  } catch (failure) {
    if (!stopped) error(failure.message);
  } finally {
    button.disabled = false;
    busy = false;
    await poll();
  }
}

start.addEventListener('click', () => act('start', start));
pair.addEventListener('click', () => act('pair-code', pair));
abort.addEventListener('click', () => act('abort', abort));
select.addEventListener('change', () => {
  clearQr();
  clearCode();
  error();
  bridge = bridges.find((item) => item.id === select.value);
  poll();
});

window.addEventListener('pagehide', () => {
  stopped = true;
  clearTimeout(timer);
  clearQr();
  clearCode();
});
window.addEventListener('pageshow', (event) => {
  if (event.persisted) window.location.reload();
});

async function load() {
  try {
    csrf = (await (await request('/api/v2/browser/session')).json()).csrf_token;
    bridges = (await (await request(`${api}/bridges`)).json()).bridges;
    for (const item of bridges) select.add(new Option(item.label, item.id));
    bridge = bridges[0];
    if (!bridge) {
      get('status').textContent = 'No WhatsApp bridge is configured.';
      return;
    }
    get('bridge-field').hidden = bridges.length < 2;
    get('bridge-label').hidden = bridges.length !== 1;
    get('bridge-label').textContent = bridge.label;
    await poll();
  } catch (failure) {
    if (!stopped) {
      get('status').textContent = 'Unable to load bridge status.';
      error(failure.message);
    }
  }
}

load();
