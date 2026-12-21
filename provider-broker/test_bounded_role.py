"""The opt-in role alone disables plugins; no native/provider process runs."""
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from codex_bounded.configuration import FILES, ROLE_FILES
from isolation import supervisor


class ExecObserved(Exception):
    pass


class RoleTests(unittest.TestCase):
    def test_exact_native_modes_preserve_legacy_command(self):
        for mode, options in (("native", []), ("native-bounded", ["-c", "features.plugins=false"])):
            with self.subTest(mode=mode), \
                 patch.object(sys,"argv",["supervisor.py",mode,"9"]), \
                 patch.object(supervisor,"install_filter") as filter_install, \
                 patch.object(supervisor.os,"execve",side_effect=ExecObserved) as execute:
                with self.assertRaises(ExecObserved):supervisor.main()
                filter_install.assert_called_once_with(9)
                arguments=execute.call_args.args
                self.assertEqual(arguments[:2],("/opt/provider/native",
                    ["native",*options,"app-server","--listen","stdio://"]))


class ImportClosureTests(unittest.TestCase):
    def test_bounded_packages_import_with_only_their_shipped_modules(self):
        source = Path(__file__).resolve().parent
        for inventory in (FILES, ROLE_FILES):
            with self.subTest(role_package=inventory is ROLE_FILES), tempfile.TemporaryDirectory() as directory:
                package = Path(directory)
                imports = {}
                for relative in sorted(inventory):
                    parts = Path(relative).parts
                    if len(parts) != 2 or not relative.endswith(".py"):
                        continue
                    area, name = parts
                    origin = source / name if area == "broker" else source / relative
                    target = package / relative
                    target.parent.mkdir(exist_ok=True)
                    shutil.copyfile(origin, target)
                    module = name[:-3]
                    if area != "broker":
                        module = area if module == "__init__" else f"{area}.{module}"
                    imports[module] = relative
                entrypoints = {
                    "codex_bounded.broker", "codex_bounded.controller", "codex_bounded.server_child",
                    "isolation.supervisor",
                }
                if inventory is ROLE_FILES:
                    entrypoints.add("codex_bounded.roles")
                self.assertLessEqual(entrypoints, imports.keys())
                probe = """
from importlib import import_module
from pathlib import Path
import sys

package = Path(sys.argv[1])
sys.path[:0] = [str(package), str(package / "broker")]
expected = dict(entry.split("=", 1) for entry in sys.argv[2:])
for name, path in expected.items():
    module = import_module(name)
    assert Path(module.__file__).resolve() == package / path, (name, module.__file__)
"""
                result = subprocess.run(
                    [sys.executable, "-I", "-S", "-B", "-c", probe, str(package),
                     *[f"{name}={path}" for name, path in imports.items()]],
                    cwd=package, capture_output=True, text=True, timeout=15,
                )
                self.assertEqual(result.returncode, 0, result.stderr)


if __name__=="__main__":unittest.main()
