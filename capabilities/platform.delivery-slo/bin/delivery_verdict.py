"""Classify normalized delivery evidence collected by the observer."""

DEEP_PROGRESS_FRESH_SECONDS = 300
DEEP_SILENCE_BREACH_SECONDS = 600
COORDINATOR_TERMINAL = ('conflict', 'expired', 'uncertain_expired')


def evaluate(row, now):
    """Apply the coordinator's silence policy and 10-minute delivery objective."""
    result = {key: row[key] for key in ('key', 'binding', 'public_id', 'remote_id', 'arrived_at', 'author_key')}
    result['refusal'] = row.get('refusal')  # Why the adapter closed it, and whether the chat got the notice.
    result.update(age_seconds=max(0, now - row['arrived_at']), addressed_to_bot=row['addressed_to_bot'],
                  honor_no_reply=row['honor_no_reply'], same_author_followup=row['same_author_followup'])
    proof = row.get('proof', {})
    result['evidence'] = proof
    result['breach'] = False
    progress_at = row.get('last_verified_work_progress_at')
    recent_progress = isinstance(progress_at, (int, float)) and 0 <= now - progress_at <= 600
    result.update(last_verified_work_progress_at=progress_at, recent_verified_work_progress=recent_progress, alert=False)
    fast_problem=bool(row.get('fast_delivery_requires_reconciliation'))
    result['fast_delivery_requires_reconciliation']=fast_problem
    if row.get('terminal_problem'):
        result.update(status=row['terminal_problem'], breach=True, alert=True)
        return result
    coordinator_pending=bool(row.get('coordinator_final_pending') and not proof.get('verified'))
    result['coordinator_final_pending']=coordinator_pending
    if row.get('no_reply') and not coordinator_pending:
        unexpected = not row['honor_no_reply'] or row['same_author_followup'] or row['addressed_to_bot']
        result.update(status='unexpected_no_reply' if unexpected else 'legitimate_no_reply', breach=unexpected, alert=unexpected)
        if not unexpected and not proof.get('silent_verified'):
            result.update(status='no_reply_not_settled', breach=result['age_seconds'] >= 600,
                          alert=result['age_seconds'] >= 3600 or (result['age_seconds'] >= 600 and not recent_progress))
    elif proof.get('verified'):
        elapsed = proof['delivered_at'] - row['arrived_at']
        if elapsed < 0 or proof['delivered_at'] > now + 30:
            result.update(status='invalid_delivery_time', breach=True, alert=True)
        else:
            result.update(status='delivered_on_time' if elapsed <= 600 else 'delivered_late',
                          latency_seconds=round(elapsed, 3), breach=elapsed > 600, alert=elapsed >= 3600)
    else:
        age = result['age_seconds']
        signal = row.get('last_deep_progress_signal_at')
        silence = now - signal if isinstance(signal, (int, float)) and signal <= now + 30 else None
        awaiting = bool(row.get('awaiting_coordinator') or coordinator_pending)
        result.update(awaiting_coordinator=awaiting, deep_run_live=bool(row.get('deep_run_live')),
                      last_deep_progress_signal_at=signal,
                      deep_silence_seconds=round(max(0, silence), 3) if silence is not None else None)
        if age < 600:
            result.update(status='awaiting_verified_final', breach=False, alert=False)
        elif awaiting and age < 3600:
            # The Deep turn is waiting on the coordinator (running wake call or a
            # pending wake record); waking the coordinator about itself is noise.
            result.update(status='awaiting_coordinator', breach=False, alert=False)
        elif (row.get('deep_run_live') and silence is not None and silence < DEEP_SILENCE_BREACH_SECONDS
                and age < 3600):
            # Long but healthy Deep turn: progress export or Core run progress is
            # recent. It becomes a breach only after 10 minutes of silence.
            result.update(status='long_deep_progressing', breach=False, alert=False,
                          progress_fresh=silence <= DEEP_PROGRESS_FRESH_SECONDS)
        else:
            result.update(status='missing_final_over_10min', breach=True,
                          alert=age >= 3600 or not recent_progress)
    if fast_problem:
        result.update(alert=True,alert_reason='fast_delivery_requires_reconciliation')
    return result
