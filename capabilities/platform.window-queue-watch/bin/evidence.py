"""Read one Host-attested window evidence snapshot bound to the watcher cursor."""
import hashlib
import json
import os
import stat
import time

from settlement_store import completed

MAX_AGE_MS = 120_000
MAX_BYTES = 2 * 1024 * 1024
MAX_ITEMS = 512


def key(item):
    return item['kind'] + ':' + item['event']


class Evidence:
    def __init__(self, path, state_path, clock=time.time_ns, uid=0):
        with path.open('rb') as stream:
            info = os.fstat(stream.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_uid != uid or info.st_mode & 0o022:
                raise ValueError('window_evidence_custody')
            raw = stream.read(MAX_BYTES + 1)
        if len(raw) > MAX_BYTES:
            raise ValueError('window_evidence_bound')
        self.data = json.loads(raw)
        if self.data['format'] != 'orkestr-window-evidence-v1':
            raise ValueError('window_evidence_format')
        age = clock() // 1_000_000 - self.data['captured_ms']
        if not 0 <= age <= MAX_AGE_MS:
            raise ValueError('window_evidence_age')
        self.state_path = state_path

    def check_checkpoint(self):
        # Called inside queue_policy's lock, before any cursor, notice or settlement advances.
        try:
            state = self.state_path.read_bytes()
        except FileNotFoundError:
            state = None
        checkpoint = hashlib.sha256(state).hexdigest() if state is not None else None
        if self.data['checkpoint'] != checkpoint:
            raise ValueError('window_evidence_checkpoint')

    def journal(self, _runner, state):
        self.check_checkpoint()
        observation = self.data['journal']
        if (observation['from_cursor'] != state.get('journal_cursor')
                or len(observation['items']) > 128
                or observation['cursor'] and observation['stamp'] is None):
            raise ValueError('window_evidence_journal')
        return observation

    def collect(self, state, seen, items, selected, path):
        self.check_checkpoint()
        data = self.data
        rows = data['items']
        events = {item['event'] for item in rows}
        decisions = data['decisions']
        if (selected != data['selected'] or len(rows) > MAX_ITEMS
                or not {key(item) for item in items} <= {key(item) for item in rows}
                or set(decisions) != events
                or not set(data['input_kinds']) <= events or not set(data['stale_handbacks']) <= events
                or not set(data['read_handbacks']) <= events):
            raise ValueError('window_evidence_scope')
        state.update(db_baseline_position=data['db_state']['db_baseline_position'],
                     db_cursor_position=data['db_state']['db_cursor_position'])
        active = [row for row in rows if not completed(path, row['event'])]
        return (active, decisions, data['input_kinds'], data['stale_handbacks'],
                set(data['read_handbacks']), data['peer'])
