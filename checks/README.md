# checks

Checks that CI runs across several parts:

- `acceptance/test_ci_hygiene.py`: tests of the hygiene scanner.
- `acceptance/migration_quarantine_replay.py`: replays migration quarantine cases against a committed revision.
- `acceptance/thread_history_e2e.py`: moves a thread history into a real server binary.
- `fixtures/`: synthetic JSON samples for Rust, web and migration tests. No customer data.
