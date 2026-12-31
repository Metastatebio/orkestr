"""Run checkout tests with the installed adapter's versioned import path."""
import argparse
from pathlib import Path
import sys
import types
import unittest

root = Path(__file__).resolve().parents[1]
namespace = types.ModuleType("v2")
namespace.__path__ = [str(root)]
sys.modules["v2"] = namespace

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("directory", nargs="?", default="compat/v1_runtime/tests")
parser.add_argument("-p", "--pattern", default="test*.py")
parser.add_argument("-v", "--verbose", action="store_true")
args = parser.parse_args()
suite = unittest.defaultTestLoader.discover(str(root / args.directory), pattern=args.pattern)
result = unittest.TextTestRunner(verbosity=2 if args.verbose else 1).run(suite)
sys.exit(not result.wasSuccessful())
