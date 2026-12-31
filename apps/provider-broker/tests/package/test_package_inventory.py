"""A fast inventory walk retains Root custody and fresh per-check observations."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from codex_service.package import Package
from codex_service.contract import Refused
from codex_bounded.configuration import FILES, ROLE_FILES, ROLES
from codex_bounded.trust import Refused as CustodyRefused


@unittest.skipUnless(os.geteuid() == 0, 'Root package custody fixture')
class PackageInventoryTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix='package-inventory-', dir='/')
        self.addCleanup(self.temporary.cleanup)
        self.parent = Path(self.temporary.name)
        self.root = self.parent / 'package'
        self.root.mkdir(mode=0o750)
        (self.root / 'sub').mkdir(mode=0o750)
        for name in ('module.py', 'sub/helper.py'):
            p = self.root / name
            p.write_text('synthetic fixture code\n')
            p.chmod(0o440)
        self.package = SimpleNamespace(root=self.root,
                                      inventory={'module.py', 'sub/helper.py'})

    def check(self):
        Package.verify_inventory(self.package)

    def test_exact_inventory_and_empty_directories_remain_valid(self):
        self.check()
        (self.root / 'empty').mkdir(mode=0o750)
        self.check()

    def test_unlisted_files_and_missing_files_refuse(self):
        extra = self.root / 'sub/unlisted.py'
        extra.write_text('synthetic extra')
        with self.assertRaises((Refused, CustodyRefused)):
            self.check()
        extra.unlink()
        (self.root / 'module.py').unlink()
        with self.assertRaises((Refused, CustodyRefused)):
            self.check()

    def test_file_directory_and_package_symlinks_refuse(self):
        for name in ('module.py', 'sub'):
            original = self.root / name
            retained = self.parent / ('retained-' + name)
            original.rename(retained)
            original.symlink_to(retained)
            with self.assertRaises((Refused, CustodyRefused)):
                self.check()
            original.unlink()
            retained.rename(original)
        alias = self.parent / 'alias'
        alias.symlink_to(self.root)
        self.package.root = alias
        with self.assertRaises((Refused, CustodyRefused)):
            self.check()

    def test_next_check_observes_hard_links_and_write_permissions(self):
        self.check()
        original = self.root / 'module.py'
        link = self.parent / 'hard-link'
        os.link(original, link)
        with self.assertRaises((Refused, CustodyRefused)):
            self.check()
        link.unlink()
        for path in (original, self.root / 'sub', self.parent):
            before = path.stat().st_mode & 0o777
            path.chmod(before | 0o020)
            with self.assertRaises((Refused, CustodyRefused)):
                self.check()
            path.chmod(before)
        self.check()

    def test_foreign_owners_and_special_files_refuse(self):
        original = self.root / 'module.py'
        os.chown(original, 65534, -1)
        with self.assertRaises((Refused, CustodyRefused)):
            self.check()
        os.chown(original, 0, -1)
        original.unlink()
        os.mkfifo(original, 0o600)
        with self.assertRaises((Refused, CustodyRefused)):
            self.check()


class BoundedImportClosureTests(unittest.TestCase):
    def run_isolated(self, package, *arguments):
        result = subprocess.run(
            [sys.executable, "-I", "-S", "-B", *arguments],
            cwd=package, capture_output=True, text=True, timeout=15,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def test_bounded_packages_import_with_only_their_shipped_modules(self):
        source = Path(__file__).resolve().parents[2]
        with patch.object(sys, "path", [str(source.parents[1] / "packaging"), *sys.path]):
            from selected_codex import entrypoint
            from selected_codex_roles import launcher

        for inventory in (FILES, ROLE_FILES):
            with self.subTest(two_roles=inventory is ROLE_FILES), tempfile.TemporaryDirectory() as directory:
                package = Path(directory)
                wrappers = {"controller.py": (entrypoint("controller"), ("check",), ["check"])}
                if inventory is FILES:
                    wrappers["launcher.py"] = (entrypoint("broker"), (), [])
                else:
                    for role in ROLES:
                        wrappers[f"launcher-{role}.py"] = (launcher(role), (), [role])
                self.assertEqual(
                    set(wrappers), {path for path in inventory if "/" not in path and path.endswith(".py")},
                )

                imports = {}
                for relative in sorted(inventory):
                    area, _, name = relative.partition("/")
                    if not name.endswith(".py"):
                        continue
                    origin = source / (name if area == "broker" else relative)
                    target = package / relative
                    target.parent.mkdir(exist_ok=True)
                    shutil.copyfile(origin, target)
                    module = name.removesuffix(".py")
                    if area != "broker":
                        module = area if module == "__init__" else f"{area}.{module}"
                    imports[module] = relative

                self.run_isolated(package, "-c", """
from importlib import import_module
from pathlib import Path
import sys

package = Path.cwd()
sys.path.insert(0, str(package))
from codex_bounded.broker import modules
modules(package)
for entry in sys.argv[1:]:
    name, path = entry.split("=", 1)
    module = import_module(name)
    assert Path(module.__file__).resolve() == package / path, (name, module.__file__)
""", *(f"{name}={path}" for name, path in imports.items()))

                for filename, (content, argv, expected) in wrappers.items():
                    with self.subTest(wrapper=filename):
                        script = package / filename
                        script.write_bytes(content)
                        target = "controller" if filename == "controller.py" else "broker"
                        output = self.run_isolated(package, "-c", """
from importlib import import_module
from inspect import signature
import json
from pathlib import Path
from runpy import run_path
import sys

target, script, *argv = sys.argv[1:]
sys.path.insert(0, str(Path.cwd()))
module = import_module(f"codex_bounded.{target}")
main = module.main
assert callable(main), f"{module.__name__}.main is not callable"
main_signature = signature(main)

def record_call(root, *args):
    main_signature.bind(root, *args)
    print(json.dumps([target, str(root), list(args)]))

module.main = record_call
sys.argv = [script, *argv]
run_path(script, run_name="__main__")
""", target, str(script), *argv)
                        self.assertEqual(json.loads(output), [target, str(package), expected])


if __name__ == '__main__':
    unittest.main()
