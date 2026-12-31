"""Run broker tests by file name: run.py [PATTERN...]. Without a pattern it runs all of them.

Each file runs in a process of its own. The files import the broker and each
other by plain name, so the broker folder and every topic folder are on the path.
"""
from fnmatch import fnmatch
from pathlib import Path
import subprocess
import sys
import unittest

HERE = Path(__file__).resolve().parent


def main(patterns):
    sys.path[:0] = [str(HERE.parent), *sorted(str(path) for path in HERE.iterdir() if path.is_dir())]
    if patterns[:1] == ['--file']:
        suite = unittest.defaultTestLoader.loadTestsFromName(patterns[1])
        return not unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful()
    files = sorted(HERE.glob('*/test_*.py'))
    chosen = [file for file in files if not patterns or any(fnmatch(file.name, pattern) for pattern in patterns)]
    unused = [pattern for pattern in patterns if not any(fnmatch(file.name, pattern) for file in files)]
    if unused:
        sys.exit('no such test: ' + ' '.join(unused))
    failed = []
    for file in chosen:
        print(f'== {file.relative_to(HERE)}', flush=True)
        if subprocess.run([sys.executable, '-I', '-S', '-B', __file__, '--file', file.stem]).returncode:
            failed.append(file.name)
    print(f'{len(chosen)} test files, failed: {" ".join(failed) or "none"}')
    return bool(failed)


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
