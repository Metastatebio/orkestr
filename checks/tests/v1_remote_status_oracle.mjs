// Regenerates apps/server/src/capability/mcp_oauth/bridge/remote-status.json:
// what the pinned V1 bridge answers in get_thread_status for a thread whose
// work runs in native Core, for each native execution state Core can report.
// Usage: node checks/tests/v1_remote_status_oracle.mjs /path/to/orkestr-v1-legacy [--check]
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";
import { register } from "node:module";
import path from "node:path";
import { pathToFileURL } from "node:url";

const [checkout, mode] = process.argv.slice(2);
assert(checkout, "Pass a checkout of orkestr-v1-legacy at v1-live-server-20261217.");
const git = (...args) => execFileSync("git", ["-C", checkout, ...args], { encoding: "utf8" }).trim();
assert.equal(git("rev-parse", "v1-live-server-20261217^{commit}"), "72c390410cb35586a467bf7618a9abebec970ba9");
assert.equal(git("rev-parse", "HEAD"), git("rev-parse", "v1-live-server-20261217^{commit}"));
// The status module needs one constant from thread-queue-control.js, whose
// other imports pull in the whole V1 server and its packages. Serve that
// module as its own pinned QUEUED_INPUT_STATES line so no install is needed.
const queueControl = path.resolve(checkout, "server/dist/server/packages/core/src/thread-queue-control.js");
const constant = (await readFile(queueControl, "utf8")).split("\n").filter(line => line.startsWith("export const QUEUED_INPUT_STATES = "));
assert.equal(constant.length, 1);
register("data:text/javascript," + encodeURIComponent(`
export async function load(url, context, next) {
    if (url === ${JSON.stringify(pathToFileURL(queueControl).href)})
        return { format: "module", shortCircuit: true, source: ${JSON.stringify(constant[0])} };
    return next(url, context);
}`));
const { remoteBridgeStatus } = await import(pathToFileURL(path.resolve(
    checkout, "server/dist/server/packages/core/src/thread-bridge-remote-status.js")));

const NOW = 1798000000000;
const RUN = "0b5f3a52-6a8c-4f0e-9a51-2f1f6c1f2a10";
const FAST = "5c7f4d1e-2b3a-4c5d-8e9f-0a1b2c3d4e5f";
const role = (phase, extra = {}) => ({
    phase, runId: RUN, observedAtMs: NOW, lastProgressAtMs: null, failure: null,
    provider: "codex", model: "gpt-fixture-1", queueObserved: true, queueAgeMs: null, ...extra,
});
// Each case: the native roles Core reports plus its count of queued inputs.
const cases = [
    ["no_run", null, null, 0],
    ["queued", role("queued", { runId: null, provider: null, model: null, queueAgeMs: 1200 }), null, 1],
    ["starting", role("starting"), null, 0],
    ["running_with_progress", role("running", { lastProgressAtMs: NOW - 900 }), null, 0],
    ["running_with_queue", role("running", { queueAgeMs: 300 }), null, 1],
    ["cancel_requested", role("cancel_requested"), null, 0],
    ["failed_quota", role("failed", { failure: "quota" }), null, 0],
    ["failed_unclassified", role("failed"), null, 0],
    ["failed_model_unavailable", role("failed", { failure: "model_unavailable" }), null, 0],
    ["blocked_policy", role("blocked", { failure: "policy" }), null, 0],
    ["blocked_unclassified", role("blocked", { provider: "claude", model: null }), null, 0],
    ["cancelled", role("cancelled"), null, 0],
    ["cancelled_policy", role("cancelled", { failure: "policy" }), null, 0],
    ["awaiting_acceptance", role("awaiting_acceptance"), null, 0],
    ["completed", role("completed"), null, 0],
    ["completed_then_queued", role("completed", { queueAgeMs: 500 }), null, 1],
    ["fast_running", role("completed"), role("running", { runId: FAST, provider: "claude", model: "claude-fixture" }), 0],
    ["fast_only", null, role("starting", { runId: FAST }), 0],
];
const thread = { id: "thread-fixture", binding: { connector: "whatsapp", remoteThreadId: "remote-fixture" } };
const env = { ORKESTR_REMOTE_THREAD_BACKEND_URL: "http://127.0.0.1:9" };
const out = [];
for (const [name, deep, fast, queued] of cases) {
    const observation = {
        source: "core", version: 1, publicThreadId: thread.id, observedAtMs: NOW,
        roles: { deep, fast }, queuedInputs: Array.from({ length: queued }, (_, i) => ({ i })),
    };
    const fetchImpl = async () => ({ ok: true, status: 200, json: async () => observation });
    const expected = await remoteBridgeStatus(thread, env, { fetchImpl, now: () => NOW, inputs: [] });
    const strip = value => value && Object.fromEntries(Object.entries(value).filter(([key]) => !key.startsWith("queue")));
    out.push({ name, input: { deep: strip(deep), fast: strip(fast), queueAgeMs: deep?.queueAgeMs ?? null,
        queuedInputs: queued, observedAtMs: NOW }, expected });
}
const target = new URL("../../apps/server/src/capability/mcp_oauth/bridge/remote-status.json", import.meta.url);
const text = JSON.stringify(out, null, 1) + "\n";
if (mode === "--check") assert.equal(await readFile(target, "utf8"), text);
else await writeFile(target, text);
