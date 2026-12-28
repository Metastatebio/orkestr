"""Settings of the service unit that reach Core through both closed environments."""
import io
import os
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

from codex_service import server_child
from codex_service.manager import Manager

SETTINGS = {"ORKESTR_V2_POSTFIX_CONFIG": "/synthetic/postfix.json",
            "ORKESTR_V2_STEER_WAITING_OWNER": "all"}


class CoreEnvironmentTests(unittest.TestCase):
    def package(self):
        return SimpleNamespace(root=Path("/synthetic/release"), beta={}, authority_uid=os.geteuid(),
                               authority_gid=os.getegid(), identity_split=False,
                               runtime={"bootstrap_file": "/synthetic/bootstrap"},
                               whatsapp_environment=dict, environment=lambda: {"LANG": "C.UTF-8"})

    def manager_child(self, unit):
        """What the manager gives its Core child when the unit sets `unit`."""
        manager = Manager.__new__(Manager)
        manager.closed, manager.child, manager.package = False, None, self.package()
        with patch.dict(os.environ, unit, clear=True), \
                patch("codex_service.manager.ctypes.CDLL", return_value=Mock(prctl=Mock(return_value=0))), \
                patch("codex_service.qualification.start"), patch("codex_service.manager.process"), \
                patch("codex_service.manager.subprocess.Popen", side_effect=InterruptedError) as popen:
            with self.assertRaises(InterruptedError):
                manager.start()
        return popen.call_args.kwargs["env"]

    def core(self, given):
        """What Core gets when its child process was started with `given`."""
        with patch.dict(os.environ, given, clear=True), patch.object(server_child.os, "getppid", return_value=7), \
                patch.object(server_child.ctypes, "CDLL", return_value=Mock(prctl=Mock(return_value=0))), \
                patch("codex_service.package.Package", return_value=self.package()), \
                patch("builtins.open", return_value=io.BytesIO(b"b" * 32)), \
                patch.object(server_child.os, "execve") as execve:
            server_child.main("7")
        return execve.call_args.args[2]

    def test_reviewed_settings_reach_core_and_others_do_not(self):
        core = self.core(self.manager_child({**SETTINGS, "ORKESTR_V2_UNREVIEWED": "1"}))
        self.assertEqual(core, {"LANG": "C.UTF-8", "ORKESTR_V2_BOOTSTRAP_TOKEN": "b" * 32, **SETTINGS})

    def test_a_setting_the_unit_leaves_out_stays_unset(self):
        self.assertFalse(set(SETTINGS) & set(self.core(self.manager_child({}))))


if __name__ == "__main__":
    unittest.main()
