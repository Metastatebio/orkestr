#!/bin/bash
# Rebase Host #641 onto a Host main, locally only. Usage: restack-host.sh MAIN_REF OUT_WORKTREE
set -euo pipefail
H=${REPO:?set REPO to a Host clone with fix/w5-core-layout-consumers-20261222 fetched}
BASE=$(git -C $H rev-parse "$1^{commit}"); OUT=$2; export GIT_EDITOR=true
[ -e "$OUT" ] || git -C $H worktree add -q --detach "$OUT" "$BASE"
cd "$OUT"; git checkout -q --detach "$BASE"
for c in $(git rev-list --reverse 4143cfdf8..212fdf2b2); do
  git cherry-pick $c >/dev/null 2>&1 && { echo "picked ${c:0:9}"; continue; }
  U=$(git diff --name-only --diff-filter=U); echo "conflict ${c:0:9}: $U"
  P=host/release-prep/usr/local/libexec/orkestr-v2-release-prep/release_prep.py
  [ "$U" = $P ] || exit 1
  python3 - $P <<'P'
import re,sys
p=sys.argv[1]; s=open(p).read()
def fix(m):
    ours,theirs=m[1],m[2]
    gate=re.search(r"GATE_FILES = .*?\n(?=MIGRATIONS)",ours,re.S)[0]
    rest=theirs[theirs.index('MIGRATIONS = '):]
    assert ours.replace(gate,'').count('\n')==2, ours
    return gate+rest
s,n=re.subn(r'<<<<<<< [^\n]*\n(.*?)=======\n(.*?)>>>>>>> [^\n]*\n',fix,s,flags=re.S); assert n==1
open(p,'w').write(s)
P
  git add $P; git cherry-pick --continue >/dev/null; echo "picked ${c:0:9} (resolved)"
done
F=tests/test_release_source_layout.py
grep -q '^import live_guard' $F || { sed -i '0,/^import hashlib/s//import sys\nfrom pathlib import Path\n\nsys.path.append(str(Path(__file__).resolve().parent))\nimport live_guard  # noqa: F401 - keeps this test off the live host\nimport hashlib/' $F
  git commit -qam "Keep the source layout test off the live host

Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>"; }
git rev-parse HEAD | tee "$OUT.head"
