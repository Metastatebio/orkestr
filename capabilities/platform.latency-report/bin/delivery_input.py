"""Join message intake and independently confirmed provider receipts."""
from collections import defaultdict
from contextlib import closing, ExitStack
from datetime import datetime, timezone
import json
import re
import sqlite3
import time

from core_read import ReadRefused, request
from delivery_receipts import burst_head, post_receipt, sha, timestamp, visible_receipt
from delivery_verdict import evaluate
from lost_inputs import local_reply_times, refusal_of

MAX_INPUTS_PER_BINDING = 20_000
ADAPTER_EVIDENCE = "adapter-evidence.sqlite3"
MAX_EVIDENCE_AGE_SECONDS = 180
COORDINATOR_REPLY = re.compile(
    r'coordinator-input:([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}):answer'
)


def wal_without_sidecar(path):
    """A WAL database whose last writer closed it and removed the sidecars."""
    with path.open('rb') as stream:
        header = stream.read(20)
    return header[18:20] == b'\x02\x02' and not path.with_name(path.name + '-wal').exists()


def read_only(path):
    from v1_runtime.read_receipt_proofs import readonly

    path = path.resolve(strict=True)
    if wal_without_sidecar(path):
        # The closed file is complete. Without immutable=1, SQLite would need
        # to create the -shm file beside a read-only mount.
        connection = sqlite3.connect(path.as_uri() + '?mode=ro&immutable=1', uri=True, timeout=1)
    else:
        connection = readonly(path)
    try:
        connection.row_factory = sqlite3.Row
        connection.execute('PRAGMA query_only=ON')
        connection.execute('BEGIN')
    except BaseException:
        connection.close()
        raise
    return connection


def binding_sources(root, stack):
    published = root / ADAPTER_EVIDENCE
    if published.exists():
        if time.time() - published.stat().st_mtime > MAX_EVIDENCE_AGE_SECONDS:
            raise ValueError('adapter_evidence_stale')
        bundle = stack.enter_context(closing(read_only(published)))
        return bundle, [(row['binding_id'], row['modified_at'], row['data'], row['available'])
                        for row in bundle.execute('SELECT * FROM bindings ORDER BY binding_id')]
    return None, [(path.stem, path.stat().st_mtime, path, True)
                  for path in sorted((root / 'bindings').glob('*.json'))]


def binding_data(identity, entry):
    binding = json.loads(entry.read_bytes() if hasattr(entry, 'read_bytes') else entry)
    if identity != binding['remote_thread_id']:
        raise ReadRefused('delivery_binding_scope')
    return binding


def binding_rows(root, v1, bundle, binding, since, available):
    identity = binding['remote_thread_id']
    if bundle is not None:
        if not available:
            raise ReadRefused('adapter_evidence_pending')
        return source_rows(v1, bundle, binding['public_thread_id'], since, identity)
    with closing(read_only(root / 'ledgers' / (identity + '.sqlite3'))) as ledger:
        return source_rows(v1, ledger, binding['public_thread_id'], since)



def source_rows(v1, ledger, thread, since, binding_id=None):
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
    predicate, params = (' WHERE binding_id=?', (binding_id,)) if binding_id is not None else ('', ())
    inputs = {row['public_id']: json.loads(row['data']) for row in ledger.execute(
        'SELECT public_id,data FROM inputs' + predicate, params)}
    exports = {}
    for value in ledger.execute(
            'SELECT export_id,input_id,message,outcome,ack,kind,source_key FROM exports' + predicate
            + (' AND ' if predicate else ' WHERE ') + "kind IN ('final','progress')", params):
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


def joined_receipts(connection, timer_proofs, binding, rows, since, now, *, context=False):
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
        row = dict(public_id=public, arrived_at=arrived, final=final, progress=progress,
                   fast=fast, fast_run_id=fast_info.get('run_id'))
        if context:
            row.update(data=data or {}, head=head, fast_owner=fast_owner,
                       fast_info=fast_info, final_exports=own, relay_input=routes.get((thread, public), []))
        yield row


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
        bundle, bindings = binding_sources(root, stack)
        if not bindings:
            raise ValueError('delivery_bindings_missing')
        for identity, _, entry, available in bindings:
            binding = binding_data(identity, entry)
            if binding.get('revoked'):
                continue
            rows = binding_rows(root, v1, bundle, binding, since, available)
            for row in joined_receipts(relay, timer_proofs, binding, rows, since, now):
                counts['inputs'] += 1
                counts['verified_finals'] += row['final']['verified']
                counts['verified_progress'] += sum(item['verified'] for item in row['progress'])
                counts['fast_receipt_candidates'] += bool(row['fast'] and row['fast']['verified'])
    return counts

def intakes(conversation, since_ms, fetch=request):
    """Read the bounded, text-free Core intake and run projection."""
    filters = {'conversation': conversation, 'since_ms': since_ms, 'limit': 50}
    rows, seen = {}, set()
    for _ in range(500):
        page = fetch('delivery-intakes', query=filters)
        for row in page['items']:
            key = row['message_id']
            if key in rows:
                raise ReadRefused('duplicate_core_intake')
            rows[key] = row
        after, resume = page['next_after'], page.get('resume_cursor')
        if after is None and resume is None:
            return rows
        cursor = (after, resume)
        if cursor in seen:
            break
        seen.add(cursor)
        filters.pop('after', None)
        filters.pop('resume', None)
        filters.update(after=after) if after is not None else filters.update(resume=resume)
    raise ReadRefused('delivery_intake_bound')


def intake(data, core):
    claim = data.get('intake') or {}
    if claim.get('status') != 'accepted':
        return None
    row = core.get(claim.get('message_id'))
    key = (data.get('keys') or {}).get('message')
    if (row is None or any(claim.get(field) != row[field] for field in ('event_id', 'sequence'))
            or key is not None and key != row['request_key']):
        raise ReadRefused('unproven_core_intake')
    return row


def valid_receipt(receipt, arrived, now):
    return receipt and receipt['verified'] and arrived <= receipt['delivered_at'] <= now


def coordinator_receipt(post, candidates, exports, imports, binding, parents, timer_proofs, arrived, now):
    choices = []
    for pseudo in candidates:
        edge = exports.get((pseudo['remote_id'], 'final'), [])
        if len(edge) == 1:
            proof = post_receipt(edge[0], imports, pseudo, binding, parents, timer_proofs, timestamp)
            if valid_receipt(proof, arrived, now):
                choices.append(proof)
    if choices:
        return min(choices, key=lambda row: row['delivered_at'])
    if post['inbox_parent']['status'] == 'sequence_anchor' and post['delivered_ms'] is not None:
        proof = dict(verified=True, delivered_at=post['delivered_ms'] / 1000,
                     coordinator_post=post['post_id'], core_sequence_parent=True)
        if valid_receipt(proof, arrived, now):
            return proof
    return None


def audit_binding(relay, transport, timer_proofs, binding, rows, core, posts, settings, config, since, now):
    inputs, exports, parents, imports, incoming = rows
    input_text = {item['id']: item.get('text') or '' for item in incoming}
    pseudo_posts = defaultdict(list)
    for value in inputs.values():
        if (value.get('post') or {}).get('id'):
            pseudo_posts[value['post']['id']].append(value)
    by_parent = defaultdict(list)
    excluded = set(binding['excluded_public_ids'])
    for post in posts:
        if post['author'] != 'coordinator':
            continue
        anchor = post['inbox_parent']
        if anchor['status'] == 'sequence_anchor':
            by_parent[anchor['message_id']].append(post)
        elif anchor['status'] == 'explicit_unverified':
            link = COORDINATOR_REPLY.fullmatch(post.get('request_key') or '')
            public = link.group(1) if link else None
            linked = inputs.get(public)
            # Ignore links outside this binding or the scoped Core intake window.
            claim = (linked or {}).get('intake') or {}
            if linked and public not in excluded and not linked.get('origin') and claim.get('message_id') in core:
                admitted = intake(linked, core)
                if admitted:
                    by_parent[admitted['message_id']].append(post)
    records, quick = [], {}
    for row in joined_receipts(relay, timer_proofs, binding, rows, since, now, context=True):
        public, arrived = row['public_id'], row['arrived_at']
        data, head = row['data'], row['head']
        admitted = intake(head, core)
        if data and data is not head:
            intake(data, core)
        fast_core = admitted if row['fast_owner'] is head else intake(row['fast_owner'], core)
        runs = admitted['runs'] if admitted else []
        fast_runs = fast_core['runs'] if fast_core else []
        deep = [run for run in runs if run['role'] == 'deep'
                and run['run_id'] not in (head.get('parallel_deferred') or ())]
        proof = row['final'] if admitted else dict(verified=False, reason='no_core_intake')
        if proof.get('verified') and proof['delivered_at'] > now:
            proof = dict(verified=False, reason='future_delivery_receipt')
        anchor = admitted['message_id'] if admitted else None
        if not proof['verified']:
            alternatives = [coordinator_receipt(post, pseudo_posts[post['post_id']], exports, imports,
                            binding, parents, timer_proofs, arrived, now) for post in by_parent[anchor]]
            proof = min((item for item in alternatives if item), key=lambda item: item['delivered_at'], default=proof)
        progress = [item['delivered_at'] for item in row['progress']
                    if admitted and valid_receipt(item, arrived, now)]
        fast = row['fast']
        fast_proven = (valid_receipt(fast, arrived, now)
                       and any(run['role'] == 'fast' and run['run_id'] == row['fast_run_id'] for run in fast_runs))
        if fast_proven:
            quick[data.get('remote_id') or head['remote_id']] = fast['delivered_at']
            progress.append(fast['delivered_at'])
        signals = progress + [at for run in deep if (at := timestamp(run.get('progress_at'))) is not None and at <= now]
        live = any(run['state'] in ('starting', 'running', 'awaiting_acceptance') for run in deep)
        coordinator = settings['coordination'].get(anchor, {}) if anchor else {}
        terminal = coordinator.get('terminal_problem') if not proof['verified'] else None
        if head.get('refused'):
            terminal = 'input_refused'
        elif not proof['verified'] and any(run['state'] in ('failed', 'lost', 'blocked') for run in deep):
            terminal = 'own_deep_failed'
        elif not proof['verified'] and head.get('phase') != 'completed':
            if settings['window'] == 'reconciliation_required':
                terminal = 'reconciliation_required'
            elif (head.get('activity') or {}).get('problem') == 'no_running_task' and not live:
                terminal = 'no_running_task'
        route_ids = row['relay_input']
        quote = (transport.execute('SELECT from_me,resolved FROM group_input_quote WHERE id=?',
                                   (route_ids[0],)).fetchone() if len(route_ids) == 1 else None)
        body = input_text[public]
        mentions = config.get('bot_mentions', {}).get(binding.get('account_id'), [])
        mentioned = any(re.search(r'(?<!\w)@' + re.escape(value) + r'(?!\w)', body, re.IGNORECASE)
                        for value in mentions)
        author = (data.get('author') or {}).get('id')
        own = row['final_exports']
        bid = binding['remote_thread_id']
        records.append(dict(key=bid + ':' + public, binding=bid, public_id=public, remote_id=data.get('remote_id'),
            arrived_at=arrived, author_key=sha(str(author)) if author else None,
            honor_no_reply=settings['honor_no_reply'], same_author_followup=False,
            addressed_to_bot=bool((mentioned or quote and quote['from_me'] and quote['resolved']) and re.search(r'[?？]', body)),
            proof=proof, terminal_problem=terminal, last_verified_work_progress_at=max(progress, default=None),
            last_deep_progress_signal_at=max(signals, default=None), deep_run_live=live,
            awaiting_coordinator=coordinator.get('awaiting') is True,
            coordinator_final_pending=coordinator.get('final_pending') is True,
            fast_delivery_requires_reconciliation=bool(row['fast_info'].get('delivery_blocker') and not fast_proven),
            no_reply=bool(admitted and not proof['verified'] and len(own) == 1 and own[0]['message'].get('noReply')),
            refusal=refusal_of(head, own, timestamp)))
    by_author = defaultdict(list)
    for row in records:
        if row['author_key']:
            by_author[row['author_key']].append(row)
    for group in by_author.values():
        group.sort(key=lambda row: row['arrived_at'])
        for first, second in zip(group, group[1:]):
            first['same_author_followup'] = 0 < second['arrived_at'] - first['arrived_at'] <= 1800
    finals = {remote: items for (remote, kind), items in exports.items() if kind == 'final'}
    return [evaluate(row, now) for row in records], quick, local_reply_times(inputs, finals, timestamp)


def collect(root, since, now, pages, config, *, fetch=request):
    """Join scoped Core identity and run evidence to exact external receipts."""
    views = {row['conversation_id']: row for row in pages('conversations') if not row['archived']}
    windows = {row['conversation_id']: row['state'] for row in pages('windows')}
    posts = defaultdict(list)
    for row in pages('posts', author='coordinator', since_ms=int(since * 1000), include_parent='true'):
        posts[row['conversation_id']].append(row)
    records, errors, pending, quick, names, local = [], [], [], {}, {}, {}
    totals = dict(bindings=0, inbound=0, excluded=0, pseudo_inputs=0)
    with ExitStack() as stack:
        def opened(name):
            return stack.enter_context(closing(read_only(root / name)))

        v1 = opened('v1.sqlite3')
        relay = opened('relay.sqlite3')
        transport = opened('transport.sqlite3')
        timer_proofs = opened('timer-proofs.sqlite3')
        bundle, bindings = binding_sources(root, stack)
        if not bindings:
            raise ReadRefused('delivery_bindings_missing')
        core = {}
        for identity, modified_at, entry, available in bindings:
            try:
                binding = binding_data(identity, entry)
                if binding.get('revoked'):
                    continue
                conversation = binding['conversation_id']
                view = views[conversation]
                totals['bindings'] += 1
                if conversation not in core:
                    core[conversation] = intakes(conversation, int(since * 1000), fetch)
                # The optional Host projection contains only scoped handoff/wake
                # decisions keyed by existing Core intake IDs.
                coordination = config.get('coordination', {}).get(conversation, {})
                settings = dict(honor_no_reply=view['settings']['honor_no_reply'],
                                window=windows.get(conversation), coordination=coordination)
                rows = binding_rows(root, v1, bundle, binding, since, available)
                found, fast, replies = audit_binding(relay, transport, timer_proofs, binding, rows,
                    core[conversation], posts[conversation], settings, config, since, now)
                records.extend(found)
                totals['inbound'] += len(found)
                totals['excluded'] += sum(item['id'] in binding['excluded_public_ids'] for item in rows[4])
                totals['pseudo_inputs'] += sum(bool((rows[0].get(item['id']) or {}).get('origin')) for item in rows[4])
                quick.update(fast)
                names[identity] = view['name'] or 'unnamed chat'
                local[identity] = replies
            except (OSError, sqlite3.Error, ReadRefused, ValueError, KeyError, TypeError) as error:
                item = dict(binding=identity, kind=type(error).__name__, reason='source_evidence_unavailable')
                grace = config.get('source_grace_seconds', 120)
                if now - modified_at < grace:
                    item.update(status='source_pending', grace_seconds=grace, cause='new_binding')
                    pending.append(item)
                else:
                    errors.append(item)
    iso = lambda at: datetime.fromtimestamp(at, timezone.utc).isoformat()
    return dict(records=records, source_errors=errors, source_pending=pending, totals=totals,
                local_replies=local, at=iso(now), since=iso(since)), quick, names
