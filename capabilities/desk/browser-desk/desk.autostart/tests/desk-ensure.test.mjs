// Start-on-demand of a stopped desk under the caller's own lease (idle stop, owner decision 2026-11-12).
//
//   node --test ops/desk-autostart/tests/desk-ensure.test.mjs
//
// Everything runs unprivileged against a fake browserctl, lease file and clock: no desk is touched.
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL, fileURLToPath } from "node:url";

const SCRIPT = fileURLToPath(new URL("../desk-ensure.mjs", import.meta.url));
const m = await import(pathToFileURL(SCRIPT).href);

const CDP = "http://127.0.0.1:19354";
const THREAD = "00000001-1111-4111-8111-111111111111";
const T0 = Date.parse("2026-11-12T09:00:00.000Z");
const CFG = { ...m.DEFAULTS, exclude: new Set(["whatsapp-bridge", "example-private-desk"]), budgetMs: 90_000, markerWaitMs: 45_000, pollMs: 1_000, visualPollMs: 2_000 };

function session(slug, extra = {}) {
  return {
    slug, type: "desktop", managed: true, status: "active", cdp_url: CDP, cdp_ok: true,
    service_units: ["xvfb", "wm", "browser", "x11vnc", "novnc"].map((r) => `${slug}-${r}.service`),
    control: { start: true, stop: true, restart: true, health: true },
    ...extra,
  };
}
const stopped = (slug, extra = {}) => session(slug, { status: "inactive", cdp_ok: false, ...extra });

// A fake desk: `running` flips when "start" is called; CDP comes up `cdpAfter` ms later and the
// framebuffer `visualAfter` ms later. Time only moves through sleep() and the cost of each call.
function fakeHost({ slug = "pa-4", running = false, base = {}, cdpAfter = 4_000, visualAfter = 8_000, startOk = true,
  leases = null, marker = null, markerUntil = 0, version = 3090 } = {}) {
  let now = T0;
  let startedAt = running ? -1e12 : null;
  const calls = [];
  const logs = [];
  const live = () => startedAt !== null;
  const state = (withVisual) => {
    if (!live()) return stopped(slug, base);
    const cdp = now - startedAt >= cdpAfter;
    const s = session(slug, { ...base, cdp_ok: cdp });
    if (withVisual) {
      const vis = now - startedAt >= visualAfter;
      s.visual_ok = vis;
      s.readiness = { ok: vis, status: vis ? "ready" : "black_frame" };
    }
    return s;
  };
  const deps = {
    browserctl: async (args) => {
      calls.push(args.join(" "));
      now += 500;
      if (args[1] !== slug) return { ok: false, code: 1, session: null };
      if (args[0] === "target") return { ok: true, code: 0, session: state(false) };
      if (args[0] === "health") { now += 2_500; return { ok: true, code: 0, session: state(true) }; }
      if (args[0] === "start") {
        if (!startOk) return { ok: false, code: 1, session: null };
        if (!live()) startedAt = now;
        now += 1_000;
        return { ok: true, code: 0, session: state(true) };
      }
      throw new Error("unexpected " + args.join(" "));
    },
    readLeases: () => leases ?? { desktopLeases: [
      { desktopSlug: slug, threadId: THREAD, fencingVersion: version, acquiredAt: "x", expiresAt: new Date(now + 120_000).toISOString() },
    ] },
    readMarker: () => (marker && now < markerUntil ? marker : null),
    alive: () => true,
    isRoot: () => true,
    sleep: async (ms) => { now += ms; },
    now: () => now,
    log: (e) => logs.push(e),
  };
  return { deps, calls, logs, get now() { return now; } };
}

const ensure = (h, extra = {}) => m.ensureDesk({ slug: "pa-4", thread: THREAD, version: "3090", ...extra }, h.deps, CFG);

test("importing the module for tests does not run it", () => {
  assert.equal(typeof m.ensureDesk, "function");
  assert.equal(typeof m.main, "function");
});

test("a running desk with CDP: nothing is started, nothing is logged", async () => {
  const h = fakeHost({ running: true, cdpAfter: 0 });
  const r = await ensure(h);
  assert.equal(r.ok, true);
  assert.equal(r.started, false);
  assert.equal(r.cdp_url, CDP);
  assert.deepEqual(h.calls, ["target pa-4"]);
  assert.equal(h.logs.length, 0);
});

test("a stopped desk is started once and returned when CDP answers and the visual check is ok", async () => {
  const h = fakeHost();
  const r = await ensure(h);
  assert.equal(r.ok, true, JSON.stringify(r));
  assert.equal(r.started, true);
  assert.equal(r.visual, "ready");
  assert.equal(r.cdp_url, CDP);
  assert.equal(h.calls.filter((c) => c.startsWith("start")).length, 1);
  assert.ok(h.calls.indexOf("start pa-4") > h.calls.indexOf("target pa-4"));
  assert.ok(h.calls.includes("health pa-4"));
  assert.equal(h.logs.length, 1);
  assert.equal(h.logs[0].ok, true);
  assert.equal(h.logs[0].status_before, "inactive");
});

test("a 'failed' stopped desk (x11vnc exit 2) and a partial desk without CDP are started too", async () => {
  for (const status of ["failed", "partial"]) {
    const h = fakeHost({ base: { status } });
    const r = await ensure(h);
    assert.equal(r.ok, true, status);
    assert.equal(r.started, true, status);
  }
});

test("a failed browserctl start returns desk_start_failed (stage start) and is not retried", async () => {
  const h = fakeHost({ startOk: false });
  const r = await ensure(h);
  assert.deepEqual([r.ok, r.error, r.stage], [false, "desk_start_failed", "start"]);
  assert.equal(h.calls.filter((c) => c.startsWith("start")).length, 1);
});

test("CDP that never answers and a visual check that never passes stop at the budget", async () => {
  let h = fakeHost({ cdpAfter: 10 * 60_000 });
  let r = await ensure(h);
  assert.deepEqual([r.ok, r.error, r.stage], [false, "desk_start_failed", "cdp"]);
  assert.ok(r.ms <= CFG.budgetMs + 6_000, String(r.ms));
  assert.equal(h.calls.filter((c) => c.startsWith("start")).length, 1);
  h = fakeHost({ visualAfter: 10 * 60_000 });
  r = await ensure(h);
  assert.deepEqual([r.ok, r.error, r.stage, r.visual_status], [false, "desk_start_failed", "visual", "black_frame"]);
  assert.ok(r.ms <= CFG.budgetMs + 6_000, String(r.ms));
});

test("the WhatsApp desks, VMs and service browsers are never started", async () => {
  const cases = [
    ["whatsapp-bridge", { type: "service", service_units: ["codex-whatsapp-bridge.service"] }],
    ["example-private-desk", { type: "service", service_units: ["example-private-desk.service"] }],
    ["android-emulator", { service_units: ["android-emulator-xvfb.service", "android-emulator-desk.service"] }],
    ["wa-windows", { service_units: ["wa-windows-vm.service", "wa-windows-novnc.service"] }],
    ["oss-acceptance", { service_units: ["oss-acceptance-vm.service", "oss-acceptance-x11vnc.service"] }],
    ["pa-9", { control: { health: true } }],
  ];
  for (const [slug, base] of cases) {
    const h = fakeHost({ slug, base });
    const r = await m.ensureDesk({ slug, thread: THREAD, version: "3090" }, h.deps, CFG);
    assert.equal(r.ok, false, slug);
    assert.equal(r.error, "desk_start_refused", slug);
    assert.ok(!h.calls.some((c) => c.startsWith("start")), slug);
  }
  // Even a WhatsApp desk dressed up as a plain browser desk.
  const h = fakeHost({ slug: "whatsapp-bridge" });
  const r = await m.ensureDesk({ slug: "whatsapp-bridge", thread: THREAD, version: "3090" }, h.deps, CFG);
  assert.deepEqual([r.ok, r.reason], [false, "excluded"]);
  assert.ok(!h.calls.some((c) => c.startsWith("start")));
});

test("no start without the caller's own active lease (other thread, other version, released, expired, unreadable)", async () => {
  const lease = (extra) => ({ desktopLeases: [{ desktopSlug: "pa-4", threadId: THREAD, fencingVersion: 3090, expiresAt: "2999-01-01T00:00:00Z", ...extra }] });
  const cases = [
    lease({ threadId: "someone-else" }),
    lease({ fencingVersion: 3089 }),
    lease({ releasedAt: "2026-11-12T08:00:00Z" }),
    lease({ expiresAt: "2026-01-01T00:00:00Z" }),
    lease({ desktopSlug: "pa-3" }),
    { nothing: true },
  ];
  for (const leases of cases) {
    const h = fakeHost({ leases });
    const r = await ensure(h);
    assert.equal(r.ok, false, JSON.stringify(leases));
    assert.equal(r.error, "desk_start_refused");
    assert.ok(!h.calls.some((c) => c.startsWith("start")));
  }
  const h = fakeHost({ leases: lease({}) });
  h.deps.readLeases = () => { throw new SyntaxError("truncated"); };
  const r = await ensure(h);
  assert.deepEqual([r.ok, r.reason], [false, "lease_state_unreadable"]);
});

test("while idle-stop is stopping the desk, CDP is not trusted until the stop is over", async () => {
  // idle-stop's marker is up for 6 s; the desk still answers CDP until the stop lands.
  const h = fakeHost({ running: true, cdpAfter: 0, marker: { pid: 4242, at: new Date(T0).toISOString() }, markerUntil: T0 + 6_000 });
  const r = await ensure(h);
  assert.equal(r.ok, true);
  assert.equal(r.waited_for_idle_stop, true);
  assert.ok(h.now >= T0 + 6_000);
  assert.equal(h.calls[0], "target pa-4");
});

test("a stale or dead idle-stop marker is ignored", async () => {
  assert.equal(m.stopping(null, { alive: () => true }), false);
  assert.equal(m.stopping({ pid: 4242, at: new Date(0).toISOString() }, { nowMs: 10 * 60_000, alive: () => true }), false);
  assert.equal(m.stopping({ pid: 4242, at: new Date(0).toISOString() }, { nowMs: 1_000, alive: () => false }), false);
  assert.equal(m.stopping({ pid: 4242, at: new Date(0).toISOString() }, { nowMs: 1_000, alive: () => true }), true);
  assert.equal(m.stopping({ pid: "x", at: new Date(0).toISOString() }, { nowMs: 1_000, alive: () => true }), false);
});

test("an unknown desk or a failed inventory is reported, not started", async () => {
  const h = fakeHost();
  const r = await m.ensureDesk({ slug: "nope", thread: THREAD, version: "3090" }, h.deps, CFG);
  assert.deepEqual([r.ok, r.error], [false, "desk_cdp_unavailable"]);
  assert.ok(!h.calls.some((c) => c.startsWith("start")));
});

test("main: needs the hold's context, hides the CDP URL unless asked", async () => {
  const outs = [];
  const write = process.stdout.write;
  process.stdout.write = (s) => { outs.push(String(s)); return true; };
  try {
    const h = fakeHost({ running: true, cdpAfter: 0 });
    const env = { ORKESTR_DESKTOP_SLUG: "pa-4", ORKESTR_DESKTOP_THREAD_ID: THREAD, ORKESTR_DESKTOP_FENCING_VERSION: "3090" };
    assert.equal(await m.main([], {}, h.deps), 64);
    assert.equal(await m.main(["--slug", "pa-3"], env, h.deps), 64);
    assert.equal(await m.main(["--budget-ms", "1"], env, h.deps), 64);
    assert.equal(await m.main([], env, h.deps), 0);
    assert.equal(await m.main(["--slug", "pa-4", "--print-cdp"], env, h.deps), 0);
  } finally { process.stdout.write = write; }
  const parsed = outs.map((s) => JSON.parse(s));
  assert.equal(parsed[0].error, "held_desktop_context_invalid");
  assert.equal(parsed[3].ok, true);
  assert.equal(parsed[3].cdp_url, undefined);
  assert.equal(parsed[4].cdp_url, CDP);
});

test("a non-root caller keeps the read-only check but cannot start a desk", async () => {
  let h = fakeHost({ running: true, cdpAfter: 0 });
  h.deps.isRoot = () => false;
  assert.equal((await ensure(h)).ok, true);
  h = fakeHost();
  h.deps.isRoot = () => false;
  const r = await ensure(h);
  assert.deepEqual([r.ok, r.error, r.reason], [false, "desk_start_refused", "not_root"]);
  assert.ok(!h.calls.some((c) => c.startsWith("start")));
});

test("main --target-json: the browserctl target shape the held-CDP templates read", async () => {
  const outs = [];
  const write = process.stdout.write;
  process.stdout.write = (s) => { outs.push(String(s)); return true; };
  const env = { ORKESTR_DESKTOP_SLUG: "pa-4", ORKESTR_DESKTOP_THREAD_ID: THREAD, ORKESTR_DESKTOP_FENCING_VERSION: "3090" };
  let codes;
  try {
    codes = [await m.main(["--target-json"], env, fakeHost().deps), await m.main(["--target-json"], env, fakeHost({ startOk: false }).deps)];
  } finally { process.stdout.write = write; }
  assert.deepEqual(codes, [0, 69]);
  const [ok, bad] = outs.map((s) => JSON.parse(s));
  assert.deepEqual(ok.session, { slug: "pa-4", cdp_ok: true, cdp_url: CDP });
  assert.equal(ok.desk_start.started, true);
  assert.equal(bad.ok, false);
  assert.equal(bad.session, null);
  assert.equal(bad.error, "desk_start_failed");
});

test("the deny-list and lease file come from host configuration; the packaged default is empty", () => {
  assert.equal(m.EXCLUDED.size, 0);
  assert.equal(m.autostartConfig({}).exclude.size, 0);
  const cfg = m.autostartConfig({ ORKESTR_DESK_AUTOSTART_EXCLUDE: "Example-A, example-b", ORKESTR_DESK_IDLE_STOP_LEASES_FILE: "/tmp/x/leases.json" });
  assert.deepEqual([...cfg.exclude].sort(), ["example-a", "example-b"]);
  assert.equal(cfg.leasesFile, "/tmp/x/leases.json");
  assert.equal(m.autostartConfig({}).leasesFile, m.DEFAULTS.leasesFile);
  const dir = mkdtempSync(join(tmpdir(), "deny-"));
  writeFileSync(join(dir, "deny.txt"), "example-c\nexample-d\n");
  const fromFile = m.autostartConfig({ ORKESTR_DESK_AUTOSTART_EXCLUDE: "example-a", ORKESTR_DESK_AUTOSTART_EXCLUDE_FILE: join(dir, "deny.txt") });
  assert.deepEqual([...fromFile.exclude].sort(), ["example-a", "example-c", "example-d"]);
  assert.equal(m.startable(session("example-c"), fromFile.exclude).reason, "excluded");
  assert.equal(m.startable(session("example-x"), fromFile.exclude).reason === "excluded", false);
});

test("a desk routed to Core starts under the hold's Core lease, confirmed by Core's lease check", async () => {
  const none = { desktopLeases: [] };
  const TOKEN = "a".repeat(64);
  const checks = [];
  const core = (answer) => async (input) => { checks.push(input); return answer; };
  // Core confirms the hold's token and version: started; the token is never logged.
  let h = fakeHost({ leases: none });
  h.deps.checkCoreLease = core({ ok: true });
  let r = await ensure(h, { token: TOKEN });
  assert.deepEqual([r.ok, r.started], [true, true]);
  assert.deepEqual(checks.at(-1), { slug: "pa-4", token: TOKEN, version: "3090" });
  assert.equal(h.logs.at(-1).lease_authority, "core");
  assert.ok(!JSON.stringify(h.logs).includes(TOKEN));
  // Core says no (another holder, ended, idle or expired): refused, nothing started.
  h = fakeHost({ leases: none });
  h.deps.checkCoreLease = core({ ok: false, reason: "no_active_lease_for_caller" });
  r = await ensure(h, { token: TOKEN });
  assert.deepEqual([r.ok, r.error, r.reason], [false, "desk_start_refused", "no_active_lease_for_caller"]);
  assert.ok(!h.calls.some((c) => c.startsWith("start")));
  // V1's file is gone (V1 retired) but Core confirms: started; Core unreachable: refused.
  h = fakeHost({ leases: none });
  h.deps.readLeases = () => { throw new Error("ENOENT"); };
  h.deps.checkCoreLease = core({ ok: true });
  assert.equal((await ensure(h, { token: TOKEN })).ok, true);
  h = fakeHost({ leases: none });
  h.deps.readLeases = () => { throw new Error("ENOENT"); };
  h.deps.checkCoreLease = core({ ok: false, reason: "core_lease_check_unavailable" });
  assert.deepEqual([(r = await ensure(h, { token: TOKEN })).ok, r.reason], [false, "core_lease_check_unavailable"]);
  // Without the hold's token, Core is not asked.
  const before = checks.length;
  h = fakeHost({ leases: none });
  h.deps.checkCoreLease = core({ ok: true });
  assert.equal((await ensure(h)).ok, false);
  assert.equal(checks.length, before);
});

test("the real Core lease check posts only the token to Core's loopback lease-check route", async () => {
  const http = await import("node:http");
  const seen = [];
  const server = http.createServer((req, res) => {
    let body = "";
    req.on("data", (c) => { body += c; });
    req.on("end", () => {
      seen.push({ method: req.method, url: req.url, headers: req.headers, body: JSON.parse(body) });
      const live = JSON.parse(body).fencing_token === "b".repeat(64);
      res.writeHead(live ? 200 : 404, { "Content-Type": "application/json" });
      res.end(JSON.stringify(live ? { live: true } : { code: "desktop_lease_not_live" }));
    });
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const cfg = { ...m.DEFAULTS, coreUrl: `http://127.0.0.1:${server.address().port}` };
  const deps = m.realDeps(cfg);
  assert.deepEqual(await deps.checkCoreLease({ slug: "pa-4", token: "b".repeat(64), version: "7" }), { ok: true });
  assert.deepEqual(await deps.checkCoreLease({ slug: "pa-4", token: "c".repeat(64), version: "" }), { ok: false, reason: "no_active_lease_for_caller" });
  assert.equal(seen[0].url, "/api/v2/desktops/pa-4/lease-check");
  assert.deepEqual(seen[0].body, { fencing_token: "b".repeat(64), fencing_version: 7 });
  for (const h of ["authorization", "cookie", "origin", "x-orkestr-desktop-grant"]) assert.equal(seen[0].headers[h], undefined);
  // Only a loopback Core URL is used.
  const remote = m.realDeps({ ...m.DEFAULTS, coreUrl: "http://10.0.0.1:19822" });
  assert.deepEqual(await remote.checkCoreLease({ slug: "pa-4", token: "b".repeat(64) }), { ok: false, reason: "core_lease_check_unconfigured" });
  server.close();
  assert.equal(m.autostartConfig({ ORKESTR_DESK_AUTOSTART_CORE_URL: "http://127.0.0.1:1" }).coreUrl, "http://127.0.0.1:1");
});
