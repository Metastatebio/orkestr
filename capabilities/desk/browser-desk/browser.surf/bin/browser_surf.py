"""Bounded runner ABI v1 adapter for the browser.surf backend protocol."""

import hashlib
import json
import os
import re
import selectors
import signal
import subprocess
import sys
import tempfile
import time
import unicodedata
from dataclasses import dataclass
from pathlib import Path
from typing import Literal, NotRequired, TypedDict
from urllib.parse import urlsplit
from uuid import UUID, uuid4

BACKEND = Path(__file__).resolve().with_name("surf-backend")
SCOPE = Path("/areas/surf-scope/test-threads.json")
ARTIFACTS = Path("/areas/surf-artifacts")
PROTOCOL = 1
INLINE_BYTES = 6000
REQUEST_BYTES = 8192
BACKEND_BYTES = 65536
# Leave time to emit the result before the broker starts its hard stop.
BROKER_MARGIN_MS = 500
HEALTH_MS = 2000
BACKEND_OUTCOMES = {"answer_delivered", "questions", "max_steps", "stuck", "error"}
TargetKind = Literal["public_page", "fixture"]
Outcome = Literal[
    "answer_delivered", "questions", "verified_completion", "max_steps", "stuck",
    "error", "denied", "timed_out", "cancelled",
]


@dataclass(frozen=True)
class Request:
    task: str
    target_kind: TargetKind
    target: str
    max_steps: int
    timeout_ms: int
    expected_text: str | None


class Evidence(TypedDict):
    kind: Literal["observed_text"]
    target: str
    text: str


class Artifact(TypedDict):
    area: Literal["surf-artifacts"]
    path: str
    sha256: str
    bytes: int


class Result(TypedDict):
    outcome: Outcome
    steps: int
    verification: Literal["not_requested", "unverified", "verified"]
    evidence_count: int
    question_count: int
    answer: NotRequired[str]
    questions: NotRequired[list[str]]
    evidence: NotRequired[list[Evidence]]
    code: NotRequired[str]
    artifact: NotRequired[Artifact]


class Refusal(Exception):
    """Fixed diagnostic codes safe to return through the broker."""

    def __init__(self, code: str, outcome: Outcome = "error"):
        super().__init__(code)
        self.code = code
        self.outcome = outcome


class Budget:
    def __init__(self):
        self.started = time.monotonic()
        self.until = self.started
        self.cancelled = False

    def cancel(self, *_):
        self.cancelled = True

    def set(self, timeout_ms, broker_deadline_ms=None):
        self.until = self.started + timeout_ms / 1000
        if broker_deadline_ms is not None:
            now_ms = time.time_ns() // 1_000_000
            broker_remaining = broker_deadline_ms - now_ms - BROKER_MARGIN_MS
            self.until = min(self.until, time.monotonic() + broker_remaining / 1000)
        self.remaining()

    def remaining(self):
        if self.cancelled:
            raise Refusal("cancelled", "cancelled")
        remaining = self.until - time.monotonic()
        if remaining <= 0:
            raise Refusal("deadline_exceeded", "timed_out")
        return remaining


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()


def unique_object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate key")
    return result


def decode(raw, limit, code):
    try:
        if len(raw) > limit:
            raise ValueError("size bound")
        result = json.loads(raw.decode("utf-8"), object_pairs_hook=unique_object)
        if type(result) is not dict:
            raise ValueError("object required")
        return result
    except (ValueError, RecursionError):
        raise Refusal(code) from None


def valid_text(value, limit):
    if type(value) is not str or not 1 <= len(value) <= limit or not value.strip():
        return False
    return all(char in "\n\r\t" or unicodedata.category(char) not in {"Cc", "Cs"} for char in value)


def valid_target(kind, target):
    if not valid_text(target, 1024):
        return False
    if kind == "fixture":
        return re.fullmatch(r"[a-z0-9][a-z0-9_-]{0,63}", target) is not None
    if kind != "public_page" or re.fullmatch(r"[\x21-\x7e]+", target) is None:
        return False
    if not target.startswith("https://") or any(char in target for char in "\\?#"):
        return False
    try:
        authority = urlsplit(target).netloc
    except ValueError:
        return False
    return re.fullmatch(r"(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}", authority) is not None


def bounded_int(value, minimum, maximum):
    return type(value) is int and minimum <= value <= maximum


def request_from(value) -> Request:
    task, kind, target = (value.get(key) for key in ("task", "target_kind", "target"))
    steps, timeout = value.get("max_steps", 12), value.get("timeout_ms", 15000)
    expected = value.get("expected_text")
    if (value.keys() - {"task", "target_kind", "target", "max_steps", "timeout_ms", "expected_text"}
            or not valid_text(task, 2000) or not valid_target(kind, target)
            or not bounded_int(steps, 1, 30) or not bounded_int(timeout, 100, 30000)
            or ("expected_text" in value and not valid_text(expected, 2000))):
        raise Refusal("invalid_request")
    return Request(task, kind, target, steps, timeout, expected)


def context(operation):
    """Read identity only from the broker ABI, including when using the stub."""
    env = os.environ
    prefix = "ORKESTR_CAPABILITY_"
    try:
        if env[prefix + "ID"] != "browser.surf" or env[prefix + "OPERATION"] != operation:
            raise ValueError
        conversation, invocation, deadline = (env[prefix + key] for key in
                                              ("CONVERSATION", "INVOCATION", "DEADLINE_MS"))
        if any(str(UUID(value)) != value for value in (conversation, invocation)):
            raise ValueError
        if re.fullmatch(r"[0-9]{1,14}", deadline) is None:
            raise ValueError
        return conversation, invocation, int(deadline)
    except (KeyError, ValueError):
        raise Refusal("missing_runner_context", "denied") from None


def authorize(conversation, request):
    """Intersect the Core grant with an exact target in the reviewed test-thread mount."""
    try:
        with SCOPE.open("rb") as source:
            scope = decode(source.read(16385), 16384, "invalid_scope")
        if scope.keys() != {"test_threads"} or type(scope["test_threads"]) is not dict:
            raise Refusal("invalid_scope")
        thread = scope["test_threads"].get(conversation)
        targets = thread.get(request.target_kind) if type(thread) is dict else None
        if type(targets) is list and request.target in targets:
            return
    except (OSError, Refusal):
        pass
    raise Refusal("test_scope_denied", "denied")


def exchange(process, payload, budget):
    """Bound both nonblocking pipes under the same deadline."""
    response = bytearray()
    sent = 0
    with selectors.DefaultSelector() as selector:
        for pipe, event in ((process.stdin, selectors.EVENT_WRITE),
                            (process.stdout, selectors.EVENT_READ)):
            os.set_blocking(pipe.fileno(), False)
            selector.register(pipe, event)
        while selector.get_map():
            for key, event in selector.select(min(budget.remaining(), 0.05)):
                if event == selectors.EVENT_WRITE:
                    sent += os.write(key.fd, payload[sent:])
                    if sent == len(payload):
                        selector.unregister(key.fileobj)
                        key.fileobj.close()
                else:
                    chunk = os.read(key.fd, min(8192, BACKEND_BYTES + 1 - len(response)))
                    if not chunk:
                        selector.unregister(key.fileobj)
                    response.extend(chunk)
                    if len(response) > BACKEND_BYTES:
                        raise Refusal("backend_output_limit")
        # Inspect exit without reaping so the group ID stays pinned for cleanup.
        status = os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        while status is None:
            time.sleep(min(budget.remaining(), 0.02))
            status = os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
    budget.remaining()
    if status.si_code != os.CLD_EXITED or status.si_status != 0:
        raise Refusal("backend_failed")
    return decode(response, BACKEND_BYTES, "invalid_backend_result")


def call_backend(operation, budget, **fields):
    payload = encode({"protocol": PROTOCOL, "operation": operation,
                      "timeout_ms": max(1, int(budget.remaining() * 1000)), **fields})
    with tempfile.TemporaryDirectory(prefix="browser-surf-", dir="/tmp") as work:
        budget.remaining()
        try:
            process = subprocess.Popen(
                [str(BACKEND)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL, cwd=work, start_new_session=True,
                env={"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "HOME": work, "TMPDIR": work},
            )
        except OSError:
            raise Refusal("backend_unavailable") from None
        try:
            return exchange(process, payload, budget)
        except OSError:
            raise Refusal("backend_io") from None
        finally:
            # The broker hardening may refuse kill. Its cgroup stop covers the whole unit.
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except OSError:
                pass
            try:
                process.wait(timeout=0.1)
            except subprocess.TimeoutExpired:
                pass
            process.stdin.close()
            process.stdout.close()


def result_base(outcome: Outcome, requested=False) -> Result:
    return {"outcome": outcome, "steps": 0, "evidence_count": 0, "question_count": 0,
            "verification": "unverified" if requested else "not_requested"}


def run_result(value, request) -> Result:
    evidence, questions = value.get("evidence", []), value.get("questions", [])
    outcome, steps, answer = (value.get(key) for key in ("outcome", "steps", "answer"))
    if (value.keys() - {"protocol", "outcome", "steps", "answer", "questions", "evidence"}
            or type(value.get("protocol")) is not int or value["protocol"] != PROTOCOL
            or type(outcome) is not str or outcome not in BACKEND_OUTCOMES
            or not bounded_int(steps, 0, request.max_steps)
            or (outcome == "max_steps" and steps != request.max_steps)
            or (outcome == "answer_delivered" and not valid_text(answer, 16000))
            or (outcome != "answer_delivered" and "answer" in value)
            or type(questions) is not list or len(questions) > 8
            or (bool(questions) != (outcome == "questions"))
            or any(not valid_text(question, 2000) for question in questions)
            or type(evidence) is not list or len(evidence) > 12):
        raise Refusal("invalid_backend_result")
    for item in evidence:
        if (type(item) is not dict or item.keys() != {"kind", "target", "text"}
                or item["kind"] != "observed_text" or item["target"] != request.target
                or not valid_text(item["text"], 16000)):
            raise Refusal("invalid_backend_result")
    result = result_base(outcome, request.expected_text is not None)
    result.update(steps=steps, evidence=evidence, questions=questions,
                  evidence_count=len(evidence), question_count=len(questions))
    if answer is not None:
        result["answer"] = answer
        if any(item["text"] == request.expected_text for item in evidence):
            result.update(outcome="verified_completion", verification="verified")
    if outcome == "error":
        result["code"] = "backend_error"
    return result


def publish(raw, conversation, invocation, budget) -> Artifact:
    """Atomically publish within the dedicated, broker-mounted artifact area."""
    flags = os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW
    name = invocation + ".json"
    temporary = "." + uuid4().hex + ".tmp"
    root = os.open(ARTIFACTS, flags)
    try:
        try:
            os.mkdir(conversation, mode=0o700, dir_fd=root)
        except FileExistsError:
            pass
        thread = os.open(conversation, flags, dir_fd=root)
        try:
            fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                         mode=0o600, dir_fd=thread)
            try:
                with os.fdopen(fd, "wb") as target:
                    target.write(raw)
                    target.flush()
                    os.fsync(target.fileno())
                budget.remaining()
                os.link(temporary, name, src_dir_fd=thread, dst_dir_fd=thread,
                        follow_symlinks=False)
                os.fsync(thread)
            finally:
                os.unlink(temporary, dir_fd=thread)
        finally:
            os.close(thread)
    finally:
        os.close(root)
    return {"area": "surf-artifacts", "path": conversation + "/" + name,
            "sha256": hashlib.sha256(raw).hexdigest(), "bytes": len(raw)}


def run(budget):
    request = None
    try:
        conversation, invocation, deadline = context("run")
        raw_request = sys.stdin.buffer.read(REQUEST_BYTES + 1)
        request = request_from(decode(raw_request, REQUEST_BYTES, "invalid_request"))
        budget.set(request.timeout_ms, deadline)
        authorize(conversation, request)
        value = call_backend("run", budget, task=request.task, target_kind=request.target_kind,
                             target=request.target, max_steps=request.max_steps, mode="read_only")
        result = run_result(value, request)
        raw = encode(result)
        budget.remaining()
        if len(raw) <= INLINE_BYTES:
            return raw
        try:
            artifact = publish(raw, conversation, invocation, budget)
        except OSError:
            raise Refusal("artifact_unavailable") from None
        summary = {key: value for key, value in result.items()
                   if key not in {"answer", "questions", "evidence"}}
        return encode({**summary, "artifact": artifact})
    except Refusal as error:
        result = result_base(error.outcome, request is not None and request.expected_text is not None)
        return encode({**result, "code": error.code})


def health(budget):
    try:
        budget.set(HEALTH_MS)
        value = call_backend("health", budget)
        if (value.keys() != {"protocol", "ready"} or type(value["protocol"]) is not int
                or value["protocol"] != PROTOCOL or value["ready"] is not True):
            raise Refusal("backend_unhealthy")
        return {"status": "ready", "protocol": PROTOCOL}, 0
    except Refusal as error:
        return {"status": "unavailable", "code": error.code}, 1


def main(operation):
    budget = Budget()
    signal.signal(signal.SIGTERM, budget.cancel)
    signal.signal(signal.SIGINT, budget.cancel)
    if operation == "run":
        sys.stdout.buffer.write(run(budget))
        return 0
    value, status = health(budget)
    sys.stdout.buffer.write(encode(value))
    return status
