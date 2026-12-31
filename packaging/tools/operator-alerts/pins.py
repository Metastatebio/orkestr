#!/usr/bin/env python3
"""Print release and installation pins for the operator-alerts handoff."""
from hashlib import sha256, sha384
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[3]
STORE = ROOT / "crates/store-sqlite"
MIGRATIONS = STORE / "migrations"
INSTALL = (
    "packaging/tools/operator-alerts/orkestr-alerts-push",
    "packaging/tools/operator-alerts/orkestr-alerts-drain",
    "packaging/tools/operator-alerts/orkestr-alerts-import-notify",
    "packaging/tools/service-client/service_client.py",
    "packaging/tools/operator-alerts/operator_alerts_client.py",
    "packaging/tools/operator-alerts/operator_alerts_import.py",
    "packaging/tools/operator-alerts/operator_alerts_notify.py",
    "packaging/tools/operator-alerts/orkestr-operator-alerts.path",
    "packaging/tools/operator-alerts/orkestr-operator-alerts.service",
    "packaging/tools/operator-alerts/orkestr-operator-alerts.timer",
)


def print_pin(path, digest):
    print(f"{digest(path.read_bytes()).hexdigest()}  {path.relative_to(ROOT)}")


def migrations():
    rollback = (STORE / "src/notification/operator_alerts/rollback.rs").read_text()
    files = sorted(MIGRATIONS.glob("[0-9][0-9][0-9][0-9]_*.sql"))
    result = []
    for stem in ("operator_alerts", "operator_alert_credential"):
        matches = [path for path in files if re.fullmatch(rf"\d{{4}}_{stem}\.sql", path.name)]
        if len(matches) != 1:
            raise SystemExit(f"expected exactly one migration for {stem}")
        path = matches[0]
        version = path.name.split("_", 1)[0]
        prefix = f"ROLLBACK_{version}"
        if len([file for file in files if file.name.startswith(version + "_")]) != 1:
            raise SystemExit(f"migration {version} is already in use")
        if any(f"pub const {prefix}_{name}:" not in rollback for name in ("CHECK", "DDL")) or (
            f"DELETE FROM _sqlx_migrations WHERE version={int(version)};" not in rollback
        ):
            raise SystemExit(f"the guarded rollback does not match migration {version}")
        result.append(path)
    if result != sorted(result):
        raise SystemExit("storage must migrate before credential scope")
    return result


def main():
    files = migrations()
    print("SQLx migration SHA-384")
    for path in files:
        print_pin(path, sha384)
    print("\nRelease receipt migration SHA-256")
    for path in files:
        print_pin(path, sha256)
    print("\nInstalled source SHA-256")
    for name in INSTALL:
        print_pin(ROOT / name, sha256)


if __name__ == "__main__":
    main()
