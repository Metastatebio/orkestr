"""Run the unit tests that ship inside each capability directory, one process per directory."""
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
subprocess.run([sys.executable, '-I', '-S', '-B', '-m', 'unittest', 'discover',
                '-s', str(ROOT / 'capabilities/tests'), '-p', 'test_shadow_receipts.py'],
               cwd=ROOT, check=True)
failed = []
for cap in sorted((ROOT / "capabilities").glob("platform.*")):
    for start in sorted({p.parent for p in cap.rglob("test_*.py")}):
        run = subprocess.run([sys.executable, "-B", "-I", "-S", "-m", "unittest", "discover", "-s", str(start), "-p", "test_*.py"],
                             cwd=cap, env={"PYTHONDONTWRITEBYTECODE": "1", "PATH": os.environ["PATH"]}, capture_output=True, text=True)
        print(("ok   " if run.returncode == 0 else "FAIL ") + str(start.relative_to(ROOT)))
        if run.returncode:
            failed.append(start)
            print(run.stderr[-2000:])
sys.exit(1 if failed else 0)
