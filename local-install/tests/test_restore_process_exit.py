"""Recover a synthetic dormant restore after its process exits during copy."""

from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

import test_dormant_restore as dormant

launcher, recovery = dormant.launcher, dormant.recovery


class RestoreProcessExitTests(unittest.TestCase):
    setUp = dormant.DormantRestoreTests.setUp
    prepare = dormant.DormantRestoreTests.prepare

    def test_partial_stage_stays_private_and_rolls_back_after_process_exit(self):
        snapshot, target = self.prepare()
        data = target / 'data'
        database = snapshot / 'core.sqlite3'
        before = {name: (target / name).read_bytes() for name in ('install.json', 'control/bootstrap.token')}
        snapshot_bytes = database.read_bytes()
        marker = target / 'control/restore-dormant.json'
        stage = data / '.restore-stage'
        code = '''
import os
from pathlib import Path
import shutil
import sys
sys.path.insert(0, sys.argv[1])
import recovery

def interrupt_copy(source, destination):
    destination.write_bytes(source.read_bytes()[:64])
    os._exit(17)

os.umask(0o022)
shutil.copyfile = interrupt_copy
recovery.restore_apply(Path(sys.argv[2]), Path(sys.argv[3]))
'''
        process = subprocess.run([sys.executable, '-I', '-S', '-B', '-c', code,
                                  str(Path(recovery.__file__).parent), str(target), str(snapshot)],
                                 capture_output=True, text=True, timeout=10)
        self.assertEqual(process.returncode, 17, process.stderr)
        self.assertEqual(stage.read_bytes(), snapshot_bytes[:64])
        self.assertTrue(marker.is_file())
        mode = stage.stat().st_mode & 0o777
        with patch.object(launcher, 'start') as start:
            with self.assertRaisesRegex(RuntimeError, 'dormant'):
                launcher.serve(target)
        start.assert_not_called()

        recovery.restore_rollback(target)
        self.assertEqual(mode, 0o600)
        self.assertFalse(marker.exists())
        self.assertEqual(list(data.iterdir()), [])
        self.assertEqual(database.read_bytes(), snapshot_bytes)
        for name, value in before.items():
            self.assertEqual((target / name).read_bytes(), value)

        recovery.restore_apply(target, snapshot)
        self.assertEqual((data / 'core.sqlite3').read_bytes(), snapshot_bytes)
        recovery.restore_rollback(target)
        self.assertEqual(list(data.iterdir()), [])

    def test_rollback_refuses_links_and_directories_at_the_staging_name(self):
        snapshot, target = self.prepare()
        with patch('shutil.copyfile', side_effect=OSError('synthetic interruption')):
            with self.assertRaises(OSError):
                recovery.restore_apply(target, snapshot)

        outside = self.root / 'outside'
        outside.write_bytes(b'preserve')
        stage = target / 'data/.restore-stage'
        marker = target / 'control/restore-dormant.json'
        for create, remove in ((lambda: stage.symlink_to(outside), stage.unlink),
                               (lambda: stage.hardlink_to(outside), stage.unlink),
                               (stage.mkdir, stage.rmdir)):
            create()
            with self.assertRaisesRegex(RuntimeError, 'invalid dormant restore staging file'):
                recovery.restore_rollback(target)
            self.assertTrue(marker.is_file())
            remove()
        self.assertEqual(outside.read_bytes(), b'preserve')
        recovery.restore_rollback(target)

    def test_rollback_refuses_a_staging_file_beside_a_completed_database(self):
        snapshot, target = self.prepare()
        recovery.restore_apply(target, snapshot)
        stage = target / 'data/.restore-stage'
        stage.write_bytes(b'extra')
        with self.assertRaisesRegex(RuntimeError, 'unexpected data files'):
            recovery.restore_rollback(target)
        self.assertEqual(stage.read_bytes(), b'extra')
        self.assertTrue((target / 'data/core.sqlite3').is_file())
        self.assertTrue((target / 'control/restore-dormant.json').is_file())
