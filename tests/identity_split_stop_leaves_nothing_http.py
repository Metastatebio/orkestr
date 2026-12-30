"""Owner HTTP Stop while a detached process of the stopped turn still runs.

Actual Core and Root custody over HTTP in host mode, where a native may start
processes. The synthetic turn leaves a process that left its session and process
group; it writes a file all the time and keeps sending text for the stopped turn.
Runs with Deep alone, as a default package does, and beside a warm Fast companion.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from identity_split_host_fast_http import FastHostRehearsal
from identity_split_service_http import GID, Rehearsal, wait
from codex_bounded.trust import exists, process
from codex_service.ownership import Adopted
from reaping import REAPED_EXIT

LATE = 'synthetic late text'
DESCENDANT = '''
static void detached_descendant(void) {
    pid_t middle = fork();
    if (middle < 0) exit(56);
    if (middle) {
        int result;
        if (waitpid(middle, &result, 0) != middle || result) exit(57);
        return;
    }
    if (setsid() < 0) _exit(1);
    pid_t child = fork();
    if (child) _exit(child < 0);
    alarm(120);
    FILE *f = fopen("descendant-pid", "w");
    if (!f || fprintf(f, "%d", getpid()) < 0 || fclose(f)) _exit(2);
    for (;; usleep(20000)) {
        f = fopen("descendant-ticks", "a");
        if (!f || fputs("tick\\n", f) < 0 || fclose(f)) _exit(3);
        if (access("descendant-may-talk", F_OK)) continue;
        printf("{\\"method\\":\\"item/agentMessage/delta\\",\\"params\\":{\\"threadId\\":\\"%s\\","
               "\\"turnId\\":\\"%s\\",\\"delta\\":\\"''' + LATE + '''\\"}}\\n", native, turn);
        fflush(stdout);
    }
}

static void held_turn('''


class StopRehearsal(FastHostRehearsal):
    # FastHostRehearsal.request waits for finished turns; this Deep turn never finishes.
    request = Rehearsal.request

    def __init__(self, binary, companion):
        super().__init__(binary)
        self.companion = companion
        path = self.package.root / 'beta.json'
        beta = json.loads(path.read_text())
        if not companion:
            beta.pop('legacy_companions')
        path.write_text(json.dumps(beta))
        generated = self.fixture.root / 'synthetic-managed-host.c'
        source = generated.read_text()
        for old, new in (
                ('#include <time.h>', '#include <sys/wait.h>\n#include <time.h>'),
                ('static void held_turn(', DESCENDANT.lstrip('\n')),
                ('    time_t deadline = time(NULL) + 60;', '    time_t deadline = time(NULL) + 60;\n    detached_descendant();'),
                ('record("interrupt", input, 0);',
                 'record("interrupt", input, 0);\n        fclose(fopen("descendant-may-talk", "w"));'),
                ('read_fixed("mode", mode, sizeof(mode));',
                 'read_fixed("mode", mode, sizeof(mode)); if (!strcmp(role, "fast")) strcpy(mode, "complete");')):
            assert source.count(old) == 1, old
            source = source.replace(old, new)
        generated.write_text(source)
        native = self.package.root / 'native'
        native.unlink()
        subprocess.run(['/usr/bin/cc', '-std=c11', '-O2', '-Wall', '-Wextra', '-Werror',
                        '-DORKESTR_TEST_AUTHORITY_CORE=' + json.dumps(str(self.package.data / 'core.sqlite3')),
                        str(generated), '-o', str(native)], check=True, env={'PATH': '/usr/bin:/bin'})
        os.chown(native, 0, GID)
        native.chmod(0o550)
        self.refresh_manifest()

    def events(self, role):
        path = (self.fixture.account if role == 'deep' else self.fast_home) / 'sessions/synthetic-role.jsonl'
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def original(self, role):
        """The exact process that runs this role's turn."""
        event = next((row for row in self.events(role) if row['kind'] == 'turn'), None)
        assert not self.pump_errors, self.pump_errors
        if event is None:
            return None
        identity = process(event['pid'])
        assert identity and identity['start'] == event['process_start'], (role, identity, event)
        return identity

    def recorded(self):
        """Everything that anything left of the turn could still change."""
        core = self.package.data / 'core.sqlite3'
        late = [name for name in ('', '-wal') if Path(str(core) + name).exists()
                and LATE.encode() in Path(str(core) + name).read_bytes()]
        assert not late, 'Core stored text that came after Stop'
        return dict(ticks=(self.mapped / 'descendant-ticks').stat().st_size,
                    events=self.rows('SELECT count(*) AS n FROM events')[0]['n'],
                    outbox=self.rows('SELECT count(*) AS n FROM outbox')[0]['n'],
                    messages=self.rows('SELECT count(*) AS n FROM messages')[0]['n'],
                    runs=self.rows('SELECT id,state FROM production_runs ORDER BY id'))

    def run(self):
        self.initialize_core()
        self.start_rehearsal()
        (self.mapped / 'mode').write_text('hold')
        path = '/api/v2/conversations/' + self.conversation
        key = 'synthetic-stop-leaves-nothing'
        code, receipt = self.request(path + '/messages', 'POST', dict(
            client_message_id=key, text='synthetic ordinary HTTP input 1', author='owner'))
        assert code == 202, (code, receipt)
        code, opened = self.request(path + '/window', 'POST', dict(
            request_key='window:' + key, input_message_id=receipt['message_id'],
            input_event_id=receipt['event_id'], input_request_key=key,
            expected_generation=0, window_id=None, predecessor_window_id=None))
        assert code == 201, (code, opened)
        originals = {'deep': wait(lambda: self.original('deep'), 'held Deep turn', seconds=35)}
        if self.companion:
            wait(lambda: self.rows("SELECT id FROM production_runs WHERE role='fast' AND state='succeeded'"),
                 'answer of the Fast companion', seconds=30)
            originals['fast'] = self.original('fast')
        ticks = self.mapped / 'descendant-ticks'
        wait(lambda: ticks.exists() and ticks.stat().st_size > 50, 'detached process at work', seconds=10)
        originals['descendant'] = process(int((self.mapped / 'descendant-pid').read_text()))
        assert all(identity and exists(identity) for identity in originals.values()), originals
        assert self.rows("SELECT id FROM production_runs WHERE role='fast'") == [] or self.companion

        def running():
            code, value = self.request(path + '/execution')
            assert code == 200, (code, value)
            return value if value['phase'] == 'running' and value['capabilities']['stop'] else None
        state = wait(running, 'running Deep turn that can be stopped', seconds=15)
        started = time.monotonic()
        code, reply = self.request(path + '/stop', 'POST', dict(
            run_id=state['run_id'], expected_revision=state['revision'],
            expected_control_revision=state['control_revision'], request_key='stop:' + key))
        assert code == 200, (code, reply)

        def after(ready, label):
            def check():
                assert not self.pump_errors, self.pump_errors
                return ready()
            wait(check, label, seconds=20)
            return round(time.monotonic() - started, 3)
        cancelled = after(lambda: self.rows('SELECT state FROM production_runs WHERE id=?', (state['run_id'],))
                          == [{'state': 'cancelled'}], 'cancelled Deep run')
        gone = after(lambda: not exists(originals['descendant']) and not exists(originals['deep']),
                     'every process of the stopped turn gone')
        closed = after(lambda: self.request(path + '/window')[1]['state'] == 'closed', 'closed window')
        left = {role: identity for role, identity in originals.items() if exists(identity)}
        assert not left, left
        assert any(row['kind'] == 'interrupt' for row in self.events('deep'))
        assert (self.mapped / 'descendant-may-talk').exists()
        settled = self.recorded()
        time.sleep(3)
        assert self.recorded() == settled, (settled, self.recorded())
        # The closing window cancels the idle Fast. Its broker has a quarter of a second to reap and
        # leave by itself, then Root kills it. Root writes either end only after the whole tree is gone.
        ends = {row['role']: (row['state'], row['exit_code']) for row in self.claims()}
        assert ends['deep'][0] == 'exited' and set(ends) == ({'deep', 'fast'} if self.companion else {'deep'}), ends
        assert not self.companion or ends['fast'] in (('quarantined', REAPED_EXIT), ('quarantined', -9)), ends
        return dict(companion=self.companion, seconds_after_stop=dict(cancelled=cancelled, processes_gone=gone,
                                                                      window_closed=closed),
                    descendant_ticks=settled['ticks'] // 5, ends=ends, server_sha256=self.server_sha256)


def remaining_children():
    """Children of this test process: Root adopts every orphan of the package."""
    found = []
    for pid in Adopted.children(process(os.getpid())):
        try:
            text = Path('/proc', str(pid), 'status').read_text()
            command = Path('/proc', str(pid), 'cmdline').read_bytes().replace(b'\0', b' ').decode(errors='replace')
        except (FileNotFoundError, ProcessLookupError):
            continue
        fields = dict(line.split(':', 1) for line in text.splitlines() if ':' in line)
        found.append({'pid': pid, 'command': command[:300],
                      **{name: fields[name].strip() for name in ('Name', 'State', 'Uid')}})
    return found


def rehearse(binary, companion):
    case = StopRehearsal(binary, companion)
    result = dict(companion=companion, passed=False)
    try:
        result.update(case.run(), passed=True)
    except BaseException as error:
        result.update(error=type(error).__name__ + ': ' + str(error), manager_errors=case.pump_errors,
                      launch_claims=case.claims(), deep_events=case.events('deep'), fast_events=case.events('fast'),
                      runs=case.rows('SELECT id,role,state FROM production_runs'))
        if case.process and case.process.stderr:
            os.set_blocking(case.process.stderr.fileno(), False)
            try:
                result['synthetic_core_stderr'] = os.read(case.process.stderr.fileno(), 16384).decode(errors='replace')
            except BlockingIOError:
                pass
    finally:
        try:
            case.close()
        except BaseException as error:
            result.update(passed=False, cleanup_error=type(error).__name__ + ': ' + str(error),
                          unknown_child=getattr(case, 'unknown_adopted', None))
        left = remaining_children()
        if left:
            result.update(passed=False, remaining_children=left)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary')
    parser.add_argument('--companion', action='store_true', help='beside a warm Fast companion')
    parser.add_argument('--report', required=True)
    args = parser.parse_args()
    assert os.geteuid() == 0, 'explicit disposable Root fixture only'
    os.umask(0o077)
    report = dict(rehearse(args.binary, args.companion), actual_provider=False, live_activation=False,
                  fixture_sha256=hashlib.sha256(Path(__file__).read_bytes()).hexdigest())
    output = Path(args.report)
    output.write_text(json.dumps(report, indent=2) + '\n')
    output.chmod(0o600)
    print(json.dumps(report, indent=2))
    assert report['passed'], 'see the report above'


if __name__ == '__main__':
    main()
