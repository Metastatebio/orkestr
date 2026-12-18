import hashlib
import importlib.util
import json
from pathlib import Path
import unittest

CAPABILITIES = Path(__file__).resolve().parents[1]
CATALOG = CAPABILITIES / 'source-maps/shadow-enrollment.json'
spec = importlib.util.spec_from_file_location('shadow_receipts', CAPABILITIES / 'shadow_receipts.py')
shadow = importlib.util.module_from_spec(spec)
spec.loader.exec_module(shadow)
CAPABILITY = 'example.fixture'


def ref(value):
    return hashlib.sha256(value.encode()).hexdigest()


def input_at(index, access='allowed', alerts=()):
    def side():
        return {'decision': 'allow' if access == 'allowed' else 'deny', 'effects': [], 'alerts': list(alerts)}

    return {'capability': CAPABILITY, 'input_ref': ref(f'fixture-drive-{index}'),
            'scope_ref': ref('non-pool-fixture'), 'expected_access': access,
            'legacy': side(), 'candidate': side(), 'candidate_effect_attempts': 0}


def alert(target, priority):
    return {'identity': ref('fixture-episode'), 'target': ref(target), 'priority': priority}


class Receipts(unittest.TestCase):
    def setUp(self):
        self.compare = shadow.Comparison([CAPABILITY, 'example.no-samples'])

    def stops(self):
        return self.compare.summary()['capabilities'][CAPABILITY]['stops']

    def test_inventory_denominator_and_manifest_pins(self):
        rows = json.loads(CATALOG.read_bytes())['rows']
        self.assertEqual(len(rows), 35)
        self.assertEqual(sum(not row['packages'] for row in rows.values()), 4)
        counts = {'in_source': 0, 'provenance_hold': 0, 'review_pending': 0}
        known = set()
        for row in rows.values():
            for cap, pin in row['packages'].items():
                self.assertNotIn(cap, known)
                known.add(cap)
                counts[pin['status']] += 1
                if pin['status'] != 'review_pending':
                    raw = (CAPABILITIES.parent / pin['manifest']).read_bytes()
                    self.assertIn(f'id: {cap}\n'.encode(), raw)
                    self.assertEqual(hashlib.sha256(raw).hexdigest(), pin['sha256'])
        self.assertEqual(counts, {'in_source': 19, 'provenance_hold': 2, 'review_pending': 15})

    def test_pairs_decisions_and_counts_a_denial_without_running_an_effect(self):
        allowed = self.compare.compare(input_at(1))
        denied = self.compare.compare(input_at(2, 'denied'))
        self.assertEqual(allowed['failures'], [])
        self.assertEqual(denied['candidate']['decision'], 'deny')
        summary = self.compare.summary()['capabilities']
        self.assertEqual(summary[CAPABILITY]['stops'], [])
        self.assertEqual(summary[CAPABILITY]['counts']['identical'], 2)
        self.assertEqual(summary[CAPABILITY]['counts']['denial_tests'], 1)
        self.assertEqual(summary['example.no-samples']['stops'], ['insufficient_coverage'])

    def test_catalog_hold_survives_identical_receipts(self):
        compare = shadow.Comparison([CAPABILITY], [CAPABILITY])
        compare.compare(input_at(1))
        compare.compare(input_at(2, 'denied'))
        self.assertEqual(compare.summary()['capabilities'][CAPABILITY]['stops'], ['catalog_hold'])

    def test_urgent_retarget_or_downgrade_and_attempt_halt(self):
        item = input_at(1, alerts=[alert('original-owner-route', 'urgent')])
        item['candidate']['alerts'] = [alert('other-route', 'routine')]
        item['candidate_effect_attempts'] = 1
        receipt = self.compare.compare(item)
        self.assertEqual(receipt['failures'], ['shadow_effect_attempt', 'urgent_alert_mismatch'])
        self.assertIn('urgent_alert_mismatch', self.stops())

    def test_missing_observation_access_widening_and_error_increase_halt(self):
        missing = input_at(1)
        missing['candidate'] = None
        self.compare.compare(missing)
        denied = input_at(2, 'denied')
        denied['candidate']['decision'] = 'allow'
        self.compare.compare(denied)
        errored = input_at(3)
        errored['candidate']['decision'] = 'error'
        self.compare.compare(errored)
        self.assertTrue({'observation_gap', 'denied_access_mismatch', 'increased_failures'} <= set(self.stops()))

    def test_routine_variance_uses_same_legacy_denominator(self):
        for i in range(20):
            item = input_at(i, alerts=[alert('fixture-digest', 'routine')])
            if i == 0:
                item['candidate']['alerts'] = []
            self.compare.compare(item)
        self.assertNotIn('routine_alert_variance_over_five_percent', self.stops())
        extra = input_at(20)
        extra['candidate']['alerts'] = [alert('fixture-digest', 'routine')]
        self.compare.compare(extra)
        self.assertIn('routine_alert_variance_over_five_percent', self.stops())

    def test_raw_fields_and_duplicate_receipts_refuse(self):
        item = input_at(1)
        self.compare.compare(item)
        with self.assertRaisesRegex(ValueError, 'duplicate_receipt'):
            self.compare.compare(item)
        with self.assertRaisesRegex(ValueError, 'receipt_fields'):
            self.compare.compare({**item, 'payload': 'fixture payload'})


class RouteFixture:
    """One synthetic route and sink with a shared effect key across route epochs."""

    def __init__(self):
        self.route = ('legacy', 1)
        self.open = True
        self.pending = set()
        self.effects = {}

    def admit(self, route, key):
        if not self.open or route != self.route or key in self.pending or key in self.effects:
            return False
        self.pending.add(key)
        return True

    def settle(self, route, key):
        if route != self.route or key not in self.pending:
            return False
        self.pending.remove(key)
        self.effects[key] = route
        return True

    def handoff(self, route):
        self.open = False
        if self.pending:
            return False
        self.route = (route, self.route[1] + 1)
        self.open = True
        return True


class RouteReversal(unittest.TestCase):
    def test_drained_rollback_fences_late_and_replayed_work(self):
        route = RouteFixture()
        legacy = route.route
        first = ref('first-due-slot')
        self.assertFalse(route.admit(('candidate', 0), first))
        self.assertTrue(route.admit(legacy, first))
        self.assertFalse(route.handoff('candidate'))
        self.assertFalse(route.admit(legacy, ref('next-slot')))
        self.assertTrue(route.settle(legacy, first))
        self.assertTrue(route.handoff('candidate'))
        candidate = route.route
        self.assertFalse(route.admit(candidate, first))
        second = ref('next-slot')
        self.assertTrue(route.admit(candidate, second))
        self.assertFalse(route.handoff('legacy'))
        self.assertTrue(route.settle(candidate, second))
        self.assertTrue(route.handoff('legacy'))
        restored = route.route
        self.assertFalse(route.settle(candidate, second))
        self.assertFalse(route.admit(legacy, ref('third-slot')))
        self.assertFalse(route.admit(restored, second))
        third = ref('third-slot')
        self.assertTrue(route.admit(restored, third))
        self.assertTrue(route.settle(restored, third))
        self.assertEqual(route.effects, {first: legacy, second: candidate, third: restored})
