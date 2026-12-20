"""Exercise the runner entry points with an isolated, offline stub backend."""

import hashlib
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from uuid import uuid4

PACKAGE = Path(__file__).resolve().parents[1]
REPO = PACKAGE.parents[3]
PYTHON = [sys.executable, "-I", "-S", "-B"]
PUBLIC_TARGET = "https://public.example/observation"

# The broker owns the mount points; map them into this test's disposable root.
BOOT = """
from pathlib import Path
from runpy import run_path
import sys
script, scope, artifacts, operation = sys.argv[1:]
main = run_path(script)["main"]
main.__globals__.update(SCOPE=Path(scope), ARTIFACTS=Path(artifacts))
sys.exit(main(operation))
"""


class BrowserSurfTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.package = self.root / "package"
        shutil.copytree(PACKAGE / "bin", self.package / "bin")
        self.backend = self.package / "bin/surf-backend"
        shutil.copyfile(PACKAGE / "tests/stub_backend.py", self.backend)
        self.backend.chmod(0o700)
        self.scope = self.root / "test-threads.json"
        self.artifacts = self.root / "artifacts"
        self.artifacts.mkdir()
        self.conversation = str(uuid4())
        self.invocation = str(uuid4())
        self.scope.write_text(json.dumps({"test_threads": {
            self.conversation: {"fixture": ["sample"], "public_page": [PUBLIC_TARGET]}
        }}))
        self.env = {
            "ORKESTR_CAPABILITY_ID": "browser.surf",
            "ORKESTR_CAPABILITY_VERSION": "0.1.0",
            "ORKESTR_CAPABILITY_CONVERSATION": self.conversation,
            "ORKESTR_CAPABILITY_INVOCATION": self.invocation,
            "ORKESTR_CAPABILITY_OPERATION": "run",
            "ORKESTR_CAPABILITY_DEADLINE_MS": str(time.time_ns() // 1_000_000 + 5000),
        }
        self.request = {"task": "answer", "target_kind": "fixture", "target": "sample"}

    def command(self, operation):
        return [*PYTHON, "-c", BOOT, str(self.package / "bin/browser_surf.py"),
                str(self.scope), str(self.artifacts), operation]

    def run_call(self, **fields):
        result = subprocess.run(self.command("run"), input=json.dumps(self.request | fields).encode(),
                                env=self.env, capture_output=True, timeout=4)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, b"")
        self.assertLessEqual(len(result.stdout), 6000)
        return json.loads(result.stdout)

    def test_gateway_input_schemas(self):
        script = """
import json, sys
from pathlib import Path
sys.path.insert(0, sys.argv[1])
from codex_service.capability_gateway import check_schema, validate_arguments, Refused
schema = json.loads((Path(sys.argv[2]) / "run.json").read_text())
value = {"task": "answer", "target_kind": "fixture", "target": "sample"}
check_schema(schema)
validate_arguments(schema, value)
try:
    validate_arguments(schema, value | {"conversation": "forged"})
except Refused:
    sys.exit(0)
raise AssertionError("runner identity must stay outside arguments")
"""
        result = subprocess.run([*PYTHON, "-c", script, str(REPO / "provider-broker"),
                                 str(PACKAGE / "schemas")], capture_output=True, timeout=4)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_default_deny_missing_scope(self):
        self.scope.unlink()
        self.assertEqual(self.run_call()["code"], "test_scope_denied")
        self.assertEqual(list(self.artifacts.iterdir()), [])

    def test_default_deny_foreign_thread_and_missing_context(self):
        self.env["ORKESTR_CAPABILITY_CONVERSATION"] = str(uuid4())
        self.assertEqual(self.run_call()["outcome"], "denied")
        del self.env["ORKESTR_CAPABILITY_CONVERSATION"]
        self.assertEqual(self.run_call()["code"], "missing_runner_context")

    def test_denies_targets_outside_grant_and_rejects_invalid_requests(self):
        cases = [
            ({"target": "other"}, "test_scope_denied"),
            ({"target_kind": "public_page", "target": "https://other.example/"}, "test_scope_denied"),
            ({"target_kind": "public_page", "target": "http://public.example/"}, "invalid_request"),
            ({"target_kind": "public_page", "target": "https://u@public.example/"}, "invalid_request"),
            ({"target_kind": "public_page", "target": "https://public.example/?a=b"}, "invalid_request"),
            ({"target": "../sample"}, "invalid_request"),
            ({"max_steps": True}, "invalid_request"),
            ({"timeout_ms": 30001}, "invalid_request"),
            ({"expected_text": None}, "invalid_request"),
            ({"conversation": self.conversation}, "invalid_request"),
        ]
        for fields, code in cases:
            with self.subTest(fields=fields):
                self.assertEqual(self.run_call(**fields)["code"], code)

    def test_public_page_and_fixture_evidence(self):
        public = self.run_call(target_kind="public_page", target=PUBLIC_TARGET)
        self.assertEqual(public["evidence"][0]["target"], PUBLIC_TARGET)
        answer = self.run_call()
        self.assertEqual(answer["outcome"], "answer_delivered")
        self.assertEqual(answer["verification"], "not_requested")
        self.assertEqual(answer["evidence"], [
            {"kind": "observed_text", "target": "sample", "text": "Fixture observation"}
        ])

    def test_exact_criterion_is_only_verified_for_observed_answered_run(self):
        result = self.run_call(expected_text="Fixture observation")
        self.assertEqual((result["outcome"], result["verification"]), ("verified_completion", "verified"))
        answer_only = self.run_call(expected_text="Fixture answer")
        self.assertEqual((answer_only["outcome"], answer_only["verification"]),
                         ("answer_delivered", "unverified"))
        questions = self.run_call(task="questions", expected_text="Fixture observation")
        self.assertEqual((questions["outcome"], questions["verification"]), ("questions", "unverified"))
        self.assertEqual(questions["questions"], ["Which section?"])

    def test_preserves_backend_outcomes_and_rejects_untrusted_fields(self):
        for outcome in ("max_steps", "stuck", "error"):
            with self.subTest(outcome=outcome):
                result = self.run_call(task=outcome, max_steps=2)
                self.assertEqual((result["outcome"], result["steps"]), (outcome, 2))
        for task, code in (("claim_verified", "invalid_backend_result"),
                           ("out_of_budget", "invalid_backend_result"),
                           ("out_of_scope_evidence", "invalid_backend_result"),
                           ("duplicate", "invalid_backend_result"),
                           ("fail", "backend_failed"),
                           ("oversized", "backend_output_limit")):
            with self.subTest(task=task):
                self.assertEqual(self.run_call(task=task)["code"], code)

    def test_artifact_contains_complete_result_with_digest_and_no_overwrite(self):
        result = self.run_call(task="large", expected_text="Fixture observation")
        self.assertEqual((result["outcome"], result["evidence_count"]), ("verified_completion", 1))
        self.assertNotIn("answer", result)
        artifact = result["artifact"]
        self.assertEqual(artifact["area"], "surf-artifacts")
        self.assertEqual(artifact["path"], f"{self.conversation}/{self.invocation}.json")
        path = self.artifacts / artifact["path"]
        raw = path.read_bytes()
        self.assertEqual((artifact["sha256"], artifact["bytes"]), (hashlib.sha256(raw).hexdigest(), len(raw)))
        self.assertEqual(json.loads(raw)["answer"], "論" * 3000)
        self.assertEqual(self.run_call(task="large")["code"], "artifact_unavailable")
        self.assertEqual(list(path.parent.iterdir()), [path])

    def test_artifact_requires_granted_path_and_refuses_symlink(self):
        self.artifacts.rmdir()
        self.assertEqual(self.run_call(task="large")["code"], "artifact_unavailable")
        self.artifacts.mkdir()
        (self.artifacts / self.conversation).symlink_to(self.root, target_is_directory=True)
        self.assertEqual(self.run_call(task="large")["code"], "artifact_unavailable")
        self.assertFalse((self.root / (self.invocation + ".json")).exists())

    def test_relative_and_absolute_deadlines(self):
        self.assertEqual(self.run_call(task="sleep", timeout_ms=180)["outcome"], "timed_out")
        self.env["ORKESTR_CAPABILITY_DEADLINE_MS"] = str(time.time_ns() // 1_000_000 + 650)
        self.assertEqual(self.run_call(task="sleep")["outcome"], "timed_out")
        self.env["ORKESTR_CAPABILITY_DEADLINE_MS"] = "1"
        self.assertEqual(self.run_call()["code"], "deadline_exceeded")

    def test_cancel_stops_backend_process_group(self):
        with subprocess.Popen(self.command("run"), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, env=self.env) as runner:
            runner.stdin.write(json.dumps(self.request | {"task": "cancel"}).encode())
            runner.stdin.close()
            runner.stdin = None
            started = self.root / "backend-started"
            until = time.monotonic() + 2
            while not started.exists() and time.monotonic() < until:
                time.sleep(0.01)
            runner.send_signal(signal.SIGTERM)
            stdout, stderr = runner.communicate(timeout=2)
        self.assertEqual(stderr, b"")
        self.assertEqual(json.loads(stdout)["outcome"], "cancelled")
        for pid in started.read_text().split():
            status = Path("/proc") / pid / "stat"
            try:
                state = status.read_text().rsplit(")", 1)[1].split()[0]
            except FileNotFoundError:
                continue
            self.assertEqual(state, "Z")

    def test_health_entrypoint_and_unavailable_backend(self):
        health = self.package / "bin/health"
        result = subprocess.run([health], env={}, capture_output=True, timeout=4)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), {"status": "ready", "protocol": 1})
        self.backend.unlink()
        result = subprocess.run([health], env={}, capture_output=True, timeout=4)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(json.loads(result.stdout), {"status": "unavailable", "code": "backend_unavailable"})
        self.assertEqual(self.run_call()["code"], "backend_unavailable")

    def test_run_entrypoint_refuses_direct_call(self):
        result = subprocess.run([self.package / "bin/run"], env={}, input=b"{}",
                                capture_output=True, timeout=4)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["outcome"], "denied")
