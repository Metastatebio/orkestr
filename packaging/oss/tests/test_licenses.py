"""The licence list names every shipped package and refuses one without a licence."""
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location('licenses', Path(__file__).resolve().parents[1] / 'licenses.py')
licenses = importlib.util.module_from_spec(spec)
spec.loader.exec_module(licenses)


class LicenceTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)

    def package(self, name, licence='MIT', text=None):
        root = self.root / name
        root.mkdir()
        if text:
            (root / 'LICENSE-MIT').write_text(text)
        return {'id': name, 'name': name, 'version': '1.0.0', 'license': licence, 'license_file': None,
                'repository': 'https://example.test/' + name, 'manifest_path': str(root / 'Cargo.toml')}

    def test_only_what_is_linked_is_listed(self):
        names = ('orkestr-v2-server', 'orkestr-v2-ui', 'direct', 'indirect', 'test-only', 'build-only')
        links = {'orkestr-v2-server': [('direct', None), ('test-only', 'dev')], 'orkestr-v2-ui': [('build-only', 'build')],
                 'direct': [('indirect', None)]}
        metadata = {'packages': [self.package(name) for name in names], 'workspace_members': list(names[:2]),
                    'resolve': {'nodes': [{'id': name, 'deps': [{'pkg': to, 'dep_kinds': [{'kind': kind}]}
                                                                for to, kind in links.get(name, [])]} for name in names]}}
        self.assertEqual([p['name'] for p in licenses.linked(metadata)], ['direct', 'indirect'])

    def test_equal_texts_appear_once_and_missing_ones_are_said(self):
        text = licenses.document('Packages', [self.package('a', text='same text'), self.package('b', text='same text'),
                                  self.package('c')])
        self.assertEqual(text.count('same text'), 1)
        self.assertIn('a 1.0.0, b 1.0.0', text)
        self.assertIn('c 1.0.0: MIT (no text in the package; https://example.test/c)', text)

    def test_a_package_without_any_licence_stops_the_build(self):
        with self.assertRaisesRegex(ValueError, 'no licence information: d 1.0.0'):
            licenses.document('Packages', [self.package('d', licence=None)])

    def test_browser_packages_follow_nested_versions(self):
        modules = self.root / 'node_modules'
        for path, name, version, needs in (('outer', 'outer', '1.0.0', {'inner': '*'}), ('inner', 'inner', '2.0.0', {}),
                                           ('outer/node_modules/inner', 'inner', '1.0.0', {}), ('unused', 'unused', '1.0.0', {})):
            (modules / path).mkdir(parents=True)
            (modules / path / 'package.json').write_text(json.dumps(
                {'name': name, 'version': version, 'license': 'MIT', 'dependencies': needs}))
        self.assertEqual([(p['name'], p['version']) for p in licenses.browser(modules, 'outer')],
                         [('inner', '1.0.0'), ('outer', '1.0.0')])
        with self.assertRaisesRegex(ValueError, 'browser package missing'):
            licenses.browser(modules, 'absent')


if __name__ == '__main__':
    unittest.main()
