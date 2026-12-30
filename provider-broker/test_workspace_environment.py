"""Closed shape of a project folder's environment settings."""
import copy
import unittest

from codex_service.contract import Refused
from codex_service.workspace_environment import definition


class WorkspaceEnvironmentTests(unittest.TestCase):
    def test_reserved_keys_and_unclosed_shapes_refuse(self):
        selected = {'environment': {'HOME': '/home/example', 'PATH': '/usr/bin:/bin'},
            'credentials': [{'path': '/srv/synthetic-business.env', 'keys': ['GOG_KEYRING_PASSWORD']}]}
        self.assertEqual(definition(selected), selected)
        for name in ('HOME', 'PATH', 'PWD', 'ORKESTR_V2_BOOTSTRAP_TOKEN', 'CODEX_HOME', 'LD_PRELOAD', 'BASH_ENV'):
            value = copy.deepcopy(selected); value['credentials'][0]['keys'] = [name]
            with self.assertRaises(Refused): definition(value)
        for extra in ('uid', 'command', 'host_privileged'):
            with self.assertRaisesRegex(Refused, 'managed_workspace_environment_fields'):
                definition({**selected, extra: True})


if __name__ == '__main__': unittest.main()
