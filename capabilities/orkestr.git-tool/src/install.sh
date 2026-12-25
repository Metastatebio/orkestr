#!/bin/sh
# orkestr-git: host install, idempotent. Run as root from the repository root:
#   sudo sh ops/git-tool/install.sh
# Installs /usr/local/sbin/orkestr-git, its gitleaks config /usr/local/share/orkestr-git/gitleaks.toml and the chats'
# reference /var/lib/orkestr-coordinator/host-tools.md (root 0444), backing up what it replaces as
# <file>.bak-pre-orkestr-git-<stamp>. Creates an empty allowlist (default deny) only when none exists; an existing
# /etc/orkestr/git/allow.json is never touched. Rollback: README.md ("Install, test, rollback").
set -eu
T=ops/git-tool
STAMP=$(date -u +%Y%m%dT%H%M%SZ)
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
[ -f "$T/orkestr-git" ] || { echo "run from the repository root" >&2; exit 1; }
for p in /usr/bin/git /usr/local/bin/gh /usr/local/bin/gitleaks /usr/local/bin/orkestr-notify /usr/sbin/runuser /usr/bin/env /usr/bin/head; do
	[ -x "$p" ] || { echo "missing $p" >&2; exit 1; }
done
id orkestr >/dev/null && id orkestr-executor >/dev/null

put() { # put SRC DST MODE: install when different, with a backup of what it replaces
	if [ -e "$2" ] && cmp -s "$1" "$2"; then echo "unchanged $2"; return 0; fi
	if [ -e "$2" ]; then
		cp -a -- "$2" "$2.bak-pre-orkestr-git-$STAMP" || { echo "backup of $2 failed" >&2; exit 1; }
		echo "backup $2.bak-pre-orkestr-git-$STAMP"
	fi
	install -o root -g root -m "$3" "$1" "$2" || { echo "install of $2 failed" >&2; exit 1; }
	echo "installed $2"
}

install -d -o root -g root -m 0755 /usr/local/share/orkestr-git
put $T/gitleaks.toml /usr/local/share/orkestr-git/gitleaks.toml 0644
put $T/orkestr-git /usr/local/sbin/orkestr-git 0755
put deployments/desk-login/host-tools.md /var/lib/orkestr-coordinator/host-tools.md 0444

install -d -o root -g root -m 0755 /etc/orkestr/git
install -d -o root -g root -m 0700 /var/log/orkestr-git
install -d -o root -g root -m 0700 /var/lib/orkestr-git
if [ ! -e /etc/orkestr/git/allow.json ]; then
	umask 022
	printf '{\n  "chats": {},\n  "format": "orkestr-git-allow-v1"\n}\n' > /etc/orkestr/git/allow.json
	chmod 0644 /etc/orkestr/git/allow.json
	echo "created /etc/orkestr/git/allow.json (no chat allowed yet)"
fi

# The push user's own gh login is the only GitHub credential the tool uses.
env -i PATH=/usr/local/bin:/usr/bin:/bin /usr/sbin/runuser -u orkestr -- /usr/bin/env -i HOME=/home/orkestr \
	PATH=/usr/local/bin:/usr/bin:/bin /usr/local/bin/gh auth status >/dev/null 2>&1 \
	|| { echo "gh is not logged in for the orkestr user" >&2; exit 1; }
# The check runs as the operator: from a login shell, not from a service (see README "Who is calling").
env -i PATH=/usr/bin:/bin PYTHONDONTWRITEBYTECODE=1 /usr/local/sbin/orkestr-git status
