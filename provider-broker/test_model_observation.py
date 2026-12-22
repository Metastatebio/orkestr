"""Native model evidence is scoped to the current committed turn."""
import copy
import json
import os
from pathlib import Path
import tempfile
import unittest
from protocol import rollout_model_evidence, rollout_position
from test_protocol import opened, ready, request, turn


def settings(**changes):
    value = {"method": "thread/settings/updated", "params": {
        "threadId": "synthetic-native", "threadSettings": {
            "model": "synthetic-luna", "modelProvider": "openai", "effort": "low",
            "cwd": "/synthetic/private", "permissionProfile": "private-metadata"}}}
    value["params"].update(changes)
    return value


def committed():
    channel, _ = opened()
    ready(channel)
    frame = turn()
    frame["params"].update(model="synthetic-luna", effort="low")
    request(channel, frame, "CommitExecution", 6)
    return channel


class ModelObservationTests(unittest.TestCase):
    def test_native_turn_context_reports_model_without_effort(self):
        with tempfile.TemporaryDirectory() as tmp:
            rollout = Path(tmp) / "rollout.jsonl"
            before = rollout_position(rollout)
            rollout.write_text(json.dumps({"type": "turn_context", "payload": {
                "turn_id": "synthetic-turn", "model": "synthetic-sol"}}) + "\n")
            rollout.chmod(0o600)
            self.assertEqual(rollout_model_evidence(rollout, before, "synthetic-turn"),
                             {"model": "synthetic-sol"})
            self.assertIsNone(rollout_model_evidence(rollout, before, "foreign-turn"))

    def test_completed_turn_reads_its_native_effort_instead_of_the_resumed_default(self):
        with tempfile.TemporaryDirectory() as tmp:
            sessions = Path(tmp) / "sessions"
            rollout = sessions / "2026/12/04/rollout-2026-12-04T15-46-07-synthetic-native.jsonl"
            rollout.parent.mkdir(parents=True)

            def context(turn_id, effort):
                return json.dumps({"type": "turn_context", "payload": {
                    "turn_id": turn_id, "model": "synthetic-sol", "effort": effort,
                    "private": "do not forward"}}) + "\n"

            rollout.write_text(context("synthetic-turn", "medium"))
            rollout.chmod(0o600)
            channel, _ = opened()
            channel.rollout_sessions = sessions
            ready(channel, thread_path=str(rollout), model="synthetic-sol", reasoningEffort="medium")
            frame = turn()
            frame["params"]["effort"] = "high"
            request(channel, frame, "CommitExecution", 6)
            channel.provider({"id": 4, "result": {"turn": {
                "id": "synthetic-turn", "status": "inProgress"}}})
            with rollout.open("a") as stream:
                stream.write(context("unrelated-turn", "xhigh"))
                stream.write(context("synthetic-turn", "high"))
            result = channel.provider({"method": "turn/completed", "params": {
                "threadId": "synthetic-native", "turn": {"id": "synthetic-turn", "status": "completed"}}})
            self.assertEqual(result["params"]["frame"]["params"]["answerModelEvidence"], {
                "model": "synthetic-sol", "reasoningEffort": "high"})
            self.assertNotIn("do not forward", str(result))

    def test_rollout_symlink_supplies_no_effort(self):
        with tempfile.TemporaryDirectory() as tmp:
            sessions = Path(tmp) / "sessions"
            rollout = sessions / "2026/12/04/rollout-2026-12-04T15-46-07-synthetic-native.jsonl"
            rollout.parent.mkdir(parents=True)
            unrelated = Path(tmp) / "unrelated.jsonl"
            unrelated.touch(mode=0o600)
            rollout.symlink_to(unrelated)
            channel, _ = opened()
            channel.rollout_sessions = sessions
            ready(channel, thread_path=str(rollout))
            request(channel, turn(), "CommitExecution", 6)
            channel.provider({"id": 4, "result": {"turn": {
                "id": "synthetic-turn", "status": "inProgress"}}})
            unrelated.write_text(json.dumps({"type": "turn_context", "payload": {
                "turn_id": "synthetic-turn", "model": "synthetic-sol", "effort": "high"}}) + "\n")
            result = channel.provider({"method": "turn/completed", "params": {
                "threadId": "synthetic-native", "turn": {"id": "synthetic-turn", "status": "completed"}}})
            self.assertNotIn("answerModelEvidence", result["params"]["frame"]["params"])

    def test_rollout_directory_is_refused_without_leaking_its_descriptor(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp) / "rollout.jsonl"
            directory.mkdir(mode=0o700)
            descriptors = len(os.listdir("/proc/self/fd"))
            self.assertIsNone(rollout_position(directory))
            self.assertEqual(len(os.listdir("/proc/self/fd")), descriptors)

    def test_native_confirmation_before_or_after_ack_is_request_scoped_and_stripped(self):
        for acknowledged in (False, True):
            channel = committed()
            if acknowledged:
                channel.provider({"id": 4, "result": {"turn": {
                    "id": "synthetic-turn", "status": "inProgress"}}})
            result = channel.provider(settings())
            self.assertEqual(result, {"method": "BrokerOutput", "params": {
                "owned_handle": channel.handle, "frame": {"method": "model/observed", "params": {
                    "threadId": "synthetic-native", "requestId": 4, "model": "synthetic-luna",
                    "reasoningEffort": "low"}}}})
            if not acknowledged:
                self.assertIsNone(channel.turn)
                self.assertIsNotNone(channel.pending)
            self.assertFalse(channel.terminal)
            self.assertIsNone(channel.provider(settings()), "bounded to one confirmation")

    def test_ack_uses_only_model_and_effort_reported_for_this_turn(self):
        channel, _ = opened()
        ready(channel, model="synthetic-sol", reasoningEffort="high")
        for index, evidence in enumerate((
            {},
            {"model": "synthetic-luna", "reasoningEffort": "low"},
            {},
        )):
            with self.subTest(index=index):
                turn_id = f"synthetic-turn-{index}"
                frame = turn()
                frame["id"] = 4 + index
                frame["params"]["clientUserMessageId"] = turn_id
                request(channel, frame, "CommitExecution", 6 + index)
                reply = channel.provider({"id": frame["id"], "result": {
                    "turn": {"id": turn_id, "status": "inProgress"}, **evidence}})
                channel.provider({"method": "turn/completed", "params": {"threadId": "synthetic-native",
                    "turn": {"id": turn_id, "status": "completed"}}})
                self.assertEqual(reply["result"]["frame"]["result"], {
                    "turn": {"id": turn_id, "status": "inProgress"}, **evidence})

    def test_override_settings_are_not_replayed_in_the_next_ack(self):
        channel = committed()
        self.assertIsNotNone(channel.provider(settings()))
        channel.provider({"id": 4, "result": {"turn": {"id": "synthetic-turn", "status": "inProgress"}}})
        channel.provider({"method": "turn/completed", "params": {"threadId": "synthetic-native",
            "turn": {"id": "synthetic-turn", "status": "completed"}}})
        frame = turn()
        frame["id"] = 5
        frame["params"]["clientUserMessageId"] = "synthetic-next"
        request(channel, frame, "CommitExecution", 7)
        next_turn = {"id": "synthetic-next", "status": "inProgress"}
        reply = channel.provider({"id": 5, "result": {"turn": next_turn}})
        self.assertEqual(reply["result"]["frame"]["result"], {"turn": next_turn})

    def test_current_native_settings_can_report_a_changed_model_without_an_override(self):
        channel, _ = opened()
        ready(channel, model="synthetic-sol", reasoningEffort="high")
        self.assertIsNone(channel.provider(settings()))
        request(channel, turn(), "CommitExecution", 6)
        observed = channel.provider(settings())
        self.assertIsNotNone(observed)
        self.assertEqual(observed["params"]["frame"]["params"], {
            "threadId": "synthetic-native", "requestId": 4,
            "model": "synthetic-luna", "reasoningEffort": "low"})

    def test_foreign_invalid_late_and_cancelled_settings_are_ignored(self):
        cases = [settings(threadId="foreign"), settings(threadSettings=None)]
        for key, value in [("model", "old-default"), ("model", "private\nvalue"),
                           ("modelProvider", "foreign"), ("modelProvider", None)]:
            frame = settings()
            frame["params"]["threadSettings"][key] = value
            cases.append(frame)
        for frame in cases:
            channel = committed()
            self.assertIsNone(channel.provider(frame))
            self.assertFalse(channel.model_observed)
            self.assertIsNotNone(channel.provider(settings()))
        for state in ("terminal", "cancelled"):
            channel = committed()
            setattr(channel, state, True)
            self.assertIsNone(channel.provider(settings()))

    def test_normalized_frame_cannot_be_injected_by_native_and_next_request_is_fresh(self):
        channel = committed()
        forged = {"method": "model/observed", "params": {
            "threadId": "synthetic-native", "requestId": 4, "model": "synthetic-luna"}}
        self.assertIsNone(channel.provider(forged))
        self.assertFalse(channel.model_observed)
        self.assertIsNotNone(channel.provider(settings()))
        channel.provider({"id": 4, "result": {"turn": {
            "id": "synthetic-turn", "status": "inProgress"}}})
        channel.provider({"method": "turn/completed", "params": {"threadId": "synthetic-native",
            "turn": {"id": "synthetic-turn", "status": "completed"}}})
        self.assertIsNone(channel.provider(settings()))
        frame = copy.deepcopy(turn())
        frame["id"] = 5
        frame["params"].update(clientUserMessageId="synthetic-next", model="synthetic-next-model")
        request(channel, frame, "CommitExecution", 7)
        self.assertIsNone(channel.provider(settings()), "previous settings cannot confirm next override")
        frame = settings()
        frame["params"]["threadSettings"]["model"] = "synthetic-next-model"
        self.assertEqual(channel.provider(frame)["params"]["frame"]["params"]["requestId"], 5)


if __name__ == "__main__":
    unittest.main()
