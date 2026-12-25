# acceptance

Three checks that CI runs:

- `test_ci_hygiene.py`: tests of the hygiene scanner.
- `migration_quarantine_replay.py`: replays the migration samples in `fixtures/migration-audit`.
- `thread_history_e2e.py`: moves a thread history into a real server binary.
