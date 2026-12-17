// Owner-approved operator calls against live V2 (2026-11-11 forced release).
// usage: node v2_owner_ops.mjs status <conv...> | stop <conv...> | timers <ns...> | rearm <ns...>
// Prints no secrets. Logs in with the stored owner login, logs out at the end.
import { readFileSync } from "node:fs";
import http from "node:http";
import { randomUUID } from "node:crypto";

const [mode, ...ids] = process.argv.slice(2);
const BASE = "http://127.0.0.1:19822";
const ORIGIN = "https://@@V2_PUBLIC_HOST@@";
const owner = JSON.parse(readFileSync("/var/lib/orkestr-v2-pilot/owner-credentials.json", "utf8"));
let cookie = "", csrf = "";
const call = (method, path, body) => new Promise((resolve, reject) => {
  const headers = { origin: ORIGIN, host: new URL(ORIGIN).host, accept: "application/json" };
  const data = body === undefined ? undefined : Buffer.from(JSON.stringify(body));
  if (data) { headers["content-type"] = "application/json"; headers["content-length"] = data.length; }
  if (cookie) { headers.cookie = cookie; if (method !== "GET") headers["x-orkestr-csrf"] = csrf; }
  const req = http.request(BASE + path, { method, headers }, (res) => {
    const chunks = []; res.on("data", (c) => chunks.push(c));
    res.on("end", () => { const text = Buffer.concat(chunks).toString("utf8"); let json = null; try { json = JSON.parse(text); } catch {}
      const sc = res.headers["set-cookie"]; resolve({ status: res.statusCode, json, text: text.slice(0, 300), setCookie: Array.isArray(sc) ? sc[0] : sc }); });
  });
  req.on("error", reject); if (data) req.write(data); req.end();
});
const pick = (o, keys) => Object.fromEntries(keys.filter((k) => o && k in o).map((k) => [k, o[k]]));

const login = await call("POST", "/api/v2/browser/session", { username: owner.username, password: owner.password });
if (login.status !== 200) { console.log("login", login.status); process.exit(2); }
cookie = (login.setCookie || "").split(";")[0]; csrf = login.json?.csrf_token || "";
try {
  for (const id of ids) {
    if (mode === "status" || mode === "stop") {
      const s = await call("GET", `/api/v2/conversations/${id}/execution`);
      const v = s.json || {};
      const st = v.status || v;
      console.log(id.slice(0, 8), "status", s.status, JSON.stringify(pick(st, ["phase", "run_id", "revision", "conversation_revision", "control_revision", "capabilities"])), s.status !== 200 ? s.text : "");
      if (mode === "stop" && st.run_id && ["Running", "Starting", "Queued", "running", "starting", "queued"].includes(String(st.phase))) {
        const body = { run_id: st.run_id, expected_revision: st.revision ?? st.conversation_revision, request_key: `forced-release-20261111-${id.slice(0, 8)}-${randomUUID().slice(0, 8)}` };
        if (st.control_revision !== undefined) body.expected_control_revision = st.control_revision;
        const r = await call("POST", `/api/v2/conversations/${id}/stop`, body);
        console.log(id.slice(0, 8), "stop", r.status, r.text);
      }
    } else if (mode === "timers" || mode === "rearm") {
      const t = await call("GET", `/api/v2/timers/${encodeURIComponent(id)}`);
      const d = t.json || {};
      console.log(id.slice(0, 8), "timer", t.status, JSON.stringify(pick(d, ["state", "controller_armed", "controller_hold", "revision", "generation", "next_due_ms"])), "has_instruction", !!d.instruction);
      if (mode === "rearm" && d.state === "enabled" && d.controller_armed === false && d.instruction && d.conversation_id) {
        const dis = await call("POST", `/api/v2/timers/${id}/control`, { expected_revision: d.revision, request_key: `forced-release-rearm-off-${id.slice(0, 8)}-${randomUUID().slice(0, 8)}`, action: "disable" });
        console.log(id.slice(0, 8), "disable", dis.status, dis.status >= 300 ? dis.text : "");
        if (dis.status < 300) {
          const r2 = await call("GET", `/api/v2/timers/${encodeURIComponent(id)}`);
          const en = await call("POST", `/api/v2/timers/${id}/enable`, { expected_revision: r2.json.revision, request_key: `forced-release-rearm-on-${id.slice(0, 8)}-${randomUUID().slice(0, 8)}`, conversation_id: d.conversation_id, text: d.instruction });
          console.log(id.slice(0, 8), "enable", en.status, en.status >= 300 ? en.text : "");
          const r3 = await call("GET", `/api/v2/timers/${encodeURIComponent(id)}`);
          console.log(id.slice(0, 8), "after", JSON.stringify(pick(r3.json || {}, ["state", "controller_armed", "controller_hold", "revision", "generation", "next_due_ms"])));
        }
      }
    } else if (mode === "get") {
      const r = await call("GET", id);
      const out = process.env.OUT; if (out) { const { writeFileSync } = await import("node:fs"); writeFileSync(out, r.text.length >= 300 ? JSON.stringify(r.json) : r.text, { mode: 0o600 }); }
      console.log("get", id, r.status, out ? "saved" : r.text);
    } else if (mode === "held") {
      const r = await call("GET", `/api/v2/conversations/${id}/held-inputs`);
      console.log(id.slice(0, 8), "held", r.status, "eligible_input_available=", r.json?.eligible_input_available);
    } else if (mode === "retirebatch") {
      // ids = [JSON file of [{conv, message_id}]]; RETIRE_PREFIX + REASON from env; one line per input.
      const items = JSON.parse(readFileSync(id, "utf8"));
      const { appendFileSync } = await import("node:fs");
      for (const it of items) {
        const r = await call("POST", `/api/v2/conversations/${it.conv}/inputs/${it.message_id}/retire`,
          { request_key: `${process.env.RETIRE_PREFIX}:${it.message_id}`, reason: process.env.REASON });
        const line = `${it.conv.slice(0, 8)} ${it.message_id} retire ${r.status}${r.status >= 300 ? " " + r.text.slice(0, 160) : ""}`;
        console.log(line);
        if (process.env.RESULT_LOG) appendFileSync(process.env.RESULT_LOG, line + "\n");
        // Space Core writer transactions so live window openings never queue behind this batch.
        await new Promise((res) => setTimeout(res, Number(process.env.THROTTLE_MS || 0)));
      }
    } else if (mode === "retire") {
      const conv = process.env.CONV; const reason = process.env.REASON;
      const r = await call("POST", `/api/v2/conversations/${conv}/inputs/${id}/retire`, { request_key: `ork798-owner-dropped-20261112:${id}`, reason });
      console.log(id.slice(0, 8), "retire", r.status, r.text);
    } else if (mode === "readmit-retire") {
      // Supported resend contract (v2/compat/v1_runtime/recovery.py retire_original): retire the original with
      // reason adapter_readmit so a later message may name it in retry_of (message_retries.rs requires that reason).
      const conv = process.env.CONV;
      const r = await call("POST", `/api/v2/conversations/${conv}/inputs/${id}/retire`, { request_key: `adapter-readmit:${id}`.slice(0, 128), reason: "adapter_readmit" });
      console.log(id.slice(0, 8), "readmit-retire", r.status, r.status >= 300 ? r.text : JSON.stringify({ state: r.json?.state, message_id: r.json?.message_id, duplicate: r.json?.duplicate }));
    } else if (mode === "lastreplies") {
      let all = [], after = null;
      for (let i = 0; i < 200; i++) {
        const r = await call("GET", `/api/v2/conversations/${id}/accepted-results${after !== null ? `?after_sequence=${after}` : ""}`);
        const page = r.json?.results || []; all = all.concat(page);
        if (!r.json?.next_after_sequence || page.length === 0 || r.json.next_after_sequence === after) break;
        after = r.json.next_after_sequence;
      }
      const res = all.slice(-Number(process.env.N || 3));
      for (const x of res) {
        if (!x.payload_id) continue;
        const p = await call("GET", `/api/v2/conversations/${id}/payloads/${x.payload_id}`);
        const j = p.json || {}; const t = j.text || j.payload?.text || JSON.stringify(j).slice(0, 2500);
        console.log("=== run", (x.run_id || "").slice(0, 8), "\n", String(t).slice(0, 2500));
      }
    } else if (mode === "accepted") {
      const r = await call("GET", `/api/v2/conversations/${id}/accepted-results${process.env.QS || ""}`);
      const out = process.env.OUT; if (out) { const { writeFileSync } = await import("node:fs"); writeFileSync(out, JSON.stringify(r.json), { mode: 0o600 }); }
      console.log(id.slice(0, 8), "accepted", r.status, out ? "saved" : r.text);
    } else if (mode === "window") {
      const st = await call("GET", `/api/v2/conversations/${id}/window`);
      console.log(id.slice(0, 8), "window-status", st.status, JSON.stringify(st.json).slice(0, 400));
      const body = { request_key: `operator-window-${randomUUID()}`, input_message_id: process.env.MSG_ID, input_event_id: process.env.EVENT_ID,
        input_request_key: process.env.MSG_KEY, expected_generation: Number(process.env.GEN), window_id: null, predecessor_window_id: process.env.PRED || null };
      if (process.env.WINDOW_ID) { body.window_id = process.env.WINDOW_ID; body.predecessor_window_id = null; }
      const r = await call("POST", `/api/v2/conversations/${id}/window`, body);
      console.log(id.slice(0, 8), "admit", r.status, r.text);
      // The server keeps opening the window after an HTTP 408/503, and the
      // open authenticates with THIS browser session (idle credential issuance
      // checks browser_owner). Logging out now kills the open mid-flight
      // ("retired window credential refused", PA gen 121, 2026-11-26). Keep
      // the session until the window is active or definitely not opening.
      if (r.status !== 400 && r.status !== 409) {
        const until = Date.now() + Number(process.env.SETTLE_MS || 180000);
        let last = "";
        while (Date.now() < until) {
          await new Promise((res) => setTimeout(res, 3000));
          const s = await call("GET", `/api/v2/conversations/${id}/window`);
          const w = s.json || {};
          const line = `${w.generation} ${w.state} ${String(w.window_id || "").slice(0, 8)}`;
          if (line !== last) { console.log(id.slice(0, 8), "settle", s.status, line); last = line; }
          if (s.status === 200 && w.state && w.state !== "opening") break;
        }
      }
    } else if (mode === "reconcile") {
      const r = await call("POST", `/api/v2/conversations/${id}/window/reconcile`, { window_id: process.env.WINDOW_ID, generation: Number(process.env.GEN), decision: process.env.DECISION || "abandon_unaccepted" });
      console.log(id.slice(0, 8), "reconcile", r.status, r.status < 300 ? JSON.stringify(r.json) : r.text);
    } else if (mode === "say") {
      const text = readFileSync(process.env.SAY_FILE, "utf8").trim();
      const body = { client_message_id: process.env.SAY_KEY, text, author: "owner" };
      if (process.env.RETRY_OF) body.retry_of = process.env.RETRY_OF; // resend of an input Core retired with reason adapter_readmit
      const r = await call("POST", `/api/v2/conversations/${id}/messages`, body);
      console.log(id.slice(0, 8), "say", r.status, r.status >= 300 ? r.text : "");
    } else if (mode === "continue") {
      const text = "Orkestr update is finished. Your previous task was paused for the update; continue it from where you stopped.";
      const r = await call("POST", `/api/v2/conversations/${id}/messages`, { client_message_id: `forced-release-continue-20261111-${id}`, text });
      console.log(id.slice(0, 8), "continue", r.status, r.status >= 300 ? r.text : "");
    }
  }
} finally {
  const out = await call("DELETE", "/api/v2/browser/session");
  console.log("logout", out.status);
}
