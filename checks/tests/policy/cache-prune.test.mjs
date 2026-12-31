import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { parse } from "yaml";

const workflow = parse(fs.readFileSync(new URL("../../../.github/workflows/cache-prune.yml", import.meta.url), "utf8"));
const script = workflow.jobs.prune.steps[0].run;
const gb = 1024 ** 3;
const ago = (hours) => new Date(Date.now() - hours * 3600000).toISOString();
const cache = (id, key, createdHours, usedHours, ref = "refs/heads/integration", sizeInBytes = gb) =>
  ({ id, key, ref, sizeInBytes, createdAt: ago(createdHours), lastAccessedAt: ago(usedHours) });

// The ids the step would delete, in its order, with a live run on integration.
function plan(caches, budget) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "cache-prune-"));
  try {
    fs.mkdirSync(path.join(root, "bin"));
    fs.writeFileSync(path.join(root, "caches"), JSON.stringify(caches));
    fs.writeFileSync(path.join(root, "runs"), JSON.stringify({ workflow_runs: [{ event: "push", head_branch: "integration", head_sha: "a".repeat(40) }] }));
    fs.writeFileSync(path.join(root, "bin", "gh"), `#!/bin/sh\ncase "$1" in cache) cat "${root}/caches" ;; api) cat "${root}/runs" ;; esac\n`, { mode: 0o755 });
    const result = spawnSync("bash", ["-c", script], {
      env: { PATH: `${root}/bin:${process.env.PATH}`, GH_REPO: "o/r", DRY_RUN: "true", BUDGET_BYTES: String(budget) }, encoding: "utf8",
    });
    assert.equal(result.status, 0, result.stderr);
    return [...result.stdout.matchAll(/^would-delete id=(\d+)/gm)].map((match) => Number(match[1]));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

const rust = "v0-rust-http-Linux-x64-7838e8bc";

test("a live branch gives up replaced Rust caches and caches unused for a day", () => {
  const caches = [
    cache(1, `${rust}-11111111`, 90, 2),
    cache(2, `${rust}-22222222`, 50, 1),
    cache(3, `${rust}-33333333`, 2, 1),
    cache(4, "buildkit-blob-1-sha256:old", 90, 30),
    cache(5, "buildkit-blob-1-sha256:used", 90, 1),
  ];
  // Replaced generations first, then the stale cache; the newest and the used one stay.
  assert.deepEqual(plan(caches, 0), [1, 2, 4]);
  assert.deepEqual(plan(caches, 4 * gb), [1]);
  assert.deepEqual(plan(caches, 5 * gb), []);
});

test("another job's or another ref's newer cache replaces nothing", () => {
  const caches = [
    cache(1, `${rust}-11111111`, 90, 2),
    cache(2, "v0-rust-lint-Linux-x64-d726f369-22222222", 2, 1),
    cache(3, `${rust}-22222222`, 2, 1, "refs/pull/7/merge"),
  ];
  // Only the PR ref has no live run, so only its cache can go.
  assert.deepEqual(plan(caches, 0), [3]);
});
