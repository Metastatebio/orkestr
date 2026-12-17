"""Ported from Host tests/test_owner_alerts_ops.py (the owner-account send guard stays in Host).

Everything is synthetic: fake bridge, temp dirs, stubbed policy module. No network, no host state, no real chat ids.
"""
import argparse, http.server, importlib.machinery, importlib.util, io, json, os, subprocess, sys, tempfile, threading, time, unittest
from contextlib import redirect_stderr
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
BIN = BASE / "bin"
CLASSES = BASE / "config/alert-classes.json"
NODE = "node"


def load_script(path, name):
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    module = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    loader.exec_module(module)
    return module


class FakePolicy:
    """Stands in for post_policy: records the options each alert is prepared with."""
    class Refused(Exception):
        pass
    prepared = []

    @classmethod
    def new_ref(cls):
        return "p-%08d" % len(cls.prepared)

    @classmethod
    def prepare(cls, opts, write=True):
        cls.prepared.append(opts)
        return {"collapsed": False, "route": opts.get("route") or "immediate", "text": opts["text"], "case_id": "#C-0001"}

    @classmethod
    def commit(cls, *a):
        pass

    @classmethod
    def summary_line(cls, *a):
        return "[case]"

    @classmethod
    def note_duplicate(cls, *a):
        return None


def alert(key, severity, title, summary="", **extra):
    base = dict(key=key, severity=severity, title=title, body="", summary=summary, link="", email_subject="", evidence=[], route=None,
                report=False, case=None, case_new=False, case_owner=None, case_title=None, correction_of=None, impact=None, action=None,
                provenance=None, parent_ref=None, auto_context=None)
    base.update(extra)
    return argparse.Namespace(**base)


class AlertClasses(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.mod = load_script(BIN / "orkestr-notify", "orkestr_notify_under_test")
        tmp = Path(self.tmp.name)
        self.mod.LIB, self.mod.CLASSES = tmp, CLASSES
        self.mod.SPOOL, self.mod.RETRY, self.mod.STATE, self.mod.LOCK, self.mod.LOG = tmp / "spool", tmp / "retry", tmp / "state.json", tmp / "lock", tmp / "log.jsonl"
        self.mod.policy = lambda: FakePolicy
        self.mod.prov = lambda: None
        FakePolicy.prepared = []
        self.conf = {"cooldownHours": 6}

    def tearDown(self):
        self.tmp.cleanup()

    def routes(self):
        return [(o["route"], o["dedup_key"]) for o in FakePolicy.prepared]

    def test_no_impact_classes_go_to_the_digest_without_cooldown(self):
        for n in range(3):
            self.mod.enqueue(alert("service-control:%d" % n, "warn", "Unattributed service-control action on host",
                                   "unattributed: orkestr-v2-pilot.service started at 10:0%d:00Z (job=%d)" % (n, 1000 + n)), self.conf)
        self.assertEqual(self.routes(), [("digest", "notify-class:service-control-unattributed")] * 3)
        texts = {o["text"] for o in FakePolicy.prepared}
        self.assertEqual(len(texts), 1, texts)  # identical after masking, so they coalesce in the digest
        self.assertFalse(list((Path(self.tmp.name) / "spool").glob("*.json")) if (Path(self.tmp.name) / "spool").exists() else [])

    def test_work_window_and_app_slow_are_masked(self):
        a = "Conversation 00000000-0000-4000-8000-000000000001; window 11111111-2222-3333-4444-555555555555, generation 770. 1 released input(s)"
        b = "Conversation aaaaaaaa-2222-3333-4444-555555555555; window 99999999-2222-3333-4444-555555555555, generation 771. 2 released input(s)"
        for s in (a, b):
            self.mod.enqueue(alert("window:" + s[:20], "warn", "V2 work window failed to open", s), self.conf)
        for p95, n in ((530, 519), (512, 467)):
            self.mod.enqueue(alert("slow", "warn", "V2 app slow: GET /api/v2/conversation-status p95 %d ms > 500 ms (%d requests)" % (p95, n)), self.conf)
        texts = [o["text"] for o in FakePolicy.prepared]
        self.assertEqual(texts[0], texts[1])
        self.assertEqual(FakePolicy.prepared[2]["title"], FakePolicy.prepared[3]["title"])
        self.assertTrue(all(o["route"] == "digest" for o in FakePolicy.prepared))

    def test_crit_decisions_explicit_routes_and_other_alerts_stay_immediate(self):
        cases = [alert("a", "crit", "Unattributed service-control action on host"),
                 alert("b", "warn", "V2 app slow: GET /x p95 600 ms > 500 ms (10 requests)?"),
                 alert("c", "warn", "V2 app slow: GET /x", route="immediate"),
                 alert("d", "warn", "Disk 84% used on host"),
                 alert("e", "warn", "V2 app slow: report", report=True)]
        for c in cases:
            self.mod.enqueue(c, self.conf)
        self.assertNotIn("digest", [r for r, _ in self.routes()])
        self.assertNotIn("notify-class:app-slow", [d for _, d in self.routes()])

    def test_class_that_keeps_recurring_escalates_once(self):
        for n in range(20):
            self.mod.enqueue(alert("w%d" % n, "warn", "V2 work window failed to open", "Conversation %d" % n), self.conf)
        immediate = [o for o in FakePolicy.prepared if o["route"] != "digest"]
        self.assertEqual(len(immediate), 1)
        self.assertIn("keep failing to open", immediate[0]["title"])
        self.assertTrue(immediate[0]["impact"].startswith("possible:"))

    def test_classes_file_is_valid(self):
        import re
        data = json.loads(CLASSES.read_text())
        for c in data["classes"]:
            re.compile(c["title"]); [re.compile(p) for p, _ in c.get("mask", [])]
            self.assertNotIn("crit", c.get("severities", ["warn"]))
            self.assertEqual(c["route"], "digest")


