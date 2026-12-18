"""Run aggregate and per-package capability unit tests in isolated processes."""
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
CAPABILITIES = ROOT / "capabilities"
suites = {CAPABILITIES / "tests": ROOT}
for cap in CAPABILITIES.glob("platform.*"):
    suites.update((test.parent, cap) for test in cap.rglob("test_*.py"))

failed = []
for start, cwd in sorted(suites.items()):
    run = subprocess.run(
        [sys.executable, "-B", "-I", "-S", "-m", "unittest", "discover", "-s", str(start), "-p", "test_*.py"],
        cwd=cwd, env={"PYTHONDONTWRITEBYTECODE": "1", "PATH": os.environ["PATH"]},
        capture_output=True, text=True,
    )
    print(("ok   " if run.returncode == 0 else "FAIL ") + str(start.relative_to(ROOT)))
    if run.returncode:
        failed.append(start)
        print(run.stderr[-2000:])
sys.exit(bool(failed))
