#!/usr/bin/node
// desk-ensure: start a stopped browser desk on demand, under the caller's own desk lease.
//
// Idle desks are stopped after 30 minutes (orkestr-desk-idle-stop). The chats' desk tools
// (desk-form, the customer desk-bank/desk-documents copies, desk-login, desk-login-auto) run this
// from their held child, so a desk that idle-stop stopped comes back when a chat needs it
// instead of failing with desk_cdp_unavailable.
//
//   desk-ensure.mjs [--slug <slug>] [--print-cdp | --target-json] [--budget-ms <ms>]
//
// Run INSIDE a desktop_lease.py hold (the held child, or a process it starts). The hold sets
// ORKESTR_DESKTOP_SLUG, ORKESTR_DESKTOP_THREAD_ID and ORKESTR_DESKTOP_FENCING_VERSION; --slug,
// when given, must equal ORKESTR_DESKTOP_SLUG. Starting a desk needs root; the read-only check of
// a running desk works for any user.
//
//   1. While desk-idle-stop is in the middle of stopping this desk (its marker
//      /run/orkestr-desk-idle-stop/stopping-<slug>.json, written before its last lease re-check
//      and removed after the stop), wait for it to finish (bounded).
//   2. browserctl target <slug>: CDP answers -> {"ok":true,"started":false}. Nothing else happens.
//   3. Otherwise the desk is started only if all of these hold:
//      - it is a managed plain browser desk (type desktop, an Xvfb and a browser unit, no VM unit,
//        start allowed) and not whatsapp-bridge or whatsapp-can-de-person;
//      - the caller holds the desk's lease: the browser server's lease file shows an active lease
//        on <slug> for ORKESTR_DESKTOP_THREAD_ID with ORKESTR_DESKTOP_FENCING_VERSION, or, for a
//        desk the host
//        routes to Core, Core's lease check confirms a live Core lease on <slug> for the hold's
//        ORKESTR_DESKTOP_FENCING_TOKEN and version (the token is sent only to Core on loopback);
//      - it runs as root (systemd units).
//      Then `browserctl start <slug>` once, and wait until CDP answers and `browserctl health`
//      reports visual_ok. The whole run is bounded by --budget-ms (default 90 s).
//
// Leases are only read. Output and log: one JSON line, no grant or fencing token; the CDP URL only with
// --print-cdp (the desk tools use it; a chat does not need it). --target-json prints the shape of
// `browserctl target` instead ({"ok", "session": {"slug", "cdp_ok", "cdp_url"}}, plus desk_start),
// so a held-CDP rules template can swap `browserctl target "$ORKESTR_DESKTOP_SLUG"` for it.
// Exit 0 ok, 69 not started or start
// failed, 64 usage or context. Errors: desk_start_refused (not startable / not this caller's
// lease), desk_start_failed (start, CDP or visual check did not succeed in time),
// desk_cdp_unavailable (browserctl could not read the desk at all).
// Every start attempt is appended to /var/log/orkestr-desk-autostart.log.
import { execFile } from "node:child_process";
import { readFileSync, appendFileSync } from "node:fs";
import { fileURLToPath, pathToFileURL } from "node:url";
import { resolve } from "node:path";

// Desk slugs that are never started. The list comes from host configuration
// (ORKESTR_DESK_AUTOSTART_EXCLUDE, comma separated, or a file named by ORKESTR_DESK_AUTOSTART_EXCLUDE_FILE,
// one slug per line); the packaged default is empty.
export const EXCLUDED = new Set();
export const DEFAULTS = {
  python: "/usr/bin/python3",
  browserctl: "/usr/local/bin/browserctl",
  leasesFile: "/var/lib/orkestr/desktop-leases.json",
  coreUrl: "http://127.0.0.1:19822",
  coreTimeoutMs: 10_000,
  exclude: EXCLUDED,
  markerDir: "/run/orkestr-desk-idle-stop",
  log: "/var/log/orkestr-desk-autostart.log",
  budgetMs: 90_000,
  markerWaitMs: 45_000,
  markerStaleMs: 300_000,
  pollMs: 1_000,
  visualPollMs: 2_000,
};
const SLUG = /^[a-z0-9][a-z0-9-]{0,62}$/;
const CDP = /^http:\/\/127\.0\.0\.1:\d{2,5}$/;
const CORE_URL = /^http:\/\/127\.0\.0\.1:\d{2,5}$/;
const TOKEN = /^[A-Za-z0-9_-]{8,128}$/;

const clean = (v) => String(v ?? "").trim();
const unit = (u) => clean(u);

// A plain browser desk has a display and a browser unit and no VM unit (same rule as desk-idle-stop,
// which only ever stops these).
export function startable(session = {}, exclude = EXCLUDED) {
  const slug = clean(session.slug);
  if (!SLUG.test(slug) || exclude.has(slug)) return { ok: false, reason: "excluded" };
  if (session.managed === false || clean(session.type).toLowerCase() !== "desktop") return { ok: false, reason: "not_a_browser_desk" };
  const units = (Array.isArray(session.service_units) ? session.service_units : []).map(unit);
  const plain = units.some((u) => /-xvfb\.service$/.test(u))
    && units.some((u) => /-(browser|chrome)\.service$/.test(u))
    && !units.some((u) => /-vm\.service$/.test(u));
  if (!plain) return { ok: false, reason: "not_a_plain_browser_desk" };
  if (session.control?.start !== true) return { ok: false, reason: "start_not_allowed" };
  return { ok: true };
}

export const cdpReady = (s, slug) => !!s && s.slug === slug && s.cdp_ok === true && CDP.test(clean(s.cdp_url));

// visual_ok is only reported for desks that opt in to the framebuffer check (verify_framebuffer).
export const visualReady = (s) => !!s && (s.visual_ok === true || (s.visual_ok === undefined && s.readiness === undefined));

// The caller's own active lease: same desk, same V1 thread, same fencing version, not released or expired.
export function heldLease(payload, { slug, thread, version, nowMs = Date.now() }) {
  const leases = Array.isArray(payload?.desktopLeases) ? payload.desktopLeases : null;
  if (!leases) return { ok: false, reason: "lease_state_unreadable" };
  for (const l of leases) {
    if (clean(l.desktopSlug || l.slug) !== slug || clean(l.threadId) !== thread || l.releasedAt) continue;
    const exp = Date.parse(clean(l.expiresAt));
    if (Number.isFinite(exp) && exp <= nowMs) continue;
    if (version && Number(l.fencingVersion) !== Number(version)) continue;
    return { ok: true };
  }
  return { ok: false, reason: "no_active_lease_for_caller" };
}

// desk-idle-stop's "stopping now" marker: present, its process alive, not stale.
export function stopping(marker, { nowMs = Date.now(), staleMs = DEFAULTS.markerStaleMs, alive }) {
  if (!marker) return false;
  const at = Date.parse(clean(marker.at));
  if (!Number.isFinite(at) || nowMs - at > staleMs) return false;
  const pid = Number(marker.pid);
  return Number.isInteger(pid) && pid > 1 && alive(pid);
}

function pidAlive(pid) {
  try { process.kill(pid, 0); return true; } catch (e) { return e?.code === "EPERM"; }
}

function run(cmd, args, { timeoutMs, env }) {
  return new Promise((done) => {
    execFile(cmd, args, { timeout: Math.max(1000, timeoutMs), maxBuffer: 20 * 1024 * 1024, env, encoding: "utf8" },
      (error, stdout, stderr) => done({ code: error ? (typeof error.code === "number" ? error.code : 1) : 0, timedOut: !!error?.killed, stdout, stderr }));
  });
}

export function realDeps(cfg = DEFAULTS) {
  const env = { PATH: "/usr/bin:/bin", HOME: "/root", LANG: "C.UTF-8", PYTHONDONTWRITEBYTECODE: "1" };
  const browserctl = async (args, timeoutMs) => {
    const r = await run(cfg.python, ["-S", "-B", cfg.browserctl, ...args], { timeoutMs, env });
    let json = null;
    try { json = JSON.parse(r.stdout); } catch {}
    return { code: r.code, timedOut: r.timedOut, session: json?.session || null, ok: r.code === 0 && json?.ok !== false };
  };
  return {
    browserctl,
    readLeases: () => JSON.parse(readFileSync(cfg.leasesFile, "utf8")),
    // Core's lease check for a desk routed to Core: the hold's token is the only credential.
    checkCoreLease: async ({ slug, token, version }) => {
      if (!CORE_URL.test(cfg.coreUrl) || !TOKEN.test(token)) return { ok: false, reason: "core_lease_check_unconfigured" };
      try {
        const r = await fetch(`${cfg.coreUrl}/api/v2/desktops/${encodeURIComponent(slug)}/lease-check`, {
          method: "POST", signal: AbortSignal.timeout(cfg.coreTimeoutMs), redirect: "error",
          headers: { "Content-Type": "application/json", Accept: "application/json" },
          body: JSON.stringify(version ? { fencing_token: token, fencing_version: Number(version) } : { fencing_token: token }),
        });
        const body = await r.json().catch(() => null);
        return r.status === 200 && body?.live === true ? { ok: true } : { ok: false, reason: "no_active_lease_for_caller" };
      } catch {
        return { ok: false, reason: "core_lease_check_unavailable" };
      }
    },
    readMarker: (slug) => { try { return JSON.parse(readFileSync(`${cfg.markerDir}/stopping-${slug}.json`, "utf8")); } catch { return null; } },
    alive: pidAlive,
    isRoot: () => process.getuid() === 0,
    sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
    now: () => Date.now(),
    log: (entry) => { try { appendFileSync(cfg.log, JSON.stringify(entry) + "\n", { mode: 0o640 }); } catch {} },
  };
}

// Returns { ok, started, cdp_url?, error?, stage?, reason?, ... }. Starts at most once.
export async function ensureDesk({ slug, thread, version, token = "" }, deps, cfg = DEFAULTS) {
  const t0 = deps.now();
  const left = () => cfg.budgetMs - (deps.now() - t0);
  const res = (o) => ({ desk: slug, ...o, ms: deps.now() - t0 });
  // 1. Never trust a "CDP answers" reading while idle-stop is stopping this desk.
  let waitedForStop = false;
  const stopWaitEnd = deps.now() + Math.min(cfg.markerWaitMs, cfg.budgetMs);
  while (stopping(deps.readMarker(slug), { nowMs: deps.now(), staleMs: cfg.markerStaleMs, alive: deps.alive }) && deps.now() < stopWaitEnd) {
    waitedForStop = true;
    await deps.sleep(500);
  }
  // 2. Running desk: unchanged fast path.
  const first = await deps.browserctl(["target", slug], Math.min(60_000, Math.max(5_000, left())));
  if (cdpReady(first.session, slug)) return res({ ok: true, started: false, cdp_url: first.session.cdp_url, ...(waitedForStop ? { waited_for_idle_stop: true } : {}) });
  if (!first.session || first.session.slug !== slug) return res({ ok: false, error: "desk_cdp_unavailable", reason: first.timedOut ? "inventory_timeout" : "desk_unknown_or_inventory_failed" });
  // 3. Only a plain browser desk, only under the caller's own lease.
  const can = startable(first.session, cfg.exclude || EXCLUDED);
  if (!can.ok) return res({ ok: false, error: "desk_start_refused", reason: can.reason });
  let lease;
  try { lease = heldLease(deps.readLeases(), { slug, thread, version, nowMs: deps.now() }); }
  catch { lease = { ok: false, reason: "lease_state_unreadable" }; }
  // Not V1's lease: a desk routed to Core is leased by Core, which confirms the hold's token.
  if (!lease.ok && token && deps.checkCoreLease) {
    const core = await deps.checkCoreLease({ slug, token, version });
    if (core.ok) lease = { ok: true, authority: "core" };
    else if (lease.reason === "lease_state_unreadable") lease = { ok: false, reason: core.reason };
  }
  if (!lease.ok) return res({ ok: false, error: "desk_start_refused", reason: lease.reason });
  if (deps.isRoot && !deps.isRoot()) return res({ ok: false, error: "desk_start_refused", reason: "not_root" });
  const logged = (o) => { deps.log({ at: new Date(deps.now()).toISOString(), desk: slug, thread, fencing_version: version || null, lease_authority: lease.authority || "v1", status_before: clean(first.session.status), ...o }); return res(o); };
  const started = await deps.browserctl(["start", slug], Math.min(60_000, Math.max(5_000, left())));
  if (!started.ok) return logged({ ok: false, started: true, error: "desk_start_failed", stage: "start", timed_out: started.timedOut || undefined });
  // 4. Wait (bounded) for CDP, then for the visual check.
  let s = started.session;
  while (!cdpReady(s, slug)) {
    if (left() <= 0) return logged({ ok: false, started: true, error: "desk_start_failed", stage: "cdp" });
    await deps.sleep(cfg.pollMs);
    s = (await deps.browserctl(["target", slug], Math.min(30_000, Math.max(5_000, left())))).session;
  }
  const cdpMs = deps.now() - t0;
  let h = started.session && cdpReady(started.session, slug) ? started.session : null;
  while (!(h && h.slug === slug && visualReady(h))) {
    if (left() <= 0) return logged({ ok: false, started: true, error: "desk_start_failed", stage: "visual", visual_status: clean(h?.readiness?.status) || undefined, cdp_ms: cdpMs });
    if (h) await deps.sleep(cfg.visualPollMs);
    h = (await deps.browserctl(["health", slug], Math.min(30_000, Math.max(5_000, left())))).session;
  }
  if (!cdpReady(h, slug)) h = { ...h, cdp_ok: s.cdp_ok, cdp_url: s.cdp_url };
  return logged({ ok: true, started: true, cdp_url: clean(h.cdp_url), cdp_ms: cdpMs, visual: "ready" });
}

export function parseArgs(argv) {
  const o = { slug: "", printCdp: false, targetJson: false, budgetMs: DEFAULTS.budgetMs };
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--slug") o.slug = clean(argv[++i]);
    else if (argv[i] === "--print-cdp") o.printCdp = true;
    else if (argv[i] === "--target-json") o.targetJson = true;
    else if (argv[i] === "--budget-ms") o.budgetMs = Number(argv[++i]);
    else return null;
  }
  if (!Number.isInteger(o.budgetMs) || o.budgetMs < 5_000 || o.budgetMs > 180_000) return null;
  return o;
}

function slugSet(text) {
  return new Set(String(text ?? "").split(/[,\n]/).map((x) => clean(x).toLowerCase()).filter(Boolean));
}

// The host's settings: deny-list and lease file. Same lease variable as desk.idle-stop.
export function autostartConfig(env = process.env, base = DEFAULTS) {
  const exclude = slugSet(env.ORKESTR_DESK_AUTOSTART_EXCLUDE);
  const file = clean(env.ORKESTR_DESK_AUTOSTART_EXCLUDE_FILE);
  if (file) for (const slug of slugSet(readFileSync(file, "utf8"))) exclude.add(slug);
  return { ...base, exclude, leasesFile: clean(env.ORKESTR_DESK_IDLE_STOP_LEASES_FILE) || base.leasesFile,
    coreUrl: clean(env.ORKESTR_DESK_AUTOSTART_CORE_URL) || base.coreUrl };
}

export async function main(argv = process.argv.slice(2), env = process.env, deps = null, cfg = null) {
  cfg = cfg || autostartConfig(env);
  const out = (o, code) => { process.stdout.write(JSON.stringify(o) + "\n"); return code; };
  const o = parseArgs(argv);
  if (!o) return out({ ok: false, error: "usage: desk-ensure.mjs [--slug <slug>] [--print-cdp | --target-json] [--budget-ms 5000..180000]" }, 64);
  const slug = clean(env.ORKESTR_DESKTOP_SLUG);
  const thread = clean(env.ORKESTR_DESKTOP_THREAD_ID);
  const version = clean(env.ORKESTR_DESKTOP_FENCING_VERSION);
  const token = clean(env.ORKESTR_DESKTOP_FENCING_TOKEN);
  if (!SLUG.test(slug) || !thread || (o.slug && o.slug !== slug) || (version && !/^\d{1,12}$/.test(version))
    || (token && !TOKEN.test(token))) {
    return out({ ok: false, error: "held_desktop_context_invalid", hint: "run inside a desktop_lease.py hold of this desk" }, 64);
  }
  const r = await ensureDesk({ slug, thread, version, token }, deps || realDeps(cfg), { ...cfg, budgetMs: o.budgetMs });
  if (o.targetJson) {
    const { cdp_url: url, ok, ...rest } = r;
    return out(ok ? { ok: true, session: { slug, cdp_ok: true, cdp_url: url }, desk_start: rest } : { ok: false, session: null, ...rest }, ok ? 0 : 69);
  }
  if (!o.printCdp) delete r.cdp_url;
  return out(r, r.ok ? 0 : 69);
}

const invoked = process.argv[1] ? pathToFileURL(resolve(process.argv[1])).href : "";
if (import.meta.url === invoked || fileURLToPath(import.meta.url) === process.argv[1]) {
  process.exitCode = await main();
}
