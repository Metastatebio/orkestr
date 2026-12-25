"""Parity, provenance and privacy checks for the platform monitoring capabilities (W1-08, ORK-921).

Checks the shipped files only: no host state, no network. The manifests themselves are validated by the Rust
contract tests (crates/contracts/tests/shipped_capabilities.rs).
"""
import hashlib
import json
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CAPS = sorted(p for p in (ROOT / "capabilities").glob("platform.*") if p.is_dir())
META = {"orkestr.yaml", "README.md", "source-pins.json"}
DENY = [r"oguzcan", r"openclaw", r"easylab", r"@gmail\.com", r"88087678-16b4", r"8ee10aed-8f24", r"c27acc4d-e340", r"0acf344e-994b", r"3ad2faa9-2d8b",
        r"6042d96c-0a3f"]
ADDRESS = re.compile(r"[A-Za-z0-9._%+-]+@(?!example\.|g\.us|c\.us|s\.whatsapp|lid\b|broadcast|newsletter)[A-Za-z0-9-]+\.(?!service\b|timer\b)[A-Za-z]{2,}")
ROWS = {"codex-login-watch", "coordinator", "diagnostics", "owner-alerts-20261110", "timer-change-trigger",
        "timer-stall-watch", "chat-session-health", "deadline-continuation", "delivery-slo", "window-queue-watch"}


def pins(cap):
    return json.loads((cap / "source-pins.json").read_text())


def seconds(text):
    number, unit = re.fullmatch(r"(\d+)(ms|s|sec|m|min|h|d)?", text.strip()).groups()
    return int(number) * {"ms": 0.001, None: 1, "s": 1, "sec": 1, "m": 60, "min": 60, "h": 3600, "d": 86400}[unit]


def manifest_field(cap, pattern):
    match = re.search(pattern, (cap / "orkestr.yaml").read_text(), re.M)
    return match.group(1) if match else None


def unit_values(cap, name):
    values = {}
    for path in sorted((cap / "units").glob(name + "*")) if (cap / "units").is_dir() else []:
        for line in path.read_text().splitlines():
            key, _, value = line.partition("=")
            if key in {"OnUnitActiveSec", "OnUnitInactiveSec", "OnCalendar", "TimeoutStartSec"}:
                values[key] = value.strip()
    return values


class Provenance(unittest.TestCase):
    def test_every_host_row_has_a_capability_and_named_owner(self):
        rows = {pins(cap)["host_row"].removeprefix("ops/") for cap in CAPS}
        self.assertEqual(rows, ROWS)
        for cap in CAPS:
            self.assertEqual(manifest_field(cap, r"^id: (\S+)$"), cap.name)
            self.assertRegex(manifest_field(cap, r"^  thread: (thread:\S+)$") or "", r"^thread:[A-Za-z0-9][A-Za-z0-9._-]*$")
            self.assertEqual(manifest_field(cap, r"^  default: (\w+)$"), "deny")

    def test_pins_cover_every_file_and_match_its_bytes(self):
        for cap in CAPS:
            data = pins(cap)
            self.assertRegex(data["source_commit"], r"^[0-9a-f]{40}$", cap.name)
            listed = set()
            for entry in data["files"]:
                if entry.get("retained_in_host"):
                    self.assertIsNone(entry["payload_sha256"])
                    self.assertRegex(entry["source_sha256"], r"^[0-9a-f]{64}$")
                    continue
                listed.add(entry["path"])
                body = (cap / entry["path"]).read_bytes()
                self.assertEqual(hashlib.sha256(body).hexdigest(), entry["payload_sha256"], (cap.name, entry["path"]))
                if entry.get("source_sha256") and not entry.get("patched"):
                    self.assertEqual(entry["source_sha256"], entry["payload_sha256"], (cap.name, entry["path"]))
                if entry.get("source_sha256"):
                    self.assertRegex(entry["source_commit"], r"^[0-9a-f]{40}$")
            present = {str(p.relative_to(cap)) for p in cap.rglob("*") if p.is_file()} - META
            if data.get("task") != "W1-11e":
                present -= {"schemas/" + p.name for p in (cap / "schemas").glob("*")}
            self.assertEqual(present, listed, cap.name)

    def test_installed_copies_matched_the_pinned_source(self):
        for cap in CAPS:
            for entry in pins(cap)["files"]:
                if entry.get("installed_sha256") and entry.get("source_sha256"):
                    self.assertTrue(entry["installed_matches_source"], (cap.name, entry["source_path"]))

    def test_patches_are_declared(self):
        patched = {(cap.name, entry["path"]) for cap in CAPS if pins(cap).get("task") != "W1-11e"
                   for entry in pins(cap)["files"] if entry.get("patched")}
        self.assertEqual(patched, {("platform.timer-change-trigger", "orkestr-timer-change-trigger"),
                                   ("platform.service-control-watch", "bin/orkestr-service-control-watch"),
                                   ("platform.timer-change-trigger", "test_timer_change_trigger.py"),
                                   ("platform.timer-stall-watch", "bin/watch"),
                                   ("platform.timer-stall-watch", "bin/timer_policy.py"),
                                   ("platform.alert-class-report", "bin/report")})


class TimerParity(unittest.TestCase):
    def test_manifest_schedule_matches_the_source_timer(self):
        checked = 0
        for cap in CAPS:
            if manifest_field(cap, r"^kind: (\w+)$") != "watcher":
                continue
            timer = pins(cap)["timer_parity"]
            schedule = manifest_field(cap, r'^  schedule: "(.+)"$')
            self.assertEqual(schedule, timer["manifest_schedule"])
            if timer["daemon_without_unit"]:
                self.assertFalse(list((cap / "units").glob("*")) if (cap / "units").is_dir() else [], cap.name)
                continue
            if timer.get("observed_units"):
                self.assertEqual(timer["source_timer"], timer["observed_units"][0]["unit"])
                for unit in timer["observed_units"]:
                    self.assertRegex(unit["observed_sha256"], r"^[0-9a-f]{64}$")
                if "source_calendar" in timer:
                    self.assertEqual(schedule, timer["source_calendar"])
                    checked += 1
                    continue
            if timer.get("retained_in_host"):
                unit = next((entry for entry in pins(cap)["files"]
                             if entry.get("retained_in_host") and entry["source_path"].endswith(".timer")), None)
                if unit:
                    self.assertTrue(unit["source_path"].endswith(timer["source_timer"]))
                else:
                    self.assertTrue(timer.get("observed_units"))
                step = re.fullmatch(r"\*:0/(\d+)", schedule)
                self.assertIsNotNone(step, cap.name)
                self.assertEqual(int(step.group(1)) * 60, timer["source_interval_seconds"])
                checked += 1
                continue
            values = unit_values(cap, timer["source_timer"])
            interval = values.get("OnUnitActiveSec") or values.get("OnUnitInactiveSec")
            if interval:
                step = re.fullmatch(r"\*:0/(\d+)", schedule)
                self.assertIsNotNone(step, (cap.name, schedule))
                self.assertEqual(int(step.group(1)) * 60, seconds(interval), cap.name)
            else:
                self.assertEqual(schedule, values["OnCalendar"], cap.name)
            checked += 1
        self.assertGreaterEqual(checked, 3)

    def test_deadline_fits_the_unit_timeout(self):
        for cap in CAPS:
            deadline = manifest_field(cap, r"^  deadline: (\S+)$")
            if deadline is None:
                continue
            timer = pins(cap)["timer_parity"]
            if not timer["source_timer"]:
                continue
            service = unit_values(cap, timer["source_timer"].replace(".timer", ".service"))
            if "TimeoutStartSec" in service:
                self.assertLessEqual(seconds(deadline), seconds(service["TimeoutStartSec"]), cap.name)


class Privacy(unittest.TestCase):
    def test_no_owner_identifiers_addresses_or_private_routes(self):
        for cap in CAPS:
            for path in cap.rglob("*"):
                if not path.is_file():
                    continue
                text = path.read_text(errors="replace")
                for pattern in DENY:
                    self.assertIsNone(re.search(pattern, text), (str(path.relative_to(ROOT)), pattern))
                self.assertIsNone(ADDRESS.search(text), (str(path.relative_to(ROOT)), ADDRESS.search(text)))


if __name__ == "__main__":
    unittest.main()
