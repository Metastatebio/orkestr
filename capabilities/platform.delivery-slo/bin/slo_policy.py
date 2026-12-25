"""Delivery SLO incidents and summaries from a verified delivery audit."""
from collections import Counter
from datetime import datetime, timezone
import hashlib
import json
import os


def write(path, value):
    temporary = path.with_name('.' + path.name + '.' + str(os.getpid()))
    fd = os.open(temporary, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    with os.fdopen(fd, 'w') as stream:
        json.dump(value, stream, indent=2)
        stream.write('\n')
        stream.flush()
        os.fsync(stream.fileno())
    os.replace(temporary, path)


def summarize(audit):
    statuses = Counter(row['status'] for row in audit['records'])
    days = {}
    for row in audit['records']:
        day = datetime.fromtimestamp(row['arrived_at'], timezone.utc).date().isoformat()
        days.setdefault(day, Counter())[row['status']] += 1
    return dict(at=audit['at'], since=audit['since'], totals=audit['totals'], counts=dict(statuses),
                source_errors=audit['source_errors'], source_pending=audit.get('source_pending', []), days={day: dict(count) for day, count in days.items()},
                breaches=sum(row['breach'] for row in audit['records']),
                alert_qualified=sum(row['alert'] for row in audit['records']),
                proof_scope='exact inbound parent, adapter final, V1 final import and independently confirmed relay receipts',
                policy_basis='current conversation honor_no_reply; same author follow-up within30min; explicit bot mention/reply',
                historical_audit_is_not_continuous_clean_delivery=True)


def reconcile(audit, state, now):
    """Persist per-input incidents; progress never resolves one, receipts do."""
    incidents = state.setdefault('incidents', {})
    alerts, recoveries = [], []
    for row in audit['records']:
        prior = incidents.get(row['key'])
        resolved = (row['status'] in ('delivered_on_time', 'delivered_late', 'legitimate_no_reply')
                    and not row.get('fast_delivery_requires_reconciliation'))
        if row['alert'] and prior is None:
            incidents[row['key']] = dict(first_observed=now, status=row['status'], notified=False,
                                         resolved=resolved, binding=row['binding'], public_id=row['public_id'])
            alerts.append(row)
        elif prior and not prior.get('resolved') and resolved:
            prior.update(resolved=True, resolved_at=now, status=row['status'])
            recoveries.append(row)
        if prior and not prior.get('notified') and row['alert']:
            alerts.append(row)
    for error in audit['source_errors']:
        key = 'source:' + error['binding']
        if key not in incidents or incidents[key].get('resolved'):
            # A recurrence after a verified restore is a new incident, not silence.
            incidents[key] = dict(first_observed=now, status='source_evidence_unavailable', notified=False, resolved=False)
            alerts.append(dict(key=key, status='source_evidence_unavailable'))
        elif not incidents[key].get('notified'):
            alerts.append(dict(key=key, status='source_evidence_unavailable'))
    current_errors = {'source:' + error['binding'] for error in audit['source_errors']}
    for key, prior in incidents.items():
        if ('source:global' not in current_errors and key.startswith('source:')
                and not prior.get('resolved') and key not in current_errors):
            prior.update(resolved=True, resolved_at=now)
            recoveries.append(dict(key=key, status='source_evidence_restored'))
    return {row['key']: row for row in alerts}, {row['key']: row for row in recoveries}


def aged_reminders(state, now):
    return {key: value for key, value in state.get('incidents', {}).items()
            if not value.get('resolved') and value.get('notified')
            and now - value['first_observed'] > 3600
            and now - value.get('last_wake', value['first_observed']) >= 3600}


def reconcile_audit(root, config, audit, now, notify):
    """Apply one audit to capability state and emit notifications through the caller."""
    summary = summarize(audit)
    state_path = root / 'state.json'
    if state_path.exists():
        state = json.loads(state_path.read_text())
    else:
        baseline_path = root / 'backlog-24h.json'
        baseline_bytes = baseline_path.read_bytes()
        assert hashlib.sha256(baseline_bytes).hexdigest() == config['acknowledged_audit_sha256']
        baseline = json.loads(baseline_bytes)
        state = dict(activation_at=config['activation_at'], incidents={}, last_daily=datetime.now(timezone.utc).date().isoformat())
        for row in baseline['records']:
            if row['alert']:
                state['incidents'][row['key']] = dict(first_observed=now, status=row['status'], notified=True,
                    resolved=row['status']=='delivered_late', baseline_reported=True,
                    binding=row['binding'], public_id=row['public_id'])
    alerts, recoveries = reconcile(audit, state, now)
    aged = aged_reminders(state, now)
    if (audit['source_errors'] or audit.get('source_pending')
            or any(not item.get('resolved') for item in state['incidents'].values())):
        state['clean_since'] = None
    elif alerts:
        state['clean_since'] = now
    else:
        state['clean_since'] = state.get('clean_since') or now
    summary['continuous_clean_seconds'] = max(0, now - state['clean_since']) if state['clean_since'] else 0
    summary['seven_clean_days_proven'] = summary['continuous_clean_seconds'] >= 7 * 86400
    write(root / 'latest.json', dict(summary=summary, records=audit['records']))
    if alerts or recoveries or aged:
        samples = [key.split(':', 1)[0][:8] + '/' + key.rsplit(':', 1)[-1][:8] + ':' + row.get('alert_reason',row['status'])
                   for key, row in list(alerts.items())[:12]]
        aged_samples = [key.split(':', 1)[0][:8] + '/' + key.rsplit(':', 1)[-1][:8] for key in list(aged)[:12]]
        notify('Delivery SLO: new breaches=%d, verified recoveries=%d, aged open=%d (state incidents >1h unresolved: %s). %s. '
               'Claude-only; no owner notice or automatic repair. task-50/latest.json.'
               % (len(alerts), len(recoveries), len(aged), ', '.join(aged_samples) or '-', ', '.join(samples)),
               wake=bool(alerts))  # aged-only (historical) reminders are logged, not woken (lead 2026-11-01)
        for key in alerts:
            state['incidents'][key]['notified'] = True
        for key in {*alerts, *aged}:
            state['incidents'][key]['last_wake'] = now
    today = datetime.now(timezone.utc).date().isoformat()
    if state.get('last_daily') != today:
        previous = state.get('last_daily')
        notify('Delivery SLO daily UTC %s: %s; source errors=%d; continuous coverage since%s. '
               'Partial first day; no retrospective7day clean claim. task-50/daily-%s.json.'
               % (previous, json.dumps(summary['days'].get(previous, {})), len(audit['source_errors']),
                  config['activation_at'], previous), wake=False)
        write(root / ('daily-' + previous + '.json'), dict(summary=summary, day=previous, activation_at=config['activation_at']))
        state['last_daily'] = today
    write(state_path, state)
    return summary
