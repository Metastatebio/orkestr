#!/bin/bash
# Quick checks of a restack-solo.sh result. Usage: check-solo.sh BASE_WORKTREE NEW_WORKTREE
set -uo pipefail
T=$(cd "$(dirname "$0")" && pwd); O=$(realpath "$1"); cd "$2"; export PYTHONDONTWRITEBYTECODE=1
B=$(git -C "$O" rev-parse HEAD); s=$(mktemp -d); trap 'rm -rf "$s"' EXIT; bad=0
ok(){ if "${@:2}" >"$s/out" 2>&1; then echo "ok   $1: $(tail -1 "$s/out")"; else echo "FAIL $1"; tail -5 "$s/out"; bad=1; fi; }
for f in ci_hygiene ci_rust_module_size ci_doc_history; do git show "$B:tools/$f.py" > "$s/$f.py"; done
ok hygiene python3 -I -S -B "$s/ci_hygiene.py" "$B" HEAD
ok ratchet python3 -I -S -B "$s/ci_rust_module_size.py" "$B" HEAD
ok dochistory python3 -I -S -B "$s/ci_doc_history.py"
ok readmes python3 -I -S -B tools/check_readmes.py
ok codemap python3 -I -S -B tools/gen_code_map.py --check
ok fmt cargo +1.99.1 fmt --all -- --check
M="crates/store-sqlite/migrations crates/store-sqlite/migrations-down"
ok migrations cmp <(git ls-tree -r "$B" $M) <(git ls-tree -r HEAD $M)
ok untouched git diff --quiet "$B" HEAD -- .github packaging provider-broker compat transports capabilities Cargo.toml Cargo.lock vendor apps/ui
for c in apps/server crates/store-sqlite; do
  python3 -B "$T/module_list.py" "$O/$c" > "$s/a"; python3 -B "$T/module_list.py" "$PWD/$c" > "$s/b"
  ok "module paths $c" cmp <(cut -d' ' -f1 "$s/a") <(cut -d' ' -f1 "$s/b")
  echo "     $(wc -l < "$s/b") modules; content differs: $(diff "$s/a" "$s/b" | grep '^>' | cut -d' ' -f2 | tr '\n' ' ')"
done
echo "moved $(git diff -M --name-status --diff-filter=R "$B" HEAD | wc -l) files; result: $([ $bad = 0 ] && echo PASS || echo FAIL)"; exit $bad
