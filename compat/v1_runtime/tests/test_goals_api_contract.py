"""Replay Core's goals HTTP contract through the adapter client on loopback."""
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import patch
from uuid import UUID

from v2.compat.v1_runtime import goals_command
from v2.compat.v1_runtime.goals_tasks_client import GOALS, GoalsTasksClient, command_id
from v2.compat.v1_runtime.rust_client import RustClient, RustSession

import test_rust_client as fixture

# #852 b0300c24ca: ledger_whatsapp_goals_{commands,footer,http}_tests.rs.
# UUIDs stand in for generated IDs; use the adapter's deterministic command key.
CORE_SOURCE = fixture.MESSAGE
LOCAL_INPUT = fixture.OTHER
GOAL_ID = fixture.RUN
FOOTER = {"main_goal": {"n": 1, "title": "Publish sample evidence", "progress_text": "Found one sample"},
          "extra_goals": 0, "open_decisions": 2, "decision_refs": ["R-1", "R-2"], "open_tasks": 1}
PROJECTION = {"n": 1, "id": GOAL_ID, "title": "Publish sample evidence", "done_when": "Catalogue lists a sample",
              "status": "active", "progress": "Found one sample", "progress_text": "Found one sample",
              "next_step": "Check the second source", "decision_needed": True, "decision_ref": "R-1",
              "owner_set": True, "updated_ms": 1}
PAGE = {"goals": [PROJECTION], "footer": FOOTER, "summary": FOOTER, "goals_enabled": True}
ADAPTER_REQUIRED = {"code": "adapter_required", "message": "Adapter session required"}
NOT_ENROLLED = {"code": "ledger_not_enrolled", "message": "The task ledger refused this change in its current state"}
NOT_OWNER = {"code": "ledger_source_not_owner", "message": NOT_ENROLLED["message"]}
# Core's goals HTTP tests apply this same sequence to its routes.
CONTRACT = json.loads((Path(__file__).resolve().parents[3] / "tests/contracts/whatsapp/v1/adapter-core-routes.json")
                      .read_text(encoding="utf-8"))
COMMANDS = CONTRACT["goal_commands"]


class GoalsContractTests(unittest.TestCase):
    def setUp(self):
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), fixture.Peer)
        self.server.observed = []
        self.server.respond = self.respond
        self.responses = []
        thread = threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.01})
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        session = RustSession(origin=fixture.ORIGIN, loopback_url=f"http://127.0.0.1:{self.server.server_port}",
                              credentials_path="/nonexistent/fake.json", expected_owner=fixture.OWNER,
                              expected_source=fixture.SOURCE, timeout_s=2)
        session._cookie = f"orkestr_v2_session={fixture.TOKEN}"
        session._csrf = fixture.CSRF
        self.core = RustClient(conversation_id=fixture.CONVERSATION, session=session)
        self.enterContext(patch.object(self.core, "ensure_login"))
        self.client = GoalsTasksClient(self.core.request, self.core.request)
        self.worker = SimpleNamespace(goals_tasks=self.client, ledger=SimpleNamespace(scope={}, scrub=lambda body: body))

    def respond(self, _method, _path):
        if self.responses:
            return self.responses.pop(0)
        return 500, {}, {}

    def call(self, text):
        return goals_command.handle(self.worker, {"author": {"role": "owner"}, "remote_id": LOCAL_INPUT,
                                    "command": {"text": text, "conversation": fixture.CONVERSATION}})[0]

    def requests(self):
        return [(method, path.removeprefix(self.core.prefix), body) for method, path, _, body in self.server.observed]

    def test_list_and_summary_projection(self):
        self.responses = [(200, PAGE, {})] * 2
        self.assertIn("1. Publish sample evidence. Active. Next: Check the second source.", self.call("/goal"))
        self.assertEqual(self.client.summary(lambda path: self.core.request("GET", path)), FOOTER)
        self.assertEqual(self.requests(), [("GET", GOALS, None)] * 2)

    def test_flat_commands_and_receipts(self):
        for step in COMMANDS:
            text, result = step["text"], step["n"]
            with self.subTest(text=text):
                self.server.observed.clear()
                command = goals_command.parse(text)
                key = command_id(fixture.CONVERSATION, LOCAL_INPUT, command)
                registration = dict(step["source"], command_id=key)
                sent = dict(registration, source_message_id=CORE_SOURCE)
                receipt = {"command_id": key, "kind": "goal.set", "applied": True, "duplicate": False, "n": result,
                           "goal": {"n": result, "id": GOAL_ID, "title": "Sample", "revision": 1}, "order": None}
                # Core registers the source as a retired owner message and
                # returns its ID; the command then cites that ID.
                self.responses = [(201, {"message_id": CORE_SOURCE}, {}), (201, receipt, {}),
                                  (200, {"message_id": CORE_SOURCE}, {}), (200, dict(receipt, duplicate=True), {})]
                reply = self.call(text)
                self.assertTrue(reply.startswith(step["reply"]), reply)
                self.assertEqual(reply, self.call(text))
                requests = self.requests()
                self.assertEqual(requests, [("POST", GOALS + "/sources", registration),
                                            ("POST", GOALS + "/commands", sent)] * 2)
                for _, path, body in requests:
                    self.assertNotEqual(UUID(body["command_id"]).int, 0, path)

    def test_core_rejections_and_missing_routes(self):
        cases = (
            (403, ADAPTER_REQUIRED, "Goals require a verified WhatsApp adapter connection for this chat."),
            (409, NOT_ENROLLED, "Goals are off for this chat."),
        )
        for status, value, message in cases:
            with self.subTest(code=value["code"]):
                self.responses = [(status, value, {})] * 2
                self.assertEqual(self.call("/goal"), message)
                self.assertEqual(self.call("/goal 1 done"), message)
                self.responses = [(201, {"message_id": CORE_SOURCE}, {}), (status, value, {})]
                self.assertEqual(self.call("/goal 1 done"), message)
        self.responses = [(201, {"message_id": CORE_SOURCE}, {}), (409, NOT_OWNER, {})]
        self.assertEqual(self.call("/goal 1 done"), "Could not change that goal. Check /goal and try again.")
        bare_404 = (404, b"", {"Content-Type": "text/plain"})
        self.responses = [bare_404, bare_404, (201, {"message_id": CORE_SOURCE}, {}), bare_404]
        self.assertEqual(self.call("/goal"), goals_command.UNAVAILABLE)
        self.assertEqual(self.call("/goal 1 done"), goals_command.UNAVAILABLE)
        self.assertEqual(self.call("/goal 1 done"), goals_command.UNAVAILABLE)
        self.assertEqual(self.responses, [])
