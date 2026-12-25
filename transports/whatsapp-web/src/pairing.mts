import { chmod, rename, rm, utimes, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import qrcode from 'qrcode-generator';
import { LEAF_CONFIG_ENV, LeafConfigError, loadLeafConfig, ownerOnlyDirectory } from './config.mjs';
import { EXIT_CONFIG, EXIT_OK, EXIT_TEMPFAIL, type LeafRun } from './launcher.mjs';
import { createPairingProvider } from './provider.mjs';
import { failureCode, failureDetail } from './supervisor.mjs';

/** Owner-only directory for the control socket and the current QR. */
export const PAIR_DIRECTORY_ENV = 'ORKESTR_WA_PAIR_DIRECTORY';
export const PAIR_SOCKET = 'bridge.sock';
export const PAIR_QR = 'qr.svg';
const PAIR_CODE_PATH = '/api/accounts/main/pair-code';
/** WhatsApp shows one QR for up to a minute. The file's time says that it is still the current one. */
const QR_REFRESH_MS = 10_000;
const QUIET = 4;

export function qrSvg(text: string): string {
  const code = qrcode(0, 'L');
  code.addData(text);
  code.make();
  const count = code.getModuleCount();
  const size = count + 2 * QUIET;
  let path = '';
  for (let row = 0; row < count; row += 1) {
    for (let column = 0; column < count; column += 1) {
      if (!code.isDark(row, column)) continue;
      const start = column;
      while (column + 1 < count && code.isDark(row, column + 1)) column += 1;
      path += `M${start + QUIET} ${row + QUIET}.5h${column - start + 1}`;
    }
  }
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${size} ${size}" shape-rendering="crispEdges">` +
    `<path fill="#ffffff" d="M0 0h${size}v${size}H0z"/><path stroke="#000000" d="${path}"/></svg>\n`;
}

/**
 * Links the configured account's existing profile to WhatsApp again, without any contact with Core.
 * The host's re-link helper reads the state, the QR and the pairing code from the directory named by
 * `ORKESTR_WA_PAIR_DIRECTORY`, and stops this process once it reports ready. Another number than the
 * configured one is signed out again. The profile is never deleted.
 */
export async function runPairing({ env, signal, log }: LeafRun): Promise<number> {
  let config;
  let directory: string;
  try {
    config = await loadLeafConfig(env[LEAF_CONFIG_ENV]);
    directory = await ownerOnlyDirectory(env[PAIR_DIRECTORY_ENV], PAIR_DIRECTORY_ENV);
  } catch (error) {
    const detail = error instanceof LeafConfigError
      ? `field=${error.field} reason=${error.reason}` : `reason=${failureCode(error)}`;
    log(`ALERT whatsapp_pair config_invalid ${detail}`);
    return EXIT_CONFIG;
  }
  const { ownId, timeoutMs, profile } = config;
  const browser = new AbortController();
  const provider = createPairingProvider(profile, browser.signal);
  const qrPath = join(directory, PAIR_QR);
  let phase: 'connecting' | 'unpaired' | 'paired' | 'ready' | 'wrong_number' = 'connecting';
  let end!: (code: number) => void;
  const ended = new Promise<number>(resolve => { end = resolve; });
  // One file operation at a time, so that a late QR cannot come back after the pairing.
  let files: Promise<unknown> = Promise.resolve();
  const onFiles = (work: () => Promise<unknown>) => {
    files = files.then(work).catch(error => {
      log(`ALERT whatsapp_pair qr_unavailable reason=${failureCode(error)}`);
      end(EXIT_TEMPFAIL);
    });
  };

  provider.on('qr', text => onFiles(async () => {
    if (phase !== 'connecting' && phase !== 'unpaired') return;
    await writeFile(`${qrPath}.new`, qrSvg(text), { mode: 0o600 });
    await rename(`${qrPath}.new`, qrPath);
    if (phase === 'connecting') log('whatsapp_pair state=unpaired');
    phase = 'unpaired';
  }));
  const paired = () => {
    if (phase === 'ready' || phase === 'wrong_number') return;
    phase = 'paired';
    onFiles(() => rm(qrPath, { force: true }));
  };
  provider.on('authenticated', paired);
  provider.on('ready', () => {
    paired();
    if (provider.ownId() === ownId) {
      phase = 'ready';
      log('whatsapp_pair state=ready');
      return;
    }
    phase = 'wrong_number';
    log('ALERT whatsapp_pair wrong_number');
    // Ends the link on the other phone too. A profile left linked is refused again by the leaf.
    void Promise.race([provider.logout(), delay(timeoutMs, undefined, { ref: false })])
      .catch(error => log(`ALERT whatsapp_pair sign_out_failed detail=${failureDetail(error)}`))
      .then(() => end(EXIT_CONFIG));
  });
  provider.on('disconnected', reason => {
    if (phase === 'wrong_number') return;
    // After a logout the library loads the page again and then asks for pairing.
    if (reason === 'LOGOUT') phase = 'connecting';
    else end(EXIT_TEMPFAIL);
  });

  const server = createServer((request, response) => {
    const reply = (status: number, value: unknown) => {
      response.writeHead(status, { 'content-type': 'application/json', 'cache-control': 'no-store' });
      response.end(JSON.stringify(value));
    };
    request.resume();
    if (request.method === 'GET' && request.url === '/health') {
      reply(200, { ok: true, authenticated: phase === 'paired' || phase === 'ready', ready: phase === 'ready', hasQr: phase === 'unpaired' });
    } else if (request.method === 'POST' && request.url === PAIR_CODE_PATH && phase === 'unpaired') {
      // The code always belongs to the configured number, whatever the request names.
      provider.requestPairingCode(ownId.slice(0, ownId.indexOf('@')))
        .then(code => reply(200, { ok: true, code }))
        .catch(error => {
          log(`whatsapp_pair code_unavailable detail=${failureDetail(error)}`);
          reply(503, { ok: false });
        });
    } else reply(404, { ok: false });
  });
  const refresh = setInterval(() => {
    if (phase === 'unpaired') onFiles(async () => { if (phase === 'unpaired') await utimes(qrPath, new Date(), new Date()); });
  }, QR_REFRESH_MS);
  const stop = () => end(EXIT_OK);
  signal.addEventListener('abort', stop, { once: true });
  if (signal.aborted) stop();
  try {
    const socket = join(directory, PAIR_SOCKET);
    await new Promise<void>((resolve, reject) => { server.once('error', reject).listen(socket, resolve); });
    await chmod(socket, 0o600);
    const started = provider.initialize().catch(error => {
      if (signal.aborted) return;
      log(`ALERT whatsapp_pair provider_failed detail=${failureDetail(error)}`);
      end(error instanceof Error && error.message === 'existing_whatsapp_profile_required' ? EXIT_CONFIG : EXIT_TEMPFAIL);
    });
    const code = await ended;
    await Promise.race([
      provider.destroy().catch(() => {}).then(() => { browser.abort(); return started; }),
      delay(timeoutMs, undefined, { ref: false }),
    ]);
    log('whatsapp_pair state=stopped');
    return code;
  } catch (error) {
    log(`ALERT whatsapp_pair exit reason=${failureCode(error)}`);
    return EXIT_TEMPFAIL;
  } finally {
    clearInterval(refresh);
    signal.removeEventListener('abort', stop);
    browser.abort();
    server.close();
    server.closeAllConnections();
    await files;
    await rm(qrPath, { force: true });
  }
}
