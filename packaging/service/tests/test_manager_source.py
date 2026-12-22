"""The exact-source loader reads the broker from each accepted source layout."""
from pathlib import Path
import subprocess
import sys
import unittest

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / 'packaging/service'))
from manager_source import MANAGER_BASE, SOURCE_LAYOUTS, authority

# The accepted rollback baseline, which keeps provider-broker/ at the repository root.
ROOT_LAYOUT = '44d4ee72c97c3a8c4479d2b931fb1c68afbfde23'


def blob(commit, path):
    return subprocess.check_output(['git', '-C', str(ROOT), 'show', f'{commit}:{path}'])


class ManagerSourceLayoutTests(unittest.TestCase):
    def test_broker_layout_is_preferred_then_the_earlier_layouts(self):
        self.assertEqual(SOURCE_LAYOUTS, ('broker', 'provider-broker', 'v2/provider-broker'))

    def test_each_existing_layout_loads_its_own_broker_tree(self):
        for commit, layout in ((ROOT_LAYOUT, 'provider-broker'), (MANAGER_BASE, 'v2/provider-broker')):
            with self.subTest(layout=layout), authority(ROOT, commit) as (root, manager, config):
                self.assertEqual((root / 'codex_service/package.py').read_bytes(),
                                 blob(commit, layout + '/codex_service/package.py'))
                self.assertEqual(Path(manager.__file__), root / 'codex_service/package.py')
                self.assertEqual(Path(config.__file__), root / 'codex_bounded/configuration.py')


if __name__ == '__main__':
    unittest.main()
