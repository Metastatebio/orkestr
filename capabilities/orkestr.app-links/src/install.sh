#!/bin/sh
# The owner's tools and apps on the V2 Apps page (otcan/orkestr#642, live since release 6e3902ee; docs/v2/app-links.md).
# Installs app-links.json where the V2 server reads it, idempotent. Run as root from the repo root:
#   sudo sh ops/orkestr-app-links/install.sh
# The server reads the file on every request: no restart. Edit the list here, then run this again.
# It is checked first (format, ids, https DNS names, titles), then written atomically (temporary file in the
# same folder, then rename), owned like the sites catalog next to it (the V2 home's owner and group, mode 0600:
# the server's custody rule accepts it). The file it replaces is kept as
# <file>.bak-pre-app-links-<stamp>. Rollback: put the backup back the same way, or delete the file (the page then
# lists no tools; the published sites stay).
set -eu
S=ops/orkestr-app-links
HOME_DIR=${ORKESTR_V2_HOME:-/var/lib/orkestr-core/data}
DST=$HOME_DIR/app-links.json
STAMP=$(date -u +%Y%m%dT%H%M%SZ)
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
[ -f "$S/app-links.json" ] || { echo "run from the repository root" >&2; exit 1; }
[ -d "$HOME_DIR" ] || { echo "no V2 home at $HOME_DIR" >&2; exit 1; }

# The server drops a bad entry silently; refuse it here instead, so a typo is seen at install.
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B - "$S/app-links.json" <<'EOF'
import json, re, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert data.get("format") == "orkestr-app-links-v1", "format"
links = data.get("links")
assert isinstance(links, list) and 0 < len(links) <= 200, "links"
slug = re.compile(r"^[a-z0-9](?:[a-z0-9-]{0,38}[a-z0-9])?$")
label = re.compile(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$")
seen = set()
for link in links:
    lid = link.get("id", "")
    assert slug.match(lid) and lid not in seen, f"id {lid!r}"
    seen.add(lid)
    title = link.get("title", "")
    assert isinstance(title, str) and title.strip() and title.isprintable() and len(title) <= 80, f"{lid}: title"
    url = link.get("url", "")
    assert len(url) <= 512 and url.startswith("https://") and all(33 <= ord(c) < 127 for c in url), f"{lid}: url"
    assert not any(c in url for c in "\"'<>\\`"), f"{lid}: url"
    host = re.split(r"[/?#]", url[len("https://"):], maxsplit=1)[0]
    assert "@" not in host, f"{lid}: user info"
    host = host.split(":", 1)[0].lower()
    parts = host.split(".")
    assert len(parts) >= 2 and all(label.match(p) for p in parts), f"{lid}: host"
    assert re.search(r"[a-z]", parts[-1]), f"{lid}: an IP address"
    for key in ("group", "description", "hint"):
        value = link.get(key)
        assert value is None or (isinstance(value, str) and value.isprintable()), f"{lid}: {key}"
print(f"checked {len(links)} links")
EOF

if [ -e "$DST" ] && cmp -s "$S/app-links.json" "$DST"; then
	echo "unchanged $DST"
	exit 0
fi
if [ -e "$DST" ]; then
	cp -a -- "$DST" "$DST.bak-pre-app-links-$STAMP"
	echo "backup $DST.bak-pre-app-links-$STAMP"
fi
TMP=$HOME_DIR/.app-links.json.tmp-$STAMP
install -o "$(stat -c %u "$HOME_DIR")" -g "$(stat -c %g "$HOME_DIR")" -m 0600 "$S/app-links.json" "$TMP"
mv -f -- "$TMP" "$DST"
echo "installed $DST"
