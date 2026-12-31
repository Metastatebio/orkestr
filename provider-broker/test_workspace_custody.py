"""Custody of a working directory and the Git directories it points to; synthetic folders only."""
import os
import subprocess
from pathlib import Path
import unittest

from codex_service.contract import Refused
from codex_service.workspace_custody import association, open_checked
from codex_service_fixture import ServiceFixture, UID, GID


@unittest.skipUnless(os.geteuid() == 0, 'requires disposable numeric-UID fixture')
class WorkspaceCustodyTests(unittest.TestCase):
    def setUp(self):
        self.fixture = ServiceFixture(); self.addCleanup(self.fixture.close)
        self.workspace = self.fixture.directory('private-project')
        self.git = self.workspace / '.git'; self.git.mkdir(mode=0o700); os.chown(self.git, UID, GID)

    def pointer(self, path, text):
        path.write_text(text); path.chmod(0o600); os.chown(path, UID, GID)

    @unittest.skipUnless(Path('/usr/bin/setfacl').is_file(), 'requires ACL tooling for disposable fixture')
    def test_another_executor_needs_its_own_named_acl_and_no_other_writer(self):
        executor = UID - 1
        def check(path):
            os.close(open_checked(path, UID, executor=executor, executor_gid=GID))
        with self.assertRaisesRegex(Refused, 'workspace_named_executor_acl'): check(self.workspace)
        for path in (self.workspace, self.git):
            subprocess.run(['/usr/bin/setfacl', '-m', f'u:{executor}:rwx,g::---,o::---', str(path)], check=True)
            check(path)
        self.assertEqual(association(self.workspace, UID, executor, GID), (self.git, self.git))
        subprocess.run(['/usr/bin/setfacl', '-m', 'g::rwx', str(self.git)], check=True)
        with self.assertRaisesRegex(Refused, 'workspace_unselected_acl_writer'): check(self.git)

    def test_a_worktree_names_its_git_and_common_directory(self):
        self.git.rmdir()
        external, common = self.fixture.directory('external-git'), self.fixture.directory('common-git')
        self.pointer(self.git, 'gitdir: ../external-git\n')
        self.assertEqual(association(self.workspace, UID), (external, external))
        self.pointer(external / 'commondir', '../common-git\n')
        self.assertEqual(association(self.workspace, UID), (external, common))

    def test_an_aliased_or_group_writable_git_directory_is_refused(self):
        self.git.chmod(0o770)
        with self.assertRaisesRegex(Refused, 'workspace_managed_custody'): open_checked(self.git, UID)
        self.git.chmod(0o700)
        self.git.rename(self.workspace / '.saved-git')
        self.git.symlink_to(self.workspace / '.saved-git')
        with self.assertRaisesRegex(Refused, 'workspace_git_alias'): association(self.workspace, UID)


if __name__ == '__main__': unittest.main()
