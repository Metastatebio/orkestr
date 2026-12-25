# checks

Checks that CI runs across several parts:

- `tests/test_ci_hygiene.py`: tests of the hygiene scanner.
- `tests/migration_quarantine_replay.py`: replays migration quarantine cases against a committed revision.
- `tests/thread_history_e2e.py`: moves a thread history into a real server binary.
- `fixtures/`: synthetic JSON samples for Rust, web and migration tests. No customer data.
