# browser.surf

## Purpose

Run one bounded read-only browser task and return its outcome and evidence.
This proposed package can be exercised offline with its test backend.

## Entry points

- `bin/run` reads the [run request](schemas/run.json) from stdin under the
  capability runner ABI. The task targets one HTTPS public page or one opaque
  disposable fixture ID. Defaults are 12 steps and 15 seconds. The caller can
  request up to 30 steps and 30 seconds, subject to the earlier broker deadline.
  The broker limits the canonical request to 8,192 bytes.
- `bin/health` is the lifecycle probe. It checks the backend protocol with a
  two-second deadline.
- `bin/browser_surf.py` defines the typed request, outcome, evidence and
  artifact reference. Successful runner transport returns a structured outcome
  even when the browser task stops or fails.

## Depends on / used by

Uses the Core capability registry, the broker's runner ABI v1, Linux process
supervision and the Python 3.12 standard library. The isolated package needs
the Python 3.12 interpreter at `/usr/bin/python3.12` and its runtime files in
the verified runner snapshot. There are zero third-party dependencies.

The backend protocol is pinned to version 1. The executor launches only the
fixed package-relative `bin/surf-backend` from the verified payload. The test
stub is under `tests/` and is installed at that path only in a disposable test
copy. Health reports `backend_unavailable` until a reviewed backend is added.
Upstream selection and runtime packaging are needed before activation.

The backend reads one JSON object. Both operations receive `protocol`,
`operation` and the remaining `timeout_ms`. A run also receives `task`,
`target_kind`, `target`, `max_steps` and `mode: "read_only"`. The backend
process starts with its own temporary directory and a minimal environment.
Health must return `{"protocol":1,"ready":true}` without browser or network
access. A run returns `protocol`, `outcome` and `steps`, plus `answer` for
`answer_delivered`, `questions` for `questions`, and optional `evidence`.
Each evidence entry contains `kind: "observed_text"`, the exact target and
the observed text. The backend must source evidence from its observation layer.
It must enforce the step budget before executing each step and return one JSON
object of at most 64 KiB.

## Invariants

- The manifest keeps its chat list empty. An isolated deployment must use a
  reviewed grant overlay to make only dedicated test conversations eligible
  and issue each of them an explicit Core grant. The gateway supplies the
  conversation, invocation ID and absolute deadline.
- The runner also requires an exact target match in a broker-pinned
  `/areas/surf-scope/test-threads.json` read-only file. Its `test_threads`
  object maps Core conversation UUIDs to `fixture` and `public_page` arrays.
  Host values belong outside Product. Grants and scope entries are both
  required. Public targets are literal HTTPS URLs with a DNS hostname and
  optional path. Fixture targets are opaque lowercase IDs.
- The package grants filesystem access only to the scope file and the dedicated
  artifact area. A live backend would need separate review of browser action
  restrictions, redirects and network enforcement before it could access public
  pages. Use a disposable fixture environment for stub tests.
- `answer_delivered`, `questions`, `max_steps`, `stuck` and `error` are
  backend outcomes. The adapter can also return `denied`, `timed_out` and
  `cancelled`. It returns `verified_completion` only when an answered run
  has a validated observation whose text exactly matches the optional
  `expected_text` criterion. The adapter keeps the criterion out of the
  backend request. This verifies that criterion against the observation.
  Benchmark scoring can use its own independent oracle for task correctness.
- The adapter enforces the earlier deadline and checks for cancellation while
  exchanging data with the backend. The broker owns cancellation and hard
  cgroup cleanup and may settle the invocation before an adapter result arrives.
- Runner stdout is one JSON object of at most 6,000 bytes. Oversized results
  are stored atomically under the broker-authorized `surf-artifacts` area,
  namespaced by attested conversation and invocation. The result retains
  its outcome, verification and counts and returns the area-relative path,
  byte length and SHA-256. Use the thread's authorized artifact access for
  retrieval. An unavailable artifact area yields `artifact_unavailable`.
  Backend stderr and raw transport data are discarded.

## How to test

From the repository root, run the manifest validator and the offline stub suite.

```sh
cargo run --locked -p orkestr-v2-contracts --example capability_contract -- capabilities/desk/browser-desk/browser.surf/orkestr.yaml
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B -m unittest discover -s capabilities/desk/browser-desk/browser.surf/tests
```
