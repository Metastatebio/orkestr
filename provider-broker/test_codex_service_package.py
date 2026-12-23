"""Explicit root run: protected dummy package, fixed synthetic ELF, local IPC."""
import io
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import time
import unittest
from unittest.mock import patch

from codex_bounded.trust import digest, exists, process, protected, Refused as TrustRefused
from codex_service.contract import Refused
from codex_service.custody import StateLock, OwnedSocket
from codex_service.manager import Manager
from codex_service.package import PROVIDER_QUOTA_ENV, CODEX_QUOTA_FILE_ENV, DESKTOP_BROKER_ENV, TIMER_CONFIG_ENV, V1_CHAT_ICONS_ENV, LIVE_MAP_ENV, METRICS_BIND_ENV, ACCESS_LOG_ENV, WHATSAPP_CHATS_ENV, WHATSAPP_ROUTE_ENV, WHATSAPP_EGRESS_CONFIG_ENV, PUSH_ENV, PUSH_CONTACT_ENV, Package, live_map_path, push_environment, trusted_origin
from codex_service_fixture import ServiceFixture, UID, GID


class TrustedProxyEnvironmentTests(unittest.TestCase):
    def test_trust_is_forwarded_only_from_the_sealed_runtime_option(self):
        stub = object.__new__(Package)
        stub.provider_home, stub.data, stub.root = Path("/p"), Path("/d"), Path("/r")
        stub.runtime = {"port": 19842, "trusted_origin": "https://example.invalid"}
        stub.live_map = None
        enable = "ORKESTR_TRUST_PROXY_HEADERS"
        addresses = "ORKESTR_TRUSTED_PROXY_IPS"
        with patch.dict(os.environ, {enable: "1", addresses: "192.0.2.10"}):
            for enabled in (None, False, True):
                with self.subTest(enabled=enabled):
                    if enabled is not None:
                        stub.runtime["trusted_loopback_proxy"] = enabled
                    environment = stub.environment()
                    self.assertEqual(environment.get(enable), "1" if enabled else None)
                    self.assertEqual(environment.get(addresses), "127.0.0.1" if enabled else None)


class LiveMapPathTests(unittest.TestCase):
    def test_optional_live_map_is_absolute_and_only_reaches_server_environment(self):
        self.assertEqual(live_map_path("/var/lib/synthetic/map.json"), "/var/lib/synthetic/map.json")
        for bad in ("relative/map.json", "/", "/var/../map.json", "/x\0y", "/x\ny", 7, None, "/" + "a" * 4096):
            with self.assertRaises(Refused):
                live_map_path(bad)
        stub = object.__new__(Package)
        stub.provider_home, stub.data, stub.root = Path("/p"), Path("/d"), Path("/r")
        stub.runtime = {"port": 19842, "trusted_origin": "https://example.invalid"}
        stub.live_map = None
        self.assertNotIn(LIVE_MAP_ENV, Package.environment(stub))
        self.assertEqual(Package.environment(stub)[METRICS_BIND_ENV], "127.0.0.1:19843")
        self.assertEqual(Package.environment(stub)[ACCESS_LOG_ENV], "quiet")
        stub.runtime = {**stub.runtime, "metrics_port": 19850}
        self.assertEqual(Package.environment(stub)[METRICS_BIND_ENV], "127.0.0.1:19850")
        stub.runtime = {"port": 19842, "trusted_origin": "https://example.invalid"}
        stub.live_map = "/var/lib/synthetic/map.json"
        self.assertEqual(Package.environment(stub)[LIVE_MAP_ENV], "/var/lib/synthetic/map.json")
        self.assertNotIn(DESKTOP_BROKER_ENV, Package.environment(stub))
        stub.desktop_broker = "/var/lib/synthetic/desktop-broker.json"
        self.assertEqual(Package.environment(stub)[DESKTOP_BROKER_ENV], "/var/lib/synthetic/desktop-broker.json")
        with patch.dict(os.environ, {PROVIDER_QUOTA_ENV: "/untrusted/inherited.json"}):
            self.assertNotIn(PROVIDER_QUOTA_ENV, Package.environment(stub))
        stub.provider_quota = "/var/lib/synthetic/provider-quota.json"
        self.assertEqual(Package.environment(stub)[PROVIDER_QUOTA_ENV], stub.provider_quota)
        self.assertNotIn(TIMER_CONFIG_ENV, Package.environment(stub))
        stub.timer_config = "/var/lib/synthetic/timers.json"
        self.assertEqual(Package.environment(stub)[TIMER_CONFIG_ENV], "/var/lib/synthetic/timers.json")
        self.assertNotIn(V1_CHAT_ICONS_ENV, Package.environment(stub))
        stub.v1_chat_icons_dir = "/var/lib/synthetic/icons"
        self.assertEqual(Package.environment(stub)[V1_CHAT_ICONS_ENV], "/var/lib/synthetic/icons")
        self.assertNotIn(WHATSAPP_CHATS_ENV, Package.environment(stub))
        stub.whatsapp_chats = "/var/lib/synthetic/whatsapp-chats.json"
        self.assertEqual(Package.environment(stub)[WHATSAPP_CHATS_ENV], "/var/lib/synthetic/whatsapp-chats.json")
        # The Codex quota projection file for the server's parallel Deep gate.
        self.assertNotIn(CODEX_QUOTA_FILE_ENV, Package.environment(stub))
        stub.codex_quota_file = "/var/lib/orkestr-provider-quota/codex.json"
        self.assertEqual(Package.environment(stub)[CODEX_QUOTA_FILE_ENV],
                         "/var/lib/orkestr-provider-quota/codex.json")


class WhatsAppEnvironmentTests(unittest.TestCase):
    def test_whatsapp_paths_use_the_existing_path_validation(self):
        stub = object.__new__(Package)
        stub.provider_home, stub.data, stub.root = Path("/p"), Path("/d"), Path("/r")
        stub.runtime = {"port": 19842, "trusted_origin": "https://example.invalid"}
        stub.authority_uid = UID
        stub.live_map = None
        for name in ("ORKESTR_V2_WHATSAPP_ROUTE", "ORKESTR_V2_WHATSAPP_EGRESS_CONFIG"):
            for path in ("", "relative.json", "/var/../config.json", "/config\n.json"):
                with self.subTest(name=name, path=path), patch.dict(os.environ, {name: path}, clear=True):
                    with self.assertRaisesRegex(Refused, "live_map_path"):
                        stub.environment()


class PushEnvironmentTests(unittest.TestCase):
    def test_the_unit_switch_and_contact_reach_the_server(self):
        stub = object.__new__(Package)
        stub.provider_home, stub.data, stub.root = Path("/p"), Path("/d"), Path("/r")
        stub.runtime = {"port": 19842, "trusted_origin": "https://example.invalid"}
        stub.live_map = None
        with patch.dict(os.environ, {}, clear=True):
            self.assertEqual(push_environment(), {})
            self.assertNotIn(PUSH_ENV, stub.environment())
        for contact in ("https://orkestr.example.test", "mailto:owner@example.test"):
            configured = {PUSH_ENV: "on", PUSH_CONTACT_ENV: contact}
            with patch.dict(os.environ, configured, clear=True):
                self.assertEqual(push_environment(), configured)
                self.assertEqual({k: stub.environment()[k] for k in configured}, configured)

    def test_settings_are_ignored_while_push_is_off(self):
        for switch in ({}, {PUSH_ENV: "off"}, {PUSH_ENV: ""}):
            for contact in ("", "nonsense", "https://orkestr.example.test"):
                with self.subTest(switch=switch, contact=contact), patch("sys.stderr", io.StringIO()) as log, \
                        patch.dict(os.environ, {**switch, PUSH_CONTACT_ENV: contact}, clear=True):
                    self.assertEqual((push_environment(), log.getvalue()), ({}, ""))

    def test_an_unusable_setting_is_reported_and_leaves_push_off(self):
        cases = [({PUSH_ENV: value}, "push_switch") for value in ("1", "true", "ON", "on ")]
        cases += [({PUSH_ENV: "on", PUSH_CONTACT_ENV: value}, "push_contact") for value in
                  ("", "owner@example.test", "mailto:owner", "http://example.test", "https://", "https://a b",
                   "https://localhost", "https://10.0.0.1", "https://example.test/" + "a" * 200)]
        for configured, code in cases:
            with self.subTest(configured=configured), patch("sys.stderr", io.StringIO()) as log, \
                    patch.dict(os.environ, configured, clear=True):
                self.assertEqual(push_environment(), {})
                self.assertEqual(log.getvalue(), "ALERT orkestr-v2-manager %s_invalid; starting without notifications\n" % code)


class TrustedOriginTests(unittest.TestCase):
    def test_https_and_loopback_http_on_any_port_are_trusted(self):
        for origin in ("https://orkestr.example.test", "https://orkestr.example.test:8443",
                       "http://127.0.0.1:19822", "http://127.0.0.1:8080", "http://127.0.0.1:65535"):
            with self.subTest(origin=origin):
                self.assertEqual(trusted_origin(origin), origin)

    def test_cleartext_off_loopback_and_malformed_origins_are_refused(self):
        for origin in ("http://orkestr.example.test", "http://192.168.1.20:19822", "http://localhost:19822",
                       "http://127.0.0.1", "http://127.0.0.1:0", "http://127.0.0.1:080", "http://127.0.0.1:65536",
                       "http://127.0.0.1:19822/", "https://orkestr.example.test/", "https://a b.test",
                       "https://" + "a" * 600, None, 19822):
            with self.subTest(origin=origin):
                with self.assertRaises(Refused):
                    trusted_origin(origin)


@unittest.skipUnless(os.geteuid() == 0, "explicit root run required for protected synthetic fixture")
class PackageTests(unittest.TestCase):
    def setUp(self):
        self.fixture = ServiceFixture()
        self.addCleanup(self.fixture.close)
        self.receipt = self.fixture.prepare()
        self.root = self.fixture.package

    def test_package_and_environment_never_read_dummy_account_or_select_other_mode(self):
        original = Path.open
        def guarded(path, *args, **kwargs):
            self.assertNotEqual(path, self.fixture.auth)
            return original(path, *args, **kwargs)
        with patch.object(Path, "open", guarded):
            package = Package(self.root, self.receipt["manifest_sha256"])
        environment = package.environment()
        self.assertIn("ORKESTR_V2_BETA_CONFIG", environment)
        self.assertEqual(environment["ORKESTR_V2_UI_DIST"], str(self.root / "ui"))
        self.assertNotIn("ORKESTR_V2_EXECUTION_CONFIG", environment)
        self.assertNotIn("CODEX_HOME", environment)
        self.assertNotIn("ORKESTR_V2_LIVE_MAP", environment)
        self.assertFalse(package.control.exists())
        self.assertFalse(package.endpoint.exists())
        self.assertEqual(list(self.fixture.account.iterdir()), [])

    def test_legacy_companion_switch_is_explicit_boolean_and_not_implied_by_inventory(self):
        self.assertFalse(Package(self.root).beta.get("legacy_companions", False))
        self.fixture.alter("beta.json", lambda value: value.update(legacy_companions=True))
        self.assertTrue(Package(self.root).beta["legacy_companions"])
        for invalid in ("true", 1, None):
            self.fixture.alter("beta.json", lambda value: value.update(legacy_companions=invalid))
            with self.assertRaisesRegex(Refused, "beta_legacy_companions"):
                Package(self.root)

    def test_unknown_beta_key_is_refused_even_with_a_valid_registry(self):
        self.fixture.alter("beta.json", lambda value: value.update(capability_registry={}, unexpected=True))
        with self.assertRaisesRegex(Refused, "^beta_format$"):
            Package(self.root, self.fixture.receipt["manifest_sha256"])

    def test_registry_refuses_unknown_fields_and_non_boolean_lock(self):
        for invalid in ({"extra": True}, {"lock_operations": 1}):
            with self.subTest(registry=invalid):
                self.fixture.alter("beta.json", lambda value: value.update(capability_registry=invalid))
                with self.assertRaisesRegex(Refused, "^beta_capability_registry$"):
                    Package(self.root, self.fixture.receipt["manifest_sha256"])

    def test_optional_maintenance_marker_is_external_root_controlled_and_not_inventory(self):
        directory = self.fixture.root / "operator-maintenance"
        directory.mkdir(mode=0o755)
        marker = directory / "hold"
        self.fixture.alter("beta.json", lambda value: value.update(deploy_maintenance_marker=str(marker)))
        package = Package(self.root, self.fixture.receipt["manifest_sha256"])
        self.assertNotIn(str(marker), package.manifest["files"])
        self.assertFalse(marker.exists(), "packaging never creates or clears maintenance")
        marker.write_text("synthetic transition")
        Package(self.root, self.fixture.receipt["manifest_sha256"])
        directory.chmod(0o777)
        with self.assertRaises(TrustRefused):
            Package(self.root, self.fixture.receipt["manifest_sha256"])
        directory.chmod(0o755)
        for invalid in ("relative/hold", str(self.fixture.home / "hold")):
            self.fixture.alter("beta.json", lambda value: value.update(deploy_maintenance_marker=invalid))
            with self.assertRaises((Refused, TrustRefused)):
                Package(self.root, self.fixture.receipt["manifest_sha256"])

    def test_optional_release_interruption_directory_is_external_and_protected(self):
        # ORK-792: Core binds this Root directory at startup; packaging only checks it.
        directory = self.fixture.root / "release-interruptions"
        directory.mkdir(mode=0o750)
        self.fixture.alter("beta.json", lambda value: value.update(release_interruption_dir=str(directory)))
        package = Package(self.root, self.fixture.receipt["manifest_sha256"])
        self.assertNotIn(str(directory), package.manifest["files"])
        directory.chmod(0o777)
        with self.assertRaises(TrustRefused):
            Package(self.root, self.fixture.receipt["manifest_sha256"])
        directory.chmod(0o750)
        for invalid in ("relative/records", str(self.fixture.home / "records")):
            self.fixture.alter("beta.json", lambda value: value.update(release_interruption_dir=invalid))
            with self.assertRaises((Refused, TrustRefused)):
                Package(self.root, self.fixture.receipt["manifest_sha256"])

    def test_optional_native_attach_directory_is_external_and_protected(self):
        # Core binds this Root directory of native-attach holds; packaging only checks it.
        directory = self.fixture.root / "native-attach"
        directory.mkdir(mode=0o750)
        self.fixture.alter("beta.json", lambda value: value.update(native_attach_dir=str(directory)))
        package = Package(self.root, self.fixture.receipt["manifest_sha256"])
        self.assertNotIn(str(directory), package.manifest["files"])
        directory.chmod(0o777)
        with self.assertRaises(TrustRefused):
            Package(self.root, self.fixture.receipt["manifest_sha256"])
        directory.chmod(0o750)
        for invalid in ("relative/holds", str(self.fixture.home / "holds")):
            self.fixture.alter("beta.json", lambda value: value.update(native_attach_dir=invalid))
            with self.assertRaises((Refused, TrustRefused)):
                Package(self.root, self.fixture.receipt["manifest_sha256"])

    def test_running_package_rechecks_root_owned_bytecode_without_relaxing_inventory(self):
        package = Package(self.root, self.receipt["manifest_sha256"])
        cache = self.root / "broker/__pycache__"
        cache.mkdir(mode=0o750)
        artifact = cache / "synthetic.cpython-312.pyc"
        artifact.write_bytes(b"synthetic bytecode")
        artifact.chmod(0o640)
        with self.assertRaisesRegex(Refused, "unexpected_package_file"):
            package.verify_inventory()
        artifact.unlink()
        cache.rmdir()
        package.verify_inventory()

    def test_fixture_owns_protected_ancestry_without_relaxing_writable_parent_refusal(self):
        self.assertEqual(self.fixture.root.parent, Path("/"))
        self.assertEqual(protected(self.root, True), self.root)
        delegated = self.fixture.root / "synthetic-delegated-parent"
        delegated.mkdir(mode=0o755)
        delegated.chmod(0o777)
        child = delegated / "package"
        child.mkdir(mode=0o755)
        with self.assertRaisesRegex(TrustRefused, "protected_package_required"):
            protected(child, True)

    def test_fixed_no_site_entry_rejects_missing_flags_before_package_import(self):
        for options in (("-I", "-B"), ("-S", "-B"), ("-I", "-S")):
            result = subprocess.run([str(Path("/usr/bin/python3").resolve()), *options,
                str(self.root / "codex_service/entry.py"), "broker", "invalid"],
                env={"PATH": "/usr/bin:/bin"}, capture_output=True, timeout=3)
            self.assertEqual(result.returncode, 2)
            self.assertEqual(result.stderr, b"selected Codex service entry refused\n")
        self.assertFalse((self.fixture.endpoint / "control.sock").exists())

    def test_hash_drift_and_rehashed_cross_binding_refuse(self):
        source = self.root / "codex_service/contract.py"
        source.write_bytes(source.read_bytes() + b"\n# synthetic drift\n")
        result = subprocess.run([str(self.root / "manager.py"), self.receipt["manifest_sha256"]],
            env={"PATH": "/usr/bin:/bin"}, capture_output=True, timeout=3)
        self.assertEqual(result.returncode, 2)
        self.assertFalse((self.fixture.endpoint / "control.sock").exists())
        self.fixture.alter("profile.json", lambda value: value.update(hosts=["example.invalid"]))
        manifest = self.root / "manifest.json"
        value = json.loads(manifest.read_text())
        value["files"]["codex_service/contract.py"] = digest(source)
        manifest.write_text(json.dumps(value))
        with self.assertRaisesRegex(Refused, "profile_binding"):
            Package(self.root)

    def test_os_managed_dependencies_are_held_to_custody_not_bytes(self):
        # An unattended ca-certificates/python/bwrap update must not refuse the
        # release: the packaging-time hash is evidence, custody is enforced.
        from codex_service_fixture import packager
        manifest = self.root / "manifest.json"
        value = json.loads(manifest.read_text())
        for name in value["dependencies"]:
            value["dependencies"][name] = "0" * 64
        manifest.write_bytes(packager.encoded(value))
        package = Package(self.root, digest(manifest))
        self.assertEqual(set(package.manifest["dependencies"]), set(value["dependencies"]))
        value["dependencies"][next(iter(value["dependencies"]))] = "not-a-hash"
        manifest.write_bytes(packager.encoded(value))
        with self.assertRaisesRegex(Refused, "dependency_hash"):
            Package(self.root, digest(manifest))

    def test_manager_seal_lets_children_skip_rehash_but_never_hides_changes(self):
        import importlib.util
        spec = importlib.util.spec_from_file_location("sealed_entry", self.root / "codex_service/entry.py")
        entry = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(entry)
        time.sleep(1.1)  # Only settled ctimes are sealed.
        manifest_digest, records = entry.verified(self.root, self.receipt["manifest_sha256"])
        self.assertEqual(manifest_digest, self.receipt["manifest_sha256"])
        self.assertTrue(records)
        self.assertNotIn(str(Path("/etc/ssl/certs/ca-certificates.crt").resolve()),
                         {key[0] for key in records})  # OS files: custody only.
        self.assertTrue(entry.write_seal(self.fixture.endpoint, GID, self.root, manifest_digest, records))
        seal = self.fixture.endpoint / entry.SEAL
        self.assertEqual((seal.stat().st_uid, seal.stat().st_gid, seal.stat().st_mode & 0o777), (0, GID, 0o640))
        hashed = []
        original = entry.digest
        def counting(path):
            hashed.append(str(path))
            return original(path)
        with patch.object(entry, "digest", counting):
            entry.verified(self.root, None, sealed=True)
        self.assertEqual(hashed, [str(self.root / "manifest.json")])
        # A rewritten file has a new identity: it is hashed and refused.
        source = self.root / "codex_service/contract.py"
        source.write_bytes(source.read_bytes() + b"\n# synthetic drift\n")
        with patch.object(entry, "digest", counting), self.assertRaisesRegex(ValueError, "package digest"):
            entry.verified(self.root, None, sealed=True)
        self.assertIn(str(source), hashed)
        # A seal for another release root is ignored.
        value = json.loads(seal.read_text())
        value["root"] = "/elsewhere"
        seal.write_text(json.dumps(value))
        self.assertEqual(entry.read_seal(self.root, manifest_digest), {})

    def test_host_natives_carry_exactly_their_pinned_code_mode_host(self):
        from codex_service_fixture import packager
        access = {"providers": True, "environment": {"HOME": "/synthetic", "PATH": "/usr/bin:/bin"}}
        self.fixture.alter("beta.json", lambda value: value.update(host_full_access=access))
        with self.assertRaisesRegex(Refused, "code_mode_host_inventory"):
            Package(self.root, self.fixture.receipt["manifest_sha256"])
        host = self.root / "codex-code-mode-host"
        packager.write(host, b"synthetic code-mode host", GID, 0o550)
        manifest = self.root / "manifest.json"
        value = json.loads(manifest.read_text())
        value["files"]["codex-code-mode-host"] = digest(host)
        manifest.write_bytes(packager.encoded(value))
        self.fixture.receipt["manifest_sha256"] = digest(manifest)
        package = Package(self.root, self.fixture.receipt["manifest_sha256"])
        self.assertIn("codex-code-mode-host", package.manifest["files"])
        # A sandboxed provider never carries one.
        self.fixture.alter("beta.json", lambda value: value.pop("host_full_access"))
        with self.assertRaisesRegex(Refused, "code_mode_host_inventory"):
            Package(self.root, self.fixture.receipt["manifest_sha256"])

    def test_actual_dropped_uid_peer_and_ordered_shutdown(self):
        manager = Manager(self.root, self.receipt["manifest_sha256"])
        try:
            manager.start()
            identity = dict(manager.identity)
            self.assertEqual(identity["uid"], UID)
            report = self.fixture.home / "data/synthetic-peer.json"
            deadline = time.monotonic() + 4
            while not report.exists() and time.monotonic() < deadline:
                manager.once()
            self.assertTrue(report.exists())
            self.assertTrue(json.loads(report.read_text())["ok"])
            self.assertEqual(Path(f"/proc/{identity['pid']}/exe").resolve(), self.root / "server")
            self.assertEqual(manager.ledger.status()["state"], "idle")
        finally:
            self.assertTrue(manager.close())
        self.assertFalse(exists(identity))
        self.assertFalse((self.fixture.endpoint / "control.sock").exists())

    def test_manager_forwards_only_configured_whatsapp_paths_to_core(self):
        route, egress = self.whatsapp_configs()
        paths = {WHATSAPP_ROUTE_ENV: str(route), WHATSAPP_EGRESS_CONFIG_ENV: str(egress)}
        unrelated = "ORKESTR_V2_WHATSAPP_UNRELATED"
        report = self.fixture.home / "data/synthetic-peer.json"
        for configured in ({}, {WHATSAPP_ROUTE_ENV: str(route)}, {WHATSAPP_EGRESS_CONFIG_ENV: str(egress)}, paths):
            with self.subTest(configured=list(configured)):
                report.unlink(missing_ok=True)
                manager = Manager(self.root, self.receipt["manifest_sha256"])
                try:
                    with patch.dict(os.environ, {**configured, unrelated: "synthetic"}, clear=True):
                        manager.start()
                    deadline = time.monotonic() + 4
                    while not report.exists() and time.monotonic() < deadline:
                        manager.once()
                    self.assertTrue(report.exists())
                    proc = Path("/proc") / str(manager.child.pid)
                    self.assertEqual((proc / "exe").resolve(), self.root / "server")
                    expected = {key.encode(): value.encode() for key, value in configured.items()}
                    keys = {key.encode() for key in (*paths, unrelated)}
                    observed = {}
                    for entry in (proc / "environ").read_bytes().split(b"\0"):
                        key, _, value = entry.partition(b"=")
                        if key in keys:
                            observed[key] = value
                    self.assertEqual(observed, expected)
                finally:
                    self.assertTrue(manager.close())

    def whatsapp_configs(self):
        directory = self.fixture.root / "whatsapp"
        directory.mkdir(mode=0o755)
        route, egress = directory / "route.json", directory / "egress.json"
        for path, uid, mode in ((route, 0, 0o644), (egress, UID, 0o600)):
            path.write_text("{}")
            os.chown(path, uid, GID)
            path.chmod(mode)
        return route, egress

    def test_whatsapp_paths_refuse_symlinks_nonregular_files_and_bad_custody(self):
        route, egress = self.whatsapp_configs()
        directory = route.parent
        ancestor_link = directory.with_name("whatsapp-alias")
        ancestor_link.symlink_to(directory, target_is_directory=True)
        writable = directory / "writable"
        writable.mkdir()
        writable.chmod(0o777)
        manager = Manager(self.root, self.receipt["manifest_sha256"])
        self.addCleanup(manager.close)
        for name, valid, owner, mode, size_limit in (
            (WHATSAPP_ROUTE_ENV, route, 0, 0o644, 4 * 1024 * 1024),
            (WHATSAPP_EGRESS_CONFIG_ENV, egress, UID, 0o600, 4096),
        ):
            link = valid.with_suffix(".link")
            link.symlink_to(valid)
            fifo = valid.with_suffix(".fifo")
            os.mkfifo(fifo)
            writable_child = writable / valid.name
            wrong_owner = valid.with_suffix(".owner")
            wrong_mode = valid.with_suffix(".mode")
            oversized = valid.with_suffix(".large")
            hardlink = valid.with_suffix(".hardlink")
            linked = valid.with_suffix(".linked")
            for path in (writable_child, wrong_owner, wrong_mode, oversized, linked):
                path.touch()
            for path in (fifo, writable_child, wrong_mode, oversized, linked):
                os.chown(path, owner, GID)
                path.chmod(mode)
            os.chown(wrong_owner, UID if owner == 0 else 0, GID)
            wrong_owner.chmod(mode)
            wrong_mode.chmod(0o666 if owner == 0 else 0o640)
            with oversized.open("r+b") as stream:
                stream.truncate(size_limit + 1)
            hardlink.hardlink_to(linked)
            for path in (link, ancestor_link / valid.name, directory, fifo, directory / "missing",
                         writable_child, wrong_owner, wrong_mode, oversized, hardlink,
                         f"{directory}/./{valid.name}"):
                with patch.dict(os.environ, {name: str(path)}, clear=True):
                    for forward in (manager.start, manager.package.environment):
                        with self.subTest(name=name, path=path, forward=forward.__name__), \
                             patch("codex_service.manager.subprocess.Popen",
                                   side_effect=AssertionError("invalid config reached launch")) as launch:
                            with self.assertRaisesRegex(Refused, "whatsapp_config_custody"):
                                forward()
                            launch.assert_not_called()

    def test_singleton_and_replaced_socket_refuse_without_unlink(self):
        manager = Manager(self.root, self.receipt["manifest_sha256"])
        try:
            with self.assertRaises(BlockingIOError):
                StateLock(self.fixture.ledger_directory)
            original = manager.control.identity
            manager.control.path.unlink()
            other = socket.socket(socket.AF_UNIX)
            other.bind(str(manager.control.path))
            self.addCleanup(other.close)
            with self.assertRaisesRegex(Refused, "socket_replaced"):
                manager.control.close()
            self.assertNotEqual(original, (manager.control.path.stat().st_dev, manager.control.path.stat().st_ino))
            self.assertTrue(manager.control.path.exists())
        finally:
            self.assertFalse(manager.close())

    def test_manager_abrupt_death_triggers_server_parent_death(self):
        import ctypes
        libc = ctypes.CDLL(None, use_errno=True)
        old = ctypes.c_int()
        self.assertEqual(libc.prctl(37, ctypes.byref(old), 0, 0, 0), 0)
        self.assertEqual(libc.prctl(36, 1, 0, 0, 0), 0)
        child = subprocess.Popen([str(self.root / "manager.py"), self.receipt["manifest_sha256"]],
            env={"PATH": "/usr/bin:/bin"}, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        identity = None
        try:
            deadline = time.monotonic() + 4
            report = self.fixture.home / "data/synthetic-peer.json"
            while not report.exists() and time.monotonic() < deadline:
                self.assertIsNone(child.poll())
                time.sleep(.01)
            self.assertTrue(report.exists())
            for pid in Path(f"/proc/{child.pid}/task/{child.pid}/children").read_text().split():
                selected = process(int(pid))
                if selected and Path(f"/proc/{pid}/exe").resolve() == self.root / "server":
                    identity = selected
            self.assertIsNotNone(identity)
            child.kill();child.wait(3)
            deadline = time.monotonic() + 3
            while exists(identity) and time.monotonic() < deadline:
                try:
                    os.waitpid(identity["pid"], os.WNOHANG)
                except ChildProcessError:
                    pass
                time.sleep(.01)
            self.assertFalse(exists(identity))
            successor = Manager(self.root, self.receipt["manifest_sha256"])
            self.assertTrue(successor.close())
        finally:
            if child.poll() is None:
                child.kill();child.wait(3)
            if identity and exists(identity):
                os.kill(identity["pid"], signal.SIGKILL)
                os.waitpid(identity["pid"], 0)
            libc.prctl(36, old.value, 0, 0, 0)


if __name__ == "__main__":
    unittest.main()
