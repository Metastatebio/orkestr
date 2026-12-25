"""Check the frozen outputs against the checkout or an installed adapter."""
import argparse
import json
import os
from pathlib import Path
import sys
import types
from unittest.mock import Mock, patch

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--adapter-root", type=Path)
args = parser.parse_args()
root = Path(__file__).resolve().parents[4]
if args.adapter_root is None:
    namespace = types.ModuleType("v2")
    namespace.__path__ = [str(root)]
    sys.modules["v2"] = namespace
else:
    sys.path.insert(0, str(args.adapter_root.resolve()))

from v2.compat.v1_runtime import goals_footer, needs_you, work_notices
from v2.compat.v1_runtime.ledger import Ledger
from v2.compat.v1_runtime.registry import Registry, scrubs_paths
from v2.compat.v1_runtime.worker import Refused, Worker

fixture = json.loads(Path(__file__).with_name("rendering-baseline.json").read_text())
adapter = fixture["adapter"]


class FooterSnapshot:
    def __init__(self, summary):
        self.summary = summary

    def line(self, rewrite):
        return goals_footer.compose(self.summary, rewrite)


# Invoke the existing setting selector and the two final-export composition
# stages. These checks need neither a running API nor a database.
for row in adapter["routine_settings"]:
    settings = types.SimpleNamespace(
        goal_footer=row["binding_default"], goal_footer_override=row["shared_override"]
    )
    reply = {"text": adapter["body"]}
    enabled = Ledger.routine_footer.fget(settings)
    needs_you.append(reply, adapter["ledger_footer"], include_work=enabled)
    if enabled:
        goals_footer.append_final(FooterSnapshot(adapter["goal_summary"]), {}, reply, lambda value: value)
    assert reply["text"].encode() == adapter[row["expected"]].encode(), row["name"]
    assert reply["needsYou"]["items"] == adapter["ledger_footer"]["items"], row["name"]

for row in fixture["group"]:
    if not row.get("path_footer"):
        continue
    config = {
        "owner_only_verified": row["owner_only_verified"],
        "participants": ["participant-fixture"] if row["audience"] == "participants" else [],
    }
    ledger = types.SimpleNamespace(scrub_paths=scrubs_paths(config))
    reply = {"text": adapter["body"]}
    needs_you.append(reply, adapter["path_ledger_footer"], include_work=True)
    Ledger.scrub(ledger, reply)
    goals_footer.append_final(FooterSnapshot(adapter["path_goal_summary"]), {}, reply,
                              lambda message: Ledger.scrub(ledger, message))
    assert reply["text"].encode() == adapter[row["input"]].encode(), row["name"]


paths = adapter["final_body_paths"]
for row in paths["cases"]:
    config = {
        "owner_only_verified": row["owner_only_verified"],
        "participants": ["participant-fixture"] if row["audience"] == "participants" else [],
    }
    ledger = types.SimpleNamespace(scrub_paths=scrubs_paths(config))
    reply = {"text": paths["body"] + "\n\n" + paths["reply_footer"]}
    Ledger.scrub(ledger, reply)
    assert reply["text"].encode() == row["text"].encode(), row["name"]


registry = Registry({}, None, workers=False)
for row in adapter["work_audience"]:
    settings = dict(fast_reply_policy="owner_only", attachments=True,
                    max_input_age_seconds=60, instructions_path=None, **row)
    binding = types.SimpleNamespace(
        worker=types.SimpleNamespace(), ledger=types.SimpleNamespace(), thread=None,
        state="enabled" if row["enabled"] else "disabled", config=settings,
    )
    with patch.dict(os.environ, {"ORKESTR_V2_WORK_RELAY_V1": "1" if row["relay_enabled"] else "0"}):
        registry._start(binding)
    assert binding.ledger.work_notices == row["eligible"], row["name"]

notice = {"state": "running", "title": "Sample verification"}
assert work_notices._line(notice, None, 1000).encode() == adapter["work_started"].encode()


class SyntheticRenderApi:
    def __init__(self, row, response):
        self.row = row
        self.response = response

    def call(self, method, route, payload):
        assert (method, route, payload) == ("POST", "/settings/render", {"text": self.row["input"]})
        return self.row[self.response]


def adapter_outcome(row, response):
    try:
        text = Worker.render_final(SyntheticRenderApi(row, response), row["input"])
        return {"state": "suppressed"} if text is None else {"state": "deliver", "text": text}
    except Refused as error:
        return {"state": "refused", "reason": str(error)}


for row in fixture["no_reply"]:
    assert adapter_outcome(row, "legacy_api") == row["legacy_adapter"], row["name"]


# An operator web mirror only acknowledges a suppressed response. A bare
# deliverable sentinel is still refused when the shared setting is disabled.
row = next(row for row in fixture["no_reply"] if row["name"] == "owner_honor_disabled_bare")
render_api = SyntheticRenderApi(row, "legacy_api")


def web_call(method, route, payload=None):
    if (method, route) == ("GET", "/accepted-results?limit=50&after_sequence=0"):
        return {"results": [{"run_id": "run-fixture", "payload_removed": False,
                             "payload_id": "payload-fixture"}]}
    if (method, route) == ("GET", "/payloads/payload-fixture"):
        return {"run_id": "run-fixture", "text": row["input"]}
    return render_api.call(method, route, payload)


worker = types.SimpleNamespace(call=web_call, provider_identity=Mock(return_value={}), ledger=Mock())
worker.render_final = types.MethodType(Worker.render_final, worker)
try:
    Worker.web_answer(worker, {"sequence": 0, "operator_note": True, "message_id": "operator-fixture"},
                      "run-fixture")
except Refused as error:
    assert str(error) == row["legacy_adapter"]["reason"]
else:
    raise AssertionError("operator web mirror accepted a bare deliverable sentinel")
worker.ledger.complete_web.assert_not_called()
