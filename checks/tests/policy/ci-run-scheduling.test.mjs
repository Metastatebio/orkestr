// Which CI runs cancel each other and which jobs a draft pull request skips.
// The concurrency and job `if:` expressions are taken from the
// workflow files and evaluated with GitHub's expression rules, so the test
// proves the scheduling for every event type before a merge can.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { parse } from "yaml";

const load = (name) => parse(fs.readFileSync(new URL(`../../../.github/workflows/${name}`, import.meta.url), "utf8"));

// Subset of the GitHub Actions expression language used by these workflows:
// literals, property paths, ! == != && || and parentheses, format() and the
// job status functions. Comparison and truthiness follow GitHub's rules.
function tokenize(source) {
  const tokens = [];
  for (let i = 0; i < source.length;) {
    const rest = source.slice(i);
    const space = /^\s+/.exec(rest);
    if (space) { i += space[0].length; continue; }
    const string = /^'((?:[^']|'')*)'/.exec(rest);
    if (string) { tokens.push({ type: "value", value: string[1].replaceAll("''", "'") }); i += string[0].length; continue; }
    const number = /^\d+(?:\.\d+)?/.exec(rest);
    if (number) { tokens.push({ type: "value", value: Number(number[0]) }); i += number[0].length; continue; }
    const word = /^[A-Za-z_][A-Za-z0-9_-]*/.exec(rest);
    if (word) { tokens.push({ type: "word", value: word[0] }); i += word[0].length; continue; }
    const op = /^(==|!=|&&|\|\||!|\(|\)|,|\.)/.exec(rest);
    assert.ok(op, `unsupported expression syntax: ${rest}`);
    tokens.push({ type: "op", value: op[0] });
    i += op[0].length;
  }
  return tokens;
}

const truthy = (value) => !(value === false || value === null || value === undefined || value === "" || value === 0 || Number.isNaN(value));
function toNumber(value) {
  if (value === null || value === undefined) return 0;
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "number") return value;
  if (typeof value === "string") return value.trim() === "" ? 0 : Number(value);
  return NaN;
}
function equal(a, b) {
  if (typeof a === "string" && typeof b === "string") return a.toLowerCase() === b.toLowerCase();
  if (typeof a === typeof b && (typeof a !== "object" || a === null || b === null)) return a === b;
  return toNumber(a) === toNumber(b);
}

function evaluate(source, context) {
  const tokens = tokenize(source);
  let index = 0;
  const peek = (value) => tokens[index]?.type === "op" && tokens[index].value === value;
  const take = (value) => { assert.ok(peek(value), `expected ${value} in ${source}`); index += 1; };
  function primary() {
    const token = tokens[index++];
    assert.ok(token, `unexpected end of ${source}`);
    if (token.type === "value") return token.value;
    if (token.type === "op" && token.value === "(") { const value = or(); take(")"); return value; }
    assert.equal(token.type, "word", `unexpected ${token.value} in ${source}`);
    if (["true", "false", "null"].includes(token.value)) return JSON.parse(token.value);
    if (peek("(")) {
      take("(");
      const args = [];
      while (!peek(")")) { args.push(or()); if (peek(",")) take(","); }
      take(")");
      const fn = context.functions[token.value];
      assert.ok(fn, `unsupported function ${token.value}`);
      return fn(...args);
    }
    let value = context.values[token.value];
    while (peek(".")) {
      take(".");
      const key = tokens[index++].value;
      value = value === null || value === undefined ? null : value[key];
    }
    return value === undefined ? null : value;
  }
  function unary() { if (peek("!")) { take("!"); return !truthy(unary()); } return primary(); }
  function comparison() {
    let value = unary();
    while (peek("==") || peek("!=")) {
      const negate = tokens[index++].value === "!=";
      const result = equal(value, unary());
      value = negate ? !result : result;
    }
    return value;
  }
  function and() { let value = comparison(); while (peek("&&")) { take("&&"); const right = comparison(); value = truthy(value) ? right : value; } return value; }
  function or() { let value = and(); while (peek("||")) { take("||"); const right = and(); value = truthy(value) ? value : right; } return value; }
  const value = or();
  assert.equal(index, tokens.length, `unparsed input in ${source}`);
  return value;
}

const stringify = (value) => (value === null || value === undefined ? "" : String(value));
// A field such as `group: ${{ github.workflow }}-${{ ... }}` interpolates each
// expression; a field that is one whole expression keeps the value's type.
function field(text, context) {
  if (typeof text !== "string") return text;
  const parts = text.split(/\$\{\{([\s\S]*?)\}\}/);
  if (parts.length === 3 && parts[0] === "" && parts[2] === "") return evaluate(parts[1], context);
  return parts.map((part, i) => (i % 2 ? stringify(evaluate(part, context)) : part)).join("");
}

const format = (template, ...args) => String(template).replace(/\{(\d+)\}/g, (_, n) => stringify(args[Number(n)]));
const startsWith = (text, prefix) => stringify(text).toLowerCase().startsWith(stringify(prefix).toLowerCase());
const expressionContext = (github, extra = {}) => ({ values: { github: { ref_name: github.ref.replace(/^refs\/(heads|tags)\//, ""), ...github, event: { repository: { default_branch: "integration" }, ...github.event } }, ...extra.values }, functions: { format, startsWith, ...extra.functions } });

const events = {
  pr: (run, number = 12) => ({ event_name: "pull_request", ref: `refs/pull/${number}/merge`, run_id: run, event: { pull_request: { number, draft: false } } }),
  integration: (run) => ({ event_name: "push", ref: "refs/heads/integration", run_id: run, event: {} }),
  tag: (run) => ({ event_name: "push", ref: "refs/tags/v1.2.3", run_id: run, event: {} }),
  imageCache: (run) => ({ event_name: "push", ref: "refs/heads/ci/image-cache/warm", run_id: run, event: {} }),
  dispatch: (run) => ({ event_name: "workflow_dispatch", ref: "refs/heads/integration", run_id: run, event: {} }),
  schedule: (run) => ({ event_name: "schedule", ref: "refs/heads/main", run_id: run, event: {} }),
  mergeGroup: (run) => ({
    event_name: "merge_group",
    ref: "refs/heads/gh-readonly-queue/integration/pr-12",
    run_id: run,
    event: { merge_group: { base_ref: "refs/heads/integration" } },
  }),
};

function concurrency(workflow, github) {
  const context = expressionContext({ workflow: workflow.name, ...github });
  return { group: String(field(workflow.concurrency.group, context)).toLowerCase(), cancel: truthy(field(workflow.concurrency["cancel-in-progress"], context)) };
}

for (const name of ["ci.yml", "v2-rust.yml", "v2-browser.yml", "v2-image.yml"]) {
  test(`${name}: a newer PR or integration push cancels only its own older run`, () => {
    const workflow = load(name);
    const at = (event, run, ...args) => concurrency(workflow, events[event](run, ...args));
    for (const event of ["pr", "integration"]) {
      assert.equal(at(event, 101).group, at(event, 102).group, `${event} runs share one group`);
      assert.equal(at(event, 101).cancel, true, `${event} cancels the older run`);
    }
    assert.notEqual(at("pr", 101, 12).group, at("pr", 101, 13).group, "PRs never cancel each other");
    const isolated = ["tag", "imageCache", "dispatch", "schedule", "mergeGroup"];
    for (const event of isolated) {
      assert.notEqual(at(event, 101).group, at(event, 102).group, `${event} runs keep a unique group`);
      assert.equal(at(event, 101).cancel, false, `${event} never cancels`);
    }
    // The newest integration run can be replaced only by a newer integration push.
    const integration = at("integration", 101).group;
    for (const event of ["pr", ...isolated]) assert.notEqual(at(event, 101).group, integration, event);
  });

  test(`${name}: marking a draft ready starts a run`, () => {
    const types = load(name).on.pull_request.types;
    for (const type of ["opened", "synchronize", "reopened", "ready_for_review"]) assert.ok(types.includes(type), type);
  });
}

test("both names of the work branch start the checks, and only the default branch saves caches", () => {
  const workflows = path.resolve(import.meta.dirname, "../../../.github/workflows");
  for (const name of fs.readdirSync(workflows).filter((file) => file.endsWith(".yml"))) {
    const text = fs.readFileSync(path.join(workflows, name), "utf8");
    for (const list of text.match(/branches: \[integration[^\]]*\]/g) || []) assert.match(list, /^branches: \[integration, main[,\]]/, name);
    assert.doesNotMatch(text, /caches\?ref=refs\/heads\/integration|github\.ref == 'refs\/heads\/integration'/, name);
  }
  const saves = "github.ref_name == github.event.repository.default_branch";
  for (const branch of ["integration", "main"]) {
    const event = { repository: { default_branch: branch } };
    for (const pushed of ["integration", "main"])
      assert.equal(evaluate(saves, expressionContext({ event_name: "push", ref: `refs/heads/${pushed}`, run_id: 1, event })), pushed === branch);
  }
});

test("owner UI changes trigger browser PR checks and integration builds", () => {
  const filters = [
    ["v2-browser.yml", ["pull_request", "push"]],
    ["v2-rust.yml", ["push"]],
    ["v2-image.yml", ["push"]],
  ];
  for (const [name, triggers] of filters) {
    const workflow = load(name);
    for (const trigger of triggers) {
      assert.ok(workflow.on[trigger].paths.includes("apps/**"), `${name} / ${trigger}`);
    }
  }
});

test("v2-publish.yml never cancels a publish run", () => {
  const workflow = load("v2-publish.yml");
  assert.deepEqual(Object.keys(workflow.on), ["push"]);
  assert.equal(workflow.concurrency["cancel-in-progress"], false);
});

test("product CI routes only protected branch pushes and merge groups to AWS", () => {
  const repository = "Metastatebio/orkestr";
  const fork = "outside-contributor/orkestr";
  const allowedPR = { pull_request: { head: { repo: { full_name: repository } } } };
  const forkPR = { pull_request: { head: { repo: { full_name: fork } } } };
  const eventCases = [
    ["integration push", events.integration(1), true],
    ["prod push", { ...events.integration(1), ref: "refs/heads/prod" }, true],
    ["main push", { ...events.integration(1), ref: "refs/heads/main" }, true],
    ["tag push", events.tag(1), false],
    ["feature push", events.imageCache(1), false],
    ["merge queue", events.mergeGroup(1), true],
    ["unlisted merge queue", { ...events.mergeGroup(1), event: { merge_group: { base_ref: "refs/heads/feature" } } }, false],
    ["scheduled", events.schedule(1), false],
    ["manual dispatch", events.dispatch(1), false],
    ["same-repo PR", { ...events.pr(1), event: allowedPR }, false],
    ["fork PR", { ...events.pr(1), event: forkPR }, false],
    ["deleted head repo", events.pr(1), false],
    ["fork repository", { ...events.integration(1), repository: fork }, false],
    ["PR target", { ...events.pr(1), event_name: "pull_request_target", event: allowedPR }, false],
    ["workflow run", { ...events.integration(1), event_name: "workflow_run" }, false],
  ];
  const files = ["ci.yml", "hygiene.yml", "v2-rust.yml", "v2-image.yml", "v2-browser.yml"];
  for (const file of files) {
    for (const [id, job] of Object.entries(load(file).jobs)) {
      const arm64 = id === "linux-image-arm64";
      const hosted = arm64 ? "ubuntu-24.04-arm" : "ubuntu-24.04";
      const aws = run => [`orkestr-aws-run-${run}`, `orkestr-aws-run-${run}-${arm64 ? "arm64" : "x64"}`];
      // The queue question stays hosted: it must not take a runner the queue waits for.
      const eligible = id !== "queue";
      const runner = (github, vars) => field(job["runs-on"], expressionContext(
        { repository, ...github },
        {
          values: { vars: { ORKESTR_AWS_RUNNERS: "on", ...vars } },
          functions: { fromJSON: JSON.parse, contains: (values, value) => values.some(item => equal(item, value)) },
        },
      ));
      for (const [name, github, trusted] of eventCases) {
        assert.deepEqual(runner(github), trusted && eligible ? aws(github.run_id) : hosted, `${file} / ${id} / ${name}`);
        assert.equal(runner(github, { ORKESTR_AWS_RUNNERS: "off" }), hosted, `${file} / ${id} / kill switch`);
        assert.equal(runner(github, { ORKESTR_AWS_RUNNERS: "" }), hosted, `${file} / ${id} / no switch`);
      }
      assert.deepEqual(runner(events.mergeGroup(2)), eligible ? aws(2) : hosted, `${file} / ${id} / new run`);
    }
  }
});

// Which jobs start, modelling GitHub's job rules: an `if:` without a status
// function also needs every `needs` job to have succeeded; always() does not.
// Every job that runs is taken to succeed.
function runningJobs(workflow, github, outputs = {}) {
  const ran = new Map();
  const pending = new Map(Object.entries(workflow.jobs));
  while (pending.size) {
    const before = pending.size;
    for (const [id, job] of pending) {
      const needs = [].concat(job.needs || []);
      if (!needs.every((need) => ran.has(need))) continue;
      const success = () => needs.every((need) => ran.get(need));
      const condition = job.if ?? "${{ success() }}";
      const explicit = /\b(?:always|success|failure|cancelled)\s*\(/.test(condition);
      const context = expressionContext(github, {
        values: { needs: Object.fromEntries(needs.map((need) => [need, { result: ran.get(need) ? "success" : "skipped", outputs: ran.get(need) ? outputs[need] || {} : {} }])) },
        functions: { success, always: () => true, cancelled: () => false, failure: () => false },
      });
      ran.set(id, truthy(field(condition, context)) && (explicit || success()));
      pending.delete(id);
    }
    assert.ok(pending.size < before, "job dependency cycle");
  }
  return [...ran].filter(([, started]) => started).map(([id]) => id).sort();
}

const pr = (draft) => ({ ...events.pr(7), event: { pull_request: { number: 12, draft } } });
const ciChecks = ["dependency-policy", "secret-policy", "secret-scan", "syntax", "tests"];
test("general CI runs the same policy checks on every event", () => {
  const workflow = load("ci.yml");
  for (const event of [pr(true), pr(false), events.schedule(7), events.mergeGroup(7), events.dispatch(7)]) {
    assert.deepEqual(runningJobs(workflow, event), ciChecks);
  }
  assert.deepEqual(runningJobs(workflow, events.integration(7)), ["dependency-policy", "queue", "secret-policy", "secret-scan", "syntax", "tests"]);
  assert.deepEqual(runningJobs(workflow, events.integration(7), { queue: { "queue-tested": "true" } }), ["queue"]);
});

// Pull requests build the amd64 image only; the arm64 image is built on every
// other event, so each integration push still produces both (ORK-791).
const prSkips = { "v2-image.yml": ["linux-image-arm64", "queue"], "v2-browser.yml": ["queue"] };
// The short job that decides whether the parts are needed runs on pull requests and pushes only.
const decides = { "v2-rust.yml": ["changes"], "v2-image.yml": ["queue"], "v2-browser.yml": ["queue"] };
const code = { changes: { "documents-only": "false" } };
const documents = { changes: { "documents-only": "true" } };
const queueTested = { changes: { "queue-tested": "true" } };
for (const [name, cheap] of [["v2-rust.yml", ["cargo-advisories", "cargo-policy"]], ["v2-browser.yml", []], ["v2-image.yml", []]]) {
  test(`${name}: draft PRs skip every Rust, browser and image job`, () => {
    const workflow = load(name);
    const all = Object.keys(workflow.jobs).sort();
    assert.deepEqual(runningJobs(workflow, pr(true)), cheap);
    assert.deepEqual(runningJobs(workflow, pr(false), code), all.filter((job) => !(prSkips[name] || []).includes(job)));
    for (const event of ["integration", "imageCache", "dispatch", "mergeGroup"])
      assert.deepEqual(runningJobs(workflow, events[event](7)), all.filter((job) => ["integration", "imageCache"].includes(event) || !(decides[name] || []).includes(job)), event);
  });
}

test("v2-image.yml: pull requests build amd64 only, integration pushes both architectures", () => {
  const workflow = load("v2-image.yml");
  assert.equal(workflow.on.pull_request.paths, undefined);
  assert.deepEqual(runningJobs(workflow, pr(false)), ["image", "linux-image-amd64"]);
  assert.deepEqual(runningJobs(workflow, events.integration(7)), ["image", "linux-image-amd64", "linux-image-arm64", "queue"]);
});

const rust = load("v2-rust.yml");
const rustParts = ["lint", "service", "http", "unit"];
const step = (job, name) => rust.jobs[job].steps.find((item) => item.name === name).run;
const bash = (script, env, cwd) => spawnSync("bash", ["-e", "-c", script], { cwd, env: { PATH: process.env.PATH, ...env }, encoding: "utf8" });

test("rust-v2 reports on every pull request and builds nothing for documents", () => {
  assert.equal(rust.on.pull_request.paths, undefined);
  assert.deepEqual(runningJobs(rust, pr(false), documents), ["cargo-advisories", "cargo-policy", "changes", "rust-v2"]);
  // No answer from the first job starts no part; rust-v2 then fails (below).
  assert.deepEqual(runningJobs(rust, pr(false)), ["cargo-advisories", "cargo-policy", "changes", "rust-v2"]);
  // GitHub counts a skipped required check as passed, so a cancelled run must reach rust-v2.
  assert.doesNotMatch(rust.jobs["rust-v2"].if, /cancelled/);
  assert.deepEqual(rust.jobs["rust-v2"].needs, ["changes", ...rustParts]);
  assert.equal(rust.jobs["rust-v2"].steps[0].name, "Require every part of the suite");
});

test("a push skips the Rust parts only when the merge queue has tested the commit", () => {
  const short = ["cargo-advisories", "cargo-policy", "changes", "rust-v2"];
  assert.deepEqual(runningJobs(rust, events.integration(7), queueTested), short);
  for (const answer of [{}, { changes: { "queue-tested": "false" } }])
    assert.deepEqual(runningJobs(rust, events.integration(7), answer), Object.keys(rust.jobs).sort());
});

test("rust-v2 fails unless every part passed, only documents changed or the queue tested the push", () => {
  const script = step("rust-v2", "Require every part of the suite");
  const passes = (EVENT, CHANGES, DOCUMENTS_ONLY, results, QUEUE_TESTED = "") =>
    bash(script, { EVENT, CHANGES, DOCUMENTS_ONLY, QUEUE_TESTED, RESULTS: results.join(" ") }).status === 0;
  const all = (result) => rustParts.map(() => result);
  assert.ok(passes("pull_request", "success", "false", all("success")));
  assert.ok(passes("pull_request", "success", "true", all("skipped")));
  for (const event of ["merge_group", "push", "workflow_dispatch"]) {
    assert.ok(passes(event, "skipped", "", all("success")), event);
    assert.ok(!passes(event, "skipped", "", all("skipped")), event);
    assert.ok(!passes(event, "skipped", "true", all("skipped")), event);
  }
  for (const result of ["failure", "cancelled", "skipped", ""]) {
    assert.ok(!passes("pull_request", result, "", all("skipped")), `changes ${result}`);
    assert.ok(!passes("pull_request", result, "false", all("success")), `changes ${result}`);
    for (const index of rustParts.keys()) {
      const results = all("success").with(index, result);
      assert.ok(!passes("pull_request", "success", "false", results), `${rustParts[index]} ${result}`);
      assert.ok(!passes("merge_group", "skipped", "", results), `${rustParts[index]} ${result}`);
    }
  }
  assert.ok(passes("push", "success", "", all("skipped"), "true"));
  assert.ok(!passes("push", "success", "", all("skipped"), "false"));
  assert.ok(!passes("push", "failure", "", all("skipped"), "true"));
  assert.ok(!passes("push", "success", "", all("skipped").with(1, "failure"), "true"));
  for (const event of ["pull_request", "merge_group", "workflow_dispatch"]) assert.ok(!passes(event, "success", "", all("skipped"), "true"), event);
  assert.ok(!passes("pull_request", "success", "", all("skipped")));
  assert.ok(!passes("pull_request", "success", "false", all("skipped")));
});

test("only documents skip the Rust parts", () => {
  const script = step("changes", "Decide whether only documents changed");
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "documents-only-"));
  const git = (...args) => {
    const result = spawnSync("git", ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false", ...args], { cwd: root, encoding: "utf8" });
    assert.equal(result.status, 0, result.stderr);
    return result.stdout.trim();
  };
  const write = (file) => {
    fs.mkdirSync(path.dirname(path.join(root, file)), { recursive: true });
    fs.writeFileSync(path.join(root, file), `${file} ${Math.random()}\n`);
  };
  try {
    git("init", "-q");
    for (const file of ["docs/old.md", "crates/a/src/lib.rs"]) write(file);
    git("add", "-A");
    git("commit", "-qm", "base");
    const base = git("rev-parse", "HEAD");
    const answer = (change) => {
      git("checkout", "-q", "--detach", base);
      change();
      git("add", "-A");
      git("commit", "-qm", "change", "--allow-empty");
      const output = path.join(root, ".git", "output");
      fs.writeFileSync(output, "");
      const result = bash(script, { BASE: base, HEAD: git("rev-parse", "HEAD"), GITHUB_OUTPUT: output }, root);
      assert.equal(result.status, 0, result.stderr);
      return fs.readFileSync(output, "utf8");
    };
    const yes = "documents-only=true\n";
    const no = "documents-only=false\n";
    assert.equal(answer(() => { write("docs/a/b.md"); write("README.md"); }), yes);
    assert.equal(answer(() => fs.rmSync(path.join(root, "docs/old.md"))), yes);
    for (const file of ["crates/a/README.md", "Cargo.lock", "scripts/x.sh", ".github/workflows/x.yml", "docsx/a.md",
      "a b/docs/c.md", "docs/\u00fc.md"]) {
      assert.equal(answer(() => { write("docs/a.md"); write(file); }), no, file);
    }
    assert.equal(answer(() => fs.renameSync(path.join(root, "crates/a/src/lib.rs"), path.join(root, "docs/lib.rs"))), no, "code moved into docs");
    assert.equal(answer(() => {}), no, "no change");
    assert.notEqual(bash(script, { BASE: "0".repeat(40), HEAD: base, GITHUB_OUTPUT: path.join(root, ".git", "output") }, root).status, 0, "unknown base");
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("the queue has tested a push only with a green run of the same commit and current caches", () => {
  const script = step("changes", "Decide whether the merge queue has tested this commit");
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "queue-tested-"));
  const sha = "a".repeat(40);
  const run = { path: ".github/workflows/v2-rust.yml", event: "merge_group", head_sha: sha, conclusion: "success" };
  const cache = (job, created_at = "2026-12-26T12:00:00.123456Z") => ({ key: `v0-rust-${job}-Linux-x64-1-2`, created_at });
  const caches = ["lint", "service", "http", "rust-v2"].map((job) => cache(job));
  try {
    const bin = path.join(root, "bin");
    fs.mkdirSync(bin);
    // Dependencies last changed at 2026-12-26T11:00:00Z.
    fs.writeFileSync(path.join(bin, "git"), `#!/bin/sh\necho ${Date.parse("2026-12-26T11:00:00Z") / 1000}\n`, { mode: 0o755 });
    fs.writeFileSync(path.join(bin, "curl"), `#!/bin/sh\nfor url; do :; done\ncase "$url" in */runs*) cat "${root}/runs" ;; */caches*) cat "${root}/caches" ;; esac\n`, { mode: 0o755 });
    const answer = (runs, actions_caches) => {
      fs.writeFileSync(path.join(root, "runs"), JSON.stringify({ workflow_runs: runs }));
      fs.writeFileSync(path.join(root, "caches"), JSON.stringify({ actions_caches }));
      fs.writeFileSync(path.join(root, "output"), "");
      const result = bash(script, { PATH: `${bin}:${process.env.PATH}`, GH_TOKEN: "t", GITHUB_API_URL: "https://api.invalid", GITHUB_REPOSITORY: "o/r", GITHUB_SHA: sha, GITHUB_OUTPUT: path.join(root, "output") }, root);
      assert.equal(result.status, 0, result.stderr);
      return fs.readFileSync(path.join(root, "output"), "utf8");
    };
    const yes = "queue-tested=true\n";
    const no = "queue-tested=false\n";
    assert.equal(answer([run], caches), yes);
    assert.equal(answer([], caches), no);
    for (const change of [{ path: ".github/workflows/ci.yml" }, { event: "pull_request" }, { head_sha: "b".repeat(40) }, { conclusion: "failure" }, { conclusion: null }])
      assert.equal(answer([{ ...run, ...change }], caches), no, JSON.stringify(change));
    for (const index of caches.keys()) {
      assert.equal(answer([run], caches.toSpliced(index, 1)), no, "cache missing");
      assert.equal(answer([run], caches.with(index, cache(["lint", "service", "http", "rust-v2"][index], "2026-12-26T10:59:59Z"))), no, "cache older than the dependencies");
    }
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("a push skips the image and browser builds only when the merge queue built the commit", () => {
  const built = { queue: { "queue-tested": "true" } };
  assert.deepEqual(runningJobs(load("v2-image.yml"), events.integration(7), built), ["image", "queue"]);
  assert.deepEqual(runningJobs(load("v2-browser.yml"), events.integration(7), built), ["queue"]);
});

test("the image gate accepts skipped builds only for a queue-built push", () => {
  const script = load("v2-image.yml").jobs.image.steps[0].run;
  const passes = (EVENT, AMD64, ARM64, QUEUE_TESTED = "") => bash(script, { EVENT, AMD64, ARM64, QUEUE_TESTED }).status === 0;
  assert.ok(passes("push", "skipped", "skipped", "true"));
  assert.ok(passes("push", "success", "success", "false"));
  for (const [event, queue] of [["push", ""], ["push", "false"], ["merge_group", "true"], ["pull_request", "true"], ["workflow_dispatch", "true"]])
    assert.ok(!passes(event, "skipped", "skipped", queue), `${event} ${queue}`);
  assert.ok(!passes("push", "failure", "skipped", "true"));
});

for (const [name, keys] of [["v2-image.yml", 2], ["v2-browser.yml", 1], ["ci.yml", 0]]) {
  test(`${name}: the queue has built a push only with a green run, current caches and a first attempt`, () => {
    const script = load(name).jobs.queue.steps.find((item) => item.id === "queue").run;
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "queue-built-"));
    const sha = "a".repeat(40);
    const run = { path: `.github/workflows/${name}`, event: "merge_group", head_sha: sha, conclusion: "success" };
    try {
      const bin = path.join(root, "bin");
      fs.mkdirSync(bin);
      fs.writeFileSync(path.join(bin, "git"), `#!/bin/sh\necho ${Date.parse("2026-12-26T11:00:00Z") / 1000}\n`, { mode: 0o755 });
      fs.writeFileSync(path.join(bin, "curl"), `#!/bin/sh\nfor url; do :; done\ncase "$url" in */runs*) cat "${root}/runs" ;; */caches*) cat "${root}/caches" ;; esac\n`, { mode: 0o755 });
      const answer = (runs, total, created_at = "2026-12-26T12:00:00.5Z", attempt = "1", everything = "") => {
        fs.writeFileSync(path.join(root, "runs"), JSON.stringify({ workflow_runs: runs }));
        fs.writeFileSync(path.join(root, "caches"), JSON.stringify({ total_count: total, actions_caches: total ? [{ created_at }] : [] }));
        fs.writeFileSync(path.join(root, "output"), "");
        const result = bash(script, { PATH: `${bin}:${process.env.PATH}`, GH_TOKEN: "t", INPUTS: "h", GITHUB_RUN_ATTEMPT: attempt, RUN_EVERYTHING: everything, GITHUB_API_URL: "https://api.invalid", GITHUB_REPOSITORY: "o/r", GITHUB_SHA: sha, GITHUB_OUTPUT: path.join(root, "output") }, root);
        assert.equal(result.status, 0, result.stderr);
        return fs.readFileSync(path.join(root, "output"), "utf8");
      };
      const no = "queue-tested=false\n";
      assert.equal(answer([run], 1), "queue-tested=true\n");
      assert.equal(answer([], 1), no);
      for (const change of [{ path: ".github/workflows/hygiene.yml" }, { event: "pull_request" }, { head_sha: "b".repeat(40) }, { conclusion: "failure" }])
        assert.equal(answer([{ ...run, ...change }], 1), no, JSON.stringify(change));
      if (keys > 0) assert.equal(answer([run], 0), no, "cache missing");
      assert.equal(answer([run], 1, undefined, "2"), no, "a re-run builds");
      assert.equal(answer([run], 1, undefined, "1", "on"), no, "the repository switch builds");
      if (keys === 1) assert.equal(answer([run], 1, "2026-12-26T10:00:00Z"), no, "cache older than the dependencies");
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });
}
