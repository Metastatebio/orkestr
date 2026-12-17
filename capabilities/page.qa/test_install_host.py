"""install_host.py against a fake source and a --prefix host tree (unprivileged; a small local tarball, no download)."""
import base64
import contextlib
import hashlib
import io
import json
import os
import tarfile
import tempfile
import unittest

import install_host as ih


def sha(b):
    return hashlib.sha256(b).hexdigest()


class InstallTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        t = self.tmp.name
        self.src, self.prefix = os.path.join(t, 'src'), os.path.join(t, 'host')
        files = {'package/index.mjs': b'export const x = 1;\n', 'package/package.json': b'{"name":"playwright-core","version":"9.9.9"}\n',
                 'package/lib/a.js': b'module.exports = 2;\n'}
        buf = io.BytesIO()
        with tarfile.open(fileobj=buf, mode='w:gz') as tf:
            for name, data in files.items():
                info = tarfile.TarInfo(name)
                info.size = len(data)
                tf.addfile(info, io.BytesIO(data))
        self.tgz = os.path.join(t, 'pkg.tgz')
        with open(self.tgz, 'wb') as f:
            f.write(buf.getvalue())
        lines = sorted((n[len('package/'):], sha(d)) for n, d in files.items())
        h = hashlib.sha256()
        for rel, s in lines:
            h.update(rel.encode() + b'\0' + s.encode() + b'\n')
        tree = h.hexdigest()
        os.makedirs(os.path.join(self.src, 'ops/page-qa'))
        os.makedirs(os.path.join(self.src, 'deployments/desk-login'))
        vendor = {'name': 'playwright-core', 'version': '9.9.9', 'tarball': 'file:///nonexistent',
                  'integrity': 'sha512-' + base64.b64encode(hashlib.sha512(buf.getvalue()).digest()).decode(),
                  'tree_sha256': tree, 'files': 3}
        with open(os.path.join(self.src, 'ops/page-qa/vendor.json'), 'w') as f:
            json.dump(vendor, f)
        self.tool = ('#!/usr/bin/node\nexport const VENDOR = {\n  name: "playwright-core", version: "9.9.9",\n'
                     '  dir: INSTALL_DIR + "/vendor/playwright-core-9.9.9",\n  tree_sha256: "%s",\n  files: 3,\n};\n' % tree)
        with open(os.path.join(self.src, 'ops/page-qa/page-qa'), 'w') as f:
            f.write(self.tool)
        with open(os.path.join(self.src, 'deployments/desk-login/host-tools.md'), 'w') as f:
            f.write('# tools\nnew line\n')
        os.makedirs(self.prefix + '/usr/local/libexec')
        os.makedirs(self.prefix + '/var/lib/orkestr-coordinator')
        self.old_tools = b'# tools\n'
        with open(self.prefix + ih.HOST_TOOLS, 'wb') as f:
            f.write(self.old_tools)
        self.saved = ih.HOST_TOOLS_OLD
        ih.HOST_TOOLS_OLD = sha(self.old_tools)

    def tearDown(self):
        ih.HOST_TOOLS_OLD = self.saved
        self.tmp.cleanup()

    def run_ih(self, *mode):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = ih.main(['--source', self.src, '--prefix', self.prefix, '--tarball', self.tgz, *mode])
        return code, json.loads(out.getvalue())

    def test_check_apply_verify_and_reinstall(self):
        code, r = self.run_ih('--check')
        self.assertEqual(code, 0)
        self.assertTrue(r['host_tools']['replace'])
        self.assertFalse(os.path.exists(self.prefix + ih.INSTALL_DIR), 'check writes nothing')
        code, r = self.run_ih('--apply')
        self.assertEqual(code, 0)
        inst = self.prefix + ih.INSTALL_DIR
        self.assertTrue(os.path.isfile(inst + '/vendor/playwright-core-9.9.9/lib/a.js'))
        self.assertEqual(os.stat(inst + '/page-qa').st_mode & 0o777, 0o755)
        self.assertEqual(os.stat(self.prefix + ih.HOST_TOOLS).st_mode & 0o777, 0o444)
        self.assertTrue(os.path.exists(r['backup_host_tools']))
        for d, mode in ih.STATE_DIRS:
            self.assertEqual(os.stat(self.prefix + d).st_mode & 0o777, mode)
        code, r = self.run_ih('--verify')
        self.assertEqual((code, r['problems']), (0, []))
        # A second apply keeps a copy of the previous release and leaves no staging or .old folders behind.
        code, r = self.run_ih('--apply')
        self.assertEqual(code, 0)
        self.assertTrue(os.path.isfile(os.path.join(r['backup_release'], 'page-qa')))
        self.assertEqual(sorted(os.listdir(self.prefix + '/usr/local/libexec')), ['orkestr-page-qa'])

    def test_refusals(self):
        with open(self.prefix + ih.HOST_TOOLS, 'wb') as f:
            f.write(b'someone else edited this\n')
        with self.assertRaisesRegex(ih.Stop, 'merge by hand'):
            self.run_ih('--check')
        with open(self.prefix + ih.HOST_TOOLS, 'wb') as f:
            f.write(self.old_tools)
        with open(os.path.join(self.src, 'ops/page-qa/page-qa'), 'w') as f:
            f.write(self.tool.replace('files: 3', 'files: 4'))
        with self.assertRaisesRegex(ih.Stop, 'differ'):
            self.run_ih('--check')
        with open(os.path.join(self.src, 'ops/page-qa/page-qa'), 'w') as f:
            f.write(self.tool)
        with open(self.tgz, 'ab') as f:
            f.write(b'x')
        with self.assertRaisesRegex(ih.Stop, 'integrity'):
            self.run_ih('--check')

    def test_tool_pin_matches_real_files(self):
        here = os.path.dirname(os.path.abspath(__file__))
        with open(os.path.join(here, 'page-qa'), encoding='utf-8') as f:
            pin = ih.tool_pin(f.read())
        with open(os.path.join(here, 'vendor.json'), encoding='utf-8') as f:
            v = json.load(f)
        self.assertEqual((pin['name'], pin['version'], pin['tree_sha256'], pin['files']), (v['name'], v['version'], v['tree_sha256'], v['files']))
        self.assertEqual(pin['subdir'], '/vendor/%s-%s' % (v['name'], v['version']))


if __name__ == '__main__':
    unittest.main()
