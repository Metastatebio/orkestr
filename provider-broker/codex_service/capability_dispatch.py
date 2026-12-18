"""Root-only dispatch custody and systemd deadline fencing."""
import datetime
import errno
import fcntl
import json
import os
from pathlib import Path
import shutil
import socket
import stat
import struct
import subprocess
import threading
import time
from urllib.parse import urlencode

from .contract import Refused, canonical, identifier, require, unique

START = '/internal/v1/capability-dispatch/start'
SETTLE = '/internal/v1/capability-dispatch/settle'
BROKER_HEADER = 'x-orkestr-capability-broker'
RUNNER_SOCKET = '/run/orkestr/core-read.sock'
BOOT_ID = Path('/proc/sys/kernel/random/boot_id')
MAX_SECRET = 16 * 1024
STOP_MARGIN_MS = 350

# PID 1 starts this separately from both caller and runner. Close the gate
# before cgroup.kill: a start queued after this cannot pass ExecCondition.
GUARD = """import os, subprocess, sys
try:
    os.unlink(sys.argv[1])
except FileNotFoundError:
    pass
try:
    with open(sys.argv[2], 'w') as group:
        group.write('1')
except FileNotFoundError:
    pass
subprocess.run([sys.argv[3], '--no-block', 'stop', sys.argv[4]],
               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=2, check=False)
"""


def millis():
    return time.time_ns() // 1_000_000


def attestation(source):
    fence = source.get('dispatch_fence')
    require(type(fence) is int and 0 < fence < 2**63, 'capability_scope')
    return {'owner': identifier(source.get('owner_id')),
            'conversation': identifier(source.get('conversation_id')),
            'run': identifier(source.get('run_id')), 'fence': fence}


def readiness_query(source):
    return urlencode(attestation(source))


def directory_sync(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write_private(path, raw):
    temporary = path.with_suffix('.next')
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_CLOEXEC | os.O_NOFOLLOW
    # A previous interrupted atomic write can be discarded: it was never
    # committed or made available to systemd.
    temporary.unlink(missing_ok=True)
    fd = os.open(temporary, flags, 0o600)
    with os.fdopen(fd, 'wb') as stream:
        stream.write(raw)
        stream.flush()
        os.fsync(stream.fileno())
    os.replace(temporary, path)
    directory_sync(path.parent)


def private_bytes(path, maximum, uid=0):
    reason = 'capability_credentials_custody'
    protected_directories(path.parent, uid)
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC | os.O_NOFOLLOW)
    with os.fdopen(fd, 'rb') as stream:
        info = os.fstat(stream.fileno())
        require(info.st_uid == uid and stat.S_ISREG(info.st_mode) and info.st_nlink == 1
                and not info.st_mode & 0o077 and 0 < info.st_size <= maximum, reason)
        raw = stream.read(maximum + 1)
    require(0 < len(raw) <= maximum, reason)
    return raw


def protected_directories(path, uid):
    reason = 'capability_credentials_custody'
    for parent in (path, *path.parents):
        info = parent.lstat()
        require(stat.S_ISDIR(info.st_mode) and info.st_uid in (0, uid)
                and not info.st_mode & (0o077 if parent == path else 0o022), reason)


def broker_credential():
    try:
        directory = Path(os.environ['CREDENTIALS_DIRECTORY'])
        require(directory.is_absolute(), 'capability_credentials_custody')
        return private_bytes(directory / 'capability-dispatch-broker', 65).decode('ascii').strip()
    except (KeyError, OSError, UnicodeError):
        raise Refused('capability_credentials_unavailable') from None


def provider_secret(path, request, timeout):
    """Authenticate Root's credential provider before sending invocation metadata."""
    reason = 'capability_credentials_unavailable'
    try:
        protected_directories(path.parent, 0)
        info = path.lstat()
        require(stat.S_ISSOCK(info.st_mode) and info.st_uid == 0
                and stat.S_IMODE(info.st_mode) == 0o600, reason)
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as stream:
            stream.settimeout(timeout)
            stream.connect(str(path))
            _, uid, _ = struct.unpack('3i', stream.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            require(uid == 0, reason)
            raw = canonical(request)
            require(stream.send(raw) == len(raw), reason)
            # One record. Empty means the provider denied this request.
            reply, _, flags, _ = stream.recvmsg(MAX_SECRET + 1)
            require(not flags & socket.MSG_TRUNC and 0 < len(reply) <= MAX_SECRET, reason)
            return reply
    except OSError:
        raise Refused(reason) from None


def guard_name(unit):
    return unit.removesuffix('.service') + '-deadline'


def arm(runner, unit, gate, deadline):
    reason = 'capability_deadline_guard'
    require(runner.cgroup_available(), reason)
    runner.custody(runner.systemd_run)
    instant = deadline - STOP_MARGIN_MS
    remaining = instant - millis()
    require(remaining > 0, reason)
    calendar = datetime.datetime.fromtimestamp(instant / 1000, datetime.timezone.utc)
    when = calendar.strftime('%Y-%m-%d %H:%M:%S.') + f'{instant % 1000:03d} UTC'
    guard = guard_name(unit)
    argv = [runner.systemd_run, '--quiet', '--unit=' + guard,
            '--on-calendar=' + when, '--timer-property=AccuracySec=1ms',
            '--timer-property=OnActiveSec=%dms' % remaining,
            '--timer-property=OnClockChange=yes',
            '--property=Type=oneshot', '--property=TimeoutStartSec=3s',
            '--property=Slice=system.slice', '--property=StandardOutput=null',
            '--property=StandardError=null', '--', '/usr/bin/python3', '-I', '-S', '-B', '-c', GUARD,
            str(gate), str(runner.cgroup_path(unit) / 'cgroup.kill'), runner.systemctl, unit]
    try:
        checked = subprocess.run(argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                 stderr=subprocess.DEVNULL, check=False, env=runner.environment,
                                 timeout=remaining / 1000)
        require(checked.returncode == 0, reason)
        state = runner.systemctl_call(['show', '--property=ActiveState,SubState', guard + '.timer'],
                                      time.monotonic() + max(0.01, (instant - millis()) / 1000))
        require(state.returncode == 0 and b'ActiveState=active' in state.stdout.splitlines()
                and b'SubState=waiting' in state.stdout.splitlines() and millis() < instant, reason)
    except (OSError, subprocess.SubprocessError):
        raise Refused(reason) from None


class Journal:
    """A retained record fences a lost start response, launcher or broker.

    Authentication files are readable only by Root, and are deleted after
    settlement. The record contains review metadata and digests only.
    """

    def __init__(self, path, core, runner):
        self.path, self.core, self.runner = Path(path), core, runner
        self.path.mkdir(mode=0o700, exist_ok=True)
        protected_directories(self.path, 0)
        self.lock = threading.Lock()

    def open(self, invocation):
        identifier(invocation)
        path = self.path / invocation
        path.mkdir(mode=0o700, exist_ok=True)
        protected_directories(path, 0)
        fd = os.open(path / 'lock', os.O_CREAT | os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as error:
            os.close(fd)
            if error.errno in (errno.EAGAIN, errno.EACCES):
                raise Refused('capability_gateway_busy') from None
            raise
        return Entry(self, path, fd)

    def reconcile(self):
        for path in self.path.iterdir():
            try:
                identifier(path.name)
                with self.open(path.name) as entry:
                    record = entry.read()
                    if record is not None and record['phase'] in ('waiting', 'stopped', 'settled'):
                        entry.recover(record)
            except (OSError, Refused, subprocess.SubprocessError):
                continue


class Entry:
    def __init__(self, journal, path, fd):
        self.journal, self.path, self.fd = journal, path, fd

    def __enter__(self):
        return self

    def __exit__(self, *_exception):
        os.close(self.fd)

    def read(self):
        try:
            return json.loads(private_bytes(self.path / 'record.json', 16384), object_pairs_hook=unique)
        except FileNotFoundError:
            return None

    def save(self, record):
        write_private(self.path / 'record.json', canonical(record))

    def credentials(self):
        return tuple(private_bytes(self.path / name, 64).decode('ascii') for name in ('grant', 'broker'))

    def begin(self, call, snapshot, grant, bearer, uid):
        write_private(self.path / 'grant', grant.encode('ascii'))
        write_private(self.path / 'broker', bearer.encode('ascii'))
        record = {'phase': 'waiting', 'call': call, 'snapshot': str(snapshot.directory),
                  'firewall_uid': uid, 'boot_id': identifier(BOOT_ID.read_text().strip())}
        self.save(record)
        return record

    def finish(self, record, result):
        runner = self.journal.runner
        call = record['call']
        unit = runner.unit_name(call['invocation'])
        snapshot = Path(record['snapshot'])
        (snapshot / 'admission').unlink(missing_ok=True)
        require(runner.confirm_stopped(unit), 'capability_runner_unknown')
        if record['phase'] != 'stopped':
            observed = millis()
            if result == 'succeeded' and observed > call['deadline_at_ms']:
                result = 'timed_out'
            record.update(phase='stopped', result=result,
                          stop={'unit': unit, 'boot_id': identifier(BOOT_ID.read_text().strip()),
                                'admission_closed': True, 'cgroup_empty': True, 'observed_at_ms': observed})
            self.save(record)
        self.journal.core.settle_dispatch(call, record['result'], record['stop'], self.credentials())
        self.retire(record)
        return record['result']

    def retire(self, record):
        runner = self.journal.runner
        unit = runner.unit_name(record['call']['invocation'])
        require(runner.confirm_stopped(unit), 'capability_runner_unknown')
        # Sources and sandbox survive until both Core and kernel state are known.
        record['phase'] = 'settled'
        self.save(record)
        runner.disarm(unit)
        if record['firewall_uid'] is not None:
            runner.clear_firewall(record['firewall_uid'], record['call']['invocation'])
        for name in ('grant', 'broker'):
            (self.path / name).unlink(missing_ok=True)
        snapshot = Path(record['snapshot'])
        if snapshot.exists():
            shutil.rmtree(snapshot)
        self.save({'phase': 'retired', 'call': record['call']})

    def recover(self, record):
        if record['phase'] == 'settled':
            self.retire(record)
            return
        deadline = record['call']['deadline_at_ms']
        result = record.get('result', 'timed_out' if millis() >= deadline else 'cancelled')
        try:
            self.finish(record, result)
        except Refused as error:
            if str(error) == 'capability_receipt_missing' and millis() >= deadline:
                # Any in-flight start transaction now either has a durable
                # receipt or will refuse the expired deadline.
                self.retire(record)
            else:
                raise
