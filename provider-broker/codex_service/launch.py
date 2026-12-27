"""Narrow root-owned fresh broker launch with authenticated one-use FDs.

No caller path, environment, executable, credential or resume identity is accepted.
The caller must already be the exact authoritative server peer of this manager.
"""
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time

from codex_bounded.trust import process, exists, protected, digest, metadata, read_small
from .contract import generation as window_generation,identifier,require,setup_scope,preferences


DAY_S = 24 * 3600
EXITED_S = 14 * DAY_S
# Claimed, spawned, unknown and quarantined launches help later diagnosis.
OTHER_S = 90 * DAY_S
STATES = ('claimed', 'spawned', 'exited', 'unknown', 'quarantined')
PRUNE_EVERY_S = 3600
# Bounds of one manager tick: directory entries looked at, files examined, time.
# The scan itself continues on the next tick.
SCAN_BATCH = 256
PRUNE_BATCH = 32
STEP_S = 0.05
# What names a claim: one launch per exact setup in this window.
CLAIM_FIELDS = ('window_id', 'generation', 'conversation_id', 'role', 'mode', 'setup', 'workspace_worker', 'server')


def atomic(path,value):
    fd,name=tempfile.mkstemp(prefix='.launch-',dir=path.parent)
    try:
        with os.fdopen(fd,'w') as stream:
            json.dump(value,stream,sort_keys=True)
            stream.flush();os.fsync(stream.fileno())
        os.replace(name,path)
        parent=os.open(path.parent,os.O_DIRECTORY)
        try:os.fsync(parent)
        finally:os.close(parent)
    finally:
        if os.path.exists(name):os.unlink(name)


def claim_name(frozen):
    """Name of the claim for this launch; the request id alone never makes a new one."""
    return hashlib.sha256(json.dumps({k: v for k, v in frozen.items() if k != 'request_id'},
                                     sort_keys=True).encode()).hexdigest()


def gone(pid, start):
    """Whether this exact process no longer exists; raises when /proc cannot tell."""
    require(type(pid) is int and pid > 0 and (start is None or type(start) is int and start > 0),
            'launch_process_shape')
    try:
        fields = read_small('/proc/%d/stat' % pid).decode().rsplit(')', 1)[1].split()
    except (FileNotFoundError, ProcessLookupError):
        return True
    # Without a recorded start time any process with this pid may be the one.
    return start is not None and int(fields[19]) != start


def processes(record):
    """(pid, start) of every process the launcher recorded."""
    found = [(record['proxy_pid'], record['proxy_start'])]
    server = record['server']
    found.append((server['pid'], server['start']))
    # A launch that ran recorded both; only an earlier failure lacks them.
    ran = record['state'] in ('spawned', 'exited')
    require(not ran or None not in (record['proxy_start'], record['broker_start']), 'launch_process_shape')
    if ran or 'broker_pid' in record or 'broker_start' in record:
        found.append((record['broker_pid'], record['broker_start']))
    if ran or 'original_child' in record:
        found.append((record['original_child']['pid'], record['original_child']['start']))
    return found


class Retention:
    """Bounded removal of old launch files, by the manager that owns the journal.

    A launch file blocks a second launch from the same setup or proxy and counts
    towards its window's launch bound. All three need an active window. A file is
    removed only when all of these hold; anything missing, unreadable or
    unexpected keeps it and is counted:

    * its content belongs to its name;
    * the ledger says its window is retired, which is final;
    * another manager process wrote it;
    * none of its recorded processes exists any more;
    * both the file's last change and the window's recorded deadline are older
      than the retention time of its state;
    * it is still the same file with the same content right before its removal.

    One manager tick does one bounded step; the directory scan stays open
    between steps. No failure in here reaches the manager.
    """
    label = 'launch'

    def __init__(self, directory, custody=protected):
        self.directory, self.custody = directory, custody
        self.entries = None
        self.next_scan = 0.0  # Monotonic; the first tick examines earlier managers' files.
        self.removed = self.unverified = 0

    def _read(self, path):
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
        try:
            info = os.fstat(fd)
            require(stat.S_ISREG(info.st_mode) and info.st_size <= 32768, 'launch_file_type')
            return ((info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns, info.st_nlink),
                    os.read(fd, 32769))
        finally:
            os.close(fd)

    def _claim(self, name, record):
        """What the file says, once it is proven to belong to its name: (window, generation,
        retention time or None to keep it, recorded processes). Raises when it does not."""
        require(record['state'] in STATES, 'launch_state')
        frozen = {key: record[key] for key in CLAIM_FIELDS if key in record}
        frozen['server'] = {key: record['server'][key] for key in ('pid', 'start', 'uid')}
        require(name == claim_name(frozen) + '.json', 'launch_file_name')
        require(type(record['manager_pid']) is int and record['manager_pid'] > 0, 'launch_manager')
        keep = EXITED_S if record['state'] == 'exited' else OTHER_S
        return (record['window_id'], record['generation'],
                None if record['manager_pid'] == os.getpid() else keep, processes(record))

    def _remove(self, path, ledger, wall):
        """Remove this file if every condition holds; raises when one cannot be verified."""
        self.custody(path)
        seen = self._read(path)
        window, generation, keep, recorded = self._claim(path.name, metadata(path))
        deadline = ledger.retired_deadline(identifier(window), window_generation(generation))
        ended = all([gone(*identity) for identity in recorded])
        if keep is None or deadline is None or max(seen[0][3], deadline) > wall - keep * 10 ** 9 or not ended:
            return False
        require(self._read(path) == seen, 'launch_file_changed')
        os.unlink(path)
        return True

    def _step(self, ledger, now):
        if self.entries is None:
            if now < self.next_scan:
                return 0
            self.next_scan = now + PRUNE_EVERY_S
            self.removed = self.unverified = 0
            self.entries = os.scandir(self.directory)
        wall = ledger.clock.sample()[1]
        until, examined, removed = time.monotonic() + STEP_S, 0, 0
        try:
            for _ in range(SCAN_BATCH):
                entry = next(self.entries, None)
                if entry is None:
                    self.close()
                    break
                if entry.name.endswith('.json'):
                    try:
                        if entry.stat(follow_symlinks=False).st_mtime_ns <= wall - EXITED_S * 10 ** 9:
                            examined += 1
                            removed += self._remove(self.directory / entry.name, ledger, wall)
                    except Exception:
                        self.unverified += 1
                if examined >= PRUNE_BATCH or time.monotonic() >= until:
                    break
        finally:
            self.removed += removed
            if removed:
                parent = os.open(self.directory, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
                try:
                    os.fsync(parent)
                finally:
                    os.close(parent)
        return removed

    def prune(self, ledger, now=None):
        """One bounded step. Returns the number of files removed; never raises."""
        try:
            removed = self._step(ledger, time.monotonic() if now is None else now)
        except Exception:
            self.unverified += 1
            self.close()
            removed = 0
        if self.entries is None:
            self._report()
        return removed

    def close(self):
        entries, self.entries = self.entries, None
        if entries is not None:
            entries.close()

    def _report(self):
        # Counts only, once per finished pass and only when there is something to say.
        if self.removed or self.unverified:
            with contextlib.suppress(Exception):  # A lost stderr is no reason to stop the manager.
                sys.stderr.write('manager %s retention: removed=%d kept_unverified=%d\n' %
                                 (self.label, self.removed, self.unverified))
                sys.stderr.flush()
            self.removed = self.unverified = 0


class ManagedSpawn:
    """Manager-local consumed launch proof; never reconstructed from JSON."""
    def __init__(self,identity,server,manager,window,generation,role,proxy):
        self.identity=dict(identity);self.server=dict(server);self.manager=manager
        self.window=window;self.generation=generation;self.role=role;self.proxy=dict(proxy);self.consumed=False


class Handle:
    def __init__(self,child,path,lifecycle,proxy,window,generation,broker,native_io=None):
        self.child,self.path,self.lifecycle,self.proxy=child,path,lifecycle,proxy
        self.window,self.generation=window,generation
        self.cancelled=False
        self.broker=dict(broker)
        self.native_io=native_io


class Launcher:
    def __init__(self,package,server):
        require(os.geteuid()==0 and package.identity_split,'split_root_launcher_required')
        self.package=package;self.server=dict(server);self.children={};self.proxies={}
        self.manager=process(os.getpid())
        require(self.manager and self.manager['uid']==0,'launch_manager_identity')
        self.directory=package.ledger_directory/'launches'
        self.directory.mkdir(mode=0o700,exist_ok=True)
        protected(self.directory,True)
        require(self.directory.stat().st_mode&0o777==0o700,'launch_journal_custody')
        self.retention=Retention(self.directory)

    def source_fds(self,descriptors,mode='fresh'):
        count=5 if mode=='resume' else 4
        require(len(descriptors)==count and len(set(descriptors))==count,'launch_descriptor_count')
        require(len({(os.fstat(fd).st_dev,os.fstat(fd).st_ino) for fd in descriptors})==count,'launch_descriptor_alias')
        for fd,mode in zip(descriptors[:2],(os.O_RDONLY,os.O_WRONLY)):
            require(stat.S_ISFIFO(os.fstat(fd).st_mode) and
                    fcntl.fcntl(fd,fcntl.F_GETFL)&os.O_ACCMODE==mode,'launch_stdio_type')
        for fd in descriptors[2:]:
            with socket.socket(fileno=os.dup(fd)) as provider:
                require(provider.family==socket.AF_UNIX and provider.type==socket.SOCK_STREAM,'launch_provider_type')
                pid,uid,_=struct.unpack('3i',provider.getsockopt(socket.SOL_SOCKET,socket.SO_PEERCRED,12))
                require(pid==self.server['pid'] and uid==self.server['uid'] and exists(self.server),
                        'launch_provider_source')

    def launch(self,request,descriptors,register,deadline):
        setup_scope(request['setup'],request['role'],request['owner_id'],request['conversation_id'])
        preferences(request['preferences'],request['role'])
        from .voice_chat import launch as voice_launch
        voice_launch(self.package,request)
        workspace_worker = request.get('workspace_worker', False)
        require(type(workspace_worker) is bool and (not workspace_worker or
                request['role'].startswith('worker-') and request['mode']=='fresh'), 'workspace_worker_launch')
        if workspace_worker:
            from .workspace_setup import selected_profile
            selected_profile(self.package,request['conversation_id'])
        require(exists(self.server) and self.server['uid']==self.package.authority_uid,'launch_server_changed')
        require((request['role'] in self.package.role_profiles or request['role']=='claude' and self.package.claude is not None) and request['mode'] in ('fresh','resume')
                and (request['mode']=='resume')==('native_session_id' in request['setup']),
                'split_launch_mode_unsupported')
        self.source_fds(descriptors,request['mode'])
        proxy=process(request['proxy_pid'])
        require(proxy and proxy['start']==request['proxy_start'] and proxy['ppid']==self.server['pid']
                and proxy['uid']==self.package.authority_uid,'launch_proxy_incarnation')
        expected=[str(Path('/usr/bin/python3').resolve()).encode(),b'-I',b'-S',b'-B',
                  bytes(self.package.root/'codex_service/entry.py'),
                  ('broker' if request['role']=='deep' else 'broker-'+request['role']).encode(),
                  b'open-owned-workspace-worker-session' if workspace_worker else
                  b'resume-owned-session' if request['mode']=='resume' else b'open-owned-session',
                  b'--protocol',b'orkestr-v2-provider-broker-v1']
        proc=Path('/proc',str(proxy['pid']))
        # The source retains its original Child immediately after spawn. Its
        # immutable entry still needs time to validate the package and stop;
        # no launch is claimed and no broker starts before that exact stop.
        while True:
            require(exists(proxy) and time.monotonic()<deadline,'launch_proxy_source')
            status=(proc/'status').read_text()
            stopped=any(l.startswith('State:') and 'T' in l for l in status.splitlines())
            if stopped:
                require((proc/'cmdline').read_bytes().split(b'\0')[:-1]==expected and
                        any(l.startswith('NoNewPrivs:') and l.split()[1]=='1' for l in status.splitlines()),
                        'launch_proxy_source')
                break
            time.sleep(.002)
        from .ownership import Process
        frozen={key:request[key] for key in ('request_id','window_id','generation','conversation_id','role','mode','setup')}
        if workspace_worker: frozen['workspace_worker']=True
        frozen['server']={key:self.server[key] for key in ('pid','start','uid')}
        # One semantic launch per exact Core-issued setup in this slot/window.
        # The opaque Runtime metadata locator attests the original setup fence;
        # changing only request UUID can never retry a lost/unknown outcome.
        identity=claim_name(frozen)
        path=self.directory/(identity+'.json')
        require(not path.exists(),'launch_outcome_already_claimed')
        records=[json.loads(p.read_text()) for p in self.directory.glob('*.json')]
        require(not any(record.get('proxy_pid')==proxy['pid'] and record.get('proxy_start')==proxy['start']
                        for record in records),'launch_proxy_already_claimed')
        # Bound claims per window even when launch outcomes are unknown.
        count=sum(1 for record in records if record.get('window_id')==request['window_id'])
        require(count<32,'launch_window_bound')
        record={**frozen,'state':'claimed','manager_pid':os.getpid(),
                'preferences':request['preferences'],
                'proxy_pid':proxy['pid'],'proxy_start':proxy['start']}
        atomic(path,record)  # a crash/lost reply never authorizes another spawn
        proxy_proof=Process(proxy)
        self.proxies[(proxy['pid'],proxy['start'])]=proxy_proof
        lifecycle=socket.socket(fileno=os.dup(descriptors[3]));lifecycle.setblocking(False)
        child=None
        receipt=None
        parent,capsule=socket.socketpair()
        inherited=[]
        try:
            from .attachment_exports import initialize_conversation
            initialize_conversation(self.package,request['conversation_id'])
            payload={key:request[key] for key in ('request_id','window_id','generation','role','setup','preferences')}
            if workspace_worker: payload['workspace_worker']=True
            payload.update(server_pid=self.server['pid'],server_start=self.server['start'],
                           server_uid=self.server['uid'],manager_pid=os.getpid(),
                           manager_start=self.manager['start'],owner_id=self.package.owner,
                           conversation_id=request['conversation_id'],
                           manifest_sha256=digest(self.package.root/'manifest.json'))
            if getattr(self.package,'runtime',{}).get('managed_operations') and request['role'] in ('deep','claude') and request['setup']['role']=='deep':
                from .managed_advertisement import valid_url
                require(type(self.package.beta.get('managed_host')) is dict,'managed_mcp_host_required')
                payload['managed_mcp_url']=valid_url(getattr(self.package,'managed_mcp_url',None))
            parent.sendall(json.dumps(payload).encode());parent.shutdown(socket.SHUT_WR)
            # No preexec callback in the multithreaded manager. The immutable,
            # fixed root child remaps FDs and drops privilege before broker exec.
            provider_fd=fcntl.fcntl(descriptors[2],fcntl.F_DUPFD_CLOEXEC,10)
            inherited.append(provider_fd)
            capsule_fd=fcntl.fcntl(capsule.fileno(),fcntl.F_DUPFD_CLOEXEC,10)
            inherited.append(capsule_fd)
            resume_fd=0
            if request['mode']=='resume':
                resume_fd=fcntl.fcntl(descriptors[4],fcntl.F_DUPFD_CLOEXEC,10)
                inherited.append(resume_fd)
            from .native_io import create as create_native_io
            native_io = create_native_io()
            inherited.extend(native_io)
            native_identity = {name: {'device': os.fstat(fd).st_dev, 'inode': os.fstat(fd).st_ino}
                               for name, fd in zip(('input', 'output'), (native_io[0], native_io[2]))}
            record['native_io'] = native_identity
            atomic(path,record)
            interpreter=str(Path('/usr/bin/python3').resolve())
            command=[interpreter,'-I','-S','-B',str(self.package.root/'codex_service/entry.py'),
                     'launch-child',str(provider_fd),str(capsule_fd),str(resume_fd),request['role'],request['mode'],
                     str(os.getpid()),str(self.manager['start']),','.join(map(str,native_io))]
            if workspace_worker: command.append('workspace')
            child=subprocess.Popen(command,stdin=descriptors[0],stdout=descriptors[1],stderr=subprocess.DEVNULL,
                                   cwd='/',env={'PATH':'/usr/bin:/bin','LANG':'C.UTF-8','PYTHONDONTWRITEBYTECODE':'1'},
                                   pass_fds=tuple(inherited),start_new_session=True)
            # Retain the original Popen identity before any validation/cleanup.
            # This is the broker bootstrap child, never a native provider claim.
            observed=process(child.pid)
            record['original_child']={'pid':child.pid,'start':observed['start'] if observed and observed['ppid']==os.getpid() else None,
                                      'wait_status':child.poll()}
            atomic(path,record)
            while True:
                require(time.monotonic()<deadline,'launch_pause_deadline')
                current=process(child.pid)
                require(current and child.poll() is None,'launch_child_lost')
                status=Path('/proc',str(child.pid),'status').read_text()
                stopped=any(l.startswith('State:') and 'T' in l for l in status.splitlines())
                if stopped:
                    require(current['ppid']==os.getpid() and current['uid']==self.package.executor_uid and
                            (Path('/proc',str(child.pid),'cmdline').read_bytes().split(b'\0')[:-1])==expected and
                            Path('/proc',str(child.pid),'exe').resolve()==Path('/usr/bin/python3').resolve() and
                            any(l.startswith('NoNewPrivs:') and l.split()[1]=='1' for l in status.splitlines()),
                            'launch_executor_boundary')
                    break
                time.sleep(.002)
            receipt=ManagedSpawn(current,self.server,self.manager['pid'],request['window_id'],
                                 request['generation'],request['role'],proxy)
            # Register original pidfd/window/role ownership before continuation.
            self.children[identity]=Handle(child,path,lifecycle,proxy_proof,request["window_id"],request["generation"],current,native_identity)
            register(receipt)
            require(receipt.consumed,'launch_registration_missing')
            record.update(state='spawned',broker_pid=current['pid'],broker_start=current['start'])
            atomic(path,record)
            require(exists(proxy),'launch_proxy_changed')
            proxy_proof.send(signal.SIGCONT)
            return {'broker_pid':current['pid'],'broker_start':current['start'],'state':'spawned',
                    'proxy_pid':proxy['pid'],'proxy_start':proxy['start'],'role':request['role'],
                    'window_id':request['window_id'],'generation':request['generation']}
        except BaseException as failure:
            from .entry import failure_metadata,receive_failure
            record['state']='unknown'
            record['failure']=failure_metadata(failure,self.package.root)
            if child is not None:
                original=record.setdefault('original_child',{'pid':child.pid,'start':None})
                original['wait_status']=child.poll()
                report=receive_failure(parent,self.package.root)
                if report is not None:record['child_failure']=report
            try:
                atomic(path,record)
            finally:
                # Before registration the trusted broker is still stopped and
                # cannot have a native child. After continuation, the window's
                # pidfd tree must be observed before any broker is killed.
                if child is not None and not (receipt and receipt.consumed):
                    child.kill();record['cleanup_wait_status']=child.wait(timeout=2)
                    atomic(path,record)
                    self.children.pop(identity,None)
                    lifecycle.close()
            raise
        finally:
            parent.close();capsule.close()
            for fd in inherited:os.close(fd)

    def poll(self,released=lambda _window,_generation,_broker:False):
        cancelled=[]
        for key,handle in list(self.children.items()):
            child,path=handle.child,handle.path
            try:
                command=handle.lifecycle.recv(16)
                if command==b'' or command:
                    if not handle.cancelled:cancelled.append((handle.window,handle.generation))
                    handle.cancelled=True
            except BlockingIOError:pass
            except OSError:
                if not handle.cancelled:cancelled.append((handle.window,handle.generation))
                handle.cancelled=True
            if not handle.cancelled and handle.proxy.exited():
                cancelled.append((handle.window,handle.generation));handle.cancelled=True
            code=child.poll()
            if code is not None:
                record=json.loads(path.read_text())
                if record['state']=='unknown' and 'exit_code' not in record:
                    record['exit_code']=code;atomic(path,record)
            if code is not None and code<0 and not handle.cancelled:
                cancelled.append((handle.window,handle.generation));handle.cancelled=True
                record=json.loads(path.read_text());record.update(state='unknown',exit_code=code);atomic(path,record)
            if code is not None and released(handle.window,handle.generation,handle.broker):
                record=json.loads(path.read_text());record['exit_code']=code
                if handle.cancelled:record['state']='quarantined'
                elif record['state']!='unknown':record['state']='exited'
                atomic(path,record)
                status=125 if handle.cancelled else code if code>=0 else min(255,128-code)
                try:handle.lifecycle.sendall(('exit:%d\n'%status).encode())
                except OSError:pass
                handle.lifecycle.close();del self.children[key]
        for key,proxy in list(self.proxies.items()):
            if proxy.exited():
                current=process(proxy.identity['pid'])
                if current and current['start']==proxy.identity['start'] and current['ppid']==os.getpid():
                    try:os.waitid(os.P_PIDFD,proxy.fd,os.WEXITED|os.WNOHANG)
                    except ChildProcessError:pass
            if proxy.gone():proxy.close();del self.proxies[key]
        return cancelled

    def fault(self):
        """Persist global association loss without inventing a role result."""
        for handle in self.children.values():
            handle.cancelled=True
            record=json.loads(handle.path.read_text());record['state']='unknown'
            code=handle.child.poll()
            if code is not None:record['exit_code']=code
            atomic(handle.path,record)

    def close(self):
        # A caller supplies actual owned-tree release proof via poll first.
        require(not self.children, 'managed_launch_children_not_reaped')
        if not exists(self.server):
            require(not self.proxies,'managed_proxy_not_reaped')
        for proxy in self.proxies.values():proxy.close()
        self.proxies.clear()
