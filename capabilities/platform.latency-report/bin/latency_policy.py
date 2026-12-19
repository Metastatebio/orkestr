"""Render the daily delivery latency report from verified evidence."""
from datetime import datetime
import json
import os
from zoneinfo import ZoneInfo

import lost_inputs

NOTIFY = 'orkestr-notify'
STATE_FORMAT = 'orkestr-latency-report-state-v1'
BERLIN = ZoneInfo('Europe/Berlin')
SLOW_FINAL = 600
DELIVERED = ('delivered_on_time', 'delivered_late')
PENDING = ('awaiting_verified_final', 'awaiting_coordinator', 'long_deep_progressing')
SILENT = ('legitimate_no_reply', 'no_reply_not_settled')


def pct(values, q):
    """Nearest-rank percentile over the full sample."""
    if not values:
        return None
    ordered = sorted(values)
    rank = max(1, -(-len(ordered) * q // 100))
    return ordered[int(rank) - 1]


def dur(seconds):
    if seconds is None:
        return '-'
    seconds = int(round(seconds))
    if seconds < 60:
        return '%ds' % seconds
    if seconds < 3600:
        return '%dm%02ds' % divmod(seconds, 60)
    hours, rest = divmod(seconds, 3600)
    return '%dh%02dm' % (hours, rest // 60)


def local(epoch):
    return datetime.fromtimestamp(epoch, BERLIN).strftime('%m-%d %H:%M:%S') if epoch is not None else '-'


def stats(values):
    return dict(count=len(values), p50=pct(values, 50), p95=pct(values, 95), max=max(values) if values else None)


def build(audit, fast, alias, names, now, coordinator=None):
    coordinator = coordinator or {}
    chats = {}
    for row in audit['records']:
        chat = chats.setdefault(row['binding'], dict(inputs=0, quick=[], final=[], slow=0, lost=[], pending=0,
                                                     silent=0, no_quick=0, rows=[]))
        chat['inputs'] += 1
        arrived = row['arrived_at']
        quick_at = fast.get(row['remote_id']) or fast.get(alias.get(row['remote_id']))
        quick = quick_at - arrived if quick_at is not None and quick_at >= arrived else None
        if quick is None:
            chat['no_quick'] += 1
        else:
            chat['quick'].append(quick)
        final = row.get('latency_seconds') if row['status'] in DELIVERED else None
        delivered = row['evidence'].get('delivered_at') if final is not None else None
        if final is None and row['status'] not in DELIVERED:
            # A coordinator post after the input is that input's answer (first such post wins).
            posts = [at for at in coordinator.get(row['binding'], ()) if arrived <= at <= now]
            if posts:
                delivered, final = posts[0], posts[0] - arrived
                row = dict(row, status='answered_by_coordinator')
        if final is not None:
            chat['final'].append(final)
            chat['slow'] += final > SLOW_FINAL
            kind = 'late' if final > SLOW_FINAL else 'ok'
        elif row['status'] in PENDING:
            chat['pending'] += 1
            kind = 'pending'
        elif row['status'] in SILENT:
            chat['silent'] += 1
            kind = 'silent'
        else:
            chat['lost'].append(row)
            kind = 'lost'
        chat['rows'].append(dict(arrived=arrived, quick=quick, final=final, delivered=delivered, kind=kind,
                                 status=row['status'], age=now - arrived, author=row.get('author_key'),
                                 reason=lost_inputs.reason(row) if kind == 'lost' else None,
                                 notice=(row.get('refusal') or {}).get('notice') if kind == 'lost' else None))
    result = []
    for binding, chat in chats.items():
        # Worst = lost first (oldest first), then the slowest delivered finals.
        lost = sorted((r for r in chat['rows'] if r['kind'] == 'lost'), key=lambda r: -r['age'])
        local = audit.get('local_replies', {}).get(binding, [])
        for r in lost:
            r['overtaken_at'] = lost_inputs.overtaken_at(r, chat['rows'], local, now)
        done = sorted((r for r in chat['rows'] if r['final'] is not None), key=lambda r: -r['final'])
        result.append(dict(name=names.get(binding, 'unnamed chat'), inputs=chat['inputs'], quick=stats(chat['quick']),
                           final=stats(chat['final']), slow=chat['slow'], lost=len(chat['lost']),
                           lost_split=lost_inputs.split(lost), lost_rows=lost,
                           pending=chat['pending'], silent=chat['silent'], no_quick=chat['no_quick'],
                           worst=(lost + done)[:3]))
    result.sort(key=lambda c: (-c['lost_split']['open'], -c['lost'], -c['slow'], -(c['final']['max'] or 0),
                               c['name'].lower()))
    return result


def lost_total(chats):
    """The report-wide split of every chat's lost inputs."""
    return lost_inputs.split([r for c in chats for r in c['lost_rows']])


def markdown(chats, audit, since, now):
    total = lambda key: sum(c[key] for c in chats)
    split = lost_total(chats)
    lines = ['# Latency report %s (Europe/Berlin)' % datetime.fromtimestamp(now, BERLIN).date().isoformat(), '',
             'Window: %s -> %s (Berlin), full sample, no sampling.' % (local(since), local(now)),
             'Quick = input -> verified Fast (Quick) WhatsApp delivery. Final = input -> verified Deep final '
             'WhatsApp delivery (TASK-50 receipt chain), or the first coordinator post after the input '
             'while the chat is attached to the coordinator session. Lost = no verified final and not a legitimate no-reply '
             'and no longer in progress. Each lost input shows its reason (the adapter\'s refusal code, or the audit '
             'status) and whether its failure notice reached the chat. Overtaken = a later reply reached the chat '
             'within %dh (the same author\'s later input was answered, or a connected assistant\'s reply was copied to '
             'the chat); check whether it covers the request. Open = no such reply. Percentiles are nearest-rank.'
             % (lost_inputs.OVERTAKEN_WINDOW_S // 3600), '',
             'Totals: chats=%d inputs=%d quick=%d finals=%d finals>10min=%d lost=%d (open=%d overtaken=%d '
             'notice_sent=%d) pending=%d silent=%d source_errors=%d' % (
                 len(chats), total('inputs'), sum(c['quick']['count'] for c in chats),
                 sum(c['final']['count'] for c in chats), total('slow'), total('lost'), split['open'],
                 split['overtaken'], split['noticed'], total('pending'), total('silent'), len(audit['source_errors'])),
             '',
             '| Chat | Inputs | Quick n | Quick p50 | Quick p95 | Quick max | Final n | Final p50 | Final p95 | '
             'Final max | >10 min | Lost | Pending | Silent |',
             '|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|']
    for c in chats:
        q, f = c['quick'], c['final']
        lines.append('| %s | %d | %d | %s | %s | %s | %d | %s | %s | %s | %d | %d | %d | %d |' % (
            c['name'].replace('|', '/'), c['inputs'], q['count'], dur(q['p50']), dur(q['p95']), dur(q['max']),
            f['count'], dur(f['p50']), dur(f['p95']), dur(f['max']), c['slow'], c['lost'], c['pending'], c['silent']))
    lines += ['', '## Worst 3 per chat', '']
    for c in chats:
        if not c['worst']:
            continue
        lines.append('### %s' % c['name'])
        for r in c['worst']:
            if r['kind'] == 'lost':
                lines.append('- input %s: LOST (%s), quick %s' % (local(r['arrived']), lost_detail(r), dur(r['quick'])))
            else:
                lines.append('- input %s -> final %s: %s, quick %s' % (
                    local(r['arrived']), local(r['delivered']), dur(r['final']), dur(r['quick'])))
        lines.append('')
    if split['reasons']:
        lines += ['## Lost inputs by reason', '']
        for name, count in sorted(split['reasons'].items(), key=lambda item: (-item[1], item[0])):
            rows = [r for c in chats for r in c['lost_rows'] if r['reason'] == name]
            lines.append('- %s: %d (notice sent %d, overtaken %d, open %d)' % (
                name, count, sum(r['notice'] == 'delivered' for r in rows),
                sum(r['overtaken_at'] is not None for r in rows), sum(r['overtaken_at'] is None for r in rows)))
        lines.append('')
    if audit['source_errors']:
        lines += ['## Source errors (chats not counted)', '']
        lines += ['- %s %s' % (e.get('kind'), e.get('reason')) for e in audit['source_errors']]
    return '\n'.join(lines).rstrip() + '\n'


def lost_detail(r):
    notice = 'notice sent' if r.get('notice') == 'delivered' else 'no notice' if r.get('notice') in (None, 'none') \
        else 'notice %s' % r['notice']
    after = ('overtaken by a reply at %s' % local(r['overtaken_at']) if r.get('overtaken_at') is not None
             else 'open, no final after %s' % dur(r['age']))
    return '%s; %s; %s' % (r['reason'], notice, after)


def lost_entry(c):
    if not c['lost']:
        return ''
    split = c['lost_split']
    return ' lost:%d[%s]%s' % (c['lost'], lost_inputs.reasons_text(split['reasons'], ','),
                               ' open:%d' % split['open'] if split['open'] else '')


def summary(chats, audit, now):
    # The owner summary leaves out synthetic probe chats; the report file keeps them.
    chats = [c for c in chats if "health-probe" not in c["name"] and "canary" not in c["name"]]
    total_lost, total_slow = sum(c['lost'] for c in chats), sum(c['slow'] for c in chats)
    split = lost_total(chats)
    lost = ('%d (open %d, notices %d/%d; %s)' % (total_lost, split['open'], split['noticed'], total_lost,
                                                 lost_inputs.reasons_text(split['reasons']))
            if total_lost else '0')
    head = 'inputs %d, finals %d, >10min %d, lost %s, chats %d%s' % (
        sum(c['inputs'] for c in chats), sum(c['final']['count'] for c in chats), total_slow, lost, len(chats),
        ', source errors %d' % len(audit['source_errors']) if audit['source_errors'] else '')
    entries = ['%s q%s/%s f%s/%s%s%s' % (c['name'], dur(c['quick']['p50']), dur(c['quick']['p95']),
                                        dur(c['final']['p50']), dur(c['final']['p95']),
                                        ' >10m:%d' % c['slow'] if c['slow'] else '',
                                        lost_entry(c)) for c in chats]
    # orkestr-notify shows at most 4 summary lines of ~200 chars: pack the worst chats first.
    lines, current = [head], ''
    for entry in entries:
        candidate = (current + '; ' + entry) if current else entry
        if len(candidate) > 195 and current:
            lines.append(current)
            current = entry
            if len(lines) == 4:
                break
        else:
            current = candidate
    if current and len(lines) < 4:
        lines.append(current)
    shown = sum(line.count(';') + 1 for line in lines[1:])
    if shown < len(entries) and len(lines[-1]) < 180:
        lines[-1] += ' (+%d)' % (len(entries) - shown)
    return 'Daily latency %s (p50/p95, Berlin)' % datetime.fromtimestamp(now, BERLIN).strftime('%d %b'), '\n'.join(lines)


def render_report(audit, fast, alias, names, now, since, coordinator):
    """Return full Markdown and the legacy scheduled notice fields."""
    chats = build(audit, fast, alias, names, now, coordinator)
    report = markdown(chats, audit, since, now)
    title, text = summary(chats, audit, now)
    return report, title, text


def report_date(now):
    return datetime.fromtimestamp(now, BERLIN).date().isoformat()


def already_reported(root, now):
    """True when the report for this Berlin date is recorded. A missing or unreadable record publishes."""
    try:
        value = json.loads((root / 'state.json').read_bytes())
    except (OSError, ValueError):
        return False
    return (isinstance(value, dict) and value.get('format') == STATE_FORMAT
            and value.get('last_report_date') == report_date(now))


def record_report(root, now):
    """Atomically record the published Berlin date, which the next scheduled run compares."""
    path = root / 'state.json'
    temporary = path.with_name('.state.json.tmp')
    with open(temporary, 'w') as stream:
        json.dump({'format': STATE_FORMAT, 'last_report_date': report_date(now), 'last_report_at': now},
                  stream, sort_keys=True)
        stream.write('\n')
        stream.flush()
        os.fchmod(stream.fileno(), 0o600)
        os.fsync(stream.fileno())
    os.replace(temporary, path)


def publish_report(root, now, report, title, text, notify=None):
    """Store the rendered report in capability state and pass its notice to the caller."""
    if notify is None:
        from report_notice import submit
        notify = submit
    root.mkdir(mode=0o750, exist_ok=True)
    path = root / (report_date(now) + '.md')
    temporary = path.with_name('.' + path.name + '.tmp')
    temporary.write_text(report)
    os.chmod(temporary, 0o640)
    os.replace(temporary, path)
    return notify([
        NOTIFY, '--key', 'latency-report-daily', '--severity', 'info', '--title', title,
        '--summary', text, '--body', report, '--report', '--route', 'immediate',
        '--evidence', str(path),
    ])
