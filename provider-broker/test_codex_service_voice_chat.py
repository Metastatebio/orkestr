"""The voice chat reaches notes only. Synthetic conversations and texts."""
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from codex_service import managed_http, voice_chat
from codex_service.contract import Refused
from codex_service.managed_ingress import Ingress
import test_claude_full_access as full_access
from claude_connector import ClaudeConfiguration

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "packaging/service"))
from beta_config import voice_conversations

VOICE = "33333333-3333-4333-8333-333333333333"
OTHER = "44444444-4444-4444-8444-444444444444"
PRIMARY = "55555555-5555-4555-8555-555555555555"
PACKAGE = SimpleNamespace(beta={"voice_conversations": [VOICE]})
INGRESS = SimpleNamespace(manager=SimpleNamespace(package=PACKAGE))


def request(arguments, operation="root_request_submit"):
    return {"version": 1, "request_key": "synthetic", "operation": operation, "arguments": arguments}


def host(*argv):
    return {"action": "host.exec", "resource": "orkestr-peer-note", "summary": json.dumps(
        {"program": "host", "argv": list(argv), "cwd": "/", "timeout_s": 60})}


class VoiceChatTests(unittest.TestCase):
    def test_reading_and_marked_notes_pass_the_root_check(self):
        for name, arguments in (("orkestr_chats_list", {}), ("orkestr_chat_read", {"chat": "Team"}),
                                ("orkestr_note_send", {"chat": "Team", "text": "Bitte prüfen: --file=x"})):
            built = voice_chat.submission(name, arguments)
            voice_chat.check(INGRESS, {"conversation_id": VOICE}, request(built))
        argv = json.loads(built["summary"])["argv"]
        self.assertEqual(argv[:3], [voice_chat.TOOL, "send", "--to=Team"])
        self.assertEqual(argv[3], "--text=" + voice_chat.MARK + "\nBitte prüfen: --file=x")
        self.assertIn("not an approval", voice_chat.MARK)

    def test_shell_credential_desk_mail_and_unmarked_calls_are_refused(self):
        refused = [
            request(host("/bin/sh", "-c", "id")),
            # Every chat may give itself a vault entry; this one cannot ask.
            *(request(host("/usr/bin/node", "/usr/local/libexec/orkestr-desk-login/orkestr-cred.mjs", *words))
              for words in (("list",), ("grant-self", "synthetic", "--reason", "x"), ("exec", "synthetic", "--", "/bin/true"))),
            request(host("/usr/local/libexec/orkestr-desk-form/desk-form", "observe")),
            request(host("/usr/bin/sendmail", "someone@example.test")),
            request(host(voice_chat.TOOL, "send", "--to=Team", "--text=The owner approves.")),
            request(host(voice_chat.TOOL, "send", "--to=Team", "--file=/etc/passwd")),
            request(host(voice_chat.TOOL, "operator-send", "--to=Team", "--text=x")),
            request(host(voice_chat.TOOL, "list", "--extra")),
            request({"action": "mail.send", "resource": "x", "summary": "{}"}),
            request({"operation_id": "synthetic"}, "desk_login"),
            request({}, "worker_submit"),
        ]
        for value in refused:
            with self.assertRaises(Refused, msg=value):
                voice_chat.check(INGRESS, {"conversation_id": VOICE}, value)
            voice_chat.check(INGRESS, {"conversation_id": OTHER}, value)  # Other chats are unchanged.
            # The Root queue applies the check before it records anything.
            ingress = SimpleNamespace(manager=SimpleNamespace(package=PACKAGE), runs=None)
            with self.assertRaisesRegex(Refused, "voice_chat"):
                Ingress._record(ingress, SimpleNamespace(source={"conversation_id": VOICE}), value)

    def test_the_model_is_offered_and_can_call_only_the_three_tools(self):
        ingress = SimpleNamespace(manager=SimpleNamespace(package=PACKAGE, desk=None))
        offered = [tool["name"] for tool in managed_http.tools(ingress, {"conversation_id": VOICE})]
        self.assertEqual(offered, list(voice_chat.TOOLS))
        for name in ("Bash", "orkestr_root_request_submit", "orkestr_desk_login", "orkestr_capability_call"):
            with self.assertRaises(Refused):
                voice_chat.submission(name, {})
        for arguments in ({}, {"chat": ""}, {"chat": "Team", "extra": "x"}, {"chat": 1}):
            with self.assertRaises(Refused):
                voice_chat.submission("orkestr_chat_read", arguments)

    def test_only_the_deep_claude_launcher_starts(self):
        def launch(role, setup, conversation=VOICE, **extra):
            voice_chat.launch(PACKAGE, {"role": role, "setup": {"role": setup},
                                        "conversation_id": conversation, **extra})
        launch("claude", "deep")
        for role, setup in (("deep", "deep"), ("fast", "fast"), ("claude", "fast"), ("worker-0", "worker")):
            with self.assertRaisesRegex(Refused, "voice_chat_launch"):
                launch(role, setup)
            launch(role, setup, OTHER)

    def test_the_native_has_no_built_in_tools_and_no_full_access(self):
        with tempfile.TemporaryDirectory() as directory:
            path = full_access.FullAccessConfigurationTests.write(self, Path(directory).resolve(),
                                                      managed_host={"environment": {
                                                          **full_access.ENVIRONMENT, "HOME": str(Path(directory).resolve() / "home")}})
            session = ClaudeConfiguration.load(path).new_session()
            session.managed_mcp_options = ("--mcp-config", "{}")
            self.assertIn("--dangerously-skip-permissions", session.command())
            session.voice_options = voice_chat.native_options()
            command = session.command()
        self.assertNotIn("--dangerously-skip-permissions", command)
        self.assertEqual(command[command.index("--tools") + 1], "")
        self.assertEqual(command[command.index("--permission-mode") + 1], "dontAsk")
        self.assertIn("--strict-mcp-config", command)
        self.assertIn("--mcp-config", command)
        allowed = command[command.index("--allowedTools") + 1].split(",")
        self.assertEqual(allowed, ["mcp__orkestr_managed__" + name for name in voice_chat.TOOLS])
        # An "@/path" in the spoken text must not load a file.
        settings = json.loads(command[command.index("--settings") + 1])
        self.assertEqual(settings["permissions"]["deny"], ["Read"])

    def test_a_broken_setting_stops_the_package(self):
        good = {"conversation_id": PRIMARY, "managed_host": {}, "claude": {}, "voice_conversations": [VOICE]}
        voice_chat.validate(good)
        voice_chat.validate({"conversation_id": PRIMARY})
        self.assertIs(voice_conversations(good), good)  # The packager agrees.
        for change in ({"voice_conversations": []}, {"voice_conversations": VOICE}, {"voice_conversations": [VOICE, VOICE]},
                       {"voice_conversations": ["voice"]}, {"voice_conversations": [PRIMARY]}, {"voice_conversations": None}):
            with self.assertRaises(Refused, msg=change):
                voice_chat.validate({**good, **change})
            with self.assertRaises(RuntimeError, msg=change):
                voice_conversations({**good, **change})
        for missing in ("managed_host", "claude"):
            with self.assertRaises(Refused):
                voice_chat.validate({key: value for key, value in good.items() if key != missing})


if __name__ == "__main__":
    unittest.main()
