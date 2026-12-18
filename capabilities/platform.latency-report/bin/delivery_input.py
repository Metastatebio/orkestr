"""Join message intake and independently confirmed provider receipts."""
from contextlib import closing, ExitStack
from datetime import datetime, timezone
import json
from pathlib import Path
import sqlite3

from delivery_receipts import burst_head, post_receipt, timestamp, visible_receipt

MAX_INPUTS_PER_BINDING = 20_000


def read_only(path):
    from v1_runtime.read_receipt_proofs import readonly

    connection = readonly(path.resolve(strict=True))
    try:
        connection.row_factory = sqlite3.Row
        connection.execute('PRAGMA query_only=ON')
        connection.execute('BEGIN')
    except BaseException:
        connection.close()
        raise
    return connection


def source_rows(v1, ledger, thread, since):
    cutoff = datetime.fromtimestamp(since, timezone.utc).isoformat().replace('+00:00', 'Z')
    parents, imports, incoming = {}, {}, []
    for value in v1.execute('SELECT role,source,data FROM orkestr_thread_messages '
                            'WHERE thread_id=? AND created_at>=? ORDER BY position', (thread, cutoff)):
        data = json.loads(value['data'])
        parents[data['id']] = data
        if value['role'] == 'assistant' and data.get('remoteMessageId'):
            imports.setdefault(data['remoteMessageId'], []).append(data)
        elif value['role'] == 'user' and 'whatsapp' in str(value['source']).lower():
            incoming.append(data)
            if len(incoming) > MAX_INPUTS_PER_BINDING:
                raise ValueError('delivery_input_audit_bound')
    inputs = {row['public_id']: json.loads(row['data']) for row in ledger.execute('SELECT public_id,data FROM inputs')}
    exports = {}
    for value in ledger.execute("SELECT export_id,input_id,message,outcome,ack,kind,source_key FROM exports "
                                "WHERE kind IN ('final','progress')"):
        item = dict(value)
        item['message'] = json.loads(item['message'])
        item['ack'] = json.loads(item['ack']) if item['ack'] else None
        exports.setdefault((item['input_id'], item['kind']), []).append(item)
    return inputs, exports, parents, imports, incoming


def inbound(inputs, incoming, excluded, since, now):
    by_remote = {value['remote_id']: value for value in inputs.values()}
    for item in incoming:
        public = item['id']
        data = inputs.get(public)
        author = (data or {}).get('author') or {}
        if public in excluded or (data and data.get('origin')) or author.get('role') not in (None, 'owner', 'member'):
            continue
        arrived = timestamp(item.get('createdAt')) or (data or {}).get('queued_at')
        if arrived is None or not since <= arrived <= now:
            continue
        head = data or dict(public_id=public, remote_id=item.get('remoteMessageId'), phase='not_admitted')
        if head.get('absorbed_into'):
            head = burst_head(data, by_remote)
            if head is None:
                raise ValueError('unproven_burst_parent')
        yield public, arrived, data, head


def joined_receipts(connection, timer_proofs, binding, rows, since, now):
    """Return receipt evidence while leaving Core run attribution to the caller."""
    inputs, exports, parents, imports, incoming = rows
    thread = binding['public_thread_id']
    routes = {}
    for routed in connection.execute('SELECT id,message_id FROM routed WHERE thread_id=?', (thread,)):
        routes.setdefault((thread, routed['message_id']), []).append(routed['id'])
    by_remote = {value['remote_id']: value for value in inputs.values()}
    for public, arrived, data, head in inbound(inputs, incoming, set(binding['excluded_public_ids']), since, now):
        remote = head['remote_id']
        own = exports.get((remote, 'final'), [])
        final = (visible_receipt(own[0], imports, head, binding, connection, routes) if len(own) == 1
                 else dict(verified=False, reason='no_adapter_final' if not own else 'duplicate_adapter_finals'))
        progress = [visible_receipt(item, imports, head, binding, connection, routes, progress=True)
                    for item in exports.get((remote, 'progress'), []) if not item['source_key'].startswith('stalled:')]
        # A grouped Deep member retains its own Fast run and proven reply.
        fast_owner = data if data and head is not data and (data.get('deep_group_of') or {}).get('head') == remote else head
        fast_info = fast_owner.get('first_response') or {}
        fast_id = fast_info.get('remote_id')
        fast_parent = by_remote.get(fast_id)
        fast_exports = exports.get((fast_id, 'final'), [])
        fast = None
        if (fast_parent and (fast_parent.get('first_response_for') or {}).get('input_id') == fast_owner['remote_id']
                and (fast_parent.get('first_response_for') or {}).get('run_id') == fast_info.get('run_id')
                and len(fast_exports) == 1 and fast_exports[0]['export_id'] == fast_info.get('export_id')):
            fast = post_receipt(fast_exports[0], imports, fast_parent, binding, parents, timer_proofs, timestamp, purpose='fast')
        yield dict(public_id=public, arrived_at=arrived, final=final, progress=progress,
                   fast=fast, fast_run_id=fast_info.get('run_id'))


def receipt_counts(root, since, now):
    """Open exact mounted files only and report transport proof coverage."""
    try:
        return _receipt_counts(root, since, now)
    except sqlite3.Error:
        raise ValueError('delivery_sqlite_unavailable') from None


def _receipt_counts(root, since, now):
    counts = dict(inputs=0, verified_finals=0, verified_progress=0, fast_receipt_candidates=0)
    with ExitStack() as stack:
        v1 = stack.enter_context(closing(read_only(root / 'v1.sqlite3')))
        relay = stack.enter_context(closing(read_only(root / 'relay.sqlite3')))
        timer_proofs = stack.enter_context(closing(read_only(root / 'timer-proofs.sqlite3')))
        bindings = sorted((root / 'bindings').glob('*.json'))
        if not bindings:
            raise ValueError('delivery_bindings_missing')
        for path in bindings:
            binding = json.loads(path.read_text())
            if binding.get('revoked'):
                continue
            if path.stem != binding['remote_thread_id']:
                raise ValueError('delivery_binding_scope')
            with closing(read_only(root / 'ledgers' / (path.stem + '.sqlite3'))) as ledger:
                rows = source_rows(v1, ledger, binding['public_thread_id'], since)
            for row in joined_receipts(relay, timer_proofs, binding, rows, since, now):
                counts['inputs'] += 1
                counts['verified_finals'] += row['final']['verified']
                counts['verified_progress'] += sum(item['verified'] for item in row['progress'])
                counts['fast_receipt_candidates'] += bool(row['fast'] and row['fast']['verified'])
    return counts
