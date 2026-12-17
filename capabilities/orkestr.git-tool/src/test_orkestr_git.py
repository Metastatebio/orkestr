"""Run with: python3 -B -m unittest test_orkestr_git (from ops/git-tool; no root, no network, no host state).

The integration tests push to a local bare repository instead of GitHub, with a fake gh and orkestr-notify. They use
the host's gitleaks (with the shipped gitleaks.toml) when it is installed, otherwise a small fake that flags AWS
access key ids; ORKESTR_GIT_TEST_FAKE_GITLEAKS=1 forces the fake.
"""
import base64
import hashlib
import importlib.machinery
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

sys.dont_write_bytecode = True
HERE = os.path.dirname(os.path.abspath(__file__))
TOOL = os.path.join(HERE, 'orkestr-git')
_loader = importlib.machinery.SourceFileLoader('orkestr_git', TOOL)
_spec = importlib.util.spec_from_loader('orkestr_git', _loader)
og = importlib.util.module_from_spec(_spec)
_loader.exec_module(og)

CHAT = '11111111-1111-4111-8111-111111111111'
OTHER = '22222222-2222-4222-8222-222222222222'
SLUG = 'example-org/repo-a'
URL = 'https://github.com/example-org/repo-a.git'
# Built at run time so this file itself never looks like a secret to the repository's secret scan.
FAKE_KEY_ID = 'AKIA' + 'Z3MSJV4WWNKWW5FG'
FAKE_KEY_VALUE = base64.b64encode(hashlib.sha256(b'orkestr-git test only').digest()).decode()[:40]
LEAK = 'aws_access_key_id = %s\naws_secret_access_key = %s\n' % (FAKE_KEY_ID, FAKE_KEY_VALUE)
REAL_GITLEAKS = None if os.environ.get('ORKESTR_GIT_TEST_FAKE_GITLEAKS') else next(
    (p for p in (shutil.which('gitleaks'), '/usr/local/bin/gitleaks') if p and os.access(p, os.X_OK)), None)
USER_CGROUP = '0::/user.slice/user-0.slice/user@0.service/tmux-spawn-1.scope\n'
BROKER_CGROUP = '0::/system.slice/orkestr-automatic-host-tools.service\n'

FAKE_GITLEAKS = r'''#!PY -I
import json, os, re, subprocess, sys
args = sys.argv[1:]
mode, target = args[0], args[1]
log_opts, exit_code, report, i = '', 1, None, 2
while i < len(args):
    a = args[i]
    if a.startswith('--log-opts='):
        log_opts = a.split('=', 1)[1]
    elif a == '--exit-code':
        exit_code = int(args[i + 1]); i += 1
    elif a == '-r':
        report = args[i + 1]; i += 1
    elif a in ('-i', '-f', '-l', '--config'):
        i += 1
    i += 1
pat = re.compile(r'AKIA[A-Z2-7]{16}')
hits = []
if mode == 'dir':
    names = [os.path.join(d, f) for d, _, fs in os.walk(target) for f in fs] if os.path.isdir(target) else [target]
    for name in names:
        if pat.search(open(name, encoding='utf-8', errors='replace').read()):
            hits.append({'RuleID': 'aws-access-token', 'File': name, 'Commit': ''})
else:
    out = subprocess.run(['git', '-C', target, 'log', '-p', '-U0'] + log_opts.split(' '), capture_output=True,
                         text=True, check=True).stdout
    commit = path = ''
    for line in out.splitlines():
        if line.startswith('commit '):
            commit = line.split()[1]
        elif line.startswith('+++ b/'):
            path = line[6:]
        elif line.startswith('+') and pat.search(line):
            hits.append({'RuleID': 'aws-access-token', 'File': path, 'Commit': commit})
json.dump(hits, open(report, 'w'))
sys.exit(exit_code if hits else 0)
'''

FAKE_GH = r'''#!PY -I
import json, os, sys
here = os.path.dirname(os.path.abspath(__file__))
state_path = os.path.join(here, 'gh-state.json')
state = json.load(open(state_path))
args = sys.argv[1:]
with open(os.path.join(here, 'gh.log'), 'a') as log:
    log.write(json.dumps(args) + '\n')
def opt(name, default=None):
    for a in args:
        if a.startswith(name + '='):
            return a.split('=', 1)[1]
    return default
if args[:2] == ['repo', 'view']:
    print(json.dumps({'isPrivate': state['private'].get(args[2], True), 'diskUsage': state.get('disk', {}).get(args[2], 12)}))
elif args[:2] == ['pr', 'list']:
    prs = [p for p in state['prs'] if p['repo'] == opt('--repo') and opt('--head') in (None, p['headRefName'])]
    if opt('--state', 'open') != 'all':
        prs = [p for p in prs if p['state'].lower() == opt('--state', 'open')]
    print(json.dumps([{k: v for k, v in p.items() if k != 'repo'} for p in prs]))
elif args[:2] == ['pr', 'create']:
    n = len(state['prs']) + 1
    pr = {'repo': opt('--repo'), 'number': n, 'url': 'https://github.com/%s/pull/%d' % (opt('--repo'), n),
          'title': opt('--title'), 'headRefName': opt('--head'), 'baseRefName': opt('--base'), 'state': 'OPEN',
          'isDraft': '--draft' in args, 'body': open(opt('--body-file'), encoding='utf-8').read(),
          'author': {'login': 'otcan'}, 'comments': [{'author': {'login': 'rev'}, 'createdAt': 'x', 'body': 'ok'}],
          'reviews': [], 'statusCheckRollup': [{'name': 'tests', 'status': 'COMPLETED', 'conclusion': 'SUCCESS'}]}
    state['prs'].append(pr)
    json.dump(state, open(state_path, 'w'))
    print(pr['url'])
elif args[:2] == ['pr', 'view']:
    sel = args[2]
    found = [p for p in state['prs'] if p['repo'] == opt('--repo') and sel in (str(p['number']), p['headRefName'])]
    if not found:
        sys.stderr.write('no pull requests found for branch "%s"\n' % sel)
        sys.exit(1)
    print(json.dumps({k: v for k, v in found[-1].items() if k != 'repo'}))
elif args[:2] == ['pr', 'comment']:
    print('https://github.com/%s/pull/%s#issuecomment-1' % (opt('--repo'), args[2]))
elif args[:2] == ['api', '--method=POST']:
    if '/comments/999/' in args[2]:
        sys.stderr.write('gh: Not Found (HTTP 404)\n')
        sys.exit(1)
    print(json.dumps({'id': 5, 'html_url': 'https://github.com/x#discussion_r5'}))
elif args[:2] == ['api', 'graphql'] and 'threadId' in ' '.join(args):
    print(json.dumps({'data': {'ok': True}}))
elif args[:2] == ['api', 'graphql'] and 'node(id' in ' '.join(args):
    tid = [a for a in args if a.startswith('id=')][0][3:]
    node = None if tid == 'PRRT_missing0' else {'isResolved': False, 'pullRequest': {'number': 1 if tid != 'PRRT_otherpr0' else 2, 'repository': {'nameWithOwner': 'EXAMPLE-ORG/repo-a'}}}
    print(json.dumps({'data': {'node': node}}))
elif args[:2] == ['api', 'graphql']:
    node = lambda n, **k: dict({'url': 'https://github.com/o/r/pull/1#discussion_r%d' % n, 'body': 'finding %d' % n,
        'createdAt': 't', 'author': {'login': 'chatgpt-codex-connector'}, 'commit': {'oid': 'new'},
        'originalCommit': {'oid': 'c312924'}, 'replyTo': None}, **k)
    pages = state.get('threads', [])
    after = [a for a in args if a.startswith('after=')]
    i = int(after[0][6:]) if after else 0
    print(json.dumps({'data': {'repository': {'pullRequest': {'reviewThreads': {
        'pageInfo': {'hasNextPage': i + 1 < len(pages), 'endCursor': str(i + 1)},
        'nodes': [{'id': None, 'isResolved': False, 'isOutdated': True, 'path': 'a.py', 'line': None, 'originalLine': 7,
                   'comments': {'nodes': [node(i), node(100 + i, replyTo={'url': 'u'})]}}]}}}}}))
else:
    sys.stderr.write('unexpected gh call\n')
    sys.exit(3)
'''

FAKE_NOTIFY = r'''#!PY -I
import json, os, sys
with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'notify.log'), 'a') as log:
    log.write(json.dumps(sys.argv[1:]) + '\n')
print('queued ref p-0123abcd')
'''


def script(path, text):
    with open(path, 'w') as handle:
        handle.write(text.replace('#!PY', '#!' + sys.executable, 1))
    os.chmod(path, 0o755)
    return path


def fake_proc(root, loginuid='0', cgroup=USER_CGROUP):
    folder = os.path.join(root, 'self')
    os.makedirs(folder, exist_ok=True)
    for name, text in (('loginuid', loginuid), ('cgroup', cgroup)):
        with open(os.path.join(folder, name), 'w') as handle:
            handle.write(text)
    return root


class Pure(unittest.TestCase):
    def test_github_url(self):
        self.assertEqual(og.parse_github_url('https://github.com/example-org/repo-a.git'), SLUG)
        self.assertEqual(og.parse_github_url('https://github.com/example-org/repo-a/'), SLUG)
        self.assertEqual(og.parse_github_url('https://github.com/Metastatebio/x.y_z'), 'Metastatebio/x.y_z')
        for bad in ('git@github.com:example-org/repo-a.git', 'https://user:pw@github.com/otcan/x.git',
                    'https://github.com.evil.com/otcan/x', 'https://evil.com/https://github.com/otcan/x',
                    'http://github.com/otcan/x', 'https://github.com/otcan/x/y', 'https://github.com/otcan/..',
                    'https://github.com/-bad/x', 'ssh://github.com/otcan/x', ''):
            self.assertIsNone(og.parse_github_url(bad), bad)

    def test_slug(self):
        self.assertEqual(og.parse_slug('example-org/repo-a'), SLUG)
        for bad in ('otcan', 'otcan/x/y', '../x', 'otcan/x.git', 'otcan/.', 'o tcan/x', '/x', None):
            self.assertIsNone(og.parse_slug(bad), bad)

    def test_branch_names(self):
        for good in ('feat/x', 'radar-1', 'build/shared-engine-20261119', 'a.b', 'A_b'):
            self.assertTrue(og.branch_ok(good), good)
        for bad in ('+main', '-f', '--force', 'a..b', 'refs/heads/x', 'HEAD', 'x.lock', 'a/.b', 'a b', 'a:b', 'a//b',
                    'x/', 'x.', '', 'a@{1}', 'a~1', 'a^', 'x' * 201, 'ä'):
            self.assertFalse(og.branch_ok(bad), bad)

    def test_protected(self):
        for name in ('main', 'Main', 'master', 'integration', 'prod', 'release/1.0', 'v2/rust', 'trunk'):
            self.assertTrue(og.protected_reason(name, 'trunk'), name)
        for name in ('feat/main', 'mainline', 'releases', 'v2', 'radar/x'):
            self.assertIsNone(og.protected_reason(name, 'trunk'), name)
        self.assertIsNone(og.protected_reason('feat', None))

    def test_sensitive_names(self):
        for bad in ('data/app.sqlite', 'x.db', '.env', 'prod.env', '.env.local', 'certs/server.pem', 'id_ed25519',
                    'tls.key', 'home/.git-credentials', 'credentials', 'credentials.json', 'gcp-service-account.json',
                    'secrets.yaml', 'secrets.txt', 'tokens.csv', 'api_key.txt.bak', 'terraform.tfstate', 'x.db-wal',
                    'auth.json', 'client_secret_123.json', 'cookies.txt', 'storage_state.json', 'x.sqlite-shm',
                    'passwords.txt', 'password.csv', 'src/token.py', 'token.json', '.npmrc', 'pkg/.pypirc', 'kubeconfig',
                    'prod.kubeconfig', 'home/.docker/config.json', '.aws/credentials', 'svc-key.json', 'db/schema.sql',
                    'dump.sql.gz', 'office.ovpn', '.env ', 'notes/.env.', '.ssh/known_hosts'):
            self.assertTrue(og.sensitive_name(bad), bad)
        for good in ('.env.example', 'app.env.sample', 'src/tokenizer.rs', 'src/auth/credentials.ts', 'docs/secrets.md',
                     'id_ed25519.pub', 'README.md', 'database.py', 'keys.md', 'docker/config.json', 'requirements.txt'):
            self.assertFalse(og.sensitive_name(good), good)

    def test_unusual_archive_workflow_names(self):
        for odd in ('"a\\nb.txt"', 'a\nb', 'dir /x.py', 'x.py ', 'a\tb'):
            self.assertTrue(og.unusual_name(odd), repr(odd))
        for ok in ('a b.txt', 'src/x.py', 'ünï.md'):
            self.assertFalse(og.unusual_name(ok), ok)
        for name in ('data.zip', 'x.tar', 'x.tar.gz', 'b.7z', 'a.tgz', 'DUMP.ZIP'):
            self.assertTrue(og.archive_name(name), name)
        self.assertFalse(og.archive_name('zip.py'))
        for path in ('.github/workflows/ci.yml', '.GitHub/Workflows/x.yml', '.github/actions/a/action.yml',
                     '".github/workflows/a\\tb.yml"'):
            self.assertTrue(og.workflow_path(path), path)
        for path in ('.github/CODEOWNERS', 'docs/.github/workflows/x.yml', '.github/dependabot.yml'):
            self.assertFalse(og.workflow_path(path), path)

    def test_repo_access(self):
        entry = {'repos': ['example-org/Repo-A', 'Metastatebio/*'], 'allow_files': {SLUG: ['assets/*.png']},
                 'allow_workflows': ['example-org/Repo-A']}
        self.assertEqual(og.repo_access(entry, SLUG), 'explicit')
        self.assertEqual(og.repo_access(entry, 'metastatebio/tools'), 'wildcard')
        self.assertIsNone(og.repo_access(entry, 'otcan/other'))
        self.assertIsNone(og.repo_access({'repos': ['otcan/*']}, 'otcan/other'))  # only listed orgs take a wildcard
        self.assertIsNone(og.repo_access(None, SLUG))
        self.assertTrue(og.protected_allowed({'allow_protected': {'example-org/repo-a': ['integration']}},
                                             'example-org/Repo-A', 'integration'))
        self.assertFalse(og.protected_allowed({'allow_protected': {SLUG: ['integration']}}, SLUG, 'main'))
        self.assertTrue(og.file_allowed(entry, SLUG, 'assets/logo.png'))
        self.assertFalse(og.file_allowed(entry, SLUG, 'logo.png'))
        self.assertTrue(og.workflows_allowed(entry, SLUG))
        self.assertFalse(og.workflows_allowed(entry, 'otcan/other'))

    def test_validate_allow(self):
        ok = {'format': og.ALLOW_FORMAT, 'chats': {CHAT: {'label': 'x', 'repos': [SLUG, 'Metastatebio/*'],
                                                          'allow_protected': {SLUG: ['integration']},
                                                          'allow_files': {SLUG: ['assets/*.png']}, 'allow_workflows': [SLUG]}}}
        self.assertIs(og.validate_allow(ok), ok)
        for bad in ({}, {'format': og.ALLOW_FORMAT, 'chats': []}, {'format': og.ALLOW_FORMAT, 'chats': {'x': {}}},
                    {'format': og.ALLOW_FORMAT, 'chats': {CHAT: {'repos': ['otcan/*']}}},
                    {'format': og.ALLOW_FORMAT, 'chats': {CHAT: {'repos': ['https://github.com/a/b']}}},
                    {'format': og.ALLOW_FORMAT, 'chats': {CHAT: {'repos': [], 'allow_protected': {SLUG: ['+main']}}}},
                    {'format': og.ALLOW_FORMAT, 'chats': {CHAT: {'repos': [], 'allow_files': {SLUG: ['/etc/*']}}}},
                    {'format': og.ALLOW_FORMAT, 'chats': {CHAT: {'repos': [], 'allow_workflows': ['otcan/*']}}}):
            with self.assertRaises(og.Failed):
                og.validate_allow(bad)

    def test_operator_needs_a_login_shell_outside_the_broker(self):
        with tempfile.TemporaryDirectory() as tmp:
            paths = og.Paths(proc=fake_proc(tmp), require_root=False)
            self.assertIsNone(og.operator_refusal(paths, {'SUDO_USER': 'orkestr'}))
            self.assertIn('broker variable', og.operator_refusal(paths, {og.OPERATION_ENV: 'x'}))
            self.assertIn('chat user', og.operator_refusal(paths, {'SUDO_USER': og.OWNER_USER}))
            fake_proc(tmp, loginuid=og.UNSET_LOGINUID)
            self.assertIn('login session', og.operator_refusal(paths, {}))
            fake_proc(tmp, loginuid='0', cgroup=BROKER_CGROUP)
            self.assertIn('broker service', og.operator_refusal(paths, {}))
            fake_proc(tmp, cgroup='0::/system.slice/orkestr-root-broker-requalify.service\n')
            self.assertIn('broker service', og.operator_refusal(paths, {}))

    def test_redact_and_fit(self):
        self.assertNotIn('ghp_', og.redact('x ghp_' + 'a' * 36 + ' y'))
        self.assertEqual(og.redact('https://x-access-token:abc@github.com/a'), 'https://[redacted]@github.com/a')
        self.assertEqual(og.clean_text('a\nb\r\x1b[31mc'), 'a b [31mc')
        big = {'ok': True, 'prs': [{'title': 'x' * 500} for _ in range(200)]}
        text = og.fit(big)
        self.assertLessEqual(len(text), og.MAX_OUTPUT)
        self.assertTrue(json.loads(text)['truncated'])

    def test_shipped_gitleaks_config_path_allowlist_is_only_go_checksums(self):
        import re
        text = open(os.path.join(HERE, 'gitleaks.toml'), encoding='utf-8').read()
        head = text[text.index('[allowlist]'):text.index('[[rules]]')]
        block = head[head.index('paths = ['):head.index(']', head.index('paths = ['))]
        patterns = re.findall(r"'''(.*?)'''", block)
        self.assertEqual(patterns, [r'(?:^|/)go\.(?:work\.)?sum$'])
        rx = re.compile(patterns[0])
        for ok in ('go.sum', 'a/b/go.sum', 'go.work.sum'):
            self.assertTrue(rx.search(ok), ok)
        for no in ('go.mod', 'package-lock.json', 'Cargo.lock', 'x/go.sum.bak', 'notgo.sum.txt', '.env'):
            self.assertFalse(rx.search(no), no)
        self.assertGreater(text.count('[[rules]]'), 100)

    def test_documented_commands_parse(self):
        for argv in (['status'], ['clone', SLUG, '/w/x'], ['fetch', '/w/x'], ['push', '/w/x', 'feat'],
                     ['pr', 'create', '/w/x', '--base', 'main', '--head', 'feat', '--title', 't', '--body-file', '/w/b.md'],
                     ['pr', 'view', SLUG, '12'], ['pr', 'review-comments', SLUG, '12'], ['pr', 'comment', SLUG, '12', '--body', 'x'],
                     ['pr', 'review-reply', SLUG, '12', '34', '--body-file', '/w/b.md'], ['pr', 'resolve', SLUG, '12', 'PRRT_abcdef12'],
                     ['pr', 'unresolve', SLUG, '12', 'PRRT_abcdef12'], ['pr', 'list', '/w/x', '--state', 'all', '--limit', '50'],
                     ['allow', '--chat', CHAT, '--repo', SLUG, '--allow-file', 'assets/*.png', '--allow-workflows'],
                     ['revoke', '--chat', CHAT]):
            args = og.parse(argv)
            self.assertIn(args.action, list(og.CHAT_ACTIONS) + list(og.OPERATOR_ACTIONS))
        for argv in ([], ['merge', '/w/x'], ['pr'], ['pr', 'merge', '/w/x', '1'], ['push', '/w/x'],
                     ['pr', 'list', '/w/x', '--limit', '500'], ['push', '/w/x', 'b', '--force']):
            with self.assertRaises(og.Refused):
                og.parse(argv)


class ChatDocs(unittest.TestCase):
    """The host-tools.md section gives host.exec JSON the tool accepts, for chat actions only."""

    def test_host_tools_section(self):
        path = os.path.join(HERE, '..', '..', 'deployments', 'desk-login', 'host-tools.md')
        text = open(path, encoding='utf-8').read()
        self.assertTrue('## GitHub (orkestr-git)' in text, 'no GitHub section in host-tools.md')
        found = [json.loads(s) for s in re.findall(r'`(\{"program":"host","argv":\["/usr/local/sbin/orkestr-git".*?\})`', text)]
        self.assertGreaterEqual(len(found), 7)
        actions = set()
        for value in found:
            self.assertEqual((value['program'], value['cwd']), ('host', '/'))
            self.assertLessEqual(value['timeout_s'], 120)
            self.assertNotIn('--chat', value['argv'])
            actions.add(og.parse(value['argv'][1:]).action)
        self.assertEqual(actions, set(og.CHAT_ACTIONS))


class Flow(unittest.TestCase):
    def setUp(self):
        self.tmpdir = tempfile.TemporaryDirectory()
        self.root = root = os.path.realpath(self.tmpdir.name)
        self.ws = os.path.join(root, 'ws')
        self.remotes = os.path.join(root, 'remotes')
        self.bin = os.path.join(root, 'bin')
        for d in (self.ws, self.remotes, self.bin, os.path.join(root, 'etc', 'git'), os.path.join(root, 'tmp'),
                  os.path.join(root, 'home'), os.path.join(root, 'share')):
            os.makedirs(d)
            os.chmod(d, 0o755)  # the allowlist folder must not be group or world writable, whatever the umask
        self.genv = {'PATH': os.environ.get('PATH', '/usr/bin:/bin'), 'HOME': os.path.join(root, 'home'), 'LANG': 'C.UTF-8',
                     'GIT_CONFIG_NOSYSTEM': '1', 'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_AUTHOR_NAME': 't',
                     'GIT_AUTHOR_EMAIL': 't@example.invalid', 'GIT_COMMITTER_NAME': 't',
                     'GIT_COMMITTER_EMAIL': 't@example.invalid', 'GIT_CONFIG_COUNT': '2',
                     'GIT_CONFIG_KEY_0': 'protocol.file.allow', 'GIT_CONFIG_VALUE_0': 'always',
                     'GIT_CONFIG_KEY_1': 'init.defaultBranch', 'GIT_CONFIG_VALUE_1': 'main'}
        gitleaks = REAL_GITLEAKS or script(os.path.join(self.bin, 'gitleaks'), FAKE_GITLEAKS)
        config = os.path.join(root, 'share', 'gitleaks.toml')
        shutil.copyfile(os.path.join(HERE, 'gitleaks.toml'), config)
        os.chmod(config, 0o644)
        self.gh = script(os.path.join(self.bin, 'gh'), FAKE_GH)
        self.write_gh_state({'private': {}, 'prs': []})
        notify = script(os.path.join(self.bin, 'notify'), FAKE_NOTIFY)
        self.allow_path = os.path.join(root, 'etc', 'git', 'allow.json')
        self.write_allow({CHAT: {'label': 'MoneyMaker', 'repos': [SLUG]}})
        self.paths = og.Paths(workspaces=(self.ws,), allow=self.allow_path, audit=os.path.join(root, 'log', 'audit.jsonl'),
                              state=os.path.join(root, 'state'), tmp=os.path.join(root, 'tmp'), push_user=None,
                              owner_user=None, require_root=False, gh=self.gh, gitleaks=gitleaks, gitleaks_config=config,
                              notify=notify, min_free=0, proc=fake_proc(os.path.join(root, 'proc')),
                              remote_url=lambda slug: os.path.join(self.remotes, slug + '.git'))
        self.remote = self.make_remote(SLUG, {'README.md': 'hello\n', 'fixtures/sample.db': 'old fixture\n',
                                              '.github/workflows/ci.yml': 'on: push\n'})
        self.repo = self.clone_for_chat(self.remote, os.path.join(self.ws, 'chat', 'oe'), URL)

    def tearDown(self):
        self.tmpdir.cleanup()

    # -- helpers
    def g(self, repo, *argv, check=True):
        r = subprocess.run(['git', '-C', repo] + list(argv), env=self.genv, capture_output=True, text=True)
        if check and r.returncode:
            raise AssertionError('git %s: %s' % (' '.join(argv), r.stderr))
        return r.stdout.strip()

    def write_allow(self, chats):
        with open(self.allow_path, 'w') as handle:
            json.dump({'format': og.ALLOW_FORMAT, 'chats': chats}, handle)
        os.chmod(self.allow_path, 0o644)

    def write_gh_state(self, state):
        with open(os.path.join(self.bin, 'gh-state.json'), 'w') as handle:
            json.dump(state, handle)

    def gh_calls(self):
        path = os.path.join(self.bin, 'gh.log')
        return [json.loads(line) for line in open(path)] if os.path.exists(path) else []

    def notices(self):
        path = os.path.join(self.bin, 'notify.log')
        return [json.loads(line) for line in open(path)] if os.path.exists(path) else []

    def audit(self):
        with open(self.paths.audit) as handle:
            return [json.loads(line) for line in handle]

    def make_remote(self, slug, files):
        remote = os.path.join(self.remotes, slug + '.git')
        os.makedirs(os.path.dirname(remote), exist_ok=True)
        subprocess.run(['git', 'init', '-q', '--bare', '-b', 'main', remote], env=self.genv, check=True)
        seed = self.seed(slug)
        subprocess.run(['git', 'init', '-q', '-b', 'main', seed], env=self.genv, check=True)
        self.commit(seed, files, 'initial')
        self.g(seed, 'push', '-q', remote, 'main')
        return remote

    def seed(self, slug=SLUG):
        return os.path.join(self.root, 'seed-' + slug.replace('/', '-'))

    def clone_for_chat(self, remote, dest, url):
        os.makedirs(os.path.dirname(dest), exist_ok=True)
        subprocess.run(['git', 'clone', '-q', remote, dest], env=self.genv, check=True)
        self.g(dest, 'remote', 'set-url', 'origin', url)
        return dest

    def commit(self, repo, files, msg='change'):
        for rel, text in files.items():
            path = os.path.join(repo, rel)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, 'wb' if isinstance(text, bytes) else 'w') as handle:
                handle.write(text)
        self.g(repo, 'add', '-A')
        self.g(repo, 'commit', '-qm', msg)
        return self.g(repo, 'rev-parse', 'HEAD')

    def call(self, *argv, chat=CHAT):
        env = {og.CONVERSATION_ENV: chat, og.OPERATION_ENV: 'op-1'} if chat else {}
        out = io.StringIO()
        code = og.run(list(argv), env, self.paths, out)
        text = out.getvalue()
        self.assertEqual(text.count('\n'), 1, text)
        return code, json.loads(text)

    def remote_sha(self, branch, remote=None):
        out = self.g(self.remote if remote is None else remote, 'rev-parse', '--verify', '--quiet', 'refs/heads/' + branch, check=False)
        return out or None

    def refused(self, branch, error):
        code, out = self.call('push', self.repo, branch)
        self.assertEqual((code, out['error']), (2, error), out)
        self.assertIsNone(self.remote_sha(branch))
        return out

    # -- push
    def test_push_new_branch_then_up_to_date(self):
        self.g(self.repo, 'checkout', '-qb', 'feat/radar')
        tip = self.commit(self.repo, {'src/a.py': 'print(1)\n', 'src/tokenizer.py': 'X = 1\n', 'assets/logo.svg': '<svg/>\n'})
        code, out = self.call('push', self.repo, 'feat/radar')
        self.assertEqual(code, 0, out)
        self.assertEqual((out['tip'], out['created'], out['verified'], out['commits']), (tip, True, True, 1))
        self.assertEqual(out['compare'], 'https://github.com/%s/compare/main...feat/radar' % SLUG)
        self.assertEqual(self.remote_sha('feat/radar'), tip)
        self.assertEqual(self.g(self.repo, 'rev-parse', 'refs/remotes/origin/feat/radar'), tip)
        lines = self.audit()
        intent, line = lines[-2], lines[-1]
        self.assertEqual((intent['phase'], intent['intent'], intent['tip'], intent['branch']), ('intent', 'git push', tip, 'feat/radar'))
        self.assertNotIn('outcome', intent)
        self.assertEqual((line['conversation'], line['action'], line['outcome'], line['repo'], line['branch'], line['tip'],
                          line['commits'], line.get('before'), line['operation']),
                         (CHAT, 'push', 'ok', SLUG, 'feat/radar', tip, 1, None, 'op-1'))
        code, out = self.call('push', self.repo, 'feat/radar')
        self.assertEqual((code, out.get('up_to_date')), (0, True), out)
        self.assertNotEqual(self.audit()[-2].get('phase'), 'intent')  # nothing written to GitHub, no intent
        tip2 = self.commit(self.repo, {'src/b.py': 'print(2)\n'})
        code, out = self.call('push', self.repo, 'feat/radar')
        self.assertEqual((code, out['created'], out['commits'], out['before']), (0, False, 1, tip), out)
        self.assertEqual(self.remote_sha('feat/radar'), tip2)
        self.assertEqual(os.listdir(self.paths.tmp), [])  # the temporary folder is gone

    def test_protected_and_default_branches(self):
        self.g(self.repo, 'checkout', '-qb', 'work')
        for branch in ('main', 'release/1', 'v2/x', 'integration', 'Master'):
            self.g(self.repo, 'branch', '-f', branch)
            code, out = self.call('push', self.repo, branch)
            self.assertEqual((code, out['error']), (2, 'branch_protected'), (branch, out))
        self.g(self.seed(), 'push', '-q', self.remote, 'main:trunk')
        self.g(self.remote, 'symbolic-ref', 'HEAD', 'refs/heads/trunk')
        self.g(self.repo, 'branch', '-f', 'trunk')
        code, out = self.call('push', self.repo, 'trunk')
        self.assertEqual(out['error'], 'branch_protected')
        self.assertIn('default branch', out['detail'])
        self.write_allow({CHAT: {'repos': [SLUG], 'allow_protected': {SLUG: ['integration']}}})
        self.g(self.repo, 'checkout', '-q', 'integration')
        tip = self.commit(self.repo, {'x.md': 'x\n'})
        code, out = self.call('push', self.repo, 'integration')
        self.assertEqual(code, 0, out)
        self.assertEqual(self.remote_sha('integration'), tip)
        for bad in ('+main', '-f', 'refs/heads/main', 'a..b'):
            code, out = self.call('push', self.repo, bad)
            self.assertIn(out['error'], ('branch_invalid', 'usage'), bad)

    def test_secret_refused_alerted_never_pushed(self):
        self.g(self.repo, 'checkout', '-qb', 'leaky')
        self.commit(self.repo, {'config/settings.ini': LEAK})
        self.commit(self.repo, {'config/settings.ini': 'clean now\n'})  # removing it later does not help
        out = self.refused('leaky', 'secret_scan_hit')
        self.assertTrue(any('config/settings.ini' in f for f in out['findings']['secrets']), out)
        self.assertNotIn(FAKE_KEY_ID, json.dumps(out))
        self.assertEqual(out['alert']['status'], 'queued')
        self.assertTrue(any('orkestr-git:scan-hit:11111111' in ' '.join(n) for n in self.notices()))
        line = self.audit()[-1]
        self.assertEqual((line['outcome'], line['error']), ('refused', 'secret_scan_hit'))
        self.assertFalse(any(l.get('phase') == 'intent' for l in self.audit()))
        with open(self.paths.audit) as handle:
            self.assertNotIn(FAKE_KEY_ID, handle.read())

    def test_secret_only_in_merge_commit_is_found(self):
        self.g(self.repo, 'checkout', '-qb', 'side')
        self.commit(self.repo, {'b.md': 'b\n'})
        self.g(self.repo, 'checkout', '-qb', 'merged', 'main')
        self.commit(self.repo, {'c.md': 'c\n'})
        self.g(self.repo, 'merge', '-q', '--no-commit', 'side')
        with open(os.path.join(self.repo, 'merge-notes.md'), 'w') as handle:
            handle.write(LEAK)
        self.g(self.repo, 'add', '-A')
        self.g(self.repo, 'commit', '-qm', 'merge')
        out = self.refused('merged', 'secret_scan_hit')
        self.assertIn('merge-notes.md', out['detail'])

    def test_secret_in_upstream_allowlisted_paths_message_and_branch_name(self):
        self.g(self.repo, 'checkout', '-qb', 'vendored')
        self.commit(self.repo, {'node_modules/lib/config.js': 'module.exports = {%s}\n' % LEAK.replace('\n', ', ')})
        out = self.refused('vendored', 'secret_scan_hit')
        self.assertIn('node_modules/lib/config.js', out['detail'])
        self.g(self.repo, 'checkout', '-qb', 'msg', 'main')
        self.commit(self.repo, {'a.md': 'a\n'}, msg='deploy with ' + LEAK)
        out = self.refused('msg', 'secret_scan_hit')
        self.assertIn('commit message or branch name', out['detail'])
        branch = 'feat/' + FAKE_KEY_ID
        self.g(self.repo, 'checkout', '-qb', branch, 'main')
        self.commit(self.repo, {'b.md': 'b\n'})
        out = self.refused(branch, 'secret_scan_hit')
        self.assertIn('branch-name.txt', out['detail'])

    def test_sensitive_files_refused_but_old_remote_files_ignored(self):
        self.g(self.repo, 'checkout', '-qb', 'withenv')
        self.commit(self.repo, {'app/.env': 'DEBUG=1\n', 'app/local.sqlite': 'x', 'kube/kubeconfig': 'x\n', 'svc-key.json': '{}\n'})
        self.g(self.repo, 'rm', '-q', 'app/local.sqlite')
        self.g(self.repo, 'commit', '-qm', 'drop db')
        out = self.refused('withenv', 'sensitive_files')
        self.assertEqual(out['findings']['secret_files'], ['secret file app/.env', 'secret file app/local.sqlite',
                                                            'secret file kube/kubeconfig', 'secret file svc-key.json'])
        self.assertTrue(self.notices())
        # fixtures/sample.db is already on GitHub (main): a branch on top of it pushes fine, and deleting it is fine.
        self.g(self.repo, 'checkout', '-qb', 'clean', 'main')
        self.g(self.repo, 'rm', '-q', 'fixtures/sample.db')
        self.g(self.repo, 'commit', '-qm', 'drop fixture')
        code, out = self.call('push', self.repo, 'clean')
        self.assertEqual(code, 0, out)
        # an allowed file pattern lets a schema file through
        self.g(self.repo, 'checkout', '-qb', 'schema', 'main')
        self.commit(self.repo, {'migrations/001.sql': 'create table t (id int);\n'})
        self.refused('schema', 'sensitive_files')
        self.write_allow({CHAT: {'repos': [SLUG], 'allow_files': {SLUG: ['migrations/*.sql']}}})
        self.assertEqual(self.call('push', self.repo, 'schema')[0], 0)

    def test_unusual_names_and_clean_alert_text(self):
        self.g(self.repo, 'checkout', '-qb', 'odd')
        self.commit(self.repo, {'cfg\nx.ini': LEAK, '.env ': 'A=1\n'})
        code, out = self.call('push', self.repo, 'odd')
        self.assertEqual((code, out['error']), (2, 'secret_scan_hit'), out)
        self.assertTrue(any(f.startswith('unusual file name') for f in out['findings']['secret_files']), out)
        self.assertIsNone(self.remote_sha('odd'))
        for argv in self.notices():
            for value in argv:
                self.assertNotIn('\n', value)

    def test_workflow_changes_are_refused_unless_allowed(self):
        self.g(self.repo, 'checkout', '-qb', 'ci')
        self.commit(self.repo, {'.github/workflows/ci.yml': 'on: [push, pull_request]\n'})
        out = self.refused('ci', 'workflow_change')
        self.assertEqual(out['findings']['workflows'], ['workflow change .github/workflows/ci.yml'])
        self.assertTrue(self.notices())
        self.g(self.repo, 'checkout', '-qb', 'noci', 'main')
        self.g(self.repo, 'rm', '-q', '.github/workflows/ci.yml')
        self.g(self.repo, 'commit', '-qm', 'drop ci')
        self.refused('noci', 'workflow_change')  # deleting a workflow is a change too
        self.g(self.repo, 'checkout', '-qb', 'action', 'main')
        self.commit(self.repo, {'.github/actions/setup/action.yml': 'runs: {}\n'})
        self.refused('action', 'workflow_change')
        self.write_allow({CHAT: {'repos': [SLUG], 'allow_workflows': [SLUG]}})
        self.assertEqual(self.call('push', self.repo, 'ci')[0], 0)

    def test_binary_archive_and_large_files(self):
        self.g(self.repo, 'checkout', '-qb', 'bin')
        self.commit(self.repo, {'assets/logo.png': b'\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR', 'data/export.zip': 'not really\n'})
        out = self.refused('bin', 'binary_files')
        self.assertEqual(out['findings']['binary'], ['archive data/export.zip', 'binary file assets/logo.png'])
        self.assertNotIn('alert', out)  # binaries alone do not alert
        self.paths.max_blob = 1024
        self.g(self.repo, 'checkout', '-qb', 'big', 'main')
        self.commit(self.repo, {'data/big.csv': 'a,b\n' * 1000})
        out = self.refused('big', 'binary_files')
        self.assertIn('large file data/big.csv', out['findings']['binary'][0])
        self.write_allow({CHAT: {'repos': [SLUG], 'allow_files': {SLUG: ['assets/*.png', 'data/*']}}})
        self.assertEqual(self.call('push', self.repo, 'bin')[0], 0)
        self.assertEqual(self.call('push', self.repo, 'big')[0], 0)

    def test_size_caps(self):
        self.g(self.repo, 'checkout', '-qb', 'heavy')
        self.commit(self.repo, {'data/rows.md': ''.join('%d %s\n' % (i, hashlib.sha256(str(i).encode()).hexdigest())
                                                        for i in range(3000))})
        self.paths.max_bundle = 64 * 1024
        out = self.refused('heavy', 'too_large')
        self.assertIn('MiB', out['detail'])
        self.paths.max_bundle = og.MAX_BUNDLE
        self.write_gh_state({'private': {}, 'prs': [], 'disk': {SLUG: 300 * 1024}})
        code, out = self.call('fetch', self.repo)
        self.assertEqual((code, out['error']), (2, 'too_large'), out)

    def test_repos_with_alternates_grafts_or_shallow_are_refused(self):
        for rel, error in (('objects/info/alternates', 'repo_has_alternates'), ('info/grafts', 'repo_has_grafts'),
                           ('shallow', 'repo_shallow'), ('commondir', 'repo_has_alternates')):
            path = os.path.join(self.repo, '.git', rel)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, 'w') as handle:
                handle.write('/elsewhere\n')
            code, out = self.call('push', self.repo, 'main')
            self.assertEqual((code, out['error']), (2, error), rel)
            os.unlink(path)

    def test_non_fast_forward_is_refused(self):
        self.g(self.repo, 'checkout', '-qb', 'shared')
        self.commit(self.repo, {'a.md': '1\n'})
        self.assertEqual(self.call('push', self.repo, 'shared')[0], 0)
        other = self.clone_for_chat(self.remote, os.path.join(self.ws, 'chat2', 'oe'), URL)
        self.g(other, 'checkout', '-q', 'shared')
        theirs = self.commit(other, {'b.md': 'theirs\n'})
        self.assertEqual(self.call('push', other, 'shared', chat=CHAT)[0], 0)
        self.commit(self.repo, {'c.md': 'mine\n'})
        code, out = self.call('push', self.repo, 'shared')
        self.assertEqual((code, out['error']), (2, 'non_fast_forward'), out)
        self.assertEqual(self.remote_sha('shared'), theirs)
        self.assertEqual(self.call('fetch', self.repo)[0], 0)
        self.g(self.repo, 'merge', '-q', '--no-edit', 'origin/shared')
        code, out = self.call('push', self.repo, 'shared')
        self.assertEqual(code, 0, out)

    def test_access_rules(self):
        self.g(self.repo, 'checkout', '-qb', 'feat')
        self.commit(self.repo, {'a.md': '1\n'})
        code, out = self.call('push', self.repo, 'feat', chat=OTHER)
        self.assertEqual((code, out['error']), (2, 'repo_not_allowed'))
        code, out = self.call('push', self.repo, 'feat', chat=None)
        self.assertEqual((code, out['error']), (2, 'chat_required'))
        code, out = self.call('push', self.repo, 'feat', chat='not-a-uuid')
        self.assertEqual(out['error'], 'conversation_invalid')
        for url, error in (('https://github.com/otcan/other.git', 'repo_not_allowed'),
                           ('git@github.com:example-org/repo-a.git', 'origin_not_github'),
                           ('https://gitlab.com/example-org/repo-a.git', 'origin_not_github')):
            self.g(self.repo, 'remote', 'set-url', 'origin', url)
            self.assertEqual(self.call('push', self.repo, 'feat')[1]['error'], error, url)
        self.g(self.repo, 'remote', 'remove', 'origin')
        self.assertEqual(self.call('push', self.repo, 'feat')[1]['error'], 'origin_missing')

    def test_path_rules(self):
        os.symlink(os.path.join(self.ws, 'chat'), os.path.join(self.ws, 'link'))
        outside = self.clone_for_chat(self.remote, os.path.join(self.root, 'outside', 'oe'), URL)
        nested = os.path.join(self.ws, 'chat', 'gitlink')
        os.makedirs(nested)
        os.symlink(os.path.join(self.repo, '.git'), os.path.join(nested, '.git'))
        for path, error in (('chat/oe', 'repo_dir_not_absolute'), (outside, 'repo_dir_outside_workspace'),
                            (os.path.join(self.ws, 'link', 'oe'), 'repo_dir_unavailable'),
                            (self.ws + '/chat/../chat/oe', 'path_not_canonical'),
                            (os.path.join(self.ws, 'chat'), 'not_a_repo'), (nested, 'not_a_repo'),
                            (os.path.join(self.ws, 'missing'), 'repo_dir_unavailable')):
            code, out = self.call('push', path, 'feat')
            self.assertEqual((code, out['error']), (2, error), path)

    @unittest.skipIf(os.getuid() == 0, 'ownership cannot be told apart as root')
    def test_repo_must_belong_to_owner_user(self):
        self.paths.owner_user = 'root'
        code, out = self.call('push', self.repo, 'feat')
        self.assertEqual((code, out['error']), (2, 'repo_dir_not_owned'))

    # -- fetch and clone
    def test_fetch_updates_and_prunes(self):
        self.g(self.repo, 'checkout', '-qb', 'gone')
        self.commit(self.repo, {'g.md': 'g\n'})
        self.assertEqual(self.call('push', self.repo, 'gone')[0], 0)
        self.g(self.remote, 'branch', '-D', 'gone')
        seed = self.seed()
        new_main = self.commit(seed, {'news.md': 'n\n'})
        self.g(seed, 'push', '-q', self.remote, 'main', 'main:other')
        code, out = self.call('fetch', self.repo)
        self.assertEqual(code, 0, out)
        self.assertEqual((sorted(out['updated']), out['deleted'], out['default_branch']), (['main', 'other'], ['gone'], 'main'))
        self.assertEqual(self.g(self.repo, 'rev-parse', 'origin/main'), new_main)
        self.assertEqual(self.g(self.repo, 'rev-parse', 'origin/other'), new_main)
        self.assertEqual(self.g(self.repo, 'for-each-ref', '--format=%(refname)', 'refs/remotes/origin/gone'), '')
        self.assertEqual(self.g(self.repo, 'symbolic-ref', 'refs/remotes/origin/HEAD'), 'refs/remotes/origin/main')
        code, out = self.call('fetch', self.repo)
        self.assertEqual((code, out['updated'], out['deleted']), (0, [], []))
        self.assertEqual(self.g(self.repo, 'config', '--get', 'remote.origin.url'), URL)

    def test_clone(self):
        dest = os.path.join(self.ws, 'radar', 'oe')
        os.makedirs(os.path.dirname(dest))
        code, out = self.call('clone', SLUG, dest)
        self.assertEqual(code, 0, out)
        self.assertEqual((out['default_branch'], out['branches']), ('main', 1))
        self.assertEqual(self.g(dest, 'config', '--get', 'remote.origin.url'), URL)
        self.assertEqual(self.g(dest, 'rev-parse', '--abbrev-ref', 'HEAD'), 'main')
        self.assertEqual(self.g(dest, 'rev-parse', 'HEAD'), self.remote_sha('main'))
        self.assertTrue(os.path.exists(os.path.join(dest, 'README.md')))
        self.assertEqual(self.call('clone', SLUG, dest)[1]['error'], 'dest_exists')
        self.assertEqual(self.call('clone', 'otcan/other', dest + '2')[1]['error'], 'repo_not_allowed')
        self.assertEqual(self.call('clone', SLUG, os.path.join(self.root, 'x'))[1]['error'], 'dest_outside_workspace')
        self.g(dest, 'checkout', '-qb', 'from-clone')
        self.commit(dest, {'c.md': 'c\n'})
        self.assertEqual(self.call('push', dest, 'from-clone')[0], 0)

    # -- pull requests
    def test_pull_requests(self):
        self.g(self.repo, 'checkout', '-qb', 'feat/pr')
        self.commit(self.repo, {'a.md': '1\n'})
        body = os.path.join(self.ws, 'chat', 'body.md')
        with open(body, 'w') as handle:
            handle.write('## What\n\nRadar v1.\n')
        args = ('pr', 'create', self.repo, '--base', 'main', '--head', 'feat/pr', '--title', 'Radar v1', '--body-file', body)
        self.assertEqual(self.call(*args)[1]['error'], 'head_not_pushed')
        self.assertEqual(self.call('push', self.repo, 'feat/pr')[0], 0)
        code, out = self.call(*args)
        self.assertEqual((code, out['number'], out['url'], out['created']), (0, 1, 'https://github.com/%s/pull/1' % SLUG, True), out)
        self.assertEqual((self.audit()[-2]['phase'], self.audit()[-2]['intent']), ('intent', 'gh pr create'))
        create = [c for c in self.gh_calls() if c[:2] == ['pr', 'create']]
        self.assertEqual(len(create), 1)
        self.assertEqual(create[0][2:6], ['--repo=' + SLUG, '--base=main', '--head=feat/pr', '--title=Radar v1'])
        code, out = self.call(*args)
        self.assertEqual((code, out['existing'], out['number']), (0, True, 1))
        self.assertEqual(len([c for c in self.gh_calls() if c[:2] == ['pr', 'create']]), 1)
        code, out = self.call('pr', 'view', SLUG, '1')
        self.assertEqual((code, out['pr']['title'], out['pr']['author'], out['pr']['body']), (0, 'Radar v1', 'otcan', '## What\n\nRadar v1.\n'))
        self.assertEqual(out['pr']['checks'], [{'name': 'tests', 'status': 'COMPLETED', 'conclusion': 'SUCCESS'}])
        self.assertEqual(self.call('pr', 'view', self.repo, '7')[1]['error'], 'pr_not_found')
        code, out = self.call('pr', 'list', self.repo, '--state', 'all')
        self.assertEqual((code, [p['number'] for p in out['prs']]), (0, [1]))
        self.write_gh_state({'private': {}, 'prs': [], 'threads': [1, 2, 3, 4, 5]})
        code, out = self.call('pr', 'review-comments', SLUG, '1')
        self.assertEqual((code, out['threads'], len(out['comments']), out['truncated']), (0, 3, 6, True), out)
        first = out['comments'][0]
        self.assertEqual((first['path'], first['line'], first['commit'], first['author'], first['outdated'], first['resolved']),
                         ('a.py', 7, 'c312924', 'chatgpt-codex-connector', True, False))
        self.assertTrue(first['url'].startswith('https://') and out['comments'][1]['reply'])
        self.assertEqual(len([c for c in self.gh_calls() if c[:2] == ['api', 'graphql']]), 3)
        self.assertEqual(self.call('pr', 'review-comments', SLUG, 'feat')[1]['error'], 'pr_invalid')
        self.assertIn('thread', first)
        # writes: same allowlist, caps, no edit/delete commands
        code, out = self.call('pr', 'comment', SLUG, '1', '--body', 'Fixed in abc123')
        self.assertEqual((code, out['commented'], out['url'].endswith('#issuecomment-1')), (0, True, True), out)
        self.assertEqual(self.call('pr', 'comment', SLUG, '1', '--body', '  ')[1]['error'], 'body_empty')
        self.assertEqual(self.call('pr', 'comment', SLUG, '1', '--body', 'x' * 20001)[1]['error'], 'body_too_large')
        self.assertEqual(self.call('pr', 'comment', SLUG, 'feat', '--body', 'x')[1]['error'], 'pr_invalid')
        code, out = self.call('pr', 'review-reply', SLUG, '1', '5', '--body', 'done')
        self.assertEqual((code, out['replied'], out['id']), (0, True, 5), out)
        self.assertEqual(self.call('pr', 'review-reply', SLUG, '1', '999', '--body', 'done')[1]['error'], 'comment_not_found')
        self.assertEqual(self.call('pr', 'review-reply', SLUG, '1', 'abc', '--body', 'd')[1]['error'], 'comment_invalid')
        code, out = self.call('pr', 'resolve', SLUG, '1', 'PRRT_abcdef12')
        self.assertEqual((code, out.get('resolved')), (0, True), out)
        code, out = self.call('pr', 'unresolve', SLUG, '1', 'PRRT_abcdef12')
        self.assertEqual(out.get('resolved'), False, out)
        self.assertEqual(self.call('pr', 'resolve', SLUG, '1', 'PRRT_otherpr0')[1]['error'], 'thread_not_found')
        self.assertEqual(self.call('pr', 'resolve', SLUG, '1', 'PRRT_missing0')[1]['error'], 'thread_not_found')
        self.assertEqual(self.call('pr', 'resolve', SLUG, '1', 'bad id')[1]['error'], 'thread_invalid')
        self.assertEqual(self.call('pr', 'delete', SLUG, '1')[1]['error'], 'usage')
        intents = [l.get('intent') for l in self.audit() if l.get('phase') == 'intent']
        self.assertTrue({'gh pr comment', 'gh api review reply', 'gh api resolve', 'gh api unresolve'} <= set(intents))
        self.assertEqual(self.call('pr', 'list', 'otcan/other')[1]['error'], 'repo_not_allowed')
        outside = os.path.join(self.root, 'body.md')
        with open(outside, 'w') as handle:
            handle.write('x')
        self.assertEqual(self.call(*(args[:-1] + (outside,)))[1]['error'], 'body_file_outside_workspace')
        secretish = os.path.join(self.ws, 'chat', '.env.md')
        with open(secretish, 'w') as handle:
            handle.write('x')
        self.assertEqual(self.call(*(args[:-1] + (secretish,)))[1]['error'], 'body_file_sensitive')
        os.symlink(body, os.path.join(self.ws, 'chat', 'link.md'))
        self.assertEqual(self.call(*(args[:-1] + (os.path.join(self.ws, 'chat', 'link.md'),)))[1]['error'], 'body_file_unavailable')

    def test_pull_request_text_is_scanned(self):
        self.g(self.repo, 'checkout', '-qb', 'feat/pr2')
        self.commit(self.repo, {'a.md': '1\n'})
        self.assertEqual(self.call('push', self.repo, 'feat/pr2')[0], 0)
        code, out = self.call('pr', 'create', self.repo, '--base', 'main', '--head', 'feat/pr2', '--title', 'x', '--body', LEAK)
        self.assertEqual((code, out['error']), (2, 'secret_scan_hit'), out)
        self.assertNotIn(FAKE_KEY_ID, json.dumps(out))
        self.assertEqual([c for c in self.gh_calls() if c[:2] == ['pr', 'create']], [])

    # -- wildcard, limits, status, operator
    def test_wildcard_is_private_metastatebio_only(self):
        slug = 'Metastatebio/tools'
        remote = self.make_remote(slug, {'r.md': 'r\n'})
        repo = self.clone_for_chat(remote, os.path.join(self.ws, 'chat', 'tools'), 'https://github.com/%s' % slug)
        self.g(repo, 'checkout', '-qb', 'feat')
        self.commit(repo, {'a.md': '1\n'})
        self.assertEqual(self.call('push', repo, 'feat')[1]['error'], 'repo_not_allowed')
        self.write_allow({CHAT: {'repos': [SLUG, 'Metastatebio/*']}})
        self.write_gh_state({'private': {slug: False}, 'prs': []})
        code, out = self.call('push', repo, 'feat')
        self.assertEqual((code, out['error']), (2, 'repo_not_allowed'))
        self.assertIn('not private', out['detail'])
        self.write_gh_state({'private': {slug: True}, 'prs': []})
        code, out = self.call('push', repo, 'feat')
        self.assertEqual(code, 0, out)
        self.assertIsNotNone(self.remote_sha('feat', remote))

    def test_rate_limit_per_chat(self):
        self.paths.rate_limit = 3
        for _ in range(3):
            self.assertEqual(self.call('status')[0], 0)
        code, out = self.call('status')
        self.assertEqual((code, out['error']), (2, 'rate_limited'))
        self.assertGreater(out['retry_after_s'], 0)
        self.assertEqual(self.call('status', chat=OTHER)[0], 0)  # per chat
        self.assertEqual(self.call('status', chat=None)[0], 0)  # the operator is not limited

    def test_status(self):
        code, out = self.call('status')
        self.assertEqual((code, out['repos'], out['label'], out['conversation']), (0, [SLUG], 'MoneyMaker', CHAT))
        self.assertIn('release/*', out['protected_names'])
        self.assertEqual((out['allow_files'], out['allow_workflows'], out['limits']['calls_per_10_min']), ({}, [], 30))
        code, out = self.call('status', chat=OTHER)
        self.assertEqual((code, out['repos']), (0, []))
        self.assertIn('hint', out)
        code, out = self.call('status', chat=None)
        self.assertEqual(list(out['chats']), [CHAT])

    def test_operator_mode_needs_a_login_shell(self):
        fake_proc(self.paths.proc, cgroup=BROKER_CGROUP)
        code, out = self.call('allow', '--chat', OTHER, '--repo', SLUG, chat=None)
        self.assertEqual((code, out['error']), (2, 'operator_not_allowed'))
        fake_proc(self.paths.proc, loginuid=og.UNSET_LOGINUID)
        self.assertEqual(self.call('status', chat=None)[1]['error'], 'operator_not_allowed')
        fake_proc(self.paths.proc)
        self.assertEqual(self.call('status', chat=None)[0], 0)
        self.assertEqual(self.audit()[-1]['by'], 'operator')

    def test_allow_and_revoke(self):
        self.assertEqual(self.call('allow', '--chat', OTHER, '--repo', SLUG)[1]['error'], 'operator_only')
        code, out = self.call('allow', '--chat', OTHER, '--repo', SLUG, '--label', 'Radar', chat=None)
        self.assertEqual(code, 0, out)
        code, out = self.call('allow', '--chat', OTHER, '--repo', 'otcan/x', '--protected-branch', 'integration',
                              '--allow-file', 'assets/*.png', '--allow-workflows', chat=None)
        self.assertEqual(out['entry'], {'label': 'Radar', 'repos': [SLUG, 'otcan/x'], 'allow_protected': {'otcan/x': ['integration']},
                                        'allow_files': {'otcan/x': ['assets/*.png']}, 'allow_workflows': ['otcan/x']})
        self.assertEqual(self.call('status', chat=OTHER)[1]['repos'], [SLUG, 'otcan/x'])
        self.assertEqual(self.call('allow', '--chat', OTHER, '--repo', 'otcan/*', chat=None)[1]['error'], 'repo_invalid')
        self.assertEqual(self.call('allow', '--chat', OTHER, '--repo', 'Metastatebio/*', '--allow-workflows', chat=None)[1]['error'],
                         'repo_invalid')
        code, out = self.call('revoke', '--chat', OTHER, '--repo', 'otcan/x', chat=None)
        self.assertEqual(out['entry'], {'label': 'Radar', 'repos': [SLUG], 'allow_protected': {}, 'allow_files': {},
                                        'allow_workflows': []})
        self.assertEqual(self.call('revoke', '--chat', OTHER, chat=None)[0], 0)
        self.assertEqual(self.call('status', chat=OTHER)[1]['repos'], [])
        self.assertTrue(os.listdir(os.path.join(self.root, 'etc', 'git', 'backups')))
        os.chmod(self.allow_path, 0o666)
        self.assertEqual(self.call('status')[1]['error'], 'allow_config_untrusted')

    def test_stale_temporary_folders_are_removed(self):
        stale = os.path.join(self.paths.tmp, og.TMP_PREFIX + 'old')
        os.makedirs(os.path.join(stale, 'p'))
        old = time.time() - og.STALE_TMP_S - 60
        os.utime(stale, (old, old))
        fresh = os.path.join(self.paths.tmp, og.TMP_PREFIX + 'running')
        os.makedirs(fresh)
        self.call('status')
        self.assertEqual(sorted(os.listdir(self.paths.tmp)), [og.TMP_PREFIX + 'running'])
        self.assertEqual(self.audit()[-1]['stale_removed'], 1)


if __name__ == '__main__':
    unittest.main()
