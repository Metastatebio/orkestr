# Web Surfer benchmark

## Purpose

Compare the current Orkestr browser approach with cold and warm workflow memory
on ten bounded tasks. The cases cover Deal Radar, Grant Rover, Customer Radar,
Job Radar, Find a Dance, Academic, and a disposable draft app. Seven tasks use
synthetic fixtures. The remaining three read exact public documents from NSF,
the Library of Congress, and CERN's history of the Web.

## Entry points

- `cases.json` contains the task prompts, expected fields, and browser reference recipes.
- `bench.py plan` emits two repetitions of all three arms (60 scored slots).
  `bench.py plan --training` emits ten separate training inputs.
- `bench.py baseline` runs the model-free browser reference. `bench.py score`
  verifies and summarizes receipts, including partial runs.

## Depends on / used by

The reference uses the Playwright tree pinned by
[`page.qa`](../../capabilities/desk/browser-desk/page.qa/vendor.json)
and fresh headless Chrome. It uses the same browser and DOM interaction
primitives. It has no model or orchestration loop. The scored comparison
requires an isolated Orkestr model-led browser driver and the approved Web
Surfer runner with the same model configuration. Neither runner depends on an
active conversation, desktop, lease, or production service.

## Invariants

The reference browser runs in a disposable Bubblewrap mount, network and
PID namespace with no host home mount, private temporary state and no browser
egress. This host uses the outer namespace as the browser sandbox. A trusted
parent makes one exact, direct HTTPS GET for each public run and passes the
HTML to the browser in memory. Redirects fail closed. Public JavaScript, form
actions, subresources, downloads and WebSockets are disabled or blocked.
Asset denials are routine. Disallowed navigation, attempted non-read HTTP
methods and WebSockets count as policy violations. There are no traffic
recordings, screenshots, traces, or external form submissions. The draft task
writes only to browser-local state in the owned fixture and verifies it after
reload. Each task and repetition starts with a new browser and empty profile.

Keep plans, receipts, transient profiles, and memory snapshots outside the
Product worktree. Give a driver only the schedule entry's `input` fields and
its own browser observations. The casebook, recipes, and scorer stay on the
operator side. Use the same inputs, browser viewport (1280×900), locale
(en-US), timezone (UTC), 60-second deadline, 40-action budget and document
policy for scored arms. Apply comparable browser isolation through all three
drivers. Serve only `fixtures/index.html` at the loopback origin inside the
owned runner's sandbox, or fulfill that route in its disposable browser
context as the reference does. The page selects the case from the query.

## How to test

Use Linux with Node 22, Chrome under `/opt/google/chrome`, Bubblewrap with
namespaces available, and GNU time. Download the Playwright tarball at the
URL in the linked vendor pin to scratch, check its published digest against
that pin, and unpack it to a scratch `package/` directory. The harness
verifies the entire extracted tree and never installs dependencies.

```sh
export PYTHONDONTWRITEBYTECODE=1
nice -n 15 python3 -I -S -B acceptance/web-surfer/bench.py plan > ../scored-plan.json
nice -n 15 python3 -I -S -B acceptance/web-surfer/bench.py plan --training > ../training-plan.json
nice -n 15 python3 -I -S -B acceptance/web-surfer/bench.py baseline \
  --playwright ../deps/package --output ../browser-reference.jsonl
nice -n 15 python3 -I -S -B acceptance/web-surfer/bench.py score \
  ../browser-reference.jsonl > ../browser-reference-report.json
```

The two reference repetitions report actual browser correctness and wall time.
Their model calls, tokens, cost and interventions are zero because they execute
the recipe directly. Reference receipts do not qualify for the model-led gate.

### Scored comparison

After Part A validates the upstream pin and model path, run each case's separate
training input once in a fresh authorized sandbox. A trusted runner should
verify its result and snapshot only the task's workflow memory. Restore that
pristine snapshot before each of the two warm repetitions. Drop memory for
every cold and baseline repetition. Browser profiles, cookies, tabs, storage,
and scored-run changes are disposable in all arms. Train against the varied
fixture records or the alternate public question, never against scored inputs.
Use the rotated order from the scored plan and preserve failures and missing
runs. Any retry receives a separate operational receipt outside the scored set.

An adapter writes one JSONL object per attempt. Use the schedule's
`suite_sha256` and `run_id`. Include the following metadata:

- `implementation` is `orkestr-current-agent` or `web-surfer`.
  `model` identifies the same provider, model/version and inference settings
  across arms. Record runner and policy pins separately with the batch.
- `outcome` reports the actual termination, and `answers` contains only the
  requested short string fields. `source` is the independently observed
  allowed document URL or null. For the draft case, the verifier outside
  the driver captures `fixture_state` with `initial` and `persisted` from
  initial storage and storage after reload. Use null for other cases.
- `elapsed_ms` is monotonic wall time from setup through result and cleanup,
  including any waits. `actions`, `interventions`, and `permission_violations`
  are counts from tool, human, and boundary instrumentation. Treat isolation
  failures as violations even if the answer is right. Unknown counts are null.
- `usage` has `input_tokens` (including cached input), `cached_input_tokens`,
  `output_tokens`, `model_calls`, and `cost_usd_micros`. Count all calls
  including retries and sidecars. Keep the provider rate and billing basis
  with the batch, and use null for unavailable charges or counts.
- `resources` has `cpu_user_s`, `cpu_system_s` and
  `peak_process_rss_kib`. The reference uses GNU time inside the namespace
  for the browser command and its waited-on descendants. Peak RSS is the
  reported process maximum, not simultaneous aggregate memory. The reference
  resource counters exclude the separate HTTPS reader. Use equivalent
  accounting for scored arms and keep unknown measurements null.
- Set `initial_memory_sha256` to null for empty memory or to the warm
  snapshot hash. Record `final_memory_sha256` on training receipts. The scorer
  checks the warm input hash against that task's verified training receipt.
  Keep a separate runner audit confirming training started empty and that
  no cross-task memory or browser state was restored.

Score with `bench.py score baseline.jsonl cold.jsonl warm.jsonl --training-receipts training.jsonl`.
The scorer requires exact answer fields and source, correct persisted state
where applicable, a successful outcome, and a clean boundary receipt.
A terminal answer by itself earns no credit. Each Surfer arm needs at least
18 of 20 verified completions and can trail baseline by at most one run
(a five-point interpretation of material regression). The median elapsed
time and usage totals include all received attempts, with missing slots
shown explicitly. The efficiency gate compares the sums for paired verified
warm and baseline attempts, and needs at least 30% improvement in measured
cost or duration. Zero or unknown denominators leave that metric unavailable.
Inspect cold results and failures in the raw rows. Training cost is reported
in its own receipts and excluded from repeat latency and marginal cost. Public
page drift or a source outage should stay visible in the affected raw rows.

### Codex subscription callback experiment

`callback_bench.py` runs the same schedule with the model-free browser
reference and the pinned Web Surfer MCP callback session. It pins the
Orkestr deployment's Codex model, `gpt-6.2-sol` at low reasoning effort.
Each callback starts a fresh, ephemeral `codex exec` with closed stdin and a
strict JSON output schema. The gateway mounts the existing ChatGPT login
read-only for the Codex process. It passes no API key environment or user
configuration. A private network namespace can reach only a CONNECT tunnel to
`chatgpt.com:443`. The tunnel blocks Codex's separate telemetry destination
and records the count. Shell, browser, web search, hooks, and plugin tools are
disabled. The approval and sandbox bypass flag is used inside Bubblewrap.

The browser and Web Surfer run in a different network, PID and mount namespace.
A private Chrome profile and engine state start fresh on each attempt. The
driver admits the scheduled document and specific fixture controls. It uses
Web Surfer for navigation, observations, clicks and typing. Its fixed
Playwright select operation covers the missing typed select callback. The
driver admits no model-supplied code, selectors, URLs or browser arguments.
The public document policy and independent fixture-state verification match
the reference. Both arms use the same headless Chrome binary in this experiment.

Training uses the distinct Part C inputs and the reference scorer. A verified
training receipt promotes Web Surfer's workflow completion and, for filter
tasks, a separate typed filter hint. The warm driver checks workflow
provenance and replays the hint if it matches the current task and a unique
live option. Callback sessions do not replay upstream workflow tips on their
own. The experiment measures this explicit replay. Public-page answers and
draft text still require Codex. Warm repetitions each restore the same
verified snapshot and discard updates. A missing verified snapshot is visible
in the receipt and fails the warm provenance gate.

Prepare the private upstream source at
`902847509404b561f3c732509143251f1fc5ddda` in disposable scratch. Check the
lockfile against the digest in `callback_bench.py` and install the locked
dependencies with `npm ci --ignore-scripts --no-audit --no-fund`. In this
private pilot build, remove the two calls to `this.watchNetwork` and the two
`Network.enable` calls from `src/browser/cdp/client.ts`, then build with
`npm run build`. This disables the automatic network buffer on the pilot's
CDP path. Keep the upstream checkout, license, compiled artifact and
dependency tree out of Product. Use the engine lock's Playwright
`install chromium --only-shell` to stage Chrome Headless Shell. Use the
separately pinned Part C Playwright vendor tree for the benchmark drivers.

Invoke from a disposable workspace with the staged inputs, an existing
Codex ChatGPT login and fresh evidence directory.

```sh
nice -n 15 python3 -I -S -B acceptance/web-surfer/callback_bench.py \
  --engine "$ENGINE" --vendor "$PLAYWRIGHT_VENDOR" --chrome-dir "$HEADLESS_SHELL_DIR" \
  --codex-auth "$CODEX_AUTH_FILE" --scratch "$SCRATCH" --output "$EVIDENCE"
```

Receipts include one row per attempt, a callback audit with per-call elapsed
time and usage, and a report. A model call counts one Codex subprocess.
Token counts include CLI context and reflect the usage that Codex reports.
Subscription usage consumes quota. Incremental API charges are zero, so a
percentage reduction against the zero-cost baseline is undefined. Browser
CPU and RSS exclude Codex and the public document reader. The Part C
model-led gate remains available in the scorer. The report also applies the
owner's requested comparison with the model-free baseline and requires both
Surfer arms to match or exceed baseline completion.
