#!/usr/bin/env python3
"""Count operator alerts in the owner's V2 conversation by class, before and after the alert-class rules (ORK-754).

Read-only. Opens the core database with mode=ro (run it as the owning user, see README) and never prints post text:
only class names, counts and masked titles.

  sudo -n runuser -u orkestr-core -- python3 -I -S -B - --since-days 7 < alert_class_report.py

"before" = what was posted immediately. "after" = the same history re-routed by alert-classes.json: warn items of a
digest class would have gone to the digest (distinct masked titles = digest lines after coalescing); crit and
everything outside the classes stay immediate. After the rules are installed, run it again: the live "before"
column then shows the real post-install numbers (digest posts are excluded from the immediate counts).
"""
import argparse, collections, json, os, re, sqlite3, sys, time
from pathlib import Path

DEFAULT_DB = "/var/lib/orkestr-core/data/core.sqlite3"
DEFAULT_CONVERSATION = os.environ.get("ORKESTR_OPERATOR_CONVERSATION", "")
DEFAULT_CLASSES = "/etc/orkestr-notify/alert-classes.json"
NONE_RE = re.compile(r"(?i)^\s*(none|no impact|nothing|n/?a|no action|no decision|not needed|none needed|none requested|not stated by the sender)\b")
SEVERITY = {"\U0001f6a8": "crit", "⚠️": "warn", "ℹ️": "info", "✅": "ok"}


def split_items(text):
    """A post is one alert or a batch ('🔔 N alerts' + blank-line separated alerts); digest posts have no items here."""
    if text.startswith("\U0001f5d2"):
        return []
    if text.startswith("\U0001f514"):
        parts = re.split(r"\n\n(?=\S)", text.split("\n\n", 1)[1]) if "\n\n" in text else []
        return [p for p in parts if p.strip()]
    return [text]


def parse_item(text):
    first = text.strip().splitlines()[0] if text.strip() else ""
    severity = next((v for k, v in SEVERITY.items() if first.startswith(k)), "other")
    def field(label):
        m = re.search(r"^%s: (.*)$" % label, text, re.M)
        return m.group(1).strip() if m else ""
    # The first line can carry the "#C-nnnn ↩ " prefix and the emoji before "What happened:".
    m = re.search(r"What happened: (.*)", text)
    return {"severity": severity, "what": m.group(1).strip() if m else first, "impact": field("Impact on you"),
            "action": field("Action/decision"), "decision": bool(m and m.group(1).strip().split(" — ")[0].endswith("?"))}


def class_of(item, classes):
    for c in classes:
        if item["severity"] in c.get("severities", ["warn"]) and re.search(c["title"], item["what"]) and not item["decision"]:
            return c
    return None


def masked(text, c):
    for pattern, repl in c.get("mask", []):
        text = re.sub(pattern, repl, text)
    return text


def no_impact(item):
    return item["severity"] != "crit" and not item["decision"] and bool(NONE_RE.match(item["impact"] or "none"))


def analyse(posts, classes):
    """posts: [(created_ms, text)] of operator posts. Returns the report dict."""
    before, after, digest_lines = collections.Counter(), collections.Counter(), collections.defaultdict(set)
    posts_before = posts_after = 0
    quiet_before = quiet_after = 0
    for _ms, text in posts:
        items = split_items(text)
        if not items:
            continue
        posts_before += 1
        parsed = [parse_item(t) for t in items]
        still_immediate = False
        for item in parsed:
            c = class_of(item, classes)
            name = c["name"] if c else ("other-" + item["severity"])
            before[name] += 1
            if c and c.get("route") == "digest":
                digest_lines[name].add(masked(item["what"], c))
            else:
                after[name] += 1
                still_immediate = True
        posts_after += still_immediate
        if any(no_impact(i) for i in parsed):
            quiet_before += 1
        if any(no_impact(i) and not (class_of(i, classes) or {}).get("route") == "digest" for i in parsed):
            quiet_after += 1
    return {"posts_immediate_before": posts_before, "posts_immediate_after": posts_after,
            "no_impact_immediate_posts_before": quiet_before, "no_impact_immediate_posts_after": quiet_after,
            "items_before": dict(before), "items_immediate_after": dict(after),
            "digest_lines_after": {k: len(v) for k, v in digest_lines.items()}}


def load_posts(db_path, conversation, since_ms):
    db = sqlite3.connect("file:%s?mode=ro" % db_path, uri=True, timeout=8)
    try:
        return db.execute("SELECT created_ms, text FROM conversation_posts WHERE conversation_id=? AND author='operator' "
                          "AND created_ms>=? ORDER BY created_ms", (conversation, since_ms)).fetchall()
    finally:
        db.close()


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--db", default=DEFAULT_DB)
    ap.add_argument("--conversation", default=DEFAULT_CONVERSATION)
    ap.add_argument("--classes", default=DEFAULT_CLASSES)
    ap.add_argument("--since-days", type=float, default=7)
    ap.add_argument("--from-ms", type=int, help="absolute start (overrides --since-days)")
    ap.add_argument("--json", action="store_true")
    a = ap.parse_args(argv)
    since = a.from_ms if a.from_ms is not None else int((time.time() - a.since_days * 86400) * 1000)
    classes = json.loads(Path(a.classes).read_text())["classes"]
    report = analyse(load_posts(a.db, a.conversation, since), classes)
    if a.json:
        print(json.dumps(report, indent=1, sort_keys=True))
        return 0
    print("immediate posts: %d before -> %d after; no-impact immediate posts: %d -> %d" % (
        report["posts_immediate_before"], report["posts_immediate_after"],
        report["no_impact_immediate_posts_before"], report["no_impact_immediate_posts_after"]))
    print("%-34s %8s %8s %8s" % ("class", "before", "after", "digest"))
    for name, n in sorted(report["items_before"].items(), key=lambda kv: -kv[1]):
        print("%-34s %8d %8d %8d" % (name, n, report["items_immediate_after"].get(name, 0), report["digest_lines_after"].get(name, 0)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
