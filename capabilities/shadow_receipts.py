"""Compare normalized observations from two capability decision paths."""

import argparse
import json
import re
import sys
from collections import Counter
from pathlib import Path


REFERENCE = re.compile(r'[0-9a-f]{64}')
ACCESS = frozenset({'allowed', 'denied'})
DECISIONS = frozenset({'allow', 'deny', 'skip', 'error'})
PRIORITIES = frozenset({'routine', 'urgent'})


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def reference(value):
    return isinstance(value, str) and REFERENCE.fullmatch(value) is not None


def fields(value, expected):
    return isinstance(value, dict) and value.keys() == expected


def unique_object(items):
    value = dict(items)
    require(len(value) == len(items), 'duplicate_json_field')
    return value


def observation(value):
    require(fields(value, {'decision', 'effects', 'alerts'}), 'observation_fields')
    decision, effects, alerts = value['decision'], value['effects'], value['alerts']
    require(isinstance(decision, str) and decision in DECISIONS, 'decision')
    require(isinstance(effects, list) and all(map(reference, effects)), 'effect_identity')
    require(isinstance(alerts, list), 'alerts')
    normalized = set()
    for alert in alerts:
        require(fields(alert, {'identity', 'target', 'priority'}), 'alert_fields')
        require(reference(alert['identity']) and reference(alert['target']), 'alert_identity')
        require(isinstance(alert['priority'], str) and alert['priority'] in PRIORITIES, 'alert_priority')
        normalized.add((alert['identity'], alert['target'], alert['priority']))
    require(len(normalized) == len(alerts) and len(set(effects)) == len(effects), 'duplicate_proposed_effect')
    require(decision == 'allow' or (not effects and not alerts), 'effect_on_refusal')
    return decision, set(effects), normalized


class Comparison:
    def __init__(self, capabilities, holds=()):
        self.counts = {capability: Counter() for capability in sorted(capabilities)}
        self.inputs = set()
        self.holds = set(holds)

    def compare(self, item):
        require(fields(item, {'capability', 'input_ref', 'scope_ref', 'expected_access',
                              'legacy', 'candidate', 'candidate_effect_attempts'}), 'receipt_fields')
        cap, input_ref, scope = item['capability'], item['input_ref'], item['scope_ref']
        require(isinstance(cap, str) and cap in self.counts, 'unknown_capability')
        require(reference(input_ref) and reference(scope), 'receipt_identity')
        access = item['expected_access']
        require(isinstance(access, str) and access in ACCESS, 'expected_access')
        attempts = item['candidate_effect_attempts']
        require(type(attempts) is int and attempts >= 0, 'effect_attempt_counter')
        key = (cap, scope, input_ref)
        require(key not in self.inputs, 'duplicate_receipt')
        sides = [observation(side) if side is not None else None
                 for side in (item['legacy'], item['candidate'])]
        self.inputs.add(key)
        counts = self.counts[cap]
        counts['inputs'] += 1
        failures = []
        if attempts:
            failures.append('shadow_effect_attempt')
        if None in sides:
            failures.append('observation_gap')
        else:
            counts['paired'] += 1
            old_decision, old_effects, old_alerts = sides[0]
            new_decision, new_effects, new_alerts = sides[1]
            if access == 'denied':
                counts['denial_tests'] += 1
                if old_decision != 'deny' or new_decision != 'deny':
                    failures.append('denied_access_mismatch')
            elif old_decision == 'deny' or new_decision == 'deny':
                failures.append('unexpected_denial')
            counts['legacy_errors'] += int(old_decision == 'error')
            counts['candidate_errors'] += int(new_decision == 'error')
            changed_alerts = old_alerts ^ new_alerts
            if any(alert[2] == 'urgent' for alert in changed_alerts):
                failures.append('urgent_alert_mismatch')
            counts['legacy_routine_alerts'] += sum(alert[2] == 'routine' for alert in old_alerts)
            counts['routine_alert_differences'] += sum(alert[2] == 'routine' for alert in changed_alerts)
            if old_decision != new_decision or old_effects != new_effects:
                failures.append('decision_or_effect_mismatch')
            if access == 'allowed' and old_decision == new_decision == 'allow' and not failures:
                counts['accepted_tests'] += 1
            if sides[0] == sides[1] and not failures:
                counts['identical'] += 1
        counts.update(failures)
        return {'format': 'orkestr-capability-shadow-receipt-v1', **item, 'failures': failures}

    def summary(self):
        results = {}
        for cap, counts in self.counts.items():
            stops = [reason for reason in ('shadow_effect_attempt', 'observation_gap', 'denied_access_mismatch',
                                          'unexpected_denial', 'urgent_alert_mismatch', 'decision_or_effect_mismatch')
                     if counts[reason]]
            if cap in self.holds:
                stops.append('catalog_hold')
            if counts['candidate_errors'] > counts['legacy_errors']:
                stops.append('increased_failures')
            if counts['routine_alert_differences'] * 20 > counts['legacy_routine_alerts']:
                stops.append('routine_alert_variance_over_five_percent')
            if not counts['accepted_tests'] or not counts['denial_tests']:
                stops.append('insufficient_coverage')
            results[cap] = {'counts': dict(counts), 'stops': stops}
        return {'format': 'orkestr-capability-shadow-summary-v1', 'capabilities': results}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('catalog', type=Path)
    args = parser.parse_args()
    catalog = json.loads(args.catalog.read_bytes(), object_pairs_hook=unique_object)
    require(catalog['format'] == 'orkestr-capability-shadow-enrollment-v1', 'catalog_format')
    packages = {cap: package for row in catalog['rows'].values() for cap, package in row['packages'].items()}
    compare = Comparison(packages, (cap for cap, package in packages.items() if package['status'] != 'in_source'))
    try:
        while line := sys.stdin.buffer.readline(65537):
            require(len(line) <= 65536, 'observation_size')
            item = json.loads(line, object_pairs_hook=unique_object)
            print(json.dumps(compare.compare(item), sort_keys=True))
    except (ValueError, UnicodeError):
        print('Invalid shadow observation; review the paired input source.', file=sys.stderr)
        return 2
    summary = compare.summary()
    print(json.dumps(summary, sort_keys=True))
    return int(any(result['stops'] for result in summary['capabilities'].values()))


if __name__ == '__main__':
    raise SystemExit(main())
