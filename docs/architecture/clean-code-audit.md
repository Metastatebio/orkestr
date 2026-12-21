# Clean-code audit and first W5 moves

The largest gains come from deleting an unmounted UI component, splitting the Markdown parser and timer test suites, and giving policy rules and shared desk authorization helpers clear seams. The findings support small, independently reviewable changes. A full rewrite would put tested behavior and release compatibility into the scope of every review.

## Scope and method

| Repository | Tracked snapshot |
| --- | --- |
| Product `integration` | `013cff13ff9b50b22baa69cd1b26feb5efb6cd13` |
| Host `main` | `ccfe884247d24fdf5f64e4fbac3ccd7820317066` |
| Legacy `main` | `9a721dfa55052b36f1a79f9d47a36e7e94304ee7` |

Product has 4,430 tracked files and 20 tracked top-level directories. The W5 model is 11 directories, including `.github/`. The current counts and area boundaries use the tracked-file rules in `tools/gen_code_map.py`. ADR 0001 puts the Rust server, store, contracts and runtime in `core/`, the WASM app in `ui/`, and provider isolation and MCP in `broker/`. ADRs 0002, 0005 and 0007 preserve the language, release-lock and Rust module-size constraints. The W5 trim review adds the UI workspace pointer and dependency-path issue, and found broken V1 import paths in Product tooling.

The size tables rank every tracked first-party `.rs` and `.py` file, including tests and the Product compatibility layer. There are 2,093 Rust files with 14,467 parsed function bodies and 815 Python files with 9,461. No source file failed to parse. The 51 vendored Rust files and 527 bodies are excluded from the refactor rankings. Lines are physical source lines, including blanks and comments. Function spans are inclusive from the signature to the end of the body and exclude preceding attributes or decorators. Ties use path and then start line. Rust uses `syn` and source spans for functions, methods and trait defaults. The scanner reads item blocks in `cfg_if!` and skips other macro-generated bodies, including code inside Dioxus markup. Python uses the standard-library AST for synchronous, asynchronous and nested definitions. Test scope comes from test/acceptance/fixture paths and names, Rust test attributes, and test-only modules.

The duplication scan compares Rust body token streams and Python statement ASTs with leading docstrings omitted. File pairs are then checked in source or compared byte for byte. The nesting scan counts nested control expressions in Rust and nested branch, loop, exception, match and context blocks in Python. Else-if and elif chains count as one level. Anonymous closures, Rust macro input and Python comprehensions are outside the nesting count. The dead-code scan uses whole-word and basename searches of Git-tracked text in all three trees. It counts declarations separately, then checks likely module roots, executable registration, manifests and packaging. This measures repository references. Consumer code outside the pinned trees still requires review before removing a reachable API.

## Ranked refactors

Gain measures the size of the readability improvement and how clearly a responsibility separates, on a scale of 1–5. Risk measures the verification burden, from 1 for an unmounted file or tiny private cleanup to 5 for a cross-repo or runtime cut. Sort by gain divided by risk, with ties ordered by how independently the change can be reviewed. Scores are review judgments. Size, duplication and reference counts are measured. Keep each row in its own review, with existing test names, package layouts, wire values and migrations preserved unless the row expressly requires a packaging review.

| Rank | Gain / risk | Exact scope and smallest change | Regression check |
| ---: | :---: | --- | --- |
| 1 | 5 / 1 | Delete `apps/ui/src/automatic_replies_view.rs` (121 lines). The component name occurs only at its declaration and its file is absent from both UI module roots. | Check the UI library and web binary and run the existing UI route coverage. |
| 2 | 5 / 2 | Split the inline parser in `apps/ui/src/rich_text.rs` into `apps/ui/src/rich_text/inline.rs`. Keep block dispatch and the public entry points in `rich_text.rs`. Keep URL and attachment policy unchanged. | `apps/ui/tests/rich_text.rs`. |
| 3 | 5 / 2 | Split `crates/store-sqlite/src/production_runtime/timer_window_tests.rs` and `crates/store-sqlite/src/production_runtime/timer_schedule_tests.rs` into their own case modules under the existing test roots. Separate fixtures, lifecycle cases and schedule cases. Keep case bodies and test inventory. | Compare the Cargo test list and run the two timer modules. |
| 4 | 4 / 2 | Extract the ordered suppression decision from `populate` in `crates/store-sqlite/src/ledger/task_center/signals/project.rs`. Leave evidence assembly and result projection where they are. Preserve rule ordering and owner-facing phrases. | Run `signals/tests.rs`, `signals/tests_runtime.rs` and `signals/tests_review.rs` in the same store module. |
| 5 | 4 / 2 | Extract one owner/desktop transaction helper from `crates/store-sqlite/src/conversation/conversation_resources/desktop_reservations_owner.rs` and `crates/store-sqlite/src/conversation/conversation_resources/desktop_sharing.rs`. Reuse the already identical 27-line body with its read/write flag and return type. | Run the sibling `tests_desktop_reservations.rs` and `tests_desktop_sharing.rs` suites. |
| 6 | 4 / 2 | Split the deterministic sidebar projection (`compose`, `apply_visibility`) out of `apps/server/src/conversation/sidebar_http.rs` into `apps/server/src/conversation/sidebar_http/projection.rs`. Keep async reads, V1 calls and Axum routes in the current module. | `apps/server/src/conversation/sidebar_http_tests.rs` and existing sidebar projection cases. |
| 7 | 2 / 1 | Delete the five-line `end_of_date` helper in `apps/ui/src/message_time.rs` after refreshing the zero-use check. The UI package has `publish = false`. Leave `parse` and Berlin offset behavior in place. | Run UI message-time and date-filter tests. |
| 8 | 5 / 3 | Extract one canonical origin implementation from `packaging/oss/public_origin.py` and `packaging/service/prepare.py`. Preserve the tiny offline/Docker entry point and the service staging boundary with the same shared source in both build contexts. | Run `packaging/oss/tests/test_public_origin.py`, packaging service tests and verify both staged import closures. |
| 9 | 5 / 3 | Extract the notification arm from `Channel.provider` in `provider-broker/protocol.py` into a method in the same class. Keep validation order, ignored metadata, state updates and output frame shape. | Run `provider-broker/test_protocol.py` and the broker protocol integration cases. |
| 10 | 5 / 3 | Extract initial route-to-tab and host-range selection from `apps/ui/src/workspace.rs` into pure helpers in that file. Keep signal creation and effect order in `Workspace`. | Run UI route tests and headless workspace and deep-link cases. |
| 11 | 4 / 3 | Extract the optional per-role staging work out of `prepare` in `packaging/service/selected.py` into a local function. Preserve write order, paths, receipt fields and exact file modes. | Run `packaging/service/tests/test_selected.py` and compare normalized staged inventories. This file is protected by the open stack. |
| 12 | 4 / 3 | Extract the `BrokerPrepared` acknowledgement arm in `crates/orkestr-runtime/src/execution/pump.rs` into a method on `CodexOutput`. Keep the polling order and state mutations. | Run the runtime session, tool-write and stop tests. |
| 13 | 5 / 4 | Split installed-package catalog and snapshot reading out of `provider-broker/codex_service/capability_gateway.py`. Keep the current import surface as a facade and keep process launch, dispatch and settlement there. | Run `provider-broker/test_codex_service_managed_capability_gateway.py`, `provider-broker/test_capability_dispatch_custody.py` and package closure checks. Defer while MCP and enrollment code overlaps. |
| 14 | 5 / 4 | Split the timer grant file operations from `apps/server/src/whatsapp/whatsapp_chats.rs` into `apps/server/src/whatsapp/whatsapp_chats/timer_grant.rs`. Keep validation, atomic writes and the current helper signatures. | Run its onboarding and timer-reader tests and affected WhatsApp HTTP tests. Refresh after R-J and the route cut. |
| 15 | 4 / 4 | Extract one build-time source for the identical `delivery_input.py`, `delivery_verdict.py`, `delivery_receipts.py` and `lost_inputs.py` under `capabilities/platform.delivery-slo/bin/` and `capabilities/platform.latency-report/bin/`. Stage the same bytes into each independently installed capability. | Run both capability suites and compare packaged bytes, manifests, enrollment and closure. Refresh after W1-10 and agree how the release selects the shared source. |

## Other findings

### Duplicated logic

| Concrete pair | Evidence and implication |
| --- | --- |
| `crates/store-sqlite/src/conversation/conversation_resources/desktop_reservations_owner.rs:20` and `crates/store-sqlite/src/conversation/conversation_resources/desktop_sharing.rs:73` | `owner_desk_scope` and `owner_only_scope` have identical token bodies, each 27 lines, including the owner credential check and transaction selection. |
| `apps/server/src/window_runtime/manager_admission.rs:105` and `apps/server/src/window_runtime/manager_result_release.rs:77` | Both 12-line `closed_code` bodies map the same manager closure reasons. A shared private mapper would keep the two call sites consistent. |
| `crates/orkestr-runtime/src/worker_sandbox/linux.rs:133` and `crates/orkestr-runtime/src/workspace_exec/linux.rs:223` | Both 18-line `exited` implementations are token-identical. Treat this as a process-boundary review before sharing code. |
| `packaging/oss/public_origin.py:31` and `packaging/service/prepare.py:31` | Each has a 19-line `canonical_origin` with the same Python AST. The copies are explicit in source and packaged through different entry points. |
| `provider-broker/offline_tool.py:46,61` and `provider-broker/workspace_tool.py:90,105` | `validate_result` and `validate_submission` have identical 13-line and 9-line bodies. Keep the two tool contracts distinct if sharing their validators. |
| `capabilities/platform.delivery-slo/bin/` and `capabilities/platform.latency-report/bin/` | Four whole files match byte for byte: `delivery_input.py`, `delivery_verdict.py`, `delivery_receipts.py` and `lost_inputs.py`. This includes the 97-line `audit_binding` at line 299 in both input files. |
| `capabilities/orkestr.coordinator-tools/bin/core_read.py:57,107` and `capabilities/orkestr.facts/bin/core_read.py:57,107` | Identical AST bodies for the 41-line request and 39-line page loop. The `orkestr.local-files` and `orkestr.model-switch` copies also match. Each capability needs its own declared payload and staging review before source consolidation. |

### Zero-reference code and retained candidates

| Product source | Product references beyond the declaration | Host | Legacy | Disposition |
| --- | ---: | ---: | ---: | --- |
| `apps/ui/src/automatic_replies_view.rs:7` (`AutomaticReplies` or `automatic_replies_view`) | 0 | 0 | 0 | The file is absent from the UI library and binary module roots, Cargo target paths and exact-path package registrations. Delete candidate. |
| `apps/ui/src/message_time.rs:126` (`end_of_date`) | 0 | 0 | 0 | Delete candidate for the unpublished UI crate after a refreshed consumer scan. |
| `crates/orkestr-runtime/src/execution/claude_pump/control.rs:155` (`drained_nonterminal`) | 0 | 0 | 0 | Public accessor in a published-by-default library. Review downstream API compatibility before deleting. |
| `crates/store-sqlite/src/production_runtime/inspection.rs:79` (`inspect_production_scope`) | 0 | 0 | 0 | Public diagnostic API. Keep pending consumer review. |
| `crates/store-sqlite/src/production_runtime/workspace_exec/finish.rs:6` (`finish_workspace_exec`) and `crates/store-sqlite/src/production_runtime/workspace_exec/retained_parent.rs:46` (`delegate_workspace_exec_from_parent`) | 0 each | 0 each | 0 each | Public methods on a release-sensitive interface. Keep pending consumer review. |
| `crates/store-sqlite/src/whatsapp/ingress/grants.rs:203` (`revoke_whatsapp_alias`) | 0 | 0 | 0 | Public method in a protected feature area. Recheck against the WhatsApp stack after the release. |

The symbol screen selected production functions with identifiers of at least 11 characters, plus top-level private Python definitions within that population. `Peer::from_request_parts` also had one definition and zero literal callers. Axum invokes the trait method through extractor dispatch, so it remains reachable. The Python screen produced no zero-reference hit under this method. The file-stem screen additionally checked first-party Rust and Python source paths with distinctive stems of at least 11 characters. The unmounted UI module was the sole zero-hit file. Short names, dynamic entry points and external consumers require narrower follow-up checks.

The trim-review findings are a separate set of broken entry points. Product's `scripts/diagnose-interruptions.mjs` imports the removed `packages/core/src/interruption-classifier.js`. Its Product mentions are inventory and hygiene records. Product #93 owns its deletion. `scripts/migrate-canonical-public-references.mjs`, `scripts/real-wa-e2e.mjs` and `scripts/secure-secrets-migrate-env.mjs` import missing V1 sources and have Legacy namesakes or callers, so they fail the all-repo zero-reference criterion. `scripts/bootstrap-tenant-vm.mjs` imports the missing V1 tenant bootstrap module and still has a direct Product caller in `scripts/install.sh`. Deal with that caller and its supported install behavior before retiring the script.

### Mixed responsibilities

| File | Responsibilities demonstrated in source |
| --- | --- |
| `apps/server/src/conversation/sidebar_http.rs` (846 lines) | Router and error mapping (22–79), deterministic projection and visibility (163–407), async Core/V1 assembly (409–617), then read/visibility/lineage and V1 handlers (619 onward). |
| `apps/server/src/whatsapp/whatsapp_chats.rs` (1,081 lines) | Configuration and admission (105–285), request bodies and prompt/rule text (291–478), file-backed timer grants (480–556), then adapter calls and group delegation (660–854). |
| `provider-broker/codex_service/capability_gateway.py` (1,959 lines) | Tool schema and Core HTTP (161–401), package custody and snapshots (429–707), schema validation (709–834), process and systemd lifecycle (846–1289), and gateway dispatch, recovery and settlement (1425–1825). |
| `provider-broker/protocol.py` (1,041 lines) | Rollout and model metadata (113–296), frame encoding and decoding (406–438), client phase tracking (519–647), provider notification, responses and turn state (808–1041). |
| `packaging/service/selected.py` (566 lines) | Paired-artifact input validation (61), managed and optional runtime selection (100–239), file staging and manifest/receipt preparation (240 onward). Keep the existing output boundary intact when splitting. |

### Inconsistent naming

- The store uses `tests_desktop_reservations.rs` in `crates/store-sqlite/src/conversation/conversation_resources/` and `timer_window_tests.rs` in `crates/store-sqlite/src/production_runtime/`. The mixed prefix and suffix conventions make sibling suites harder to find. Prefer the existing convention of the receiving module when splitting and keep Cargo test identifiers stable.
- The identical owner transaction sits behind `owner_desk_scope` and `owner_only_scope`. Use a single private name that identifies the owner and transaction scope as part of the extraction.
- `BrokerChannel::receive` in `crates/orkestr-runtime/src/broker/channel.rs:329` and `ClaudeChannel::receive` in `crates/orkestr-runtime/src/broker/claude.rs:115` use the same receive terminology. The matching Python provider-facing methods are `Channel.provider` in `provider-broker/protocol.py:808` and `ClaudeChannel._provider` in `provider-broker/claude_protocol.py:192`. Clarify the notification/response distinction when extracting Python helpers. Preserve dispatch and protocol identifiers.

### Test files relative to their production peers

A ratio compares the identified peer file only. Scenario suites often cover neighboring helpers and assembly, so a high ratio does not imply redundant coverage.

| Test file | Production peer | Lines and ratio |
| --- | --- | ---: |
| `crates/store-sqlite/src/production_runtime/timer_schedule_tests.rs` | `crates/store-sqlite/src/production_runtime/timer_schedule.rs` | 820 / 86 = 9.53× |
| `crates/store-sqlite/src/production_runtime/timer_window_tests.rs` | `crates/store-sqlite/src/production_runtime/timer_window.rs` | 1,020 / 111 = 9.19× |
| `apps/server/src/ledger/ledger_coordinator_http_tests.rs` | `apps/server/src/ledger/ledger_coordinator_http.rs` | 575 / 101 = 5.69× |
| `apps/server/src/desktop/desktop_sharing_http_tests.rs` | `apps/server/src/desktop/desktop_sharing_http.rs` | 262 / 54 = 4.85× |
| `apps/server/src/desktop/desktop_proxy_http_tests.rs` | `apps/server/src/desktop/desktop_proxy_http.rs` | 1,065 / 545 = 1.95× |
| `compat/v1_runtime/tests/test_ledger_indexes.py` | `compat/v1_runtime/ledger_indexes.py` | 304 / 27 = 11.26× |
| `packaging/oss/tests/test_public_origin.py` | `packaging/oss/public_origin.py` | 315 / 70 = 4.50× |
| `compat/v1_runtime/tests/test_goals_footer.py` | `compat/v1_runtime/goals_footer.py` | 346 / 97 = 3.57× |
| `tools/tests/test_desktop_credential.py` | `tools/desktop_credential.py` | 329 / 155 = 2.12× |
| `tools/tests/test_native_attach.py` | `tools/native_attach.py` | 927 / 598 = 1.55× |

The two store timer suites are explicitly wired with `#[path]`. Split by scenario and lift repeated fixture setup before considering any coverage changes. Several Python suites deliberately cover installation and process behavior beyond their entry module. Keep those cases with their supported entry points.

### Deep nesting

The deepest first-party production bodies are shown below. The line in parentheses lies on a deepest control-flow path. This omits the internal nesting in macro invocations.

| Language | Depth | Function | Source |
| --- | ---: | --- | --- |
| Rust | 6 | `ConfiguredExecution::drive_parallel` | `apps/server/src/owned_execution/deep_slots.rs:517` (600) |
| Rust | 6 | `ClaudeOutput::poll_inner` | `crates/orkestr-runtime/src/execution/claude_pump.rs:38` (126) |
| Rust | 6 | `Reader::read` | `apps/ui/src/accepted_payloads_view.rs:154` (174) |
| Rust | 6 | `references` | `apps/ui/src/message_file_refs.rs:79` (95) |
| Rust | 5 | `Store::reattach_terminal_supervisor_diagnosed` | `crates/store-sqlite/src/production_runtime/terminal_restart.rs:146` (389) |
| Rust | 5 | `Scanner::sample` | `apps/server/src/status/host_metrics/consumers.rs:342` (504) |
| Rust | 5 | `ConfiguredExecution::drive_claude_capability` | `apps/server/src/owned_execution/claude.rs:82` (237) |
| Rust | 5 | `Notifier::round_with_clock` | `apps/server/src/push/push_notify.rs:241` (411) |
| Python | 8 | `main` | `provider-broker/codex_service/desk_anchor.py:43` (110) |
| Python | 7 | `main` | `provider-broker/codex_service/workspace_anchor.py:49` (133) |
| Python | 7 | `close` | `provider-broker/codex_service/manager_shutdown.py:12` (59) |
| Python | 7 | `Pump.run` | `provider-broker/transport.py:290` (342) |
| Python | 7 | `serve` | `local-install/launcher.py:54` (97) |
| Python | 7 | `OwnedProvider.exchange` | `provider-broker/isolation/launch.py:70` (114) |
| Python | 7 | `relay` | `provider-broker/isolation/supervisor.py:41` (76) |
| Python | 6 | `PostPolicy.prepare` | `capabilities/platform.owner-notify/bin/post_policy.py:342` (388) |

In the Rust signal projector, the suppression decision is long because it encodes precedence. The equivalent syntactic count before flattening the else-if chain was 11 at line 146. In the broker provider parser the same distinction yields 5 after flattening an unnormalized depth of 10. Separate those policy or dispatch stages without changing their order.

## Size rankings

Each table contains 30 entries. Files with embedded tests stay in the module category, and individually recognized test functions appear as tests.

### Largest Rust files

| Rank | Lines | Scope | Source |
| ---: | ---: | --- | --- |
| 1 | 2,023 | Test | `crates/store-sqlite/src/capability/capability_registry/invocation_tests.rs` |
| 2 | 1,756 | Test | `crates/store-sqlite/src/capability/capability_registry/tests.rs` |
| 3 | 1,523 | Test | `crates/store-sqlite/src/production_runtime/execution_window/parallel_deep_tests.rs` |
| 4 | 1,307 | Test | `crates/store-sqlite/src/production_runtime/agent_timers/tests.rs` |
| 5 | 1,193 | Test | `apps/server/src/conversation/sidebar_http_tests.rs` |
| 6 | 1,081 | Module | `apps/server/src/whatsapp/whatsapp_chats.rs` |
| 7 | 1,065 | Test | `apps/server/src/desktop/desktop_proxy_http_tests.rs` |
| 8 | 1,057 | Test | `crates/store-sqlite/src/capability/capability_registry/runner/tests.rs` |
| 9 | 1,056 | Test | `apps/server/src/capability/google_connect/tests.rs` |
| 10 | 1,020 | Test | `crates/store-sqlite/src/production_runtime/timer_window_tests.rs` |
| 11 | 1,002 | Test | `crates/store-sqlite/src/production_runtime/local_files/tests.rs` |
| 12 | 988 | Module | `crates/store-sqlite/src/capability/capability_registry/read/mod.rs` |
| 13 | 972 | Test | `crates/store-sqlite/src/history_import/timers/tests.rs` |
| 14 | 948 | Test | `crates/store-sqlite/src/whatsapp/ingress/tests.rs` |
| 15 | 908 | Module | `apps/server/src/capability/capability_registry_http/dispatch.rs` |
| 16 | 907 | Module | `crates/store-sqlite/src/capability/capability_registry/lifecycle.rs` |
| 17 | 897 | Module | `crates/store-sqlite/src/access/restricted.rs` |
| 18 | 888 | Module | `apps/server/src/lib.rs` |
| 19 | 878 | Test | `crates/store-sqlite/src/production_runtime/execution_window/bounded_fast_tests.rs` |
| 20 | 875 | Module | `apps/server/src/http/credentials_http/openbao.rs` |
| 21 | 846 | Module | `apps/server/src/conversation/sidebar_http.rs` |
| 22 | 821 | Module | `apps/server/src/capability/google_connect/mod.rs` |
| 23 | 820 | Test | `crates/store-sqlite/src/production_runtime/timer_schedule_tests.rs` |
| 24 | 811 | Module | `apps/server/src/conversation/sidebar_v1.rs` |
| 25 | 787 | Module | `apps/ui/src/rich_text.rs` |
| 26 | 765 | Test | `crates/store-sqlite/src/access/vault/tests.rs` |
| 27 | 749 | Test | `apps/server/src/http/credentials_http/tests.rs` |
| 28 | 746 | Test | `crates/orkestr-runtime/src/execution/session_tests.rs` |
| 29 | 741 | Module | `apps/server/src/message/message_attachments.rs` |
| 30 | 741 | Test | `crates/store-sqlite/src/conversation/conversation_resources/tests_desktop_reservations.rs` |

### Largest Rust functions

| Rank | Lines | Scope | Function | Source |
| ---: | ---: | --- | --- | --- |
| 1 | 767 | Test | `capability_registry_read_routes_obey_receipt_scope_and_revocation` | `crates/store-sqlite/src/capability/capability_registry/invocation_tests.rs:344` |
| 2 | 612 | Test | `exercise` | `crates/orkestr-runtime/src/execution/session_tests.rs:9` |
| 3 | 476 | Test | `tests::private_http_dispatch_rejects_mixed_stale_or_revoked_authority` | `apps/server/src/capability/capability_registry_http/dispatch.rs:432` |
| 4 | 409 | Module | `Workspace` | `apps/ui/src/workspace.rs:21` |
| 5 | 406 | Module | `AcceptedReplies` | `apps/ui/src/accepted_results_view.rs:33` |
| 6 | 402 | Test | `calendar_timer_lifecycle_policy_silence_digest_and_triggers` | `apps/server/src/timer/timer_http/calendar_tests.rs:9` |
| 7 | 372 | Module | `serve` | `apps/server/src/main.rs:110` |
| 8 | 357 | Test | `populated_payload_prefix_upgrade_preserves_all_rows_and_foreign_links` | `crates/store-sqlite/src/sqlite/preflight/tests/upgrade.rs:4` |
| 9 | 342 | Module | `downgrade_empty` | `crates/store-sqlite/src/history_import/timers/scan_action/migration_fixture.rs:140` |
| 10 | 328 | Test | `dispatch_after_handoff` | `crates/store-sqlite/src/production_runtime/execution_window/provider_handoff_dispatch_tests.rs:14` |
| 11 | 324 | Module | `ConfiguredExecution::drive_session` | `apps/server/src/owned_execution/session.rs:92` |
| 12 | 315 | Test | `exercise` | `crates/orkestr-runtime/src/execution/tests.rs:41` |
| 13 | 311 | Module | `Store::consume_execution` | `crates/store-sqlite/src/production_runtime/dispatch.rs:20` |
| 14 | 306 | Module | `Conversation` | `apps/ui/src/views.rs:123` |
| 15 | 301 | Module | `App` | `apps/ui/src/main.rs:161` |
| 16 | 290 | Test | `exercise_with` | `crates/orkestr-runtime/src/execution/claude_tests.rs:18` |
| 17 | 290 | Test | `list_hash_and_write_round_trip_bound_to_the_request` | `crates/store-sqlite/src/production_runtime/local_files/tests.rs:232` |
| 18 | 288 | Test | `owner_goal_authoring_is_scoped_bounded_idempotent_and_authoritative` | `apps/server/src/ledger/ledger_owner_goals_http_tests.rs:5` |
| 19 | 288 | Module | `CredentialForm` | `apps/ui/src/credentials_view/form.rs:31` |
| 20 | 285 | Module | `AttachTools` | `apps/ui/src/composer_tools.rs:222` |
| 21 | 281 | Module | `events` | `crates/store-sqlite/src/runtime_support/replay.rs:3` |
| 22 | 277 | Module | `ConversationSidebar` | `apps/ui/src/conversation_sidebar.rs:104` |
| 23 | 275 | Test | `confirmed_idle_setup_gets_one_new_reservation_only_in_a_proven_successor_window` | `crates/store-sqlite/src/production_runtime/execution_window/confirmed_resume_tests.rs:6` |
| 24 | 271 | Module | `ConfiguredExecution::drive_fast_metered` | `apps/server/src/owned_execution/fast_session.rs:37` |
| 25 | 271 | Test | `resume_case` | `crates/store-sqlite/src/production_runtime/execution_window/role_resume_tests.rs:70` |
| 26 | 270 | Test | `thread_timers_import_list_enable_fire_once_and_relay_listing` | `apps/server/src/timer/timer_http/conversation_tests.rs:20` |
| 27 | 261 | Test | `grant_auth_refusals_and_owner_views` | `apps/server/src/task/thread_asks_http_tests.rs:6` |
| 28 | 261 | Module | `plan_in` | `crates/store-sqlite/src/production_runtime/execution_window/stranded_plan.rs:4` |
| 29 | 261 | Test | `whatsapp_ingress_fifo_preserves_members_quotes_and_owner_edits_after_restart` | `crates/store-sqlite/src/whatsapp/ingress/tests.rs:267` |
| 30 | 260 | Test | `actual_1gb_http_backup_restore_and_provider_reconstruction` | `apps/server/src/message/encrypted_upload_http/tests/large_acceptance.rs:114` |

### Largest Python files

| Rank | Lines | Scope | Source |
| ---: | ---: | --- | --- |
| 1 | 1,959 | Module | `provider-broker/codex_service/capability_gateway.py` |
| 2 | 1,742 | Module | `compat/v1_runtime/worker.py` |
| 3 | 1,307 | Test | `provider-broker/test_codex_service_managed_capability_gateway.py` |
| 4 | 1,145 | Test | `capabilities/connector.files/tests/test_connector_files.py` |
| 5 | 1,134 | Module | `compat/v1_runtime/ledger.py` |
| 6 | 1,041 | Module | `provider-broker/protocol.py` |
| 7 | 981 | Test | `capabilities/platform.timer-change-trigger/test_timer_change_trigger.py` |
| 8 | 944 | Test | `compat/v1_runtime/tests/test_p0_recovery.py` |
| 9 | 927 | Test | `tools/tests/test_native_attach.py` |
| 10 | 869 | Test | `capabilities/orkestr.git-tool/src/test_orkestr_git.py` |
| 11 | 862 | Test | `capabilities/linkedin.connect-claim/tests/test_orkestr_linkedin_connect_claim.py` |
| 12 | 706 | Test | `capabilities/tests/test_w1_11e_rewrites.py` |
| 13 | 693 | Test | `tools/tests/test_ledger_tool.py` |
| 14 | 671 | Module | `capabilities/platform.owner-notify/bin/router.py` |
| 15 | 662 | Module | `compat/v1_runtime/rust_client.py` |
| 16 | 658 | Test | `provider-broker/test_codex_service_windows.py` |
| 17 | 653 | Test | `compat/v1_runtime/tests/test_rust_client.py` |
| 18 | 652 | Test | `packaging/service/tests/test_selected.py` |
| 19 | 624 | Module | `provider-broker/codex_service/manager.py` |
| 20 | 604 | Test | `provider-broker/test_capability_dispatch_custody.py` |
| 21 | 602 | Module | `capabilities/platform.owner-notify/bin/post_policy.py` |
| 22 | 598 | Module | `tools/native_attach.py` |
| 23 | 587 | Test | `compat/v1_runtime/tests/test_worker.py` |
| 24 | 575 | Module | `tools/desktop_control.py` |
| 25 | 569 | Test | `compat/v1_runtime/tests/test_auto_steer.py` |
| 26 | 566 | Module | `packaging/service/selected.py` |
| 27 | 566 | Test | `provider-broker/test_codex_service_managed_provider_login.py` |
| 28 | 559 | Test | `packaging/oss/tests/test_accept_candidate.py` |
| 29 | 557 | Module | `compat/v1_runtime/recovery.py` |
| 30 | 545 | Module | `provider-broker/codex_service/package.py` |

### Largest Python functions

| Rank | Lines | Scope | Function | Source |
| ---: | ---: | --- | --- | --- |
| 1 | 339 | Module | `main` | `packaging/oss/fresh_install.py:18` |
| 2 | 309 | Module | `prepare` | `packaging/service/selected.py:240` |
| 3 | 234 | Module | `Channel.provider` | `provider-broker/protocol.py:808` |
| 4 | 222 | Module | `Package._bind` | `provider-broker/codex_service/package.py:195` |
| 5 | 180 | Module | `ClaudeChannel._provider` | `provider-broker/claude_protocol.py:192` |
| 6 | 174 | Module | `RustSession._wire` | `compat/v1_runtime/rust_client.py:165` |
| 7 | 174 | Test | `run` | `tests/service_roles_http.py:89` |
| 8 | 169 | Module | `main` | `provider-broker/codex_service/workspace_anchor.py:49` |
| 9 | 165 | Test | `main` | `acceptance/browser/worker-fixture.py:14` |
| 10 | 163 | Module | `Worker.observe` | `compat/v1_runtime/worker.py:967` |
| 11 | 161 | Module | `Launcher.launch` | `provider-broker/codex_service/launch.py:78` |
| 12 | 153 | Module | `Router.enqueue` | `capabilities/platform.owner-notify/bin/router.py:327` |
| 13 | 152 | Test | `run` | `tests/service_parallel_deep_http.py:59` |
| 14 | 151 | Test | `main` | `tests/worker_tool_peer.py:24` |
| 15 | 143 | Test | `run_case` | `tests/managed_workspace_anchor_linux.py:78` |
| 16 | 142 | Module | `Manager.dispatch` | `provider-broker/codex_service/manager.py:220` |
| 17 | 135 | Module | `decode` | `provider-broker/codex_service/contract.py:68` |
| 18 | 135 | Test | `main` | `tests/worker_continuation_peer.py:13` |
| 19 | 129 | Module | `Channel.client` | `provider-broker/protocol.py:519` |
| 20 | 129 | Test | `main` | `tests/worker_task_peer.py:13` |
| 21 | 128 | Module | `main` | `capabilities/desk/browser-desk/page.qa/install_host.py:152` |
| 22 | 127 | Test | `main` | `tests/worker_retirement_peer.py:13` |
| 23 | 119 | Test | `main` | `tests/worker_execution_peer.py:13` |
| 24 | 118 | Test | `DispatchGatewayTests.test_carried_owner_spool_settles_only_after_real_gateway_receipt` | `provider-broker/test_capability_dispatch_custody.py:461` |
| 25 | 116 | Test | `ServerTests.owned_case` | `provider-broker/test_server.py:50` |
| 26 | 115 | Test | `main` | `tests/timer_lifecycle_http.py:300` |
| 27 | 111 | Module | `observe` | `compat/v1_runtime/activity.py:252` |
| 28 | 109 | Module | `prepare` | `scripts/backup-sqlite-snapshots.py:128` |
| 29 | 108 | Module | `PostPolicy.prepare` | `capabilities/platform.owner-notify/bin/post_policy.py:342` |
| 30 | 108 | Module | `prepare` | `packaging/selected_codex_roles.py:26` |

## W5 branches and release gates

The first step uses the documentation portion of W5-08 because it fits the target layout and avoids the release-owned paths. The current top-level count stays at 20. Both Product moves remain drafts until the coordinator authorizes them after W1-10, R-I and R-J. The Host and Legacy checkouts were read-only inputs. No installation, publication or schema-change command ran.

| Order | Draft PR and comparison | Content |
| ---: | --- | --- |
| 1 | [Product #107](https://github.com/Metastatebio/orkestr/pull/107), `integration ← ws/clean-w5-prompt-map` | `docs/operations/agent-prompt-map.md → docs/architecture/agent-prompt-map.md`. The relative links still resolve. |
| 2 | [Product #108](https://github.com/Metastatebio/orkestr/pull/108), `ws/clean-w5-prompt-map ← ws/clean-w5-setup-specs` | Move `manifest-v1.md`, `phase-b-wizard-and-fitness-store.md` and `whatsapp-and-provider-feasibility.md` from `docs/setups/` to `docs/spec/`. Update the three path references in the backlog document. This document is also in the separate archive PR #94. When #94 lands, drop the path-edit hunk on rebase and retain the three file moves. Retarget to `integration` once the parent lands. |

The full Git diffs for open W1-10, MCP and WhatsApp work covered #10, #63, #74, #75, #76, #77, #78, #80, #81, #83, #84, #85, #86, #87, #88, #89, #90, #91 and #92. Fetching the pull refs and diffing each from its actual base also covered PRs whose GitHub listing stopped at 100 changed files. The protected union contained 690 paths. Comparing both sides of each rename and each edited path yielded zero overlap on both drafts. The release guard was rechecked after the drafts opened and the protected heads were unchanged.

Git diff evidence for #107, from `git diff -M --stat --summary origin/integration ws/clean-w5-prompt-map`:

```text
 docs/{operations => architecture}/agent-prompt-map.md | 0
 1 file changed, 0 insertions(+), 0 deletions(-)
 rename docs/{operations => architecture}/agent-prompt-map.md (100%)
```

Git diff evidence for #108, from `git diff -M --stat --summary ws/clean-w5-prompt-map ws/clean-w5-setup-specs`:

```text
 docs/setups/backlog-reconciliation-2026-10-11.md           | 6 +++---
 docs/{setups => spec}/manifest-v1.md                       | 0
 docs/{setups => spec}/phase-b-wizard-and-fitness-store.md  | 0
 docs/{setups => spec}/whatsapp-and-provider-feasibility.md | 0
 4 files changed, 3 insertions(+), 3 deletions(-)
 rename docs/{setups => spec}/manifest-v1.md (100%)
 rename docs/{setups => spec}/phase-b-wizard-and-fitness-store.md (100%)
 rename docs/{setups => spec}/whatsapp-and-provider-feasibility.md (100%)
```

All four renames have matching Git blob IDs. The other changes are three path substitutions in one Markdown file. At the pinned base and on each draft head, `nice -n 15 cargo +1.99.1 test --offline --locked -j3 -p orkestr-v2-mail-reader` built the crate and passed 46 unit tests and five integration tests. Each draft passed `git diff --check`, the relocation/link check, `tools/gen_code_map.py --check`, `tools/check_readmes.py`, `tools/ci_hygiene.py` and `tools/ci_rust_module_size.py`. The code map output is identical on each move because the source and destination count in the same area. Redacted Gitleaks passed on both commit ranges and the full relocated document blobs. There were zero exact-path consumers of the four moved docs in Host, Product packaging or Product workflows. Legacy results were historical records and V1 documentation references within Legacy.

The audit draft adds one tracked Markdown file. The generator counts it in `docs/architecture/map/docs.md`, which is protected by #76, #77, #78, #84 and #87 among others. This draft carries the report alone. Before approval, refresh against the post-release integration tree, stage the report and run `python3 -I -S -B tools/gen_code_map.py` followed by `--check` to commit the updated docs count. The current standalone draft is expected to flag that single stale page.

### After W1-10, R-I and R-J

The coordinator controls merge order. Apply the W5 plan's W4-09 and install/rollback gates where they govern a later move. Resolve archived evidence with the trim PRs and retain the W2-10 receipt and pin checks from the trim review.

| Step | Current collision and required handoff |
| --- | --- |
| W5-11 source grouping and W5-01 `core/` | `apps/server/Cargo.toml`, server/SQLite source, `Cargo.lock`, the map index and Rust area pages intersect the protected set. Group Rust modules first, preserving test visibility and the size ratchet. Move the Cargo workspace, server, crates and vendor closure together. Give `apps/ui/Cargo.toml` an explicit `package.workspace` pointer and update relative dependency paths while UI is still outside `core/`. Recheck Cargo metadata, package versions, vendor closure and SQL migration blob IDs. |
| W5-02 `ui/` | The move needs `docs/architecture/MAP.md`, the apps map page and `.github/workflows/v2-browser.yml`, all protected. Update both Cargo and browser/Docker source paths, keep artifact destinations stable, and compare the normalized WASM and asset inventory. |
| W5-03 `broker/` and W5-04 compat | The protected set includes broker capability gateway/dispatch, qualification code, package closure inputs, compatibility files and generated map pages. Refresh against the landed MCP and WhatsApp heads. Keep installed entry points and module names. Compare selected-service, isolation and continuation payloads. |
| W5-05 recipes, skills, CLIs | Removing top-level areas touches the protected map index and capability counts. Repoint the job-tracker rule file known to `crates/mail-reader/src/rules.rs`, `migration/thread_timers.py`, `scripts/jobs-fit-agent-codex.mjs`, and the documented desktop skill consumers. Keep installed CLI and skill entry names and compare packaged closure and help output. |
| W5-06/07 release and distribution | Protected packaging, migration and generated map files overlap the intended prefixes. Update source selectors with the Host handoff. Compare payloads and rehearse install, uninstall and rollback with the last accepted lock. |
| Remaining W5-08 and W5-09/10 | Browser/workflow selectors and generated counts overlap current PRs, including `ci/headless-mcp-oauth.mjs` and the hygiene allowlist. Move fixtures and CI suites after refreshing exact selectors. Keep check names and the test inventory, then remove only obsolete exceptions. |

### Host and packaging path handoff for the deferred moves

The executed documentation moves require zero Host, packaging or workflow edits. The following inventory covers the deferred Core/UI/broker workspace reads and the subsequent packaging/producer relocation on the pinned snapshots. Update source paths and trusted source-layout selectors with the matching Product move. Keep Debian installation paths, staged pair names, installed unit paths and immutable historical receipts. Some selected tests intentionally contain old-layout fixtures. Leave those fixtures intact when they represent pinned historical inputs and adjust the current-layout expectations with the new source selector.

- **Host build and public UI:** `deployments/rust-beta3/build-pair.py`, `deployments/rust-beta3/locked_ui_deps.py`, `deployments/rust-beta3/ci_pair_import.py`, `deployments/rust-beta3/train/public_ui.py`, `host/rust-build-capacity/v2_cargo.py`, `host/rust-build-capacity/v2_cargo_remote.py`, `host/rust-build-capacity/target_prune.py` and `.github/workflows/tests.yml`. Repoint manifests, WASM/dependency lock discovery, build cwd/target paths and CI cache keys consistently.
- **Host train, closure and prepare:** `deployments/rust-beta3/stage-beta3.py`, `deployments/rust-beta3/closure-tools/selected_closure.py`, `deployments/rust-beta3/train/orkestr-v2-train.py`, `deployments/rust-beta3/train/locked_packages.py`, `deployments/rust-beta3/train/unit_identity.py`, `deployments/rust-beta3/train/qualification_workflows.py`, `deployments/rust-beta3/train/qualification_fixture_wrapper.py`, `deployments/rust-beta3/train/schema_down.py`, `deployments/rust-beta3/train/runtime_config.py`, `deployments/rust-beta3/train/timer_handoff_reference.py`, and `host/release-prep/usr/local/libexec/orkestr-v2-release-prep/release_prep.py`. Repoint migration-source and package selection, broker and selected-service input inventory, and version/workspace discovery. Keep rollback selection of old layouts working.
- **Product packaging and producer:** `packaging/release/produce_product_debs.py` reads `checkout/Cargo.toml`. `packaging/candidate/build_pair.py`, `packaging/desktop/build_bundle.py`, `packaging/oss/build.py` and `packaging/oss/Dockerfile` build against the current workspace layout. `packaging/oss/dependency_inputs.py` and `packaging/oss/runtime_source.py` record Cargo files and crate/vendor paths. `packaging/service/build_debs.py`, `packaging/service/manager_source.py`, `packaging/selected_codex.py` and `packaging/selected_codex_roles.py` consume broker or Cargo source. Follow through `packaging/service/closure.py` and `packaging/service/artifact_boundary.py` for the resulting files and package closure. Review `.github/workflows/release-debs.yml` for the entry point when moving the producer itself, and `.github/workflows/v2-image.yml`, `.github/workflows/v2-publish.yml`, `.github/workflows/v2-rust.yml`, `.github/workflows/v2-browser.yml` and `.github/workflows/ci.yml` for manifests, contexts, trigger paths, dependency detection and Cargo caches.
- **Review before approval:** rebuild against the same source inputs across layouts. Compare native/WASM and installed manifests after normalizing permitted build-path metadata. Check migration blob IDs and restore against the previous lock. Keep installer and rollback tests for both layouts. The current Local/Host selector baseline is versioned by the commits above, so rescan on the post-release heads before changing these paths.

The following file and line indexes include direct literal matches in scripts, CI, docs and tests, plus packaging entry points encountered on the source-closure review. The references in docs and historic fixtures are included for triage where a live reader and an old-layout example share the same spelling.

### Host references for Core, UI and broker

| File | Matched lines or dependency |
| --- | --- |
| `.github/workflows/tests.yml` | 87, 88, 89, 92, 93, 94, 125, 128 |
| `deployments/desk-login/tests/age_vectors.mjs` | 1 |
| `deployments/rust-beta3/build-pair.py` | 54, 57, 76, 82, 83, 85, 129 |
| `deployments/rust-beta3/ci_pair_import.py` | 249, 279, 285, 340 |
| `deployments/rust-beta3/closure-tools/selected_closure.py` | 220, 229 |
| `deployments/rust-beta3/deploy-wa-adapter.py` | 28 |
| `deployments/rust-beta3/locked_ui_deps.py` | 13, 36 |
| `deployments/rust-beta3/stage-beta3.py` | 69, 444, 621 |
| `deployments/rust-beta3/train/locked_packages.py` | 19, 329, 330, 347, 348, 394 |
| `deployments/rust-beta3/train/orkestr-v2-train.py` | 266, 267, 305, 1102, 2348, 2350, 2351, 3250 |
| `deployments/rust-beta3/train/public_ui.py` | 111, 112 |
| `deployments/rust-beta3/train/qualification_fixture_wrapper.py` | 82 |
| `deployments/rust-beta3/train/qualification_workflows.py` | 131, 255, 309 |
| `deployments/rust-beta3/train/qualify_fast_peer_workflow.py` | 16 |
| `deployments/rust-beta3/train/release_lock_train.py` | 175 |
| `deployments/rust-beta3/train/restart_baseline.py` | 291, 322 |
| `deployments/rust-beta3/train/runtime_config.py` | 149, 150 |
| `deployments/rust-beta3/train/schema_down.py` | 18, 23, 28, 35, 43, 49, 54, 59, 63, 74, 1987, 1988 |
| `deployments/rust-beta3/train/service_consumer_pins.py` | 153 |
| `deployments/rust-beta3/train/timer_handoff_reference.py` | 104, 219 |
| `deployments/rust-beta3/train/unit_identity.py` | 170, 171 |
| `deployments/rust-beta3/train/workspace_fixture_diagnostics.py` | 110 |
| `docs/v1-public-ui-cli-hard-switch.md` | 62 |
| `host/bio-guard/orkestr-bio-guard` | 200 |
| `host/caddy/connect-orkestr-de/README.md` | 9 |
| `host/capabilities/model-switch/orkestr-model-switch` | 109 |
| `host/desks/core-routing/README.md` | 179 |
| `host/git-tool/test_orkestr_git.py` | 290 |
| `host/release-prep/usr/local/libexec/orkestr-v2-release-prep/release_prep.py` | 100, 101, 102, 641, 1010, 1172, 1210, 1211 |
| `host/resource-governor/README.md` | 28 |
| `host/rust-build-capacity/README.md` | 97 |
| `host/rust-build-capacity/target_prune.py` | 80 |
| `host/rust-build-capacity/test_remote.py` | 43, 45, 46 |
| `host/rust-build-capacity/test_target_prune.py` | 32 |
| `host/rust-build-capacity/v2_cargo.py` | 126, 129 |
| `host/rust-build-capacity/v2_cargo_remote.py` | 126, 139, 140, 144, 145 |
| `host/service-keys/renew-service-keys.py` | 78 |
| `host/supervision/root-requests/qualify_managed_intake_http.py` | 47 |
| `host/timer-change-trigger/README.md` | 122 |
| `tests/test_activation_source_preflight.py` | 22, 24, 95, 122, 124 |
| `tests/test_checkpoint_rollout.py` | 97, 99, 1526, 1964, 3724, 3726 |
| `tests/test_locked_train_recovery.py` | 881 |
| `tests/test_public_ui_publication.py` | 41, 43, 44, 48 |
| `tests/test_release_source_layout.py` | 34, 102, 119 |
| `tests/test_train_auth_readiness.py` | 4, 188, 190, 341, 416, 417 |

### Product packaging and workflow references

| File | Matched lines or dependency |
| --- | --- |
| `.github/dependency-required-checks.json` | 15 |
| `.github/workflows/ci.yml` | 233 |
| `.github/workflows/release-debs.yml` | Release/closure entry point |
| `.github/workflows/v2-browser.yml` | 6, 80, 83, 87, 89, 91, 110 |
| `.github/workflows/v2-image.yml` | 10, 95, 123, 137, 235, 259, 260, 360, 388, 402, 500, 524, 525 |
| `.github/workflows/v2-publish.yml` | 28, 76 |
| `.github/workflows/v2-rust.yml` | 6, 9, 123, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140, 141, 142, 143, 146, 147, 148, 149, 150, 153, 154, 155, 156, 157, 158, 161, 164, 165, 166, 167, 168, 169, 170, 171, 172, 173, 174, 177, 291, 522, 532, 534, 536, 537, 538, 541 |
| `packaging/candidate/build_pair.py` | 47 |
| `packaging/candidate/receipt.py` | 52, 87 |
| `packaging/candidate/tests/test_beta_receipt.py` | 23 |
| `packaging/candidate/tests/test_candidate.py` | 177 |
| `packaging/desktop/build_bundle.py` | 47 |
| `packaging/oss/Dockerfile` | 57, 70, 71, 73 |
| `packaging/oss/build.py` | 27, 38 |
| `packaging/oss/dependency_inputs.py` | 24, 32, 33, 39 |
| `packaging/oss/publish_tags.py` | 31 |
| `packaging/oss/runtime_source.py` | 16, 19 |
| `packaging/oss/tests/test_bootstrap.py` | 190, 193 |
| `packaging/oss/tests/test_dependency_inputs.py` | 20, 22, 23, 52, 53, 87, 91, 93, 94, 97, 98 |
| `packaging/oss/tests/test_public_origin.py` | 300 |
| `packaging/release/capability_packages.py` | 227 |
| `packaging/release/produce_product_debs.py` | 125 |
| `packaging/release/test_capability_packages.py` | 249 |
| `packaging/selected_codex.py` | 12, 97 |
| `packaging/selected_codex_roles.py` | 87 |
| `packaging/service/PAIR-BUILD.md` | 59 |
| `packaging/service/README.md` | 17 |
| `packaging/service/artifact_boundary.py` | Release/closure entry point |
| `packaging/service/build_debs.py` | 32, 365, 416, 417 |
| `packaging/service/closure.py` | Release/closure entry point |
| `packaging/service/manager_source.py` | 34, 36 |
| `packaging/service/tests/test_deb.py` | 165, 167, 211 |
| `packaging/service/tests/test_timer_grant_selection.py` | 39 |

### Host references for the later packaging and distribution move

| File | Matched lines or dependency |
| --- | --- |
| `.github/workflows/private-train-helpers.yml` | 41, 94 |
| `.github/workflows/tests.yml` | 75, 76, 77 |
| `deployments/rust-beta3/CAPABILITY-HARD-SWITCH.md` | 377, 379, 389 |
| `deployments/rust-beta3/build-pair.py` | 113 |
| `deployments/rust-beta3/ci_pair_import.py` | 283 |
| `deployments/rust-beta3/stage-beta3.py` | 73, 579, 589 |
| `deployments/rust-beta3/train/capability_cutover_plan.py` | 214 |
| `deployments/rust-beta3/train/locked_packages.py` | 20, 26, 330 |
| `deployments/rust-beta3/train/release_lock_train.py` | 176 |
| `deployments/rust-beta3/train/timer_handoff_reference.py` | 105 |
| `docs/DISASTER-RECOVERY.md` | 71 |
| `host/capabilities/native-assets/README.md` | 15 |
| `host/capabilities/native-assets/usr/local/sbin/orkestr-v2-native-assets` | 6, 40 |
| `host/dr/restore_vm_guest.sh` | 69 |
| `host/release-prep/private-train-helpers/build.py` | 43 |
| `host/release-prep/private-train-helpers/preimages/timer-handoff.py` | 60 |
| `host/release-prep/release-lock/README.md` | 187, 212 |
| `host/release-prep/release-lock/collect_package_evidence.py` | 28, 200, 350, 351 |
| `host/release-prep/release-lock/test_collect_package_evidence.py` | 72 |
| `host/release-prep/usr/local/libexec/orkestr-v2-release-prep/release_prep.py` | 99, 394 |
| `tests/test_capability_train_binding.py` | 213 |
| `tests/test_release_prep.py` | 1226, 1238, 1240 |
