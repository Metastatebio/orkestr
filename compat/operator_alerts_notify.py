"""Notify-side alert policy and handoff. This module never contacts Core."""
from contextlib import contextmanager
import fcntl
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import tempfile
import time
from urllib.parse import urlsplit

SPOOL = Path("/var/lib/orkestr-operator-alerts/spool")
JOB_MAX = 64 * 1024
SPOOL_MAX = 500
CRIT_RESERVE = 100
CASE = re.compile(r"#?C-[0-9]{1,29}")


def read_rules(path):
    if path is None:
        return []
    try:
        rules = json.loads(path.read_text())
        return rules if isinstance(rules, list) else []
    except (OSError, ValueError):
        return []


def matching_rule(source, name, severity, rules, rules_source):
    family, _, environment = source.partition(":")
    if family != rules_source or not environment:
        return {}
    labels = {
        "environment": {"dev": "development", "prod": "production"}.get(environment, environment),
        "alertname": name,
        "severity": {"warn": "warning", "crit": "critical"}.get(severity, severity),
    }
    for rule in rules:
        match = rule.get("match") if isinstance(rule, dict) else None
        if isinstance(match, dict) and all(key in labels and labels[key] == value for key, value in match.items()):
            return rule
    return {}


def action_item(severity, title, route, digest_class, marked, action, rule):
    if severity in ("info", "ok") or digest_class or (route or rule.get("route")) == "digest":
        return False
    if severity == "crit" or title.rstrip().endswith("?") or marked is True:
        return True
    action_mark = re.match(r"^\s*ACTION ITEM:\s*(yes|no)\b", action or "", re.I)
    if action_mark:
        return action_mark[1].lower() == "yes"
    return severity == "warn" and rule.get("action") is True


def line(value, cap):
    if not isinstance(value, str):
        return None
    value = " ".join("".join(c if c.isprintable() else " " for c in value).split())
    return value.encode("utf-8", "ignore")[:cap].decode("utf-8", "ignore") or None


def identifier(value, cap):
    clean = line(value, cap)
    if clean == value and clean is not None:
        return clean
    suffix = ":" + sha256(value.encode("utf-8", "surrogatepass")).hexdigest()[:16]
    return (line(value, cap - len(suffix)) or "alert") + suffix


def https(link):
    if not isinstance(link, str) or not link.startswith("https://") or line(link, 1024) != link:
        return None
    if any(c.isspace() for c in link) or "\\" in link:
        return None
    try:
        url = urlsplit(link)
        if url.hostname and url.username is None and (url.port is None or url.port <= 65535):
            return link
    except ValueError:
        pass
    return None


def event(item, rules=(), rules_source=None):
    key, severity, at = item["key"], item["severity"], float(item["at"])
    prefix, _, suffix = key.rpartition(":")
    source, name = (prefix, suffix) if prefix and suffix else (key, key)
    title = item["title"]
    rule = matching_rule(source, name, severity, rules, rules_source)
    case = item.get("case_id")
    action = item.get("alert_action")
    result = {
        "source": identifier(source, 128),
        "name": identifier(name, 192),
        "event_id": "notify:" + sha256((key + "\0" + at.hex()).encode("utf-8", "surrogatepass")).hexdigest(),
        "severity": severity,
        "action_item": action_item(severity, title, item.get("route"), item.get("alert_class"),
                                   item.get("alert_action_item"), action, rule),
        "title": line(title, 256) or "Operator alert",
        "case_id": "#" + case.lstrip("#") if isinstance(case, str) and CASE.fullmatch(case) else None,
        "what": line(item.get("summary") or item.get("body"), 512),
        "impact": line(item.get("alert_impact") or rule.get("impact"), 512),
        "action": line(action or rule.get("action_text"), 512),
        "link": https(item.get("link")),
        "occurred_at": int(at * 1000),
    }
    if "first_seen" in item:
        result["first_seen"] = min(result["occurred_at"], int(item["first_seen"] * 1000))
    return result


class SpoolFull(ValueError):
    """The fixed limit is reached; the caller keeps the alert and says so."""


@contextmanager
def locked():
    """One writer at a time: producers and the sender change the same files."""
    with open(SPOOL.parent / "spool.lock", "a") as lock:
        os.fchmod(lock.fileno(), 0o600)
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def compress(events):
    """What must still reach Core, in order: the last crit, the last recovery after it, and the latest event.

    A crit therefore always arrives, followed by its recovery. Only repeats are dropped."""
    crit = max((i for i, e in enumerate(events) if e["severity"] == "crit"), default=-1)
    recovery = max((i for i, e in enumerate(events) if e["severity"] == "ok" and i > crit), default=-1)
    keep = {crit, recovery, len(events) - 1} - {-1}
    return [events[i] for i in sorted(keep)]


def read(path):
    with path.open("rb") as file:
        raw = file.read(JOB_MAX + 1)
    if len(raw) > JOB_MAX:
        raise ValueError
    events = json.loads(raw)
    if not isinstance(events, list) or not events or not all(isinstance(row, dict) for row in events):
        raise ValueError
    return events


def write(path, events):
    data = json.dumps(events, separators=(",", ":"))
    # Interrupted writes stay outside the watched directory.
    with tempfile.NamedTemporaryFile(mode="w", dir=SPOOL.parent, delete=False, encoding="utf-8") as file:
        temporary = Path(file.name)
        try:
            file.write(data)
            file.flush()
            os.fsync(file.fileno())
            file.close()
            temporary.rename(path)
        finally:
            temporary.unlink(missing_ok=True)


def put(items):
    """Add events of one entry to its waiting file. Raises SpoolFull or OSError; then nothing was stored.

    There is one file per entry, at most SPOOL_MAX of them and CRIT_RESERVE more for entries with a crit."""
    events = [event(item) for item in items]
    path = SPOOL / (sha256(items[0]["key"].encode("utf-8", "surrogatepass")).hexdigest()[:32] + ".json")
    with locked():
        if path.exists():
            events = [e for e in read(path) if e["event_id"] not in {n["event_id"] for n in events}] + events
        else:
            limit = SPOOL_MAX + (CRIT_RESERVE if any(e["severity"] == "crit" for e in events) else 0)
            if sum(1 for _ in SPOOL.iterdir()) >= limit:
                raise SpoolFull("alerts spool full")
        write(path, compress(events))


def settle(path, sent):
    """Core confirmed these events: remove them. Whatever was added meanwhile stays."""
    done = {row["event_id"] for row in sent}
    with locked():
        left = [row for row in read(path) if row["event_id"] not in done]
        if left:
            write(path, left)
        else:
            path.unlink()
