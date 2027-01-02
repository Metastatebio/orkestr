"""The upgrade guide and the upgrade test use the same commands."""
import importlib.util
from pathlib import Path
import unittest

HERE = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('oss_upgrade_test', HERE / 'upgrade_test.py')
upgrade = importlib.util.module_from_spec(spec)
spec.loader.exec_module(upgrade)


class UpgradeGuideTests(unittest.TestCase):
    def test_the_guide_has_the_tested_backup_and_way_back(self):
        guide = (HERE.parents[1] / 'docs/install/upgrade.md').read_text()
        self.assertIn("-c '" + upgrade.BACKUP + "'", guide)
        self.assertIn('-xzpf /backup/orkestr-beta.6.tgz -C /', guide)
        # Going back never deletes anything before the old version runs again.
        self.assertLess(guide.index('When you have seen your chats there'), guide.index('docker volume rm'))


if __name__ == '__main__':
    unittest.main()
