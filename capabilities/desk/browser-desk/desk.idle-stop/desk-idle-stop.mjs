#!/usr/bin/env node
// Stop managed browser desks that have been idle for 30 minutes (owner
// decision 2026-11-12, every desk including pa, pa-2, pa-3 and pa-4).
//
// This does desk idle shutdown and nothing else: no tab cleanup, no browser
// restarts, no orphan or VM cleanup, no kubectl and no k3s. The quarantined
// orkestr-resource-lifecycle watchdog stays quarantined; only its exported,
// tested desktop decision (evaluateDesktopPolicy, classifyDesktop,
// lifecycleConfig) is imported. Its helpers that are not exported
// (activeLeaseMap, parsePort, establishedPorts) are ported below with the same
// rules, except that every input this script cannot read stops the run
// instead of being treated as "no lease" or "no connection".
//
// A desk is stopped only when all of these hold:
//   - it is a managed plain browser desk (Xvfb + browser units, no VM unit),
//     not in ORKESTR_DESK_IDLE_STOP_EXCLUDE and not in ORKESTR_DESK_IDLE_STOP_VMS;
//   - it is running;
//   - it has no active lease in the V1 desktop-leases.json and session.leased
//     is not true;
//   - nobody is connected to its noVNC port or its CDP port;
//   - it has no reservation that still holds in V2 Core (task, owner handoff,
//     or the owner's viewing link; 2026-11-27), read through the reservation
//     module's listReservations() (ops/desk-reserve/desk-reserve.mjs) with a
//     chat's desktop grant;
//   - its last interactive activity is at least 30 minutes old. Activity is a
//     lease or connection seen by a run, any lease acquire/heartbeat/release
//     in the lease file, the desk's browser start, and the first time this
//     script saw the desk.
// At most one desk is stopped per run (the longest idle), through
// `browserctl stop <slug>` as root, like the watchdog. Leases are only read.
//
// Stop marker (2026-11-12): from right before the last lease re-check until the
// stop is done, /run/orkestr-desk-idle-stop/stopping-<slug>.json ({pid, at})
// exists. The desk tools' start-on-demand helper (desk-ensure) checks it after
// taking its lease: a lease taken after the re-check waits for the stop to end
// and then starts the desk again, instead of losing the desk mid-run. Without
// the marker the stop does not happen.
//
// Desk reservations (2026-11-27). This unit stopped pa-4 at 2026-11-26
// 20:53:06Z and 2026-11-27 10:53:28Z (Chat A's Instagram sign-up)
// after about 31 idle minutes, looking only at leases and connections. A desk
// can stay a chat's between steps for longer than that: `desk-form reserve
// --minutes N` (up to 120) and a desk handed to the owner (`handoff`, `desk-login-auto
// --share`) hold no lease meanwhile. A reservation now counts like a lease: the
// desk is kept and its idle clock starts again, so it gets its full idle time
// after the reservation ends. The module is loaded from
// ORKESTR_DESK_IDLE_STOP_RESERVE_MODULE (default: the installed desk-reserve.mjs)
// only when it belongs to this process's user (root) and nobody else can write
// it; if it cannot be loaded or the reservations cannot be read from V2, nothing
// is stopped and the run fails, as for the leases. The desk is checked again
// right before the stop. Since 2026-11-27 the reservations are kept in V2
// Core; the module reads them with the desktop grant of
// ORKESTR_DESK_IDLE_STOP_RESERVE_CONVERSATION, else of the first chat in
// desk-form's conversations.json whose grant works (any chat's grant lists
// every reservation by chat name).
//
// Usage: desk-idle-stop.mjs run | --dry-run

import fs from "node:fs/promises";
import { lstatSync, readFileSync } from "node:fs";
import path from "node:path";
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { pathToFileURL } from "node:url";

const execFileAsync = promisify(execFile);

// Never-stopped desk slugs come from host configuration (ORKESTR_DESK_IDLE_STOP_EXCLUDE, or a file named by
// ORKESTR_DESK_IDLE_STOP_EXCLUDE_FILE, one slug per line); the packaged default is empty.
export const DEFAULT_EXCLUDE = [];
export const DEFAULT_VMS = ["android-emulator", "wa-windows", "oss-acceptance"];
const MAX_STOPS_PER_RUN = 1;

function clean(value = "") {
  return String(value ?? "").trim();
}

function csvSet(value, fallback) {
  const text = clean(value);
  const items = text ? text.split(",").map((item) => clean(item).toLowerCase()).filter(Boolean) : fallback;
  return new Set(items);
}

function timestamp(value) {
  const parsed = Date.parse(clean(value));
  return Number.isFinite(parsed) ? parsed : 0;
}

function iso(ms) {
  return new Date(ms).toISOString();
}

export function idleStopConfig(env = process.env) {
  const exclude = csvSet(env.ORKESTR_DESK_IDLE_STOP_EXCLUDE, DEFAULT_EXCLUDE);
  const excludeFile = clean(env.ORKESTR_DESK_IDLE_STOP_EXCLUDE_FILE);
  if (excludeFile) for (const slug of csvSet(readFileSync(excludeFile, "utf8").replace(/\n/g, ","), [])) exclude.add(slug);
  return {
    enforce: ["1", "true", "yes", "on"].includes(clean(env.ORKESTR_DESK_IDLE_STOP_ENFORCE).toLowerCase()),
    idle: clean(env.ORKESTR_DESK_IDLE_STOP_IDLE) || "30m",
    exclude,
    vmSlugs: csvSet(env.ORKESTR_DESK_IDLE_STOP_VMS, DEFAULT_VMS),
    leasesFile: clean(env.ORKESTR_DESK_IDLE_STOP_LEASES_FILE) || "/var/lib/orkestr/desktop-leases.json",
    stateDir: clean(env.ORKESTR_DESK_IDLE_STOP_STATE_DIR) || "/var/lib/orkestr-desk-idle-stop",
    policyModule: clean(env.ORKESTR_DESK_IDLE_STOP_POLICY_MODULE) || "/usr/local/lib/orkestr/resource-lifecycle-watchdog.mjs",
    python: clean(env.ORKESTR_DESK_IDLE_STOP_PYTHON) || "/usr/bin/python3",
    browserctl: clean(env.ORKESTR_DESK_IDLE_STOP_BROWSERCTL) || "/usr/local/bin/browserctl",
    ss: clean(env.ORKESTR_DESK_IDLE_STOP_SS) || "/usr/bin/ss",
    markerDir: clean(env.ORKESTR_DESK_IDLE_STOP_MARKER_DIR) || "/run/orkestr-desk-idle-stop",
    reserveModule: clean(env.ORKESTR_DESK_IDLE_STOP_RESERVE_MODULE) || "/usr/local/libexec/orkestr-desk-reserve/desk-reserve.mjs",
    // The chat whose desktop grant reads the reservations (default: the module's choice, see the header).
    reserveConversation: clean(env.ORKESTR_DESK_IDLE_STOP_RESERVE_CONVERSATION),
  };
}

// The reservation module (ops/desk-reserve/desk-reserve.mjs): owned by this process's user (root on the host) and
// writable by nobody else, with listReservations exported. Anything else throws reservation_module_untrusted.
export async function loadReserveModule(modulePath) {
  const file = path.resolve(modulePath);
  let st;
  try { st = lstatSync(file); } catch { throw new Error("reservation_module_unavailable"); }
  if (!st.isFile() || st.uid !== process.getuid() || (st.mode & 0o022)) throw new Error("reservation_module_untrusted");
  const reserve = await import(pathToFileURL(file).href);
  if (typeof reserve.listReservations !== "function") throw new Error("reservation_module_untrusted");
  return reserve;
}

// slug -> { kind, until } (a reservation that still holds: the desk's claim, else the owner's viewing window) or
// null, through the module's listReservations (one V2 read). Any error throws reservation_state_unreadable.
export async function readReservations(reserve, slugs, config, nowMs = Date.now()) {
  let all;
  try {
    all = await reserve.listReservations({ ...(config.reserveConversation ? { conversation: config.reserveConversation } : {}), ...(config.reserveOpts || {}) });
  } catch { throw new Error("reservation_state_unreadable"); }
  if (!(all instanceof Map)) throw new Error("reservation_state_unreadable");
  const out = new Map();
  for (const slug of slugs) {
    const held = (all.get(slug) || []).filter((r) => r && timestamp(r.until) > nowMs);
    const pick = held.find((r) => r.kind === "task" || r.kind === "owner_handoff") || held.find((r) => r.kind === "owner_viewer");
    out.set(slug, pick ? { kind: clean(pick.kind), until: clean(pick.until) } : null);
  }
  return out;
}

// "task" / "owner_handoff" / "owner_viewer" / "unreadable" for a desk the reservations keep, else "".
export function reservationKind(entry) {
  if (!entry) return "";
  if (entry.warning) return "unreadable";
  return entry.kind || "task";
}

export async function loadPolicy(modulePath) {
  const policy = await import(pathToFileURL(path.resolve(modulePath)).href);
  for (const name of ["evaluateDesktopPolicy", "classifyDesktop", "lifecycleConfig", "parseDurationMs"]) {
    if (typeof policy[name] !== "function") throw new Error(`policy_module_missing_${name}`);
  }
  return policy;
}

// The watchdog's decision with every restart path switched off and every
// eligible desk treated as idle-stoppable ("transient").
export function policyConfig(policy, config, eligibleSlugs) {
  const idleMs = policy.parseDurationMs(config.idle, 30 * 60_000);
  if (!Number.isFinite(idleMs) || idleMs < 5 * 60_000) throw new Error("idle_threshold_below_5m");
  return {
    ...policy.lifecycleConfig({}),
    desktopIdleStopEnabled: true,
    desktopIdleStopMs: idleMs,
    transientDesktopSlugs: new Set(eligibleSlugs),
    desktopVmSlugs: config.vmSlugs,
    browserRestartEnabled: false,
  };
}

// Ported from the watchdog (not exported there).
export function activeLeaseMap(payload = {}, nowMs = Date.now()) {
  const leases = Array.isArray(payload.desktopLeases) ? payload.desktopLeases : [];
  const result = new Map();
  for (const lease of leases) {
    const slug = clean(lease.desktopSlug || lease.slug).toLowerCase();
    const expiresAt = timestamp(lease.expiresAt);
    if (!slug || lease.releasedAt || (expiresAt && expiresAt <= nowMs)) continue;
    result.set(slug, lease);
  }
  return result;
}

// Newest acquire/heartbeat/release/update per desk. Chats lease a desk for a
// few seconds per step, so a 5-minute sample alone would miss most use.
export function lastLeaseActivity(payload = {}, nowMs = Date.now()) {
  const leases = Array.isArray(payload.desktopLeases) ? payload.desktopLeases : [];
  const result = new Map();
  for (const lease of leases) {
    const slug = clean(lease.desktopSlug || lease.slug).toLowerCase();
    if (!slug) continue;
    const newest = Math.max(
      timestamp(lease.acquiredAt),
      timestamp(lease.heartbeatAt),
      timestamp(lease.releasedAt),
      timestamp(lease.updatedAt),
    );
    const capped = Math.min(newest, nowMs);
    if (capped > (result.get(slug) || 0)) result.set(slug, capped);
  }
  return result;
}

// Ported from the watchdog: "127.0.0.1:16087" -> 16087.
export function parsePort(value = "") {
  const match = clean(value).match(/:(\d+)$/);
  return match ? Number(match[1]) : 0;
}

export function portFromUrl(value = "") {
  const match = clean(value).match(/^[a-z]+:\/\/[^/]*:(\d+)(?:\/|$)/i);
  return match ? Number(match[1]) : 0;
}

// Every local and peer port of `ss -Htn state established` output.
export function parseEstablishedPorts(text = "") {
  const ports = new Set();
  for (const line of String(text).split("\n")) {
    for (const field of line.trim().split(/\s+/)) {
      const match = field.match(/:(\d+)$/);
      if (match) ports.add(Number(match[1]));
    }
  }
  return ports;
}

// Copied from the watchdog (not exported there): ps etime -> ms.
export function parseUptimeMs(value = "") {
  const match = clean(value).match(/^(?:(\d+)-)?(?:(\d+):)?(\d+):(\d+)$/);
  if (!match) return 0;
  return (((Number(match[1] || 0) * 24 + Number(match[2] || 0)) * 60 + Number(match[3] || 0)) * 60 + Number(match[4] || 0)) * 1000;
}

// A plain browser desk has a display and a browser unit and no VM unit.
export function plainBrowserDesk(session = {}) {
  const units = (Array.isArray(session.service_units) ? session.service_units : []).map((unit) => clean(unit));
  return units.some((unit) => /-xvfb\.service$/.test(unit))
    && units.some((unit) => /-(browser|chrome)\.service$/.test(unit))
    && !units.some((unit) => /-vm\.service$/.test(unit));
}

export function eligibility(session = {}, config, policy) {
  const slug = clean(session.slug).toLowerCase();
  if (!slug) return { eligible: false, reason: "no_slug" };
  if (session.managed === false || clean(session.type).toLowerCase() === "unmanaged") return { eligible: false, reason: "unmanaged" };
  if (config.exclude.has(slug)) return { eligible: false, reason: "excluded" };
  if (clean(session.type).toLowerCase() !== "desktop") return { eligible: false, reason: "service_browser" };
  if (config.vmSlugs.has(slug) || policy.classifyDesktop(session, { desktopVmSlugs: config.vmSlugs }) === "desktop_vm") {
    return { eligible: false, reason: "vm_desk" };
  }
  if (!plainBrowserDesk(session)) return { eligible: false, reason: "not_plain_browser_desk" };
  if (session.control?.stop !== true) return { eligible: false, reason: "stop_not_allowed" };
  return { eligible: true, reason: "eligible" };
}

// "active" is running. "partial" counts as running only while the browser
// itself runs (pa-3 runs its browser with the viewer units stopped).
export function runState(session = {}) {
  const status = clean(session.status || session.state).toLowerCase();
  if (status === "active" || status === "running") return { running: true, status };
  if (status === "partial") {
    const owner = clean(session.owner_service);
    const ownerUnit = owner.endsWith(".service") ? owner : `${owner}.service`;
    const states = Array.isArray(session.service_states) ? session.service_states : [];
    const browserUp = states.some((state) => clean(state.unit) === ownerUnit && clean(state.activeState) === "active");
    return { running: browserUp, status: browserUp ? "partial_browser_up" : status };
  }
  return { running: false, status: status || "unknown" };
}

export function effectiveLastInteractiveAt(prior, { nowMs, running, leaseActivityMs = 0, startedAtMs = 0 }) {
  const priorMs = timestamp(prior?.lastInteractiveAt);
  // First sight of a desk, or a desk that is not running, (re)starts the idle clock.
  if (!priorMs || !running || prior?.running !== true) return iso(nowMs);
  return iso(Math.min(nowMs, Math.max(priorMs, leaseActivityMs, startedAtMs)));
}

function minutes(ms) {
  return Math.floor(Math.max(0, ms) / 60_000);
}

export function planRun({ sessions = [], leasesPayload, ports, reservations, prior = {}, nowMs = Date.now(), config, policy }) {
  if (!leasesPayload || !Array.isArray(leasesPayload.desktopLeases)) throw new Error("lease_state_unreadable");
  if (!(ports instanceof Set)) throw new Error("connection_state_unreadable");
  if (!(reservations instanceof Map)) throw new Error("reservation_state_unreadable");
  const leases = activeLeaseMap(leasesPayload, nowMs);
  const leaseActivity = lastLeaseActivity(leasesPayload, nowMs);
  const rows = sessions.map((session) => ({ session, slug: clean(session.slug).toLowerCase(), ...eligibility(session, config, policy) }));
  const eligibleSlugs = rows.filter((row) => row.eligible).map((row) => row.slug);
  const pConfig = policyConfig(policy, config, eligibleSlugs);
  const priorDesks = prior.desks || {};
  const desks = {};
  const decisions = [];

  for (const row of rows) {
    const { session, slug } = row;
    if (!slug) continue;
    if (!row.eligible) {
      decisions.push({ slug, decision: "skip", reason: row.reason, status: clean(session.status) });
      continue;
    }
    const priorDesk = priorDesks[slug] || {};
    const run = runState(session);
    const leaseActive = leases.has(slug) || session.leased === true;
    const reservation = reservations.get(slug) || null;
    const reserved = reservationKind(reservation);
    const viewerConnected = ports.has(parsePort(session.upstream));
    const cdpConnected = ports.has(portFromUrl(session.cdp_url));
    const uptimeMs = parseUptimeMs(session.uptime);
    const startedAtMs = run.running && uptimeMs > 0 ? nowMs - uptimeMs : 0;
    const leaseActivityMs = leaseActivity.get(slug) || 0;
    const lastInteractiveAt = effectiveLastInteractiveAt(priorDesk, { nowMs, running: run.running, leaseActivityMs, startedAtMs });
    const policyResult = policy.evaluateDesktopPolicy({
      nowMs,
      prior: { ...priorDesk, lastInteractiveAt },
      session: { ...session, slug, status: run.running ? "active" : run.status },
      // A reservation keeps the desk like a lease and restarts its idle clock (see the header).
      leaseActive: leaseActive || !!reserved,
      connectionActive: viewerConnected || cdpConnected,
      resourceClass: "host_browser_desktop",
    }, pConfig);
    let decision = "keep";
    let reason;
    if (!run.running) reason = `not_running:${run.status}`;
    else if (leaseActive) reason = "leased";
    else if (reserved) reason = `reserved:${reserved}`;
    else if (viewerConnected) reason = "novnc_connected";
    else if (cdpConnected) reason = "cdp_connected";
    else if (policyResult.action === "stop") {
      decision = "stop";
      reason = "idle_timeout";
    } else if (policyResult.action !== "none") reason = `unexpected_policy_action:${policyResult.action}`;
    else if (!priorDesk.lastInteractiveAt || priorDesk.running !== true) reason = "idle_clock_started";
    else reason = "recent_activity";
    const recordedLastInteractive = policyResult.lastInteractiveAt || lastInteractiveAt;
    const idleMs = Math.max(0, nowMs - timestamp(recordedLastInteractive));
    desks[slug] = {
      firstObservedAt: priorDesk.firstObservedAt || iso(nowMs),
      lastObservedAt: iso(nowMs),
      running: run.running,
      status: run.status,
      lastInteractiveAt: recordedLastInteractive,
      lastLeaseActivityAt: leaseActivityMs ? iso(leaseActivityMs) : null,
      lastStopAt: priorDesk.lastStopAt || null,
      reserved: reserved || null,
      decision,
      reason,
    };
    decisions.push({
      slug,
      decision,
      reason,
      status: run.status,
      leaseActive,
      reserved: reserved || null,
      ...(reservation?.until ? { reservedUntil: reservation.until } : {}),
      viewerConnected,
      cdpConnected,
      lastInteractiveAt: recordedLastInteractive,
      lastLeaseActivityAt: desks[slug].lastLeaseActivityAt,
      idleMinutes: minutes(idleMs),
      idleMs,
    });
  }

  // Longest idle first; on a tie (all clocks start together) the desk whose
  // last lease is oldest, so long-abandoned desks go before recently used ones.
  const stops = decisions.filter((item) => item.decision === "stop").sort((a, b) => (
    b.idleMs - a.idleMs || timestamp(a.lastLeaseActivityAt) - timestamp(b.lastLeaseActivityAt)
  ));
  for (const item of stops.slice(MAX_STOPS_PER_RUN)) {
    item.decision = "deferred";
    item.reason = "one_stop_per_run";
    desks[item.slug].decision = "deferred";
    desks[item.slug].reason = "one_stop_per_run";
  }
  return {
    decisions,
    desks,
    stopSlug: stops[0]?.slug || null,
    idleMinutesThreshold: minutes(pConfig.desktopIdleStopMs),
  };
}

async function readJsonStrict(filePath) {
  return JSON.parse(await fs.readFile(filePath, "utf8"));
}

async function readJson(filePath, fallback) {
  try {
    return JSON.parse(await fs.readFile(filePath, "utf8"));
  } catch {
    return fallback;
  }
}

async function writeJsonAtomic(filePath, value) {
  await fs.mkdir(path.dirname(filePath), { recursive: true, mode: 0o700 });
  const temporary = `${filePath}.${process.pid}.tmp`;
  await fs.writeFile(temporary, `${JSON.stringify(value, null, 2)}\n`, { mode: 0o600 });
  await fs.rename(temporary, filePath);
}

function childEnv() {
  return { ...process.env, PYTHONDONTWRITEBYTECODE: "1" };
}

async function browserctl(config, args, timeoutMs) {
  const result = await execFileAsync(config.python, ["-S", "-B", config.browserctl, ...args], {
    encoding: "utf8",
    timeout: timeoutMs,
    maxBuffer: 20 * 1024 * 1024,
    env: childEnv(),
  });
  return result.stdout;
}

async function inventory(config) {
  const payload = JSON.parse(await browserctl(config, ["list", "--json", "--no-unmanaged"], 60_000));
  if (!Array.isArray(payload.sessions)) throw new Error("browserctl_inventory_invalid");
  return payload.sessions;
}

async function establishedPorts(config) {
  const result = await execFileAsync(config.ss, ["-Htn", "state", "established"], {
    encoding: "utf8",
    timeout: 10_000,
    maxBuffer: 20 * 1024 * 1024,
  });
  return parseEstablishedPorts(result.stdout);
}

function formatTable(plan, config, nowMs) {
  const header = ["DESK", "STATE", "LEASED", "RESERVED", "VIEWER", "CDP", "LAST LEASE", "IDLE", "DECISION", "REASON"];
  const rows = plan.decisions.map((item) => [
    item.slug,
    item.status || "",
    item.decision === "skip" ? "" : item.leaseActive ? "yes" : "no",
    item.decision === "skip" ? "" : item.reserved || "no",
    item.decision === "skip" ? "" : item.viewerConnected ? "yes" : "no",
    item.decision === "skip" ? "" : item.cdpConnected ? "yes" : "no",
    item.lastLeaseActivityAt ? `${minutes(nowMs - timestamp(item.lastLeaseActivityAt))}m ago` : item.decision === "skip" ? "" : "none",
    item.decision === "skip" ? "" : `${item.idleMinutes}m`,
    item.decision.toUpperCase(),
    item.reason,
  ]);
  const widths = header.map((title, index) => Math.max(title.length, ...rows.map((row) => String(row[index]).length)));
  const line = (row) => row.map((cell, index) => String(cell).padEnd(widths[index])).join("  ").trimEnd();
  return [
    `desk-idle-stop dry run at ${iso(nowMs)}; idle threshold ${plan.idleMinutesThreshold}m; enforce=${config.enforce ? "on" : "off"}; one stop per run`,
    line(header),
    ...rows.map(line),
    plan.stopSlug ? `next real run would stop: ${plan.stopSlug}` : "next real run would stop: nothing",
  ].join("\n");
}

export function stopMarkerPath(config, slug) {
  return path.join(config.markerDir, `stopping-${slug}.json`);
}

// Written before the last lease re-check, removed after the stop (see header).
async function claimStopMarker(config, slug) {
  await fs.mkdir(config.markerDir, { recursive: true, mode: 0o700 });
  const file = stopMarkerPath(config, slug);
  await fs.writeFile(file, `${JSON.stringify({ pid: process.pid, at: iso(Date.now()), desk: slug })}\n`, { mode: 0o600 });
  return file;
}

async function gather(config, reserve) {
  // Inventory first so browserctl's own CDP/VNC probes are closed before ss samples.
  const sessions = await inventory(config);
  const [leasesPayload, ports] = await Promise.all([readJsonStrict(config.leasesFile), establishedPorts(config)]);
  const slugs = [...new Set(sessions.map((session) => clean(session.slug).toLowerCase()).filter(Boolean))];
  return { sessions, leasesPayload, ports, reservations: await readReservations(reserve, slugs, config) };
}

export async function main(argv = process.argv.slice(2), env = process.env, out = process.stdout) {
  const dryRun = argv.includes("--dry-run");
  const command = argv.find((arg) => !arg.startsWith("--")) || (dryRun ? "run" : "");
  if (command !== "run") throw new Error("usage: desk-idle-stop.mjs run | --dry-run");
  const config = idleStopConfig(env);
  const policy = await loadPolicy(config.policyModule);
  const statePath = path.join(config.stateDir, "state.json");
  const prior = await readJson(statePath, { version: 1, desks: {} });
  const nowMs = Date.now();
  const lastRun = { startedAt: iso(nowMs), dryRun, enforce: config.enforce, ok: false, actions: [], errors: [] };
  let plan = null;
  try {
    const reserve = await loadReserveModule(config.reserveModule);
    const inputs = await gather(config, reserve);
    plan = planRun({ ...inputs, prior, nowMs, config, policy });
    if (dryRun) {
      out.write(`${formatTable(plan, config, nowMs)}\n`);
      return 0;
    }
    if (plan.stopSlug && config.enforce) {
      const marker = await claimStopMarker(config, plan.stopSlug);
      try {
        // Re-check the one desk right before stopping it.
        const [leasesPayload, ports] = await Promise.all([readJsonStrict(config.leasesFile), establishedPorts(config)]);
        const session = inputs.sessions.find((item) => clean(item.slug).toLowerCase() === plan.stopSlug);
        const recheckMs = Date.now();
        const leaseNow = activeLeaseMap(leasesPayload, recheckMs).has(plan.stopSlug);
        const activityNow = lastLeaseActivity(leasesPayload, recheckMs).get(plan.stopSlug) || 0;
        const connectedNow = ports.has(parsePort(session?.upstream)) || ports.has(portFromUrl(session?.cdp_url));
        const reservedNow = reservationKind((await readReservations(reserve, [plan.stopSlug], config, recheckMs)).get(plan.stopSlug));
        const idleSince = timestamp(plan.desks[plan.stopSlug].lastInteractiveAt);
        if (reservedNow) {
          plan.desks[plan.stopSlug].decision = "keep";
          plan.desks[plan.stopSlug].reason = `reserved_on_recheck:${reservedNow}`;
          plan.desks[plan.stopSlug].reserved = reservedNow;
          plan.desks[plan.stopSlug].lastInteractiveAt = iso(recheckMs);
          lastRun.actions.push({ desk: plan.stopSlug, action: "none", reason: `reserved_on_recheck:${reservedNow}` });
        } else if (leaseNow || connectedNow || activityNow > idleSince) {
          plan.desks[plan.stopSlug].decision = "keep";
          plan.desks[plan.stopSlug].reason = "activity_on_recheck";
          plan.desks[plan.stopSlug].lastInteractiveAt = iso(recheckMs);
          lastRun.actions.push({ desk: plan.stopSlug, action: "none", reason: "activity_on_recheck" });
        } else {
          await browserctl(config, ["stop", plan.stopSlug], 120_000);
          plan.desks[plan.stopSlug].lastStopAt = iso(Date.now());
          plan.desks[plan.stopSlug].running = false;
          lastRun.actions.push({ desk: plan.stopSlug, action: "stop", reason: "idle_timeout", idleMinutes: plan.decisions.find((item) => item.slug === plan.stopSlug)?.idleMinutes });
        }
      } finally {
        await fs.rm(marker, { force: true });
      }
    } else if (plan.stopSlug) {
      lastRun.actions.push({ desk: plan.stopSlug, action: "none", reason: "enforce_off_would_stop" });
    }
    lastRun.ok = true;
  } catch (error) {
    lastRun.errors.push(clean(error?.message || error) || "desk_idle_stop_failed");
    if (dryRun) throw error;
  } finally {
    if (!dryRun) {
      lastRun.completedAt = iso(Date.now());
      const state = { version: 1, desks: plan ? plan.desks : prior.desks || {}, lastRun };
      if (lastRun.ok) state.lastSuccessAt = lastRun.completedAt;
      else if (prior.lastSuccessAt) state.lastSuccessAt = prior.lastSuccessAt;
      await writeJsonAtomic(statePath, state);
      const keep = plan ? plan.decisions.filter((item) => item.decision !== "skip") : [];
      out.write(`${JSON.stringify({
        ok: lastRun.ok,
        enforce: config.enforce,
        actions: lastRun.actions,
        errors: lastRun.errors,
        eligible: keep.length,
        idle: keep.filter((item) => item.decision === "stop" || item.decision === "deferred").map((item) => item.slug),
      })}\n`);
    }
  }
  return lastRun.ok ? 0 : 1;
}

const invokedPath = process.argv[1] ? pathToFileURL(path.resolve(process.argv[1])).href : "";
if (import.meta.url === invokedPath) {
  main().then((code) => {
    process.exitCode = code;
  }).catch((error) => {
    process.stderr.write(`${clean(error?.message || error) || "desk_idle_stop_failed"}\n`);
    process.exitCode = 1;
  });
}
