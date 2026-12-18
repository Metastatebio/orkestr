"""Read-only stall recorder for the Orkestr provider manager (run as root; no py-spy, no installs).
Samples the manager, host load and pressure, and write+fsync latency; on a managed RPC stall it
writes the last 40 s of samples to OUT/<utc>.json. Writes nothing else in release or state dirs.
"""

# No py-spy, no installs. Every 200 ms it samples the manager process (each
# thread's state, wchan and current syscall, cumulative CPU time, schedstat
# run/runqueue-wait), host load and CPU/IO pressure, and once a second the
# latency of a 4 KiB write+fsync on the filesystem that holds the manager and
# Core state. When the pilot journal reports a managed RPC Deadline or
# Unavailable (a manager stall), it writes the last 40 s of samples, including
# the kernel stack of any thread in D state, to OUT/<utc>.json.
#
# It writes nothing into release or state directories except the one probe file.
# Run it as root (it reads /proc of a root process and the unit journal).

import collections
import json
import os
import select
import subprocess
import time

OUT = os.environ.get('ORKESTR_STALL_OUT', '/var/log/orkestr-manager-stall')
PROBE = os.environ.get('ORKESTR_STALL_PROBE', '/srv/orkestr-recovery/.manager-stall-fsync-probe')
UNIT = os.environ.get('ORKESTR_STALL_UNIT', 'orkestr-v2-pilot')
PATTERN = 'owned_managed_rpc .*outcome=(Deadline|Unavailable)'
SAMPLE_S = 0.2
RING = 200  # 40 s of samples
DUMP_AFTER_S = 6  # keep recording a few seconds past the trigger


def read(path, limit=4096):
    try:
        with open(path, 'rb') as stream:
            return stream.read(limit).decode('ascii', 'replace').strip()
    except OSError:
        return None


def manager_pid(unit=UNIT):
    out = subprocess.run(['systemctl', 'show', '-p', 'MainPID', '--value', unit],
                         capture_output=True, text=True).stdout.strip()
    return int(out) if out.isdigit() and out != '0' else None


def sample(pid, fsync_ms, proc='/proc'):
    s = {'t': round(time.time(), 3), 'fsync_ms': fsync_ms,
         'psi_cpu': read(proc + '/pressure/cpu', 200), 'psi_io': read(proc + '/pressure/io', 200),
         'loadavg': read(proc + '/loadavg', 100)}
    stat = read('%s/%d/stat' % (proc, pid)) if pid else None
    if stat:
        fields = stat.rsplit(')', 1)[1].split()
        s['state'], s['utime'], s['stime'] = fields[0], int(fields[11]), int(fields[12])
        sched = (read('%s/%d/schedstat' % (proc, pid)) or '').split()
        if len(sched) == 3:  # ns on CPU, ns waiting on a runqueue, timeslices
            s['run_ns'], s['wait_ns'], s['slices'] = map(int, sched)
    tasks = []
    try:
        tids = os.listdir('%s/%d/task' % (proc, pid)) if pid else []
    except OSError:
        tids = []
    for tid in tids:
        base = '%s/%d/task/%s/' % (proc, pid, tid)
        st = read(base + 'stat')
        state = st.rsplit(')', 1)[1].split()[0] if st else '?'
        task = {'tid': tid, 'state': state, 'wchan': read(base + 'wchan'),
                'syscall': (read(base + 'syscall') or '').split(' ')[0]}
        if state == 'D':
            task['stack'] = read(base + 'stack', 2048)
        tasks.append(task)
    s['tasks'] = tasks
    return s


def probe(path=PROBE):
    started = time.monotonic()
    try:
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            os.write(fd, b'\0' * 4096)
            os.fsync(fd)
        finally:
            os.close(fd)
    except OSError:
        return None
    return round((time.monotonic() - started) * 1000, 1)


def dump(out, at, trigger, pid, samples):
    name = time.strftime('%Y%m%dT%H%M%SZ', time.gmtime(at))
    path = os.path.join(out, name + '.json')
    with open(path, 'w') as stream:
        json.dump({'trigger': trigger, 'manager_pid': pid, 'samples': list(samples)}, stream)
    return path


def main():
    os.makedirs(OUT, mode=0o750, exist_ok=True)
    ring = collections.deque(maxlen=RING)
    journal = subprocess.Popen(['journalctl', '-f', '-n', '0', '-o', 'cat', '-u', UNIT, '--grep', PATTERN],
                               stdout=subprocess.PIPE, text=True, bufsize=1)
    pid, pid_checked, last_probe, fsync_ms = None, 0.0, 0.0, None
    dump_at, trigger = None, None
    while True:
        now = time.time()
        if now - pid_checked > 30:
            pid, pid_checked = manager_pid(), now
        if now - last_probe >= 1:
            fsync_ms, last_probe = probe(), now
        ring.append(sample(pid, fsync_ms))
        ready, _, _ = select.select([journal.stdout], [], [], SAMPLE_S)
        if ready:
            line = journal.stdout.readline()
            if line and dump_at is None:
                dump_at, trigger = time.time() + DUMP_AFTER_S, line.strip()[:200]
        if dump_at is not None and time.time() >= dump_at:
            dump(OUT, dump_at - DUMP_AFTER_S, trigger, pid, ring)
            dump_at = None


if __name__ == '__main__':
    main()
