# Integration hygiene

The `hygiene` check compares the integration base with GitHub's PR merge
commit, the merge group commit, or the integration push. It checks added and
modified paths, including the destinations of renames. Deletions can resolve
exceptions. Once the scanner is on integration, the check uses its scanner
and placement rules from the base commit.

## Placement

The map in [placement.json](placement.json) combines the targets from
[ADR 0002](../../docs/architecture/0002-language-policy.md) with the current
paths identified by `git ls-tree -d --name-only HEAD` and
`git ls-files '*.rs' '*.py' '*.pyi' '*.ts' '*.tsx' '*.js' '*.mjs' '*.cjs'`.
The [architecture inventory](../../docs/architecture/inventory.md) records
the ownership of the current paths.

| Language | Current paths retained during migration |
| --- | --- |
| Rust | `core/` for the Core workspace and `apps/` for the web app that is moving into `ui/` |
| Python | `provider-broker/` for the broker, `compat/` for the adapter, `tools/` for CLI and capability tools, `local-install/` and `packaging/` for distribution, `migration/` and `scripts/sre/` for release operations, and `acceptance/` and `tests/` for test harnesses |
| TypeScript and JavaScript | Test harnesses under `acceptance/browser/`, `apps/ui/tests/`, `ci/`, and `tests/`. The two product leaves are `transports/whatsapp-web/` and `capabilities/desk/browser-desk/`. Neither leaf had source in the adoption tree. |

The guard also checks the 50-line shell limit, dated path segments, backups,
generated output and concrete retired paths from the inventory. It flags
`sqlite3.connect` and `Connection::open*` outside the Store, excluding
test directories and files named for tests. Use those test paths for direct
fixture access. This check is lexical and does not resolve imported aliases.
Review footer and other user-visible templates against ADR 0002 because file
paths and text matching cannot reliably distinguish product copy from
diagnostic and provider output.

Python fixture tooling may live in the declared Rust test directories for
mail generation, containment readiness and Claude control. Keeping these
fixtures beside their Rust consumers preserves relative `include_str!` paths.

## Ratchets

[allowlist.json](allowlist.json) records existing violations by rule and path.
SQLite entries also carry a fingerprint of the line with the call. Remove an
entry when changing or deleting a path resolves the violation. The check
rejects new entries, including duplicate entries that increase a count.
An entry follows its file through a Git rename with the same rule and
fingerprint; a copy or a new file does not inherit it.

Run the check locally with committed changes, using the integration commit
that your candidate is based on.

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B tools/ci_hygiene.py origin/integration HEAD
```

Omit the candidate commit to print the full inventory for the specified
tree. Use the resulting diff to identify entries to remove. The integration
base remains the ceiling for every PR and merge group.

[lint-baseline.json](lint-baseline.json) records the zero-finding baselines
for the existing workspace Rust format check and Clippy with warnings denied.
The job runs those same commands and rejects a baseline increase. The Rust
test workflow continues to run its lint job as part of the `rust-v2`
aggregate check. The repository has no configured Ruff or Pyflakes check.

## Header history

`tools/ci_doc_history.py` reads the leading header block of every tracked
source file outside `vendor/`, `docs/`, test and fixture paths. A header
states what the file does now. It does not carry ticket or pull request ids,
dates, `POC`, `parallel run`, `temporary`, `interim`, `shim`, `phase N`,
`wave`, `TODO`, `V1`, `V2` or `legacy`. A file that exists only to talk to the
older runtime says so on one line that starts with `Retires: W<n>-<nn>`, the
task that deletes it. That line is the only place older-runtime wording may
appear.

[doc-history-allowlist.json](doc-history-allowlist.json) holds sorted
`[path, sha256 of the header text]` pairs for headers not yet rewritten. It
may only shrink. An entry whose header no longer matches the rule, or whose
header text changed while it still matches, fails the check. New files get no
entry. Run the check from the repository root with
`python3 -I -S -B tools/ci_doc_history.py`.
