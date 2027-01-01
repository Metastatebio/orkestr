"""Upgrade, backup and way back between two images, with invented data only.

Uses the commands of docs/install/upgrade.md on fresh volumes: the old image gets
an owner, two chats, messages and connected models; then the new image takes over
the same volumes. No real account: the model hosts are not reachable and the
Codex sign-in is a made-up key."""
import argparse
import json
from pathlib import Path
import secrets
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

ORIGIN = 'http://127.0.0.1:19822'
UNREACHABLE = ('api.openai.com', 'auth.openai.com', 'chatgpt.com', 'api.anthropic.com')


# The backup command of the guide, word for word (test_upgrade_guide.py).
BACKUP = ('umask 077; f=/backup/orkestr-beta.6.tgz; test -f /state/owner.json && test ! -e $f && '
          'tar -czf $f -C / state credentials && tar -tzf $f >/dev/null && echo "The backup is complete."')


def docker(*args, **kwargs):
    return subprocess.run(['docker', *args], check=True, capture_output=True, text=True, **kwargs).stdout.strip()


class Installation:
    """One container on two named volumes, started as the guide says."""

    def __init__(self, name):
        self.name, self.volumes = name, (name + '-state', name + '-credentials')
        self.headers, self.base = {}, None

    def mounts(self):
        return ['-v', self.volumes[0] + ':/state', '-v', self.volumes[1] + ':/credentials']

    def start(self, image, source=None, seconds=420, unreachable=UNREACHABLE):
        subprocess.run(['docker', 'rm', '-f', self.name], capture_output=True)
        docker('run', '-d', '--name', self.name, '--cap-add', 'SYS_PTRACE', '-p', '127.0.0.1::19823',
               *[flag for host in unreachable for flag in ('--add-host', host + ':127.0.0.1')], *self.mounts(), image)
        self.base = 'http://127.0.0.1:' + json.loads(docker('inspect', '--format', '{{json .NetworkSettings.Ports}}',
                                                            self.name))['19823/tcp'][0]['HostPort']
        health = self.wait(seconds)
        assert source is None or health['build']['source_commit'] == source, 'another build answers'
        return health

    def wait(self, seconds=420):
        deadline = time.monotonic() + seconds
        while True:
            try:
                health = self.request('/api/v2/health')
                assert health['status'] == 'ok'
                return health
            except (OSError, ValueError):
                running = docker('inspect', '--format', '{{.State.Running}}', self.name) == 'true'
                if not running or time.monotonic() > deadline:
                    raise RuntimeError('not healthy; last log lines:\n' + self.logs()[-3000:]) from None
                time.sleep(1)

    def logs(self):
        result = subprocess.run(['docker', 'logs', '--tail', '40', self.name], capture_output=True, text=True)
        # The first-time token of this throwaway container has no use, but never print one.
        return '\n'.join(line for line in (result.stdout + result.stderr).splitlines() if 'token' not in line)

    def stop(self):
        docker('stop', '-t', '45', self.name)
        docker('rm', self.name)

    def request(self, path, body=None, headers=None, answer=json.loads, method=None):
        request = urllib.request.Request(self.base + path, None if body is None else json.dumps(body).encode(),
                                         {'Content-Type': 'application/json', 'Host': '127.0.0.1:19822',
                                          **self.headers, **(headers or {})}, method=method)
        with urllib.request.urlopen(request, timeout=20) as response:
            value = answer(response.read())
            self.cookie = response.headers.get('set-cookie')
            return value

    def sign_in(self, credentials):
        self.headers = {}
        session = self.request('/api/v2/browser/session', credentials, {'Origin': ORIGIN})
        self.headers = {'Cookie': self.cookie.split(';', 1)[0], 'Origin': ORIGIN, 'x-orkestr-csrf': session['csrf_token']}
        return session

    def chats(self):
        """Names and messages as the owner reads them."""
        listed = self.request('/api/v2/conversations')
        listed = listed['conversations'] if isinstance(listed, dict) else listed
        found = {}
        for chat in listed:
            key = chat.get('conversation_id') or chat.get('id')
            page = self.request('/api/v2/conversations/' + key)
            found[key] = (chat.get('name') or chat.get('title'),
                          [(m['message_id'], m['actor_kind'], m['text']) for m in page['messages']])
        return found

    def say(self, chat, text):
        return self.request(f'/api/v2/conversations/{chat}/messages',
                            {'client_message_id': secrets.token_hex(8), 'text': text, 'author': 'owner'})

    def volume_code(self, image, code):
        return docker('run', '--rm', '--network', 'none', *self.mounts(), '--entrypoint', '/usr/bin/python3', image,
                      '-I', '-S', '-B', '-c', code)

    def backup(self, image, folder):
        docker('run', '--rm', '--network', 'none', *self.mounts(), '-v', f'{folder}:/backup', '--entrypoint', 'sh', image,
               '-c', BACKUP)

    def restore(self, image, folder):
        docker('run', '--rm', '--network', 'none', *self.mounts(), '-v', f'{folder}:/backup', '--entrypoint', 'tar', image,
               '-xzpf', '/backup/orkestr-beta.6.tgz', '-C', '/')

    def remove(self):
        subprocess.run(['docker', 'rm', '-f', self.name], capture_output=True)
        subprocess.run(['docker', 'volume', 'rm', *self.volumes], capture_output=True)


CODEX = '''
import os
path = '/credentials/codex/auth.json'
with open(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), 'w') as stream:
    stream.write('{"OPENAI_API_KEY": "synthetic-not-a-key"}')
os.chown(path, 10001, 10001)
'''
CLAUDE = '''
import json, os
path = '/state/owner.json'
value = json.load(open(path))
value['claude'] = True
with open(path, 'w') as stream:
    json.dump(value, stream)
'''


def prepare_old(old, image):
    old.start(image)
    credentials = {'username': 'synthetic-owner', 'password': secrets.token_urlsafe(24)}
    token = docker('exec', '--user', '10001:10001', old.name, 'cat', '/state/bootstrap.token')
    old.request('/api/v2/setup', credentials, {'x-orkestr-bootstrap': token})
    session = old.sign_in(credentials)
    chat = old.request('/api/v2/conversations', {'client_request_id': 'upgrade-chat', 'name': 'Garden plans'})['conversation_id']
    for where, text in ((session['global_conversation_id'], 'First invented message'), (chat, 'Plant tomatoes in May'),
                        (chat, 'Grüße, 日本語, 🌱')):
        old.say(where, text)
    old.stop()
    old.volume_code(image, CODEX)
    old.start(image)
    old.sign_in(credentials)
    old.request('/api/v2/oss-setup/configure', credentials)
    connected(old)
    old.sign_in(credentials)
    return credentials, chat


def connected(installation, seconds=240):
    """The setup page is gone and the configured server answers."""
    deadline = time.monotonic() + seconds
    while True:
        try:
            installation.request('/api/v2/oss-setup/status')
        except urllib.error.HTTPError as error:
            if error.code == 404:
                installation.wait()
                return
        except (OSError, ValueError):
            pass
        assert time.monotonic() < deadline, 'models were not activated:\n' + installation.logs()[-3000:]
        time.sleep(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--old', required=True)
    parser.add_argument('--new', required=True)
    parser.add_argument('--source', required=True, help='commit the new image must report')
    parser.add_argument('--report', required=True, type=Path)
    a = parser.parse_args()
    prefix = 'orkestr-upgrade-' + secrets.token_hex(4)
    main_one, with_claude, way_back = (Installation(prefix + end) for end in ('', '-claude', '-back'))
    report = {'old': a.old, 'new': a.new, 'source': a.source, 'passed': False, 'checks': []}

    def passed(text):
        report['checks'].append(text)
        print('PASS: ' + text, flush=True)
    try:
        with tempfile.TemporaryDirectory() as folder:
            credentials, chat = prepare_old(main_one, a.old)
            before = main_one.chats()
            assert sum(len(messages) for _, messages in before.values()) == 3 and before[chat][0] == 'Garden plans', before
            passed('old version: owner, two chats, three messages, models activated')
            main_one.stop()
            main_one.backup(a.old, folder)
            passed('backup of both volumes')

            report['version'] = main_one.start(a.new, a.source)['build']['version']
            main_one.sign_in(credentials)
            connected(main_one)
            assert main_one.chats() == before, 'chats or messages changed'
            passed('new version on the same volumes: same password, chats and messages; models still activated')
            main_one.say(chat, 'Written after the upgrade')
            docker('restart', '-t', '45', main_one.name)
            main_one.base = 'http://127.0.0.1:' + json.loads(docker('inspect', '--format', '{{json .NetworkSettings.Ports}}',
                                                                     main_one.name))['19823/tcp'][0]['HostPort']
            main_one.wait()
            main_one.sign_in(credentials)
            assert main_one.chats()[chat][1][-1][2] == 'Written after the upgrade'
            passed('a new message survives a restart')
            main_one.stop()

            with_claude.restore(a.new, folder)
            with_claude.volume_code(a.new, CLAUDE)
            with_claude.start(a.new, a.source)
            with_claude.sign_in(credentials)
            assert with_claude.chats() == before
            assert 'Downloading Claude Code' in with_claude.logs()
            settings = f'/api/v2/conversations/{chat}/settings'
            with_claude.request(settings, {'expected_revision': with_claude.request(settings)['revision'],
                                           'provider': 'claude', 'honor_no_reply': True}, method='PUT')
            passed('an installation that used Claude fetches Claude Code at the first start')
            with_claude.stop()
            with_claude.volume_code(a.new, "import shutil; shutil.rmtree('/state/providers')")
            with_claude.start(a.new, a.source, unreachable=(*UNREACHABLE, 'registry.npmjs.org'))
            with_claude.sign_in(credentials)
            assert with_claude.chats() == before
            assert with_claude.request(settings)['provider'] == 'claude'
            assert 'starts with Codex only' in with_claude.logs()
            passed('without the download it still starts, also with a chat set to Claude')
            with_claude.stop()

            way_back.restore(a.old, folder)
            way_back.start(a.old)
            way_back.sign_in(credentials)
            assert way_back.chats() == before
            passed('way back: the backup runs on the old version again')
        report['passed'] = True
    finally:
        for one in (main_one, with_claude, way_back):
            one.remove()
        a.report.parent.mkdir(parents=True, exist_ok=True)
        a.report.write_text(json.dumps(report, indent=2) + '\n')


if __name__ == '__main__':
    main()
