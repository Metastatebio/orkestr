#!/bin/sh
# Orkestr workspace reader (Files panel "Chat folder"): host install, idempotent.
# Run as root from this repository's root, naming an otcan/orkestr checkout and
# the exact commit to take the reader from (it must exist on GitHub):
#   sudo sh ops/workspace-reader/install.sh /path/to/otcan-orkestr <commit>
# The reader is copied from that commit (never from a working tree), checked
# against the live runtime plan, and pinned in /usr/local/libexec/*.pin.
# Rollback: ops/workspace-reader/README.md ("Rollback").
set -eu
S=ops/workspace-reader
SRC=${1:?usage: install.sh OTCAN_ORKESTR_CHECKOUT COMMIT}
REF=${2:?usage: install.sh OTCAN_ORKESTR_CHECKOUT COMMIT}
PLAN=/opt/orkestr-v2-pilot/current/package/beta.json
TOOL=/usr/local/libexec/orkestr-workspace-reader.py
STAMP=$(date -u +%Y%m%dT%H%M%SZ)
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
[ -d "$S" ] || { echo "run from the repository root" >&2; exit 1; }
case "$REF" in *[!0-9a-f]*|'') echo "COMMIT must be a full hex commit id" >&2; exit 1;; esac
[ "${#REF}" = 40 ] || { echo "COMMIT must be a full 40-character commit id" >&2; exit 1; }
id orkestr-core >/dev/null && id orkestr-executor >/dev/null

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
git -c safe.directory='*' -C "$SRC" cat-file -e "$REF^{commit}" || { echo "commit $REF not in $SRC" >&2; exit 1; }
git -c safe.directory='*' -C "$SRC" show "$REF:v2/tools/workspace_reader.py" > "$tmp/reader.py"
chmod 0644 "$tmp/reader.py"
# The reader runs as the executor: check the plan exactly as it will read it.
/usr/sbin/runuser -u orkestr-executor -- env PYTHONDONTWRITEBYTECODE=1 \
	/usr/bin/python3 -I -S -B - check --plan "$PLAN" < "$tmp/reader.py"

put() { # put SRC DST MODE: install when different, keeping a backup; returns 1 when unchanged
	if [ -e "$2" ] && cmp -s "$1" "$2"; then return 1; fi
	if [ -e "$2" ]; then cp -a -- "$2" "$2.bak-pre-workspace-reader-$STAMP"; fi
	install -o root -g root -m "$3" "$1" "$2"
	echo "installed $2"
}
changed=0
install -d -o root -g root -m 0755 /usr/local/libexec
put "$tmp/reader.py" "$TOOL" 0644 && changed=1
printf 'otcan/orkestr %s v2/tools/workspace_reader.py sha256=%s\n' "$REF" \
	"$(sha256sum "$TOOL" | cut -d' ' -f1)" > "$tmp/pin"
put "$tmp/pin" "$TOOL.pin" 0644 || true
for unit in orkestr-workspace-reader.socket orkestr-workspace-reader.service \
	orkestr-workspace-reader-binds.service orkestr-workspace-reader-binds.path; do
	put "$S/etc/systemd/system/$unit" "/etc/systemd/system/$unit" 0644 && changed=1
done
# Pinned folders under /home sit below homes the executor cannot traverse; the
# reader's unit hides those homes (read-only tmpfs) and binds back exactly the
# pinned folders, from the plan. No host permission changes.
BINDS=/usr/local/libexec/orkestr-workspace-reader-binds.py
DROPIN=/etc/systemd/system/orkestr-workspace-reader.service.d/50-workspace-binds.conf
put "$S/workspace_binds.py" "$BINDS" 0755 && changed=1
install -d -o root -g root -m 0755 "$(dirname "$DROPIN")"
before=$(cat "$DROPIN" 2>/dev/null || true)
env PYTHONDONTWRITEBYTECODE=1 /usr/bin/python3 -I -S -B "$BINDS" --plan "$PLAN" --drop-in "$DROPIN"
[ "$(cat "$DROPIN")" = "$before" ] || changed=1
systemctl daemon-reload
systemctl enable --now orkestr-workspace-reader.socket
# Later releases that pin a new folder re-bind on their own.
systemctl enable --now orkestr-workspace-reader-binds.path
if [ "$changed" = 1 ] && systemctl is-active --quiet orkestr-workspace-reader.service; then
	systemctl restart orkestr-workspace-reader.service
fi
systemctl is-active --quiet orkestr-workspace-reader.socket
systemctl is-active --quiet orkestr-workspace-reader-binds.path
ls -l /run/orkestr-workspace-reader/reader.sock
echo "workspace reader installed from $REF"
