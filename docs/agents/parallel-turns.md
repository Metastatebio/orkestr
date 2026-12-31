# Parallel Deep turns within one conversation

The owner switches this on for a chat with `parallel_deep`; it is off by default.

## Why

A conversation's window runs one Deep lineage: one canonical Deep binding,
one native thread and one pump. `claims::next` hands it the earliest queued
input, one at a time; a waiting message of the owner passes queued timers and
agents' notes (`runtime/inbox_order.rs`). When the owner sends three independent requests in a
burst, Fast acknowledges all three at once.
The Deep answers then arrive one after another, about 4 to 5 minutes apart.
Deep grouping answers the queued requests
together in the next Deep turn. That still waits for the running turn, and
one turn has to cover unrelated topics.

The goal is for independent requests to get Deep-quality answers at the same
time, without breaking any guarantee the single lineage gives today.

## Decision summary

| Hard part | Decision |
|---|---|
| Workspace conflicts | **Read-only parallel turns plus one serialized writer.** Parallel turns run in a fresh native with the read-only sandbox (no file writes, no network, no MCP or apps). Every write, side effect, timer turn and Worker delegation stays on the canonical lineage. A per-run git worktree that merges at acceptance is a later phase, for writers only. A file-lock or claim protocol is rejected. |
| External side effects | Parallel turns cannot cause any. Enforcement is the same three independent layers that make Fast read-only. A turn that needs an action defers the input to the writer, which still has all of today's guards. |
| Context coherence | Each parallel turn gets a bounded digest of the history up to its source message, as an auxiliary Fast slot does. Parallel answers enter the writer's next turn as a handoff note. A burst final quotes its source message. |
| Resource admission | The rule for parallel Fast (PSI, MemAvailable minus projected cost, swap-in, backstop), with the measured Deep native peak RSS as the slot cost. There is a per-conversation ceiling of 3 slots, a host-wide backstop, and a provider-quota gate. The manager window budget is shared. |
| Recovery | Stop stops every Deep run of the conversation. Crash recovery abandons parallel proposals like any other proposal and keeps the canonical run as the successor anchor. The train's drain counts every live run. |
| Composition | Grouping stays the default. Parallel is an opt-in switch per conversation (`parallel_deep`, default off). When it is on, an input waiting behind a running Deep turn goes to a read-only parallel slot if one is admitted. Whatever remains (deferred, refused by pressure, or arrived while Deep was idle) goes to the next grouped writer turn. |

## Workspace conflicts

Two Deep turns of one conversation share a workspace: the conversation's
working directory on host-full-access instances, the operator's repositories,
`~/.orkestr` state, the browser profile and the desktops.

Options:

1. **Per-run git worktree or copy-on-write workspace, merged at acceptance.**
   This covers only files inside one git repository. Deep turns also edit
   files outside git, run services, write `~/.orkestr` state, drive browsers
   and send messages, and a worktree isolates none of that. A merge conflict
   found at acceptance happens after the side effects have already occurred.
   Two turns can also produce conflicting decisions that each merge cleanly.
   The approach is useful later, for writer turns whose effects are confined
   to one repository (for example "fix X in repo Y" next to "fix Z in repo
   Y"). It needs a declared repository scope, a clean-tree check, and a
   rebase/merge step that the owner sees. That is too large and too
   uncertain for the first version.
2. **File-lock or claim protocol.** A model cannot reliably declare its file
   set before it runs. With `danger-full-access`, any shell command can touch
   any path, so a claim could only be enforced after the fact. This is
   rejected.
3. **Read-only parallel turns plus one serialized writer.** This is the
   chosen option. A read-only sandbox is enforced by the provider for every
   command a turn runs, so the guarantee does not depend on the model
   behaving. Most burst requests are questions, lookups, reviews or plans,
   which are read-only. Anything that writes keeps exactly today's single
   lineage, so today's ordering and conflict behaviour hold for every write.

A read-only turn may still read files while the writer is changing them. It
can therefore report a state that is half-way through an edit. Its answer is
evidence about the moment it ran, the same as a Fast reply. The handoff note
gives the writer the parallel answers, so the writer can correct them.

## External side effects

Grepping the repository found no content-level guard against a Deep turn
sending the same WhatsApp message, email or LinkedIn outreach twice, or
deploying twice. The guards that do exist are:

- one turn per native connection (`codex_rpc.rs` `claim_turn_request`);
- the capacity retry only when the broker proves the turn made no tool call
  (`capacity_fallback.rs`, broker `side_effects`); after settled tool calls a
  Deep turn is never replayed, only continued once on the fallback with a
  note to inspect state and never repeat an external send (operator switch
  `capacity_fallback.continue_deep_after_side_effects`, default on);
- idempotent timers by `request_key` (`agent_timers.rs`);
- V1 `clientMessageId` dedupe of owner input (`sidebar_http.rs`);
- desktop leases, which give mutual exclusion but no send dedupe;
- the train's deploy drain, which drains running conversations around a
  deploy but does not dedupe agent-run deploys.

The real send tools (WhatsApp, Gmail, LinkedIn, deploy scripts) live outside
this repository. Today, safety against duplicates comes from there being one
writer per conversation. That is why parallel turns are read-only.

**Tool-call policy for a parallel turn.** It uses exactly the Fast profile:

1. Runtime requests the Codex `read-only` sandbox with network off and
   requires the provider to confirm it (`CodexRpc`: today `for_role`; the
   scheduler PR adds a read-only flag for a parallel Deep binding).
2. The broker independently forces `FAST_SANDBOX` for that identity
   (`protocol.py`). The native launches with the Fast-style home: no
   `config.toml`, so no MCP servers, rules, hooks or plugins. Apps,
   connectors, browser and desktop control, sub-agents, memories, worktrees
   and dependency installs are disabled (`codex_service/profile.py`). This
   launch-time profile matters as much as the sandbox. An MCP tool runs
   outside the sandbox, so a read-only thread that still had an MCP server
   could send a message.
3. Core refuses every authority a parallel run could use to act:
   - no steering;
   - no timer inputs (`dormant_timer_inputs` are never parallel;
     timers are typically outreach);
   - only owner chat inputs.

**Defer.** A parallel turn whose request needs a write or an external action
does not attempt it. It ends with the fixed marker `PARALLEL_DEFER` and no
owner-visible text (the adapter suppresses it the way `NO_REPLY` is
suppressed). Core then returns the input to the writer queue. That needs the
`production_deep_claim` uniqueness split by slot, so that the canonical
lineage can take a deferred input after a parallel run. The split lands with
deferral in the scheduler PR. Until then the schema still guarantees that an
input is consumed by at most one Deep run, canonical or parallel. The
writer turn sees the parallel run's findings in its handoff note, so the
deferral wastes little work. Requests the model misjudges as read-only fail
safely: the sandbox refuses the write, and the answer says the action was not
done. Fast's reply contract is the same.

**Overlapping requests.** Two parallel turns may answer overlapping questions.
Both answers are read-only, so the cost is duplicate text, never a duplicate
effect. Fast's echo suppression (`first_response.py` `repeats_fast`) does not
apply to these finals.

## Context coherence

- **What a parallel turn sees.** A fresh native session with a bounded
  digest of the conversation up to its own source message. It reuses the
  auxiliary Fast slot machinery: `handoff_context::bind` and the
  `fast_digest` bound. It does not see the writer's in-flight turn or the
  inputs queued after it.
- **What the writer sees.** The writer's native thread does not contain the
  parallel Q&A. When it claims its next input, Core prepends a handoff note
  listing the parallel answers accepted since its previous turn: source
  message ID, a one-line restatement, the accepted answer (bounded) and
  whether the run deferred. A follow-up such as "now do what you proposed
  for B" therefore has B's context.
- **Ordering in WhatsApp.** Finals can now complete out of order. Every final
  of a burst is exported with `quoteSource`, the same marker as for
  concurrent Fast. Core adds `"concurrent_deep": true` to
  `GET .../execution?run_id=` for a run on a parallel slot, or for a
  canonical run while a parallel run of the same window is live. The field is
  absent for a lone run, so the single-turn shape is byte-identical. The V1
  adapter's serial observer today exports only the ledger head's Deep final.
  It gains a parallel watch, like the independent Fast watch: the exact run
  named by the source event is exported as that input's final, quoted.
  Within one input, the final still waits for that input's Fast delivery
  decision (`final_ready`).

## Resource admission

The same live rule as concurrent Fast (`host_pressure.rs`). One more
parallel slot starts only when the current reading shows all of:

- governor gate open (or kernel fallback with CPU some avg60 <= 40 % and
  memory some avg10 <= 10 %);
- memory PSI some avg60 <= 2 % and full avg10 <= 1 %;
- MemAvailable - (live parallel slots + 1) x Deep slot cost >= max(4 GiB,
  10 % of RAM);
- swap-in <= 1 MiB/s averaged over two readings;
- MemAvailable + SwapFree >= reserve + projected use;
- the host-wide start interval (1 s) has passed, and this window has not
  started a slot on this reading yet.

**Deep slot cost.** This is measured the same way as Fast: summed VmHWM of
the native's process tree at reap (`OwnedChild::tree_peak_rss_bytes`). It is
kept as a separate ring (`DeepSlotCost`), because Deep natives are heavier.
In one reading, four Deep natives used 431 to 493 MiB per tree and four
Fast natives 166 to 171 MiB. A read-only parallel turn cannot run
builds, so it stays near the native's own peak. The default before any
measurement is therefore 1 GiB, about twice the observed peak. Fast keeps
512 MiB.

**Ceilings.**

- At most 3 parallel slots per conversation (schema CHECK `deep_slot BETWEEN
  0 AND 3`).
- A host-wide backstop of 8 live parallel Deep slots across all windows.
- Live host pressure, not these numbers, is the working limit. This follows
  the "resource-aware, not fixed caps" rule: the ceilings exist only so that
  a wrong reading cannot fork without bound.

**Manager limits.** Parallel slots live inside the conversation's one window.
They therefore consume no extra `MAX_LIVE_WINDOWS` (16) entry and no extra
Runtime window capacity. They do share that window's child set (256, or 512
on host), its 32 egress attempts and its 64 MiB egress bytes. A burst of 3
read-only turns plus the writer stays well inside the child bound, but it
drains the byte and attempt budget sooner. The scheduler stops starting
slots once the window's remaining budget falls below a quarter of its
initial value. When the budget runs out, the window drains (as today), which
fails or stops the remaining turns. Nothing is replayed.

**Provider quota.** All Deep turns of a conversation use one Codex account,
so parallel turns multiply token use. The scheduler reads the passive
`orkestr-provider-quota-v1` projection (`codex.json`). It starts no
parallel slot while the gating window is at 80 % or more used: the five-hour
window when present, else the seven-day window. It fails closed (no new
slot) when the projection is unconfigured, unreadable, malformed, more than
30 minutes old, or has neither window. Quota is advisory, never execution
evidence. A capacity error inside a parallel turn fails that turn alone: its
input defers to the writer and is never retried in parallel.

## Recovery

- **Stop.** The owner's Stop is the conversation's Stop. It cancels the
  canonical run (today's boundary: every queued input up to the cut is held)
  and every live parallel run. Cancelling a parallel run on its own, for a
  deadline, shutdown or budget, holds no other input. A parallel run is
  treated like Fast and Workers in `production_request_cancel`: its own input
  was consumed at admission, and holding the writer's queue for it would
  silently stall unrelated requests. A cancelled or stopped parallel run
  retires its slot binding. It never continues in place.
- **Crash and stranded reconciliation.** Parallel runs are ordinary Deep runs
  of the window's context and incarnation, so the existing steps apply:
  - lapsed runs settle as `lease_expired_process_gone`;
  - an `awaiting_acceptance` parallel proposal on its busy slot binding is
    abandoned like any other.

  The successor anchor is the last canonical Deep run (`deep_slot = 0`),
  never a parallel run. A parallel run's input is consumed, so it is not in
  `unconsumed_inputs` and is not released for re-admission. Nothing is
  dispatched again, the same rule as an abandoned canonical proposal. The
  commit retires every settled parallel slot binding, as it does for
  auxiliary Fast slots.
- **Window retirement.** The window closes on the canonical run as today
  (`terminal_run_id`). Close requires every run of the context to be
  terminal, so parallel runs are accepted, stopped or failed first, and their
  slot tasks have retired their bindings. `retire_terminal_supervisor`
  retires any settled leftover slot. A slot whose run is unresolved keeps the
  window in custody exactly as an unresolved Fast slot does.
- **Train drain.** The deploy drain waits for running conversations. A
  conversation with live parallel runs is running, because its window and
  runs are live. The drain diagnostics count parallel runs as Deep runs of
  the window. No new slot starts once the window is closing, shutdown has
  been requested or the work deadline has passed.

## Core invariants that assume one Deep per window

Each site is either kept, or isolated to the canonical slot (`deep_slot = 0`)
in the first PR. Isolation never changes a result while no parallel binding
exists, which is always the case with the switch off.

| Site | Assumption | Treatment |
|---|---|---|
| `0080` `canonical_role` index | one live Deep binding | index now includes `deep_slot`: one canonical plus at most 3 parallel |
| `0022` `production_deep_claim` | one Deep run per inbox sequence | kept: an input is answered by at most one Deep run. The scheduler PR splits it by slot for defer |
| `0022` `production_occupied_session` | one unfinished run per session | kept: each slot has its own session |
| `runtime/bindings.rs` `ensure` | one Deep binding | canonical only (`deep_slot = 0`) |
| `runtime/claims.rs` `next` | next input of `runtime/inbox_order.rs`, `Busy` on a live claim | canonical skips a head claimed by a parallel slot |
| `runtime/ledger.rs` order check | claim is the earliest pending, or passed only automatic inputs | ignores rows claimed by another parallel slot |
| `production_runtime/records/status.rs` latest Deep | single latest Deep run | canonical runs only (else `drive_session` would see "scope changed") |
| `authority/turn_scope.rs` running Deep | "the" running Deep run | canonical runs only |
| `cancellation.rs` Stop boundary | Deep Stop holds the queue | parallel Stop holds nothing else |
| `execution_window/credential.rs` readiness | exactly one Deep readiness per context | canonical readiness only |
| `execution_window/provider_choice.rs` | one Deep binding sets the provider | canonical only |
| `stranded.rs` anchor | last Deep run | last canonical Deep run |
| `stranded_commit.rs`, `stranded_lapse.rs`, `terminal_retirement.rs` | no Deep leftovers | retire settled parallel slots |
| `retired_context.rs`, `stranded_open.rs`, `lifecycle.rs` | one predecessor lineage | kept: anchored on `terminal_run_id`, which is always canonical |
| `native_reset.rs`, `provider_handoff.rs` | retire the Deep binding | kept: they retire every Fast and Deep binding, parallel ones included |
| `owned_execution/runs/session.rs` | one pump, status run is ours | kept: parallel slots run in their own task with exact-run status |
| `execution_registry.rs`, `execution.rs` Stop | one Stop control | scheduler PR: Stop fans out to live parallel runs |
| `ledger.py` (manager) | one run per window record | kept: the window record names the canonical run |
| V1 adapter serial observer | only the head exports a final | adapter PR: parallel watch per exact run |

## The switch

`parallel_deep` is part of the existing conversation settings
(`GET/PUT /api/v2/conversations/{id}/settings`). It defaults to off.

- An update that omits it keeps the current value. A provider, model or
  decoration change therefore never turns it on or off.
- The GET body contains the field only while it is on. With the switch off,
  the response is byte-identical to today's.
- The runtime reads it live, through `Store::parallel_deep_enabled`, cached
  for at most 2 seconds; any read error means off. No restart or deploy is
  needed. Turning it off starts no new slot. Slots already running finish
  normally.
- Core checks the switch again inside every slot allocation and parallel
  claim, so a stale cache can never start a slot after the owner has turned
  the switch off and Core has seen it.
- Codex only. A Claude conversation can store the value, but Core starts no
  parallel slot for it (Fast slots have the same rule).

## Composition with Deep grouping and auto-steer

- **Grouping (default).** Inputs that queue behind a running Deep turn are
  answered together in the next writer turn.
- **Parallel on.** While the writer is running a turn, the scheduler offers
  the earliest queued owner chat input to a parallel slot, if pressure,
  quota and the ceiling admit one. Admission consumes the input in the same
  transaction, so grouping's next claim never sees it. Inputs that are not
  taken stay queued and are grouped as usual. A deferred input returns to
  the queue and is grouped with the rest. The writer never waits for a
  parallel run, and a parallel run never waits for the writer.
  - Interface for the grouping worker: its multi-input claim must skip rows
    that are `claimed` by a parallel slot (`deep_slot > 0`) and rows that are
    `consumed`.
- **Auto-steer.** A message that answers a question asked by the running
  writer turn is steered into that turn, as today. The adapter freezes the
  steer before admission, so such a message never reaches a parallel slot.
- **Fast.** Fast still answers every input first. Its reply contract says "a
  Deep turn is working on this message", which stays true.
