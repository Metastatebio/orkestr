"""Alert router (escalation P3): episode dedupe, owner routing, always-wake, shadow mode, flush delivery.

Synthetic temp dirs and a fake policy/sender: no network, no host state, nothing is posted anywhere.
The replay uses a synthetic sighting log; the real 7-day log and the real routes stay in Host.
"""
import argparse, collections, importlib.machinery, importlib.util, json, sys, tempfile, unittest
from pathlib import Path
from unittest import mock

BASE = Path(__file__).resolve().parents[1]
ROUTER = BASE / "config/router.sample.json"
CONF = {"cooldownHours": 6, "threadId": "00000000-0000-4000-8000-000000000001", "chatId": "x@g.us"}


def load_script():
    loader = importlib.machinery.SourceFileLoader("orkestr_notify_router_test", str(BASE / "bin/orkestr-notify"))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    module = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    loader.exec_module(module)
    return module


class FakePolicy:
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


def alert(key, severity, title="t", **extra):
    base = dict(key=key, severity=severity, title=title, body="", summary="", link="", email_subject="", evidence=[], route=None, report=False,
                case=None, case_new=False, case_owner=None, case_title=None, correction_of=None, impact=None, action=None,
                provenance=None, parent_ref=None, auto_context=None)
    base.update(extra)
    return argparse.Namespace(**base)


class Replay(unittest.TestCase):
    """Episode state machine over a synthetic 3-day sighting log (the Host keeps the real 7-day log)."""

    @classmethod
    def setUpClass(cls):
        cls.mod = load_script()
        cls.router = json.loads(ROUTER.read_text())
        t0, day = 1_800_000_000, 86400
        log = [(t0 + i * 300, "team-a-stale", "warn") for i in range(3 * 288)]            # every 5 min for 3 days
        log += [(t0 + i * 300, "team-a-contract", "warn") for i in range(0, 200)]          # then silent for 2.3 days, three times
        for n in (1, 2, 3):
            base = t0 + n * 2.3 * day + 70000 * n
            log += [(base + i * 300, "team-a-contract", "warn") for i in range(10)]
        log += [(t0 + i * 300, "team-b:production:ExamplePublicRouteDown", "crit") for i in range(3 * 288)]
        for n in range(3):  # a development problem that rises, resolves and comes back three times
            base = t0 + n * day
            log += [(base, "team-b:development:ExampleDiskFull", "warn"), (base + 300, "team-b:development:ExampleDiskFull", "crit"),
                    (base + 600, "team-b:development:ExampleDiskFull", "ok")]
        log.sort()
        cls.eps, cls.out = {}, collections.defaultdict(collections.Counter)
        for ts, key, sev in log:
            _, wake = cls.mod.route_decision(cls.router, key, sev, "")
            cls.out[key][cls.mod.episode_step(cls.eps.setdefault(key, {}), sev, ts, cls.router, wake)] += 1

    def posts(self, key):
        c = self.out[key]
        return c["post"] + c["rise"] + c["restart"] + c["remind"]

    def test_a_repeated_case_posts_once_not_once_per_sighting(self):
        self.assertEqual(self.posts("team-a-stale"), 1)
        self.assertGreater(self.out["team-a-stale"]["repeat"], 800)  # every other sighting is a digest count

    def test_a_silent_gap_starts_a_new_problem(self):
        self.assertEqual(self.out["team-a-contract"]["restart"], 3)

    def test_resolution_posts_once_per_episode_and_a_rise_posts(self):
        c = self.out["team-b:development:ExampleDiskFull"]
        self.assertEqual((c["resolve"], c["rise"]), (3, 3))

    def test_production_down_reminds_but_never_floods(self):
        key = "team-b:production:ExamplePublicRouteDown"
        self.assertGreaterEqual(self.out[key]["remind"], 1)
        self.assertLessEqual(self.posts(key), 4)



class Routing(unittest.TestCase):
    def setUp(self):
        self.mod = load_script()
        self.router = json.loads(ROUTER.read_text())

    def route(self, key, sev="warn", title="x"):
        return self.mod.route_decision(self.router, key, sev, title)

    def test_sample_route_keys(self):
        self.assertEqual(self.route("team-a-stale"), ("team-a", False))
        self.assertEqual(self.route("team-a-coverage-stale-83cf3bbe821c7be279c8"), ("team-a", False))
        self.assertEqual(self.route("team-b:development:ExampleDiskFull"), ("team-b", False))
        self.assertEqual(self.route("team-b:production:ExampleTailnetDown", "crit"), ("team-b", False))
        for key in ("disk-watch:/", "dr-watch:unpushed", "monitor-unit-failed:example-sync", "v2-train:ab2a7d76c1a1", "latency-report-daily"):
            self.assertEqual(self.route(key), ("platform", False), key)

    def test_always_wake(self):
        self.assertEqual(self.route("team-b:production:ExamplePublicRouteDown", "crit"), ("team-b", True))
        self.assertEqual(self.route("anything", "crit", "[Example PROD] checkout is down in production"), ("platform", True))
        self.assertEqual(self.route("backup", "warn", "Possible data loss: backup verification failed"), ("platform", True))
        self.assertEqual(self.route("x", "warn", "Security: unauthorized login to the vault"), ("platform", True))
        self.assertFalse(self.route("team-b:development:ExampleDiskFull", "crit")[1])  # DEV never wakes
        self.assertFalse(self.route("team-b:production:ExampleTailnetDown", "crit")[1])

    def test_config_is_valid(self):
        import re
        for rule in self.router["routes"] + self.router["alwaysWake"]:
            for k in ("key", "title"):
                if rule.get(k):
                    re.compile(rule[k])
        for rule in self.router["routes"]:
            self.assertIn(rule["target"], self.router["targets"])
        self.assertIn(self.router["mode"], ("off", "shadow", "live"))


class EnqueueBase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        t = Path(self.tmp.name)
        self.mod = m = load_script()
        m.LIB, m.SPOOL, m.RETRY, m.STATE, m.LOCK, m.LOG = t, t / "spool", t / "retry", t / "state.json", t / "lock", t / "log.jsonl"
        m.CLASSES = t / "no-classes.json"
        m.ROUTER, m.ROUTE_FILE = t / "router.json", t / "route.json"
        m.policy, m.prov = (lambda: FakePolicy), (lambda: None)
        FakePolicy.prepared = []
        self.now = 1_800_000_000.0
        self.write_router("live")
        r = json.loads(ROUTER.read_text())
        m.ROUTE_FILE.write_text(json.dumps({"threads": {
            CONF["threadId"]: {"name": "Platform", "backend": "v2", "conversation": "c-rust"},
            r["targets"]["team-a"]["threadId"]: {"name": "Example Team A", "backend": "v2", "conversation": r["targets"]["team-a"]["conversation"]},
            r["targets"]["team-b"]["threadId"]: {"name": "Example Team B", "backend": "v2", "conversation": r["targets"]["team-b"]["conversation"]}}}))

    def tearDown(self):
        self.tmp.cleanup()

    def write_router(self, mode):
        r = json.loads(ROUTER.read_text())
        r["mode"] = mode
        self.mod.ROUTER.write_text(json.dumps(r))

    def send(self, *a, at=None, **k):
        self.now = at if at is not None else self.now + 300
        with mock.patch.object(self.mod.time, "time", lambda: self.now):
            return self.mod.enqueue(alert(*a, **k), CONF)

    def spooled(self):
        return [json.loads(f.read_text()) for f in sorted(self.mod.SPOOL.glob("*.json"))] if self.mod.SPOOL.exists() else []

    def routes(self):
        return [o["route"] for o in FakePolicy.prepared]


class Enqueue(EnqueueBase):
    def test_repeats_do_not_post_and_go_to_the_digest(self):
        for _ in range(30):
            self.send("team-a-stale", "warn", "Team A data is stale")
        spool = self.spooled()
        self.assertEqual(len(spool), 1)
        self.assertEqual(spool[0]["target"], "team-a")
        self.assertEqual(self.routes(), [None] + ["digest"] * 29)

    def test_long_running_problem_never_reposts_after_the_old_6h_cooldown(self):
        for n in range(3 * 12 * 24):  # three days at the 5-minute cadence
            self.send("team-a-stale", "warn", "Team A data is stale")
        self.assertEqual(len(self.spooled()), 1)

    def test_state_change_posts_once_each(self):
        self.send("team-b:development:ExampleDiskFull", "warn")
        self.send("team-b:development:ExampleDiskFull", "warn")
        self.send("team-b:development:ExampleDiskFull", "crit")  # rise
        self.send("team-b:development:ExampleDiskFull", "crit")
        self.send("team-b:development:ExampleDiskFull", "ok")    # resolution, once
        self.send("team-b:development:ExampleDiskFull", "ok")    # nothing was alerting any more
        self.send("team-b:development:ExampleDiskFull", "warn")  # new problem
        sev = [(i["severity"], i["target"]) for i in self.spooled()]
        self.assertEqual(sev, [("warn", "team-b"), ("crit", "team-b"), ("ok", "team-b"), ("warn", "team-b")])

    def test_platform_resolution_goes_to_the_digest_owned_resolution_does_not(self):
        self.send("disk-watch:/", "warn")
        self.send("disk-watch:/", "ok")
        self.assertIsNone(FakePolicy.prepared[-1]["route"])  # the policy's own mapping: recoveries go to the digest
        self.send("team-a-stale", "warn")
        self.send("team-a-stale", "ok")
        self.assertEqual(FakePolicy.prepared[-1]["route"], "immediate")

    def test_silent_gap_is_a_new_problem(self):
        self.send("team-a-contract", "warn", at=self.now)
        self.send("team-a-contract", "warn", at=self.now + 300)
        self.send("team-a-contract", "warn", at=self.now + 2 * 86400)
        self.assertEqual(len(self.spooled()), 2)

    def test_always_wake_goes_to_owner_thread_and_rust_and_is_reminded(self):
        self.send("team-b:production:ExamplePublicRouteDown", "crit", at=self.now)
        self.assertEqual(sorted(i.get("target", "platform") for i in self.spooled()), ["platform", "team-b"])
        for h in range(1, 40):  # every 30 min for ~20 h: no reminder yet
            self.send("team-b:production:ExamplePublicRouteDown", "crit", at=self.now + 1800)
        self.assertEqual(len(self.spooled()), 2)
        self.send("team-b:production:ExamplePublicRouteDown", "crit", at=self.now + 6 * 3600)  # 24 h since the post: one reminder
        self.assertEqual(len(self.spooled()), 4)

    def test_always_wake_ignores_digest_classes(self):
        self.mod.CLASSES.write_text(json.dumps({"classes": [{"name": "c", "title": "down", "severities": ["warn", "crit"], "route": "digest",
                                                             "mask": [], "escalate": {"count": 99, "window_s": 1, "title": "t", "impact": "i"}}]}))
        self.send("any", "crit", "prod is down in production")
        self.assertEqual([i.get("target", "platform") for i in self.spooled()], ["platform"])

    def test_dev_and_platform_alerts_do_not_wake_rust(self):
        self.send("team-b:development:ExampleDiskFull", "warn")
        self.send("team-a-stale", "warn")
        self.assertEqual({i["target"] for i in self.spooled()}, {"team-b", "team-a"})

    def test_shadow_changes_nothing_but_logs_the_decision(self):
        self.write_router("shadow")
        for _ in range(3):
            self.send("team-a-stale", "warn", "Team A data is stale")
        spool = self.spooled()
        self.assertEqual(len(spool), 1)               # old cooldown path: one post, two cooldown suppressions
        self.assertNotIn("target", spool[0])
        events = [json.loads(l) for l in self.mod.LOG.read_text().splitlines()]
        shadow = [e for e in events if e["event"] == "router_shadow"]
        self.assertEqual([e["episode"] for e in shadow], ["post", "repeat", "repeat"])
        self.assertEqual({e["target"] for e in shadow}, {"team-a"})

    def test_off_or_missing_config_is_the_old_behaviour(self):
        self.mod.ROUTER.unlink()
        for _ in range(3):
            self.send("team-a-stale", "warn", "Team A data is stale")
        self.assertEqual(len(self.spooled()), 1)
        self.assertNotIn("target", self.spooled()[0])
        self.assertFalse([l for l in self.mod.LOG.read_text().splitlines() if "router" in l])

    def test_shadow_continues_an_alert_that_was_already_active(self):
        self.write_router("off")
        self.send("team-a-stale", "warn")
        self.write_router("live")
        self.send("team-a-stale", "warn")
        self.assertEqual(len(self.spooled()), 1)  # cutover must not re-post what is already alerting


class ReviewFixes(Enqueue):
    """Findings of the independent review of PR 483."""

    def test_explicit_route_immediate_callers_are_still_deduped(self):
        for _ in range(4):
            self.send("disk-watch:/", "warn", route="immediate")
        self.assertEqual(len(self.spooled()), 1)
        self.assertEqual(self.routes(), ["immediate"] + ["digest"] * 3)

    def test_owned_resolution_beats_caller_digest_route(self):
        self.send("team-b:development:ExampleDiskFull", "warn")
        self.send("team-b:development:ExampleDiskFull", "ok", route="digest")
        self.assertEqual(FakePolicy.prepared[-1]["route"], "immediate")

    def test_resolution_of_a_digest_only_alert_stays_quiet(self):
        self.send("team-b:development:Y", "warn", route="digest")
        self.send("team-b:development:Y", "ok")
        self.assertNotEqual(FakePolicy.prepared[-1]["route"], "immediate")

    def test_info_between_does_not_swallow_the_next_warning(self):
        self.send("team-b:dev:x", "warn")
        self.send("team-b:dev:x", "info")
        self.send("team-b:dev:x", "ok")
        self.send("team-b:dev:x", "warn", at=self.now + 1800)
        self.assertEqual([i["severity"] for i in self.spooled()], ["warn", "info", "warn"])

    def test_one_off_posts_are_not_episode_deduped(self):
        for _ in range(3):
            self.send("class-escalation:x", "warn", no_class=True)
            self.send("decide", "warn", "Approve this?")
            self.send("report", "warn", report=True)
        self.assertEqual(len(self.spooled()), 3)  # the old 6 h cooldown still applies to the first two keys; reports are format-exempt

    def test_always_wake_resolution_reaches_both_threads(self):
        self.send("team-b:production:ExamplePublicRouteDown", "crit")
        self.send("team-b:production:ExamplePublicRouteDown", "ok")
        got = sorted((i["severity"], i.get("target", "platform")) for i in self.spooled())
        self.assertEqual(got, [("crit", "platform"), ("crit", "team-b"), ("ok", "platform"), ("ok", "team-b")])

    def test_broken_router_config_never_loses_an_alert(self):
        r = json.loads(ROUTER.read_text()); r["routes"] = [{"target": "team-b"}]  # route without a key
        self.mod.ROUTER.write_text(json.dumps(r))
        self.send("anything", "warn")
        self.assertEqual(len(self.spooled()), 1)
        self.assertIn("router_error", self.mod.LOG.read_text())
        r["routes"] = []; r["gapS"] = None
        self.mod.ROUTER.write_text(json.dumps(r))
        self.send("other", "warn")
        self.send("other", "warn")
        self.assertEqual(len(self.spooled()), 2)

    def test_shadow_episode_advances_on_suppressed_sightings(self):
        self.write_router("shadow")
        for _ in range(4):
            self.send("team-a-stale", "warn")
        ep = json.loads(self.mod.STATE.read_text())["team-a-stale"]["ep"]
        self.assertEqual(ep["seen"], self.now)
        self.assertGreater(ep["iv"], 0)


class Flush(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        t = Path(self.tmp.name)
        self.mod = m = load_script()
        m.LIB, m.SPOOL, m.RETRY, m.STATE, m.LOCK, m.LOG = t, t / "spool", t / "retry", t / "state.json", t / "lock", t / "log.jsonl"
        m.ROUTER, m.ROUTE_FILE = t / "router.json", t / "route.json"
        m.prov = lambda: None
        self.r = json.loads(ROUTER.read_text()); self.r["mode"] = "live"
        m.ROUTER.write_text(json.dumps(self.r))
        self.bind(name_ok=True)
        self.posted = []
        self.fail_threads = set()
        m.send_v2 = self.fake_v2
        m.send_whatsapp = lambda text, conf: (_ for _ in ()).throw(AssertionError("direct WhatsApp must not be used"))
        m.send_email = lambda items, conf: (_ for _ in ()).throw(AssertionError("email must not be used"))

    def tearDown(self):
        self.tmp.cleanup()

    def bind(self, name_ok):
        g, mo = self.r["targets"]["team-a"], self.r["targets"]["team-b"]
        self.mod.ROUTE_FILE.write_text(json.dumps({"threads": {
            g["threadId"]: {"name": g["name"] if name_ok else "Renamed", "backend": "v2", "conversation": g["conversation"]},
            mo["threadId"]: {"name": mo["name"], "backend": "v2", "conversation": mo["conversation"]}}}))

    def fake_v2(self, text, conf, items=()):
        self.posted.append((conf["threadId"], text))
        return (conf["threadId"] not in self.fail_threads), "ok v2 post-1"

    def item(self, key, target, at):
        return {"key": key, "severity": "warn", "title": "T " + key, "body": "", "summary": "", "link": "", "email_subject": "", "at": at, "target": target}

    def spool(self, *items):
        for i in items:
            self.mod.spool_write(self.mod.SPOOL, i)

    def test_items_go_to_their_own_thread(self):
        g, mo = self.r["targets"]["team-a"]["threadId"], self.r["targets"]["team-b"]["threadId"]
        self.mod.CONFIG = None
        self.spool(self.item("a", "team-a", 1), self.item("b", "team-b", 2), self.item("c", "platform", 3))
        self.assertEqual(self.mod.flush(CONF, 0, False), 0)
        self.assertEqual(sorted(t for t, _ in self.posted), sorted([g, mo, CONF["threadId"]]))
        self.assertFalse(list(self.mod.SPOOL.glob("*.json")))

    def test_unverified_binding_falls_back_to_rust_with_a_note(self):
        self.bind(name_ok=False)
        self.spool(self.item("a", "team-a", 1))
        self.assertEqual(self.mod.flush(CONF, 0, False), 0)
        self.assertEqual([t for t, _ in self.posted], [CONF["threadId"]])
        self.assertIn("meant for the team-a thread", self.posted[0][1])

    def test_failing_target_falls_back_and_is_never_lost(self):
        self.fail_threads = {self.r["targets"]["team-b"]["threadId"]}
        self.spool(self.item("b", "team-b", 2))
        self.assertEqual(self.mod.flush(CONF, 0, False), 0)
        self.assertEqual([t for t, _ in self.posted], [self.r["targets"]["team-b"]["threadId"], CONF["threadId"]])

    def test_one_group_failing_keeps_only_its_items_queued(self):
        self.fail_threads = {CONF["threadId"]}
        self.mod.send_whatsapp = lambda text, conf: (False, "down")
        self.mod.send_email = lambda items, conf: (False, "down")
        self.mod.record_direct = lambda *a: None
        self.spool(self.item("a", "team-a", 1), self.item("c", "platform", 3))
        self.assertEqual(self.mod.flush(CONF, 0, False), 1)
        retry = [json.loads(f.read_text()) for f in self.mod.RETRY.glob("*.json")]
        self.assertEqual([i["key"] for i in retry], ["c"])

    def test_resolve_target_needs_exact_binding(self):
        self.assertIsNotNone(self.mod.resolve_target(self.r, "team-b", CONF))
        self.assertEqual(self.mod.resolve_target(self.r, "platform", CONF), CONF["threadId"])
        self.assertIsNone(self.mod.resolve_target(self.r, "nope", CONF))
        self.bind(name_ok=False)
        self.assertIsNone(self.mod.resolve_target(self.r, "team-a", CONF))
        self.mod.ROUTE_FILE.write_text("{")
        self.assertIsNone(self.mod.resolve_target(self.r, "team-b", CONF))


if __name__ == "__main__":
    unittest.main()


class W108Acceptance(EnqueueBase):
    """ADR 0006 semantics in one replay: one wake per repeated case, a routine downgrade to the digest, one emergency bypass."""

    def test_one_wake_one_digest_downgrade_one_emergency_bypass(self):
        # 1. A repeated case: 20 sightings, exactly one immediate post (one wake), the rest counted in the digest.
        for _ in range(20):
            self.send("team-a-stale", "warn", "Team A data is stale")
        wakes = [i for i in self.spooled() if i.get("target") == "team-a"]
        self.assertEqual(len(wakes), 1)
        self.assertEqual(self.routes(), [None] + ["digest"] * 19)
        # 2. A routine downgrade: a platform recovery goes to the digest, not to an immediate post.
        FakePolicy.prepared = []
        self.send("disk-watch:/", "warn")
        self.send("disk-watch:/", "ok")
        self.assertIsNone(FakePolicy.prepared[-1]["route"])
        # 3. An emergency bypass: a production outage reaches the owning thread and the platform thread, even when a digest class would absorb it.
        self.mod.CLASSES.write_text(json.dumps({"classes": [{"name": "c", "title": "down", "severities": ["warn", "crit"], "route": "digest",
                                                             "mask": [], "escalate": {"count": 99, "window_s": 1, "title": "t", "impact": "i"}}]}))
        before = len(self.spooled())
        self.send("team-b:production:ExamplePublicRouteDown", "crit", "team-b production is down")
        new = self.spooled()[before:]
        self.assertEqual(sorted(i.get("target", "platform") for i in new), ["platform", "team-b"])
        # 4. NO_REPLY semantics stay with the posting path: info and ok items without an owner decision never produce an immediate post.
        FakePolicy.prepared = []
        self.send("routine-info", "info", "Routine note")
        self.assertIn(FakePolicy.prepared[-1]["route"], (None, "digest"))
