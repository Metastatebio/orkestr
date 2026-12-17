"""Why a lost input got no final, whether the chat was told, and whether a later reply overtook it.

A lost input is one without a verified final. Most of them are not silent: the
adapter closed the input with a failure notice (its `refused` reason). Some are
overtaken soon after: the owner re-sent or followed up and that answer reached
the chat, or a connected assistant's (V1-local) reply was copied to the chat.
"Overtaken" only means a later reply reached the chat; whether it covers the
request is for a person to check. Only codes and times are kept, never text.
"""
from collections import Counter

# A later reply this long after the input no longer counts as overtaking it.
OVERTAKEN_WINDOW_S = 3 * 3600


def refusal_of(head, own_finals, timestamp):
    """{reason, notice, notice_at} for an input the adapter refused, else None.

    `notice` is 'delivered' when the input's one final export is the refusal
    notice and the adapter acknowledged it delivered; otherwise the export's
    outcome, or 'none' when there is no single notice export."""
    refused = head.get('refused') if isinstance(head, dict) else None
    if not isinstance(refused, dict):
        return None
    reason = refused.get('reason') if isinstance(refused.get('reason'), str) else 'unknown'
    notice, at = 'none', None
    if len(own_finals) == 1 and own_finals[0]['message'].get('refusal'):
        ack = own_finals[0].get('ack') or {}
        notice = ack.get('outcome') or own_finals[0].get('outcome') or 'pending'
        if notice == 'delivered':
            at = timestamp(ack.get('deliveredAt'))
    return dict(reason=reason, notice=notice, notice_at=at)


def local_reply_times(inputs, finals, timestamp):
    """Delivery times of real replies to V1-local requesters (a connected
    assistant, the CLI, the V1 web UI) that were copied into the chat.

    The copy is a pseudo timer input with `local_reply_for`; a copied refusal
    notice is not a reply."""
    times = []
    for value in inputs.values():
        if not value.get('local_reply_for'):
            continue
        exports = finals.get(value.get('remote_id'), [])
        if len(exports) != 1 or exports[0]['message'].get('kind') == 'notice':
            continue
        ack = exports[0].get('ack') or {}
        at = timestamp(ack.get('deliveredAt')) if ack.get('outcome') == 'delivered' else None
        if at is not None:
            times.append(at)
    return sorted(times)


def reason(row):
    """The refusal reason, or the audit status for a lost input that was not refused."""
    return (row.get('refusal') or {}).get('reason') or row.get('status') or 'unknown'


def overtaken_at(lost, rows, local_replies, now, window=OVERTAKEN_WINDOW_S):
    """The first later reply that reached the chat within `window` of the lost input, or None.

    `rows` are the chat's rows (arrived, delivered, author); a later input of
    the same author whose final was delivered counts, as does a copied
    V1-local reply delivered after the input arrived."""
    start, end = lost['arrived'], min(now, lost['arrived'] + window)
    times = [r['delivered'] for r in rows
             if r is not lost and r.get('delivered') is not None and r['arrived'] > start
             and lost.get('author') is not None and r.get('author') == lost['author']]
    times += [at for at in local_replies if at >= start]
    times = [at for at in times if start <= at <= end]
    return min(times) if times else None


def split(lost_rows):
    """Counts for a chat or the whole report: open, overtaken, notices, reasons."""
    return dict(open=sum(1 for r in lost_rows if r.get('overtaken_at') is None),
                overtaken=sum(1 for r in lost_rows if r.get('overtaken_at') is not None),
                noticed=sum(1 for r in lost_rows if r.get('notice') == 'delivered'),
                reasons=Counter(r['reason'] for r in lost_rows))


def reasons_text(reasons, sep=', '):
    """'window_setup_failed x3, deep_run_cancelled' (most frequent first, then by name)."""
    ordered = sorted(reasons.items(), key=lambda item: (-item[1], item[0]))
    return sep.join(name if n == 1 else '%s x%d' % (name, n) for name, n in ordered)
