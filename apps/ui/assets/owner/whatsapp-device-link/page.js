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
let attempt;
let imageUrl;
let qrTime;
let active = false;
let busy = false;
let stopped = false;
let timer;
let work = new AbortController();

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

function clearCredentials() {
  clearQr();
  clearCode();
}

function replaceWork() {
  work.abort();
  clearTimeout(timer);
  clearCredentials();
  busy = false;
  work = new AbortController();
  return work.signal;
}

function stop() {
  stopped = true;
  replaceWork();
}

function signedOut() {
  stop();
  error();
  start.disabled = true;
  pair.hidden = true;
  abort.hidden = true;
  get('status').textContent = 'Sign in to Orkestr to link a device.';
}

async function request(path, signal, method = 'GET', attemptId) {
  const headers = {};
  if (method === 'POST') headers['x-orkestr-csrf'] = csrf;
  if (attemptId) headers['x-orkestr-relink-attempt'] = attemptId;
  const response = await fetch(path, {
    method,
    signal,
    cache: 'no-store',
    credentials: 'same-origin',
    headers,
  });
  signal.throwIfAborted();
  if (response.status === 401) signedOut();
  if (!response.ok) {
    const body = await response.json().catch(() => ({}));
    throw Object.assign(new Error(body.message || 'The bridge could not be reached.'), {
      code: body.code,
    });
  }
  return response;
}

function endpoint(op) {
  return `${api}/${encodeURIComponent(bridge.id)}/${op}`;
}

async function refreshQr(signal) {
  const response = await request(endpoint('qr'), signal, 'GET', attempt);
  const time = Number(response.headers.get('x-qr-generated-at-ms'));
  if (!Number.isSafeInteger(time) || time <= 0) throw new Error('The QR age is unavailable.');
  if (time !== qrTime) {
    const data = await response.blob();
    signal.throwIfAborted();
    clearQr();
    imageUrl = URL.createObjectURL(data);
    image.src = imageUrl;
    qrTime = time;
  }
  signal.throwIfAborted();
  get('age').textContent = `QR age: ${Math.max(0, Math.floor((Date.now() - time) / 1000))} s`;
  qr.hidden = false;
}

function showStatus(status) {
  if (attempt !== status.attempt) clearCredentials();
  attempt = status.attempt;
  active = status.phase !== 'restricted';
  const linking = status.phase === 'linking' && !status.authenticated;
  const labels = {
    starting: 'Preparing the bridge…',
    launching: 'Starting device linking…',
    linking: status.authenticated ? 'WhatsApp is connected. Waiting for it to be ready…' : 'Waiting for you to scan the QR…',
    restoring: 'Restoring the restricted bridge…',
    restricted: status.authenticated ? (status.ready ? 'WhatsApp is linked and ready.' : 'WhatsApp is linked. Waiting for the bridge…')
      : status.health_known ? 'WhatsApp needs to be linked.'
      : status.active ? (bridge.manual_start ? 'The WhatsApp worker is running.' : 'The bridge is running. Checking WhatsApp status…')
      : 'The bridge is stopped.',
  };
  get('status').textContent = labels[status.phase];
  start.hidden = active;
  start.disabled = active || status.authenticated || (status.active && !status.health_known && !bridge.manual_start);
  abort.hidden = !attempt || status.phase === 'restoring';
  pair.hidden = !linking || !status.health_known || !bridge.pair_code;
  if (!linking || !status.health_known) clearCode();
  if (!linking || !status.qr_available) clearQr();
}

async function poll() {
  if (!bridge || stopped || busy) return;
  const { signal } = work;
  busy = true;
  try {
    const status = await (await request(endpoint('status'), signal)).json();
    signal.throwIfAborted();
    showStatus(status);
    if (status.phase === 'linking' && status.authenticated && status.ready) {
      await request(endpoint('finish'), signal, 'POST', attempt);
    } else if (status.qr_available) {
      await refreshQr(signal);
    }
  } catch (failure) {
    if (!signal.aborted) {
      clearCredentials();
      pair.hidden = true;
      if (!active) start.disabled = true;
      if (!['busy', 'link_material_unavailable', 'attempt_changed'].includes(failure.code)) {
        error(failure.message);
      }
    }
  } finally {
    if (!signal.aborted) {
      busy = false;
      timer = setTimeout(poll, 3000);
    }
  }
}

async function act(op, button) {
  if (busy || stopped || !bridge) return;
  if (op === 'start' && bridge.manual_start
      && !window.confirm(`Re-link ${bridge.label}? This temporarily stops its WhatsApp worker.`)) return;
  const { signal } = work;
  clearTimeout(timer);
  busy = true;
  button.disabled = true;
  error();
  clearCode();
  try {
    const response = await request(endpoint(op), signal, 'POST', op === 'start' ? undefined : attempt);
    if (op === 'pair-code') {
      const result = await response.json();
      signal.throwIfAborted();
      code.textContent = result.code;
      code.hidden = false;
    }
  } catch (failure) {
    if (!signal.aborted) {
      clearCredentials();
      error(failure.message);
    }
  } finally {
    if (!signal.aborted) {
      button.disabled = false;
      busy = false;
      await poll();
    }
  }
}

async function abortAttempt() {
  if (stopped || !attempt || abort.disabled) return;
  const attemptId = attempt;
  const path = endpoint('abort');
  const signal = replaceWork();
  busy = true;
  abort.disabled = true;
  select.disabled = true;
  pair.hidden = true;
  error();
  get('status').textContent = 'Aborting device linking…';
  while (!signal.aborted) {
    try {
      await request(path, signal, 'POST', attemptId);
      break;
    } catch (failure) {
      if (signal.aborted) return;
      if (failure.code !== 'busy') {
        if (!['attempt_changed', 'link_material_unavailable'].includes(failure.code)) error(failure.message);
        break;
      }
      await new Promise((resolve) => setTimeout(resolve, 750));
    }
  }
  if (!signal.aborted) {
    busy = false;
    abort.disabled = false;
    pair.disabled = false;
    select.disabled = false;
    await poll();
  }
}

start.addEventListener('click', () => act('start', start));
pair.addEventListener('click', () => act('pair-code', pair));
abort.addEventListener('click', abortAttempt);
select.addEventListener('change', () => {
  replaceWork();
  error();
  bridge = bridges.find((item) => item.id === select.value);
  attempt = undefined;
  active = false;
  start.disabled = true;
  pair.disabled = false;
  pair.hidden = true;
  abort.disabled = false;
  abort.hidden = true;
  get('status').textContent = 'Checking bridge status…';
  poll();
});

window.addEventListener('pagehide', stop);
window.addEventListener('pageshow', (event) => {
  if (event.persisted) window.location.reload();
});
window.addEventListener('storage', (event) => {
  if (!stopped && event.key === 'orkestr:browser-sign-out' && event.newValue) signedOut();
});

async function load() {
  const { signal } = work;
  try {
    csrf = (await (await request('/api/v2/browser/session', signal)).json()).csrf_token;
    bridges = (await (await request(`${api}/bridges`, signal)).json()).bridges;
    signal.throwIfAborted();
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
    if (!signal.aborted) {
      get('status').textContent = 'Unable to load bridge status.';
      error(failure.message);
    }
  }
}

load();
