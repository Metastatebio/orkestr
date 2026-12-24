#!/bin/bash
# integration + merge commit of #224 (map regenerated) in wt-m, the scripted moves on top in wt-new. Local only.
set -euo pipefail
export PATH=/home/orkestr/.cargo/bin:$PATH PYTHONDONTWRITEBYTECODE=1
cd /home/orkestr/.claude/jobs/6042d96c/tmp/cleanday/w5-moves; P=4d18ee286628859ec52a8cb27a59e70ef7d9b9c4
git -C repo fetch -q origin; git -C repo fetch -q origin $P
for w in wt-new wt-m; do [ ! -e $w ] || git -C repo worktree remove --force $PWD/$w; done
git -C repo worktree add -q --detach $PWD/wt-m origin/integration; cd wt-m
if ! git merge -q --no-ff --no-commit $P >/dev/null 2>&1; then
  U=$(git diff --name-only --diff-filter=U); echo "conflicts: $U"
  for f in $U; do case $f in docs/architecture/map/*|docs/architecture/MAP.md) git checkout -q --theirs $f; git add $f;; *) exit 1;; esac; done
fi
python3 -B tools/gen_code_map.py >/dev/null; git add -A
git commit -q -m "Merge #224 into the W5 regroup

The code map is regenerated; everything else merges without conflict.

Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>"
cd ..; REPO=$PWD/repo tools/restack-solo.sh $(git -C wt-m rev-parse HEAD) $PWD/wt-new 2>/dev/null | tail -2
tools/check-solo.sh wt-m wt-new
echo "integration $(git -C repo rev-parse origin/integration)"; echo "merge $(git -C wt-m rev-parse HEAD) tree $(git -C wt-m rev-parse HEAD^{tree})"; echo "head $(git -C wt-new rev-parse HEAD) tree $(git -C wt-new rev-parse HEAD^{tree})"
