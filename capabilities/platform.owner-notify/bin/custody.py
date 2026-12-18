"""Capability-local cases, digest and provenance used by the owner router."""
from contextlib import closing
import hashlib
import json
from pathlib import Path
import re
import secrets
import sqlite3
import time

from post_policy import PostPolicy, render_digest
from router import DeliveryPending, Router

REDACT = re.compile(r'(?i)\b(?:password|passwd|secret|token|api[_-]?key|cookie|csrf)\s*[=:]\s*\S+|'
                    r'\bbearer\s+\S+')
PROVENANCE_SCHEMA = '''
CREATE TABLE IF NOT EXISTS refs (
    ref TEXT PRIMARY KEY, at TEXT NOT NULL, parent_ref TEXT,
    text_sha256 TEXT, text_len INTEGER, fields TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS deliveries (
    ref TEXT NOT NULL REFERENCES refs(ref), message_id TEXT NOT NULL, fields TEXT NOT NULL,
    PRIMARY KEY (ref, message_id)
);
'''


def open_db(path):
    db = sqlite3.connect(path, timeout=5)
    db.execute('PRAGMA foreign_keys=ON')
    return db


class Provenance:
    def __init__(self, path):
        self.DB = path

    @staticmethod
    def now_iso():
        return time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())

    @staticmethod
    def scrub(value, limit=300):
        return None if value is None else REDACT.sub('[redacted]', ' '.join(str(value).split()))[:limit]

    def connect(self, write=True):
        if not write:
            return sqlite3.connect(self.DB.as_uri() + '?mode=ro', uri=True)
        db = open_db(self.DB)
        db.executescript(PROVENANCE_SCHEMA)
        return db

    @staticmethod
    def new_ref(db):
        while True:
            ref = 'p-' + secrets.token_hex(4)
            if db.execute('SELECT 1 FROM refs WHERE ref=?', (ref,)).fetchone() is None:
                return ref

    def resolve(self, context, provenance, tool, *, alert_key=None):
        return {'producer': self.scrub(context.get('unit') or tool, 160),
                'trigger_kind': 'alert', 'trigger_id': self.scrub(alert_key, 200)}

    def record(self, tool, context, provenance, *, text, parent_ref=None, ref=None, **fields):
        values = {**self.resolve(context, provenance, tool, alert_key=fields.get('alert_key')),
                  'tool': tool, **{key: self.scrub(value) for key, value in fields.items()}}
        raw = text.encode()
        with closing(self.connect()) as db, db:
            ref = ref or self.new_ref(db)
            db.execute('INSERT INTO refs VALUES (?,?,?,?,?,?)',
                       (ref, self.now_iso(), parent_ref, hashlib.sha256(raw).hexdigest(),
                        len(text), json.dumps(values, sort_keys=True)))
        return ref

    def update(self, ref, **fields):
        with closing(self.connect()) as db, db:
            db.execute('BEGIN IMMEDIATE')
            row = db.execute('SELECT fields FROM refs WHERE ref=?', (ref,)).fetchone()
            if row is None:
                raise ValueError('owner_notice_unknown_ref')
            value = {**json.loads(row[0]), **{key: self.scrub(item) for key, item in fields.items()}}
            db.execute('UPDATE refs SET fields=? WHERE ref=?', (json.dumps(value, sort_keys=True), ref))

    def add_delivery(self, ref, message_id, connector_id, local_id, at, outcome, source):
        field_data = [connector_id, local_id, at, outcome, source]
        with closing(self.connect()) as db, db:
            db.execute('INSERT OR IGNORE INTO deliveries VALUES (?,?,?)', (ref, message_id, json.dumps(field_data)))

    @staticmethod
    def stanza(message_id):
        parts = message_id.split('_')
        return parts[2] if len(parts) >= 3 and parts[0] in ('true', 'false') else message_id


def open_router(directory, classes, owners, context, transport, **routing):
    directory = Path(directory).resolve(strict=True)
    provenance = Provenance(directory / 'provenance.sqlite')
    policy = PostPolicy(directory, provenance, owners, open_db)
    return Router(directory, classes, provenance, policy, context, transport, **routing)


def deliver_digest(router, config):
    """Keep the exact digest pending until its selected route returns a receipt."""
    from router import Lock, store_json

    path = router.state_dir / 'pending-digest.json'
    with Lock(router.state_dir, 'digest.lock'):
        if path.exists():
            batch = json.loads(path.read_bytes())
        else:
            items = router.policy.pending_digest()
            if not items:
                return True
            at = time.time()
            text = render_digest(items, now=at)
            ref = router.provenance.record('orkestr-notify (digest)', router.context, None,
                                           text=text, status='queued', transport='digest')
            batch = {'items': items, 'ref': ref, 'text': text, 'at': at}
            store_json(path, batch)
        try:
            accepted, detail = router.transport.core(batch['text'], config,
                [{'key': 'owner-digest', 'at': batch['at'], 'prov_ref': batch['ref']}])
        except DeliveryPending:
            return False
        if not accepted:
            return False
        router.provenance.update(batch['ref'], status='posted', v2_post_id=detail.split()[-1])
        router.policy.mark_digest_sent(batch['items'], batch['ref'])
        path.unlink()
        return True
