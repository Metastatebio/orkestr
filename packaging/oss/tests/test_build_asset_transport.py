"""Verify the pinned Gitleaks workflow download routes."""
from pathlib import Path
import shlex
import unittest

ROOT = Path(__file__).resolve().parents[3]


class BuildAssetTransportTests(unittest.TestCase):
    def test_gitleaks_keeps_its_reviewed_digest_on_the_anonymous_api_route(self):
        workflow = (ROOT / '.github/workflows/ci.yml').read_text()
        line = next(line.strip() for line in workflow.splitlines()
                    if line.strip().startswith('curl ') and 'gitleaks' in line)
        argv = shlex.split(line)
        self.assertIn('https://api.github.com/repos/gitleaks/gitleaks/releases/assets/378332058', argv)
        self.assertIn('Accept: application/octet-stream', argv)
        self.assertIn('X-GitHub-Api-Version: 2022-11-28', argv)
        self.assertNotIn('Authorization:', line)
        self.assertIn('--fail', argv)
        self.assertEqual(argv[argv.index('--retry') + 1], '2')
        digest = '551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb'
        self.assertLess(workflow.index(digest), workflow.index('tar -xzf'))
        self.assertIn('sha256sum --check --status', workflow)

    def test_gitleaks_fallback_is_the_same_anonymous_asset(self):
        workflow = (ROOT / '.github/workflows/ci.yml').read_text()
        lines = [line.strip() for line in workflow.splitlines()
                 if line.strip().startswith('curl ') and 'gitleaks' in line]
        self.assertEqual(len(lines), 2)
        self.assertTrue(lines[0].endswith('&& api_ok=yes'))
        self.assertNotIn('||', workflow[workflow.index(lines[0]):workflow.index('sha256sum --check --status')])
        fallback = shlex.split(lines[1])
        self.assertIn('https://github.com/gitleaks/gitleaks/releases/download/v8.30.1/gitleaks_8.30.1_linux_x64.tar.gz',
                      fallback)
        self.assertNotIn('Authorization:', lines[1])
        self.assertNotIn('--header', fallback)
        self.assertIn('--fail', fallback)
        self.assertLess(workflow.index(lines[0]), workflow.index('if [ "$api_ok" != yes ]; then'))
        self.assertLess(workflow.index('if [ "$api_ok" != yes ]; then'), workflow.index(lines[1]))
        self.assertLess(workflow.index(lines[1]), workflow.index('sha256sum --check --status'))
