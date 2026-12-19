# WhatsApp egress inventory and Core parity

This document lists every WhatsApp output and chat command that reaches a
delegated chat through the Python adapter today. For each one it records the
trigger, source data, rendering, delivery path, dedupe and receipts, and
where Core stands. [ADR 0001](0001-repositories-and-boundaries.md) and
[ADR 0002](0002-language-policy.md) put every decision and every
user-visible text in Core; the TypeScript leaf only transports. A binding
can move to the Core sender (ORK-921 W3) only when the keep-on-adapter list
at the end is empty: switching earlier silently drops those outputs.
`whatsapp::egress::kinds::switch_blockers()` returns the same list in code.

## Pinned sources

| Stage | Pin | Live evidence |
| --- | --- | --- |
| Adapter export stage | `compat/v1_runtime/` at Product `eaeec07cd3e8` | `/opt/orkestr-v2-wa-adapter/current` is `eaeec07cd3e8`; its `v2/compat/v1_runtime` equals the repository tree file for file |
| V1 import and relay text stage | Legacy tag `v1-live-connectors-20261217` | The running relay is `/opt/orkestr-connectors/current` (release `work-notice-84f529c7`, revision `01528c9a`), set by a drop-in over the base unit. Its 44 relay and connector files match the tag byte for byte. The `465fe1bc` release named in the base unit is an older minimal relay and is not used |
| Relay configuration | Private host config | 71 groups, `replyPrefix` `otcanclaw:`, `appendDebugFooter` on, `maxReplyChars` unset (40,000), dynamic groups, acknowledgements and timer notifications on |

## How an output reaches WhatsApp

1. **Adapter export.** A binding worker writes an export row (`Ledger._export`)
   under an input: a person's WhatsApp input, or a pseudo timer input
   (`origin: timer`, `publicMessageId: v2timer-<uuid5>`, `source_timer_id`
   naming the output) for outputs without one. `Ledger.listing()` serves
   unsettled inputs and their unreported exports to V1.
2. **V1 import.** V1's remote-runtime sync imports each export as a V1
   assistant message, materializes pseudo parents, derives the footer layer
   (`coordinator`, `post`, `notice`, `deep`) and keeps `postAuthor` only for
   `coordinator`, `operator` and `assistant_question`.
3. **Relay text and send.** The scoped relay reads V1 messages. A reply to a
   WhatsApp input takes the route path (`final` or `progress` delivery). A
   pseudo parent takes the timer path: header `⏰ <label>` only for a UUID
   timer ID, delivery `progress` for `status`, `work-status`, `web-progress`
   and `task-update-progress`, `router_update` for operator posts, else
   `timer_reply`. `scopedGroupReplyChunks` adds the reply prefix, splits text
   over 4,000 UTF-16 units into numbered parts, sends an over-budget reply
   as a Markdown document and appends the debug footer.
4. **Receipts.** The relay reports delivery to V1
   (`scoped-relay-delivery`); V1 posts `mirror-acks` to the adapter
   (`delivered`, `suppressed`, `no_reply`, `failed`, `uncertain`). A
   terminal outcome on a final settles the input and supersedes its unsent
   progress.

Core reproduces stages 1 and 3 in `apps/server/src/whatsapp/egress/`:
`adapter_exports` (pseudo timer exports), `notices`, `commands` and `text`
(Python string rules) for stage 1, `relay` for stage 3, and the existing
`rendering` module for footers and finals. `replies::reply_final` composes
an accepted answer for the route path (`rendering::render` without the debug
footer, then the relay stage with the agent footer on the last part).
`producer` queues the parts into the egress store and `sources` drives the
outputs whose source is Core-native. `observer` drives the rest for a
Core-owned binding: it reads Core through `CoreView` (the same documents
the adapter reads over HTTP, served in process by `StoreView`), reads what
the binding already queued from the egress store by output identity, and
runs one step per slice; queue and withdraw actions go to the store and
Core-side actions (acceptance, retirement) are returned as data. Per-binding
presentation settings come in as a `BindingPolicy`, and nothing older than
the binding's switch sequence is adopted. Stage 2's layer derivation becomes the
`ObservedAgent` passed to the footer; that mapping follows V1's import table
and is unit-tested, not fixture-tested, because V1's import code is not part
of the pinned relay subset.

## Store input contract

No migration is needed. Each output registers one `automatic_reply_inputs`
row through `register_automatic_reply_input`:

- `source_namespace` is the adapter's uuid5 namespace for the kind
  (`egress::identity`), so posts, web outputs, notices and commands stay in
  separate key spaces.
- `source_identity` is the export ID the adapter would have written for the
  same source. At the switch, an export ID present in an adapter ledger
  identifies an output Core must not queue again.
- `whatsapp_sends.source_effect_id` is `whatsapp-egress:<kind>:<identity>`.

An input carries at most nine parts (`part_index` 0..8). A longer output
continues under `<export id>#<n>` inputs, queued in order; each queue call is
idempotent, so a retry completes a partial output. The store now accepts
several leading text parts before file parts (the relay's numbered parts).
Every enqueue is fenced: the binding must be enabled, its sender account
must be `owner_kind = core` and the automatic reply route must grant the
conversation. A binding the adapter still serves queues nothing, so a
Core-native source is marked delivered only after its output queued.

## Inventory

`Route` and `timer` name the relay paths of stage 3. Every final on the
route path gets the prefix and the agent footer; notices get the compact
footer (quota and queue lines).

### Replies

| Kind | Trigger | Source data | Rendering | Delivery | Dedupe and receipts |
| --- | --- | --- | --- | --- | --- |
| `reply_final` | Canonical acceptance of the Deep run of a person's input (owner or member) | `/accepted-results`, payload text, `/settings/render`, observed run identity, Needs-you and goals footers | Reply settings (NO_REPLY silent), attachment markers stripped, local paths rewritten, work + Needs you + goals blocks | Route `final`; quotes the input only for grouped Deep (legacy) | Export `final:<input>`; ack settles the input |
| `reply_files` | Same final with `[orkestr-attachment …]` markers | Agent attachment manifests, Core export files | Up to 8 files, 64 MiB | Route only: files after the text, image/video/audio inline up to 16 MiB, else document | Request `reply:` + sha256(input:answer:file:id); 3 attempts |
| `reply_files_not_sent` | A marked file cannot be attached or sent | File state | `Not sent on WhatsApp: <name> (<reason>). It is in the Orkestr app.` | Inline in the final, or its own text after 3 relay attempts | Request `…:not-sent`, once |
| `reply_long_document` | Reply text over the 40,000 unit budget or 16 parts | The final text | First part + `… (full reply attached)` + footer, then `reply-<sha256[:10]>.md` | `send-document`, `text/markdown` | Journal hash over the document envelope |
| `timer_final` | Acceptance of a timer occurrence's Deep run | `/timer-inputs`, `/timer-outcomes` (deliver false = silent), payload | As `reply_final`; silent runs export `NO_REPLY` | Timer, header `⏰ <label>` | Pseudo parent `v2timer-<uuid5(TIMER)>`; `no_reply` ack |
| `ledger_continuation_final` | Acceptance of a task-ledger system continuation (`origin: ledger`) | `/timer-inputs?include=ledger` | As `timer_final` | Timer, no header (`source_timer_id` `ledger`) | As `timer_final` |
| `digest` | A Core timer digest is pending | Core `pending_timer_digests` | Reply settings, scrub, goals line | Timer, no header (`digest`), parent text `Scheduled digest` | Export `uuid5(DIGEST, id)`; digest acknowledged once queued |

### Pseudo timer outputs

| Kind | Trigger | Source data | Rendering | Delivery | Dedupe and receipts |
| --- | --- | --- | --- | --- | --- |
| `post_coordinator` | A pending conversation post by the coordinator | Core `conversation_posts` | Post text, Needs-you footer or thread work when set, scrub, goals line | Timer `timer_reply`, footer layer `Coordinator` with post states | `uuid5(POST, post:<id>)` parent, `reply:<id>` export; post marked delivered once queued |
| `post_operator` | A pending operator post | Same | Post text, scrub | Timer `router_update`, compact footer | Same |
| `post_agent` | A pending agent post (label `question` maps to an assistant question) | Same | Post text, scrub, goals line | Timer `timer_reply` | Same |
| `post_work_status` | A coordinator background post (`codex-coordinator-background-<ts>-<hex>`) | Same, plus work admission | Post text, no goals | Timer `progress` (`work-status`), sent only if admitted within 300 s | Same; withdrawn when the deadline passes |
| `web_mirror` | An owner web or API message the adapter did not admit | Conversation snapshot rows with `origin` web/api | App file notes → `📎 You shared…`, 3,500 characters, scrub | Timer, parent `🖥️ (web)`, export is a notice | `uuid5(WEB, mirror:<id>)` |
| `web_answer` | Acceptance of that message's Deep run | Matched runs, `/accepted-results`, payload | Reply settings, reply files, Needs you, goals line | Timer, parent `🖥️ (web) ↩ <excerpt>` | `uuid5(WEB, answer:<id>)`; watch dropped after 5 h or a failed run |
| `web_answer_noted` | That answer is silent and the message was an operator note | Same | `Noted.` | Timer | Same ID as `web_answer` |
| `web_progress` | A new progress payload of that run (`progress_updates`, ≤3, 60 s apart) | Run status, payload | 3,500 characters, scrub | Timer `progress`, parent `🖥️ (web) progress: <excerpt>` | `uuid5(WEB, progress:<id>:<payload>)` |
| `thread_ask_answer` | Acceptance of the turn a returned thread-ask answer started | `/thread-ask-inputs` | As `web_answer` | Timer, parent `↩ from <thread>` (`(progress)` for notes) | Web watch keyed by the Core message ID |
| `task_update` | Acceptance of an internal-context turn or a message correction | Snapshot rows, internal-context registry | As `web_answer` | Timer, `task-update` / `task-update-progress` | Same |
| `local_reply_mirror` | A nonempty final or refusal of a V1-local input with `group_mirror` | Export of that input | `↩` header (localized), 80-character excerpt, file names; connected assistant silent final → `Noted.` | Timer, `local-reply` | `uuid5(LOCAL_REPLY, …)` |

### In-run lines

| Kind | Trigger | Source data | Rendering | Delivery | Dedupe and receipts |
| --- | --- | --- | --- | --- | --- |
| `progress_note` | New progress payload of the input's running Deep run (`progress_updates`), ≤3 per input, 60 s apart, held while mid-sentence | Run status, payload | 3,500 characters + ` …`, scrub | Route `progress` | `progress:<input>:<payload>`; superseded by the final |
| `deep_update` | Running Deep run after 15 min, then every 30 min (`deep_updates`) | Run events, payload | `Update: ` + text cut at a word near 600 characters | Route `progress`; group copy on a `status` parent for timer and mirrored V1-local inputs | `update:<input>:<run>:<payload>`; withdrawn by the final |
| `run_question` | A `❓ Question while I keep working:` progress payload | Journal `progress_ref` events, payload | Bare question body | Timer, post label `Question` (assistant question) | `uuid5(POST, post:<payload>)`; never withdrawn |
| `heartbeat` | A person's input whose Deep run is running, after quiet spells of 3, 5, 7, then 15 min (≤6), one per chat per 5 min | Run status, ledger exports and acks | `🧠 Still working… N min so far, …` (en/tr/de) | Timer `progress`, parent `Status` | `uuid5(NOTICE, …heartbeat:<input>:<ms>)`; any person's final withdraws unsent lines |
| `heartbeat_waiting` | A person's input queued behind a running head | Head activity proof (≤120 s) | `🧠 Still on it… N min so far. An earlier task…` | Same | Same |
| `activity_running` | `deep_heartbeat` off, no progress for 10 min, at most twice | Run status | `Still working on it, N minutes so far…` | Same | Not withdrawn |
| `activity_missing` | Run not observed running for 10 min, every 30 min | Run status | `I cannot confirm that this task is still running (<state>, N minutes so far)…` | Same | Not withdrawn |
| `work_notice` | Thread work state changes or a running task for 5 min (`ORKESTR_V2_WORK_RELAY_V1`, verified owner-only chat) | `/ledger/whatsapp-activity` | English lines `🔵 Started · <title>`, `🟢 Finished · …`, ≤5 per message | Timer `progress` (`work-status`) after relay work admission | Superseded when evidence changes or expires |
| `first_response` | Fast reply (legacy companions only) | Fast run | Quick text | Timer (`fast`), quotes the input | Not produced live |
| `grouped_deep_quote` | Grouped Deep final (legacy companions only) | Deep run | As `reply_final` | Route, quoting the source input | Not produced live |

### Notices

| Kind | Trigger | Source data | Rendering | Delivery | Dedupe and receipts |
| --- | --- | --- | --- | --- | --- |
| `refusal_notice` | `Ledger.refuse`: a refused, expired, failed, interrupted, policy-refused or steer-unknown input | Input state, failure cause, chat language | `failure`, `failure_owner`, `interrupted_owner`, `setup_unavailable`, `timer_failure`, `timer_interrupted`, `policy`, `stopped_after_answer`, `steer_unknown`, `steer_queued`, English `model_unavailable`; `steered` suffix | Route `final` (export kind `notice`) | `uuid5(NOTICE, <input>)`, one per input; ack settles |
| `continuation_notice` | Deadline, release or server continuation, or a model-recovery retry | Run state | `continue`, `release_continue`, `server_continue`, English model-recovery line | Route `progress` | `uuid5(NOTICE, continued:<input>)` |

Language: the input's own text when it is chat input and detection is
confident, otherwise the majority of the chat's last eight confident
detections (ties to the newest), else English. Core keeps no adapter ledger;
it derives the same list from the conversation's WhatsApp owner and member
messages, newest first.

### Commands

The adapter captures commands at intake for any verified author, stores them
completed (nothing reaches the model) and answers with one notice final.
Capture order: switch family (`/help`, `/status`, `/model`, `/switch`),
`/lanes` (only in the configured coordinator conversation), `/caps`, then
`/goal`, `/task`, `/tasks`. Attachments disable capture. `/goals` is not a
command.

| Kind | Who | Source data | Rendering | Footer | Export |
| --- | --- | --- | --- | --- | --- |
| `cmd_help` | Owner and members | Constant | Help text | `⚙️ WhatsApp command · no model turn` | `uuid5(SWITCH_COMMAND, <input>)`, `command: switch` |
| `cmd_status` | Owner | Core `/ledger/whatsapp-status` text | Passthrough | Same | Same |
| `cmd_model` | Owner | Root model-switch tool, dry run then apply | Adapter texts; provider change asks `/switch yes` | Same | Same |
| `cmd_switch` | Owner | Same tool and its records (`/switch back`) | Same | Same | Same |
| `cmd_goal` | Owner | Core `/ledger/whatsapp/goals` and `goals/commands` | Numbered list, markup neutralised, 4,300 characters | `⚙️ /goal · handled by the adapter, no model turn` | `uuid5(GOALS_COMMAND, <input>)` |
| `cmd_tasks` | Owner | Core `/ledger/whatsapp/tasks` and `tasks/commands` | `Open tasks (N)` list | Same with `/task` or `/tasks` | Same |
| `cmd_caps` | Owner | Core `/capabilities/caps` text | Passthrough | None | `uuid5(CAPS_COMMAND, <input>)` |
| `cmd_lanes` | Owner | Root-owned lane file | Lane list with local time | `⚙️ /lanes · handled by the adapter, no model turn` | `uuid5(LANES_COMMAND, <input>)` |

Non-owners get a fixed denial for every command except `/help`. A command
found started after a restart answers that it may or may not have applied.
The pinned adapter posts goal changes to `goals/sources`, which Core does not
route, so goal changes currently answer `Goals are not available right now.`

Core ingress applies the same capture (`whatsapp_ingress::capture_command_body`
on the body after the relay header; a quoted message is never a command) and
commits a captured command as an admitted message whose inbox row is retired,
without a queue intent. `egress::command_answers` answers it through the
producer: reply input `uuid5(<command namespace>, <Core message id>)`
registered first as the `started` mark, the handler of `egress::commands` with
Core's in-process status, caps, goals and tasks reads and changes (the
command message is the change's source message, so no `goals/sources` route is
needed), then a notice final on the route path. `/model`, `/switch` and
`/lanes` call host-tool capabilities through `egress::host_tools`; without a
gateway they answer like an adapter host without the tool, and `/lanes` is
captured only in a chat granted `orkestr.coordinator-lanes`.

### Relay and V1 outputs on the same route

| Kind | Trigger | Rendering | Delivery |
| --- | --- | --- | --- |
| `relay_working_ack` | 20 s after an owner input with no answer yet, within 300 s, from the adapter's `/activity` hints | `Received ✓, working on it` or the queued variant (en/tr/de or private config) | Plain text, no prefix, no footer |
| `relay_input_refusal` | A definite adapter intake refusal (409/422/400) or 30 min of transient failures | `The Rust runtime did not accept this message (<reason>). It was not run.` | Route `final`, prefix, no footer |
| `mark_read` | A consumed-input proof with an enabled receipt grant | Mark-read operation | Off on this host |

Operator notices (`opnotice:` host alerts), V1-native timer notices and group
pictures are produced by host tools or V1-native threads, not by the adapter
route. They stay with W3-10 and W4.

## Differential tests

Each fixture is generated by running the pinned code on synthetic inputs and
committed. Core tests load the same fixture and compare bytes. Run the
generators with `--check` against the checkout, and with
`--adapter-root /opt/orkestr-v2-wa-adapter/current` against an installed
adapter, to prove the pin.

| Fixture | Generator | Pinned code exercised | Core module |
| --- | --- | --- | --- |
| `tests/contracts/whatsapp/v1/egress/adapter_exports.json` | `gen_adapter_exports.py` | Real `Ledger.enqueue_post`, `enqueue_digest` + `Worker.finish_digest`, `enqueue_web`, `web_progress`, `complete_web`, `thread_ask_relay._adopt`, `await_internal_context`, read back through `Ledger.listing()` | `egress::adapter_exports` |
| `tests/contracts/whatsapp/v1/egress/notices.json` | `gen_notices.py` | `notices.py` tables, detection and rendering, real `Ledger.refuse` and `Ledger.continue_notice` | `egress::notices` |
| `tests/contracts/whatsapp/v1/egress/recovery.json` | `gen_recovery.py` | Real `Worker` observe tail under `foreground.drive`, `recovery.recover`, `model_recovery`, `held_carry`, `auto_steer.resolve`/`hold_expired`, `Ledger.refuse`/`continue_notice`/`expire_stale` over multi-step timelines with a stub client and clock | `egress::recovery` |
| `tests/contracts/whatsapp/v1/egress/commands.json` | `gen_commands.py` | Real command handlers with stub clients and a stub switch tool | `egress::commands` |
| `tests/contracts/whatsapp/v1/egress/answers.json` | `gen_answers.py` | Real `Worker.discover_web`, `drive_web`, `web_answer`, `thread_ask_relay.discover`, `discover_timers` and the accepted-final path of `Worker.observe`, over a scripted stub Core and an injected clock | `egress::observer::answers` |
| `tests/contracts/whatsapp/v1/egress/relay.json` | `gen_relay.mjs <legacy connectors>` | `whatsapp-scoped-group-formatting.js` and the timer header composition | `egress::relay` |
| `tests/contracts/whatsapp/v1/egress/ingress.json` | `gen_ingress.py` | Real `server.Handler.intake` (refusal order, command capture, author roles) and `participants.membership_request` | store `whatsapp::ingress`, `egress::refusals`, `egress::command_answers` |
| `tests/contracts/whatsapp/v1/egress/relay_refusals.json` | `gen_relay_refusals.mjs <legacy connectors>` | `whatsapp-scoped-relay-remote.js` refusal decision and text | `egress::refusals` |
| `tests/contracts/whatsapp/v1/rendering-baseline.json` | existing | Footers, Needs you, goals, NO_REPLY | `rendering` |
| `tests/contracts/whatsapp/v1/egress/reply_files.json` | `gen_reply_files.py` | `reply_files.split` and `prepare` with real delivery copies | `egress::reply_files` |
| `tests/contracts/whatsapp/v1/egress/relay_reply_files.json` | `gen_relay_reply_files.mjs <legacy connectors>` | `createRelayReplyFiles` poll timelines (skips, three attempts, not-sent lines) | `egress::reply_files` |
| `tests/contracts/whatsapp/v1/egress/local_reply_mirror.json` | `gen_local_reply_mirror.py` | Real `Ledger._export` → `local_reply_mirror.copy` → `Ledger.listing()` | `egress::local_reply_mirror` |
| `tests/contracts/whatsapp/v1/egress/work_notices.json` | `gen_work_notices.py` | Real `work_notices.observe`, `work_delivery.admit`, `Ledger.acknowledge`, background `Ledger.enqueue_post`, injected clock | `egress::work_notices` |
| `tests/contracts/whatsapp/v1/egress/acknowledgement.json` | `gen_acknowledgement.mjs <legacy connectors>` | `acknowledgement-language.js`, `acknowledgementActivity`, `createScopedAcknowledgements` under fake timers | `egress::acknowledgement` |

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B tests/contracts/whatsapp/v1/egress/gen_adapter_exports.py --check
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B tests/contracts/whatsapp/v1/egress/gen_notices.py --check
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B tests/contracts/whatsapp/v1/egress/gen_commands.py --check
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B tests/contracts/whatsapp/v1/egress/gen_answers.py --check
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B tests/contracts/whatsapp/v1/egress/gen_recovery.py --check
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B tests/contracts/whatsapp/v1/egress/gen_reply_files.py --check
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B tests/contracts/whatsapp/v1/egress/gen_work_notices.py --check
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B tests/contracts/whatsapp/v1/egress/gen_local_reply_mirror.py --check
node tests/contracts/whatsapp/v1/egress/gen_relay.mjs /path/to/legacy/connectors --check
node tests/contracts/whatsapp/v1/egress/gen_relay_reply_files.mjs /path/to/legacy/connectors --check
node tests/contracts/whatsapp/v1/egress/gen_acknowledgement.mjs /path/to/legacy/connectors --check
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B tests/contracts/whatsapp/v1/egress/gen_ingress.py --check
node tests/contracts/whatsapp/v1/egress/gen_relay_refusals.mjs /path/to/legacy/connectors --check
cargo test --locked -p orkestr-v2-server --lib whatsapp::egress
cargo test --locked -p orkestr-v2-store-sqlite --lib whatsapp::egress
```

`rendering` strips debug footers with `egress::relay::strip_debug_footer`,
the exact port of V1's `stripWhatsAppDebugFooter` (JS whitespace, a footer
that is the whole text, the backtracking start of a footer at the first
line); the relay fixture's strip cases also run through every `render` path
that strips.

## Parity

`core`: Core triggers, renders and queues the output. `trigger on adapter`:
Core renders the text byte for byte, but only the adapter detects the event.
`keep on adapter`: neither is in Core. `not produced live`: the live adapter
configuration never emits it. The test
`whatsapp::egress::kinds::tests::inventory_document_matches_the_registry`
keeps this table equal to the registry.

<!-- parity:start -->
| Kind | Family | Core status |
| --- | --- | --- |
| `reply_final` | reply | trigger on adapter |
| `reply_files` | reply | trigger on adapter |
| `reply_files_not_sent` | reply | keep on adapter |
| `reply_long_document` | reply | keep on adapter |
| `timer_final` | reply | trigger on adapter |
| `ledger_continuation_final` | reply | trigger on adapter |
| `digest` | reply | core |
| `post_coordinator` | mirror | core |
| `post_operator` | mirror | core |
| `post_agent` | mirror | core |
| `post_work_status` | mirror | keep on adapter |
| `web_mirror` | mirror | trigger on adapter |
| `web_answer` | mirror | trigger on adapter |
| `web_answer_noted` | mirror | trigger on adapter |
| `web_progress` | mirror | trigger on adapter |
| `thread_ask_answer` | mirror | trigger on adapter |
| `task_update` | mirror | trigger on adapter |
| `local_reply_mirror` | mirror | keep on adapter |
| `progress_note` | in-run | trigger on adapter |
| `deep_update` | in-run | keep on adapter |
| `run_question` | in-run | keep on adapter |
| `heartbeat` | in-run | trigger on adapter |
| `heartbeat_waiting` | in-run | trigger on adapter |
| `activity_running` | in-run | trigger on adapter |
| `activity_missing` | in-run | trigger on adapter |
| `work_notice` | in-run | keep on adapter |
| `first_response` | in-run | not produced live |
| `grouped_deep_quote` | in-run | not produced live |
| `refusal_notice` | notice | trigger on adapter |
| `continuation_notice` | notice | trigger on adapter |
| `cmd_help` | command | trigger on adapter |
| `cmd_status` | command | trigger on adapter |
| `cmd_model` | command | keep on adapter |
| `cmd_switch` | command | keep on adapter |
| `cmd_goal` | command | trigger on adapter |
| `cmd_tasks` | command | trigger on adapter |
| `cmd_caps` | command | trigger on adapter |
| `cmd_lanes` | command | keep on adapter |
| `relay_working_ack` | relay | keep on adapter |
| `relay_input_refusal` | relay | keep on adapter |
| `mark_read` | relay | not produced live |
<!-- parity:end -->

## Keep on adapter: reasons and plans

Every kind marked `trigger on adapter` or `keep on adapter` blocks the
switch. The reasons and plans below are the ones in
`whatsapp::egress::kinds`.

- **Accepted finals** (`reply_final`, `reply_files`, `timer_final`,
  `ledger_continuation_final`, `web_answer`, `web_answer_noted`,
  `thread_ask_answer`, `task_update`). Core has no producer on its
  accepted-result path; the adapter matches the run, applies
  `render_final` and exports. Plan: call the egress producer from the
  accepted-final transaction of a WhatsApp-sourced input in the W3-06
  sender owner, reusing `rendering::render`, `adapter_exports` and `relay`.
- **Run cadence** (`progress_note`, `web_progress`, `heartbeat`,
  `heartbeat_waiting`, `activity_running`, `activity_missing`,
  `deep_update`). The rules read adapter ledger state (quiet spells, chat
  slots, withdrawals). Plan: port `activity.py` and `deep_updates.py`
  scheduling as pure functions over Core run events, with fixtures that
  replay the adapter's clock decisions. Heartbeat and activity texts are
  already in `egress::notices`.
- **Notices** (`refusal_notice`, `continuation_notice`). The adapter's
  recovery state machine decides when an input is refused or continued.
  Plan: emit from Core's own terminal-run and continuation decisions; the
  texts are in `egress::notices`.
- **Commands** (`cmd_help`, `cmd_status`, `cmd_goal`, `cmd_tasks`,
  `cmd_caps`). Core ingress admits these as model messages. Plan: run
  `egress::commands::capture` in Core ingress before queue admission and
  answer through the producer. Route goal changes without the adapter's
  `goals/sources` call.
- **Root tools** (`cmd_model`, `cmd_switch`, `cmd_lanes`). They run the
  root-owned model-switch tool or read a root-owned lane file. Plan: expose
  them as Core host-tool or read capabilities (ADR 0003) and keep
  `egress::commands` for parsing and text.
- **`web_mirror`**. Core does not yet scan owner web and API messages per
  binding. Plan: scan the snapshot after the binding's switch sequence and
  call `adapter_exports::web_mirror`.
- **`post_work_status`, `work_notice`**. Delivery needs the relay's work
  admission and `ORKESTR_V2_WORK_RELAY_V1`. Plan: port `work_delivery.admit`
  and `work_notices._line` into the Core dispatcher.
- **`run_question`**. Questions are matched from the run journal. Plan: emit
  from Core's question event as an assistant-question pseudo post.
- **`local_reply_mirror`**. V1-local input exists only while V1 forwards it.
  Plan: retire with V1 (W3-10, W4), or port `local_reply_mirror.compose`
  if Core admits V1-local input before then.
- **`reply_files_not_sent`, `reply_long_document`**. Plan: port the not-sent
  line and retry ladder next to reply-file staging, and store the generated
  Markdown document as a Core attachment object before enqueue.
- **`relay_working_ack`, `relay_input_refusal`**. Plan: port
  `acknowledgement-language.js` and its timing over Core run state, and emit
  the refusal text from Core ingress refusals with no footer.

`first_response`, `grouped_deep_quote` and `mark_read` are not produced by the
live configuration (`legacy_companions` absent; mark-read off). A binding
whose adapter enables either must not switch.
