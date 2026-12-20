#!/usr/bin/python3.12 -ISB
"""Offline synthetic backend for subprocess and ABI tests."""

import json
import os
import signal
import sys
import time
from pathlib import Path

request = json.load(sys.stdin.buffer)
assert request["protocol"] == 1
assert request["timeout_ms"] > 0
assert os.getcwd() == os.environ["HOME"] == os.environ["TMPDIR"]
assert set(os.environ) == {"HOME", "LANG", "PATH", "TMPDIR"}

if request["operation"] == "health":
    json.dump({"protocol": 1, "ready": True}, sys.stdout)
    sys.exit()

assert request["operation"] == "run"
assert request["mode"] == "read_only"
assert set(request) == {"protocol", "operation", "timeout_ms", "task", "target_kind",
                        "target", "max_steps", "mode"}

task = request["task"]
result = {"protocol": 1, "outcome": "answer_delivered", "steps": 1, "answer": "Fixture answer"}
observation = {"kind": "observed_text", "target": request["target"], "text": "Fixture observation"}
if task == "questions":
    result = {"protocol": 1, "outcome": task, "steps": 0, "questions": ["Which section?"]}
elif task in {"max_steps", "stuck", "error"}:
    result = {"protocol": 1, "outcome": task, "steps": request["max_steps"]}
elif task in {"sleep", "cancel"}:
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    child = os.fork()
    if child == 0:
        time.sleep(20)
        os._exit(0)
    Path(__file__).parents[2].joinpath("backend-started").write_text(f"{os.getpid()} {child}")
    time.sleep(20)
elif task == "oversized":
    sys.stdout.write("x" * 70000)
    sys.exit()
elif task == "duplicate":
    sys.stdout.write('{"protocol":1,"protocol":1}')
    sys.exit()
elif task == "fail":
    sys.stderr.write("diagnostic sentinel\n")
    sys.exit(2)
elif task == "claim_verified":
    result["outcome"] = "verified_completion"
elif task == "out_of_scope_evidence":
    observation["target"] = "other-fixture"
    result["evidence"] = [observation]
elif task == "out_of_budget":
    result["steps"] = request["max_steps"] + 1
else:
    if task == "large":
        result["answer"] = "論" * 3000
    result["evidence"] = [observation]
json.dump(result, sys.stdout, ensure_ascii=False)
