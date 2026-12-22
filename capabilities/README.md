# capabilities

## Purpose

Generic capability packages (skills, watchers, hooks, host tools) with their `orkestr.yaml` manifests, schemas and fixtures. Host and customer configuration stays outside this tree.

## Entry points

- `*/orkestr.yaml` (one package per directory)
- `schema/` (generated JSON Schemas)
- `tests/`, `fixtures/`

## Depends on / used by

Depends on: `core/contracts` (manifest validator). Used by: Core's capability registry and the broker's capability gateway in `provider-broker/`.

## Invariants

- Every manifest passes the contracts validator and declares `grants.default: deny` and a lifecycle.
- No credentials or host-specific values.

## How to test

`cargo run --locked --manifest-path core/Cargo.toml -p orkestr-v2-contracts --example capability_contract -- capabilities/<package>/orkestr.yaml`

## Details

The [v1 manifest contract](../core/contracts/src/capability/) implements
[ADR 0003](../docs/architecture/0003-capability-model.md). Put `orkestr.yaml`
in the capability directory. The [four synthetic fixtures](../tests/contracts/capability/v1/)
show the manifest for each kind and the corresponding Codex and Claude metadata.
The samples describe a simulated granted session. Core owns effective grants.

- Set `schema_version: 1` for the manifest format and use an independent
  SemVer package `version`. Breaking operation changes require a package
  major version bump. Breaking manifest changes require a schema version bump.
- Supply a thread owner and `grants.default: deny`. The chat list bounds which
  chats are eligible for a Core grant. An empty list leaves no chat eligible.
- Watchers supply a timer trigger. Hooks supply typed event names. Host tools
  supply a nonempty operation list with package-relative input schema paths.
  Each operation lists the permissions it uses from the capability's declared
  permissions. Executable capabilities declare a health probe. Use a null
  trigger and an empty subscription list where those fields do not apply.
- Use package-relative paths for schemas and probes. A stateful capability
  declares its directory under `/var/lib/orkestr/cap/<id>` and backup policy.
  Keep configuration values outside the package. The only credential data in
  the manifest is a list of symbolic credential broker names. Declare the corresponding
  credential read permission.
- Use the Rust validator for package intake. JSON Schema checks the wire shape.
  The Rust validator additionally checks operation permissions against the
  capability's declared permissions, unique operation names, credential read
  permission for references, and state path
  ownership. Retain the package secret scan for credentials that have no
  recognizable format.

Run these commands from the repository root.

```sh
cargo run --locked --manifest-path core/Cargo.toml -p orkestr-v2-contracts --example capability_contract -- PATH/orkestr.yaml
cargo test --locked --manifest-path core/Cargo.toml -p orkestr-v2-contracts
```

Refresh the JSON Schemas and provider sample with the generation test.

```sh
ORKESTR_CAPABILITY_OUTPUT_ROOT="$PWD" cargo test --locked --manifest-path core/Cargo.toml -p orkestr-v2-contracts --lib generates_stable_schemas_and_scoped_samples
```

Set the output root to a separate directory to generate copies. With no
output root, the test checks the committed files against the generator.

## Host tool runner ABI

Agents call host tools through `orkestr_capability.{list,describe,call}` on
the broker's managed MCP surface. The
[broker gateway](../provider-broker/README.md#grant-gated-capability-gateway-ork-921-w1-04)
checks the chat grant and the arguments before the runner starts. Runner ABI
v1 sets these rules for each operation:

- Ship an executable `bin/<operation>` for each declared operation. Include
  the interpreter and libraries it requires. The gateway copies verified
  files from the accepted package into a private root for each invocation.
- Read the canonical JSON arguments from stdin. They have already been validated
  against the operation's `input_schema`. Schemas may use `type`, `properties`,
  `required`, `additionalProperties`, `items`, `minItems`, `maxItems`,
  `minLength`, `maxLength`, `pattern`, `enum`, `const`, `minimum`, `maximum`
  and the annotations `$schema`, `$id`, `title` and `description`. The gateway
  refuses any other keyword.
  A `pattern` must match the whole string, so an anchored pattern refuses a
  trailing newline as an ECMAScript `$` does.
- Write one JSON object of at most 6,000 bytes to stdout and exit 0 on
  success. Anything else counts as a failure. Stderr is discarded.
- `ORKESTR_CAPABILITY_ID`, `_VERSION`, `_OPERATION`, `_INVOCATION`,
  `_CONVERSATION` and `_DEADLINE_MS` identify the call. The conversation is
  the Core-attested caller, so do not take a chat from the arguments.
- The dispatch binding will deliver approved secrets in
  `$CREDENTIALS_DIRECTORY/<secret-name>` for operations with
  `credential:read:granted`.
- Host configuration maps `fs:read:<area>` and `fs:write:<area>` to
  `/areas/<area>` in the runner. Use `read_only_files` for an `fs:read:<area>`
  that needs specific files. Each area maps runner-relative file names to
  exact host file paths. The runner pins regular files without following
  symlinks and mounts each one read-only under `/areas/<area>`. Watchers
  can use these file areas alongside the Core read socket. For SQLite WAL
  evidence, use `mode=ro` and bind the required `-wal` and `-shm` sidecars
  under their original names when the source requires them. Use
  `immutable=1` for immutable artifacts. Declared state mounts at `/state`.
  Each `net:egress:<name>` maps to one literal destination IP and TCP port.
  `core:deliver:operator-alert` permits a successful runner to return an
  `operator_alerts` array alongside its result. An entry can carry the exact
  text of one prerendered batch. The broker passes this array
  to Core only in settlement. See [private dispatch](../docs/v2/capability-dispatch.md#operator-post-effect).

## Desk and attachment capabilities (ORK-921 W1-07)

Ten packages carry the generic payload of eight Host source rows. The row to
package map, with source and product SHA-256 per file, is
[source-maps/w1-07.json](source-maps/w1-07.json). A file with transform
`identity` is byte-identical to its Host source. `label-scrub` means only
customer and chat labels, owner names and chat identifiers were replaced.
`synthetic-fixture` is a fixture written for this tree. Node tools live under `desk/browser-desk/`, the one JavaScript leaf that [ADR 0002](../docs/architecture/0002-language-policy.md) allows here. Host keeps its
wrappers, unit wiring, grants, descriptors and customer overlays. Check with
`python3 -I -S -B tests/capabilities/test_w1_07_rows.py` and add `--payload`
to run each package's own suite.

## Platform capabilities

The `platform.*` directories hold the monitoring, alerting and coordinator
capabilities moved from the host repository (task W1-08). Each directory keeps
its `source-pins.json` (source commit, per-file hashes, installed path and
whether the installed bytes matched) and `units/` copies of the timers that the
parity test compares with the manifest. Host-private routes, ids and
credentials stay in Host. Run the checks from the repository root.

```sh
python3 -B -I -S -m unittest discover -s tests/capabilities -p test_platform_monitors.py
python3 -B -I -S tests/capabilities/run_capability_tests.py
```

### Alert monitor policy replays

The six alert monitor packages carry the pinned Host policy for their
observations and notification decisions. The replay suite exercises the
policies with synthetic evidence, isolated state directories and recording
adapters. It compares notification payloads and state bytes against recorded
Host results. Set `ORKESTR_PARITY_HOST_CHECKOUT` to a Host Git checkout with the
source commits in the package pins to run the legacy code on the same inputs.

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B capabilities/tests/test_alert_monitor_ports.py
```

The replay covers verified delivery and handback evidence, provider session
metadata, carried state and transport outcomes. Delivery SLO and latency use
the scoped Core intake and post projections together with the mounted external
receipts. Owner notice replay also exercises the private gateway settlement and
the router's retry after losing a committed post acknowledgment. The Host pair
must enroll the exact mounts, dedicated identities and reviewed routes before
cutover.
