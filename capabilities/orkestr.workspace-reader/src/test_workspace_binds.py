"""The reader's mount namespace binds exactly the pinned folders under /home."""
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location('workspace_binds', Path(__file__).resolve().parent / 'workspace_binds.py')
BINDS = importlib.util.module_from_spec(spec)
spec.loader.exec_module(BINDS)

A = '00000000-0000-4000-8000-0000000000a1'
B = '00000000-0000-4000-8000-0000000000b2'
C = '00000000-0000-4000-8000-0000000000c3'
D = '00000000-0000-4000-8000-0000000000d4'
E = '00000000-0000-4000-8000-0000000000e5'


class Render(unittest.TestCase):
    def plan(self, **mapping):
        return {'workspace': '/var/lib/synthetic/workspace', 'conversation_workspaces': mapping}

    def test_only_pinned_folders_under_home_are_bound_behind_hidden_homes(self):
        text, bound, skipped = BINDS.render('/plan.json', self.plan(**{
            A: {'path': '/home/alice/.hidden/workspaces/project-a', 'shared': True},
            B: '/home/alice/.other/project-b',
            C: {'path': '/home/bob/repo', 'shared': True},
            D: '/opt/synthetic/workspace/project-d',
            E: '/home/alice/with space'}))
        lines = text.splitlines()
        self.assertEqual((bound, skipped), (3, 1))
        self.assertIn('[Service]', lines)
        self.assertIn('TemporaryFileSystem=/home/alice:ro /home/bob:ro', lines)
        self.assertEqual([l for l in lines if l.startswith('BindReadOnlyPaths=')],
                         ['BindReadOnlyPaths=-/home/alice/.hidden/workspaces/project-a',
                          'BindReadOnlyPaths=-/home/alice/.other/project-b',
                          'BindReadOnlyPaths=-/home/bob/repo'])
        self.assertNotIn('/opt/synthetic', text, 'a folder outside /home needs no bind')
        self.assertNotIn('with space', text, 'an unsafe path is never written into a unit')

    def test_a_plan_without_home_folders_changes_nothing(self):
        text, bound, _ = BINDS.render('/plan.json', self.plan(**{A: '/opt/synthetic/a'}))
        self.assertEqual(bound, 0)
        self.assertNotIn('TemporaryFileSystem', text)
        self.assertNotIn('BindReadOnlyPaths', text)

    def test_unsafe_paths_are_refused(self):
        for path in ['/home/a/../b', '/home/a/b:rw', '/home/a/%n', '/home/a/"x"', '/home/a/', 'home/a/b', '/home/a//b']:
            self.assertFalse(BINDS.usable(path), path)
        self.assertTrue(BINDS.usable('/home/a/.b/c-d_e@f+g'))


class Write(unittest.TestCase):
    def test_writes_only_on_change_and_keeps_the_last_good_drop_in(self):
        with tempfile.TemporaryDirectory() as temp:
            plan, drop_in = Path(temp, 'beta.json'), Path(temp, 'reader.service.d', '50-workspace-binds.conf')
            plan.write_text(json.dumps({'conversation_workspaces': {A: '/home/alice/project'}}))
            argv = ['--plan', str(plan), '--drop-in', str(drop_in)]
            self.assertEqual(BINDS.main(argv), 0)
            first = drop_in.read_text()
            self.assertIn('BindReadOnlyPaths=-/home/alice/project', first)
            self.assertEqual(os.stat(drop_in).st_mode & 0o777, 0o644)
            stamp = os.stat(drop_in).st_mtime_ns
            self.assertEqual(BINDS.main(argv), 0)
            self.assertEqual(os.stat(drop_in).st_mtime_ns, stamp, 'unchanged: not rewritten')
            plan.write_text('{"half written')
            self.assertEqual(BINDS.main(argv), 2)
            self.assertEqual(drop_in.read_text(), first, 'a refused plan keeps the last good drop-in')
            self.assertEqual([n for n in os.listdir(drop_in.parent) if n.startswith('.')], [])


if __name__ == '__main__':
    unittest.main()
