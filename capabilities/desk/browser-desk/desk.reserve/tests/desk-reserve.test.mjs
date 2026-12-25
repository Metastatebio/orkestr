// Desk reservations, kept in V2 Core (2026-11-27; owner, 2026-11-26: "Reserves should work!!!").
//
//   node --test ops/desk-reserve/tests/desk-reserve.test.mjs
//
// Everything runs unprivileged against a fake V2 (the reservation routes of otcan/orkestr "Desk reservations in Core",
// with their rules), a temporary chat config and grant files, a stub frontend registry and stub `ss` output: no desk,
// lease, V2 or host state is touched.
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const DIR = fileURLToPath(new URL("..", import.meta.url));
const m = await import(pathToFileURL(path.join(DIR, "desk-reserve.mjs")).href);

const CHAT_B = "00000001-1111-4111-8111-111111111111";
const CHAT_A = "00000002-1111-4111-8111-111111111111";
const GRANTS = { [CHAT_B]: "a".repeat(64), [CHAT_A]: "b".repeat(64) };
const LABELS = { [CHAT_B]: "chat-b", [CHAT_A]: "chat-a" };
const MIN = 60_000;
const registry = { sessions: [
  { slug: "pa", upstream: "127.0.0.1:16087" }, { slug: "pa-2", upstream: "127.0.0.1:16118" },
  { slug: "pa-3", upstream: "127.0.0.1:16119" }, { slug: "pa-4", upstream: "127.0.0.1:16120" },
] };
// `ss -Htn state established` with the owner's viewer: the V1 desktop proxy connected to pa-4's noVNC port.
const SS_CAN_ON_PA4 = "0      0          127.0.0.1:16120      127.0.0.1:52144\n0      0          127.0.0.1:52144      127.0.0.1:16120\n0 0 10.0.0.5:22 10.0.0.9:50000\n";
const SS_NOBODY = "0 0 10.0.0.5:22 10.0.0.9:50000\n0 0 127.0.0.1:19822 127.0.0.1:40000\n";

// V2's reservation rules (desk_verdict, reservation_change, touched_task) behind its routes, at a settable time.
function fakeV2() {
  const v2 = { now: Date.parse("2026-11-26T19:20:00.000Z"), claims: new Map(), viewers: new Map(), calls: [], down: false, served: ["pa", "pa-2", "pa-3", "pa-4"] };
  const live = (desk) => {
    const c = v2.claims.get(desk);
    if (c && c.until <= v2.now) v2.claims.delete(desk);
    const v = v2.viewers.get(desk);
    if (v && v.until <= v2.now) v2.viewers.delete(desk);
    return { claim: v2.claims.get(desk), viewer: v2.viewers.get(desk) };
  };
  const view = (desk, r, me) => r && { desk, kind: r.kind, chat: r.conv ? LABELS[r.conv] : null, mine: r.conv === me, since_ms: r.since, until_ms: r.until };
  const verdict = (desk, me) => {
    const { claim, viewer } = live(desk);
    if (claim && claim.conv === me && claim.kind === "owner_handoff") return ["desk_handed_to_owner", claim];
    if (claim && claim.conv !== me) return ["desk_busy", claim];
    if (viewer && !(claim && claim.conv === me && claim.kind === "task")) return ["desk_busy", viewer];
    return ["allowed", null];
  };
  const free = (desk, me, candidates) => candidates.filter((d) => d !== desk && v2.served.includes(d) && (() => {
    const { claim, viewer } = live(d);
    return !viewer && (!claim || (claim.conv === me && claim.kind === "task"));
  })()).slice(0, 3);
  const state = (desk, me, candidates) => {
    const [v, holder] = verdict(desk, me);
    const { claim, viewer } = live(desk);
    return { schema_version: 1, desk, verdict: v, holder: view(desk, holder, me), reservation: view(desk, claim, me),
      owner_viewer: view(desk, viewer, me), free_desks: v === "desk_busy" || candidates ? free(desk, me, candidates || []) : [] };
  };
  // A tool step: what V2's acquire does (refuse, or make/extend the task to 10 minutes past a 2-minute lease).
  v2.step = (me, desk) => {
    const [v] = verdict(desk, me);
    if (v !== "allowed") return v;
    const c = v2.claims.get(desk);
    const until = v2.now + 2 * MIN + m.TASK_GRACE_MS;
    v2.claims.set(desk, { kind: "task", conv: me, since: c?.since ?? v2.now, until: Math.max(until, c?.until ?? 0) });
    return "allowed";
  };
  v2.link = (desk, minutes) => v2.viewers.set(desk, { kind: "owner_viewer", since: v2.now, until: v2.now + minutes * MIN });
  v2.fetch = async (url, init) => {
    v2.calls.push(`${init.method} ${url}`);
    if (v2.down) throw new Error("connection refused");
    const u = new URL(url);
    const me = u.pathname.split("/")[4];
    const reply = (status, body) => ({ status, json: async () => body });
    if (init.headers["X-Orkestr-Desktop-Grant"] !== GRANTS[me]) return reply(401, { code: "unauthorized" });
    const list = u.pathname.match(/^\/api\/v2\/conversations\/[0-9a-f-]{36}\/desktop-reservations$/);
    if (list && init.method === "GET") {
      const reservations = [];
      for (const desk of v2.served) {
        const { claim, viewer } = live(desk);
        for (const r of [claim, viewer]) if (r) reservations.push({ ...view(desk, r, me), mine: r.conv === me });
      }
      return reply(200, { schema_version: 1, reservations });
    }
    const one = u.pathname.match(/^\/api\/v2\/conversations\/[0-9a-f-]{36}\/desktops\/([a-z0-9_-]+)\/reservation$/);
    if (!one) return reply(404, { code: "not_found" });
    const desk = one[1];
    const candidates = u.searchParams.has("candidates") ? u.searchParams.get("candidates").split(",").filter(Boolean) : null;
    if (init.method === "GET") return reply(200, state(desk, me, candidates));
    const body = JSON.parse(init.body);
    const { claim, viewer } = live(desk);
    const mine = claim && claim.conv === me;
    const refuse = (code) => {
      const [v, holder] = verdict(desk, me);
      return reply(409, { code, desk, holder: view(desk, holder ?? claim, me), free_desks: v === "desk_busy" ? free(desk, me, []) : [] });
    };
    if (body.op === "reserve") {
      if (body.minutes !== undefined && !(body.minutes >= 1 && body.minutes <= 120)) return reply(400, { code: "invalid_input" });
      if (claim && !mine) return refuse("desk_busy");
      if (mine && claim.kind === "owner_handoff") return refuse("desk_handed_to_owner");
      if (viewer && !mine) return refuse("desk_busy");
      v2.claims.set(desk, { kind: "task", conv: me, since: mine ? claim.since : v2.now, until: Math.max(v2.now + (body.minutes ?? 30) * MIN, mine ? claim.until : 0) });
    } else if (body.op === "handoff") {
      if (claim && !mine) return refuse("desk_busy");
      if (viewer && !mine) return refuse("desk_busy");
      const until = body.until_ms !== undefined ? Math.min(body.until_ms, v2.now + 120 * MIN) : v2.now + (body.minutes ?? 30) * MIN;
      if (until <= v2.now) return reply(409, { code: "reservation_until_invalid" });
      v2.claims.set(desk, { kind: "owner_handoff", conv: me, since: v2.now, until });
    } else if (body.op === "handback") {
      if (!mine || claim.kind !== "owner_handoff") return reply(409, { code: "no_handoff_of_this_chat" });
      v2.claims.set(desk, { kind: "task", conv: me, since: v2.now, until: v2.now + m.TASK_GRACE_MS });
    } else if (body.op === "unreserve") {
      if (claim && !mine) return reply(409, { code: "reservation_of_another_chat" });
      v2.claims.delete(desk);
    } else return reply(400, { code: "invalid_input" });
    return reply(200, state(desk, me, null));
  };
  return v2;
}

function env({ ss = SS_NOBODY } = {}) {
  const dir = mkdtempSync(path.join(tmpdir(), "desk-reserve-"));
  const conversations = {};
  for (const conv of [CHAT_B, CHAT_A]) {
    const file = path.join(dir, `${conv}.env`);
    writeFileSync(file, `ORKESTR_V2_DESKTOP_GRANT=${GRANTS[conv]}\n`);
    conversations[conv] = { label: LABELS[conv], grantEnvFile: file, desks: [] };
  }
  const configPath = path.join(dir, "conversations.json");
  writeFileSync(configPath, JSON.stringify({ conversations }));
  const v2 = fakeV2();
  return { v2, opts: { requireRoot: false, configPath, registry, fetch: v2.fetch, readSs: async () => (typeof ss === "function" ? ss() : ss), gapMs: 1 } };
}

test("the chat's own grant comes from its grantEnvFile, or from the caller; nothing else is accepted", async () => {
  const { v2, opts } = env();
  assert.equal(m.grantFor(CHAT_A, opts), GRANTS[CHAT_A]);
  // desk-login-auto passes the grant it discovered (a chat desk-form does not know).
  const unknown = "00000000-0000-4000-8000-000000000000";
  GRANTS[unknown] = "c".repeat(64);
  assert.equal(m.grantFor(unknown, { ...opts, grant: GRANTS[unknown] }), GRANTS[unknown]);
  assert.equal((await m.gate({ desk: "pa-3", conv: unknown, op: "login" }, { ...opts, grant: GRANTS[unknown] })).allow, true);
  assert.match(v2.calls.at(-1), new RegExp(unknown));
  delete GRANTS[unknown];
  assert.throws(() => m.grantFor(CHAT_A, { ...opts, grant: "not-a-grant" }), /reservation_state_unavailable/);
  // Desk slugs as V2 has them, underscores included.
  assert.equal((await m.status({ desk: "pa_5", conv: CHAT_A }, opts)).desk, "pa_5");
  assert.throws(() => m.grantFor("00000000-0000-4000-8000-000000000000", opts), /reservation_conversation_not_configured/);
  assert.throws(() => m.grantFor("../etc", opts), /reservation_conversation_invalid/);
  assert.throws(() => m.grantFor(CHAT_A, { ...opts, configPath: "/nonexistent" }), /reservation_state_unavailable/);
  assert.equal(m.chatLabel(CHAT_A, opts), "chat-a");
  assert.equal(m.chatLabel("00000000-0000-4000-8000-000000000000", opts), "chat-00000000");
});

test("gate: V2's refusal with holder, nothing done and free desks; the chat's own task goes on", async () => {
  const { v2, opts } = env();
  assert.equal(v2.step(CHAT_B, "pa-4"), "allowed");
  assert.equal((await m.gate({ desk: "pa-4", conv: CHAT_B, op: "click" }, opts)).allow, true);
  const busy = await m.gate({ desk: "pa-4", conv: CHAT_A, op: "navigate" }, opts);
  assert.equal(busy.error, "desk_busy");
  assert.deepEqual(busy.extra.holder, { kind: "task", chat: "chat-b", mine: false, until: new Date(v2.now + 12 * MIN).toISOString() });
  assert.deepEqual(busy.extra.free_desks, ["pa-3"], "own desks first, then pa-3 and pa-4; pa-4 is the busy one");
  assert.match(busy.extra.hint, /chat-b.*nothing was done.*Free now: pa-3\.$/);
  assert.doesNotMatch(JSON.stringify(busy), new RegExp(CHAT_B), "another chat's conversation id is never shown");
  // An allowed step asks V2 once (no free-desk computation); a refused one twice.
  const before = v2.calls.length;
  await m.gate({ desk: "pa-4", conv: CHAT_B, op: "click" }, opts);
  assert.equal(v2.calls.length, before + 1);
  assert.doesNotMatch(v2.calls.at(-1), /candidates/);
});

test("gate: the owner connected through a link V2 did not record keeps every chat but the task holder off", async () => {
  const { v2, opts } = env({ ss: SS_CAN_ON_PA4 });
  v2.step(CHAT_A, "pa-4");
  assert.equal((await m.gate({ desk: "pa-4", conv: CHAT_A, op: "fill" }, opts)).allow, true, "the holder works while the owner watches");
  v2.claims.clear();
  for (const conv of [CHAT_A, CHAT_B]) {
    const r = await m.gate({ desk: "pa-4", conv, op: "click" }, opts);
    assert.deepEqual([r.error, r.extra.holder], ["desk_busy", { kind: "owner_connected", for: "owner" }]);
    assert.deepEqual(r.extra.free_desks, ["pa-3"]);
  }
  // A desk link changes nothing on the desk.
  assert.equal((await m.gate({ desk: "pa-4", conv: CHAT_B, op: "share" }, opts)).allow, true);
  // Reserving or handing over is no way around the owner: it would make the chat the holder.
  for (const op of ["reserve", "handoff"]) {
    const r = await m.gate({ desk: "pa-4", conv: CHAT_B, op }, opts);
    assert.deepEqual([r.error, r.extra.holder.kind], ["desk_busy", "owner_connected"], op);
  }
  v2.step(CHAT_A, "pa-4");
  assert.equal((await m.gate({ desk: "pa-4", conv: CHAT_A, op: "reserve" }, opts)).allow, true, "the holder may keep it");
  v2.claims.clear();
  // A probe gone by the second sample is not the owner.
  let n = 0;
  assert.equal((await m.gate({ desk: "pa-4", conv: CHAT_B, op: "click" }, { ...opts, readSs: async () => (n++ ? SS_NOBODY : SS_CAN_ON_PA4) })).allow, true);
});

test("change: reserve, handoff, handback and unreserve go to V2 as the chat; V2's refusals come back as codes", async () => {
  const { v2, opts } = env();
  const r = await m.change({ op: "reserve", desk: "pa-3", conv: CHAT_A, minutes: 45 }, opts);
  assert.deepEqual([r.reservation.kind, r.reservation.mine, r.changed], ["task", true, true]);
  assert.equal(Date.parse(r.reservation.until), v2.now + 45 * MIN);
  for (const minutes of [0, 121, 1.5, -3, "x"]) await assert.rejects(m.change({ op: "reserve", desk: "pa-3", conv: CHAT_A, minutes }, opts), /reservation_minutes_invalid/);
  await assert.rejects(m.change({ op: "reserve", desk: "pa-3", conv: CHAT_B }, opts), (e) => e.reason === "desk_busy" && e.holder.chat === "chat-a");
  await assert.rejects(m.change({ op: "unreserve", desk: "pa-3", conv: CHAT_B }, opts), /reservation_of_another_chat/);
  await assert.rejects(m.change({ op: "handback", desk: "pa-3", conv: CHAT_A }, opts), /no_handoff_of_this_chat/);
  await assert.rejects(m.change({ op: "handoff", desk: "pa-3", conv: CHAT_A, untilMs: v2.now - 1 }, opts), /reservation_until_invalid/);
  const h = await m.change({ op: "handoff", desk: "pa-3", conv: CHAT_A, untilMs: v2.now + 30 * MIN, shareId: "SyntheticShare01" }, opts);
  assert.deepEqual([h.reservation.kind, h.reservation.for, Date.parse(h.reservation.until)], ["owner_handoff", "owner", v2.now + 30 * MIN]);
  assert.match(v2.calls.at(-1), /^POST .*\/desktops\/pa-3\/reservation$/);
  await assert.rejects(m.change({ op: "reserve", desk: "pa-3", conv: CHAT_A }, opts), /desk_handed_to_owner/);
  const back = await m.change({ op: "handback", desk: "pa-3", conv: CHAT_A }, opts);
  assert.deepEqual([back.reservation.kind, Date.parse(back.reservation.until)], ["task", v2.now + m.TASK_GRACE_MS]);
  assert.equal((await m.change({ op: "unreserve", desk: "pa-3", conv: CHAT_A }, opts)).reservation, null);
  await assert.rejects(m.change({ op: "steal", desk: "pa-3", conv: CHAT_A }, opts), /reservation_op_invalid/);
  await assert.rejects(m.change({ op: "reserve", desk: "../x", conv: CHAT_A }, opts), /reservation_desk_invalid/);
  // touch is V2's now: every recorded acquire extends the task.
  assert.equal(m.touch({ desk: "pa-3", conv: CHAT_A, label: "chat-a" }), null);
});

test("V2 down, or a V2 without the routes: refused as unavailable, never as free", async () => {
  const { v2, opts } = env();
  v2.down = true;
  await assert.rejects(m.gate({ desk: "pa-4", conv: CHAT_A, op: "fill" }, opts), /reservation_state_unavailable/);
  await assert.rejects(m.change({ op: "reserve", desk: "pa-4", conv: CHAT_A }, opts), /reservation_state_unavailable/);
  await assert.rejects(m.listReservations(opts), /reservation_state_unavailable/);
  v2.down = false;
  const old = { ...opts, fetch: async () => ({ status: 404, json: async () => ({ code: "not_found" }) }) };
  await assert.rejects(m.gate({ desk: "pa-4", conv: CHAT_A, op: "fill" }, old), /reservation_state_unavailable/);
  await assert.rejects(m.change({ op: "reserve", desk: "pa-4", conv: CHAT_A }, old), /reservation_state_unavailable/);
});

test("listReservations: every desk's reservations by chat name, read with any configured chat's grant", async () => {
  const { v2, opts } = env();
  v2.step(CHAT_B, "pa-4");
  v2.link("pa-2", 20);
  const all = await m.listReservations(opts);
  assert.deepEqual(all.get("pa-4"), [{ kind: "task", chat: "chat-b", until: new Date(v2.now + 12 * MIN).toISOString() }]);
  assert.deepEqual(all.get("pa-2"), [{ kind: "owner_viewer", until: new Date(v2.now + 20 * MIN).toISOString() }]);
  assert.equal(all.get("pa-3"), undefined);
  // A chat whose grant V2 no longer accepts is skipped; V2 not answering stops the listing.
  const revoked = { ...opts, fetch: async (url, init) => (url.includes(CHAT_B) ? { status: 401, json: async () => ({}) } : v2.fetch(url, init)) };
  assert.equal((await m.listReservations(revoked)).get("pa-4").length, 1);
  let asked = 0;
  const flaky = { ...opts, fetch: async (url, init) => { asked++; if (url.includes(CHAT_B)) throw new Error("connection reset"); return v2.fetch(url, init); } };
  await assert.rejects(m.listReservations(flaky), /reservation_state_unavailable/);
  assert.equal(asked, 1, "no other chat is tried after a transport error");
});

test("deskLeases: one withdrawn grant does not hide the leases, an unanswered question does", async () => {
  const { opts } = env();
  const lease = { active: true, last_activity_ms: 5 };
  const answers = (first) => async (url) => (url.includes(CHAT_B) ? first() : { status: 200, json: async () => ({ verdict: "allowed", lease }) });
  const seen = await m.deskLeases(["pa", "pa-2"], { ...opts, fetch: answers(() => ({ status: 401, json: async () => ({}) })) });
  assert.deepEqual([...seen], ["pa", "pa-2"].map((d) => [d, { active: true, lastActivityMs: 5 }]));
  await assert.rejects(m.deskLeases(["pa"], { ...opts, fetch: answers(() => { throw new Error("connection reset"); }) }), /reservation_state_unavailable/);
  await assert.rejects(m.deskLeases(["pa"], { ...opts, fetch: async () => ({ status: 401, json: async () => ({}) }) }), /reservation_state_unavailable/);
});

test("the 2026-11-26 evening on pa-4, with the reservations in V2", async () => {
  const { v2, opts } = env();
  const at = (t) => { v2.now = Date.parse(t); };
  // 18:40-19:31 chat-b works on pa-4, one lease per step.
  at("2026-11-26T19:19:00.000Z");
  assert.equal(v2.step(CHAT_B, "pa-4"), "allowed");
  // 19:20:14 desk-login-auto --share: the desk is handed to the owner for the link's 30 minutes.
  at("2026-11-26T19:20:14.000Z");
  await m.change({ op: "handoff", desk: "pa-4", conv: CHAT_B, untilMs: v2.now + 30 * MIN }, opts);
  // Chat B's own next step, and any other tool of Chat B, is refused at V2's acquire.
  at("2026-11-26T19:31:00.000Z");
  assert.equal(v2.step(CHAT_B, "pa-4"), "desk_handed_to_owner");
  const hosting = await m.gate({ desk: "pa-4", conv: CHAT_B, op: "observe" }, opts);
  assert.deepEqual([hosting.error, hosting.extra.free_desks], ["desk_handed_to_owner", []]);
  assert.match(hosting.extra.hint, /handback/);
  // 19:33 Chat A works on pa-3 (#658: its own stale row no longer blocks it).
  at("2026-11-26T19:33:32.000Z");
  assert.equal(v2.step(CHAT_A, "pa-3"), "allowed");
  // 19:35:06 it moves to pa-4: refused, told who has it and to stay on pa-3.
  at("2026-11-26T19:35:06.000Z");
  assert.equal(v2.step(CHAT_A, "pa-4"), "desk_busy");
  const chatA = await m.gate({ desk: "pa-4", conv: CHAT_A, op: "navigate" }, opts);
  assert.deepEqual(chatA.extra.holder, { kind: "owner_handoff", chat: "chat-b", mine: false, until: "2026-11-26T19:50:14.000Z", for: "owner" });
  assert.deepEqual(chatA.extra.free_desks, ["pa-3"]);
  assert.match(chatA.extra.hint, /the owner is using pa-4 \(handed to him by chat-b\).*Free now: pa-3/);
  // 19:51:00 the owner opens pa-4 through Virtual Desks: V2 records his viewing window for the link (60 minutes).
  at("2026-11-26T19:51:00.000Z");
  v2.link("pa-4", 60);
  // 19:51:36.8 Chat A's fill on pa-4 is refused, by V2 and by this gate.
  at("2026-11-26T19:51:36.800Z");
  assert.equal(v2.step(CHAT_A, "pa-4"), "desk_busy");
  const viewing = await m.gate({ desk: "pa-4", conv: CHAT_A, op: "fill" }, opts);
  assert.deepEqual([viewing.error, viewing.extra.holder.kind], ["desk_busy", "owner_viewer"]);
  await assert.rejects(m.change({ op: "reserve", desk: "pa-4", conv: CHAT_A }, opts), /desk_busy/, "reserving is no way around the owner");
  // Even without V2's record (an older link), his connection seen on the host keeps Chat A off.
  v2.viewers.clear();
  const connected = await m.gate({ desk: "pa-4", conv: CHAT_A, op: "fill" }, { ...opts, readSs: async () => SS_CAN_ON_PA4 });
  assert.deepEqual([connected.error, connected.extra.holder.kind], ["desk_busy", "owner_connected"]);
});
