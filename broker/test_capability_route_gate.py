"""Route gate for capability watchers: a gated watcher runs only for a trusted `core` route.

Synthetic fixtures only. No Core, systemd unit or host route file is touched.
"""
import json
import os
from pathlib import Path
import tempfile
import threading
import unittest

from codex_service import capability_gateway as gateway
from codex_service.contract import Refused

UID = os.getuid()
CORE = {'format': gateway.ROUTE_FORMAT, 'mode': 'core', 'changed_at_ms': 1_800_000_000_000,
        'changed_by': 'coordinator'}
GATED = 'platform.timer-stall-watch'
FREE = 'platform.owner-notify-delivery'
OWNER = '33333333-3333-4333-8333-333333333333'
CONVERSATION = '11111111-1111-4111-8111-111111111111'


def binding(capability):
    return {'owner': OWNER, 'conversation': CONVERSATION, 'id': capability, 'version': '1.0.0',
            'target': CONVERSATION, 'operation': 'watch'}


class RouteCase(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.root.chmod(0o755)
        self.path = self.root / 'monitor-route.json'
        self.route = gateway.Route({'file': str(self.path), 'rows': {GATED: 'timer-stall-watch'}}, trusted_uid=UID)

    def write(self, value, mode=0o644):
        raw = value if isinstance(value, bytes) else json.dumps(value).encode()
        self.path.write_bytes(raw)
        self.path.chmod(mode)


class RouteModeTests(RouteCase):
    def test_only_a_trusted_valid_core_file_selects_core(self):
        self.assertEqual(self.route.mode(), 'legacy')  # missing
        self.write(CORE)
        self.assertEqual(self.route.mode(), 'core')
        self.write({'format': gateway.ROUTE_FORMAT, 'mode': 'core'})
        self.assertEqual(self.route.mode(), 'core')
        self.write({**CORE, 'mode': 'legacy'})
        self.assertEqual(self.route.mode(), 'legacy')

    def test_untrusted_or_unsafe_files_mean_legacy(self):
        self.write(CORE)
        foreign = gateway.Route({'file': str(self.path), 'rows': {GATED: 'row'}}, trusted_uid=UID + 1)
        self.assertEqual(foreign.mode(), 'legacy')
        for mode in (0o664, 0o646):
            self.write(CORE, mode)
            self.assertEqual(self.route.mode(), 'legacy', oct(mode))
        self.path.unlink()
        target = self.root / 'target.json'
        target.write_text(json.dumps(CORE))
        self.path.symlink_to(target)
        self.assertEqual(self.route.mode(), 'legacy')
        self.path.unlink()
        self.path.mkdir()
        self.assertEqual(self.route.mode(), 'legacy')
        self.path.rmdir()
        self.write(CORE)
        for mode in (0o775, 0o757):
            self.root.chmod(mode)
            self.assertEqual(self.route.mode(), 'legacy', oct(mode))
        self.root.chmod(0o755)
        self.assertEqual(self.route.mode(), 'core')
        fifo = gateway.Route({'file': str(self.root / 'fifo'), 'rows': {GATED: 'row'}}, trusted_uid=UID)
        os.mkfifo(self.root / 'fifo')
        self.assertEqual(fifo.mode(), 'legacy')

    def test_symlinked_directory_means_legacy(self):
        real = self.root / 'real'
        real.mkdir(mode=0o755)
        real.chmod(0o755)
        (real / 'monitor-route.json').write_text(json.dumps(CORE))
        (real / 'monitor-route.json').chmod(0o644)
        (self.root / 'link').symlink_to(real)
        direct = gateway.Route({'file': str(real / 'monitor-route.json'), 'rows': {GATED: 'row'}}, trusted_uid=UID)
        linked = gateway.Route({'file': str(self.root / 'link' / 'monitor-route.json'), 'rows': {GATED: 'row'}},
                               trusted_uid=UID)
        # The real directory is trusted, so only the lstat of the symlinked directory refuses.
        self.assertEqual(direct.mode(), 'core')
        self.assertEqual(linked.mode(), 'legacy')

    def test_invalid_content_means_legacy(self):
        for value in (b'', b'{', b'\xff', b'[]', {'mode': 'core'}, {**CORE, 'format': 'other'},
                      {**CORE, 'mode': 'shadow'}, {**CORE, 'extra': 1}, {**CORE, 'changed_at_ms': True},
                      {**CORE, 'changed_at_ms': 0}, {**CORE, 'changed_by': 'a b'},
                      {'format': gateway.ROUTE_FORMAT, 'mode': 'core', 'changed_by': 'x'},
                      json.dumps(CORE).encode() + b' ' * gateway.MAX_ROUTE):
            with self.subTest(value=value if not isinstance(value, bytes) else value[:16]):
                self.write(value)
                self.assertEqual(self.route.mode(), 'legacy')


class WatchLoopTests(RouteCase):
    def run_pass(self, route):
        """Run one watcher pass and return the capability IDs it tried to claim."""
        lab = gateway.Gateway.__new__(gateway.Gateway)
        lab.route = route
        lab.stopping = threading.Event()
        claimed = []

        def run_watcher(binding):
            claimed.append(binding['id'])
            if len(claimed) == 2:
                lab.stopping.set()

        lab.run_watcher = run_watcher
        lab.stopping.wait = lambda _seconds: lab.stopping.set()
        lab.watch([binding(GATED), binding(FREE)])
        return claimed

    def test_legacy_route_skips_only_gated_watchers(self):
        self.assertEqual(self.run_pass(self.route), [FREE])
        self.write({**CORE, 'mode': 'legacy'})
        self.assertEqual(self.run_pass(self.route), [FREE])

    def test_core_route_claims_gated_watchers(self):
        self.write(CORE)
        self.assertEqual(self.run_pass(self.route), [GATED, FREE])

    def test_without_a_route_every_watcher_runs(self):
        self.assertEqual(self.run_pass(None), [GATED, FREE])


class ConfigurationTests(unittest.TestCase):
    RUNTIME = {'managed_operations': True, 'agent_timer_grants': {'source': '/srv/core-grants',
                                                                  'target': '/srv/provider/grants'}}
    VALUE = {'installed': '/var/lib/orkestr/capabilities/installed.json',
             'runner': {'systemd_run': '/usr/bin/systemd-run', 'systemctl': '/usr/bin/systemctl'},
             'dispatch_version': 1, 'watchers': [binding(GATED), binding(FREE)]}
    ROUTE = {'file': '/etc/orkestr/monitor-route.json', 'rows': {GATED: 'timer-stall-watch'}}

    def test_route_is_optional_and_closed(self):
        gateway.validate_configuration(self.VALUE, self.RUNTIME)
        value = {**self.VALUE, 'route': self.ROUTE}
        self.assertEqual(gateway.validate_configuration(value, self.RUNTIME), value)
        for route in ({}, {'file': self.ROUTE['file']}, {**self.ROUTE, 'extra': 1},
                      {**self.ROUTE, 'file': 'relative.json'}, {**self.ROUTE, 'file': '/etc/a b.json'},
                      {**self.ROUTE, 'file': '/etc/../x.json'}, {**self.ROUTE, 'rows': {}},
                      {**self.ROUTE, 'rows': {'platform.unbound-watch': 'row'}},
                      {**self.ROUTE, 'rows': {GATED: 'Row'}}, {**self.ROUTE, 'rows': {GATED: ''}},
                      {**self.ROUTE, 'rows': {'Bad Id': 'row'}}, {**self.ROUTE, 'rows': [GATED]}, []):
            with self.subTest(route=route), self.assertRaisesRegex(Refused, 'capability_gateway_configuration'):
                gateway.validate_configuration({**self.VALUE, 'route': route}, self.RUNTIME)
        many = {f'example.watch{index}': 'row' for index in range(17)}
        with self.assertRaisesRegex(Refused, 'capability_gateway_configuration'):
            gateway.validate_configuration({**self.VALUE, 'route': {**self.ROUTE, 'rows': many}}, self.RUNTIME)


if __name__ == '__main__':
    unittest.main()
