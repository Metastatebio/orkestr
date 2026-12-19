"""Capability-local working state for cases, digest and provenance."""
from bisect import bisect_left
from contextlib import contextmanager
import hashlib
import json
from pathlib import Path
import re
import secrets
import time

from post_policy import (DIGEST_MAX_AGE_S, DIGEST_MAX_ITEMS, DUP_WINDOW, PostPolicy, digest_block,
                         digest_head, digest_lines, digest_overflow, render_case_plan, render_digest)
from router import DELIVERY_RESULT_LIMIT, DeliveryPending, Lock, Router, clean_text, delivery_size, store_json

REDACT = re.compile(r'(?i)\b(?:password|passwd|secret|token|api[_-]?key|cookie|csrf)\s*[=:]\s*\S+|'
                    r'\bbearer\s+\S+')


def utc(at=None):
    return time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime(at))


class Provenance:
    def __init__(self, path):
        self.path = path
        self._enqueue_data = None
        self.recover = None

    def load(self):
        try:
            return json.loads(self.path.read_bytes())
        except FileNotFoundError:
            return {'cases': {}, 'refs': {}, 'deliveries': {}, 'digest': [], 'digest_runs': []}

    @contextmanager
    def enqueue_custody(self, recover):
        with Lock(self.path.parent, 'custody.lock'):
            recovered = recover()
            self._enqueue_data = self.load()
            try:
                yield recovered
            finally:
                self._enqueue_data = None

    @contextmanager
    def state(self, write=True):
        if self._enqueue_data is not None:
            yield self._enqueue_data
            return
        with Lock(self.path.parent), Lock(self.path.parent, 'custody.lock'):
            if self.recover is not None:
                self.recover()
            data = self.load()
            yield data
            if write:
                store_json(self.path, data)

    now_iso = staticmethod(utc)

    @staticmethod
    def scrub(value, limit=300):
        return None if value is None else REDACT.sub('[redacted]', ' '.join(str(value).split()))[:limit]

    def new_ref(self):
        with self.state(write=False) as data:
            while True:
                ref = 'p-' + secrets.token_hex(4)
                if ref not in data['refs']:
                    return ref

    def resolve(self, context, provenance, tool, *, alert_key=None):
        return {'producer': self.scrub(context.get('unit') or tool, 160),
                'trigger_kind': 'alert', 'trigger_id': self.scrub(alert_key, 200)}

    def record(self, tool, context, provenance, *, text, parent_ref=None, ref=None, **fields):
        values = {**self.resolve(context, provenance, tool, alert_key=fields.get('alert_key')),
                  'tool': tool, **{key: self.scrub(value) for key, value in fields.items()}}
        ref = ref or self.new_ref()
        with self.state() as data:
            if ref in data['refs']:
                raise ValueError('owner_notice_ref_conflict')
            data['refs'][ref] = {**values, 'at': utc(), 'parent_ref': parent_ref,
                                 'text_sha256': hashlib.sha256(text.encode()).hexdigest(), 'text_len': len(text)}
        return ref

    def update(self, ref, **fields):
        with self.state() as data:
            data['refs'][ref].update({key: self.scrub(value) for key, value in fields.items()})

    def add_delivery(self, ref, message_id, connector_id, local_id, at, outcome, source):
        with self.state() as data:
            data['deliveries'].setdefault(ref, {})[message_id] = [connector_id, local_id, at, outcome, source]

    @staticmethod
    def stanza(message_id):
        parts = message_id.split('_')
        return parts[2] if len(parts) >= 3 and parts[0] in ('true', 'false') else message_id


def open_case(data, dedup):
    return next((case for case in reversed(list(data['cases'].values()))
                 if case['dedup_key'] == dedup and case['state'] == 'open'), None)


def digest_item(data, plan):
    return next((item for item in data['digest'] if not item.get('sent_at')
                 and item['case_id'] == plan['case_id'] and item['body_hash'] == plan['body_hash']), None)


class LocalPostPolicy(PostPolicy):
    def __init__(self, provenance, owners):
        self.provenance = provenance
        self.owners = {'lead': 'lead', **{owner.lower(): owner for owner in owners}}

    def new_ref(self):
        return self.provenance.new_ref()

    def case_plan(self, plan, text, title, owner, dedup, explicit, correction_of, options, write):
        with self.provenance.state(write=write) as data:
            mode = 'first'
            target = correction_of or explicit
            case = data['cases'].get(target) if target else open_case(data, dedup) if dedup else None
            if target and case is None:
                raise self.Refused('case %s does not exist (orkestr-case list)' % target)
            if case:
                mode = 'correction' if correction_of else 'followup' if case.get('first_ref') else 'first'
            elif options.get('case_new') or dedup:
                case_id = '#C-%04d' % (len(data['cases']) + 1)
                case = {'case_id': case_id, 'owner': owner or 'lead', 'title': self.provenance.scrub(title, 120),
                        'state': 'open', 'dedup_key': dedup, 'refs': [], 'dup_count': 0, 'created_at': utc()}
                if write:
                    data['cases'][case_id] = case
                else:
                    case['case_id'] += ' (new, dry run)'
            plan.update(case_id=case['case_id'] if case else None,
                        case_owner=case['owner'] if case else None, mode=mode)
            if case and mode != 'correction':
                if plan['route'] == 'digest':
                    hit = digest_item(data, plan)
                    if hit:
                        plan.update(collapsed=True, duplicate_of='digest item %d' % hit['id'])
                else:
                    cutoff = utc(time.time() - DUP_WINDOW)
                    duplicate = next((ref for ref in reversed(case['refs'])
                                      if ref['hash'] == plan['body_hash'] and ref['route'] == 'immediate'
                                      and ref['at'] > cutoff and ref['role'] in ('first', 'followup', 'duplicate')
                                      and ref['status'] not in ('failed', 'refused', 'collapsed')), None)
                    if duplicate:
                        plan.update(collapsed=True, duplicate_of=duplicate['ref'])
            plan['text'] = render_case_plan(plan, text, options.get('source_ref'))
        return plan

    def commit(self, plan, ref, status):
        cid = plan['case_id']
        if not cid or plan['dry_run']:
            return None
        role = 'duplicate' if plan['collapsed'] else 'digest' if plan['route'] == 'digest' else plan['mode']
        now = utc()
        with self.provenance.state() as data:
            case = data['cases'][cid]
            if any(row['ref'] == ref for row in case['refs']):
                return role
            case['refs'].append({'ref': ref, 'hash': plan['body_hash'], 'route': plan['route'],
                                 'role': role, 'at': now, 'status': status})
            case['updated_at'] = now
            if plan['collapsed']:
                case['dup_count'] += 1
                case['last_dup_at'] = now
            else:
                case.setdefault('first_ref', ref)
            if plan['resolve']:
                case.update(state='resolved', resolved_at=now)
            if plan['route'] == 'digest' and status not in ('failed', 'refused'):
                hit = digest_item(data, plan)
                if hit:
                    hit.update(count=hit['count'] + 1, last_at=now,
                               refs=json.dumps((json.loads(hit['refs']) + [ref])[-50:]))
                else:
                    data['digest'].append({'id': len(data['digest']) + 1, 'case_id': cid,
                                           'body_hash': plan['body_hash'], 'count': 1, 'first_at': now,
                                           'last_at': now, 'lines': json.dumps(digest_lines(plan), ensure_ascii=False),
                                           'emoji': plan['emoji'], 'refs': json.dumps([ref])})
        return role

    def note_duplicate(self, dedup_key, ref=None, status='suppressed'):
        with self.provenance.state() as data:
            case = open_case(data, dedup_key)
            if case is None:
                return None
            case.update(dup_count=case['dup_count'] + 1, last_dup_at=utc(), updated_at=utc())
            return case['case_id']

    def pending_digest(self):
        cutoff = utc(time.time() - DIGEST_MAX_AGE_S)
        with self.provenance.state(write=False) as data:
            active = [item for item in data['digest'] if not item.get('sent_at') and item['last_at'] >= cutoff]
            return sorted(sorted(active, key=lambda item: item['case_id']),
                          key=lambda item: item['last_at'], reverse=True)

    def mark_digest_sent(self, items, ref):
        confirmed = {item['id']: item for item in items}
        now = utc()
        with self.provenance.state() as data:
            if any(run['ref'] == ref for run in data['digest_runs']):
                return
            for item in data['digest']:
                old = confirmed.get(item['id'])
                if old is None:
                    continue
                remaining = item['count'] - old['count']
                if remaining > 0:
                    item.update(count=remaining, first_at=item['last_at'],
                                refs=json.dumps(json.loads(item['refs'])[-remaining:]))
                else:
                    item.update(sent_at=now, digest_ref=ref)
            data['digest_runs'].append({'ref': ref, 'at': now, 'items': len(items)})


def open_router(directory, classes, owners, context, transport, **routing):
    directory = Path(directory).resolve(strict=True)
    provenance = Provenance(directory / 'custody.json')
    policy = LocalPostPolicy(provenance, owners)
    router = Router(directory, classes, provenance, policy, context, transport, **routing)
    provenance.recover = router.recover_enqueue
    return router


def digest_fits(text):
    return delivery_size(text) < DELIVERY_RESULT_LIMIT


def clip_block(head, block):
    """Shorten one digest block with an ellipsis so it fits under its heading."""
    suffix = '…'
    end = bisect_left(range(len(block) + 1), DELIVERY_RESULT_LIMIT,
                      key=lambda size: delivery_size(head + '\n\n' + block[:size] + suffix))
    if end == 0:
        raise ValueError('owner_digest_bound')
    return block[:end - 1] + suffix


def digest_parts(items, now):
    """Split one digest into posts that each fit the Core delivery limit.

    Returns (items settled by the post, post text) pairs in posting order. The
    overflow line travels with the items it summarises.
    """
    text = clean_text(render_digest(items, now))
    if digest_fits(text):
        return [(items, text)]
    entries = [(clean_text(digest_block(item)), [item]) for item in items[:DIGEST_MAX_ITEMS]]
    if len(items) > DIGEST_MAX_ITEMS:
        entries.append((digest_overflow(len(items) - DIGEST_MAX_ITEMS), items[DIGEST_MAX_ITEMS:]))
    # Pack under the widest possible part label, so the final labels cannot
    # make a part longer.
    widest = digest_head(items, now, (len(entries), len(entries)))
    groups = []
    for block, owned in entries:
        if groups and digest_fits('\n\n'.join([widest, *groups[-1][0], block])):
            groups[-1][0].append(block)
            groups[-1][1].extend(owned)
            continue
        if not digest_fits(widest + '\n\n' + block):
            block = clip_block(widest, block)
        groups.append(([block], list(owned)))
    total = len(groups)
    return [(owned, '\n\n'.join([digest_head(items, now, (index, total) if total > 1 else None), *blocks]))
            for index, (blocks, owned) in enumerate(groups, 1)]


def plan_digest(router, items, at):
    parts = []
    for owned, text in digest_parts(items, at):
        if not digest_fits(text):
            raise ValueError('owner_digest_bound')
        ref = router.provenance.record('orkestr-notify (digest)', router.context, None,
                                       text=text, status='queued', transport='digest')
        parts.append({'items': owned, 'ref': ref, 'text': text})
    return {'at': at, 'parts': parts, 'settled': 0}


def frozen_digest(router, batch):
    """Return the part plan for a stored digest, splitting an oversize single text."""
    if 'parts' in batch:
        return batch
    if digest_fits(batch['text']):
        return {'at': batch['at'], 'settled': 0,
                'parts': [{'items': batch['items'], 'ref': batch['ref'], 'text': batch['text']}]}
    # The delivery queue refuses an oversize text before any claim, so no
    # receipt can name it.
    router.provenance.update(batch['ref'], status='replaced')
    return plan_digest(router, batch['items'], batch['at'])


def deliver_digest(router, config):
    """Post the frozen digest parts in order and retire each part on its receipt."""

    path = router.state_dir / 'pending-digest.json'
    with Lock(router.state_dir, 'digest.lock'):
        if path.exists():
            stored = json.loads(path.read_bytes())
            batch = frozen_digest(router, stored)
            if batch is not stored:
                store_json(path, batch)
        else:
            items = router.policy.pending_digest()
            if not items:
                return True
            batch = plan_digest(router, items, time.time())
            store_json(path, batch)
        # A part is submitted only after the previous part's receipt, so a
        # retry replays the same exact part.
        for part in batch['parts'][batch['settled']:]:
            notice = [{'key': 'owner-digest', 'at': batch['at'], 'prov_ref': part['ref']}]
            try:
                accepted, detail = router.transport.core(part['text'], config, notice)
                fields = dict(status='posted', v2_post_id=detail.split()[-1])
                if not accepted:
                    # Core refused the part; the fallback route carries it instead.
                    accepted, detail = router.transport.whatsapp(part['text'], config, notice)
                    fields = dict(status='delivered', transport='fallback', note=detail)
            except DeliveryPending:
                return False
            except (KeyError, TypeError, ValueError):
                return False
            if not accepted:
                return False
            router.provenance.update(part['ref'], **fields)
            router.policy.mark_digest_sent(part['items'], part['ref'])
            batch['settled'] += 1
            store_json(path, batch)
        path.unlink()
        return True
