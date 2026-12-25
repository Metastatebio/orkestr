#!/usr/bin/node
// Desk reservations, kept in V2 Core (2026-11-27; otcan/orkestr "Desk reservations in Core", migration 0103). Shared
// by desk-form, its customer copies, desk-login-auto and desk-idle-stop; installed root-owned as
// /usr/local/libexec/orkestr-desk-reserve/desk-reserve.mjs and pinned by sha256 in the desk tools.
//
// Why: the V2 desktop lease lasts one tool step. On 2026-11-26 chat-b handed pa-4 to the owner for a registrar
// sign-in, and Chat A worked on pa-4 (fill, select, click, solve-captcha) while the owner was connected to it. The
// first version of this module (PR #255) kept the reservations in /var/lib/orkestr-desk-reserve and only the tools that
// read it honoured them; desk-captcha, desktop-control, the operator desk-login, the Google password sync and every
// other grant caller took the one-step lease and ignored them, and Virtual Desks showed a reserved desk as free.
//
// Now V2 Core holds them and refuses the acquire itself, for every tool (docs/v2/conversation-resources.md, "Desk
// reservations between steps"):
//   task           every acquire of a chat makes or extends its task to 10 minutes past the lease (V2 does it; touch()
//                  is a no-op); `reserve --minutes N` keeps it longer (at most 120); `unreserve` ends it.
//   owner_handoff  `handoff` (desk-form, or desk-login-auto --share for the link's lifetime): no chat acts on the desk,
//                  the handing chat included (desk_handed_to_owner), until its `handback` or the end time.
//   owner_viewer   the owner opened a link through Virtual Desks (Link, or Open in a chat): until it expires only the chat
//                  holding the desk's task keeps working.
// This module is the tools' client of those routes, with the chat's own desktop grant (its grantEnvFile in desk-form's
// conversations.json, read here as root). It adds one host check V2 cannot make: the owner's viewer connected to the desk's
// noVNC port (frontend registry `upstream`), seen twice OWNER_SAMPLE_GAP_MS apart, through a link V2 did not record
// (an older one). Then too only the chat holding the desk's task keeps working; every other chat gets desk_busy,
// holder owner_connected, and cannot reserve or hand over the desk meanwhile (that would make it the holder). A desk
// link (op "share") is still allowed by this check: it changes nothing on the desk.
// Every refusal names the holder (kind, chat name, until; never another chat's conversation id) and up to three free
// desks (V2's, for this chat's own desks first, then SUGGEST_DESKS, minus desks the owner is connected to).
// V2 down, or a V2 without the routes: the tools refuse with reservation_state_unavailable (exit 78), as the acquire
// would.
import { readFileSync, lstatSync } from "node:fs";
import { execFile } from "node:child_process";
import { fileURLToPath } from "node:url";

export const V2_URL = "http://127.0.0.1:19822";
export const FRONTEND_REGISTRY = "/home/openclaw/.codex-ops/data/frontend-registry.json";
export const CHAT_CONFIG = "/etc/orkestr/desk-form/conversations.json";
export const SS = "/usr/bin/ss";
export const TASK_GRACE_MS = 10 * 60_000;
export const RESERVE_DEFAULT_MS = 30 * 60_000;
export const RESERVE_MAX_MS = 120 * 60_000;
export const HANDOFF_DEFAULT_MS = 30 * 60_000;
export const HANDOFF_MAX_MS = 120 * 60_000;
export const OWNER_SAMPLE_GAP_MS = 1200;
export const SUGGEST_DESKS = ["pa-3", "pa-4"];
export const V2_TIMEOUT_MS = 15_000;
// Runs that only read or change the reservation itself: they never take the desk's lease.
export const STATUS_OPS = new Set(["reservation", "unreserve", "handback"]);
// Runs that change the reservation under the desk's lease and do nothing on the desk.
export const RESERVE_OPS = new Set(["reserve", "handoff"]);
// Runs that change nothing on the desk (a desk link): not refused for the owner's connection alone. reserve and handoff are
// refused for a chat that does not hold the desk's task: either would make it the holder while the owner is on the desk.
export const NO_DESK_OPS = new Set(["share"]);
// Desk slugs as V2 accepts them (lowercase, digits, "-" and "_", at most 64).
const SLUG = /^[a-z0-9][a-z0-9_-]{0,63}$/;
const GRANT = /^[0-9a-f]{64}$/;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const LABEL = /^[a-z0-9][a-z0-9-]{0,62}$/;
const KINDS = new Set(["task", "owner_handoff", "owner_viewer"]);
const CHANGE_CODES = new Set(["desk_busy", "desk_handed_to_owner", "no_handoff_of_this_chat", "reservation_of_another_chat",
  "reservation_until_invalid", "desktop_not_granted", "desktop_binding_required"]);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const iso = (ms) => new Date(ms).toISOString();
const reserveError = (code) => Object.assign(new Error(code), { reason: code });

// ---- the chat's grant and V2 ----------------------------------------------------------------------------------------
function trustedFile(path, { noOtherRead = false } = {}, opts = {}) {
  if (opts.requireRoot === false) return;
  const st = lstatSync(path);
  if (!st.isFile() || st.uid !== 0 || (st.mode & 0o022) || (noOtherRead && (st.mode & 0o004))) throw reserveError("reservation_state_unavailable");
}
const readJson = (path) => JSON.parse(readFileSync(path, "utf8"));
function chatConfig(opts = {}) {
  const path = opts.configPath || CHAT_CONFIG;
  try { trustedFile(path, {}, opts); return readJson(path); } catch { throw reserveError("reservation_state_unavailable"); }
}

// The chat's own V2 desktop grant (64 hex): the caller's (opts.grant, e.g. desk-login-auto's own discovery), else
// from its grantEnvFile in desk-form's conversations.json.
export function grantFor(conv, opts = {}) {
  if (opts.grant !== undefined) {
    if (GRANT.test(String(opts.grant))) return opts.grant;
    throw reserveError("reservation_state_unavailable");
  }
  if (!UUID.test(String(conv))) throw reserveError("reservation_conversation_invalid");
  const file = chatConfig(opts)?.conversations?.[conv]?.grantEnvFile;
  if (typeof file !== "string" || !file.startsWith("/")) throw reserveError("reservation_conversation_not_configured");
  try {
    trustedFile(file, { noOtherRead: true }, opts);
    const m = readFileSync(file, "utf8").match(/^ORKESTR_V2_DESKTOP_GRANT=([0-9a-f]{64})\s*$/m);
    if (m) return m[1];
  } catch {}
  throw reserveError("reservation_state_unavailable");
}

// One V2 call with the chat's grant: { status, body }. Transport failure throws reservation_state_unavailable.
async function v2(method, conv, path, body, opts = {}) {
  const grant = grantFor(conv, opts);
  const doFetch = opts.fetch || fetch;
  let res;
  try {
    res = await doFetch(`${opts.v2Url || V2_URL}/api/v2/conversations/${conv}${path}`, {
      method, signal: AbortSignal.timeout(opts.timeoutMs || V2_TIMEOUT_MS),
      headers: { Accept: "application/json", ...(body ? { "Content-Type": "application/json" } : {}), "X-Orkestr-Desktop-Grant": grant },
      ...(body ? { body: JSON.stringify(body) } : {}),
    });
  } catch { throw reserveError("reservation_state_unavailable"); }
  let parsed = null;
  try { parsed = await res.json(); } catch {}
  return { status: res.status, body: parsed };
}

// A V2 reservation as the tools show it (the 2026-11-26 shape): { kind, chat, mine, until, for? }.
export function holderView(v) {
  if (!v || !KINDS.has(v.kind)) return null;
  const chat = typeof v.chat === "string" && v.chat ? { chat: v.chat } : {};
  return { kind: v.kind, ...chat, mine: v.mine === true, until: iso(Number(v.until_ms) || 0),
    ...(v.kind !== "task" ? { for: "owner" } : {}) };
}

// The desk as the chat sees it in V2: { verdict, holder, reservation, owner_viewer, free_desks } (V2's fields).
export async function v2State({ desk, conv, candidates = [] }, opts = {}) {
  if (!SLUG.test(String(desk))) throw reserveError("reservation_desk_invalid");
  const list = [...new Set(candidates.filter((d) => SLUG.test(d) && d !== desk))].slice(0, 16);
  const query = list.length ? `?candidates=${list.join(",")}` : "";
  const { status, body } = await v2("GET", conv, `/desktops/${desk}/reservation${query}`, null, opts);
  if (status !== 200 || !body || typeof body.verdict !== "string") {
    throw Object.assign(reserveError("reservation_state_unavailable"), { grantRejected: status === 401 || status === 403 });
  }
  return body;
}

// ---- decisions (pure) -------------------------------------------------------------------------------------------------
// the owner's connection seen on the host, after V2 allowed the step: only the chat holding the desk's task goes on.
// `reservation` is V2's claim on the desk as this chat sees it. Returns { allow } or { allow: false, error, holder, hint }.
export function decide({ reservation = null, op, ownerConnected = false, desk = "" }) {
  const holder = reservation?.kind === "task" && reservation.mine === true;
  if (ownerConnected && !holder && !NO_DESK_OPS.has(op)) {
    return { allow: false, error: "desk_busy", holder: { kind: "owner_connected", for: "owner" },
      hint: `the owner is connected to ${desk} right now and no task of your chat holds it; nothing was done. Use a free desk, or wait until he leaves it.` };
  }
  return { allow: true };
}

// The refusal text for a V2 verdict (the module's wording; V2 sends its own on a refused acquire).
export function refusalHint(error, holder, desk) {
  const until = holder?.until || "its end";
  if (error === "desk_handed_to_owner") {
    return `You handed ${desk} to the owner until ${until}; nothing was done. No chat acts on it meanwhile, you neither. When he says he is done, run handback (then continue here), or wait for the time to end.`;
  }
  if (holder?.kind === "owner_handoff") return `the owner is using ${desk} (handed to him by ${holder.chat || "another chat"}) until ${until}; nothing was done. Use a free desk.`;
  if (holder?.kind === "owner_viewer") return `the owner is viewing ${desk} through his desk link until ${until} and no task of your chat holds it; nothing was done. Use a free desk, or wait.`;
  return `${desk} is reserved for another chat's task (${holder?.chat || "another chat"}) until ${until}; nothing was done. Use a free desk, or wait.`;
}

// ---- owner connected ----------------------------------------------------------------------------------------------
export function upstreamPort(registry, desk) {
  const s = (Array.isArray(registry?.sessions) ? registry.sessions : []).find((x) => x && x.slug === desk);
  const m = String(s?.upstream || "").match(/^127\.0\.0\.1:(\d{2,5})$/);
  return m ? Number(m[1]) : 0;
}
// Loopback ports in `ss -Htn state established` output (local and peer columns).
export function connectedLoopbackPorts(text = "") {
  const ports = new Set();
  for (const line of String(text).split("\n")) {
    for (const field of line.trim().split(/\s+/)) {
      const m = field.match(/^(?:127\.0\.0\.1|\[::ffff:127\.0\.0\.1\]):(\d{1,5})$/);
      if (m) ports.add(Number(m[1]));
    }
  }
  return ports;
}
const runSs = (ss) => new Promise((done, fail) => execFile(ss, ["-Htn", "state", "established"],
  { timeout: 5000, maxBuffer: 4 << 20, encoding: "utf8", env: { PATH: "/usr/bin:/bin", LANG: "C.UTF-8" } },
  (err, stdout) => (err ? fail(err) : done(stdout))));
const registryOf = (opts) => { try { return opts.registry || readJson(opts.registryPath || FRONTEND_REGISTRY); } catch { return {}; } };

// { connected, known, port }. Not known (no port, ss failed) counts as not connected, with known: false.
export async function ownerConnected(desk, opts = {}) {
  const port = upstreamPort(registryOf(opts), desk);
  if (!port) return { connected: false, known: false, port: 0 };
  const samples = opts.samples ?? 2, read = opts.readSs || (() => runSs(opts.ss || SS));
  for (let i = 0; i < samples; i++) {
    let ports;
    try { ports = connectedLoopbackPorts(await read()); } catch { return { connected: false, known: false, port }; }
    if (!ports.has(port)) return { connected: false, known: true, port };
    if (i < samples - 1) await sleep(opts.gapMs ?? OWNER_SAMPLE_GAP_MS);
  }
  return { connected: true, known: true, port };
}

// V2's free desks, minus desks this host does not serve and desks the owner is connected to.
async function hostFree(free, opts) {
  const registry = registryOf(opts);
  let ports = new Set();
  try { ports = connectedLoopbackPorts(await (opts.readSs || (() => runSs(opts.ss || SS)))()); } catch {}
  return (Array.isArray(free) ? free : []).filter((d) => SLUG.test(d) && upstreamPort(registry, d) && !ports.has(upstreamPort(registry, d))).slice(0, 3);
}

// ---- what the tools call ----------------------------------------------------------------------------------------------
export function chatLabel(conv, opts = {}) {
  try {
    const l = readJson(opts.labelsPath || opts.configPath || CHAT_CONFIG)?.conversations?.[conv]?.label;
    if (typeof l === "string" && LABEL.test(l)) return l;
  } catch {}
  return `chat-${String(conv).slice(0, 8)}`;
}

const candidatesFor = (ownDesks) => [...(Array.isArray(ownDesks) ? ownDesks : []), ...SUGGEST_DESKS];

// The gate before (parent) and inside (held child, shorter gap) a run: V2's verdict, then the owner's connection on the
// host. { allow, reservation, owner } or { allow: false, error, extra } with extra = { desk, holder, free_desks, hint }.
// Free desks are asked for only on a refusal (V2 then also reads the host's desks).
export async function gate({ desk, conv, op, ownDesks = [] }, opts = {}) {
  const st = await v2State({ desk, conv }, opts);
  let error, holder, hint;
  if (st.verdict !== "allowed") {
    error = st.verdict === "desk_handed_to_owner" ? "desk_handed_to_owner" : "desk_busy";
    holder = holderView(st.holder);
    hint = refusalHint(error, holder, desk);
  } else {
    const owner = await ownerConnected(desk, { ...opts, samples: opts.samples ?? 2 });
    const verdict = decide({ reservation: st.reservation, op, ownerConnected: owner.connected, desk });
    if (verdict.allow) return { allow: true, reservation: holderView(st.reservation), owner };
    ({ error, holder, hint } = verdict);
  }
  let free = [];
  if (error === "desk_busy") {
    try { free = await hostFree((await v2State({ desk, conv, candidates: candidatesFor(ownDesks) }, opts)).free_desks, opts); } catch {}
  }
  return { allow: false, error, extra: { desk, holder, free_desks: free,
    hint: hint + (free.length ? ` Free now: ${free.join(", ")}.` : error === "desk_busy" ? " No other desk is free right now." : "") } };
}

// After a run: nothing to do. V2 made or extended the chat's task when it recorded the run's lease.
export function touch() {
  return null;
}

// reserve | handoff | unreserve | handback by `conv`. Returns { reservation, changed } or throws Error(code).
export async function change({ op, desk, conv, minutes, untilMs }, opts = {}) {
  if (!["reserve", "handoff", "unreserve", "handback"].includes(op)) throw reserveError("reservation_op_invalid");
  if (!SLUG.test(String(desk))) throw reserveError("reservation_desk_invalid");
  const body = { op };
  if (minutes !== undefined && minutes !== null && minutes !== "") {
    const n = Number(minutes);
    const max = (op === "handoff" ? HANDOFF_MAX_MS : RESERVE_MAX_MS) / 60_000;
    if (!["reserve", "handoff"].includes(op) || !Number.isInteger(n) || n < 1 || n > max) throw reserveError("reservation_minutes_invalid");
    body.minutes = n;
  }
  if (op === "handoff" && Number.isFinite(untilMs)) {
    if (body.minutes) throw reserveError("reservation_minutes_invalid");
    body.until_ms = Math.trunc(untilMs);
  }
  const { status, body: answer } = await v2("POST", conv, `/desktops/${desk}/reservation`, body, opts);
  if (status === 200 && answer && typeof answer.verdict === "string") {
    return { reservation: holderView(answer.reservation), changed: true, ...(answer.owner_viewer ? { owner_viewer: holderView(answer.owner_viewer) } : {}) };
  }
  if (status === 400) throw reserveError(op === "handoff" && body.until_ms ? "reservation_until_invalid" : "reservation_minutes_invalid");
  if (status === 409 && CHANGE_CODES.has(answer?.code)) {
    throw Object.assign(reserveError(answer.code), { holder: holderView(answer.holder), free_desks: Array.isArray(answer.free_desks) ? answer.free_desks : [] });
  }
  throw reserveError("reservation_state_unavailable");
}

export async function status({ desk, conv, ownDesks = [] }, opts = {}) {
  const st = await v2State({ desk, conv, candidates: candidatesFor(ownDesks) }, opts);
  const owner = await ownerConnected(desk, { ...opts, samples: 1 });
  return { desk, reservation: holderView(st.reservation), ...(st.owner_viewer ? { owner_viewer: holderView(st.owner_viewer) } : {}),
    owner_connected: owner.connected, ...(owner.known ? {} : { owner_check: "unavailable" }), free_desks: await hostFree(st.free_desks, opts) };
}

// Every reservation that still holds, for desk-idle-stop and the operator: Map desk -> [{ kind, chat, until }]. Read
// with the grant of opts.conversation, else of the first chat in desk-form's conversations.json whose grant works (a
// chat's grant lists every reservation by chat name).
export async function listReservations(opts = {}) {
  for (const conv of listingChats(opts)) {
    // A chat whose grant file cannot be read is skipped (nothing was asked); V2 not answering stops the listing.
    let grant;
    try { grant = grantFor(conv, opts); } catch { continue; }
    const answer = await v2("GET", conv, "/desktop-reservations", null, { ...opts, grant });
    if (answer.status === 401 || answer.status === 403) continue;
    if (answer.status !== 200 || !Array.isArray(answer.body?.reservations)) throw reserveError("reservation_state_unavailable");
    const out = new Map();
    for (const r of answer.body.reservations) {
      if (!r || !SLUG.test(String(r.desk)) || !KINDS.has(r.kind)) continue;
      const list = out.get(r.desk) || [];
      list.push({ kind: r.kind, ...(r.chat ? { chat: String(r.chat) } : {}), until: iso(Number(r.until_ms) || 0) });
      out.set(r.desk, list);
    }
    return out;
  }
  throw reserveError("reservation_state_unavailable");
}

const listingChats = (opts) => (opts.conversation ? [opts.conversation]
  : Object.keys(chatConfig(opts)?.conversations || {}).filter((c) => UUID.test(c)));

// The latest lease of each desk, of any chat, for desk-idle-stop: Map desk -> { active, lastActivityMs } or null when the
// desk was never leased. Read with the same choice of grant as listReservations; any unreadable answer throws.
export async function deskLeases(desks, opts = {}) {
  for (const conv of listingChats(opts)) {
    let grant;
    try { grant = grantFor(conv, opts); } catch { continue; }
    const out = new Map();
    let rejected = false;
    for (const desk of desks) {
      let lease;
      try { ({ lease } = await v2State({ desk, conv }, { ...opts, grant })); } catch (e) {
        if (!e.grantRejected) throw e;
        rejected = true;
        break;
      }
      // null is "never leased"; an answer without the field is an older Core's, which cannot tell.
      if (lease === undefined || lease && (typeof lease.active !== "boolean" || !Number.isFinite(lease.last_activity_ms))) throw reserveError("reservation_state_unavailable");
      out.set(desk, lease ? { active: lease.active, lastActivityMs: lease.last_activity_ms } : null);
    }
    if (rejected) continue; // this chat's grant was withdrawn: ask with the next one
    return out;
  }
  throw reserveError("reservation_state_unavailable");
}

// ---- operator CLI (root): node desk-reserve.mjs status <desk> -------------------------------------------------------
// Freeing a desk is the owner's "Free desk" on Virtual Desks (or the holding chat's unreserve / handback).
if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  const [cmd, desk] = process.argv.slice(2);
  const say = (o, code = 0) => { process.stdout.write(JSON.stringify(o) + "\n"); process.exit(code); };
  if (process.getuid() !== 0) say({ ok: false, error: "must_run_as_root" }, 64);
  if (cmd === "clear") say({ ok: false, error: "use_free_desk_on_virtual_desks", hint: "The owner frees a desk on Virtual Desks (Free desk); the holding chat runs unreserve or handback." }, 64);
  if (cmd !== "status" || !SLUG.test(String(desk))) say({ ok: false, error: "usage: desk-reserve.mjs status <desk>" }, 64);
  try {
    const all = await listReservations();
    const owner = await ownerConnected(desk, { samples: 1 });
    say({ ok: true, desk, reservations: all.get(desk) || [], owner_connected: owner.connected });
  } catch (e) { say({ ok: false, error: e?.reason || "reservation_state_unavailable" }, 78); }
}
