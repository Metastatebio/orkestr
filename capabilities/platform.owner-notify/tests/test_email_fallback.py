"""The product copy of orkestr-notify has no owner address or host mail path baked in: the email fallback is config-driven."""
import importlib.machinery
import importlib.util
import sys
import unittest
from pathlib import Path
from unittest import mock

BASE = Path(__file__).resolve().parents[1]
ITEMS = [{"title": "t", "body": "b", "link": "", "severity": "warn", "email_subject": ""}]


def load_script():
    loader = importlib.machinery.SourceFileLoader("orkestr_notify_email_test", str(BASE / "bin/orkestr-notify"))
    module = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
    sys.dont_write_bytecode = True
    loader.exec_module(module)
    return module


class EmailFallback(unittest.TestCase):
    def test_not_configured_sends_nothing_and_reports_it(self):
        m = load_script()
        with mock.patch.object(m.subprocess, "run") as run:
            self.assertEqual(m.send_email(ITEMS, {}), (False, "email fallback not configured"))
            self.assertEqual(m.send_email(ITEMS, {"emailFallback": {"user": "mail"}}), (False, "email fallback not configured"))
        run.assert_not_called()

    def test_configured_runs_the_declared_sender_as_the_declared_user(self):
        m = load_script()
        conf = {"emailFallback": {"user": "mailer", "dir": "/srv/mail", "envFile": "/etc/mail.env", "to": "ops@example.invalid"}}
        done = mock.Mock(returncode=0)
        with mock.patch.object(m.subprocess, "run", return_value=done) as run:
            self.assertEqual(m.send_email(ITEMS, conf), (True, "email rc=0"))
        argv = run.call_args[0][0]
        self.assertIn("User=mailer", argv)
        self.assertIn("EnvironmentFile=/etc/mail.env", argv)
        self.assertIn("ops@example.invalid", argv)
        self.assertIn("/srv/mail/outlook_send.py", argv)

    def test_dry_run_needs_no_config(self):
        m = load_script()
        with mock.patch.dict(m.os.environ, {"ORKESTR_NOTIFY_EMAIL_DRY_RUN": "1"}), mock.patch("builtins.print"):
            self.assertEqual(m.send_email(ITEMS, {}), (True, "email dry run"))

    def test_payload_carries_no_owner_address_or_host_mail_path(self):
        text = (BASE / "bin/orkestr-notify").read_text()
        for private in ("@gmail" + ".com", "/home/open" + "claw", "azure-mail-easy" + "lab", "oguz" + "can"):
            self.assertNotIn(private, text)


if __name__ == "__main__":
    unittest.main()
