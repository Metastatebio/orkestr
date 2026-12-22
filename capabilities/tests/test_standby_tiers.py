"""The Core tier test's table of the six switched packages matches their manifests."""
import json
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]
TABLE = ROOT / "core/crates/store-sqlite/src/capability/capability_registry/standby_tiers.json"
WATCHER_PERMISSION = re.compile(r"core:read:[a-z0-9._-]+|fs:read:[a-z0-9._-]+|core:deliver:operator-alert"
                                r"|host:deliver:owner-notice")


def declared(package):
    text = (ROOT / "capabilities" / package / "orkestr.yaml").read_text(encoding="utf-8")
    kind = re.search(r"^kind: (\S+)$", text, re.M).group(1)
    permissions = [item.strip() for item in re.search(r"^permissions: \[(.*)\]$", text, re.M).group(1).split(",")]
    secrets = re.search(r"^secrets: \[(.*)\]$", text, re.M)
    return kind, permissions, [] if secrets is None or not secrets.group(1).strip() else secrets.group(1).split(",")


class StandbyTiers(unittest.TestCase):
    def test_table_equals_the_manifests(self):
        table = json.loads(TABLE.read_text(encoding="utf-8"))
        self.assertEqual(sorted(table), ["platform.delivery-slo", "platform.latency-report", "platform.owner-notify",
                                         "platform.owner-notify-delivery", "platform.timer-stall-watch",
                                         "platform.window-queue-watch"])
        for package, shape in table.items():
            with self.subTest(package=package):
                kind, permissions, secrets = declared(package)
                self.assertEqual((kind, permissions), (shape["kind"], shape["permissions"]))
                self.assertEqual(secrets, [])

    def test_only_confined_watchers_read_host_files(self):
        """A host tool or skill with fs:read would be T2, so none of the six may declare it."""
        for package, shape in json.loads(TABLE.read_text(encoding="utf-8")).items():
            with self.subTest(package=package):
                reads = [item for item in shape["permissions"] if item.startswith("fs:read:")]
                if shape["kind"] != "watcher":
                    self.assertEqual(reads, [])
                elif reads:
                    self.assertTrue(all(WATCHER_PERMISSION.fullmatch(item) for item in shape["permissions"]))


if __name__ == "__main__":
    unittest.main()
