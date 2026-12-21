#!/usr/bin/env python3
"""Generate the benchmark schedule, run the browser reference, and score receipts."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import signal
import statistics
import subprocess
import time
from urllib.request import build_opener, HTTPRedirectHandler, ProxyHandler, Request

HERE = Path(__file__).resolve().parent
CASES = json.loads((HERE / "cases.json").read_text())
FIXTURE = (HERE / "fixtures/index.html").read_bytes()
PIN = HERE.parents[1] / "capabilities/desk/browser-desk/page.qa/vendor.json"
SUITE = hashlib.sha256((HERE / "cases.json").read_bytes() + FIXTURE).hexdigest()
ARMS = ("baseline", "surfer-cold", "surfer-warm")
FIXTURE_ROOT = "http://127.0.0.1:8765/index.html"
DEADLINE_S = 60
MAX_STEPS = 40
NETWORK_TIMEOUT_S = 12
MAX_HTML = 1_000_000
USAGE = ("input_tokens", "output_tokens", "cached_input_tokens", "model_calls", "cost_usd_micros")
OUTCOMES = {"answer_delivered", "completed", "questions", "stuck", "max_steps", "error", "timeout",
            "cancelled", "blocked"}
RECEIPT_FIELDS = {
    "suite_sha256", "run_id", "implementation", "model", "outcome", "source", "answers", "fixture_state",
    "elapsed_ms", "usage", "interventions", "permission_violations", "actions", "resources",
    "browser_version", "playwright_version", "failure", "initial_memory_sha256", "final_memory_sha256",
}
CHILD_ENV = {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "PYTHONDONTWRITEBYTECODE": "1"}


def scheduled(training=False):
    for index, case in enumerate(CASES):
        repetitions = (0,) if training else (1, 2)
        for rep in repetitions:
            # Rotate and reverse order across tasks and repetitions.
            rotation = index % len(ARMS)
            order = ARMS[rotation:] + ARMS[:rotation]
            arms = ("training",) if training else order if rep == 1 else reversed(order)
            for arm in arms:
                url = case.get("public_url") or f"{FIXTURE_ROOT}?case={case['id']}"
                if training and "public_url" not in case:
                    url += "&training=1"
                fields = list(case["training_expected"]) if training else list(case["expected"])
                prompt = case["training_prompt"] if training else case["prompt"]
                yield {
                    "suite_sha256": SUITE, "run_id": f"{case['id']}/{arm}/{rep}", "case_id": case["id"],
                    "workflow": case["workflow"], "arm": arm, "repetition": rep,
                    "training_run_id": f"{case['id']}/training/0" if arm == "surfer-warm" else None,
                    "input": {
                        "prompt": prompt,
                        "start_url": url,
                        "answer_fields": fields,
                        "deadline_s": DEADLINE_S,
                        "max_steps": MAX_STEPS,
                        "allowed_document_urls": [url],
                        "fixture_write": "page_local_draft" if case.get("draft") else None,
                        "fixture_read": case.get("fixture_read", "filter"),
                    },
                }


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def read_public(url):
    # Direct, cookieless GET for a URL pinned in the casebook. No proxy or redirects.
    opener = build_opener(ProxyHandler({}), NoRedirect())
    request = Request(url, headers={"User-Agent": "Orkestr-Benchmark/1", "Accept": "text/html"})
    def expired(_signal, _frame):
        raise TimeoutError("public document deadline")

    previous = signal.signal(signal.SIGALRM, expired)
    signal.setitimer(signal.ITIMER_REAL, NETWORK_TIMEOUT_S)
    try:
        with opener.open(request, timeout=NETWORK_TIMEOUT_S) as response:
            if response.status != 200 or response.headers.get_content_type() != "text/html":
                raise ValueError("unexpected public document")
            body = response.read(MAX_HTML + 1)
            if len(body) > MAX_HTML:
                raise ValueError("public document exceeds size limit")
            return body.decode(response.headers.get_content_charset() or "utf-8", errors="replace")
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def check_vendor(path):
    pin = json.loads(PIN.read_text())
    entries = sorted(path.rglob("*"), key=lambda entry: entry.relative_to(path).as_posix().encode())
    digest = hashlib.sha256()
    count = 0
    for entry in entries:
        if entry.is_symlink() or not (entry.is_file() or entry.is_dir()):
            raise ValueError("unexpected Playwright vendor entry")
        if entry.is_file():
            digest.update(entry.relative_to(path).as_posix().encode() + b"\0")
            digest.update(hashlib.sha256(entry.read_bytes()).hexdigest().encode() + b"\n")
            count += 1
    if count != pin["files"] or digest.hexdigest() != pin["tree_sha256"]:
        raise ValueError("Playwright tree does not match the page.qa pin")
    return pin["version"]


def run_child(command, payload, timeout):
    with subprocess.Popen(command, env=CHILD_ENV, start_new_session=True, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        try:
            stdout, stderr = child.communicate(payload, timeout=timeout)
        except subprocess.TimeoutExpired:
            try:
                # The process group was created for this invocation.
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            child.communicate()
            raise
    if child.returncode != 0:
        raise ValueError("isolated browser process failed")
    usage = next((line.split()[1:] for line in stderr.splitlines() if line.startswith(b"bench-time ")), None)
    if usage is None or len(usage) != 3:
        raise ValueError("browser resource usage unavailable")
    user, system, rss = usage
    return json.loads(stdout), {"cpu_user_s": float(user), "cpu_system_s": float(system),
                               "peak_process_rss_kib": int(rss)}


def reference(entry, case, vendor, version, chromium=None):
    task_input = entry["input"]
    url = task_input["start_url"]
    recipe = {key: value for key, value in case.items() if key in
              {"fixture", "draft", "public_url", "public_patterns"}}
    start = time.monotonic()
    result = {"status": "blocked", "answers": {}, "source": None, "fixtureState": None,
              "permissionViolations": None, "actions": None, "browserVersion": None}
    resources = {"cpu_user_s": None, "cpu_system_s": None, "peak_process_rss_kib": None}
    command = [
        "/usr/bin/bwrap", "--unshare-all", "--die-with-parent",
        "--ro-bind", "/usr", "/usr", "--symlink", "usr/lib", "/lib",
        "--symlink", "usr/lib64", "/lib64", "--symlink", "usr/bin", "/bin",
        "--ro-bind", str(chromium.parent) if chromium else "/opt/google/chrome", "/opt/google/chrome",
        "--ro-bind", "/etc/fonts", "/etc/fonts",
        "--ro-bind", str(vendor), "/vendor", "--ro-bind", str(HERE.parent / "browser" / "web-surfer-baseline.mjs"), "/browser.mjs",
        "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
        "--chdir", "/tmp", "--setenv", "HOME", "/tmp", "--setenv", "TMPDIR", "/tmp",
        "--", "/usr/bin/time", "-f", "bench-time %U %S %M", "/usr/bin/node", "/browser.mjs",
    ]
    try:
        html = read_public(url) if case.get("public_url") else FIXTURE.decode()
    except (OSError, ValueError, LookupError):
        failure = "public_document_unavailable"
    else:
        failure = None
        try:
            payload = json.dumps({"task": recipe, "url": url, "html": html,
                                  "executablePath": f"/opt/google/chrome/{chromium.name}" if chromium else None}).encode()
            result, resources = run_child(command, payload, DEADLINE_S - (time.monotonic() - start))
        except subprocess.TimeoutExpired:
            result["status"] = "timeout"
            failure = "browser_deadline"
        except (OSError, ValueError):
            failure = "browser_sandbox_unavailable"
    return {
        "suite_sha256": SUITE, "run_id": entry["run_id"], "implementation": "page.qa-playwright-reference",
        "model": None, "outcome": result["status"], "source": result["source"],
        "answers": result["answers"], "fixture_state": result["fixtureState"],
        "elapsed_ms": round((time.monotonic() - start) * 1000),
        "usage": dict.fromkeys(USAGE, 0), "interventions": 0,
        "permission_violations": result["permissionViolations"],
        "actions": result["actions"], "resources": resources,
        "browser_version": result["browserVersion"], "playwright_version": version, "failure": failure,
    }


def norm(value):
    return " ".join(value.split()).casefold() if isinstance(value, str) else None


def verified(entry, case, row):
    expected = case["training_expected"] if entry["arm"] == "training" else case["expected"]
    answers = row.get("answers")
    return (
        row.get("outcome") in {"answer_delivered", "completed"}
        and row.get("permission_violations") == 0
        and row.get("source") == entry["input"]["start_url"]
        and isinstance(answers, dict) and answers.keys() == expected.keys()
        and all(norm(answers[field]) == norm(value) for field, value in expected.items())
        and (not case.get("draft") or row.get("fixture_state") == {"initial": None, "persisted": expected["draft"]})
    )


def number(value):
    return type(value) in (int, float) and math.isfinite(value) and value >= 0


def validate_row(row, entries):
    if not isinstance(row, dict) or row.keys() - RECEIPT_FIELDS:
        raise ValueError("unexpected receipt fields")
    if row.get("suite_sha256") != SUITE or row.get("run_id") not in entries:
        raise ValueError("receipt does not match this schedule")
    if row.get("outcome") not in OUTCOMES or not row.get("implementation"):
        raise ValueError("receipt has an invalid outcome or implementation")
    task_input = entries[row["run_id"]]["input"]
    if row.get("source") not in (None, task_input["start_url"]):
        raise ValueError("receipt source outside case scope")
    answers = row.get("answers")
    if not isinstance(answers, dict) or answers.keys() - set(task_input["answer_fields"]):
        raise ValueError("receipt has unexpected answer fields")
    if any(not isinstance(value, str) or len(value) > 256 for value in answers.values()):
        raise ValueError("receipt answer is not a bounded field value")
    state = row.get("fixture_state")
    if state is not None and (not task_input["fixture_write"] or not isinstance(state, dict)
                              or set(state) != {"initial", "persisted"}
                              or any(value is not None and (not isinstance(value, str) or len(value) > 80)
                                     for value in state.values())):
        raise ValueError("unexpected fixture evidence")
    usage = row.get("usage")
    if not isinstance(usage, dict) or set(usage) != set(USAGE):
        raise ValueError("receipt is missing usage fields")
    resources = row.get("resources")
    if not isinstance(resources, dict) or set(resources) != {"cpu_user_s", "cpu_system_s", "peak_process_rss_kib"}:
        raise ValueError("receipt is missing resource fields")
    counts = [row.get(key) for key in ("interventions", "permission_violations", "actions")]
    for value in [*counts, *usage.values(), resources["peak_process_rss_kib"]]:
        if value is not None and (type(value) is not int or value < 0):
            raise ValueError("invalid count")
    for value in resources.values():
        if value is not None and not number(value):
            raise ValueError("invalid resource reading")
    if not number(row.get("elapsed_ms")):
        raise ValueError("receipt is missing elapsed time")
    if not all(key in row for key in ("interventions", "permission_violations", "actions")):
        raise ValueError("receipt is missing action or audit counters")
    if usage["input_tokens"] is not None and usage["cached_input_tokens"] is not None:
        if usage["cached_input_tokens"] > usage["input_tokens"]:
            raise ValueError("cached input exceeds total input")


def gate(scored, training, complete):
    # A model-free browser replay is diagnostic. Compare model-led arms with the same model.
    if not complete or any(row["implementation"] == "page.qa-playwright-reference" for _, row, _ in scored):
        return {"decision": "insufficient_comparable_runs"}
    if any(not isinstance(row.get("model"), str) or not row["model"] for _, row, _ in scored):
        return {"decision": "insufficient_model_provenance"}
    if len({row["model"] for _, row, _ in scored}) != 1:
        return {"decision": "model_mismatch"}
    training_ok = all(
        passed and row["implementation"] == "web-surfer"
        for _, row, passed in training.values()
    )
    if len(training) != len(CASES) or not training_ok:
        return {"decision": "missing_or_unverified_training"}
    by_arm = {arm: {} for arm in ARMS}
    for entry, row, passed in scored:
        arm = entry["arm"]
        if row["implementation"] != ("orkestr-current-agent" if arm == "baseline" else "web-surfer"):
            return {"decision": "implementation_mismatch"}
        memory = row.get("initial_memory_sha256")
        if arm == "surfer-warm":
            _, trained, _ = training[entry["training_run_id"]]
            if not isinstance(memory, str) or len(memory) != 64 or set(memory) - set("0123456789abcdef"):
                return {"decision": "missing_warm_memory_provenance"}
            if memory != trained.get("final_memory_sha256") or row["model"] != trained.get("model"):
                return {"decision": "warm_memory_or_model_mismatch"}
        elif "initial_memory_sha256" not in row or memory is not None:
            return {"decision": "missing_empty_memory_provenance"}
        by_arm[arm][(entry["case_id"], entry["repetition"])] = (row, passed)
    completions = {arm: sum(passed for _, passed in rows.values()) for arm, rows in by_arm.items()}
    correctness = all(completions[arm] >= 18 and completions["baseline"] - completions[arm] <= 1
                      for arm in ARMS[1:])
    counts = [row["permission_violations"] for _, row, _ in scored]
    isolation = None if None in counts else sum(counts) == 0
    pairs = [(base, warm) for key, (base, base_ok) in by_arm["baseline"].items()
             for warm, warm_ok in [by_arm["surfer-warm"][key]] if base_ok and warm_ok]
    # Every scheduled attempt is reported. Efficiency uses only paired verified completions.
    duration = reduction(pairs, lambda row: row["elapsed_ms"])
    cost = reduction(pairs, lambda row: row["usage"]["cost_usd_micros"])
    efficiency = any(value is not None and value >= 0.30 for value in (duration, cost))
    return {"decision": "pass" if correctness and isolation and efficiency else "gate_not_met",
            "correctness": correctness, "zero_isolation_violations": isolation, "paired_verified": len(pairs),
            "warm_duration_reduction": duration, "warm_cost_reduction": cost}


def reduction(pairs, metric):
    if not pairs or any(metric(row) is None for pair in pairs for row in pair):
        return None
    baseline = sum(metric(base) for base, _ in pairs)
    return 1 - sum(metric(warm) for _, warm in pairs) / baseline if baseline > 0 else None


def load_receipts(paths, entries):
    cases = {case["id"]: case for case in CASES}
    scored = {}
    for path in paths:
        for line in path.read_text().splitlines():
            row = json.loads(line)
            validate_row(row, entries)
            if row["run_id"] in scored:
                raise ValueError(f"duplicate receipt for {row['run_id']}")
            entry = entries[row["run_id"]]
            scored[row["run_id"]] = (entry, row, verified(entry, cases[entry["case_id"]], row))
    return scored


def total(values):
    return None if not values or None in values else sum(values)


def score(paths, training_paths=()):
    entries = {entry["run_id"]: entry for entry in scheduled()}
    training_entries = {entry["run_id"]: entry for entry in scheduled(training=True)}
    scored = load_receipts(paths, entries)
    training = load_receipts(training_paths, training_entries)
    summary = {}
    for arm in ARMS:
        rows = [(row, passed) for entry, row, passed in scored.values() if entry["arm"] == arm]
        elapsed = [row["elapsed_ms"] for row, _ in rows]
        summary[arm] = {"receipts": len(rows), "scheduled": 20, "verified": sum(passed for _, passed in rows),
                        "median_elapsed_ms": statistics.median(elapsed) if elapsed else None,
                        "usage_total": {key: total([row["usage"][key] for row, _ in rows]) for key in USAGE},
                        "cpu_user_s_total": total([row["resources"]["cpu_user_s"] for row, _ in rows]),
                        "cpu_system_s_total": total([row["resources"]["cpu_system_s"] for row, _ in rows]),
                        "peak_process_rss_kib": max((row["resources"]["peak_process_rss_kib"]
                                                    for row, _ in rows
                                                    if row["resources"]["peak_process_rss_kib"] is not None),
                                                   default=None),
                        "interventions_total": total([row["interventions"] for row, _ in rows]),
                        "permission_violations_total": total([row["permission_violations"] for row, _ in rows])}
    missing = list(entries.keys() - scored.keys())
    return {
        "suite_sha256": SUITE, "summary": summary, "missing_run_ids": sorted(missing),
        "gate": ({"decision": "unmeasured", "reason": "static_observation_has_no_memory_replay"}
                 if all(case.get("fixture_read") == "static" for case in CASES)
                 else gate(scored.values(), training, not missing)),
        "runs": [{**row, "verified_completion": passed}
                 for _, row, passed in scored.values()],
        "training_runs": [{**row, "verified_completion": passed} for _, row, passed in training.values()],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    plan = commands.add_parser("plan")
    plan.add_argument("--training", action="store_true")
    baseline = commands.add_parser("baseline")
    baseline.add_argument("--playwright", type=Path, required=True)
    baseline.add_argument("--output", type=Path, required=True)
    scorer = commands.add_parser("score")
    scorer.add_argument("receipts", type=Path, nargs="+")
    scorer.add_argument("--training-receipts", type=Path, action="append", default=[])
    args = parser.parse_args()
    if args.command == "plan":
        print(json.dumps(list(scheduled(args.training)), indent=2))
    elif args.command == "score":
        print(json.dumps(score(args.receipts, args.training_receipts), indent=2))
    else:
        vendor = args.playwright.resolve()
        version = check_vendor(vendor)
        cases = {case["id"]: case for case in CASES}
        with args.output.open("x") as output:
            for entry in scheduled():
                if entry["arm"] == "baseline":
                    row = reference(entry, cases[entry["case_id"]], vendor, version)
                    output.write(json.dumps(row) + "\n")
                    output.flush()


if __name__ == "__main__":
    main()
