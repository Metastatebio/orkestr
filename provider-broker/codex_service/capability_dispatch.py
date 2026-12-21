"""Root-only dispatch custody and systemd deadline fencing."""
import datetime
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import stat
import struct
import subprocess
import syslog
import time
from urllib.parse import urlencode

from .contract import Refused, canonical, identifier, require, unique

START = '/internal/v1/capability-dispatch/start'
SETTLE = '/internal/v1/capability-dispatch/settle'
BROKER_HEADER = 'x-orkestr-capability-broker'
SETTLE_TOKEN_HEADER = 'x-orkestr-capability-settle-token'
RECOVERY_BATCH = 16
RUNNER_SOCKET = '/run/orkestr/core-read.sock'
BOOT_ID = Path('/proc/sys/kernel/random/boot_id')
MAX_SECRET = 16 * 1024
STOP_MARGIN_MS = 350


class SettlementConflict(Refused):
    """Core returned HTTP 409 for this settlement."""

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


def valid_operator_alerts(alerts):
    if type(alerts) is not list or len(alerts) > 8:
        return False
    required = {'event_id', 'severity', 'title'}
    optional = {'summary', 'body', 'link'}
    for alert in alerts:
        if type(alert) is not dict or not all(type(value) is str for value in alert.values()):
            return False
        if alert.keys() == {'event_id', 'text'}:
            continue
        if not (required <= alert.keys() <= required | optional
                and alert['severity'] in ('info', 'warn', 'crit', 'ok')):
            return False
    try:
        return len(canonical(alerts)) <= 6000
    except Refused:
        return False


def millis():
    return time.time_ns() // 1_000_000


def settlement_digest(token):
    return hashlib.sha256(f'orkestr-capability-dispatch-settle-v1:{token}'.encode('ascii')).hexdigest()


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
    """Root-private unfinished dispatches, including intents with a lost reply."""

    def __init__(self, path, core, runner):
        self.path, self.core, self.runner = Path(path), core, runner
        self.path.mkdir(mode=0o700, exist_ok=True)
        protected_directories(self.path, 0)
        self.scan = None

    def open(self, invocation, create=True):
        identifier(invocation)
        path = self.path / invocation
        if create:
            path.mkdir(mode=0o700, exist_ok=True)
        try:
            fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC | os.O_NOFOLLOW)
        except FileNotFoundError:
            raise Refused('capability_gateway_busy') from None
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            # A previous owner may have pruned the path before releasing its
            # lock. Validate the inode before touching a replacement entry.
            require(os.path.samestat(os.fstat(fd), path.lstat()), 'capability_gateway_busy')
            protected_directories(path, 0)
        except OSError as error:
            os.close(fd)
            if error.errno in (errno.EAGAIN, errno.EACCES, errno.ENOENT):
                raise Refused('capability_gateway_busy') from None
            raise
        except BaseException:
            os.close(fd)
            raise
        return Entry(self, path, fd)

    def close(self):
        if self.scan is not None:
            self.scan.close()
            self.scan = None

    def reconcile(self, stopping=None):
        # Continue from the previous directory position, even if early entries
        # keep failing. scandir avoids materializing the full directory.
        try:
            if self.scan is None:
                self.scan = os.scandir(self.path)
            for _ in range(RECOVERY_BATCH):
                if stopping is not None and stopping.is_set():
                    return
                path = next(self.scan, None)
                if path is None:
                    self.scan = None
                    break
                try:
                    with self.open(path.name, create=False) as entry:
                        record = entry.read()
                        if record is None:
                            continue
                        if record['phase'] == 'retired':
                            entry.prune()
                        else:
                            entry.recover(record)
                except (OSError, Refused, subprocess.SubprocessError, ValueError, KeyError, TypeError):
                    continue
        except OSError:
            self.close()


class Entry:
    def __init__(self, journal, path, fd):
        self.journal, self.path, self.fd = journal, path, fd
        self.pruned = False

    def __enter__(self):
        return self

    def __exit__(self, *_exception):
        try:
            if not self.pruned:
                self.path.rmdir()
        except OSError:
            pass
        finally:
            os.close(self.fd)

    def read(self):
        try:
            return json.loads(private_bytes(self.path / 'record.json', 16384), object_pairs_hook=unique)
        except FileNotFoundError:
            return None

    def save(self, record):
        write_private(self.path / 'record.json', canonical(record))

    def begin(self, call, snapshot, recovery_token, uid):
        record = {'phase': 'waiting', 'call': call, 'snapshot': str(snapshot.directory),
                  'firewall_uid': uid, 'settle_token': recovery_token}
        self.save(record)
        directory_sync(self.journal.path)
        return record

    def finish(self, record, result, operator_alerts=()):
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
            if result == 'succeeded' and operator_alerts:
                record['operator_alerts'] = operator_alerts
            self.save(record)
        token = record.get('settle_token')
        require(token is not None, 'capability_settlement_unknown')
        try:
            args = {'operator_alerts': record['operator_alerts']} if 'operator_alerts' in record else {}
            settled = self.journal.core.settle_dispatch(call, record['result'], record['stop'], token, **args)
        except SettlementConflict:
            if not record.get('conflict_alerted'):
                invocation = identifier(call['invocation'])
                syslog.syslog(syslog.LOG_ERR, 'ALERT orkestr-v2-manager capability_dispatch_settlement_conflict '
                              f'invocation={invocation} status=409')
                record['conflict_alerted'] = True
                self.save(record)
            raise
        self.retire(record)
        effects = settled if isinstance(settled, dict) else {}
        outcome = 'failed' if effects.get('alert_status') == 'refused' else record['result']
        return outcome, bool(settled), effects

    def retire(self, record):
        runner = self.journal.runner
        unit = runner.unit_name(record['call']['invocation'])
        require(runner.confirm_stopped(unit), 'capability_runner_unknown')
        # Persist confirmation before cleanup so an interrupted cleanup never
        # sends a different outcome or needs the settlement authority again.
        record.pop('settle_token', None)
        record.pop('operator_alerts', None)
        record['phase'] = 'settled'
        self.save(record)
        runner.disarm(unit)
        if record['firewall_uid'] is not None:
            runner.clear_firewall(record['firewall_uid'], record['call']['invocation'])
        snapshot = Path(record['snapshot'])
        if snapshot.exists():
            shutil.rmtree(snapshot)
        self.prune()

    def prune(self):
        shutil.rmtree(self.path)
        self.pruned = True
        directory_sync(self.journal.path)

    def recover(self, record):
        if record['phase'] == 'settled':
            self.retire(record)
        else:
            deadline = record['call']['deadline_at_ms']
            result = record.get('result', 'timed_out' if millis() >= deadline else 'cancelled')
            self.finish(record, result)
