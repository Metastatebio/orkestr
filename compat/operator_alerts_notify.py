"""Notify-side alert policy and handoff. This module never contacts Core."""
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
SPOOL_MAX = 500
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
    """Nothing was stored: the Inbox misses these events."""


def queue(items, rules=(), rules_source=None):
    """Store one file per event for the sender, which removes it once Core confirmed that event."""
    with open(SPOOL.parent / "spool.lock", "a") as lock:
        give_up = time.monotonic() + 2  # a stuck producer must not hold up this one
        while True:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if time.monotonic() > give_up:
                    raise
                time.sleep(0.05)
        if len(os.listdir(SPOOL)) + len(items) > SPOOL_MAX:
            raise SpoolFull(f"alert spool full ({SPOOL_MAX} events)")
        for item in items:
            # Interrupted writes stay outside the watched directory.
            with tempfile.NamedTemporaryFile(mode="w", dir=SPOOL.parent, delete=False, encoding="utf-8") as file:
                temporary = Path(file.name)
                try:
                    json.dump(event(item, rules, rules_source), file, separators=(",", ":"))
                    file.flush()
                    os.fsync(file.fileno())
                    temporary.rename(SPOOL / f"{time.time_ns():020d}-{temporary.name}.json")
                finally:
                    temporary.unlink(missing_ok=True)
