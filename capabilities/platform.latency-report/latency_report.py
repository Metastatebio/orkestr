"""Daily full-sample per-chat latency report (input -> Quick delivered, input -> Deep final delivered).

Reuses the TASK-50 linkage (delivery_evidence.collect): every WhatsApp input of the last 24 h,
its exact Fast (Quick) receipt and its verified final receipt. All stores are opened read-only.
No sampling: every admitted input in the window is counted.

  latency_report.py [--dry-run] [--hours 24] [--now EPOCH]

Writes /var/lib/orkestr-coordinator/latency-reports/YYYY-MM-DD.md (Berlin date) and sends a compact
summary (chat names only, no IDs or paths) to the owner operator chat through orkestr-notify.
--dry-run prints the report and the WhatsApp summary; it writes and sends nothing.
"""
import argparse
from datetime import datetime, timezone
import json
import os
import pwd
from pathlib import Path
import subprocess
import sys
import time
from zoneinfo import ZoneInfo

sys.path.insert(0, str(Path(__file__).resolve().parent))
import delivery_evidence  # noqa: E402
import lost_inputs  # noqa: E402

CONFIG = Path('/var/lib/orkestr-coordinator/task-50/config.json')
OUT_DIR = Path('/var/lib/orkestr-coordinator/latency-reports')
NOTIFY = '/usr/local/bin/orkestr-notify'
BERLIN = ZoneInfo('Europe/Berlin')
SLOW_FINAL = 600
DELIVERED = ('delivered_on_time', 'delivered_late')
PENDING = ('awaiting_verified_final', 'awaiting_coordinator', 'long_deep_progressing')
SILENT = ('legitimate_no_reply', 'no_reply_not_settled')


def capture_fast_receipts():
    """Record every verified Fast receipt collect() proves, keyed by the originating input's remote id,
    plus the legacy burst member -> head mapping (a burst member shares its head's Quick)."""
    fast, alias = {}, {}
    original_receipt, original_head = delivery_evidence.post_receipt, delivery_evidence.burst_head

    def post_receipt(*args, **kwargs):
        result = original_receipt(*args, **kwargs)
        if result and kwargs.get('purpose') == 'fast' and result.get('verified'):
            key = result.get('originating_input')
            if key and (key not in fast or result['delivered_at'] < fast[key]):
                fast[key] = result['delivered_at']
        return result

    def burst_head(data, by_remote):
        head = original_head(data, by_remote)
        if head is not None and head is not data and head.get('remote_id'):
            alias[data.get('remote_id')] = head['remote_id']
        return head

    delivery_evidence.post_receipt = post_receipt
    delivery_evidence.burst_head = burst_head
    return fast, alias


def chat_names(config, bindings):
    names = {}
    with delivery_evidence.closing(delivery_evidence.ro(config['core_store'])) as core:
        directory = {row['conversation_id']: row['name'] for row in
                     core.execute('SELECT conversation_id,name FROM conversation_directory')}
    for path in Path(config['bindings_dir']).glob('*.json'):
        if path.stem in bindings:
            try:
                names[path.stem] = directory.get(json.loads(path.read_text()).get('conversation_id')) or 'unnamed chat'
            except (OSError, ValueError):
                names[path.stem] = 'unnamed chat'
    return names


def coordinator_answers(config, bindings, since):
    """Coordinator posts per binding: {binding: sorted answer times (epoch s)}.

    While a chat is attached to the coordinator session its own agent answers NO_REPLY and the coordinator
    answers through V2 conversation posts (author 'coordinator'). Operator alerts (author 'operator') are
    never answers. The time is the WhatsApp delivery time when Core recorded it, else the creation time.
    """
    conversation_of = {}
    for path in Path(config['bindings_dir']).glob('*.json'):
        if path.stem in bindings:
            try:
                conversation_of[path.stem] = json.loads(path.read_text()).get('conversation_id')
            except (OSError, ValueError):
                continue
    result = {}
    with delivery_evidence.closing(delivery_evidence.ro(config['core_store'])) as core:
        by_conversation = {}
        for row in core.execute("SELECT conversation_id,created_ms,delivered_ms FROM conversation_posts "
                                "WHERE author='coordinator' AND created_ms>=?", (int(since * 1000),)):
            by_conversation.setdefault(row['conversation_id'], []).append(
                (row['delivered_ms'] or row['created_ms']) / 1000.0)
    for binding, conversation in conversation_of.items():
        result[binding] = sorted(by_conversation.get(conversation, ()))
    return result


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


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--dry-run', action='store_true')
    parser.add_argument('--hours', type=float, default=24)
    parser.add_argument('--now', type=float, default=None)
    parser.add_argument('--config', default=str(CONFIG), help='audit config (dry-run checks may point core_store elsewhere)')
    args = parser.parse_args()
    assert os.geteuid() == 0, 'run as root (TASK-50 evidence custody checks)'
    os.environ['PYTHONDONTWRITEBYTECODE'] = '1'
    os.umask(0o027)
    config = json.loads(Path(args.config).read_text())
    # The live Core moved (/var/lib/orkestr-core); the report may read it before the shared monitor config is
    # repointed. 'report_core_store' overrides core_store for this report only.
    if config.get('report_core_store'):
        config['core_store'] = config['report_core_store']
    now = args.now or time.time()
    since = now - args.hours * 3600
    fast, alias = capture_fast_receipts()
    audit = delivery_evidence.collect(config, since, now)
    names = chat_names(config, {row['binding'] for row in audit['records']})
    coordinator = coordinator_answers(config, {row['binding'] for row in audit['records']}, since)
    chats = build(audit, fast, alias, names, now, coordinator)
    report = markdown(chats, audit, since, now)
    title, text = summary(chats, audit, now)
    if args.dry_run:
        print(report)
        print('--- WhatsApp summary (dry run, not sent) ---')
        print(title)
        print(text)
        return 0
    OUT_DIR.mkdir(mode=0o750, exist_ok=True)
    path = OUT_DIR / (datetime.fromtimestamp(now, BERLIN).date().isoformat() + '.md')
    temporary = path.with_name('.' + path.name + '.tmp')
    temporary.write_text(report)
    user = pwd.getpwnam('orkestr')
    for target in (OUT_DIR, temporary):
        os.chown(target, user.pw_uid, user.pw_gid)
    os.chmod(temporary, 0o640)
    os.replace(temporary, path)
    # Post policy: a scheduled report Can asked for, so immediate and exempt from the 4-line alert template.
    run = subprocess.run([NOTIFY, '--key', 'latency-report-daily', '--severity', 'info', '--title', title,
                          '--summary', text, '--body', report, '--report', '--route', 'immediate',
                          '--evidence', str(path)], capture_output=True, text=True, timeout=60,
                         env=dict(os.environ, PYTHONDONTWRITEBYTECODE='1'))
    print('report written; notify rc=%d %s' % (run.returncode, run.stdout.strip()[:80]))
    return run.returncode


if __name__ == '__main__':
    sys.exit(main())
