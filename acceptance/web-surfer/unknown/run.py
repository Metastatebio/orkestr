#!/usr/bin/env python3
"""Run the shared Web Surfer harness against the unfamiliar-site casebook."""
import hashlib
import json
from pathlib import Path
import sys


HERE = Path(__file__).resolve().parent


def main():
    if not (HERE.parent / 'bench.py').is_file():
        raise SystemExit('Apply the shared Web Surfer benchmark harness before running this suite.')
    sys.path.insert(0, str(HERE.parent))
    import bench

    casebook = (HERE / 'cases.json').read_bytes()
    fixture = (HERE / 'index.html').read_bytes()
    bench.CASES = json.loads(casebook)
    bench.FIXTURE = fixture
    bench.SUITE = hashlib.sha256(casebook + fixture).hexdigest()
    if sys.argv[1:2] == ['callbacks']:
        del sys.argv[1]
        if not (HERE.parent / 'callback_bench.py').is_file():
            raise SystemExit('Apply the Web Surfer callback harness before running model arms.')
        import callback_bench

        callback_bench.main()
    else:
        bench.main()


if __name__ == '__main__':
    main()
