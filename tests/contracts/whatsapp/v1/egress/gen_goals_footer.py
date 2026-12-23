"""Freeze the adapter's goals footer line for Core's byte parity tests.

Runs the real `goals_footer.compose` over goals summaries with the rewrite
`goals_footer.append_final` uses: the ledger's text scrub (attachment markers
out, then local paths rewritten in shared chats or local links neutralised in
every chat). `--check` fails when the committed fixture no longer matches the
adapter. Run with `PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B`.
"""
import argparse
import json
from pathlib import Path
import sys
import types

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--adapter-root", type=Path, help="installed release root holding v2/compat/v1_runtime")
parser.add_argument("--check", action="store_true")
args = parser.parse_args()
root = Path(__file__).resolve().parents[5]
if args.adapter_root is None:
    namespace = types.ModuleType("v2")
    namespace.__path__ = [str(root)]
    sys.modules["v2"] = namespace
else:
    sys.path.insert(0, str(args.adapter_root.resolve()))

from v2.compat.v1_runtime import goals_footer  # noqa: E402
from v2.compat.v1_runtime.ledger import Ledger  # noqa: E402

FIXTURE = Path(__file__).with_name("goals_footer.json")
BASELINE = json.loads(Path(__file__).parents[1].joinpath("rendering-baseline.json").read_text(encoding="utf-8"))


def main_goal(title, n=1):
    return {"n": n, "title": title}


SUMMARIES = [
    ("full", {"main_goal": main_goal("Publish the draft"), "extra_goals": 2, "open_tasks": 4,
              "open_decisions": 1}),
    ("empty", {}),
    ("all_zero", {"main_goal": None, "extra_goals": 0, "open_tasks": 0, "open_decisions": 0}),
    ("open_only", {"open_tasks": 1, "open_decisions": 2}),
    ("one_goal_one_task", {"main_goal": main_goal("Ship"), "extra_goals": 1, "open_tasks": 1,
                           "open_decisions": 0}),
    ("decisions_only", {"main_goal": None, "extra_goals": 3, "open_tasks": 0, "open_decisions": 1}),
    ("core_footer_fields", {"main_goal": {"n": 2, "title": "Hire", "progress_text": "1 of 3"},
                            "extra_goals": 0, "open_decisions": 2, "decision_refs": ["R-1", "R-2"],
                            "open_tasks": 0}),
    ("long_title_newline", {"main_goal": main_goal(" " + "x" * 60 + "\nextra"), "extra_goals": 1}),
    ("title_55", {"main_goal": main_goal("y" * 55)}),
    ("title_56", {"main_goal": main_goal("y" * 56)}),
    ("title_trailing_space_cut", {"main_goal": main_goal("a" * 53 + " " + "b" * 10)}),
    ("blank_title", {"main_goal": main_goal("   \n\t "), "extra_goals": 2}),
    ("markup", {"main_goal": main_goal("*Bold* _it_ ~st~ `code` [x] > @me"), "open_tasks": 2}),
    ("controls_and_emoji", {"main_goal": main_goal("Tab\there​zero \U0001f680 Grüße⁦"),
                            "open_decisions": 1}),
    ("markdown_local_link", {"main_goal": main_goal("[Plan](/tmp/plan%0A%2Aabc.pdf)⁦")}),
    ("bare_local_path", {"main_goal": main_goal("Review /home/synthetic/private.txt"),
                         "extra_goals": 0, "open_tasks": 0, "open_decisions": 0}),
    ("big_numbers", {"main_goal": main_goal("z" * 70, n=4294967295), "extra_goals": 123456789,
                     "open_tasks": 987654321, "open_decisions": 1000000}),
    ("max_counts", {"main_goal": main_goal("w" * 80, n=4294967295), "extra_goals": 18446744073709551615,
                    "open_tasks": 18446744073709551615, "open_decisions": 18446744073709551615}),
    ("baseline_goal_summary", BASELINE["adapter"]["goal_summary"]),
    ("baseline_path_goal_summary", BASELINE["adapter"]["path_goal_summary"]),
]


def scrub(scrub_paths):
    ledger = types.SimpleNamespace(scrub_paths=scrub_paths)
    return lambda text: Ledger.scrub(ledger, {"text": text})["text"]


def generate():
    cases = []
    for name, summary in SUMMARIES:
        for scrub_paths in (False, True):
            cases.append({"name": name, "summary": summary, "scrub_paths": scrub_paths,
                          "line": goals_footer.compose(summary, scrub(scrub_paths))})
    value = {"title_chars": goals_footer.TITLE_CHARS, "max_footer_chars": goals_footer.MAX_FOOTER_CHARS,
             "cases": cases}
    return json.dumps(value, sort_keys=True, indent=1, ensure_ascii=False) + "\n"


text = generate()
if args.check:
    if FIXTURE.read_text(encoding="utf-8") != text:
        sys.exit("goals_footer.json differs from the pinned adapter")
    print("goals_footer.json matches the pinned adapter")
else:
    FIXTURE.write_text(text, encoding="utf-8")
    print("wrote", FIXTURE)
