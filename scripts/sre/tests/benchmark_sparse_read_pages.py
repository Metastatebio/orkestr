"""Measure event-selection work for bounded read pages in synthetic SQLite.

The fixture mirrors the production candidate scan and cursor edge. It excludes
message and result joins, JSON projections and cursor encoding.
"""

from collections import Counter
import json
import sqlite3
import time

BUDGET = 2_000
LIMIT = 8
CUTOFF = 1_767_225_600  # 2026-01-01T00:00:00Z
SPARSE_COUNT = 24_000
DENSE_COUNTS = (24_000, 240_000)
SCHEMA = """
CREATE TABLE events (
    sequence INTEGER PRIMARY KEY, id TEXT, owner_id TEXT, conversation_id TEXT,
    message_id TEXT, kind TEXT, schema_version INTEGER, occurred_at TEXT
);
CREATE INDEX events_chat_sequence ON events(conversation_id, sequence);
CREATE INDEX capability_read_inputs ON events(conversation_id, sequence)
    WHERE kind='message_accepted';
"""
QUERIES = {
    'newest_inputs': (
        'capability_read_inputs',
        "AND kind='message_accepted'",
        "kind='message_accepted' AND unixepoch(occurred_at,'subsec')>=:cutoff",
        'fixture_input_time',
        """CREATE INDEX fixture_input_time ON events
            (owner_id, conversation_id, sequence, unixepoch(occurred_at,'subsec'))
            WHERE kind='message_accepted'""",
    ),
    'accepted_results': (
        'events_chat_sequence',
        '',
        "kind='execution_accepted' AND schema_version=9",
        'fixture_accepted_sequence',
        """CREATE INDEX fixture_accepted_sequence ON events
            (owner_id, conversation_id, sequence)
            WHERE kind='execution_accepted' AND schema_version=9""",
    ),
}


def fixture(db, count=SPARSE_COUNT, *, dense=False):
    db.executescript(SCHEMA)

    def rows():
        for seq in range(1, count + 1):
            owner = 'other-owner' if not dense and seq % 17 == 0 else 'fixture-owner'
            chat = 'other-chat' if not dense and seq % 19 == 0 else 'fixture-chat'
            accepted = not dense and (seq % 3991 == 0 or 20_600 <= seq < 20_670)
            kind = 'execution_accepted' if accepted else 'message_accepted'
            recent = dense or seq % 3277 == 0 or 16_600 <= seq < 16_670
            stamp = '2026-01-02T00:00:00.001Z' if recent else '2025-12-31T23:59:59.999Z'
            schema = 8 if seq % 13 == 0 else 9
            yield (seq, f'event-{seq}', owner, chat, f'message-{seq}', kind, schema, stamp)

    db.executemany('INSERT INTO events VALUES (?,?,?,?,?,?,?,?)', rows())
    db.commit()


def measure(db, sql, params, work, label):
    def tick():
        work[label] += 1
        return 0

    db.set_progress_handler(tick, 1)
    try:
        return db.execute(sql, params).fetchall()
    finally:
        db.set_progress_handler(None, 0)


def page_sql(case, indexed):
    sequence_index, kinds, predicate, result_index, _ = QUERIES[case]
    scan_index = f'INDEXED BY {sequence_index}' if kinds else ''
    scan = f"""SELECT id,sequence,owner_id,conversation_id,message_id,occurred_at,kind,schema_version
                 FROM events {scan_index}
                WHERE conversation_id=:chat AND sequence<:before {kinds}
                ORDER BY sequence DESC LIMIT :budget"""
    projection = 'FROM candidates WHERE owner_id=:owner'
    if indexed:
        projection = f"""FROM events INDEXED BY {result_index}
            WHERE owner_id=:owner AND conversation_id=:chat AND sequence<:before
              AND sequence>=(SELECT sequence FROM edge)"""
    return f"""WITH candidates AS MATERIALIZED ({scan}),
        edge AS MATERIALIZED (SELECT sequence FROM candidates ORDER BY sequence ASC LIMIT 1),
        items AS MATERIALIZED (SELECT sequence {projection} AND {predicate}
                               ORDER BY sequence DESC LIMIT :fetch)
        SELECT sequence, 1 FROM items
        UNION ALL
        SELECT edge.sequence, 0 FROM edge
        WHERE (SELECT count(*) FROM candidates)=:budget AND EXISTS(
          SELECT 1 FROM events {scan_index}
          WHERE conversation_id=:chat AND sequence<edge.sequence {kinds}
        )
        ORDER BY 1 DESC"""


def page_params(owner, chat, before):
    return {'owner': owner, 'chat': chat, 'before': before, 'cutoff': CUTOFF,
            'budget': BUDGET, 'fetch': LIMIT + 1}


def read_pages(db, case, indexed, owner, chat):
    sql = page_sql(case, indexed)
    work, pages = Counter(), []
    params = page_params(owner, chat, SPARSE_COUNT + 1)
    plan = [row[3] for row in db.execute('EXPLAIN QUERY PLAN ' + sql, params)]
    while True:
        previous_total = work['vm_steps']
        rows = measure(db, sql, params, work, 'vm_steps')
        items = [sequence for sequence, item in rows if item]
        next_after = items[LIMIT - 1] if len(items) > LIMIT else None
        resume = next((sequence for sequence, item in rows if not item), None)
        if next_after is not None:
            resume = None
        pages.append((items[:LIMIT], next_after, resume))
        work['peak_page_vm_steps'] = max(work['peak_page_vm_steps'],
                                         work['vm_steps'] - previous_total)
        if next_after is None and resume is None:
            break
        before = next_after if next_after is not None else resume
        assert before < params['before'], pages
        params['before'] = before
    return pages, plan, dict(work)


def used_pages(db):
    return (db.execute('PRAGMA page_count').fetchone()[0]
            - db.execute('PRAGMA freelist_count').fetchone()[0])


def benchmark(db, case):
    sequence_index, _, predicate, result_index, create = QUERIES[case]
    scopes = [('fixture-owner', 'fixture-chat'), ('other-owner', 'fixture-chat'),
              ('fixture-owner', 'other-chat'), ('missing-owner', 'missing-chat')]
    baseline = [read_pages(db, case, False, *scope) for scope in scopes]
    pages_before = used_pages(db)
    start = time.perf_counter()
    db.execute(create)
    build_ms = (time.perf_counter() - start) * 1_000
    added_pages = used_pages(db) - pages_before
    candidate = [read_pages(db, case, True, *scope) for scope in scopes]
    start = time.perf_counter()
    db.execute(f'DROP INDEX {result_index}')
    drop_ms = (time.perf_counter() - start) * 1_000

    for (owner, chat), (before_pages, _, _), (after_pages, _, _) in zip(scopes, baseline, candidate):
        assert before_pages == after_pages, (case, owner, chat, before_pages, after_pages)
        expected = db.execute(
            f"""SELECT sequence FROM events
                WHERE owner_id=:owner AND conversation_id=:chat
                  AND {predicate} ORDER BY sequence DESC""",
            {'owner': owner, 'chat': chat, 'cutoff': CUTOFF},
        )
        assert [item for items, _, _ in after_pages for item in items] == [
            seq for seq, in expected
        ], (case, owner, chat)

    before_pages, before_plan, before_work = baseline[0]
    _, after_plan, after_work = candidate[0]
    assert any(sequence_index in line for line in before_plan), before_plan
    assert any(result_index in line for line in after_plan), after_plan
    assert any(not items and resume is not None for items, _, resume in before_pages), before_pages
    assert any(after is not None for _, after, _ in before_pages), before_pages
    print(json.dumps({
        'case': case, 'measurement': 'event selection only',
        'pages': len(before_pages), 'scopes_checked': len(scopes),
        'baseline': {'plan': before_plan, **before_work},
        'candidate': {'plan': after_plan, **after_work},
        'scratch_index_bytes': added_pages * db.execute('PRAGMA page_size').fetchone()[0],
        'scratch_create_ms': round(build_ms, 2), 'scratch_drop_ms': round(drop_ms, 2),
    }, sort_keys=True))


def benchmark_dense_inputs():
    case = 'newest_inputs'
    _, _, _, index, create = QUERIES[case]
    samples = []
    for count in DENSE_COUNTS:
        with sqlite3.connect(':memory:') as db:
            fixture(db, count, dense=True)
            params = page_params('fixture-owner', 'fixture-chat', count + 1)
            work = Counter()
            baseline = measure(db, page_sql(case, False), params, work, 'baseline')
            db.execute(create)
            sql = page_sql(case, True)
            plan = [row[3] for row in db.execute('EXPLAIN QUERY PLAN ' + sql, params)]
            assert any(index in line and 'sequence>?' in line and 'sequence<?' in line
                       for line in plan), plan
            candidate = measure(db, sql, params, work, 'candidate')
            assert baseline == candidate
            assert [sequence for sequence, item in candidate if item] == list(
                range(count, count - LIMIT - 1, -1))
            samples.append(dict(work))
            print(json.dumps({'case': 'dense_newest_inputs_first_page', 'events': count,
                              'measurement': 'event selection only',
                              'vm_steps': dict(work)}, sort_keys=True))
    for arm in samples[0]:
        # A taller B-tree can change seek cost slightly. The VM work must not
        # scale with the number of matching timestamps outside the page.
        assert samples[-1][arm] <= samples[0][arm] + 100, samples


def main():
    with sqlite3.connect(':memory:') as db:
        cutoff_fraction = db.execute(
            "SELECT unixepoch('2026-01-01T00:00:00.001Z','subsec')"
        ).fetchone()[0]
        if cutoff_fraction is None:
            raise SystemExit('SQLite 3.42 or newer is required for subsecond timestamps')
        fixture(db)
        for case in QUERIES:
            benchmark(db, case)
    benchmark_dense_inputs()


if __name__ == '__main__':
    main()
