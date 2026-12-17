"""Read-only evidence for logical replies, independent of adapter progress/state flags."""
from contextlib import ExitStack, closing
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import os
import re
import sqlite3
import stat
from lost_inputs import local_reply_times, refusal_of
from coordinator_receipts import (coordinator_handoffs, coordinator_post_proof, coordinator_post_times,
                                  coordinator_posts, post_receipt)

# Non-terminal Core run states that mean the input still has work in progress.
CORE_LIVE_RUN_STATES_SQL = "('starting','running','awaiting_acceptance')"


def timestamp(value):
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return value
    try:
        parsed = datetime.fromisoformat(value.replace('Z', '+00:00'))
        return parsed.timestamp() if parsed.tzinfo else None
    except (AttributeError, ValueError, OverflowError):
        return None


# A healthy long Deep turn is not a breach while it keeps visibly working.
DEEP_PROGRESS_FRESH_SECONDS = 300
DEEP_SILENCE_BREACH_SECONDS = 600
COORDINATOR_TERMINAL = ('conflict', 'expired', 'uncertain_expired')
DEFAULT_NATIVE_SESSION_ROOTS = ('/home/orkestr/.codex/sessions',)
# A freshly created binding or an input younger than about one monitor cycle can
# race the Core/V1/ledger writers; such a failure is reported as pending, not as
# an error. It becomes source_evidence_unavailable once it outlives the grace.
SOURCE_GRACE_SECONDS = 120


def iso(value):
    return datetime.fromtimestamp(value, timezone.utc).isoformat(timespec='milliseconds').replace('+00:00', 'Z')


def deep_run_activity(core, conversation, message_id, now):
    """Core-authoritative Deep run liveness and latest provider progress at `now` (read-only).

    A run counts as live at `now` when Core still holds it in a live state, or when it
    produced observations after `now` (only possible in a retrospective replay)."""
    result = dict(live=False, progress_at=None, native_sessions=[])
    if not message_id:
        return result
    try:
        runs = core.execute("SELECT id,state,native_session_id,provider_kind FROM production_runs "
                            "WHERE conversation_id=? AND role='deep' AND message_id=?", (conversation, message_id)).fetchall()
        cutoff = iso(now)
        for run in runs:
            latest = core.execute("SELECT max(e.occurred_at) FROM production_observations o JOIN events e ON e.id=o.event_id "
                                  "WHERE o.run_id=? AND o.kind='progress' AND e.occurred_at<=?", (run['id'], cutoff)).fetchone()[0]
            later = core.execute("SELECT 1 FROM production_observations o JOIN events e ON e.id=o.event_id "
                                 "WHERE o.run_id=? AND e.occurred_at>? LIMIT 1", (run['id'], cutoff)).fetchone()
            if run['state'] in ('starting', 'running', 'awaiting_acceptance') or later:
                result['live'] = True
                if run['native_session_id'] and run['provider_kind'] == 'codex':
                    result['native_sessions'].append(run['native_session_id'])
            at = timestamp(latest) if latest else None
            if at is not None and (result['progress_at'] is None or at > result['progress_at']):
                result['progress_at'] = at
    except sqlite3.Error:
        return dict(live=False, progress_at=None, native_sessions=[])
    return result


def session_wake_running(roots, native_session, message_id, now, tail=8388608):
    """True when the Codex turn for this exact Core message has a started, unfinished
    orkestr-coordinator-wake call at `now`. The turn is identified by the UserMessage
    client_id, which Core sets to the input's message_id."""
    if not native_session or not message_id or not re.fullmatch(r'[0-9a-f-]{36}', native_session):
        return False
    paths = [path for root in roots for path in Path(root).glob('*/*/*/rollout-*-' + native_session + '.jsonl')]
    if len(paths) != 1:
        return False
    cutoff = iso(now)
    current, target, done, starts, finished = None, None, set(), {}, {}
    with paths[0].open('rb') as stream:
        stream.seek(0, os.SEEK_END)
        start = max(0, stream.tell() - tail)
        stream.seek(start)
        lines = stream.read().splitlines()
    if start:
        lines = lines[1:]
    for line in lines:
        if not (b'task_started' in line or b'task_complete' in line or b'UserMessage' in line
                or b'orkestr-coordinator-wake' in line):
            continue
        try:
            record = json.loads(line)
        except ValueError:
            continue
        if str(record.get('timestamp', '')) > cutoff:
            break
        payload = record.get('payload') or {}
        kind = payload.get('type')
        item = payload.get('item') or {}
        if kind == 'task_started':
            current = payload.get('turn_id')
        elif kind == 'task_complete':
            done.add(payload.get('turn_id'))
        elif kind == 'item_completed' and item.get('type') == 'UserMessage' and item.get('client_id') == message_id:
            target = payload.get('turn_id')
        elif kind == 'item_completed' and item.get('type') == 'CommandExecution':
            if 'orkestr-coordinator-wake' in json.dumps(item.get('command')):
                turn = payload.get('turn_id')
                finished[turn] = finished.get(turn, 0) + 1
        elif kind in ('custom_tool_call', 'function_call') and record.get('type') == 'response_item':
            text = str(payload.get('input') or payload.get('arguments') or '')
            if 'orkestr-coordinator-wake' in text and '--wait' in text:
                starts[current] = starts.get(current, 0) + 1
    return bool(target and target not in done and starts.get(target, 0) > finished.get(target, 0))


def wake_queue(path, limit=2097152):
    """Bounded tail of the coordinator wake queue: waiting records only, never request text."""
    try:
        with open(path, 'rb') as stream:
            stream.seek(0, os.SEEK_END)
            start = max(0, stream.tell() - limit)
            stream.seek(start)
            lines = stream.read().splitlines()
    except FileNotFoundError:
        return []
    if start:
        lines = lines[1:]
    records = []
    for line in lines:
        try:
            value = json.loads(line)
        except ValueError:
            continue
        if not isinstance(value, dict) or value.get('wait') is not True or not isinstance(value.get('id'), str):
            continue
        at = timestamp(value.get('at'))
        if at is None:
            continue
        records.append(dict(id=value['id'], thread=value.get('thread'), at=at,
                            wait_seconds=value.get('wait_seconds') if isinstance(value.get('wait_seconds'), int) else 120,
                            source=(value.get('source_input') or {}).get('public_id'),
                            identity_unverified=bool(value.get('identity_unverified'))))
    return records


def wake_pending(record, outbox, replies, now):
    """Whether the coordinator still owes an answer to this wake record at `now`."""
    if record['at'] > now or now - record['at'] > 7200:
        return False
    if not re.fullmatch(r'\d{8}T\d{6}Z-\d{1,12}', record['id']):
        return False
    state = None
    if outbox:
        path = Path(outbox) / (record['id'] + '.json')
        try:
            info = path.lstat()
            if stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid() and not info.st_mode & 0o077 and info.st_size <= 65536:
                state = json.loads(path.read_text())
        except (OSError, ValueError):
            state = None
    if state is not None:
        if state.get('post_id'):
            # Retrospective replay only: the post was submitted after `now`.
            return (state.get('last_attempt_ms') or 0) > now * 1000
        return state.get('state') not in COORDINATOR_TERMINAL
    if replies:
        reply = Path(replies) / (record['id'] + '.md')
        try:
            if reply.stat().st_mtime <= now and reply.stat().st_size:
                return False
        except OSError:
            pass
    return now <= record['at'] + record['wait_seconds']


def sha(value):
    return hashlib.sha256(value.encode()).hexdigest()


def ro(path):
    db = sqlite3.connect(Path(path).resolve(strict=True).as_uri() + '?mode=ro', uri=True, timeout=5)
    db.row_factory = sqlite3.Row
    db.execute('PRAGMA query_only=ON')
    return db


def group_source_ok(final, head):
    """A real input's final names itself as `sourceInputId`; only a grouped Deep
    head's one final (V2 #377) quotes the group's LAST folded input instead."""
    source = final['message'].get('sourceInputId')
    if not source or source == head['remote_id']:
        return True
    group = head.get('deep_group') or {}
    return bool(final['message'].get('quoteSource') is True and group.get('inputs')
                and source == group.get('last') and source in group['inputs'])


def burst_head(data, by_remote):
    """The head that settles a folded input, or None when the fold is unproven.

    Legacy intake bursts list the member in the head's `burst`. A grouped Deep
    turn (V2 #377, deep_group.py) folds it via `deep_group_of.head` and lists it
    in the head's `deep_group.inputs`; it settles with the head's one final."""
    head = by_remote.get(data['absorbed_into'])
    if head is None or head.get('remote_id') != data['absorbed_into']:
        return None
    if data['remote_id'] in head.get('burst', []):
        return head
    group = head.get('deep_group') or {}
    if ((data.get('deep_group_of') or {}).get('head') == head['remote_id']
            and data['remote_id'] in (group.get('inputs') or ()) and not head.get('absorbed_into')):
        return head
    return None


def visible_receipt(final, imports, head, binding, relay, routes, progress=False):
    """Prove the adapter export's exact parent, V1 import and confirmed relay chunks."""
    if not progress and not group_source_ok(final, head):
        return dict(verified=False, reason='final_source_input_mismatch')
    matches = imports.get(final['export_id'], [])
    if len(matches) != 1:
        return dict(verified=False, reason='missing_or_duplicate_v1_import', imports=len(matches))
    local = matches[0]
    phases = ('commentary', 'progress', 'progress_update') if progress else ('final_answer', 'final')
    if (local.get('role') != 'assistant' or local.get('phase') not in phases
            or local.get('parentMessageId') != head['public_id']
            or local.get('remoteThreadId') != binding['remote_thread_id']):
        return dict(verified=False, reason='final_scope_mismatch')
    if final['message'].get('noReply'):
        ack = final.get('ack') or {}
        silent = (final.get('outcome') == 'no_reply' and ack.get('outcome') == 'no_reply'
                  and ack.get('parentPublicMessageId') == head['public_id']
                  and ack.get('localMessageId') == local['id'] and not ack.get('connectorMessageIds'))
        return dict(verified=False, silent_verified=silent, reason='no_reply', imports=1)
    if final['message'].get('refusal') or (head.get('refused') and not progress):
        return dict(verified=False, reason='failure_notice_is_not_an_answer')
    routed = routes.get((binding['public_thread_id'], head['public_id']), [])
    if len(routed) != 1:
        return dict(verified=False, reason='missing_or_duplicate_relay_parent')
    relay_input = routed[0]
    payload = sha(relay_input + ':' + local['id'])
    row = relay.execute('SELECT json_array_length(chunks) FROM reply_payloads WHERE id=?', (payload,)).fetchone()
    chunks = row[0] if row else 0
    if not isinstance(chunks, int) or not 1 <= chunks <= 64:
        return dict(verified=False, reason='missing_relay_chunk_inventory')
    request_ids, providers = [], []
    for index in range(chunks):
        request = 'reply:' + sha(relay_input + ':' + local['id'] + ':' + str(index))
        request_ids.append(request)
        row = relay.execute("SELECT p.provider_ids FROM reply_receipts p JOIN replies r ON r.id=p.id "
                            "WHERE p.id=? AND r.state='sent'", (request,)).fetchone()
        ids = json.loads(row[0]) if row else []
        if not ids or not all(isinstance(value, str) and value for value in ids):
            return dict(verified=False, reason='missing_confirmed_provider_receipt')
        providers.extend(ids)
    outbox = 'scoped-relay:' + sha('\n'.join(request_ids))[:40]
    if (local.get('deliveryState') != 'delivered' or local.get('mirrorOutboxJobId') != outbox
            or local.get('whatsappMessageIds') != providers):
        return dict(verified=False, reason='v1_relay_receipt_mismatch')
    ack = final.get('ack')
    if ack and (ack.get('outcome') != 'delivered' or ack.get('parentPublicMessageId') != head['public_id']
                or ack.get('localMessageId') != local['id'] or ack.get('outboxJobId') != outbox
                or ack.get('connectorMessageIds') != providers):
        return dict(verified=False, reason='adapter_ack_receipt_mismatch')
    delivered = timestamp(local.get('deliveredAt'))
    if delivered is None:
        return dict(verified=False, reason='missing_receipt_timestamp')
    return dict(verified=True, delivered_at=delivered, provider_receipts=len(providers), imports=1,
                export=final['export_id'], local_message=local['id'], adapter_ack_pending=not bool(ack))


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


def collect(config, since, now):
    """Collect a bounded audit; never retain message text, contacts or provider IDs."""
    records, errors, pending, totals = [], [], [], dict(bindings=0, inbound=0, excluded=0, pseudo_inputs=0)
    local_replies = {}
    grace = config.get('source_grace_seconds', SOURCE_GRACE_SECONDS)
    with ExitStack() as stack:
        v1 = stack.enter_context(closing(ro(config['v1_store'])))
        relay = stack.enter_context(closing(ro(config['relay_store'])))
        core = stack.enter_context(closing(ro(config['core_store'])))
        transport = stack.enter_context(closing(ro(config['transport_store'])))
        timer_proofs = stack.enter_context(closing(ro(config['timer_proof_store'])))
        handoffs=coordinator_handoffs(config.get('coordinator_handoffs_dir'))
        coordinator_root = Path(config['coordinator_handoffs_dir']).parent if config.get('coordinator_handoffs_dir') else None
        wake_path = config.get('wake_queue') or (coordinator_root / 'wake.jsonl' if coordinator_root else None)
        wakes = wake_queue(wake_path) if wake_path else []
        replies_dir = coordinator_root / 'replies' if coordinator_root else None
        session_roots = config.get('native_session_roots', DEFAULT_NATIVE_SESSION_ROOTS)
        settings = {row['conversation_id']: bool(row['honor_no_reply']) for row in
                    core.execute('SELECT conversation_id,honor_no_reply FROM conversation_settings')}
        # Core has no settings row until a setting is changed; it then applies
        # ConversationSettings::defaults (honor_no_reply=true) for that conversation.
        core_conversations = {row['id'] for row in core.execute('SELECT id FROM conversations')}
        routes = {}
        for row in relay.execute('SELECT id,thread_id,message_id FROM routed'):
            routes.setdefault((row['thread_id'], row['message_id']), []).append(row['id'])
        for path in sorted(Path(config['bindings_dir']).glob('*.json')):
            current_arrived = None
            try:
                binding = json.loads(path.read_text())
                if binding.get('revoked'):
                    continue
                bid, thread = binding['remote_thread_id'], binding['public_thread_id']
                assert path.stem == bid
                totals['bindings'] += 1
                ledger = stack.enter_context(closing(ro(Path(config['ledger_dir']) / (bid + '.sqlite3'))))
                inputs = {row['public_id']: json.loads(row['data']) for row in ledger.execute('SELECT public_id,data FROM inputs')}
                by_remote = {value['remote_id']: value for value in inputs.values()}
                finals, progresses = {}, {}
                for value in ledger.execute("SELECT export_id,input_id,message,outcome,ack,kind,source_key FROM exports WHERE kind IN ('final','progress')"):
                    item = dict(value)
                    item['message'] = json.loads(item['message'])
                    item['ack'] = json.loads(item['ack']) if item['ack'] else None
                    (finals if item['kind']=='final' else progresses).setdefault(item['input_id'], []).append(item)
                local_replies[bid] = local_reply_times(inputs, finals, timestamp)
                windows = [dict(value) for value in core.execute('SELECT id,state,generation FROM execution_windows '
                           'WHERE conversation_id=? ORDER BY generation', (binding['conversation_id'],))]
                own_run_states = {value['id']: value['state'] for value in core.execute(
                    "SELECT id,state FROM production_runs WHERE conversation_id=? AND role='deep'", (binding['conversation_id'],))}
                own_fast_runs = {value['id'] for value in core.execute(
                    "SELECT id FROM production_runs WHERE conversation_id=? AND role='fast'", (binding['conversation_id'],))}
                # Core is authoritative for run liveness; the adapter's matched_runs
                # can lag a freshly claimed Deep run (moteks e43dd3fc, 2026-10-26).
                live_core_messages = {value['message_id'] for value in core.execute(
                    "SELECT message_id FROM production_runs WHERE conversation_id=? AND role IN ('deep','fast') "
                    "AND state IN " + CORE_LIVE_RUN_STATES_SQL, (binding['conversation_id'],))}
                incoming, imports, parents = [], {}, {}
                for value in v1.execute('SELECT id,role,source,created_at,data FROM orkestr_thread_messages '
                                        'WHERE thread_id=? AND created_at>=? ORDER BY position',
                                        (thread, datetime.fromtimestamp(since, timezone.utc).isoformat().replace('+00:00', 'Z'))):
                    data = json.loads(value['data'])
                    parents[data['id']] = data
                    if value['role'] == 'assistant' and data.get('remoteMessageId'):
                        imports.setdefault(data['remoteMessageId'], []).append(data)
                    elif value['role'] == 'user' and 'whatsapp' in str(value['source']).lower():
                        incoming.append(data)
                assert len(incoming) <= config.get('max_inputs_per_binding', 20000), 'input_audit_bound_exceeded'
                excluded = set(binding['excluded_public_ids'])
                posts = coordinator_posts(core, binding['conversation_id'],inputs)
                post_times = coordinator_post_times(core, binding['conversation_id'], since)
                for item in incoming:
                    public = item['id']
                    if public in excluded:
                        totals['excluded'] += 1
                        continue
                    data = inputs.get(public)
                    if data and data.get('origin'):
                        totals['pseudo_inputs'] += 1
                        continue
                    author = (data or {}).get('author') or {}
                    if author.get('role') not in (None, 'owner', 'member'):
                        continue
                    arrived = timestamp(item.get('createdAt')) or (data or {}).get('queued_at')
                    if arrived is None or arrived < since or arrived > now:  # a --now replay never sees later inputs
                        continue
                    current_arrived = arrived
                    head = data or dict(public_id=public, remote_id=item.get('remoteMessageId'), phase='not_admitted')
                    if head.get('absorbed_into'):
                        head = burst_head(data, by_remote)
                        assert head is not None and public in inputs, 'unproven_burst_parent'
                    # A grouped Deep member keeps its own Fast watch (deep_group.py).
                    fast_owner = data if data and head is not data and (data.get('deep_group_of') or {}).get('head') == head['remote_id'] else head
                    # Runs a parallel slot deferred or failed back to the writer never answer it.
                    head_runs = [run for run in head.get('matched_runs', []) if run not in set(head.get('parallel_deferred') or ())]
                    own = finals.get(head['remote_id'], [])
                    proof = (visible_receipt(own[0], imports, head, binding, relay, routes) if len(own) == 1
                             else dict(verified=False, reason='no_adapter_final' if not own else 'duplicate_adapter_finals'))
                    linked = posts.get((head.get('intake') or {}).get('message_id'), set())
                    answers = []
                    for pseudo in inputs.values():
                        if (pseudo.get('post') or {}).get('id') not in linked:
                            continue
                        exports = finals.get(pseudo['remote_id'], [])
                        if len(exports) == 1:
                            receipt = post_receipt(exports[0], imports, pseudo, binding, parents, timer_proofs, timestamp)
                            if receipt:
                                answers.append(receipt)
                    if answers and not proof.get('verified'):
                        proof = min(answers, key=lambda value: value['delivered_at'])
                    # A coordinator post in the same conversation after the input is its answer (attached chat).
                    if not proof.get('verified'):
                        proof = coordinator_post_proof(post_times, arrived, now) or proof
                    progress_at = []
                    fast_proof={}
                    fast_info=fast_owner.get('first_response') or {}
                    fast_parent=by_remote.get(fast_info.get('remote_id'))
                    fast_exports=finals.get(fast_info.get('remote_id'),[])
                    if (fast_parent and (fast_parent.get('first_response_for') or {}).get('input_id')==fast_owner['remote_id']
                            and (fast_parent.get('first_response_for') or {}).get('run_id')==fast_info.get('run_id')
                            and fast_info.get('run_id') in own_fast_runs
                            and len(fast_exports)==1 and fast_exports[0]['export_id']==fast_info.get('export_id')):
                        fast_proof=post_receipt(fast_exports[0],imports,fast_parent,binding,parents,timer_proofs,timestamp,purpose='fast') or {}
                        if fast_proof.get('verified'):progress_at.append(fast_proof['delivered_at'])
                    for update in progresses.get(head['remote_id'], []):
                        if update.get('source_key', '').startswith('stalled:'):
                            continue
                        receipt = visible_receipt(update, imports, head, binding, relay, routes, progress=True)
                        if receipt.get('verified'):
                            progress_at.append(receipt['delivered_at'])
                    progress_at = [value for value in progress_at if value <= now + 30]
                    # Any delivered progress export (adapter ack) counts as a liveness
                    # signal for a long Deep turn, never as delivery of the final.
                    signals = list(progress_at)
                    for update in progresses.get(head['remote_id'], []):
                        ack = update.get('ack') or {}
                        at = timestamp(ack.get('deliveredAt')) if ack.get('outcome') == 'delivered' else None
                        if at is not None and at <= now and not update.get('source_key', '').startswith('stalled:'):
                            signals.append(at)
                    handoff=handoffs.get((thread,binding['conversation_id'],head['public_id'],head['remote_id']))
                    if handoff and not core.execute('SELECT 1 FROM reasoning_inbox WHERE conversation_id=? AND message_id=?',(binding['conversation_id'],handoff['core_message_id'])).fetchone():
                        raise ValueError('unproven_coordinator_handoff_input')
                    terminal = handoff.get('problem') if handoff and not proof.get('verified') else None
                    if head.get('refused'):
                        terminal = 'input_refused'
                    elif (head.get('phase') != 'completed'
                          and (head.get('activity') or {}).get('problem') == 'no_running_task'
                          and not any(own_run_states.get(run) == 'running' for run in head_runs)
                          and (head.get('intake') or {}).get('message_id') not in live_core_messages):
                        terminal = 'no_running_task'
                    elif any(own_run_states.get(run) in ('failed','lost','blocked') for run in head_runs):
                        terminal = 'own_deep_failed'
                    elif head.get('phase') != 'completed' and windows and windows[-1]['state']=='reconciliation_required':
                        terminal = 'reconciliation_required'
                    deep_live, awaiting = False, False
                    # A receipt timestamped after `now` (replay or clock skew) is not yet a delivery.
                    if not (proof.get('verified') and proof.get('delivered_at', now + 1) <= now) and not terminal:
                        message_id = (head.get('intake') or {}).get('message_id')
                        activity = deep_run_activity(core, binding['conversation_id'], message_id, now)
                        deep_live = activity['live']
                        if activity['progress_at'] is not None:
                            signals.append(activity['progress_at'])
                        awaiting = any(wake_pending(record, config.get('coordinator_handoffs_dir'), replies_dir, now)
                                       for record in wakes if record['thread'] == thread
                                       and (record['source'] == head['public_id'] if record['source']
                                            else arrived - 5 <= record['at'] <= arrived + 3600))
                        if not awaiting and deep_live:
                            try:
                                awaiting = any(session_wake_running(session_roots, native, message_id, now)
                                               for native in activity['native_sessions'])
                            except OSError:
                                awaiting = False
                    routed = routes.get((thread, public), [])
                    quote, body = False, item.get('text') or ''
                    if len(routed) == 1:
                        q = transport.execute('SELECT from_me,resolved FROM group_input_quote WHERE id=?', (routed[0],)).fetchone()
                        quote = bool(q and q['from_me'] and q['resolved'])
                    mentions = config.get('bot_mentions', {}).get(binding['account_id'], [])
                    mention = any(re.search(r'(?<!\w)@' + re.escape(value) + r'(?!\w)', body, re.IGNORECASE) for value in mentions)
                    honor = settings.get(binding['conversation_id'])
                    if honor is None:
                        if binding['conversation_id'] not in core_conversations:
                            raise ValueError('missing_conversation_reply_policy')
                        honor = True  # Core ConversationSettings::defaults
                    records.append(dict(key=bid + ':' + public, binding=bid, public_id=public,
                        remote_id=(data or {}).get('remote_id'), arrived_at=arrived,
                        author_key=sha(str(author['id'])) if author.get('id') else None,
                        honor_no_reply=honor,
                        addressed_to_bot=bool((quote or mention) and re.search(r'[?？]', body)),
                        same_author_followup=False, proof=proof, terminal_problem=terminal,
                        last_verified_work_progress_at=max(progress_at) if progress_at else None,
                        last_deep_progress_signal_at=max(signals) if signals else None,
                        deep_run_live=deep_live, awaiting_coordinator=awaiting,
                        fast_delivery_requires_reconciliation=bool(fast_info.get('delivery_blocker') and not fast_proof.get('verified')),
                        coordinator_final_pending=bool(handoff and not proof.get('verified')),
                        no_reply=bool(not proof.get('verified') and len(own) == 1 and own[0]['message'].get('noReply')),
                        refusal=refusal_of(head, own, timestamp)))
                    totals['inbound'] += 1
            except (OSError, ValueError, KeyError, sqlite3.Error, AssertionError) as error:
                entry = dict(binding=path.stem, kind=type(error).__name__, reason=str(error) if isinstance(error, AssertionError) else 'source_evidence_unavailable')
                try:
                    binding_age = now - path.stat().st_mtime
                except OSError:
                    binding_age = None
                young_input = current_arrived is not None and now - current_arrived < grace
                young_binding = binding_age is not None and binding_age < grace
                if young_input or young_binding:
                    entry.update(status='source_pending', grace_seconds=grace,
                                 cause='young_input' if young_input else 'new_binding')
                    pending.append(entry)
                else:
                    errors.append(entry)
        groups = {}
        for record in records:
            if record['author_key']:
                groups.setdefault((record['binding'], record['author_key']), []).append(record)
        for group in groups.values():
            group.sort(key=lambda row: row['arrived_at'])
            for first, second in zip(group, group[1:]):
                first['same_author_followup'] = 0 < second['arrived_at'] - first['arrived_at'] <= 1800
    return dict(records=[evaluate(row, now) for row in records], source_errors=errors, source_pending=pending, totals=totals,
                local_replies=local_replies,
                at=datetime.fromtimestamp(now, timezone.utc).isoformat(), since=datetime.fromtimestamp(since, timezone.utc).isoformat())
