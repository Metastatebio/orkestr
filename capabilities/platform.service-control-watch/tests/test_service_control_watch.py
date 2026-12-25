"""Ported from Host tests/test_owner_alerts_ops.py (the owner-account send guard stays in Host).

Everything is synthetic: fake bridge, temp dirs, stubbed policy module. No network, no host state, no real chat ids.
"""
import argparse, http.server, importlib.machinery, importlib.util, io, json, os, subprocess, sys, tempfile, threading, time, unittest
from contextlib import redirect_stderr
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
SBIN = BASE / "bin"
NODE = "node"


def load_script(path, name):
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    module = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    loader.exec_module(module)
    return module


class ServiceControlWatch(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.mod = load_script(SBIN / "orkestr-service-control-watch", "service_control_watch_under_test")
        self.runs = Path(self.tmp.name)
        self.mod.TRAIN_RUNS_DIR, self.mod.TRAIN_RUNS_UID = self.runs, os.getuid()
        self.mod.DEPLOYMENTS_FILE = self.runs / "none"; self.mod.WRAPPER_LOG = self.runs / "none"
        start = time.time() - 3600
        name = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime(start))
        log = self.runs / (name + ".log"); log.write_text("run\n"); log.chmod(0o600); os.utime(log, (start + 400, start + 400))
        self.start, self.name = start, name

    def tearDown(self):
        self.tmp.cleanup()

    def event(self, offset, unit="orkestr-v2-pilot.service", action="stop"):
        return {"unit": unit, "action": action, "realtime_us": int((self.start + offset) * 1e6), "timestamp": "t", "job_id": "1", "message": ""}

    def test_restart_during_a_train_run_is_attributed_to_the_train(self):
        for offset in (5, 399, 400 + 100):
            self.assertEqual(self.mod.attribution(self.event(offset))["source"], "deploy-train")
        self.assertEqual(self.mod.train_attribution(self.event(5))["run"], self.name)

    def test_other_times_units_and_untrusted_logs_are_not_attributed(self):
        self.mod.DEPLOYMENTS_FILE = self.runs / "none"; self.mod.WRAPPER_LOG = self.runs / "none"
        self.assertIsNone(self.mod.attribution(self.event(-1000)))                      # well before the run
        self.assertIsNone(self.mod.attribution(self.event(400 + 1000)))                 # well after it
        self.assertIsNone(self.mod.attribution(self.event(10, unit="caddy.service")))   # not a train-managed unit
        (self.runs / (self.name + ".log")).chmod(0o666)                                  # group/other writable: not trusted
        self.assertIsNone(self.mod.attribution(self.event(10)))
        (self.runs / "notes.log").write_text("x")                                        # not a run-log name
        self.assertEqual(len(self.mod.train_windows()), 0)

    def exercise(self, alert_ok, env=None):
        self.mod.read_state = lambda: {"last_realtime_us": 0}
        self.mod.write_state = lambda state: None
        self.mod.append_json = lambda path, payload: None
        self.mod.journal_events = lambda since, units: [self.event(-5000)]
        self.mod.DEPLOYMENTS_FILE = self.runs / "none"; self.mod.WRAPPER_LOG = self.runs / "none"
        self.mod.sudo_attribution = lambda event: None
        self.mod.alert = lambda events: alert_ok
        os.environ.update(env or {"SERVICE_CONTROL_ALERT_GRACE_SECONDS": "0"})
        os.environ.setdefault("SERVICE_CONTROL_ALERT_GRACE_SECONDS", "0")
        err = io.StringIO()
        try:
            with redirect_stderr(err):
                code = self.mod.check()
        finally:
            os.environ.pop("SERVICE_CONTROL_WATCH_FAIL_ON_ALERT", None)
        return code, err.getvalue()

    def test_a_delivered_alert_exits_zero_and_logs_why(self):
        code, err = self.exercise(True)
        self.assertEqual(code, 0)
        self.assertIn("alerted on 1 unattributed event(s): orkestr-v2-pilot.service stop", err)

    def test_an_undelivered_alert_exits_nonzero_with_a_reason(self):
        code, err = self.exercise(False)
        self.assertEqual(code, 1)
        self.assertIn("ALERT NOT DELIVERED", err)

    def test_fail_on_alert_keeps_the_old_exit_code_but_logs_it(self):
        code, err = self.exercise(True, {"SERVICE_CONTROL_WATCH_FAIL_ON_ALERT": "1", "SERVICE_CONTROL_ALERT_GRACE_SECONDS": "0"})
        self.assertEqual(code, 2)
        self.assertIn("alerted on", err)

    def test_unexpected_errors_are_logged_not_silent(self):
        self.mod.main = lambda: (_ for _ in ()).throw(RuntimeError("journalctl failed"))
        err = io.StringIO()
        with redirect_stderr(err):
            code = self.mod.run()
        self.assertEqual(code, 1)
        self.assertIn("error: RuntimeError: journalctl failed", err.getvalue())


