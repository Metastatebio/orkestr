"""Offline checks for the shared parts of the grant provisioning tools."""
import importlib.util
import os
from pathlib import Path
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location(
    "agent_timer_provision", Path(__file__).resolve().parents[1] / "agent_timer_provision.py")
PROV = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PROV)

A, B = (f'00000000-0000-4000-8000-00000000000{n}' for n in 'ab')
ROWS = [{'conversation_id': A, 'name': 'Notes'}, {'conversation_id': B, 'name': 'Plans'}]


class GrantProvision(unittest.TestCase):
    def test_a_conversation_is_named_by_id_or_exact_name(self):
        self.assertEqual(PROV.select(ROWS, [A, 'plans']), {A, B})
        for rows, name, code in ((ROWS, 'Note', 'unknown_conversation:Note'),
                                 (ROWS + [{'conversation_id': 'c', 'name': 'NOTES'}], 'notes', 'ambiguous_conversation:notes')):
            with self.assertRaises(PROV.ProvisionError) as caught:
                PROV.select(rows, [name])
            self.assertEqual(caught.exception.code, code)

    def test_a_grant_file_is_private_and_complete(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'grants' / (A + '.grant')
            PROV.install(path, 'a' * 64)
            self.assertTrue(PROV.valid_grant_file(path))
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            os.chmod(path, 0o644)
            self.assertFalse(PROV.valid_grant_file(path))

    def test_credentials_must_be_private(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'credentials.json'
            path.write_text('{"username": "synthetic", "password": "synthetic"}')
            os.chmod(path, 0o644)
            with self.assertRaises(PROV.ProvisionError):
                PROV.private_json(path)
            os.chmod(path, 0o600)
            self.assertEqual(PROV.private_json(path)['username'], 'synthetic')


if __name__ == '__main__':
    unittest.main()
