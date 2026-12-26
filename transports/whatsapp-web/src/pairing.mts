import { chmod, readFile, rename, rm, utimes, writeFile } from 'node:fs/promises';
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
const PAIR_LOCK = 'pair.lock';
/** After the helper has seen `ready`, and at the latest without it. Chrome saves the link meanwhile. */
const SEEN_MS = 10_000;
const UNSEEN_MS = 60_000;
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

/** This process's start time in clock ticks, which tells it from a later process with the same ID. */
async function started(pid: number | 'self') {
  const text = await readFile(`/proc/${pid}/stat`, 'utf8').catch(() => '');
  return text.slice(text.lastIndexOf(')') + 2).split(' ')[19];
}

/** Takes the directory for this process. A lock whose process is gone is replaced. */
async function lock(path: string): Promise<void> {
  const own = `${process.pid} ${await started('self')}`;
  for (let attempt = 0; attempt < 2; attempt += 1) {
    try {
      await writeFile(path, own, { mode: 0o600, flag: 'wx' });
      return;
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== 'EEXIST') throw error;
    }
    const [pid, start] = (await readFile(path, 'utf8').catch(() => '')).split(' ');
    if (/^[0-9]+$/.test(pid ?? '') && start && await started(Number(pid)) === start) break;
    await rm(path, { force: true });
  }
  throw new Error('pairing_already_running');
}

/**
 * Links the configured account's existing profile to WhatsApp again, without any contact with Core.
 * The host's re-link helper reads the state, the QR and the pairing code from the directory named by
 * `ORKESTR_WA_PAIR_DIRECTORY`. The process ends by itself after the link. Another number than the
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
  const lockPath = join(directory, PAIR_LOCK);
  try {
    await lock(lockPath);
  } catch (error) {
    log(`ALERT whatsapp_pair exit reason=${failureCode(error)}`);
    return EXIT_TEMPFAIL;
  }
  const browser = new AbortController();
  const provider = createPairingProvider(profile, browser.signal);
  const qrPath = join(directory, PAIR_QR);
  // `checking`: a phone has linked, but its number is not checked yet.
  let phase: 'connecting' | 'unpaired' | 'checking' | 'ready' | 'wrong_number' = 'connecting';
  let end!: (code: number) => void;
  const ended = new Promise<number>(resolve => { end = resolve; });
  let timer: NodeJS.Timeout | undefined;
  const endIn = (ms: number) => {
    clearTimeout(timer);
    timer = setTimeout(() => end(EXIT_OK), ms);
  };
  let seen = false;
  let signedOut!: () => void;
  const logout = new Promise<true>(resolve => { signedOut = () => resolve(true); });
  // One file operation at a time, so that a late QR cannot come back after the pairing.
  let files: Promise<unknown> = Promise.resolve();
  const onFiles = (work: () => Promise<unknown>) => {
    files = files.then(work).catch(error => {
      log(`ALERT whatsapp_pair qr_unavailable reason=${failureCode(error)}`);
      end(EXIT_TEMPFAIL);
    });
  };

  const waiting = () => phase === 'connecting' || phase === 'unpaired';
  provider.on('qr', text => onFiles(async () => {
    if (!waiting()) return;
    await writeFile(`${qrPath}.new`, qrSvg(text), { mode: 0o600 });
    if (!waiting()) return;
    await rename(`${qrPath}.new`, qrPath);
    if (!waiting()) return;
    if (phase === 'connecting') log('whatsapp_pair state=unpaired');
    phase = 'unpaired';
  }));
  const linked = () => {
    if (!waiting()) return;
    phase = 'checking';
    onFiles(() => rm(qrPath, { force: true }));
  };
  provider.on('authenticated', linked);
  const checkNumber = async () => {
    linked();
    if (phase !== 'checking') return;
    const number = await provider.phoneId();
    // A logout may have come in meanwhile.
    if (phase !== 'checking') return;
    if (number === ownId) {
      phase = 'ready';
      log('whatsapp_pair state=ready');
      endIn(UNSEEN_MS);
      return;
    }
    if (!number) throw new Error('linked_number_unknown');
    phase = 'wrong_number';
    log('ALERT whatsapp_pair wrong_number');
    await Promise.race([
      provider.logout().catch(error => log(`whatsapp_pair sign_out_failed detail=${failureDetail(error)}`)).then(() => logout),
      delay(timeoutMs, undefined, { ref: false }),
    ]).then(confirmed => log(confirmed ? 'whatsapp_pair wrong_number_signed_out'
      : 'ALERT whatsapp_pair wrong_phone_still_linked: remove it on that phone under Linked devices'));
    end(EXIT_CONFIG);
  };
  provider.on('ready', () => {
    checkNumber().catch(error => {
      log(`ALERT whatsapp_pair number_check_failed detail=${failureDetail(error)}`);
      end(EXIT_TEMPFAIL);
    });
  });
  provider.on('disconnected', reason => {
    if (reason === 'LOGOUT') signedOut();
    if (phase === 'wrong_number') return;
    clearTimeout(timer);
    seen = false;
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
      const ready = phase === 'ready';
      reply(200, { ok: true, authenticated: ready, ready, hasQr: phase === 'unpaired' });
      if (ready && !seen) {
        seen = true;
        endIn(SEEN_MS);
      }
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
    // This process holds the lock, so any files here are left over from a crash.
    await Promise.all([socket, qrPath].map(path => rm(path, { force: true })));
    await new Promise<void>((resolve, reject) => { server.once('error', reject).listen(socket, resolve); });
    await chmod(socket, 0o600);
    const opened = provider.initialize().catch(error => {
      if (signal.aborted) return;
      log(`ALERT whatsapp_pair provider_failed detail=${failureDetail(error)}`);
      end(error instanceof Error && error.message === 'existing_whatsapp_profile_required' ? EXIT_CONFIG : EXIT_TEMPFAIL);
    });
    const code = await ended;
    await Promise.race([
      provider.destroy().catch(() => {}).then(() => { browser.abort(); return opened; }),
      delay(timeoutMs, undefined, { ref: false }),
    ]);
    log('whatsapp_pair state=stopped');
    return code;
  } catch (error) {
    log(`ALERT whatsapp_pair exit reason=${failureCode(error)}`);
    return EXIT_TEMPFAIL;
  } finally {
    clearInterval(refresh);
    clearTimeout(timer);
    signal.removeEventListener('abort', stop);
    browser.abort();
    server.close();
    server.closeAllConnections();
    await files;
    await rm(qrPath, { force: true });
    await rm(`${qrPath}.new`, { force: true });
    await rm(lockPath, { force: true });
  }
}
