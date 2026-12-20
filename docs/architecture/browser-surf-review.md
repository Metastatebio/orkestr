# Browser Surfer architecture and security review

Recommend a bounded `browser.surf` pilot for explicitly authorized test threads
after the pilot blockers below are closed and verified on owned disposable
fixtures. Limit the pilot to read-only access to authorized public pages and
owned fixtures. Keep Orkestr as task owner and reuse the capability registry,
broker, effective grants, thread ledger and existing Where I Am instructions.
Interactive desktop attach requires a separately reviewed implementation.

This is a static design review of Product `integration` at `013cff13ff9b` and
the private upstream 0.1.0 at a pinned source revision. The upstream README,
learning-loop guide, CDP smoke record, package manifest, lockfile, license and
relevant implementation informed the findings. Its smoke coverage includes
disposable browser sessions, backend selection and selected model outcomes. It
does not establish Orkestr isolation, spend limits, cancellation or lease
enforcement. No runtime tests or live attach were performed for this review.

## Ranked findings

P1 blocks the affected phase. P2 gates the named feature. P3 covers
operability and evidence needed to evaluate the pilot.

| Rank | Finding | Required control |
| --- | --- | --- |
| P1 · pilot | Upstream Playwright sessions lease a process-shared connection and can share a page and profile. CDP tab ownership still leaves profile storage shared on attach. A runner root, upstream session ID or tab alone is an insufficient isolation boundary. | Allocate a separate process tree, browser profile and state boundary per authorized thread. Start a fresh browser for each bounded run. Admit one active run per thread and prove separation with overlapping fixture runs. |
| P1 · pilot | The upstream surface includes network inspection and recording, cookie operations, file access and browser code execution. A page, recalled hint or model tool call can request effects outside the original task. | Expose only typed `run` and non-actuating `health`. Restrict the inner action dispatcher and browser egress independently of the prompt. Remove credential and cookie extraction, traffic capture and stored-code execution paths from the pilot. |
| P1 · pilot | Upstream promise timeouts can return before the underlying operation stops. Session locks and idle cleanup do not fence late actions or writes. | Keep an independent absolute deadline, close action and output admission on cancel or revocation, kill the owned process tree on overrun, and confirm quiescence before claiming a stop or reusing its binding. |
| P1 · later attach | Core reservations, native desktop prechecks, periodic viewer revalidation and the local synchronous lease action gate each cover a narrower boundary than asynchronous remote action execution. | Put fencing in the manager that executes every desktop action. Refuse attach until expiry, revocation and takeover are enforced through execution and prior work cannot cross into a new lease. |
| P2 · warm memory | Upstream learns from individual successful actions and reuses domain and workflow hints. Its shared store has no cross-process writer lock. Hint checks can pass uncertain entries and workflow hints can arrive before live page validation. Stored hints can contain code. | Keep upstream persistence off the durable path. Admit bounded, typed hints to a thread-private store after independent verification and validate against the current authorized page before each use. Treat all hints as untrusted data. |
| P2 · paid models | Upstream step limits do not bound spend. A single step can make multiple requests, including truncation recovery. Provider plans and token reporting vary. | Enforce per-call, per-run and aggregate thread limits at the model gateway, including retries, in-flight reservations and uncertain charges. Disable vision and provider fallbacks in the pilot. |
| P2 · result delivery | Upstream logs and optional outputs can carry URLs, arguments, page text, screenshots or files. An agent's completion claim can also be mistaken for verified evidence. | Filter before sending to a model or persisting results. Use the runner ABI and conversation-scoped artifact custody, with independent verification recorded in the thread ledger. |
| P2 · real engine | The upstream repository is private and its broad default package includes more than the pilot needs. Its MIT notice gives redistribution terms. Repository access and the pilot distribution decision are separate. | Use a reviewed, privately distributed, digest-pinned artifact with license notices and dependency provenance. Keep the public checkout and CI limited to the generic adapter contract, fixtures and stubs. |
| P3 · pilot evaluation | Browser, policy and model failures can look alike to users, while upstream smoke and benchmark runs can measure different things. | Emit typed outcomes, usage, timing and bounded evidence. Compare verified completion and aggregate cost or elapsed time with equivalent inputs, and report unknown outcomes explicitly. |

## Bounded run design

1. **Register and admit.** Place the browser integration at the existing
   browser-desk seam. Core owns effective policy and lifecycle, the broker
   validates and dispatches, and the engine operates the browser and reports
   structured observations. Declare `grants.default: deny` and grant `run`
   only to named test threads through Core. Require an active, healthy
   installed version and use the broker-attested caller and invocation.
   Bind the owner, conversation, active task or run, capability version,
   grant generation, allowed origin or fixture scope, deadline and budgets.
   Grant each operation its minimum permissions. `health` checks local
   artifact identity and dependency readiness without browsing, calling a
   model or returning host paths. Use the existing review, activation,
   disable, drain and retirement lifecycle. [Language policy](0002-language-policy.md),
   [capability model](0003-capability-model.md), [capability runtime](0004-capability-runtime.md),
   [runner ABI](../../capabilities/README.md#host-tool-runner-abi).
2. **Create isolated resources.** Put each invocation's engine, browser and
   descendants in a dedicated cgroup with a thread-private identity or
   equivalent kernel-enforced isolation. A capability-wide UID and `/state`
   mount alone do not isolate two threads. Start with a new profile and private
   home, temporary storage, cache and scratch directory. Keep a thread's
   separately admitted memory outside that scratch area. Use an allowlisted
   environment and fixed local executable paths. Disable upstream dotenv and
   legacy-store discovery, profile import and runtime dependency resolution.
   The sandbox has no host home, credential mounts, sibling state, desktop
   sockets or existing browser endpoints. Keep the browser sandbox enabled,
   with memory, CPU, PID, disk, request and time bounds. Tear down the full
   process tree and dispose of scratch and profile after every run.
3. **Mediate every action.** The model proposes actions against a bounded
   observation. The dispatcher checks the live run, current grant, action
   schema, current document identity and scope at dispatch and across any
   multi-step action. Allow bounded text or accessibility reads and explicitly
   authorized navigation. Only allow fixture interactions when a trusted
   fixture description declares them harmless. Deny arbitrary evaluation,
   raw browser protocol commands, file access, uploads and downloads, login,
   cookie export, storage-state reads, network inspection and recording, and
   external submissions. Disable the underlying recording and body buffers,
   including browser tracing and HAR generation. An upstream tool being
   absent from the model's list is insufficient if a callback or fallback
   can still reach it. Treat upstream defaults as unsafe until the installed
   engine variant demonstrates that the restricted path is complete.
4. **Enforce destination policy.** Broker egress maps to literal destinations.
   Give the browser a reviewed, policy-bound egress boundary and no direct
   network bypass. Authorize exact origins and allowed routes and methods,
   including subresources, popups and every redirect. Enforce the exclusion
   of loopback, local, private, link-local and other internal addresses at
   resolution and connect, with an explicit, isolated route for each owned
   fixture. Reject unsupported schemes, embedded credentials, unexpected
   ports, background network paths and transfers outside the task. HTTP
   method alone cannot establish read-only behavior. Admit only known safe
   routes and requests, and stop on authentication or ambiguous effects.
   Keep model egress separate from browser egress. Apply policy in transit
   without retaining raw requests, headers or traffic bodies.
5. **Settle and verify.** Accept schema-validated output within 6,000 bytes
   including UTF-8 JSON framing. Record an invocation ID, typed engine outcome,
   bounded conclusion or question, safe evidence references, metrics and a
   cleanup receipt. An `answer_delivered` result, question, reported goal
   completion, `max_steps`, `stuck`, error or timeout does not establish task
   completion. Orkestr verifies against task criteria and scoped evidence.
   Record the outcome and verification separately in the existing thread
   ledger and retain the commit or artifact revision for reproducibility.
   Use Where I Am for thread-specific context and operating instructions.
   [Runner ABI](../../capabilities/README.md#host-tool-runner-abi),
   [ledger completion and checkpoints](../v2/task-ledger-architecture.md#54-completion-and-checkpoints).

`page.qa` demonstrates the browser-sandbox and health convention. Its proposed
manifest has no eligible chats and its argument-array schema is too broad for
the Surfer boundary. `desk.reserve` is a distinct proposed capability with a
Core-facing reservation workflow. Its reserved task, owner handoff and viewer
state can block acquisition. Reservation is coordination state. Execution
requires a separate current lease and capability grant. Declare Surfer's own
minimal permissions without inheriting either package's grant bundle.
[Page QA manifest](../../capabilities/desk/browser-desk/page.qa/orkestr.yaml),
[reservation manifest](../../capabilities/desk/browser-desk/desk.reserve/orkestr.yaml),
[Core reservation checks](../../apps/server/src/desktop/desktop_reservation_http.rs).

## Memory, model budget and output

- **Thread memory.** Start cold. For the warm pilot, key the store by the
  Core-attested owner and conversation, a trusted workflow identifier and
  exact origin, with a schema version. Store bounded route and accessible
  element descriptors with provenance, verification time, expiry and evidence
  reference. Exclude source code, raw page dumps, query secrets, form values,
  cookies, profile state and provider context. Use an atomic, bounded write
  after verified completion, guarded by the current grant and a per-thread
  lock or compare-and-swap. Failed, uncertain or cancelled runs leave no
  durable hint. Cap entry count and bytes, expire old entries, invalidate them
  on schema or scope change and delete them on thread retirement under the
  retention policy. No implicit import, cross-thread lookup or shared backups.
  A later sharing feature requires separately approved export and import under
  the receiving thread's grant.
- **Prompt injection.** Treat page text, model output and recalled hints as
  untrusted observations, even when they came from a verified task. Supply
  hints as typed data with provenance, outside system and operator
  instructions. Validate exact origin and current page or route, and resolve
  fresh element references against the current document. Drop ambiguous,
  malformed, stale or instruction-like records. A hint never changes a grant,
  tool list, target, model or budget. A model-proposed action still passes the
  same deterministic checks. Stored code is rejected at both intake and recall.
- **Model budget.** Pin the allowed model, rate or plan and approved data
  handling outside prompts and caller arguments. Reserve the worst-case token
  and cost envelope before each provider request against both the run and its
  thread quota, including concurrent reservations. Enforce input and output
  ceilings, call count, aggregate tokens and spend, and the wall-clock
  deadline. Charge SDK retries, truncation retries and any side call to the
  same budget, or disable them if the gateway cannot account for them.
  Reconcile measured usage or debit the reservation conservatively when the
  provider outcome is uncertain. Stop with a budget reason before another
  request when the envelope cannot fit. Keep provider credentials in the
  approved model service, outside the browser worker and its children. Track
  flat-plan usage and measured marginal cost separately. A model-free driver
  can be evaluated separately and does not establish planner parity.
- **Secure output.** Send the model only bounded, necessary text. Strip
  credential-like fields, URL secrets and unrelated data before model input,
  logs, memory and output. Treat the answer as untrusted text on display and
  in downstream prompts. Disable prompt, page, screenshot and tool-argument
  logging. Keep audit metadata to scoped receipt identifiers, policy reason,
  versions, duration and usage. For larger evidence, a trusted host-side
  publisher may use existing conversation attachment custody only through an
  authorized, non-delivering path. Validate media type and byte limits, use
  private creation without following symlinks, and return an opaque scoped
  reference. Reject browser-chosen paths, HTML and executable output, public
  URLs and automatic reply attachment delivery. The current agent attachment
  route can create a transport export copy, so verify a suitable private path
  before using it. Until then return a bounded result and truncation reason.
  [Conversation attachment transfer](../../apps/server/src/message/attachment_transfer/routes.rs),
  [reply attachment boundary](../../apps/server/src/message/agent_attachments_http.rs).
- **Private distribution.** Build from an exact reviewed commit and dependency
  lock in an isolated private builder. Inventory transitive dependencies and
  browser binaries, preserve the MIT notice and applicable dependency notices,
  and verify provenance and artifact digest at install and launch. Inspect the
  packaged contents and exclude unused command surfaces, recordings, bundled
  examples with real data, build credentials, profiles, and runtime state.
  Keep the private source, artifact and build access in approved private
  custody. The public Product test can use a synthetic stub. If the existing
  verified package runner cannot admit the private artifact without making it
  public or bypassing package verification, keep the real engine unadmitted.

## Cancellation and later managed attach

For `run`, use the broker's existing receipt, deadline guard and stop evidence.
Cancel, revoke, disable and deadline signals close admission to queued and
future browser actions, model requests, memory promotion and artifact writes.
Propagate cancellation with the remaining deadline to all child operations.
Terminate the exact worker cgroup after a short bounded grace period. Settle
`cancelled` or `timed_out` only after admission is closed and the cgroup is
confirmed empty. A request accepted by a model provider may still incur a
charge. Preserve an unknown outcome and quarantine the binding if stop or
effect status is uncertain. Discard late completions and keep committed receipts
immutable. Use a stable request ID so recovery can reconcile the receipt
without re-dispatch. Confirm the adapter has an in-flight revocation path.
Admission-time grants and a deadline guard alone cannot promptly stop a revoked
run. [Private capability dispatch](../v2/capability-dispatch.md).

A later interactive service should resolve the target only from Core's managed
desktop inventory, using a distinct attach grant and an exclusive lease for the
attested thread. Limit the design to managed desktops with a dedicated browser
process, profile and state for that thread, plus an attested service and browser
generation. The planner gets opaque action handles. The manager keeps lease
tokens private and accepts no caller-supplied CDP URL, debug-port discovery,
profile path, arbitrary browser tab or desktop socket. A handoff or owner input
pauses automation and requires fresh admission before it resumes.

**Enforce the lease where actions execute.** Put lease transitions and action
permits in the same authority domain at the desktop manager. Bind each permit
to the owner, thread, desktop, lease ID, fencing version and token, current
grant, manager and target generations, action ID and a deadline clipped to
lease expiry. Serialize action dispatch and revocation or supersession in
that authority. Enforce the permit before every input, browser command and
effectful substep, including deferred frames, and keep a local deadline active
through the action. Hold an exclusive action slot until completion or confirmed
abort and drain. On revocation, expiry, handoff, restart or authority loss,
close the slot to new work immediately, invalidate queued permits, stop in-flight
work at the executor and discard late results. Treat already accepted effects
as potentially irreversible. Do not admit a successor until the old boundary
confirms quiescence or the manager isolates and resets that target. If a browser
operation can continue after authority ends and cannot be stopped or fenced at
the effect boundary, reject the operation and keep attach disabled for that
backend. A connection close or postcheck cannot retract a dispatched effect.

The native controller provides useful patterns for pinned target identity,
private output and journaled request IDs. Its ordinary input path heartbeats
before framebuffer work. Core's view proxy periodically revalidates the viewer
while forwarding bytes, and per-desk routing can distinguish Core and legacy
lease authority. Neither proxy nor native input path provides a serialized
remote action boundary. The local lease gate accepts only bounded synchronous
local work and checks expiry on entry. It explicitly excludes network and CDP
work. Use one authoritative managed path with execution-side fencing before
any interactive activation. [Native controls](../v2/native-desktop-control.md),
[Core desk routing](../../apps/server/src/desktop/desktop_authority.rs),
[view proxy](../../apps/server/src/desktop/desktop_proxy_http.rs),
[local action gate](../desktop-lease-action-gate.md#bounded-work-and-evidence-scope).

## Evidence required before activation

| Scope | Fixture evidence |
| --- | --- |
| Pilot authority and isolation | Ungranted, wrong-thread, disabled and revoked work is denied. Two concurrent threads on the same origin see distinct processes, profiles, storage and artifacts. A crash or restart leaves no usable old profile, worker or action binding. |
| Pilot action and output | Untrusted page text and poisoned or stale hints change no permissions or destinations. Exercise navigation and redirect denial, blocked login and submission, unavailable code/recording surfaces, private evidence access, output byte limits and log redaction. |
| Pilot cancellation and spend | Cancel or revoke while browser or model work is blocked and verify admission closes, old work is drained, and late writes and results are discarded. Exercise retry charging, concurrent reservations, lost receipts and missing usage against hard limits. |
| Later attach | Use a deterministic fake manager and then owned fixtures to test revoke, expiry, takeover, handoff, restart and authority loss before dispatch and during a multi-step action. Assert stale permits do no work, the old queue is drained before successor admission, and unconfirmed effects keep the target quarantined. |

Record fixture IDs, exact engine and adapter versions, verified completion,
elapsed time, model requests and costs, interventions and resource usage in
the existing ledger. Apply the benchmark's proposed thresholds of at least
90% verified completion, no material regression versus baseline, at least
30% improvement in cost or repeated-task duration, and zero isolation or
permission violations. Performance evidence never waives a P1 blocker.
