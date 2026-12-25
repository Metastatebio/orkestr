"""Timer stall evaluation and episode state for a bounded Core observation."""
import datetime
import json
import os
import subprocess
import zoneinfo

DAY_MS = 86400000
LATE_PERIODS = 2
RENOTIFY_MS = 12 * 3600 * 1000
NOTIFY = 'orkestr-notify'


def period_ms(schedule):
    """Upper bound of the gap between two due times, or None if the schedule is not understood."""
    kind = schedule[0]
    if kind == 'once':
        return DAY_MS
    if kind == 'interval':
        return int(schedule[1])
    if kind == 'utc_clock':
        return 7 * DAY_MS if schedule[1] else DAY_MS
    if kind == 'zoned_clock':
        return 7 * DAY_MS if schedule[2] is not None else DAY_MS
    if kind == 'calendar':
        days = sorted({int(d) % 7 for d in (schedule[2] or [])})
        if len(days) in (0, 7):
            return DAY_MS
        gaps = [(days[(i + 1) % len(days)] - d) % 7 or 7 for i, d in enumerate(days)]
        return max(gaps) * DAY_MS
    return None


def timezone_of(schedule, skip_tz):
    name = skip_tz or (schedule[1] if len(schedule) > 1 and isinstance(schedule[1], str) else 'UTC')
    try:
        return zoneinfo.ZoneInfo(name)
    except Exception:
        return datetime.timezone.utc


def skipped(ms, dates, tz):
    return datetime.datetime.fromtimestamp(ms / 1000, tz).date().isoformat() in dates


def end_of_day_ms(ms, tz):
    d = datetime.datetime.fromtimestamp(ms / 1000, tz).date() + datetime.timedelta(days=1)
    return int(datetime.datetime(d.year, d.month, d.day, tzinfo=tz).timestamp() * 1000)


def evaluate(rows, now_ms):
    """Return (stalled list of (namespace, generation, reason), counts)."""
    counts = {'enabled': 0, 'paused': 0, 'skipped_date': 0, 'unknown_schedule': 0, 'stalled': 0}
    stalled = []
    for ns, gen, _conv, sched_json, due, armed, cpause, tpause, skips, skip_tz in rows:
        counts['enabled'] += 1
        pause = max(cpause or 0, tpause or 0)
        if pause > now_ms:
            counts['paused'] += 1
            continue
        try:
            schedule = json.loads(sched_json)
            period = period_ms(schedule)
            dates = set(json.loads(skips or '[]'))
        except Exception:
            period, dates, schedule = None, set(), []
        if not armed:
            stalled.append((ns, gen, 'controller_not_armed'))
            continue
        if period is None:
            counts['unknown_schedule'] += 1
            continue
        tz = timezone_of(schedule, skip_tz)
        if dates and skipped(now_ms, dates, tz):
            counts['skipped_date'] += 1
            continue
        effective = max(due or 0, pause)  # a pause that ended recently must not count as lateness
        if dates and due and skipped(due, dates, tz):
            effective = max(effective, end_of_day_ms(due, tz))  # lateness starts after the skipped day
        if due is not None and now_ms - effective > LATE_PERIODS * period:
            stalled.append((ns, gen, 'next_due_overdue'))
    counts['stalled'] = len(stalled)
    return stalled, counts


LONG_PAUSE_MS = 30 * DAY_MS
PAUSE_PREFIX = 'pause:'


def notify_long_pause(conv, label, until, updated, held, now_ms, runner):
    ends = 'with no end date' if until >= 4102444800000 else f'for another {(until - now_ms) // DAY_MS} days'
    since = datetime.datetime.fromtimestamp((updated or 0) / 1000, datetime.timezone.utc).strftime('%Y-%m-%d')
    text = f'Timers of {label} are paused {ends} (set {since}); {held} enabled timer(s) will not run.'
    runner([NOTIFY, '--key', f'v2-timer-long-pause:{conv}', '--severity', 'info', '--title', 'A chat has a very long timer pause',
            '--summary', text, '--body', text,
            '--impact', 'Its scheduled timers are not running until the pause ends.',
            '--action', 'If the pause is intended nothing is needed; otherwise lift it.',
            '--email-subject', '[orkestr] Long timer pause'],
           capture_output=True, text=True, check=True, timeout=20)


def load_state(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def notify(ns, gen, reason, runner):
    what = 'its controller is not armed' if reason == 'controller_not_armed' else 'its next run is more than two periods overdue'
    runner([NOTIFY, '--key', f'v2-timer-stall:{ns[:8]}:{gen}', '--severity', 'warn',
            '--title', 'A durable timer has stopped firing',
            '--summary', f'Timer {ns[:8]} (generation {gen}) is enabled but {what}.',
            '--body', f'Timer {ns[:8]} (generation {gen}) is enabled but {what}.',
            '--impact', 'Its scheduled runs are not happening and nothing else will report it.',
            '--action', 'Check GET /api/v2/timers/<id>; if the hold is durable_owner_enable_required, re-arm with disable then enable.',
            '--email-subject', '[orkestr] Stalled durable timer'],
           capture_output=True, text=True, check=True, timeout=20)


MAX_SINGLE = 5


def notify_summary(n, runner):
    text = f'{n} enabled durable timers are stalled at once.'
    runner([NOTIFY, '--key', 'v2-timer-stall:many', '--severity', 'warn', '--title', 'Many durable timers have stopped firing',
            '--summary', text, '--body', text,
            '--impact', 'Scheduled runs are not happening; the scheduler or Core may be down.',
            '--action', 'Check the V2 pilot and Core health first, then the timers via GET /api/v2/timers/<id>.',
            '--email-subject', '[orkestr] Many stalled durable timers'],
           capture_output=True, text=True, check=True, timeout=20)


def reconcile(stalled, pauses, state_path, now_ms, runner):
    """Apply one observation after the caller has collected a complete snapshot."""
    state = load_state(state_path)
    current = {f'{ns}:{gen}' for ns, gen, _ in stalled}
    paused_now = {PAUSE_PREFIX + p[0] for p in pauses}
    new_state = {k: v for k, v in state.items() if k in current or k in paused_now}  # recovered timers are forgotten
    for conv, label, until, updated, held in pauses:
        k = PAUSE_PREFIX + conv
        if now_ms - new_state.get(k, 0) < DAY_MS:
            continue
        try:
            notify_long_pause(conv, label, until, updated, held, now_ms, runner)
        except (subprocess.SubprocessError, OSError):
            continue  # retried next run; not a stall failure
        new_state[k] = now_ms
    due_now = [(ns, gen, r) for ns, gen, r in stalled if now_ms - new_state.get(f'{ns}:{gen}', 0) >= RENOTIFY_MS]
    sent = failed = 0
    try:
        if len(due_now) > MAX_SINGLE:
            notify_summary(len(stalled), runner)
            sent = 1
            for ns, gen, _ in due_now:
                new_state[f'{ns}:{gen}'] = now_ms
        else:
            for ns, gen, reason in due_now:
                try:
                    notify(ns, gen, reason, runner)
                except (subprocess.SubprocessError, OSError):
                    failed += 1
                    continue
                new_state[f'{ns}:{gen}'] = now_ms
                sent += 1
    except (subprocess.SubprocessError, OSError):
        failed += 1
    os.makedirs(os.path.dirname(state_path), mode=0o700, exist_ok=True)
    tmp = state_path + '.tmp'
    with open(tmp, 'w') as f:
        json.dump(new_state, f)
    os.replace(tmp, state_path)
    return sent, failed
