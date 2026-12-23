#!/bin/bash
# Rebuild the W5 Product branches (#194, #195) on a fresh base, locally only.
# Usage: restack.sh BASE_REF OUT_WORKTREE        (never pushes)
# 1 directory map with git mv; 2 cherry-pick of the reviewed path commits, conflicts through
# resolve.py; 3 regroup.py for the domain folders; 4 leftover scan and generated files.
set -euo pipefail
T=$(cd "$(dirname "$0")" && pwd); R=${REPO:?set REPO to a Product clone with the fix/w5-* branches fetched}
export PYTHONDONTWRITEBYTECODE=1 GIT_EDITOR=true
BASE=$(git -C $R rev-parse "$1^{commit}"); OUT=$2
[ -e "$OUT" ] || git -C $R worktree add -q --detach "$OUT" "$BASE"
cd "$OUT"; [ -z "$(git status --porcelain)" ] || { echo "dirty $OUT"; exit 1; }
git checkout -q --detach "$BASE"; git clean -ffdxq; [ ! -e core ]
say(){ echo "== $* ($(git rev-parse --short=9 HEAD))"; }
pick(){ git cherry-pick "$1" >/dev/null 2>&1 || { python3 -B $T/resolve.py "$1"; git -c core.editor=true cherry-pick --continue >/dev/null; }; say "picked $1"; }

# --- #194
mkdir -p core/crates
git mv Cargo.toml Cargo.lock vendor core/
git mv apps/server core/server
git mv crates/contracts core/contracts
for p in $(git ls-files crates | cut -d/ -f2 | sort -u); do git mv crates/$p core/crates/$p; done
git commit -q -C 6f283b452; say "moved into core/"
pick cbda6a7f0; pick 969a5fae1; pick a20ded1bb
python3 -B $T/newrefs.py "$BASE" 194
python3 -B tools/gen_code_map.py >/dev/null
git add -A; git diff --cached --quiet || git commit -q -m "ORK-921 W5-01 Point code added since the first move at core/

Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>"
say "#194 head"; git rev-parse HEAD > "$OUT.194"

# --- #195
S=core/server; D=core/crates/store-sqlite; G=$T/groups
fmt(){ PATH=/home/orkestr/.cargo/bin:$PATH nice -n 19 cargo +1.99.1 fmt --manifest-path core/Cargo.toml --all; }
extra(){ [ ! -s $T/$1-extra.patch ] || git apply --3way --index $T/$1-extra.patch 2>/dev/null || { echo "extra $1 does not apply"; exit 1; }; }
rg(){ python3 -B $T/regroup.py "$@" --apply | tail -1; }
rg $S src/owned_execution $G/owned_execution.json
rg $S src/window_runtime -
fmt; extra server; git add -A; git commit -q -C e2e56f4b6; say "grouped server"
rg $D src/ledger $G/ledger.json
rg $D src/production_runtime/execution_window $G/execution_window.json --conventional
rg $D src/production_runtime $G/production_runtime.json
fmt; extra store; git add -A; git commit -q -C 0069f3d7c; say "grouped store"
pick cfd2ee2f1; pick 977608633; pick 41b139c46
python3 -B $T/newrefs.py "$BASE" 195
python3 -B tools/gen_code_map.py >/dev/null
git add -A; git diff --cached --quiet || git commit -q -m "ORK-921 W5-11 Point code added since the first regroup at the new folders

Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>"
say "#195 head"; git rev-parse HEAD > "$OUT.195"
