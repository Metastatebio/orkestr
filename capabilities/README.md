# Capabilities

The [v1 manifest contract](../crates/contracts/src/capability/) implements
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
cargo run --locked -p orkestr-v2-contracts --example capability_contract -- PATH/orkestr.yaml
cargo test --locked -p orkestr-v2-contracts
```

Refresh the JSON Schemas and provider sample with the generation test.

```sh
ORKESTR_CAPABILITY_OUTPUT_ROOT="$PWD" cargo test --locked -p orkestr-v2-contracts --lib generates_stable_schemas_and_scoped_samples
```

Set the output root to a separate directory to generate copies. With no
output root, the test checks the committed files against the generator.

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
