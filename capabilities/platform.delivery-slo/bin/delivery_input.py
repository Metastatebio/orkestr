"""Join message intake and independently confirmed provider receipts."""
from collections import defaultdict
from datetime import datetime, timezone
import json
import os
import re
import tempfile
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


READER = '/usr/libexec/orkestr-delivery-evidence'
MAX_READER_REQUEST = 4096
MAX_READER_ROW = 8 * 1024 * 1024
MAX_READER_QUERIES = 250_000
MAX_READER_BYTES = 512 * 1024 * 1024


class DatabaseError(ValueError):
    pass


class OperationalError(DatabaseError):
    pass


def spawn_reader(path, actions):
    return os.posix_spawn(READER, [READER, '--read-delivery-evidence', path], {},
                          file_actions=actions)


class EvidenceReader:
    """Issue one bounded Store read at a time against an exact mounted file."""

    def __init__(self, path):
        self.path = path
        self.remaining_queries = MAX_READER_QUERIES
        self.remaining_bytes = MAX_READER_BYTES
        self.rows('probe')

    def rows(self, query, *args):
        return list(self.stream(query, *args))

    def stream(self, query, *args):
        request = {'query': query}
        if args:
            request['args'] = args if len(args) > 1 else args[0]
        message = json.dumps(request).encode() + b'\n'
        if len(message) > MAX_READER_REQUEST or self.remaining_queries == 0:
            raise OperationalError('delivery_evidence_bound')
        self.remaining_queries -= 1
        # The runner denies pipe and socketpair. Give the child regular file
        # descriptors in its private tmpfs and reap it before decoding rows.
        with tempfile.TemporaryFile(dir='/tmp') as request_file, tempfile.TemporaryFile(dir='/tmp') as result:
            request_file.write(message)
            request_file.seek(0)
            actions = [(os.POSIX_SPAWN_DUP2, request_file.fileno(), 0),
                       (os.POSIX_SPAWN_DUP2, result.fileno(), 1),
                       (os.POSIX_SPAWN_OPEN, 2, '/dev/null', os.O_WRONLY, 0)]
            try:
                pid = spawn_reader(self.path, actions)
                _, status = os.waitpid(pid, 0)
            except OSError:
                raise OperationalError('delivery_evidence_reader_unavailable') from None
            if status != 0:
                raise OperationalError('delivery_evidence_open')
            self.remaining_bytes -= os.fstat(result.fileno()).st_size
            if self.remaining_bytes < 0:
                raise OperationalError('delivery_evidence_bound')
            result.seek(0)
            while True:
                raw = result.readline(MAX_READER_ROW + 1)
                if len(raw) > MAX_READER_ROW or not raw.endswith(b'\n'):
                    raise OperationalError('delivery_evidence_reader_unavailable')
                try:
                    row = json.loads(raw)
                except ValueError:
                    raise OperationalError('delivery_evidence_reader_unavailable') from None
                if row is None:
                    return
                if not isinstance(row, list):
                    error = DatabaseError if row.get('error') == 'DatabaseError' else OperationalError
                    raise error('delivery_evidence_query')
                yield [bytes(value['blob']) if isinstance(value, dict) else value for value in row]


def binding_sources(root):
    published = root / ADAPTER_EVIDENCE
    if published.exists():
        if time.time() - published.stat().st_mtime > MAX_EVIDENCE_AGE_SECONDS:
            raise ValueError('adapter_evidence_stale')
        bundle = EvidenceReader(published)
        return bundle, bundle.rows('bindings')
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
    ledger = EvidenceReader(root / 'ledgers' / (identity + '.sqlite3'))
    return source_rows(v1, ledger, binding['public_thread_id'], since)



def source_rows(v1, ledger, thread, since, binding_id=None):
    cutoff = datetime.fromtimestamp(since, timezone.utc).isoformat().replace('+00:00', 'Z')
    parents, imports, incoming = {}, {}, []
    rows = v1.stream('messages', thread, cutoff)
    try:
        for role, source, raw in rows:
            data = json.loads(raw)
            parents[data['id']] = data
            if role == 'assistant' and data.get('remoteMessageId'):
                imports.setdefault(data['remoteMessageId'], []).append(data)
            elif role == 'user' and 'whatsapp' in str(source).lower():
                incoming.append(data)
                if len(incoming) > MAX_INPUTS_PER_BINDING:
                    raise ValueError('delivery_input_audit_bound')
    finally:
        for _ in rows:
            pass
    if binding_id is None:
        input_rows, export_rows = ledger.rows('inputs'), ledger.rows('exports')
    else:
        input_rows = ledger.rows('bundle_inputs', binding_id)
        export_rows = ledger.rows('bundle_exports', binding_id)
    inputs = {public_id: json.loads(data) for public_id, data in input_rows}
    exports = {}
    fields = ('export_id', 'input_id', 'message', 'outcome', 'ack', 'kind', 'source_key')
    for value in export_rows:
        item = dict(zip(fields, value))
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
    for route_id, message_id in connection.rows('routes', thread):
        routes.setdefault((thread, message_id), []).append(route_id)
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
    except DatabaseError:
        raise ValueError('delivery_sqlite_unavailable') from None


def _receipt_counts(root, since, now):
    counts = dict(inputs=0, verified_finals=0, verified_progress=0, fast_receipt_candidates=0)
    v1 = EvidenceReader(root / 'v1.sqlite3')
    relay = EvidenceReader(root / 'relay.sqlite3')
    timer_proofs = EvidenceReader(root / 'timer-proofs.sqlite3')
    bundle, bindings = binding_sources(root)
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
        quotes = transport.rows('quote', route_ids[0]) if len(route_ids) == 1 else []
        quote = quotes[0] if quotes else None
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
            addressed_to_bot=bool((mentioned or quote and quote[0] and quote[1]) and re.search(r'[?？]', body)),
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
    v1 = EvidenceReader(root / 'v1.sqlite3')
    relay = EvidenceReader(root / 'relay.sqlite3')
    transport = EvidenceReader(root / 'transport.sqlite3')
    timer_proofs = EvidenceReader(root / 'timer-proofs.sqlite3')
    bundle, bindings = binding_sources(root)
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
        except (OSError, ReadRefused, ValueError, KeyError, TypeError) as error:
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
