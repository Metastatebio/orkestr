"""ORK-921 W1-07: manifest, provenance, redaction and denied-access checks for the desk and attachment rows.

Run from the repository root:
  python3 -I -S -B tests/capabilities/test_w1_07_rows.py
Set ORKESTR_CAPABILITY_CONTRACT_BIN to a built `capability_contract` example, otherwise the test runs it with
`cargo run --locked`. The payload suites (node --test / unittest inside each capability) are listed in
PAYLOAD_SUITES and run with `--payload`.
"""
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CAPS = ROOT / "capabilities"
MAP = json.loads((CAPS / "source-maps" / "w1-07.json").read_text())
ENV = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "PYTHONDONTWRITEBYTECODE": "1", "HOME": tempfile.gettempdir()}
PAYLOAD_SUITES = {
    "desk.attest": ["node", "--test", "tests/desk-attest.test.mjs"],
    "desk.autostart": ["node", "--test", "tests/desk-ensure.test.mjs"],
    "desk.idle-stop": ["node", "--test", "tests/desk-idle-stop.test.mjs"],
    "desk.reserve": ["node", "--test", "tests/desk-reserve.test.mjs"],
    "page.qa": ["node", "--test", "tests/page-qa.test.mjs"],
    "linkedin.connect-claim": ["python3", "-B", "-m", "unittest", "discover", "-s", "tests"],
    "connector.files": ["python3", "-B", "-m", "unittest", "discover", "-s", "tests"],
    "desk.rfb-keepalive": ["python3", "-B", "-m", "unittest", "discover", "-s", "tests"],
}
CUSTOMER = re.compile(r"moteks|taraftech|brandis|easylab|grant.?engine|swing|\bdance\b|findadance|cgm|katal|otcanclaw|"
                      r"biofuture|kdp|magie|moneymaker|namecheap", re.I)


DIRS = {cid: ROOT / c["dir"] for row in MAP["rows"].values() for cid, c in row["capabilities"].items()}


def capabilities():
    return [(cid, c) for row in MAP["rows"].values() for cid, c in row["capabilities"].items()]


def run(args, cwd=None, extra_env=None, timeout=600):
    return subprocess.run(args, cwd=cwd, env={**ENV, **(extra_env or {})}, capture_output=True, text=True, timeout=timeout)


class ManifestTests(unittest.TestCase):
    def validator(self, path):
        binary = os.environ.get("ORKESTR_CAPABILITY_CONTRACT_BIN")
        cmd = [binary, str(path)] if binary else ["cargo", "run", "--locked", "-q", "--manifest-path", "core/Cargo.toml", "-p", "orkestr-v2-contracts",
                                                  "--example", "capability_contract", "--", str(path)]
        return run(cmd, cwd=ROOT, extra_env={"HOME": os.environ["HOME"], "CARGO_HOME": os.environ.get("CARGO_HOME", "")}
                   if not binary else None)

    def test_every_capability_manifest_validates_and_is_default_deny(self):
        self.assertGreaterEqual(len(capabilities()), 10)
        for cid, c in capabilities():
            manifest = DIRS[cid] / "orkestr.yaml"
            self.assertTrue(manifest.is_file(), cid)
            self.assertIn("default: deny", manifest.read_text())
            self.assertIn("chats: []", manifest.read_text(), "no chat is eligible until Host grants it")
            result = self.validator(manifest)
            self.assertEqual(result.returncode, 0, f"{cid}: {result.stderr}")
            self.assertTrue((DIRS[cid] / "bin" / "health").is_file())

    def test_a_widened_default_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "orkestr.yaml"
            bad.write_text((DIRS["desk.attest"] / "orkestr.yaml").read_text().replace("default: deny", "default: allow"))
            self.assertNotEqual(self.validator(bad).returncode, 0)


class ProvenanceTests(unittest.TestCase):
    def test_payload_bytes_match_the_recorded_hashes(self):
        for cid, c in capabilities():
            for rel, f in c["files"].items():
                data = (DIRS[cid] / rel).read_bytes()
                self.assertEqual(hashlib.sha256(data).hexdigest(), f["product_sha256"], f"{cid}/{rel}")

    def test_no_customer_names_or_runtime_state_ship_in_the_payload(self):
        for cid, _ in capabilities():
            for path in (DIRS[cid]).rglob("*"):
                if path.is_file():
                    text = path.read_text(errors="replace")
                    self.assertIsNone(CUSTOMER.search(text), str(path))
                    self.assertNotIn("-----BEGIN", text, str(path))
                    self.assertFalse(path.suffix in {".sqlite3", ".db", ".pyc"}, str(path))


class DeniedAccessTests(unittest.TestCase):
    """The packaged CLIs refuse before any desk, lease or credential is touched."""

    def test_connector_files_refuses_unknown_thread_and_missing_conversation(self):
        ocf = [sys.executable, "-I", "-S", "-B", str(DIRS["connector.files"] / "ocf")]
        with tempfile.TemporaryDirectory() as tmp:
            env = {"OCF_CONFIG": str(Path(tmp) / "missing.json")}
            listed = run(ocf + ["list", "--thread", "V1"], extra_env=env)
            self.assertEqual(listed.returncode, 2, listed.stdout)
            self.assertFalse(json.loads(listed.stdout)["ok"])
            published = run(ocf + ["publish", str(Path(tmp) / "x")], extra_env=env)
            self.assertEqual(published.returncode, 2, published.stdout)
            self.assertEqual(json.loads(published.stdout)["error"], "conversation_unknown")

    def test_desk_reserve_and_claim_refuse_without_root_or_binding(self):
        reserve = run(["node", str(DIRS["desk.reserve"] / "desk-reserve.mjs"), "status", "--desk", "pa-4",
                       "--conv", "00000001-1111-4111-8111-111111111111"])
        self.assertFalse(json.loads(reserve.stdout)["ok"], reserve.stdout)
        claim = run([sys.executable, "-I", "-S", "-B", str(DIRS["linkedin.connect-claim"] / "orkestr-linkedin-connect-claim"), "claim"])
        self.assertFalse(json.loads(claim.stdout)["ok"], claim.stdout)

    def test_idle_stop_stops_nothing_without_a_trusted_reservation_module(self):
        result = run(["node", str(DIRS["desk.idle-stop"] / "desk-idle-stop.mjs"), "run", "--dry-run"])
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("stopped", result.stdout.lower())

    def test_desk_attest_reports_a_missing_attestation_file_without_renewing(self):
        with tempfile.TemporaryDirectory() as tmp:
            result = run(["node", str(DIRS["desk.attest"] / "orkestr-desk-attest"), "status", "--env-file",
                          str(Path(tmp) / "missing.env")])
            self.assertNotEqual(result.returncode, 0)


class PayloadSuiteTests(unittest.TestCase):
    @unittest.skipUnless("--payload" in sys.argv or os.environ.get("ORKESTR_W1_07_PAYLOAD") == "1", "pass --payload")
    def test_payload_suites(self):
        for cid, cmd in PAYLOAD_SUITES.items():
            with self.subTest(cid):
                result = run(cmd, cwd=DIRS[cid])
                self.assertEqual(result.returncode, 0, result.stdout[-2000:] + result.stderr[-2000:])


if __name__ == "__main__":
    if "--payload" in sys.argv:
        sys.argv.remove("--payload")
        os.environ["ORKESTR_W1_07_PAYLOAD"] = "1"
    unittest.main()
