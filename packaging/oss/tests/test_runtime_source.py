"""The image source keeps the manager's Git objects and drops the host tools."""

from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / 'runtime_source.py'


def git(checkout, *args):
    return subprocess.check_output(['git', '-C', checkout, '-c', 'user.name=Fixture',
                                    '-c', 'user.email=fixture@example.invalid', *args]).decode().strip()


class RuntimeSourceTests(unittest.TestCase):
    def test_image_source_drops_host_tools_and_their_history(self):
        with TemporaryDirectory() as temp:
            checkout = Path(temp) / 'src'
            for name in ('provider-broker/server.py', 'capabilities/example/tool.py'):
                path = checkout / name
                path.parent.mkdir(parents=True)
                path.write_text(f'# {name}\n')
            git(Path(temp), 'init', '--quiet', checkout)
            git(checkout, 'add', '.')
            git(checkout, 'commit', '--quiet', '-m', 'fixture')
            source = git(checkout, 'rev-parse', 'HEAD')
            tool = git(checkout, 'rev-parse', 'HEAD:capabilities/example/tool.py')
            subprocess.run([sys.executable, '-I', '-S', '-B', SCRIPT, checkout, source], check=True)
            self.assertFalse((checkout / 'capabilities').exists())
            self.assertEqual(git(checkout, 'rev-parse', 'HEAD'), source)
            self.assertEqual(git(checkout, 'show', f'{source}:provider-broker/server.py'), '# provider-broker/server.py')
            absent = subprocess.run(['git', '-C', checkout, 'cat-file', '-e', tool], capture_output=True)
            self.assertNotEqual(absent.returncode, 0)


if __name__ == '__main__':
    unittest.main()
