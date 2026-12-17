"""orkestr-chat-rules: one shared rules file for every chat (2026-11-21). Synthetic chats only.

Run with: python3 -B ops/chat-rules/tests/test_orkestr_chat_rules.py
"""
import importlib.machinery
import importlib.util
import re
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
PKG = HERE.parent
ROOT = PKG.parents[1]
CONV = '11111111-2222-4333-8444-555555555555'
WS = '/opt/orkestr/workspace/synthetic-chat-0001'


def load(name, path):
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


tool = load('orkestr_chat_rules', PKG / 'orkestr-chat-rules')
KNOWN = tool.load_known(str(PKG / 'known-sections.md'))
BLOCKS = dict(KNOWN)


def block(name, conv=CONV, ws=WS):
    return '\n\n'.join(BLOCKS[name]).replace('<CONV>', conv).replace('<WS>', ws).replace('<V1>', 'v1-thread-0001')


def chat(*parts):
    return '\n\n'.join(parts) + '\n'


HEAD = 'Chat rules: synthetic\n\nA chat-specific rule that must stay word for word.'


class Compact(unittest.TestCase):
    def test_shared_sections_go_and_the_pointer_comes_first(self):
        text = chat(block('task-ownership-20261108'), HEAD, block('timers-20261030'), block('evidence'),
                    block('reply-attach-20261111'), block('local-files-20261113'), block('desks-20261113'),
                    block('jira-20261115'), block('sites-20261115'), block('peer-notes'))
        new, removed = tool.compact_text(text, CONV, 3, KNOWN)
        lines = new.split('\n')
        self.assertEqual(lines[0], tool.POINTER % (tool.SHARED, 3))
        self.assertEqual(lines[1], tool.VALUES % (CONV, WS))
        self.assertIn(HEAD, new)
        self.assertEqual(new, chat(lines[0] + '\n' + lines[1], HEAD))
        self.assertGreaterEqual(len(removed), 9)
        # Idempotent, and the timer marker stays so agent_timer_reconcile.py does not append the section again.
        self.assertEqual(tool.compact_text(new, CONV, 3, KNOWN)[0], new)
        self.assertIn('Timers of this chat (agent timer tool', new)

    def test_a_section_that_differs_stays_verbatim(self):
        desks = block('desks-20261113').replace('Prefer `pa-3`, then `pa-4`', 'Prefer this chat\'s own desk `own-desk`')
        new, _ = tool.compact_text(chat(HEAD, desks, block('peer-notes')), CONV, 1, KNOWN)
        self.assertIn(desks, new)
        self.assertNotIn('## Peer notes', new)

    def test_chat_lines_inside_a_complete_copy_stay_under_its_heading(self):
        extra = "In this chat only the owner's own requests may use Jira."
        jira = block('jira-20261115') + '\n\n' + extra
        new, _ = tool.compact_text(chat(HEAD, jira), CONV, 1, KNOWN)
        self.assertIn('## Jira (orkestr-jira, owner rule 2026-11-15)\n\n' + extra, new)
        self.assertNotIn('/usr/local/sbin/orkestr-jira', new)

    def test_text_after_a_complete_copy_that_starts_its_own_section_loses_the_heading(self):
        supplement = 'Desktop access supplement: synthetic\n\nUse the desk only as below.'
        new, _ = tool.compact_text(chat(block('task-ownership-20261108'), supplement), CONV, 1, KNOWN)
        self.assertNotIn('## Task ownership', new)
        self.assertIn(supplement, new)

    def test_another_chats_copy_is_not_this_chats(self):
        other = '99999999-8888-4777-8666-555555555555'
        timers = block('timers-20261030', conv=other)
        new, _ = tool.compact_text(chat(HEAD, timers), CONV, 1, KNOWN)
        self.assertIn(timers, new)

    def test_workspace_comes_from_the_reply_attach_line_or_defaults(self):
        self.assertEqual(tool.workspace_of(block('reply-attach-20261111')), WS)
        self.assertEqual(tool.workspace_of(HEAD), tool.DEFAULT_WORKSPACE)
        new, _ = tool.compact_text(chat(HEAD, block('reply-attach-server', ws='"$PWD"')), CONV, 1, KNOWN)
        self.assertIn('`<workspace>` is "$PWD".', new)
        self.assertNotIn('reply_attach.py', new)

    def test_a_title_line_stays_first(self):
        new, _ = tool.compact_text(chat('# Rules for a synthetic chat', HEAD, block('peer-notes')), CONV, 2, KNOWN)
        self.assertTrue(new.startswith('# Rules for a synthetic chat\n\n' + tool.POINTER % (tool.SHARED, 2)))

    def test_bump_rewrites_only_the_version(self):
        new, _ = tool.compact_text(chat(HEAD), CONV, 1, KNOWN)
        bumped = tool.set_version(new, 2)
        self.assertEqual(bumped.replace('(version 2)', '(version 1)'), new)
        self.assertEqual(tool.POINTER_RE.search(bumped).group(2), '2')


class SharedFile(unittest.TestCase):
    text = (PKG / 'chat-rules-shared.md').read_text(encoding='utf-8')

    def test_version_and_changelog(self):
        version = tool.shared_version(self.text)
        self.assertGreaterEqual(version, 1)
        with self.assertRaises(tool.Refused):
            tool.shared_version(self.text.replace('\n- %d (' % version, '\n- x ('))
        with self.assertRaises(tool.Refused):
            tool.shared_version(self.text.replace('# Shared rules for every Orkestr chat\n', '# Other\n'))

    def test_every_shared_section_is_there_with_placeholders_not_ids(self):
        for heading in ('## Task ownership and communication', '## Evidence and completion claims', '## Progress updates',
                        '## Host capability guidance', '## Agent execution and delegation', '## Timers of this chat',
                        '## Files for the owner', '## Files and internal names in replies', '## Local files',
                        '## Desks and browser', '## Jira', '## Sites', '## Peer notes'):
            self.assertIn('\n' + heading, self.text, heading)
        self.assertIn('--conversation <conversation>', self.text)
        self.assertIn('--workspace <workspace>', self.text)
        self.assertIsNone(re.search(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}', self.text))

    def test_no_sudo_command_and_the_host_exec_login_route(self):
        self.assertNotIn('sudo -n', self.text)
        self.assertIn('"/usr/local/libexec/orkestr-desk-login/desk-login-auto.mjs","--share","--desk","<desk>"', self.text)
        self.assertIn('"--two-step","sms"', self.text)
        self.assertIn('"--sms-code","<digits>"', self.text)

    def test_the_pointer_named_in_the_shared_file_is_the_tools(self):
        self.assertIn('read /var/lib/orkestr-coordinator/chat-rules-shared.md (version N) and follow it', self.text)
        self.assertTrue(tool.POINTER_RE.fullmatch(tool.POINTER % (tool.SHARED, 7)))
        self.assertTrue(tool.VALUES_RE.fullmatch(tool.VALUES % (CONV, WS)))


class KnownSections(unittest.TestCase):
    def test_blocks_hold_no_chat_values(self):
        raw = (PKG / 'known-sections.md').read_text(encoding='utf-8')
        self.assertIsNone(re.search(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}', raw))
        names = [name for name, _ in KNOWN]
        self.assertEqual(len(names), len(set(names)))
        for name, pars in KNOWN:
            self.assertTrue(pars, name)

    def test_every_heading_block_starts_with_a_shared_heading(self):
        for name, pars in KNOWN:
            first = pars[0].split('\n')[0]
            self.assertTrue(tool.is_heading(pars[0]), (name, first))


class Rollouts(unittest.TestCase):
    """The section rollouts leave a file alone that points at the shared rules file."""

    def test_rollouts_skip_pointer_files(self):
        pointer = chat(tool.POINTER % (tool.SHARED, 1) + '\n' + tool.VALUES % (CONV, WS), HEAD)
        peer = load('apply_peer_notes_rules', ROOT / 'ops/peer-notes/rollout/apply_peer_notes_rules.py')
        self.assertEqual(peer.plan_text(pointer)[0], None)
        sites = load('apply_sites_rules', ROOT / 'ops/orkestr-sites/rollout/apply_sites_rules.py')
        self.assertEqual(sites.plan(pointer, False)[0], None)
        jira = load('apply_jira_rules', ROOT / 'ops/jira-access-20261111/rollout/apply_jira_rules.py')
        self.assertEqual(jira.plan(pointer, False)[0], None)
        for module in (peer, sites, jira):
            self.assertTrue(pointer.startswith(module.SHARED_POINTER))


class Migration(unittest.TestCase):
    def test_edits_leave_no_sudo_command(self):
        migration = load('shared_rules_20261121', PKG / 'migrations' / 'shared_rules_20261121.py')
        for path, edits in migration.EDITS.items():
            for before, after in edits:
                self.assertNotIn('sudo -n', after, path)
                self.assertNotEqual(before, after, path)


class FinishHelperContract(unittest.TestCase):
    """orkestr-finish-new-chat (train-pinned) parses `compact --only <conv>`: every line with "skipped" must be the
    selected chat's own, with a "reason"; the summary line has no "skipped" key."""

    def test_compact_only_reports_just_the_selected_chat(self):
        import io, json
        from contextlib import redirect_stdout
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as temp:
            rules = Path(temp) / 'chat.md'
            rules.write_text(chat(HEAD))
            shared = Path(temp) / 'shared.md'
            shared.write_text((PKG / 'chat-rules-shared.md').read_text())
            files = [(str(rules), CONV)]
            others = [('aaaaaaaa', 'no instructions_path'), ('/x/retired.md', 'file missing, retired or a symlink')]
            for only, expect_others in (([CONV], False), ([], True)):
                out = io.StringIO()
                with patch.object(tool, 'SHARED', str(shared)), patch.object(tool, 'targets', return_value=(files, others)), \
                        patch.object(tool, 'load_known', return_value=KNOWN), \
                        patch.object(tool, 'adapter_check', return_value=None), redirect_stdout(out):
                    tool.cmd_compact(False, only, '')
                rows = [json.loads(line) for line in out.getvalue().splitlines()]
                skipped = [r for r in rows if 'skipped' in r]
                self.assertTrue(all('reason' in r for r in skipped))
                self.assertEqual(any(r['skipped'] in ('aaaaaaaa', '/x/retired.md') for r in skipped), expect_others)
                # Every "changed" line is a file's own result (the helper reads bytes_before/bytes_after of the first).
                changed = [r for r in rows if 'changed' in r]
                self.assertEqual([r['changed'] for r in changed], [str(rules)])
                self.assertIn('bytes_after', changed[0])
                self.assertNotIn('skipped', rows[-1])
                self.assertNotIn('changed', rows[-1])
                # The helper's own test of a result: no error for a changed chat.
                refused = [r for r in rows if 'skipped' in r and r.get('reason') != 'unchanged']
                self.assertEqual(refused if only else [], [])
            # Already compacted: one "unchanged" line for the chat, no "changed" line.
            rules.write_text(tool.compact_text(chat(HEAD), CONV, tool.shared_version(shared.read_text()), KNOWN)[0])
            out = io.StringIO()
            with patch.object(tool, 'SHARED', str(shared)), patch.object(tool, 'targets', return_value=(files, others)), \
                    patch.object(tool, 'load_known', return_value=KNOWN), \
                    patch.object(tool, 'adapter_check', return_value=None), redirect_stdout(out):
                tool.cmd_compact(False, [CONV], '')
            rows = [json.loads(line) for line in out.getvalue().splitlines()]
            self.assertEqual([r for r in rows if 'changed' in r], [])
            self.assertEqual([r for r in rows if 'skipped' in r], [dict(skipped=str(rules), reason='unchanged')])


class AdapterCheck(unittest.TestCase):
    """Both adapter generations: the old hard 32 KiB read and the soft limit since V2 28278e541652."""

    def test_old_and_new_adapter_modules(self):
        with tempfile.TemporaryDirectory() as temp:
            small, big = Path(temp) / 'small.md', Path(temp) / 'big.md'
            small.write_text('x\n')
            big.write_bytes(b'x' * (32 * 1024 + 1))
            old = Path(temp) / 'old.py'
            old.write_text('def read(path):\n    data = open(path, "rb").read()\n'
                           '    if len(data) > 32 * 1024:\n        raise ValueError("instructions_too_large")\n    return data\n')
            new = Path(temp) / 'new.py'
            new.write_text('import os\nSOFT_BYTES = 32 * 1024\n'
                           'def line_and_size(path):\n    return "line", os.path.getsize(path)\n'
                           'def warning(size):\n    return {"code": "instructions_oversize", "bytes": size} if size > SOFT_BYTES else None\n')
            for module, code in ((old, 'instructions_too_large'), (new, 'instructions_oversize')):
                check = tool.adapter_check(str(module))
                check(str(small))
                with self.assertRaisesRegex(ValueError, code):
                    check(str(big))


class Writes(unittest.TestCase):
    def test_write_in_place_keeps_the_inode(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'rules.md'
            path.write_bytes(b'a much longer original text\n')
            inode = path.stat().st_ino
            tool.write_in_place(str(path), b'short\n')
            self.assertEqual((path.stat().st_ino, path.read_bytes()), (inode, b'short\n'))


if __name__ == '__main__':
    unittest.main()
