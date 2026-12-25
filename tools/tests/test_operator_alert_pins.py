"""The operator-alerts handoff pins resolve every installed source and both migrations."""
from contextlib import redirect_stdout
import importlib.util
from io import StringIO
from pathlib import Path
import unittest

TOOLS = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location('operator_alert_pins', TOOLS / 'operator-alerts/pins.py')
PINS = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PINS)


class OperatorAlertPins(unittest.TestCase):
    def test_every_installed_source_and_migration_is_pinned(self):
        output = StringIO()
        with redirect_stdout(output):
            PINS.main()
        pinned = [line.split('  ', 1)[1] for line in output.getvalue().splitlines() if '  ' in line]
        self.assertEqual(pinned[4:], list(PINS.INSTALL))
        self.assertEqual([Path(name).name for name in pinned[:4]],
                         ['0116_operator_alerts.sql', '0117_operator_alert_credential.sql'] * 2)


if __name__ == '__main__':
    unittest.main()
