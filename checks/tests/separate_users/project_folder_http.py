"""A chat with a project folder over real HTTP: new session, restart, way back.

The chat starts in the package's ordinary workspace. Its project folder is
another one: it belongs to another user, the executor has its own ACL entry on
it, the agent's own Git settings name it, and Core's database still has the
project row. The synthetic native reads and commits there with real Git.

`--previous TREE SERVER` runs the same chat alternately on an earlier release
(its own source tree and Core) and on this one, over one database. Each phase is
its own process, as in a release cut: windows drained, old Core gone, new Core
started. An earlier release still gets its worker places and the project folder
in `workspace_exec`; this one gets neither. Disposable root-owned fixtures only; no account, provider or live data.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
from types import SimpleNamespace
import urllib.request

TREE = Path(os.environ.get('ORKESTR_PROJECT_TREE') or Path(__file__).resolve().parents[3])
sys.path.insert(0, str(TREE / 'checks/tests/separate_users'))
import identity_split_host_http as host
from identity_split_service_http import GID, UID, Rehearsal, wait
from codex_bounded.trust import digest
from codex_service import package as packaged

PROJECT_UID = UID - 7
PROJECT = '44444444-4444-4444-8444-444444444444'
# An earlier release: its package has worker places and names the project folder.
EARLIER = 'launcher-worker-0.py' in packaged.ROLE_FILES
CODE = ('broker', 'isolation', 'codex_bounded', 'codex_service')
PATHS = ('root', 'package', 'workspace', 'account', 'auth', 'home', 'endpoint', 'ledger_directory')
STATE = ('port', 'manifest', 'origin', 'bootstrap', 'browser_headers', 'conversation', 'owner', 'token', 'provider')


def git(folder, *arguments):
    return subprocess.run(['/usr/bin/git', '-c', 'safe.directory=' + str(folder), '-C', str(folder), *arguments],
        check=True, capture_output=True, text=True, env={'PATH': '/usr/bin:/bin', 'HOME': '/',
            'GIT_CONFIG_NOSYSTEM': '1', 'GIT_CONFIG_GLOBAL': '/dev/null'}).stdout.strip()


class ProjectRehearsal(host.HostRehearsal):
    """The fixture is built once; every later phase takes over the same state."""

    def __init__(self, binary, provider='codex'):
        super().__init__(binary, provider)
        if provider == 'claude': self.configure_claude_project()
        self.configure_roles()
        path = self.package.root / 'beta.json'; beta = json.loads(path.read_text())
        beta.pop('legacy_companions', None); path.write_text(json.dumps(beta))
        for name, value in (('role', 'deep'), ('mode', 'complete')):
            self.fixture.write_private(self.mapped / name, value.encode())
        self.refresh_manifest()

    def configure_host_native(self):
        self.mapped = self.fixture.workspace  # no folder of its own to start in
        super().configure_host_native()
        self.create_project()
        # In every turn the native reads the folder with Git, changes a file and commits it.
        source = self.fixture.root / 'synthetic-managed-host.c'; text = source.read_text()
        mark = '            char mode[32]; read_fixed("mode", mode, sizeof(mode));'
        assert text.count(mark) == 1
        text = text.replace(mark, '            if (system(' + json.dumps(self.work()) + ')) return 77;\n' + mark)
        source.write_text(text)
        subprocess.run(['/usr/bin/cc', '-std=c11', '-O2', '-Wall', '-Wextra', '-Werror',
            '-DORKESTR_TEST_AUTHORITY_CORE=' + json.dumps(str(self.package.data / 'core.sqlite3')),
            str(source), '-o', str(self.package.root / 'native')], check=True, capture_output=True,
            env={'PATH': '/usr/bin:/bin'})
        os.chown(self.package.root / 'native', 0, GID); (self.package.root / 'native').chmod(0o550)
        self.settings(self.package.conversation)

    def configure_claude_project(self):
        executable = self.fixture.root / 'synthetic-claude'; text = executable.read_text()
        there = 'assert os.getcwd() == ' + repr(str(self.mapped)) + '\n'
        self.mapped = self.fixture.workspace  # no folder of its own to start in
        self.create_project()
        mark = 'record("turn", number=turns'
        assert text.count(there) == text.count(mark) == 1
        text = text.replace(there, '').replace(mark, 'assert os.system(' + repr(self.work()) + ') == 0\n' + mark)
        executable.write_text(text)
        self.settings(self.package.conversation)

    def work(self):
        return ('exec </dev/null >/dev/null 2>&1; cd ' + str(self.project) + ' && test "$(git status --porcelain)" = "" && '
                'git log -1 && echo more >> notes.txt && git add notes.txt && '
                'git -c user.name=Synthetic -c user.email=fixture@example.invalid commit -qm native')

    def create_project(self):
        self.project = folder = self.fixture.directory('projects') / 'conversation'; folder.mkdir()
        subprocess.run(['/usr/bin/git', 'init', '-q', str(folder)], check=True, capture_output=True)
        (folder / 'notes.txt').write_text('first\n')
        git(folder, 'add', 'notes.txt')
        git(folder, '-c', 'user.name=Synthetic', '-c', 'user.email=fixture@example.invalid', 'commit', '-qm', 'first')
        for parent, _folders, files in os.walk(folder):
            os.chown(parent, PROJECT_UID, PROJECT_UID); os.chmod(parent, 0o700)
            for name in files:
                os.chown(Path(parent) / name, PROJECT_UID, PROJECT_UID)
        os.chown(folder.parent, PROJECT_UID, PROJECT_UID)
        for command in (['-Rm', f'u:{UID}:rwX,g::---,o::---', str(folder)],
                        ['-Rdm', f'u::rwx,u:{UID}:rwx,g::---,o::---', str(folder)],
                        ['-m', f'u:{UID}:--x,g::---,o::---', str(folder.parent)]):
            subprocess.run(['/usr/bin/setfacl', *command], check=True, capture_output=True)

    def settings(self, conversation):
        """What a package of this tree's release carries for the folder and the worker places."""
        root = self.fixture.package; path = root / 'beta.json'; beta = json.loads(path.read_text())
        folder = str(self.project); private = root / 'claude-private.json'
        claude = json.loads(private.read_text()) if self.provider == 'claude' else None
        environments = [value['managed_host']['environment'] for value in (beta, claude) if value]
        beta.pop('conversation_workspaces', None); beta.pop('workspace_exec', None)
        for environment in environments:
            for name in [name for name in environment if name.startswith('GIT_CONFIG_')]: del environment[name]
            # Release staging adds the folder here once; it stays on the way back.
            own = Path(environment['HOME']) / '.gitconfig'
            own.write_text('[safe]\n\tdirectory = ' + folder + '\n'); own.chmod(0o600); os.chown(own, UID, GID)
        if 'roles' in beta:
            self.worker_places(root, beta)
            if EARLIER: self.name_folder(beta, conversation, folder, environments)
        path.write_text(json.dumps(beta))
        if claude: private.write_text(json.dumps(claude))

    def worker_places(self, root, beta):
        listed = root / 'manifest.json'; manifest = json.loads(listed.read_text())
        beta['roles'].pop('workers', None); places = []
        for role in ('worker-' + str(number) for number in range(4)):
            launcher, profile = root / ('launcher-' + role + '.py'), root / ('profile-' + role + '.json')
            for file in (launcher, profile):
                file.unlink(missing_ok=True); manifest['files'].pop(file.name, None)
            if not EARLIER: continue
            state = self.fixture.root / (role + '-state'); state.mkdir(mode=0o700, exist_ok=True); os.chown(state, UID, GID)
            launcher.write_text((root / 'launcher-fast.py').read_text().replace('broker-fast', 'broker-' + role))
            profile.write_text(json.dumps({**json.loads((root / 'profile-fast.json').read_text()), 'state_root': str(state)}))
            for file, mode in ((launcher, 0o550), (profile, 0o440)):
                file.chmod(mode); os.chown(file, 0, GID); manifest['files'][file.name] = digest(file)
            places.append({**beta['roles']['fast'], 'launcher': str(launcher), 'launcher_sha256': digest(launcher)})
        if places: beta['roles']['workers'] = places
        listed.write_text(json.dumps(manifest))

    def name_folder(self, beta, conversation, folder, environments):
        # In a real package the manager's private file view adds this from the
        # settings below; the fixture has no such view.
        for environment in environments:
            environment.update(GIT_CONFIG_COUNT='1', GIT_CONFIG_KEY_0='safe.directory', GIT_CONFIG_VALUE_0=folder)
        roots = [self.fixture.root / ('project-' + name) for name in ('protected', 'cgroups', 'image')]
        for root in roots: root.mkdir(exist_ok=True); root.chmod(0o755)
        beta['workspace_exec'] = {'conversation_id': conversation, 'project_id': PROJECT,
            'project_owner_uid': PROJECT_UID, 'workspace': folder, 'allowed_roots': [folder],
            'protected_roots': [str(roots[0])], 'cgroup_root': str(roots[1]), 'toolchain_root': str(roots[2]),
            'trusted': {'network': True, 'host_toolchain': True, 'managed_executor': {
                'environment': {'HOME': '/home/example', 'PATH': '/usr/bin:/bin'}}}}

    def initialize_core(self):
        Rehearsal.initialize_core(self)
        self.settings(self.conversation); self.refresh_manifest()
        # What a chat with a project already has: its project and the opt-in to the
        # command, which the release before checks at every start.
        identity = [[str(path), path.stat().st_dev, path.stat().st_ino, path.stat().st_uid]
                    for path in (self.project, self.project / '.git', self.project / '.git')]
        core = self.package.data / 'core.sqlite3'
        with sqlite3.connect(core) as db:
            db.execute('INSERT INTO workspace_projects(id,owner_id,conversation_id,generation,active,identity_json) '
                       'VALUES(?,?,?,1,1,?)', (PROJECT, self.owner, self.conversation,
                                               json.dumps(identity, separators=(',', ':'))))
            db.execute('INSERT INTO workspace_exec_profiles VALUES(?,?,?,1,1)', (PROJECT, self.owner, self.conversation))
        db.close()
        for path in self.package.data.glob('core.sqlite3*'):
            os.chown(path, self.package.authority_uid, GID)

    # One release after the other over the same files.

    def save(self, path):
        value = {name: getattr(self, name) for name in STATE}
        value.update(project=str(self.project), grants=self.grants(), paths={name: str(getattr(self.fixture, name)) for name in PATHS})
        path.write_text(json.dumps(value)); path.chmod(0o600)

    @classmethod
    def take_over(cls, path, binary):
        value = json.loads(Path(path).read_text()); case = cls.__new__(cls)
        for name in STATE: setattr(case, name, value[name])
        case.project = Path(value['project']); case.expected_grants = value['grants']
        case.fixture = SimpleNamespace(**{name: Path(item) for name, item in value['paths'].items()},
                                       close=lambda: None)
        case.uid, case.gid, case.digest = UID, GID, digest
        case.attachment_export = case.fault_orphan = case.fault_injected = False
        case.held_observers = {}; case.process = case.manager = case.pump = None
        case.pump_stop, case.pump_errors = threading.Event(), []
        case.opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        case.binary = Path(binary).resolve(strict=True)
        case.install()
        return case

    def install(self):
        """Put this tree's code and Core into the package; settings and data stay."""
        root = self.fixture.package; listed = {name for name in packaged.FILES if '/' in name}
        names = listed | {'broker/' + name for name in packaged.SERVICE_BROKER}
        for folder in CODE:
            shutil.rmtree(root / folder); (root / folder).mkdir(); (root / folder).chmod(0o750)
            os.chown(root / folder, 0, GID)
        for name in names:
            folder, file = name.split('/')
            source = TREE / 'apps/provider-broker' / ('' if folder == 'broker' else folder) / file
            if folder == 'codex_service': source, = source.parent.rglob(file)  # In topic folders here.
            shutil.copyfile(source, root / name)
            (root / name).chmod(0o550 if file == 'supervisor.py' else 0o440); os.chown(root / name, 0, GID)
        (root / 'server').unlink(); shutil.copyfile(self.binary, root / 'server')
        (root / 'server').chmod(0o550); os.chown(root / 'server', 0, GID)
        path = root / 'manifest.json'; manifest = json.loads(path.read_text())
        manifest['files'] = {name: value for name, value in manifest['files'].items() if '/' not in name}
        manifest['files'].update({name: digest(root / name) for name in listed})
        built = json.loads(subprocess.check_output([str(self.binary), '--version', '--json'], cwd='/'))
        if built.get('source_commit'): manifest['source_commit'] = built['source_commit']
        path.write_text(json.dumps(manifest)); self.settings(self.conversation); self.refresh_manifest()

    def turn(self, number):
        path = '/api/v2/conversations/' + self.conversation
        code, window = self.request(path + '/window')
        assert code in (200, 204), (code, window)
        window = window if code == 200 and window and window.get('window_id') else None
        key = 'synthetic-project-' + str(number)
        code, message = self.request(path + '/messages', 'POST', {'client_message_id': key,
            'text': 'synthetic ordinary HTTP input ' + str(number), 'author': 'owner'})
        assert code == 202, (code, message)
        closed = window and window['state'] == 'closed'
        code, opened = self.request(path + '/window', 'POST', {'request_key': 'window:' + key,
            'input_message_id': message['message_id'], 'input_event_id': message['event_id'],
            'input_request_key': key, 'expected_generation': window['generation'] if window else 0,
            'window_id': window['window_id'] if window and not closed else None,
            'predecessor_window_id': window['window_id'] if closed else None})
        assert code == 201, (code, opened)

        def answered():
            assert not self.pump_errors, self.pump_errors
            rows = self.rows('SELECT role,state,native_session_id FROM production_runs WHERE message_id=?',
                             (message['message_id'],))
            return rows if rows and all(row['state'] == 'succeeded' for row in rows) else None
        rows = wait(answered, 'the chat with a project answered', seconds=40)
        assert [row['role'] for row in rows] == ['deep'], rows
        return rows[0]['native_session_id']

    def end_windows(self):
        drain = self.package.data / 'deploy-drain.request'
        drain.touch(mode=0o600); os.chown(drain, self.package.authority_uid, GID)
        path = '/api/v2/conversations/' + self.conversation + '/window'

        def ended():
            assert not self.pump_errors, self.pump_errors
            code, window = self.request(path)
            return code == 200 and window['state'] == 'closed' and all(
                row['state'] == 'exited' for row in self.claims())
        wait(ended, 'window closed and its processes gone', seconds=20)
        drain.unlink()

    def grants(self):
        """The project and its opt-in. No release may change them: a new
        generation or a missing opt-in closes the chat on the release before."""
        return [self.rows('SELECT * FROM workspace_projects'), self.rows('SELECT * FROM workspace_exec_profiles')]

    def project_row(self):
        """The row an earlier release checks before it continues the session."""
        rows = self.rows('SELECT p.project_id,p.generation,p.context_id,p.incarnation_id,r.context_id AS at,'
            'r.incarnation_id AS by_whom FROM session_bindings b LEFT JOIN workspace_session_projects p '
            'ON p.session_id=b.id LEFT JOIN production_readiness r ON r.session_id=b.id '
            "WHERE b.conversation_id=? AND b.role='deep' AND b.native_session_id IS NOT NULL", (self.conversation,))
        assert len(rows) == 1, rows
        row = rows[0]
        assert (row['project_id'], row['generation']) == (PROJECT, 1), row
        assert (row['context_id'], row['incarnation_id']) == (row['at'], row['by_whom']), row


def phase(state, binary, turns, report):
    case = ProjectRehearsal.take_over(state, binary); result = {}
    try:
        before = len(git(case.project, 'rev-list', 'HEAD').split())
        case.start_rehearsal()
        if case.provider == 'claude' and turns[0] == 1:
            code, chosen = case.request('/api/v2/conversations/' + case.conversation + '/settings', 'PUT',
                {'expected_revision': 0, 'provider': 'claude', 'model': 'synthetic-claude-model', 'reasoning_effort': 'low',
                 'honor_no_reply': True, 'review_before_accepting': False})
            assert code == 200 and chosen['provider'] == 'claude', (code, chosen)
        result['sessions'] = [case.turn(number) for number in turns]
        case.end_windows(); case.project_row()
        assert case.grants() == case.expected_grants, case.grants()
        assert [len(rows) for rows in case.expected_grants] == [1, 1]
        result['commits'] = len(git(case.project, 'rev-list', 'HEAD').split()) - before
        assert result['commits'] == len(turns), result
        assert git(case.project, 'status', '--porcelain') == ''
        assert case.project.stat().st_uid == PROJECT_UID
        result['release'] = json.loads((case.fixture.package / 'manifest.json').read_text())['source_commit']
        result['runs'] = len(case.rows('SELECT id FROM production_runs'))
        result['old_command_rows'] = len(case.rows('SELECT id FROM workspace_exec_delegations'))
    except BaseException as error:
        result.update(error=type(error).__name__ + ': ' + str(error), manager=case.pump_errors,
                      claims=[{k: row.get(k) for k in ('state', 'role', 'mode', 'exit_code')} for row in case.claims()])
        if case.process and case.process.stderr:
            os.set_blocking(case.process.stderr.fileno(), False)
            try: result['core'] = os.read(case.process.stderr.fileno(), 16384).decode(errors='replace')
            except BlockingIOError: pass
        raise
    finally:
        try: case.close()
        finally: Path(report).write_text(json.dumps(result))


def run(tree, *arguments):
    subprocess.run(['/usr/bin/python3', '-B', str(Path(__file__).resolve()), *map(str, arguments)], check=True,
        timeout=240, env={'PATH': '/usr/bin:/bin', 'PYTHONDONTWRITEBYTECODE': '1', 'ORKESTR_PROJECT_TREE': str(tree)})


def rehearse(order, folder, provider):
    """Every phase is one release: (name, source tree, Core)."""
    state = folder / 'state.json'; results = []; number = 0
    _name, tree, binary = order[0]
    try:
        run(tree, binary, '--create', state, '--provider', provider)
        for name, tree, binary in order:
            report = folder / 'phase.json'
            try: run(tree, binary, '--state', state, '--turns', number + 1, number + 2, '--report', report)
            finally:
                if report.exists():
                    results.append({'on': name, **json.loads(report.read_text())}); report.unlink()
                    print(json.dumps(results[-1]), flush=True)
            number += 2
    finally:
        if state.exists(): shutil.rmtree(json.loads(state.read_text())['paths']['root'], ignore_errors=True)
    sessions = {session for row in results for session in row['sessions']}
    assert len(sessions) == 1, 'the chat did not keep its session: ' + str(sessions)
    assert results[-1]['runs'] == number, results[-1]
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary')
    parser.add_argument('--previous', nargs=2, metavar=('TREE', 'SERVER'))
    parser.add_argument('--provider', choices=('codex', 'claude'), default='codex')
    parser.add_argument('--create'); parser.add_argument('--state')
    parser.add_argument('--turns', type=int, nargs='*', default=[]); parser.add_argument('--report')
    args = parser.parse_args()
    assert os.geteuid() == 0, 'explicit disposable Root fixture only'
    os.umask(0o077)
    if args.create:
        case = ProjectRehearsal(args.binary, args.provider)
        try: case.initialize_core(); case.save(Path(args.create))
        except BaseException: case.close(); raise
        return
    if args.state:
        return phase(args.state, args.binary, args.turns, args.report)
    here = ('this release', TREE, Path(args.binary).resolve())
    orders = [[here, here]]
    if args.previous:
        before = ('the release before', Path(args.previous[0]).resolve(), Path(args.previous[1]).resolve())
        orders = [[before, here, here, before, before], [here, here, before, here, before]]
    report = {'passed': False, 'provider': args.provider, 'orders': []}
    try:
        for order in orders:
            with tempfile.TemporaryDirectory(prefix='project-folder-', dir='/') as folder:
                report['orders'].append(rehearse(order, Path(folder), args.provider))
        report['passed'] = True
    finally:
        if args.report:
            Path(args.report).write_text(json.dumps(report, indent=2) + '\n'); Path(args.report).chmod(0o600)
    print(json.dumps({'passed': True, 'provider': args.provider, 'orders': [[row['on'] for row in order] for order in report['orders']]}))


if __name__ == '__main__':
    main()
