# CI helpers

- `ci_hygiene.py`, `hygiene/`: which file types may be where. The list of exceptions only shrinks.
- `ci_rust_module_size.py`, `binary_size_budget.py`: at most 25 Rust files in a folder; size of the server program.
- `ci_doc_history.py`: no change history in documents.
- `check_boundaries.py`: which crate may use which.
- `ci_test_shards.py`, `ci_test_weights.json`: split of the Rust tests over the runners.
- `ci_lifetime_namespace.py`, `probe_lifetime_namespaces.py`: let the test runner contain agent processes.
- `install_namespace_packages.sh`: the packages for these tests, with a time limit and three tries.
- `browser-dependencies/`: pinned npm packages, installed without their scripts.

The push paths of the browser workflow cover the same files as the image and
Rust workflows, so a commit chosen for a release has every required run.

Test: `python3 -B -m unittest discover -s checks/ci/tests`
