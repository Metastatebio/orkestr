#!/bin/sh
# orkestr-chat-rules (one shared rules file for every Orkestr chat, 2026-11-21): host install, idempotent. Run as root
# from the root of a checkout of the pinned commit:
#   sudo sh ops/chat-rules/install.sh                       # tool + known sections
#   sudo /usr/local/sbin/orkestr-chat-rules install-shared ops/chat-rules/chat-rules-shared.md --apply
#   sudo env PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B ops/chat-rules/migrations/shared_rules_20261121.py [--apply]
#   sudo /usr/local/sbin/orkestr-chat-rules check
# A replaced file is backed up next to it (<file>.bak-pre-chat-rules-<stamp>) and under $BK, then rewritten in place
# (inode, owner, mode and ACL kept). A new file is root-owned with the mode below.
set -eu
S=ops/chat-rules
STAMP=$(date -u +%Y%m%dT%H%M%SZ)
BK=/var/lib/orkestr-dr/chat-rules/install-$STAMP
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
[ -f "$S/orkestr-chat-rules" ] || { echo "run from the repository root" >&2; exit 1; }
install -d -o root -g root -m 0700 /var/lib/orkestr-dr/chat-rules "$BK"

put() { # put SRC DST MODE
	if [ -e "$2" ] && cmp -s "$1" "$2"; then echo "unchanged $2"; return 0; fi
	if [ -e "$2" ]; then
		cp -a -- "$2" "$2.bak-pre-chat-rules-$STAMP"
		mkdir -p "$BK$(dirname "$2")" && cp -a -- "$2" "$BK$2"
		cat "$1" > "$2"
	else
		install -o root -g root -m "$3" "$1" "$2"
	fi
	cmp -s "$1" "$2" || { echo "install of $2 failed" >&2; exit 1; }
	echo "installed $2 $(sha256sum "$2" | cut -c1-12)"
}

put $S/orkestr-chat-rules /usr/local/sbin/orkestr-chat-rules 0755
install -d -o root -g root -m 0755 /usr/local/libexec/orkestr-chat-rules
put $S/known-sections.md /usr/local/libexec/orkestr-chat-rules/known-sections.md 0444
