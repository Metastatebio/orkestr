// Desk idle shutdown (owner decision 2026-11-12: stop every idle desk after 30 minutes).
//
//   node --test ops/desk-idle-stop/tests/desk-idle-stop.test.mjs
//
// The decision core is the installed resource-lifecycle watchdog module
// (override with DESK_IDLE_STOP_POLICY_MODULE). Importing it does not start it.
// Everything runs unprivileged against stubs: no desk, lease or unit is touched.
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, existsSync, chmodSync, copyFileSync, readdirSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const DIR = fileURLToPath(new URL("..", import.meta.url));
const SCRIPT = path.join(DIR, "desk-idle-stop.mjs");
const POLICY_MODULE = process.env.DESK_IDLE_STOP_POLICY_MODULE || "/usr/local/lib/orkestr/resource-lifecycle-watchdog.mjs";
// Desk reservations (2026-11-27): the real reservation module of this repo, copied 0644 (the checkout may be group-writable).
const RESERVE_SOURCE = path.join(DIR, "..", "desk.reserve", "desk-reserve.mjs");
function reserveCopy(root) {
  const file = path.join(root, "desk-reserve.mjs");
  copyFileSync(RESERVE_SOURCE, file);
  chmodSync(file, 0o644);
  return file;
}

const m = await import(pathToFileURL(SCRIPT).href);
const policy = await m.loadPolicy(POLICY_MODULE);
const config = m.idleStopConfig({ ORKESTR_DESK_IDLE_STOP_EXCLUDE: "whatsapp-bridge,example-private-desk" });
const NOW = Date.parse("2026-11-12T10:00:00.000Z");
const ago = (minutes) => new Date(NOW - minutes * 60_000).toISOString();

function desk(slug, extra = {}) {
  return {
    slug,
    type: "desktop",
    status: "active",
    managed: true,
    upstream: `127.0.0.1:${16000 + slug.length}`,
    cdp_url: `http://127.0.0.1:${19000 + slug.length}`,
    owner_service: `${slug}-browser`,
    service_units: ["xvfb", "wm", "browser", "x11vnc", "novnc"].map((role) => `${slug}-${role}.service`),
    service_states: ["xvfb", "wm", "browser", "x11vnc", "novnc"].map((role) => ({ unit: `${slug}-${role}.service`, activeState: "active" })),
    control: { start: true, stop: true, restart: true, health: true },
    uptime: "6-01:00:00",
    ...extra,
  };
}

const seen = (minutesIdle) => ({ running: true, lastInteractiveAt: ago(minutesIdle), firstObservedAt: ago(600) });

// A desk's latest lease as the reservation module's deskLeases() answers it.
const lease = (desk, active, minutesAgo, nowMs = NOW) => [desk, { active, lastActivityMs: nowMs - minutesAgo * 60_000 }];

function plan({ sessions, leases = [], ports = new Set(), reservations = new Map(), prior = {}, cfg = config }) {
  return m.planRun({ sessions, leases: new Map(leases), ports, reservations, prior: { desks: prior }, nowMs: NOW, config: cfg, policy });
}

const decisionOf = (result, slug) => result.decisions.find((item) => item.slug === slug);

test("importing the script for tests does not start it", () => {
  assert.equal(typeof m.planRun, "function");
  assert.equal(typeof policy.evaluateDesktopPolicy, "function");
});

test("WhatsApp service browsers, VMs and non-browser desks are never eligible", () => {
  const sessions = [
    { slug: "whatsapp-bridge", type: "service", status: "active", service_units: ["codex-whatsapp-bridge.service"], control: { restart: true } },
    { slug: "example-private-desk", type: "service", status: "active", service_units: ["example-private-desk.service"], control: { restart: true } },
    desk("android-emulator", { service_units: ["android-emulator-xvfb.service", "android-emulator-desk.service"] }),
    desk("wa-windows", { service_units: ["wa-windows-vm.service", "wa-windows-novnc.service"] }),
    desk("oss-acceptance", { service_units: ["oss-acceptance-vm.service", "oss-acceptance-novnc.service"] }),
    desk("other-vm", { service_units: ["other-vm-xvfb.service", "other-vm-browser.service", "other-vm-vm.service"] }),
    desk("some-service", { type: "service" }),
  ];
  const prior = Object.fromEntries(sessions.map((session) => [session.slug, seen(600)]));
  const result = plan({ sessions, prior });
  for (const item of result.decisions) assert.equal(item.decision, "skip", item.slug);
  assert.equal(result.stopSlug, null);
  assert.equal(decisionOf(result, "whatsapp-bridge").reason, "excluded");
  assert.equal(decisionOf(result, "android-emulator").reason, "vm_desk");
  assert.equal(decisionOf(result, "other-vm").reason, "not_plain_browser_desk");
  assert.equal(decisionOf(result, "some-service").reason, "service_browser");
});

test("the deny-list comes from host configuration; the packaged default is empty", () => {
  assert.equal(m.DEFAULT_EXCLUDE.length, 0);
  assert.equal(m.idleStopConfig({}).exclude.size, 0);
  const cfg = m.idleStopConfig({ ORKESTR_DESK_IDLE_STOP_EXCLUDE: "example-private-desk,whatsapp-bridge" });
  assert.equal(cfg.exclude.has("example-private-desk"), true);
  const dir = mkdtempSync(path.join(tmpdir(), "deny-"));
  writeFileSync(path.join(dir, "deny.txt"), "example-file-desk\n");
  assert.equal(m.idleStopConfig({ ORKESTR_DESK_IDLE_STOP_EXCLUDE_FILE: path.join(dir, "deny.txt") }).exclude.has("example-file-desk"), true);
  const result = plan({ sessions: [desk("example-private-desk")], prior: { "example-private-desk": seen(120) }, cfg });
  assert.equal(decisionOf(result, "example-private-desk").reason, "excluded");
});

test("an idle running desk is stopped after 30 minutes and not before", () => {
  const result = plan({ sessions: [desk("pa"), desk("pa-2")], prior: { pa: seen(31), "pa-2": seen(29) } });
  assert.equal(decisionOf(result, "pa").decision, "stop");
  assert.equal(decisionOf(result, "pa-2").decision, "keep");
  assert.equal(decisionOf(result, "pa-2").reason, "recent_activity");
  assert.equal(result.stopSlug, "pa");
});

test("a leased desk is kept however long it looks idle", () => {
  const leases = [lease("pa", true, 300)];
  const result = plan({ sessions: [desk("pa")], leases, prior: { pa: seen(600) } });
  assert.equal(decisionOf(result, "pa").decision, "keep");
  assert.equal(decisionOf(result, "pa").reason, "leased");
  assert.equal(result.desks.pa.lastInteractiveAt, new Date(NOW).toISOString());
});

test("session.leased keeps a desk", () => {
  const result = plan({ sessions: [desk("pa", { leased: true })], prior: { pa: seen(600) } });
  assert.equal(decisionOf(result, "pa").reason, "leased");
});

test("an open noVNC viewer or a CDP client keeps a desk", () => {
  const sessions = [desk("pa"), desk("pa-22")];
  const ports = new Set([m.parsePort(sessions[0].upstream), m.portFromUrl(sessions[1].cdp_url)]);
  const result = plan({ sessions, ports, prior: { pa: seen(600), "pa-22": seen(600) } });
  assert.equal(decisionOf(result, "pa").reason, "novnc_connected");
  assert.equal(decisionOf(result, "pa-22").reason, "cdp_connected");
  assert.equal(result.stopSlug, null);
});

test("an ended lease does not hold a desk, but counts as recent activity", () => {
  const leases = [lease("linkedin", false, 2), lease("pa", false, 45)];
  const result = plan({ sessions: [desk("linkedin"), desk("pa")], leases, prior: { linkedin: seen(120), pa: seen(120) } });
  // Chats lease in short bursts: a lease released 2 minutes ago keeps the desk.
  assert.equal(decisionOf(result, "linkedin").decision, "keep");
  assert.equal(decisionOf(result, "linkedin").idleMinutes, 2);
  assert.equal(decisionOf(result, "pa").decision, "stop");
});

test("the first sight of a desk starts the idle clock instead of stopping it", () => {
  const result = plan({ sessions: [desk("pa")], prior: {} });
  assert.equal(decisionOf(result, "pa").decision, "keep");
  assert.equal(decisionOf(result, "pa").reason, "idle_clock_started");
  assert.equal(result.desks.pa.lastInteractiveAt, new Date(NOW).toISOString());
});

test("a stopped desk is kept, and a restarted desk is not stopped on its old idle time", () => {
  const stopped = plan({ sessions: [desk("pa", { status: "inactive", uptime: null })], prior: { pa: seen(600) } });
  assert.equal(decisionOf(stopped, "pa").reason, "not_running:inactive");
  const after = plan({ sessions: [desk("pa", { uptime: "02:00" })], prior: { pa: { ...stopped.desks.pa, lastInteractiveAt: ago(300) } } });
  assert.equal(decisionOf(after, "pa").decision, "keep");
  // Restarted between two runs without a stopped observation: its uptime resets the clock.
  const restarted = plan({ sessions: [desk("pa", { uptime: "05:00" })], prior: { pa: seen(600) } });
  assert.equal(decisionOf(restarted, "pa").decision, "keep");
  assert.equal(decisionOf(restarted, "pa").idleMinutes, 5);
});

test("a partial desk counts as running only while its browser runs", () => {
  const partialStates = (browser) => ["xvfb", "wm", "browser", "x11vnc", "novnc"].map((role) => ({
    unit: `pa-3-${role}.service`,
    activeState: role === "browser" ? browser : ["x11vnc", "novnc"].includes(role) ? "inactive" : "active",
  }));
  const up = plan({ sessions: [desk("pa-3", { status: "partial", service_states: partialStates("active") })], prior: { "pa-3": seen(60) } });
  assert.equal(decisionOf(up, "pa-3").decision, "stop");
  const down = plan({ sessions: [desk("pa-3", { status: "partial", service_states: partialStates("inactive") })], prior: { "pa-3": seen(60) } });
  assert.equal(decisionOf(down, "pa-3").reason, "not_running:partial");
});

test("at most one desk is stopped per run, the longest idle first", () => {
  const result = plan({ sessions: [desk("pa"), desk("pa-2"), desk("pa-4")], prior: { pa: seen(40), "pa-2": seen(200), "pa-4": seen(90) } });
  assert.equal(result.stopSlug, "pa-2");
  assert.deepEqual(result.decisions.map((item) => item.decision), ["deferred", "stop", "deferred"]);
});

test("on an idle tie the desk with the oldest lease is stopped first", () => {
  const leases = [lease("pa", false, 199), lease("hosting", false, 8_999)];
  const result = plan({ sessions: [desk("pa"), desk("hosting"), desk("arbis")], leases, prior: { pa: seen(60), hosting: seen(60), arbis: seen(60) } });
  // arbis has no lease at all, hosting's is oldest, pa's is newest.
  assert.equal(result.stopSlug, "arbis");
  const withoutArbis = plan({ sessions: [desk("pa"), desk("hosting")], leases, prior: { pa: seen(60), hosting: seen(60) } });
  assert.equal(withoutArbis.stopSlug, "hosting");
});

test("the decision never restarts a desk, even when it is huge and old", () => {
  const sessions = [desk("pa", { uptime: "30-00:00:00" })];
  const result = plan({ sessions, prior: { pa: seen(1) } });
  assert.equal(decisionOf(result, "pa").decision, "keep");
  const pConfig = m.policyConfig(policy, config, ["pa"]);
  const direct = policy.evaluateDesktopPolicy({
    nowMs: NOW,
    prior: { ...seen(1), firstObservedAt: ago(9_000), lastRestartAt: null },
    session: { slug: "pa", type: "desktop", status: "active" },
    rssBytes: 64 * 1024 ** 3,
    uptimeMs: 30 * 86_400_000,
    resourceClass: "host_browser_desktop",
  }, pConfig);
  assert.equal(direct.action, "none");
});

test("unreadable lease, connection or reservation state stops the run instead of counting as unleased", () => {
  assert.throws(() => m.planRun({ sessions: [desk("pa")], leases: null, ports: new Set(), reservations: new Map(), prior: {}, nowMs: NOW, config, policy }), /lease_state_unreadable/);
  assert.throws(() => m.planRun({ sessions: [desk("pa")], leases: new Map(), ports: null, reservations: new Map(), prior: {}, nowMs: NOW, config, policy }), /connection_state_unreadable/);
  assert.throws(() => m.planRun({ sessions: [desk("pa")], leases: new Map(), ports: new Set(), prior: {}, nowMs: NOW, config, policy }), /reservation_state_unreadable/);
  assert.throws(() => m.policyConfig(policy, m.idleStopConfig({ ORKESTR_DESK_IDLE_STOP_IDLE: "1m" }), []), /idle_threshold_below_5m/);
});

// Desk reservations (2026-11-27): pa-4 was stopped after ~31 idle minutes on 2026-11-26 20:53Z and 2026-11-27 10:53Z,
// by leases and connections alone.
test("a desk with a task reservation or an owner handoff is kept however long it looks idle, and its clock restarts", () => {
  const until = new Date(NOW + 60 * 60_000).toISOString();
  const reservations = new Map([
    ["pa-4", { kind: "task", until }],
    ["pa-3", { kind: "owner_handoff", until }],
    ["hosting", { warning: "reservation_state_unreadable" }],
    // Since 2026-11-27 (reservations in V2): the owner's viewing link keeps the desk he is about to open.
    ["pa-2", { kind: "owner_viewer", until }],
    ["pa", null],
  ]);
  const result = plan({ sessions: [desk("pa-4"), desk("pa-3"), desk("hosting"), desk("pa-2"), desk("pa")], reservations,
    prior: { "pa-4": seen(31), "pa-3": seen(600), hosting: seen(600), "pa-2": seen(600), pa: seen(40) } });
  assert.deepEqual(["pa-4", "pa-3", "hosting", "pa-2", "pa"].map((slug) => [decisionOf(result, slug).decision, decisionOf(result, slug).reason]),
    [["keep", "reserved:task"], ["keep", "reserved:owner_handoff"], ["keep", "reserved:unreadable"], ["keep", "reserved:owner_viewer"], ["stop", "idle_timeout"]]);
  assert.equal(result.stopSlug, "pa");
  assert.equal(decisionOf(result, "pa-4").reservedUntil, until);
  assert.equal(result.desks["pa-4"].reserved, "task");
  assert.equal(result.desks.pa.reserved, null);
  // The idle clock starts again: after the reservation ends the desk gets its full idle time.
  assert.equal(result.desks["pa-3"].lastInteractiveAt, new Date(NOW).toISOString());
  const later = m.planRun({ sessions: [desk("pa-3")], leases: new Map(), ports: new Set(), reservations: new Map(),
    prior: { desks: result.desks }, nowMs: NOW + 29 * 60_000, config, policy });
  assert.deepEqual([decisionOf(later, "pa-3").decision, decisionOf(later, "pa-3").reason], ["keep", "recent_activity"]);
  // A lease still reads as leased; a stopped desk with a reservation is simply not running.
  const leased = plan({ sessions: [desk("pa-4"), desk("pa-3", { status: "inactive", uptime: null })], reservations,
    leases: [lease("pa-4", true, 1)], prior: { "pa-4": seen(600), "pa-3": seen(600) } });
  assert.equal(decisionOf(leased, "pa-4").reason, "leased");
  assert.equal(decisionOf(leased, "pa-3").reason, "not_running:inactive");
});

test("reservations are read from V2 through the reservation module's listReservations, never parsed here", async () => {
  const root = mkdtempSync(path.join(tmpdir(), "desk-idle-stop-reserve-"));
  const reserve = await m.loadReserveModule(reserveCopy(root));
  const conv = "00000001-1111-4111-8111-111111111111";
  const grant = "b".repeat(64);
  const grantEnvFile = path.join(root, "grant.env");
  writeFileSync(grantEnvFile, `ORKESTR_V2_DESKTOP_GRANT=${grant}\n`, { mode: 0o600 });
  const configPath = path.join(root, "conversations.json");
  writeFileSync(configPath, JSON.stringify({ conversations: { [conv]: { label: "chat-a", grantEnvFile } } }));
  const at = (minutes) => NOW + minutes * 60_000;
  // GET /api/v2/conversations/<conv>/desktop-reservations, as V2 answers it (chat names, never other chats' ids).
  const listed = [
    { desk: "pa-4", kind: "task", chat: "chat-a", mine: true, since_ms: at(-1), until_ms: at(50) },
    { desk: "pa-3", kind: "owner_handoff", chat: "chat-b", mine: false, since_ms: at(-5), until_ms: at(90) },
    { desk: "pa-3", kind: "owner_viewer", chat: null, mine: false, since_ms: at(-2), until_ms: at(120) },
    { desk: "pa-2", kind: "owner_viewer", chat: null, mine: false, since_ms: at(-2), until_ms: at(20) },
    { desk: "pa", kind: "task", chat: "chat-a", mine: true, since_ms: at(-20), until_ms: NOW - 1000 },
  ];
  const calls = [];
  const fetch = async (url, init) => {
    calls.push(url);
    assert.equal(init.headers["X-Orkestr-Desktop-Grant"], grant);
    return { status: 200, json: async () => ({ schema_version: 1, reservations: listed }) };
  };
  const cfg = { ...m.idleStopConfig({ ORKESTR_DESK_IDLE_STOP_RESERVE_CONVERSATION: conv }), reserveOpts: { fetch, configPath, requireRoot: false } };
  const got = await m.readReservations(reserve, ["pa-4", "pa-3", "pa-2", "pa", "hosting"], cfg, NOW);
  assert.deepEqual(Object.fromEntries(got), {
    "pa-4": { kind: "task", until: new Date(at(50)).toISOString() },
    "pa-3": { kind: "owner_handoff", until: new Date(at(90)).toISOString() },
    "pa-2": { kind: "owner_viewer", until: new Date(at(20)).toISOString() },
    pa: null,
    hosting: null,
  });
  assert.deepEqual(calls, [`http://127.0.0.1:19822/api/v2/conversations/${conv}/desktop-reservations`], "one V2 read per run");
  assert.deepEqual(["", "task", "owner_handoff", "owner_viewer", "unreadable"],
    [null, { kind: "task" }, { kind: "owner_handoff" }, { kind: "owner_viewer" }, { warning: "x" }].map(m.reservationKind));
  // V2 down, or any other failure of the module: an unreadable state, so the run stops nothing.
  const down = { ...cfg, reserveOpts: { ...cfg.reserveOpts, fetch: async () => { throw new Error("connection refused"); } } };
  await assert.rejects(m.readReservations(reserve, ["pa"], down, NOW), /reservation_state_unreadable/);
  const broken = { listReservations: async () => { throw Object.assign(new Error("x"), { reason: "reservation_state_unavailable" }); } };
  await assert.rejects(m.readReservations(broken, ["pa"], cfg, NOW), /reservation_state_unreadable/);
});

test("leases are read from V2 desk by desk with the listing chat's grant; anything unreadable stops the run", async () => {
  const root = mkdtempSync(path.join(tmpdir(), "desk-idle-stop-lease-"));
  const reserve = await m.loadReserveModule(reserveCopy(root));
  const conv = "00000001-1111-4111-8111-111111111111";
  const answers = { pa: { active: true, last_activity_ms: NOW - 1 }, "pa-2": { active: false, last_activity_ms: NOW - 60_000 }, "pa-3": null };
  const calls = [];
  const fetch = async (url, init) => {
    calls.push(new URL(url).pathname);
    assert.equal(init.headers["X-Orkestr-Desktop-Grant"], "b".repeat(64));
    const slug = url.split("/desktops/")[1].split("/")[0];
    return { status: 200, json: async () => ({ desk: slug, verdict: "allowed", lease: answers[slug] }) };
  };
  const cfg = { ...config, reserveConversation: conv, reserveOpts: { fetch, grant: "b".repeat(64) } };
  assert.deepEqual(Object.fromEntries(await m.readLeases(reserve, ["pa", "pa-2", "pa-3"], cfg)),
    { pa: { active: true, lastActivityMs: NOW - 1 }, "pa-2": { active: false, lastActivityMs: NOW - 60_000 }, "pa-3": null });
  assert.equal(calls[0], `/api/v2/conversations/${conv}/desktops/pa/reservation`);
  for (const unreadable of [{ active: "yes" }, undefined]) {
    answers.pa = unreadable;
    await assert.rejects(m.readLeases(reserve, ["pa"], cfg), /lease_state_unreadable/);
  }
  const down = { ...cfg, reserveOpts: { ...cfg.reserveOpts, fetch: async () => { throw new Error("connection refused"); } } };
  await assert.rejects(m.readLeases(reserve, ["pa"], down), /lease_state_unreadable/);
});

test("the reservation module is loaded only when this user owns it and nobody else can write it", async () => {
  const root = mkdtempSync(path.join(tmpdir(), "desk-idle-stop-reserve-"));
  const file = reserveCopy(root);
  assert.equal(typeof (await m.loadReserveModule(file)).listReservations, "function");
  chmodSync(file, 0o664);
  await assert.rejects(m.loadReserveModule(file), /reservation_module_untrusted/);
  await assert.rejects(m.loadReserveModule(path.join(root, "missing.mjs")), /reservation_module_unavailable/);
  const other = path.join(root, "other.mjs");
  writeFileSync(other, "export const nothing = 1;\n", { mode: 0o644 });
  await assert.rejects(m.loadReserveModule(other), /reservation_module_untrusted/);
  assert.equal(m.idleStopConfig({}).reserveModule, "/usr/local/libexec/orkestr-desk-reserve/desk-reserve.mjs");
});

test("ss output parsing reads local and peer ports", () => {
  const ports = m.parseEstablishedPorts("0 0 127.0.0.1:16087 127.0.0.1:54321\n0 0 [::ffff:127.0.0.1]:19031 [::ffff:127.0.0.1]:36308\n");
  assert.deepEqual([...ports].sort((a, b) => a - b), [16087, 19031, 36308, 54321]);
  assert.equal(m.parsePort("127.0.0.1:16087"), 16087);
  assert.equal(m.portFromUrl("http://127.0.0.1:19323"), 19323);
  assert.equal(m.portFromUrl(null), 0);
  assert.equal(m.parseUptimeMs("6-01:49:13"), ((6 * 24 + 1) * 3600 + 49 * 60 + 13) * 1000);
});

// main() reads reservations and leases through a stub of the module (its V2 client is tested above with a fake V2):
// listReservations() answers from <root>/reservations.json, deskLeases() from <root>/leases.json, so no test ever reaches a V2.
function reserveStub(root) {
  const file = path.join(root, "reserve-stub.mjs");
  writeFileSync(file, [
    "import { readFileSync } from 'node:fs';",
    `const FILE = ${JSON.stringify(path.join(root, "reservations.json"))};`,
    "export async function listReservations() {",
    "  let rows = [];",
    "  try { rows = JSON.parse(readFileSync(FILE, 'utf8')); } catch {}",
    "  const out = new Map();",
    "  for (const r of rows) out.set(r.desk, [...(out.get(r.desk) || []), r]);",
    "  return out;",
    "}",
    `const LEASES = ${JSON.stringify(path.join(root, "leases.json"))};`,
    "export async function deskLeases(desks) {",
    "  const all = new Map(JSON.parse(readFileSync(LEASES, 'utf8')));",
    "  return new Map(desks.map((desk) => [desk, all.get(desk) || null]));",
    "}",
  ].join("\n"), { mode: 0o644 });
  return file;
}

// End to end through main() with a stub browserctl and ss.
function harness({ leases = [], ssLines = [] } = {}) {
  const root = mkdtempSync(path.join(tmpdir(), "desk-idle-stop-test-"));
  const now = Date.now();
  const isoAgo = (minutes) => new Date(now - minutes * 60_000).toISOString();
  const sessions = [desk("pa"), desk("pa-2"), desk("pa-3"), desk("linkedin"), desk("pa-44"),
    { slug: "whatsapp-bridge", type: "service", status: "active", service_units: ["codex-whatsapp-bridge.service"], control: { restart: true } }];
  writeFileSync(path.join(root, "inventory.json"), JSON.stringify({ ok: true, sessions }));
  writeFileSync(path.join(root, "stub_browserctl.py"), [
    "import json, sys",
    `root = ${JSON.stringify(root)}`,
    "if sys.argv[1] == 'list':",
    "    print(open(root + '/inventory.json').read())",
    "else:",
    "    import os",
    "    marker = root + '/run/stopping-' + sys.argv[2] + '.json'",
    "    open(root + '/marker.log', 'a').write(sys.argv[1] + ' ' + (open(marker).read().strip() if os.path.exists(marker) else 'no-marker') + '\\n')",
    "    open(root + '/calls.log', 'a').write(' '.join(sys.argv[1:]) + '\\n')",
    "    print(json.dumps({'ok': True}))",
  ].join("\n"));
  writeFileSync(path.join(root, "ss"), `#!/bin/sh\nprintf '%s\\n' ${ssLines.map((line) => JSON.stringify(line)).join(" ")}\n`);
  chmodSync(path.join(root, "ss"), 0o755);
  writeFileSync(path.join(root, "leases.json"), JSON.stringify(leases));
  const stateDir = path.join(root, "state");
  const seenAt = (minutes) => ({ running: true, lastInteractiveAt: isoAgo(minutes), firstObservedAt: isoAgo(600) });
  const env = {
    ORKESTR_DESK_IDLE_STOP_ENFORCE: "1",
    ORKESTR_DESK_IDLE_STOP_STATE_DIR: stateDir,
    ORKESTR_DESK_IDLE_STOP_EXCLUDE: "whatsapp-bridge",
    ORKESTR_DESK_IDLE_STOP_POLICY_MODULE: POLICY_MODULE,
    ORKESTR_DESK_IDLE_STOP_BROWSERCTL: path.join(root, "stub_browserctl.py"),
    ORKESTR_DESK_IDLE_STOP_SS: path.join(root, "ss"),
    ORKESTR_DESK_IDLE_STOP_MARKER_DIR: path.join(root, "run"),
    ORKESTR_DESK_IDLE_STOP_RESERVE_MODULE: reserveStub(root),
  };
  const seed = () => {
    const desks = { pa: seenAt(120), "pa-2": seenAt(300), "pa-3": seenAt(60), linkedin: seenAt(300), "pa-44": seenAt(300) };
    writeFileSync(path.join(root, "seed.json"), JSON.stringify({ version: 1, desks }));
    return desks;
  };
  return { root, env, stateDir, sessions, seed };
}

async function runMain(argv, env) {
  let out = "";
  const code = await m.main(argv, env, { write: (chunk) => { out += chunk; return true; } });
  return { code, out };
}

test("main: dry run stops nothing and writes no state; a real run stops exactly the right desk", async () => {
  const h = harness({
    // pa-2 holds a live lease; linkedin was leased a minute ago (released).
    leases: [lease("pa-2", true, 0, Date.now()), lease("linkedin", false, 1, Date.now())],
    // Someone is watching pa-44 through noVNC.
    ssLines: [`0 0 127.0.0.1:${16000 + "pa-44".length} 127.0.0.1:41234`],
  });
  mkdirSync(h.stateDir, { recursive: true });
  const desks = h.seed();
  writeFileSync(path.join(h.stateDir, "state.json"), JSON.stringify({ version: 1, desks }));
  const before = readFileSync(path.join(h.stateDir, "state.json"), "utf8");

  const dry = await runMain(["--dry-run"], h.env);
  assert.equal(dry.code, 0);
  assert.match(dry.out, /next real run would stop: pa\n/);
  assert.match(dry.out, /pa-2 .*KEEP\s+leased/);
  assert.match(dry.out, /linkedin .*KEEP\s+recent_activity/);
  assert.match(dry.out, /pa-44 .*KEEP\s+novnc_connected/);
  assert.match(dry.out, /pa-3 .*DEFERRED\s+one_stop_per_run/);
  assert.match(dry.out, /whatsapp-bridge .*SKIP\s+excluded/);
  assert.equal(existsSync(path.join(h.root, "calls.log")), false);
  assert.equal(readFileSync(path.join(h.stateDir, "state.json"), "utf8"), before);

  const real = await runMain(["run"], h.env);
  assert.equal(real.code, 0);
  assert.equal(readFileSync(path.join(h.root, "calls.log"), "utf8"), "stop pa\n");
  const state = JSON.parse(readFileSync(path.join(h.stateDir, "state.json"), "utf8"));
  assert.equal(state.lastRun.ok, true);
  assert.deepEqual(state.lastRun.actions.map((item) => [item.desk, item.action]), [["pa", "stop"]]);
  assert.ok(state.desks.pa.lastStopAt);
});

test("main: enforce off records what it would do and stops nothing", async () => {
  const h = harness();
  mkdirSync(h.stateDir, { recursive: true });
  writeFileSync(path.join(h.stateDir, "state.json"), JSON.stringify({ version: 1, desks: h.seed() }));
  const result = await runMain(["run"], { ...h.env, ORKESTR_DESK_IDLE_STOP_ENFORCE: "0" });
  assert.equal(result.code, 0);
  assert.equal(existsSync(path.join(h.root, "calls.log")), false);
  assert.match(result.out, /enforce_off_would_stop/);
});

test("main: an unreadable lease state stops nothing and fails the run", async () => {
  const h = harness();
  writeFileSync(path.join(h.root, "leases.json"), "{ truncated");
  mkdirSync(h.stateDir, { recursive: true });
  const desks = h.seed();
  writeFileSync(path.join(h.stateDir, "state.json"), JSON.stringify({ version: 1, desks }));
  const result = await runMain(["run"], h.env);
  assert.equal(result.code, 1);
  assert.equal(existsSync(path.join(h.root, "calls.log")), false);
  const state = JSON.parse(readFileSync(path.join(h.stateDir, "state.json"), "utf8"));
  assert.equal(state.lastRun.ok, false);
  assert.deepEqual(state.desks, desks);
});

test("main: the stop marker exists from the re-check through the stop and is gone afterwards", async () => {
  const h = harness();
  mkdirSync(h.stateDir, { recursive: true });
  writeFileSync(path.join(h.stateDir, "state.json"), JSON.stringify({ version: 1, desks: h.seed() }));
  const result = await runMain(["run"], h.env);
  assert.equal(result.code, 0);
  const seenByStop = readFileSync(path.join(h.root, "marker.log"), "utf8").trim().split("\n");
  assert.equal(seenByStop.length, 1);
  const [action, json] = [seenByStop[0].slice(0, 4), seenByStop[0].slice(5)];
  assert.equal(action, "stop");
  const marker = JSON.parse(json);
  assert.equal(marker.pid, process.pid);
  assert.equal(marker.desk, "pa-2");
  assert.ok(Date.parse(marker.at) > 0);
  assert.equal(existsSync(path.join(h.root, "run", "stopping-pa-2.json")), false);
  assert.equal(m.stopMarkerPath(m.idleStopConfig({}), "pa"), "/run/orkestr-desk-idle-stop/stopping-pa.json");
});

test("main: enforce off never writes a stop marker", async () => {
  const h = harness();
  mkdirSync(h.stateDir, { recursive: true });
  writeFileSync(path.join(h.stateDir, "state.json"), JSON.stringify({ version: 1, desks: h.seed() }));
  await runMain(["run"], { ...h.env, ORKESTR_DESK_IDLE_STOP_ENFORCE: "0" });
  assert.equal(existsSync(path.join(h.root, "run")), false);
});

test("main: when the marker cannot be written nothing is stopped and the run fails", async () => {
  const h = harness();
  mkdirSync(h.stateDir, { recursive: true });
  writeFileSync(path.join(h.stateDir, "state.json"), JSON.stringify({ version: 1, desks: h.seed() }));
  writeFileSync(path.join(h.root, "run"), "not a directory");
  const result = await runMain(["run"], h.env);
  assert.equal(result.code, 1);
  assert.equal(existsSync(path.join(h.root, "calls.log")), false);
});

// Desk reservations (2026-11-27), end to end.
// A reservation V2 holds (as the module's listReservations returns it).
async function reserveIn(h, slug, kind, minutes) {
  const file = path.join(h.root, "reservations.json");
  let rows = [];
  try { rows = JSON.parse(readFileSync(file, "utf8")); } catch {}
  rows.push({ desk: slug, kind, ...(kind === "owner_viewer" ? {} : { chat: "chat-a" }), until: new Date(Date.now() + minutes * 60_000).toISOString() });
  writeFileSync(file, JSON.stringify(rows));
}

test("main: a desk handed to the owner is never stopped; the next idle desk is", async () => {
  const h = harness();
  mkdirSync(h.stateDir, { recursive: true });
  writeFileSync(path.join(h.stateDir, "state.json"), JSON.stringify({ version: 1, desks: h.seed() }));
  // pa-2, linkedin and pa-44 are idle longest (300 min): handed to the owner, a chat's task, a chat's task.
  await reserveIn(h, "pa-2", "owner_handoff", 90);
  await reserveIn(h, "linkedin", "task", 60);
  await reserveIn(h, "pa-44", "task", 5);
  const dry = await runMain(["--dry-run"], h.env);
  assert.equal(dry.code, 0);
  assert.match(dry.out, /RESERVED/);
  assert.match(dry.out, /pa-2 .*owner_handoff.*KEEP\s+reserved:owner_handoff/);
  assert.match(dry.out, /linkedin .*task.*KEEP\s+reserved:task/);
  assert.match(dry.out, /next real run would stop: pa\n/);
  const real = await runMain(["run"], h.env);
  assert.equal(real.code, 0);
  assert.equal(readFileSync(path.join(h.root, "calls.log"), "utf8"), "stop pa\n");
  const state = JSON.parse(readFileSync(path.join(h.stateDir, "state.json"), "utf8"));
  assert.deepEqual([state.desks["pa-2"].reason, state.desks["pa-2"].reserved], ["reserved:owner_handoff", "owner_handoff"]);
});

test("main: a reservation made after the plan keeps the desk at the re-check", async () => {
  const h = harness();
  mkdirSync(h.stateDir, { recursive: true });
  writeFileSync(path.join(h.stateDir, "state.json"), JSON.stringify({ version: 1, desks: h.seed() }));
  // A stub module: no reservation while the run plans, a handoff of pa-2 from the re-check on.
  const stub = path.join(h.root, "reserve-stub.mjs");
  writeFileSync(stub, [
    "let calls = 0;",
    "export async function deskLeases(desks) { return new Map(desks.map((desk) => [desk, null])); }",
    "export async function listReservations() {",
    "  calls++;",
    "  return new Map(calls > 1 ? [['pa-2', [{ kind: 'owner_handoff', chat: 'chat-a', until: new Date(Date.now() + 600000).toISOString() }]]] : []);",
    "}",
  ].join("\n"), { mode: 0o644 });
  const result = await runMain(["run"], { ...h.env, ORKESTR_DESK_IDLE_STOP_RESERVE_MODULE: stub });
  assert.equal(result.code, 0);
  assert.equal(existsSync(path.join(h.root, "calls.log")), false);
  const state = JSON.parse(readFileSync(path.join(h.stateDir, "state.json"), "utf8"));
  assert.deepEqual(state.lastRun.actions, [{ desk: "pa-2", action: "none", reason: "reserved_on_recheck:owner_handoff" }]);
  assert.equal(state.desks["pa-2"].decision, "keep");
  assert.equal(existsSync(path.join(h.root, "run", "stopping-pa-2.json")), false);
});

test("main: without a trusted reservation module, or with unreadable reservations, nothing is stopped and the run fails", async () => {
  for (const variant of ["missing", "writable", "throws"]) {
    const h = harness();
    mkdirSync(h.stateDir, { recursive: true });
    const desks = h.seed();
    writeFileSync(path.join(h.stateDir, "state.json"), JSON.stringify({ version: 1, desks }));
    const env = { ...h.env };
    if (variant === "missing") env.ORKESTR_DESK_IDLE_STOP_RESERVE_MODULE = path.join(h.root, "nope.mjs");
    if (variant === "writable") chmodSync(env.ORKESTR_DESK_IDLE_STOP_RESERVE_MODULE, 0o666);
    if (variant === "throws") {
      env.ORKESTR_DESK_IDLE_STOP_RESERVE_MODULE = path.join(h.root, "throws.mjs");
      writeFileSync(env.ORKESTR_DESK_IDLE_STOP_RESERVE_MODULE, "export async function listReservations() { throw Object.assign(new Error('x'), { reason: 'reservation_state_unavailable' }); }\n", { mode: 0o644 });
    }
    const result = await runMain(["run"], env);
    assert.equal(result.code, 1, variant);
    assert.equal(existsSync(path.join(h.root, "calls.log")), false, variant);
    const state = JSON.parse(readFileSync(path.join(h.stateDir, "state.json"), "utf8"));
    assert.equal(state.lastRun.ok, false, variant);
    assert.match(state.lastRun.errors[0], /^reservation_(module_unavailable|module_untrusted|state_unreadable)$/, variant);
    assert.deepEqual(state.desks, desks, variant);
  }
});

test("main: a lease taken after the plan keeps the desk at the re-check", async () => {
  const h = harness();
  mkdirSync(h.stateDir, { recursive: true });
  writeFileSync(path.join(h.stateDir, "state.json"), JSON.stringify({ version: 1, desks: h.seed() }));
  const stub = path.join(h.root, "reserve-stub.mjs");
  writeFileSync(stub, [
    "let calls = 0;",
    "export async function listReservations() { return new Map(); }",
    "export async function deskLeases(desks) {",
    "  calls++;",
    "  return new Map(desks.map((desk) => [desk, calls > 1 ? { active: true, lastActivityMs: Date.now() } : null]));",
    "}",
  ].join("\n"), { mode: 0o644 });
  const result = await runMain(["run"], { ...h.env, ORKESTR_DESK_IDLE_STOP_RESERVE_MODULE: stub });
  assert.equal(result.code, 0);
  assert.equal(existsSync(path.join(h.root, "calls.log")), false);
  const state = JSON.parse(readFileSync(path.join(h.stateDir, "state.json"), "utf8"));
  assert.deepEqual(state.lastRun.actions, [{ desk: "pa-2", action: "none", reason: "activity_on_recheck" }]);
});
