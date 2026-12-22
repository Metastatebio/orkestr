"""Fixed Root entry point for the W1 broker's Core-issued model-switch calls."""
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import time

CAPABILITY = 'orkestr.whatsapp-model-switch'
TOOL = Path('/usr/local/sbin/orkestr-model-switch')
RECORDS = Path('/var/lib/orkestr-coordinator/model-switch')
PERMISSIONS = {'run': 'host:root:model-switch', 'history': 'fs:read:model-switch-records'}
ENV = {'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8', 'PYTHONDONTWRITEBYTECODE': '1'}
NOT_CONFIGURED = 'model switching is not configured on this host (ORKESTR_V2_ADAPTER_MODEL_SWITCH)'
UUID = r'[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}'


def timeout(arguments, conversation):
    """Recognize only argument lists emitted for the owner by the adapter or Core."""
    if type(arguments) is not dict or set(arguments) != {'args'}:
        raise ValueError('arguments')
    args = arguments['args']
    if (type(args) is not list or not 1 <= len(args) <= 24
            or any(type(arg) is not str or len(arg) > 1000 or not arg.isprintable() for arg in args)):
        raise ValueError('args')
    if args == ['--status', '--json']:
        return 45
    if not re.fullmatch(UUID, conversation):
        raise ValueError('conversation')
    tail = args[2:]
    if args[0:2] == ['--layer', 'deep']:
        options = {
            '--to': r'[A-Za-z0-9._:][A-Za-z0-9._:-]{0,119}',
            '--effort': r'none|minimal|low|medium|high|xhigh|max|ultra|default',
            '--scope': re.escape(conversation) + '|codex|claude',
            '--from': r'[A-Za-z0-9._:][A-Za-z0-9._:-]{0,119}',
            '--provider': r'codex|claude',
        }
    elif args[0] == '--revert' and len(args) >= 2 and re.fullmatch(r'[A-Za-z0-9_-][A-Za-z0-9._-]{0,127}', args[1]):
        options = {}
    else:
        raise ValueError('operation')
    fields, flags = {}, set()
    while tail:
        flag, *rest = tail
        if flag in fields or flag in flags:
            raise ValueError('duplicate flag')
        if flag in ('--dry-run', '--yes'):
            flags.add(flag)
            tail = rest
            continue
        pattern = options.get(flag)
        if flag == '--reason':
            pattern = ('WhatsApp /switch by the owner in conversation ' + re.escape(conversation)
                       + '|model-unavailable:' + UUID)
        if pattern is None or not rest or re.fullmatch(pattern, rest[0]) is None:
            raise ValueError('option')
        fields[flag], *tail = rest
    if options and not {'--to', '--scope'} <= fields.keys():
        raise ValueError('required option')
    reason = fields.get('--reason')
    if '--dry-run' in flags and reason is None:
        return 90
    if '--dry-run' not in flags and reason is not None:
        if reason.startswith('model-unavailable:'):
            if (not {'--from', '--scope'} <= fields.keys() or fields['--scope'] != conversation
                    or '--provider' in fields or flags):
                raise ValueError('recovery scope')
            return 45
        return 180
    raise ValueError('invocation mode')


def trusted(path, sha256):
    try:
        for directory in path.parents:
            info = directory.lstat()
            if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
                return False
        info = path.lstat()
        return (stat.S_ISREG(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o022
                and bool(info.st_mode & 0o100) and info.st_size <= 1024 * 1024
                and hashlib.sha256(path.read_bytes()).hexdigest() == sha256)
    except OSError:
        return False


def run(args, seconds, sha256, *, tool=TOOL, check=trusted):
    if not check(tool, sha256):
        return {'code': 127, 'stdout': '', 'stderr': NOT_CONFIGURED}
    try:
        done = subprocess.run([str(tool), *args], capture_output=True, text=True, timeout=seconds,
                              stdin=subprocess.DEVNULL, close_fds=True, env=ENV)
    except subprocess.TimeoutExpired:
        return {'code': 124, 'stdout': '', 'stderr': 'timed out'}
    except OSError as error:
        return {'code': 126, 'stdout': '', 'stderr': f'could not run the tool ({type(error).__name__})'}
    return {'code': done.returncode, 'stdout': done.stdout, 'stderr': done.stderr}


def history(records=RECORDS, *, uid=0):
    """Read only regular files in the Root-owned switch history."""
    result = []
    try:
        directory = os.open(records, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError:
        return {'records': []}
    try:
        info = os.fstat(directory)
        if info.st_uid != uid or info.st_mode & 0o022:
            return {'records': []}
        for name in sorted(os.listdir(directory)):
            if not name.endswith('.json'):
                continue
            try:
                fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
                with os.fdopen(fd, 'rb') as stream:
                    info = os.fstat(stream.fileno())
                    if not stat.S_ISREG(info.st_mode) or info.st_uid != uid or info.st_mode & 0o022:
                        continue
                    data = stream.read((4 << 20) + 1)
                if len(data) > 4 << 20:
                    continue
                value = json.loads(data)
            except (OSError, ValueError):
                continue
            if isinstance(value, dict):
                value.setdefault('record', Path(name).stem)
                result.append(value)
    finally:
        os.close(directory)
    return {'records': sorted(result, key=lambda row: (str(row.get('at') or ''), str(row.get('record'))),
                              reverse=True)}


def main():
    if os.geteuid() != 0:
        return 1
    try:
        arguments = json.loads(sys.stdin.buffer.read(8193))
        operation, conversation, deadline, sha256 = sys.argv[1:]
        remaining = int(deadline) / 1000 - time.time()
        if remaining <= 0 or not re.fullmatch(r'[0-9a-f]{64}', sha256):
            return 1
        if operation == 'history' and arguments == {}:
            result = history()
        elif operation == 'run':
            seconds = timeout(arguments, conversation)
            result = run(arguments['args'], min(seconds, remaining), sha256)
        else:
            return 1
        print(json.dumps(result, allow_nan=False))
        return 0
    except (OSError, ValueError, UnicodeError):
        return 1


if __name__ == '__main__':
    sys.exit(main())
