"""Ported from Host tests/test_owner_alerts_ops.py (the owner-account send guard stays in Host).

Everything is synthetic: fake bridge, temp dirs, stubbed policy module. No network, no host state, no real chat ids.
"""
import argparse, http.server, importlib.machinery, importlib.util, io, json, os, subprocess, sys, tempfile, threading, time, unittest
from contextlib import redirect_stderr
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
CLASSES = BASE / "config/alert-classes.json"
NODE = "node"


def load_script(path, name):
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    module = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    loader.exec_module(module)
    return module


class Report(unittest.TestCase):
    def test_report_counts_before_and_after(self):
        mod = load_script(BASE / "bin/alert_class_report.py", "alert_class_report_under_test")
        classes = json.loads(CLASSES.read_text())["classes"]
        post = lambda emoji, what, impact="not stated by the sender": "%s #C-0001 · What happened: %s\nImpact on you: %s\nAction/decision: none requested from you\nSource: x" % (emoji, what, impact)
        posts = [(1, post("⚠️", "V2 app slow: GET /a p95 600 ms > 500 ms (10 requests)")),
                 (2, post("⚠️", "V2 app slow: GET /a p95 700 ms > 500 ms (12 requests)")),
                 (3, post("\U0001f6a8", "V2 app failing: metrics endpoint did not answer")),
                 (4, "\U0001f514 2 alerts\n\n" + post("⚠️", "Unattributed service-control action on h — unattributed: orkestr-v2-pilot.service stopped at 10:00:01Z (job=5)")
                  + "\n\n" + post("⚠️", "Disk 84% used on h")),
                 (5, "\U0001f5d2️ Daily digest 09 Nov · 3 items")]
        report = mod.analyse(posts, classes)
        self.assertEqual(report["posts_immediate_before"], 4)
        self.assertEqual(report["posts_immediate_after"], 2)  # the crit post and the batch that still holds the disk warning
        self.assertEqual(report["digest_lines_after"]["app-slow"], 1)
        self.assertEqual(report["no_impact_immediate_posts_after"], 1)  # the disk warning


if __name__ == "__main__":
    unittest.main()
