// page-qa (2026-11-21): manifest checks, path guards, workspace resolution, the CLI's refusals, and full runs in
// headless Chrome against local fixture folders (no real site, every request answered by page-qa itself).
//
//   node --test ops/page-qa/tests/page-qa.test.mjs
//
// Browser tests need Chrome (PAGE_QA_TEST_CHROME, else /usr/bin/google-chrome) and playwright-core: PAGE_QA_TEST_VENDOR,
// else the installed release dir, else the pinned tarball of vendor.json (sha512-checked download). They skip
// without either. Chrome's own sandbox is used only with PAGE_QA_TEST_SANDBOX=1 (CI users may not have it).
import { test, after } from "node:test";
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, linkSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync, readdirSync, realpathSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const DIR = fileURLToPath(new URL("..", import.meta.url));
const TOOL = join(DIR, "page-qa");
const m = await import(pathToFileURL(TOOL).href + "?page-qa-test");
const sha = (b) => createHash("sha256").update(b).digest("hex");
const work = realpathSync(mkdtempSync(join(tmpdir(), "page-qa-test-")));
after(() => rmSync(work, { recursive: true, force: true }));

// Chrome and the pinned library, resolved before any test is defined (a later top-level await would let the
// root after() hook remove `work` while the download still runs).
const CHROME = [process.env.PAGE_QA_TEST_CHROME, "/usr/bin/google-chrome", "/usr/bin/google-chrome-stable"].find((b) => b && existsSync(b)) || "";
async function vendorDir() {
  if (process.env.PAGE_QA_TEST_VENDOR) return process.env.PAGE_QA_TEST_VENDOR;
  if (existsSync(join(m.VENDOR.dir, "index.mjs"))) return m.VENDOR.dir;
  const v = JSON.parse(readFileSync(join(DIR, "vendor.json"), "utf8"));
  try {
    const res = await fetch(v.tarball, { signal: AbortSignal.timeout(60000) });
    if (!res.ok) return "";
    const buf = Buffer.from(await res.arrayBuffer());
    if ("sha512-" + createHash("sha512").update(buf).digest("base64") !== v.integrity) return "";
    const d = join(work, "vendor"); mkdirSync(d);
    writeFileSync(join(d, "pkg.tgz"), buf);
    execFileSync("tar", ["-xzf", join(d, "pkg.tgz"), "-C", d]);
    const got = m.treeDigest(join(d, "package"), { requireRoot: false });
    return got.sha256 === v.tree_sha256 ? join(d, "package") : "";
  } catch (e) { if (process.env.PAGE_QA_TEST_DEBUG) console.error("vendor download:", e); return ""; }
}
const VENDOR_DIR = CHROME ? await vendorDir() : "";
const SKIP = !CHROME ? "no Chrome (set PAGE_QA_TEST_CHROME)" : !VENDOR_DIR ? "playwright-core not available (offline?)" : false;

const ORIGIN = "https://shop-draft.test.invalid";
const PAGE = (lang) => `<!doctype html><html lang="${lang}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="robots" content="noindex,nofollow"><link rel="canonical" href="${ORIGIN}/${lang}/"><link rel="alternate" hreflang="de" href="${ORIGIN}/de/">
<link rel="stylesheet" href="/style.css"><title>Draft ${lang}</title></head><body><main>
<h1>Tool</h1><form id="f"><label for="max">Max</label><input id="max" name="max"><select id="size"><option value="s">S</option><option value="m">M</option></select>
<button type="submit">Show</button></form><div id="results"></div>
<button id="allow">Allow</button><button id="decline">Decline</button><a id="shop" href="https://real-shop.test.invalid/p?x=1">Shop</a>
</main><script src="/app.js"></script></body></html>`;
const APP = `let consent=false,sent=false;const send=(e)=>{if(consent)fetch("/_events",{method:"POST",headers:{"Content-Type":"application/json"},body:JSON.stringify({event:e,site:"t1",test:true}),keepalive:true});};
document.getElementById("allow").onclick=()=>{consent=true;if(!sent){send("pageview");sent=true;}};
document.getElementById("decline").onclick=()=>{consent=false;};
document.getElementById("shop").addEventListener("click",()=>send("product_click"));
document.getElementById("f").addEventListener("submit",(e)=>{e.preventDefault();const r=document.getElementById("results");r.replaceChildren();
const max=document.getElementById("max").value;const n=max==="0"?0:(document.getElementById("size").value==="m"?2:1);
for(let i=0;i<n;i++){const a=document.createElement("article");a.className="result";a.textContent="Result "+(i+1)+" · 12,50 €";r.append(a);}send("tool_use");});
document.documentElement.dataset.ready="true";`;
const CSS = "body{font:16px/1.4 sans-serif;margin:0;padding:12px}";

function makeWorkspace(name, files = {}) {
  const ws = join(work, name);
  const all = { "site/de/index.html": PAGE("de"), "site/en/index.html": PAGE("en"), "site/app.js": APP, "site/style.css": CSS, "notes/source.txt": "frozen source\n", ...files };
  for (const [p, body] of Object.entries(all)) { mkdirSync(join(ws, p, ".."), { recursive: true }); writeFileSync(join(ws, p), body); }
  return ws;
}
const pins = (ws, rels, prefix = "") => Object.fromEntries(rels.map((r) => [r, sha(readFileSync(join(ws, prefix + r)))]));
function manifest(ws, extra = {}) {
  return {
    format: "orkestr-page-qa-v1", name: "unit", output_dir: "qa-out",
    fixture: { root: "site", origin: ORIGIN, files: pins(ws, ["de/index.html", "en/index.html", "app.js", "style.css"], "site/") },
    inputs: pins(ws, ["notes/source.txt"]),
    mocks: [{ name: "events", method: "POST", path: "/_events", body: '{"ok":true}' }],
    cases: [{ name: "de-mobile", url: "/de/?test=1", viewport: { width: 390, height: 844 }, is_mobile: true, has_touch: true, locale: "de-DE", steps: [{ wait_for: 'html[data-ready="true"]' }] }],
    ...extra,
  };
}

// ------------------------------------------------------------------------------------------------ paths
test("relative paths: no .., no absolute, no empty segments", () => {
  assert.equal(m.relPath("a/b.html"), "a/b.html");
  for (const bad of ["../x", "a/../b", "/abs", "a//b", "a/./b", "", "a\\b", "a\0b"]) assert.throws(() => m.relPath(bad), /path_invalid/);
  assert.equal(m.inWorkspace("/ws", "/ws/a/b"), "/ws/a/b");
  assert.throws(() => m.inWorkspace("/ws", "/wsx/a"), (e) => e.code === "path_outside_workspace");
  assert.throws(() => m.inWorkspace("/ws", "/ws/../etc/passwd"), (e) => e.code === "path_outside_workspace");
});

test("fixture URL paths: directory index, no traversal", () => {
  assert.equal(m.fixturePath("/", "index.html"), "index.html");
  assert.equal(m.fixturePath("/de/", "index.html"), "de/index.html");
  assert.equal(m.fixturePath("/app.js", "index.html"), "app.js");
  assert.equal(m.fixturePath("/%2e%2e/etc/passwd", "index.html"), null);
  assert.equal(m.fixturePath("/a//b", "index.html"), null);
  assert.equal(m.fixturePath("/a%00b", "index.html"), null);
});

test("output folder: created below the workspace, never through a symlink", () => {
  const ws = makeWorkspace("mk");
  assert.equal(m.mkdirUnder(ws, join(ws, "a/b/c")), join(ws, "a/b/c"));
  mkdirSync(join(work, "elsewhere"), { recursive: true });
  symlinkSync(join(work, "elsewhere"), join(ws, "link"));
  assert.throws(() => m.mkdirUnder(ws, join(ws, "link/x")), (e) => e.code === "output_dir_unsafe");
  assert.throws(() => m.mkdirUnder(ws, join(work, "elsewhere")), (e) => e.code === "path_outside_workspace");
});

// ------------------------------------------------------------------------------------------------ manifest
test("manifest: a valid one is normalised, templates take vars", () => {
  const ws = makeWorkspace("v1");
  const spec = m.validateManifest(manifest(ws, {
    templates: { t: [{ assert_text: { selector: "h1", equals: "{{title}}" } }, { assert_count: { selector: ".result", equals: "{{n}}" } }] },
    cases: [{ name: "c1", url: "/{{lang}}/", viewport: { width: 1440, height: 1000 }, locale: "de-DE", template: "t", vars: { lang: "de", title: "Tool", n: 2 } }],
  }), ws);
  const c = spec.cases[0];
  assert.equal(c.steps[0].op, "goto");
  assert.equal(c.steps[0].url, ORIGIN + "/de/");
  assert.equal(c.steps[1].equals, "Tool");
  assert.equal(c.steps[2].equals, 2);
  assert.equal(c.device_scale_factor, 1);
  assert.equal(spec.fixture.files.length, 4);
  assert.equal(spec.mocks.get("events").base, ORIGIN + "/_events");
});

test("manifest: refusals", () => {
  const ws = makeWorkspace("v2");
  const bad = (extra, re) => assert.throws(() => m.validateManifest(manifest(ws, extra), ws), (e) => re.test(e.code + " " + e.detail));
  bad({ extra_key: 1 }, /unknown key extra_key/);
  bad({ format: "v0" }, /format/);
  bad({ cases: [{ name: "c", url: "https://elsewhere.test/", viewport: { width: 390, height: 844 }, locale: "de-DE" }] }, /navigation_outside_fixture/);
  bad({ cases: [{ name: "c", url: "/", viewport: { width: 390, height: 844 }, locale: "de-DE", steps: [{ assert_mock: { mock: "nope", count: 0 } }] }] }, /not declared/);
  bad({ cases: [{ name: "c", url: "/", viewport: { width: 390, height: 844 }, locale: "de-DE", steps: [{ click: "a", fill: { selector: "b", value: "" } }] }] }, /one of/);
  bad({ cases: [{ name: "c", url: "/", viewport: { width: 99999, height: 844 }, locale: "de-DE" }] }, /viewport/);
  bad({ cases: [{ name: "c", url: "/", viewport: { width: 390, height: 844 }, locale: "de-DE", template: "missing" }] }, /template/);
  bad({ templates: { t: [{ assert_text: { selector: "h1", equals: "{{nope}}" } }] }, cases: [{ name: "c", url: "/", viewport: { width: 390, height: 844 }, locale: "de-DE", template: "t" }] }, /unknown var/);
  bad({ fixture: { root: "site", origin: ORIGIN, files: { "../x": "0".repeat(64) } } }, /path_invalid/);
  bad({ fixture: { root: "site", origin: ORIGIN, files: { "app.js": "XYZ" } } }, /sha256/);
  bad({ fixture: { root: "/etc", origin: ORIGIN, files: { passwd: "0".repeat(64) } } }, /path_outside_workspace/);
  bad({ cases: [{ name: "c", url: "/", viewport: { width: 390, height: 844 }, locale: "de-DE", steps: [{ wait_ms: 60000 }] }] }, /wait_ms/);
  bad({ cases: [{ name: "c", url: "/", viewport: { width: 390, height: 844 }, locale: "de-DE", steps: [{ assert_text: { selector: "h1", matches: "(" } }] }] }, /regular expression/);
  bad({ limits: { deadline_s: 500 } }, /deadline_s/);
});

test("inputs: pinned sha256, no symlinks, no hard links", () => {
  const ws = makeWorkspace("inp");
  const ok = m.verifyInputs(m.validateManifest(manifest(ws), ws), ws);
  assert.equal(ok.inputs.length, 5);
  assert.equal(ok.served.get("de/index.html").type, "text/html; charset=utf-8");
  const mf = manifest(ws);
  mf.inputs["notes/source.txt"] = "0".repeat(64);
  assert.throws(() => m.verifyInputs(m.validateManifest(mf, ws), ws), (e) => e.code === "input_hash_mismatch" && e.extra.mismatches[0].path === "notes/source.txt");
  writeFileSync(join(work, "outside.txt"), "x");
  symlinkSync(join(work, "outside.txt"), join(ws, "notes/link.txt"));
  const mf2 = manifest(ws); mf2.inputs["notes/link.txt"] = sha(Buffer.from("x"));
  assert.throws(() => m.verifyInputs(m.validateManifest(mf2, ws), ws), (e) => e.code === "symlink_refused");
  linkSync(join(work, "outside.txt"), join(ws, "notes/hard.txt"));
  const mf3 = manifest(ws); mf3.inputs["notes/hard.txt"] = sha(Buffer.from("x"));
  assert.throws(() => m.verifyInputs(m.validateManifest(mf3, ws), ws), (e) => e.code === "file_hardlinked");
});

// customer (2026-11-21 09:22Z): `check backlink_ops/state/page-qa-2026-11-21/manifest.json` with host.exec's cwd "/" said
// only file_not_found. Relative paths resolve against the workspace root whatever the cwd, and every file refusal
// names the resolved absolute path and errno.
test("manifest path: relative to the workspace root (not the cwd); refusals name the absolute path", { skip: process.getuid() === 0 ? "runs as root" : false }, async () => {
  const ws = makeWorkspace("relpath");
  mkdirSync(join(ws, "deep/state"), { recursive: true });
  writeFileSync(join(ws, "deep/state/manifest.json"), JSON.stringify(manifest(ws)));
  const job = (mf) => ({ mode: "check", conversation: "00000000-0000-4000-8000-000000000000", workspace: ws, manifest: mf, out: "", run_id: "rel",
    started_at: Date.now(), deadline_at: Date.now() + 30000, netns: false });
  const cwd = process.cwd();
  try {
    for (const dir of ["/", join(ws, "deep")]) {
      process.chdir(dir);
      const r = await m.runJob(job("deep/state/manifest.json"));
      assert.equal(r.exit, 0);
      assert.equal(r.summary.manifest.path, join(ws, "deep/state/manifest.json"));
      assert.equal(r.summary.inputs_verified, 5);
    }
    assert.equal((await m.runJob(job(join(ws, "deep/state/manifest.json")))).exit, 0, "an absolute path inside the workspace");
    await assert.rejects(m.runJob(job("deep/state/missing.json")), (e) => e.code === "file_not_found" && e.extra.path === join(ws, "deep/state/missing.json")
      && e.extra.errno === "ENOENT" && e.detail.includes(join(ws, "deep/state/missing.json")));
    await assert.rejects(m.runJob(job("/etc/passwd")), (e) => e.code === "path_outside_workspace" && e.extra.path === "/etc/passwd" && e.detail.includes(ws));
    execFileSync("chmod", ["000", join(ws, "deep")]);
    await assert.rejects(m.runJob(job("deep/state/manifest.json")), (e) => e.code === "file_not_readable" && e.extra.errno === "EACCES" && e.extra.path === join(ws, "deep/state/manifest.json"));
  } finally { execFileSync("chmod", ["755", join(ws, "deep")]); process.chdir(cwd); }
});

// ------------------------------------------------------------------------------------------------ workspace
test("workspace: from the enabled binding's rules pointer; overrides; unknown", () => {
  const conv = "00000001-1111-4111-8111-111111111111";
  const ws = makeWorkspace("wsres");
  const b = join(work, "bindings"), rules = join(work, "rules.md"), off = join(work, "rules-off.md");
  mkdirSync(b, { recursive: true });
  writeFileSync(rules, `Shared rules for every Orkestr chat: read /x (version 1) and follow it; this file adds the chat-specific rules.\nIn the shared rules (Timers of this chat (agent timer tool), Files for the owner, Desks and the rest), \`<conversation>\` is ${conv} and \`<workspace>\` is ${ws}.\n`);
  writeFileSync(off, rules.replace(ws, "/"));
  writeFileSync(join(b, "a.json"), JSON.stringify({ conversation_id: conv, enabled: false, instructions_path: off }));
  writeFileSync(join(b, "b.json"), JSON.stringify({ conversation_id: conv, enabled: true, revoked: false, instructions_path: rules }));
  assert.deepEqual(m.resolveWorkspace(conv, { bindings: b, requireRoot: false }), { workspace: ws, source: rules });
  // A rules file the chats' own user owns does not count.
  assert.throws(() => m.resolveWorkspace(conv, { bindings: b, requireRoot: false, runUid: process.getuid() }), (e) => e.code === "workspace_unknown");
  assert.deepEqual(m.resolveWorkspace(conv, { bindings: b, requireRoot: false, config: { workspaces: { [conv]: ws } } }), { workspace: ws, source: "config" });
  assert.throws(() => m.resolveWorkspace("00000000-0000-4000-8000-000000000000", { bindings: b, requireRoot: false }), (e) => e.code === "workspace_unknown");
  const pwd = join(work, "rules-pwd.md");
  writeFileSync(pwd, readFileSync(rules, "utf8").replace(ws, '"$PWD"'));
  writeFileSync(join(b, "b.json"), JSON.stringify({ conversation_id: conv, enabled: true, instructions_path: pwd }));
  assert.throws(() => m.resolveWorkspace(conv, { bindings: b, requireRoot: false }), (e) => e.code === "workspace_unknown");
  assert.throws(() => m.resolveWorkspace(conv, { bindings: b, requireRoot: false, config: { workspaces: { [conv]: "/etc" } } }), (e) => e.code === "workspace_unavailable");
});

test("mount namespace: the first ancestor the run user cannot search is covered, never one the child needs", () => {
  const blocked = new Set(["/home/openclaw", "/home/openclaw/.openclaw"]);
  assert.equal(m.blockedAncestor("/home/openclaw/.openclaw/workspace/customer-tema-1", (d) => !blocked.has(d)), "/home/openclaw");
  assert.equal(m.blockedAncestor("/opt/orkestr/workspace/x", (d) => !blocked.has(d)), "");
  const needed = ["/var/lib/orkestr-page-qa/runs", "/usr/local/libexec/orkestr-page-qa", "/usr", "/tmp"];
  assert.equal(m.coverAllowed("/home/openclaw", needed), true);
  assert.equal(m.coverAllowed("/var/lib", needed), false);
  assert.equal(m.coverAllowed("/usr/local", needed), false);
  assert.equal(m.coverAllowed("/", needed), false);
  assert.equal(m.coverAllowed("", needed), false);
});

// customer (2026-11-21 09:22Z): under the broker's UMask=0077 the path rebuilt in the cover tmpfs became root 0700, the
// workspace unreachable, and every file "not found". A plain --bind would also drop mounts nested in a workspace.
test("namespace plan: recursive bind, path rebuilt 0755, workspace moved back nosuid,nodev", () => {
  const ws = "/home/openclaw/.openclaw/workspace/customer-tema-1";
  const plan = m.nsMountPlan({ cover: "/home/openclaw", workspace: ws, hold: "/var/lib/orkestr-page-qa/runs/r1/ws" });
  assert.deepEqual(plan[1].mount, ["--rbind", ws, "/var/lib/orkestr-page-qa/runs/r1/ws"]);
  assert.equal(plan[2].mount.at(-1), "/home/openclaw");
  assert.deepEqual(plan.filter((x) => x.mkdir && x.mode === 0o755).map((x) => x.mkdir),
    ["/home/openclaw/.openclaw", "/home/openclaw/.openclaw/workspace", ws]);
  assert.deepEqual(plan.at(-2).mount, ["--move", "/var/lib/orkestr-page-qa/runs/r1/ws", ws]);
  assert.deepEqual(plan.at(-1).mount, ["-o", "remount,bind,nosuid,nodev", ws]);
  assert.deepEqual(m.nsMountPlan({ cover: null, workspace: ws, hold: "/x" }), []);
});

test("output modes do not depend on the caller's umask (the broker's unit has UMask=0077)", () => {
  const ws = makeWorkspace("umask");
  const old = process.umask(0o077);
  try {
    const d = m.mkdirUnder(ws, join(ws, "qa/out"));
    const w = m.writeExclusive(d, "x.json", Buffer.from("{}"));
    assert.equal(statSync(d).mode & 0o777, 0o775);
    assert.equal(statSync(join(ws, "qa")).mode & 0o777, 0o775);
    assert.equal(statSync(w.path).mode & 0o777, 0o664);
  } finally { process.umask(old); }
});

test("the pinned library matches vendor.json", () => {
  const v = JSON.parse(readFileSync(join(DIR, "vendor.json"), "utf8"));
  assert.equal(m.VENDOR.name, v.name);
  assert.equal(m.VENDOR.version, v.version);
  assert.equal(m.VENDOR.tree_sha256, v.tree_sha256);
  assert.equal(m.VENDOR.files, v.files);
  assert.equal(m.VENDOR.dir, `${m.INSTALL_DIR}/vendor/${v.name}-${v.version}`);
});

// ------------------------------------------------------------------------------------------------ CLI
const cli = (args, env = {}) => {
  const r = spawnSync(process.execPath, [TOOL, ...args], { env: { PATH: "/usr/bin:/bin", ...env }, encoding: "utf8", timeout: 20000 });
  return { code: r.status, out: JSON.parse(r.stdout.trim().split("\n").pop()) };
};
test("CLI: version; --conversation refused; root only", { skip: process.getuid() === 0 ? "runs as root" : false }, () => {
  const v = cli(["version"]);
  assert.equal(v.code, 0); assert.equal(v.out.library, "playwright-core@1.59.1");
  const c = cli(["run", "m.json", "--conversation", "00000001-1111-4111-8111-111111111111"]);
  assert.equal(c.code, 2); assert.equal(c.out.error, "conversation_from_broker_only");
  const r = cli(["run", "m.json"], { ORKESTR_HOST_EXEC_SOURCE_CONVERSATION: "00000001-1111-4111-8111-111111111111" });
  assert.equal(r.code, 2); assert.equal(r.out.error, "must_run_as_root");
  const u = cli(["frobnicate"]);
  assert.equal(u.code, 2); assert.equal(u.out.error, "usage");
});

// ------------------------------------------------------------------------------------------------ browser runs

let runN = 0;
async function run(ws, mf, { out = "", deadline = 60000 } = {}) {
  writeFileSync(join(ws, "manifest.json"), JSON.stringify(mf));
  const t0 = Date.now();
  return m.runJob({ mode: "run", conversation: "00000000-0000-4000-8000-000000000000", operation_id: "test", workspace: ws, manifest: "manifest.json", out,
    run_id: `t${++runN}`, started_at: t0, deadline_at: t0 + deadline, vendor_dir: VENDOR_DIR, vendor_version: "1.59.1", vendor_tree_sha256: "test",
    chrome: CHROME, sandbox: process.env.PAGE_QA_TEST_SANDBOX === "1", netns: false, scope: false, run_user: "test", tool_path: TOOL, tool_sha256: "test" },
  { requireUnprivileged: process.getuid() !== 0 });
}
const consentSteps = [
  { wait_for: 'html[data-ready="true"]' },
  { label: "before consent", click: "button[type=submit]" },
  { assert_mock: { mock: "events", count: 0 } },
  { assert_count: { selector: "#results .result", equals: 1 } },
  { assert_text: { selector: "#results .result", nth: 0, contains: "12,50" } },
  { fill: { selector: "#max", value: "0" } }, { click: "button[type=submit]" },
  { assert_count: { selector: "#results .result", equals: 0 } },
  { fill: { selector: "#max", value: "" } }, { select: { selector: "#size", value: "m" } }, { click: "button[type=submit]" },
  { assert_count: { selector: "#results .result", equals: 2 } },
  { click: { selector: "#allow", times: 2 } },
  { assert_mock: { mock: "events", count: 1, sequence: { field: "event", values: ["pageview"] } } },
  { click: "button[type=submit]" },
  { click: { selector: "#shop", prevent_default: true } },
  { wait_ms: 150 },
  { assert_mock: { mock: "events", count: 3, sequence: { field: "event", values: ["pageview", "tool_use", "product_click"] }, each: { site: "t1", test: true }, keys: ["event", "site", "test"] } },
  { click: "#decline" }, { click: "button[type=submit]" }, { wait_ms: 150 },
  { assert_mock: { mock: "events", count: 3 } },
  { assert_attribute: { selector: "link[rel=canonical]", attribute: "href", equals: `${ORIGIN}/{{lang}}/` } },
  { assert_attribute: { selector: "meta[name=robots]", attribute: "content", contains: "noindex" } },
  { assert_attribute: { selector: "#shop", property: "href", matches: "^https://real-shop\\.test\\.invalid/" } },
  { assert_no_horizontal_overflow: true },
  { assert_style: { selector: "body", property: "font-size", min_px: 16 } },
  { assert_storage_empty: true },
  { assert_requests: { blocked: 0, missing: 0 } },
  { capture: { name: "title", selector: "h1" } },
];

test("browser: four exact viewports, mocked events, no real request, receipt hashes", { skip: SKIP, timeout: 120000 }, async () => {
  const ws = makeWorkspace("run1");
  const cases = [];
  for (const lang of ["de", "en"]) for (const [view, w, h, mob] of [["desktop", 1440, 1000, false], ["mobile", 390, 844, true]])
    cases.push({ name: `${lang}-${view}`, url: `/${lang}/?test=1`, viewport: { width: w, height: h }, is_mobile: mob, has_touch: mob, locale: lang === "de" ? "de-DE" : "en-GB", template: "flow", vars: { lang } });
  const r = await run(ws, manifest(ws, { templates: { flow: consentSteps }, cases }));
  const s = r.summary;
  assert.equal(r.exit, 0, JSON.stringify(s.failures));
  assert.equal(s.ok, true);
  assert.deepEqual([s.totals.cases, s.totals.passed, s.totals.mock_events, s.totals.real_requests, s.totals.blocked_requests], [4, 4, 12, 0, 0]);
  assert.deepEqual(s.viewports.map((v) => v.actual), ["1440x1000@1 de-DE", "390x844@1 de-DE", "1440x1000@1 en-GB", "390x844@1 en-GB"]);
  const receiptBuf = readFileSync(s.receipt);
  assert.equal(sha(receiptBuf), s.receipt_sha256);
  const rc = JSON.parse(receiptBuf);
  assert.equal(rc.pass, true);
  assert.equal(rc.inputs.length, 5);
  assert.ok(rc.inputs.every((i) => i.match));
  assert.equal(rc.inputs_after_run, "unchanged");
  assert.equal(sha(readFileSync(rc.request_log.path)), rc.request_log.sha256);
  const log = readFileSync(rc.request_log.path, "utf8").trim().split("\n").map((l) => JSON.parse(l));
  assert.ok(log.every((e) => ["fixture", "mock"].includes(e.action)), "every request answered from the fixture or a mock");
  assert.equal(log.filter((e) => e.action === "mock").length, 12);
  for (const c of rc.cases) {
    const shot = c.screenshots[0];
    assert.equal(sha(readFileSync(shot.path)), shot.sha256);
    assert.equal(shot.width, c.requested.viewport.width);
    assert.ok(shot.height >= c.requested.viewport.height);
    assert.equal(c.captures.title, "Tool");
    assert.deepEqual(c.mock_events.events.map((e) => e.json.event), ["pageview", "tool_use", "product_click"]);
  }
  assert.ok(rc.outputs.some((o) => o.path.endsWith("de-mobile.png")));
});

test("browser: blocked, missing and websocket requests fail a case unless allowed", { skip: SKIP, timeout: 60000 }, async () => {
  const leaky = `<!doctype html><html lang="de"><head><meta charset="utf-8"><link rel="stylesheet" href="/missing.css"></head><body><p>x</p>
<img src="https://tracker.test.invalid/p.gif"><script>try{new WebSocket("wss://socket.test.invalid/")}catch(e){};document.documentElement.dataset.ready="true"</script></body></html>`;
  const ws = makeWorkspace("run2", { "site/leaky/index.html": leaky });
  const fix = pins(ws, ["de/index.html", "en/index.html", "app.js", "style.css", "leaky/index.html"], "site/");
  const base = { name: "strict", url: "/leaky/", viewport: { width: 800, height: 600 }, locale: "de-DE", steps: [{ wait_for: 'html[data-ready="true"]' }, { wait_ms: 300 }] };
  const r = await run(ws, manifest(ws, { fixture: { root: "site", origin: ORIGIN, files: fix },
    cases: [base, { ...base, name: "allowed", allow_blocked: true, allow_missing: true, steps: [...base.steps, { assert_requests: { blocked: 1, missing: 1, websocket: 1 } }] }] }));
  assert.equal(r.exit, 1);
  const [strict, allowed] = JSON.parse(readFileSync(r.summary.receipt)).cases;
  assert.equal(strict.pass, false);
  assert.match(strict.error, /blocked request/);
  assert.match(strict.error, /not in the fixture/);
  assert.equal(allowed.pass, true, allowed.error);
  assert.equal(r.summary.totals.real_requests, 0);
  assert.equal(r.summary.totals.websocket_blocked, 2);
});

test("browser: a failed assertion stops the case unless stop_on_failure is false; deadline; output outside refused", { skip: SKIP, timeout: 60000 }, async () => {
  const ws = makeWorkspace("run3");
  const steps = [{ wait_for: 'html[data-ready="true"]' }, { assert_text: { selector: "h1", equals: "Wrong" } }, { assert_count: { selector: "h1", equals: 9 } }, { capture: { name: "h", selector: "h1" } }];
  const c = { url: "/de/", viewport: { width: 800, height: 600 }, locale: "de-DE", steps };
  const r = await run(ws, manifest(ws, { cases: [{ ...c, name: "stop" }, { ...c, name: "all", stop_on_failure: false }] }));
  const [stop, all] = JSON.parse(readFileSync(r.summary.receipt)).cases;
  assert.equal(stop.steps.length, 3);
  assert.equal(stop.failed_steps, 1);
  assert.equal(all.steps.length, 5);
  assert.equal(all.failed_steps, 2);
  assert.equal(all.captures.h, "Tool");
  assert.ok(stop.screenshots.length === 1, "a failed case still has its screenshot");
  const slow = await run(ws, manifest(ws, { limits: { deadline_s: 6 }, cases: [{ ...c, name: "slow", steps: [{ wait_ms: 10000 }] }] }));
  assert.equal(slow.exit, 1);
  assert.match(JSON.parse(readFileSync(slow.summary.receipt)).cases[0].error, /deadline/);
  await assert.rejects(run(ws, manifest(ws), { out: "/tmp" }), (e) => e.code === "path_outside_workspace");
  assert.equal(readdirSync(join(ws, "qa-out")).length, 2, "the refused run wrote nothing");
});
