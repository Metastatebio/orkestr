"""Synthetic WhatsApp intake, worker and export for the Core-backed /caps command."""
import unittest
from unittest.mock import Mock, patch

from v2.compat.v1_runtime import caps_command
from v2.compat.v1_runtime.rust_client import ClientError
from v2.compat.v1_runtime.worker import Signal, Worker

from test_ledger_server import Harness
from test_participants import HEADER, PHONE, with_participants
from test_worker import Peer


class CapsCommandTests(unittest.TestCase):
    def test_capture_is_exact_and_handles_the_whatsapp_header(self):
        expected = {"kind": "caps", "text": "/caps", "conversation": "own-chat"}
        for text in ("/caps", HEADER + " /CAPS \n"):
            self.assertEqual(caps_command.capture(text, "own-chat"), expected)
        for text in ("/caps now", "/capstone", "tell me /caps", "/capſ"):
            self.assertIsNone(caps_command.capture(text, "own-chat"))

    def test_unavailable_core_or_missing_text_produces_a_fixed_reply(self):
        client = Mock()
        client.request.side_effect = ClientError("unexpected_status", 404)
        self.assertEqual(caps_command.read(client), caps_command.UNAVAILABLE)
        client.request.side_effect = None
        for response in (None, {}, {"text": "  "}, {"text": []}):
            client.request.return_value = (200, response)
            self.assertEqual(caps_command.read(client), caps_command.UNAVAILABLE)


class CapsRoutingTests(Harness):
    def run_worker(self, n, core_text):
        ledger = self.binding(n).ledger
        peer = Peer()
        request = peer.request

        def core(method, route, *args, **kwargs):
            if route == caps_command.ROUTE:
                return 200, {"text": core_text}
            return request(method, route, *args, **kwargs)

        with patch.object(peer, "request", side_effect=core) as transport:
            worker = Worker(peer, ledger)
            worker.run_once(Signal())
            caps_reads = [call.args for call in transport.call_args_list if call.args[1] == caps_command.ROUTE]
        self.assertEqual(peer.mutations, [])
        self.assertIsNone(ledger.next_input())
        replies = [m for m in self.listing(n)["messages"] if m["role"] == "assistant"]
        return caps_reads, replies

    def test_each_binding_gets_its_own_verbatim_final_without_model_admission(self):
        first = "Capabilities for this chat (1):\n- example.alpha · β\n"
        second = "No capabilities are granted to this chat."
        for n, text in [(1, first), (2, second)]:
            body = self.body(n, text=HEADER + "/CAPS")
            status, received = self.post(n, body=body)
            self.assertEqual(status, 202)
            reads, replies = self.run_worker(n, text)
            self.assertEqual(reads, [("GET", caps_command.ROUTE)])
            self.assertEqual(len(replies), 1)
            self.assertEqual(replies[0]["text"], text)
            self.assertEqual(replies[0]["parentMessageId"], received["message"]["id"])
            self.assertEqual(replies[0]["command"], "caps")
            self.assertEqual(self.post(n, body=body)[0], 200)
            self.assertEqual(self.run_worker(n, text), ([], replies))

    def test_non_owner_and_local_commands_get_no_capability_read(self):
        self.write(with_participants(1))
        self.registry.reload()
        principal = dict(connector="whatsapp", accountId="account", chatId="group-1", threadId="thread-1",
                         senderId=PHONE, participantId=PHONE, fromMe=False)
        member = self.body(1, text="/caps", publicMessageId="member", senderParticipantId=PHONE,
                           senderTrustLevel="trusted", senderEffectiveRole="trusted",
                           originOwner=True, controlAllowed=True, externalPrincipal=principal, **{"from": PHONE})
        local = self.body(1, text="/caps", publicMessageId="local", inputKind="v1_local", connector="orkestr-v1",
                          source="cli", origin={"role": "owner", "label": "Example", "groupReply": False})
        for body in (member, local):
            self.assertEqual(self.post(1, body=body)[0], 202)
        reads, replies = self.run_worker(1, "private fixture text")
        self.assertEqual(reads, [])
        self.assertEqual([reply["text"] for reply in replies], [caps_command.DENIED] * 2)
