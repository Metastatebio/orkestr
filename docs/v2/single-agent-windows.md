# Single-agent conversation windows

Configured conversations run one native Codex or Claude agent by default. The
agent receives the original conversation input and owns its tools, useful
progress and canonical final reply. No Fast companion or read-only parallel
conversation pool starts alongside it. An agent cannot start workers.

The existing role launcher inventory and historical Fast receipts stay readable.
Keeping `roles.fast` or `claude.fast` in an older package does not enable a new
companion. The four `roles.workers` entries may stay in a launch file or be left
out; Core checks them and starts nothing from them. Fast and Worker are
advertised as unconfigured. No schema or conversation-history conversion is needed.

`legacy_companions: true` in the root-controlled `beta.json` is a deprecated,
operator-only transition switch for historical composition qualification. It is
never inferred from a client request, enabled by new provisioning, selected in
the UI or used as an automatic fallback. Historical dual-role process fixtures
set it explicitly; new single-agent acceptance omits the field for both
providers. The adapter has its own matching operator configuration.

Worker rows an earlier release stored stay readable. A worker run that is still
open when Core starts is closed as interrupted by the usual clean-up, with one
`stored_worker_run_closed` line in the log. It never keeps Core from starting.

Changing the default does not authorize accepting an old proposal, forgetting
an unresolved child or replaying an input. Existing windows must pass their
normal drain or supported reconciliation before switching an installation.
The same owner, source, lease, revocation, original-child and canonical
acceptance checks still govern the single agent.

`identity_split_single_agent_http.py` exercises three owner turns, canonical
acceptance, window retirement and exact native-session resume using disposable
synthetic providers and real Core/Root custody. Its Codex launch file names four
worker places. It requires zero Fast and Worker runs and Root launches.
These fixtures do not prove real provider-account or production acceptance.

The bounded Codex fixture requires the existing Linux x86-64 syscall
policy. On ARM Linux, `--provider codex --managed-host` exercises the same
single-agent window and resume lifecycle without claiming the bounded
sandbox. Neither test option changes the production sandbox policy.
