"""The UI bundle build passes repository-relative path remapping to Cargo from any checkout path."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

BUNDLE = Path(__file__).resolve().parents[3] / 'ui/scripts/bundle.sh'


class UiBundlePathTests(unittest.TestCase):
    def run_bundle(self, extra_env):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        repo = Path(scratch.name) / "owner's checkout"
        (repo / 'ui/scripts').mkdir(parents=True)
        (repo / 'core').mkdir()
        shutil.copy2(BUNDLE, repo / 'ui/scripts/bundle.sh')
        tools = Path(scratch.name) / 'tools'
        tools.mkdir()
        record = Path(scratch.name) / 'cargo.env'
        cargo = tools / 'cargo'
        # The stub records what Cargo would receive and stops the bundle there.
        cargo.write_text('#!/bin/sh\nprintf %s "$CARGO_ENCODED_RUSTFLAGS" > "$RECORD"\nexit 3\n')
        bindgen = tools / 'wasm-bindgen'
        bindgen.write_text('#!/bin/sh\necho "wasm-bindgen 0.2.129"\n')
        for tool in (cargo, bindgen):
            tool.chmod(0o755)
        env = {'PATH': f'{tools}{os.pathsep}/usr/bin{os.pathsep}/bin', 'HOME': scratch.name,
               'V2_CARGO': str(cargo), 'RECORD': str(record),
               'CARGO_TARGET_DIR': str(Path(scratch.name) / 'target'),
               'UI_BUNDLE_DIR': str(Path(scratch.name) / 'bundle'), **extra_env}
        result = subprocess.run(['bash', str(repo / 'ui/scripts/bundle.sh')], env=env,
                                capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 3, result.stderr)
        return repo, record.read_text()

    def test_checkout_path_with_an_apostrophe_reaches_cargo_with_the_remap(self):
        repo, flags = self.run_bundle({})
        self.assertEqual(flags, f'--remap-path-prefix={repo}/=')

    def test_caller_rustflags_are_kept_before_the_remap(self):
        repo, flags = self.run_bundle({'RUSTFLAGS': '-C debuginfo=0  -C opt-level=s'})
        self.assertEqual(flags.split('\x1f'), ['-C', 'debuginfo=0', '-C', 'opt-level=s',
                                               f'--remap-path-prefix={repo}/='])
        repo, flags = self.run_bundle({'CARGO_ENCODED_RUSTFLAGS': '-Cdebuginfo=0'})
        self.assertEqual(flags.split('\x1f'), ['-Cdebuginfo=0', f'--remap-path-prefix={repo}/='])


if __name__ == '__main__':
    unittest.main()
