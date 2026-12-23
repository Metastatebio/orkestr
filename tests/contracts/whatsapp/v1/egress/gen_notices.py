"""Generate (or check) notices.json from the pinned Python adapter.

The fixture records the adapter's notice texts: every template in every
language, language detection and the chat memory, `localize`, `refusal`, the
exported text of the real `Ledger.refuse` on a temporary ledger, and the
continuation notices of the real `Ledger.continue_notice`. Rust Core's
`whatsapp::egress::notices` must reproduce every case byte for byte.

Run with `PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B gen_notices.py [--check]`.
`--adapter-root DIR` reads an installed adapter release (read-only) instead of
this checkout's `compat/v1_runtime`.
"""
import argparse
import ast
import contextlib
import io
import json
import os
from pathlib import Path
import re
import sqlite3
import sys
import tempfile
import types

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--adapter-root", type=Path)
parser.add_argument("--tmp-dir", type=Path, help="parent directory for the temporary ledgers")
parser.add_argument("--check", action="store_true", help="fail if notices.json differs")
args = parser.parse_args()
sys.dont_write_bytecode = True
root = Path(__file__).resolve().parents[5]
if args.adapter_root is None:
    namespace = types.ModuleType("v2")
    namespace.__path__ = [str(root)]
    sys.modules["v2"] = namespace
    source_dir = root / "compat" / "v1_runtime"
else:
    sys.path.insert(0, str(args.adapter_root.resolve()))
    source_dir = args.adapter_root.resolve() / "v2" / "compat" / "v1_runtime"

from v2.compat.v1_runtime import notices, worker  # noqa: E402
from v2.compat.v1_runtime.ledger import WITHHELD_REASONS, Ledger  # noqa: E402
sys.path.insert(0, str(Path(__file__).resolve().parent))
import core_wording  # noqa: E402

core_wording.apply()

FIXTURE = Path(__file__).with_name("notices.json")
PLACEHOLDER = re.compile(r"%\((\w+)\)([sd])")


def model_recovery_texts():
    """The hard-coded English model-recovery format strings, read from source."""
    tree = ast.parse((source_dir / "model_recovery.py").read_text())
    found = {}
    for function in (n for n in tree.body if isinstance(n, ast.FunctionDef)):
        for node in ast.walk(function):
            if function.name == "finish" and isinstance(node, ast.Dict):
                for key, value in zip(node.keys, node.values):
                    if isinstance(key, ast.Constant) and key.value == "text":
                        found["model_unavailable"] = value.left.value
            if (function.name == "retry" and isinstance(node, ast.Call)
                    and getattr(node.func, "attr", None) == "continue_notice"):
                found["model_recovery"] = node.args[1].left.value
    assert set(found) == {"model_unavailable", "model_recovery"}, found
    return found


RECOVERY = model_recovery_texts()


def tables():
    for key, table in notices.TEMPLATES.items():
        assert set(table) == set(notices.LANGUAGES), key
        for text in table.values():
            # Only %(name)s and %(name)d occur; the Rust formatter supports exactly these.
            assert "%" not in PLACEHOLDER.sub("", text), (key, text)
    return {
        "languages": list(notices.LANGUAGES),
        "recent": notices.RECENT,
        "chat_roles": list(notices.CHAT_ROLES),
        "templates": notices.TEMPLATES,
        "template_order": list(notices.TEMPLATES),
        "words": {lang: sorted(words) for lang, words in notices.WORDS.items()},
        "letters": notices.LETTERS,
        "withheld_reasons": list(WITHHELD_REASONS),
        "silent_final_acknowledgement": notices.SILENT_FINAL_ACKNOWLEDGEMENT,
        "continue_notices": {"continue": worker.CONTINUE_NOTICE, "release_continue": worker.RELEASE_NOTICE,
                             "server_continue": worker.SERVER_NOTICE},
        "model_recovery": RECOVERY,
    }


# Two value sets per placeholder: plain ASCII, and non-ASCII with an int in a
# `%s` slot or a negative int. Set two also carries an unused extra key.
VALUES = (
    {"cause": " (stopped by a model-capacity error)", "label": "Daily report", "minutes": 17, "attempts": 4,
     "count": 3, "model": "gpt-x.2", "files": "report.pdf", "owner": "Can"},
    {"cause": " (zaman aşımı — Straße ✓ 🚀)", "label": 42, "minutes": -5, "attempts": 0, "count": 1,
     "model": "claude-ü", "files": "rapor.pdf, Übersicht.xlsx", "owner": "Ayşe Öz",
     "unused": "ignored"},
)


def render_cases():
    cases = []
    for key, table in notices.TEMPLATES.items():
        names = sorted({name for text in table.values() for name, _ in PLACEHOLDER.findall(text)})
        for index, pool in enumerate(VALUES):
            values = {name: pool[name] for name in names}
            if index:
                values["unused"] = pool["unused"]
            if key == "connected_assistant_reply_header" and index == 0:
                values["label"] = " (Ayşe)"
            for lang in notices.LANGUAGES:
                cases.append({"lang": lang, "template": key, "values": values,
                              "text": notices.render(lang, key, **values)})
    return cases


DETECT = [
    "Hello, can you please check the report for me?",
    "Thanks! That is what I wanted.",
    "ok",
    "OK THANKS",
    "Why is this not working?",
    "Merhaba, bu raporu kontrol eder misin?",
    "Teşekkürler abi, çok güzel olmuş.",
    "Şimdi değil, sonra bak lütfen.",
    "ığüşöç",
    "İstanbul'a gidiyorum",
    "BİR ŞEY YOK",
    "Tamam",
    "Kannst du mir bitte den Bericht schicken?",
    "Danke, das ist sehr gut.",
    "Straße",
    "Ärger",
    "Mädchen",
    "STRASSE und so",
    "I think das ist gut",
    "Please bitte lütfen",
    "the und ve",
    "was was was",
    "Thank you, danke, teşekkürler",
    "ja ja ja the",
    "ja ja the the",
    "ja ja ja the the",
    "",
    "   \n\t ",
    "\x1c\x1d\x1e\x1f",
    "\U0001f44d",
    "danke gut \U0001f64f",
    "\U0001f64f danke \U0001f64f schön",
    "123 456",
    "the2and3is",
    "the_and",
    "isn't it",
    "isn't it the",
    "bir²ve",
    "bir٣ve",
    "birⒶve",
    "biŕ ve",
    "café und ich",
    "Bİr ve",
    "ıı",
    "ß",
    "ẞ",
    "Ä Ö Ü",
    "çok çok",
    "für dich",
    "ich bin müde, aber Straße",
    "Ok, das ist the plan",
    "Abi this is çok önemli",
    "ﬁne the and",
    "ΟΔΟΣ the and",
    "ｔｈｅ ａｎｄ",
    "THE AND",
    "I I",
    "İ İ",
    "the​and",
    "the and",
    "नमस्ते the and",
    "theʰand",
    "theⅫand",
    "ǅe the and",
    "vė biṙ da",
    "ğ̆ ğ",
    "Merhaba! Bugün saat 15:00'te toplantı var mı?",
    "Kannst du das bis morgen machen? Danke!",
    "Could you send me the file when you have a minute?",
    "[WhatsApp: Team] the and is",
]


def detect_cases():
    return [{"text": text, "lang": notices.detect(text)} for text in DETECT]


def memory_db(recent=None):
    db = sqlite3.connect(":memory:")
    db.execute("CREATE TABLE ledger_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
    if recent is not None:
        db.execute("INSERT INTO ledger_meta VALUES (?,?)", (notices.META_KEY, json.dumps(recent)))
    return db


CHAT_LANGUAGE = [
    [], ["tr"], ["en", "tr"], ["tr", "en"], ["de", "de", "tr"], ["tr", "de", "tr", "de"], ["en", "tr", "de"],
    ["de", "en", "tr", "en", "tr"], ["tr", "tr", "tr", "en", "en", "en", "de", "de"],
    ["de", "de", "de", "tr", "tr", "en", "en", "en"], ["en"], ["de", "tr", "en"],
]


def chat_language_cases():
    return [{"recent": recent, "lang": notices.chat_language(memory_db(recent))} for recent in CHAT_LANGUAGE]


REMEMBER = [
    ["Danke, das ist gut", "ok", "Merhaba, bu nasıl?", "the and is"],
    ["Teşekkürler abi", "Straße", "ich bin da", "please do it", "çok iyi", "was was", "Hello you",
     "und ich", "evet tamam", "Mädchen", "ğğ"],
    ["", "\U0001f44d", "ok", "Tamam"],
]


def remember_cases():
    cases = []
    for texts in REMEMBER:
        db = memory_db()
        steps = []
        for text in texts:
            notices.remember(db, text)
            steps.append({"text": text, "recent": notices._recent(db), "lang": notices.chat_language(db)})
        cases.append({"steps": steps})
    return cases


def chat_role_cases():
    cases = []
    for role in (None, "owner", "member", "v1_owner", "v1_external", "v1_agent", "assistant", "timer"):
        db = memory_db()
        notices.remember(db, "Danke, das ist gut", role)
        cases.append({"role": role, "remembered": notices._recent(db) == ["de"]})
    return cases


LANGUAGE_FOR = [
    ("Danke, das ist gut", None, ["tr", "tr"]),
    ("Danke, das ist gut", "timer", ["tr", "tr"]),
    ("ok", None, ["tr", "tr"]),
    ("ok", None, []),
    (None, None, ["de"]),
    ("", None, ["de", "tr"]),
    ("Merhaba, bu nasıl?", "v1_local", ["en"]),
    ("Merhaba, bu nasıl?", None, ["en", "de"]),
    ("the and is", "timer", []),
    ("was was", None, ["de", "en"]),
]


def language_for_cases():
    cases = []
    for text, origin, recent in LANGUAGE_FOR:
        data = {"text": text, "origin": origin}
        cases.append({"text": text, "origin": origin, "recent": recent,
                      "lang": notices.language_for(memory_db(recent), data)})
    return cases


def localize_cases():
    texts = [table["en"] for table in notices.TEMPLATES.values()]
    texts += [notices.TEMPLATES["failure"]["tr"], notices.TEMPLATES["continue"]["de"],
              notices.TEMPLATES["continue"]["en"] + " ", " " + notices.TEMPLATES["steer_unknown"]["en"],
              notices.TEMPLATES["release_continue"]["en"].upper(), "Hello there", "", "Noted.",
              RECOVERY["model_unavailable"] % "gpt-x.2", "100% done"]
    return [{"lang": lang, "text": text, "result": notices.localize(lang, text)}
            for text in texts for lang in notices.LANGUAGES]


def refusal_cases():
    causes = [" (stopped by a model-capacity error)", " (Zeitüberschreitung — ✓)", ""]
    return [{"lang": lang, "cause": cause, "technical": technical,
             "text": notices.refusal(lang, cause, technical)}
            for cause in causes for technical in (True, False) for lang in notices.LANGUAGES]


EN, TR, DE = "Hello, can you please do this?", "Merhaba, bunu yapar mısın?", "Kannst du das bitte machen?"
AMBIGUOUS = "ok"
LONG_REASON = "deep_run_failed:" + "ğüş✓" * 60
STEER_UNKNOWN = notices.TEMPLATES["steer_unknown"]["en"]
STEER_QUEUED = notices.TEMPLATES["steer_queued"]["en"]
POLICY = {"text": notices.render("en", "policy", model="gpt-x.2"), "template": "policy",
          "values": {"model": "gpt-x.2"}, "model": "gpt-x.2", "provider": "codex"}

# Each case: the refused input's facts as `Ledger.refuse` reads them. `recent`
# is the chat language memory at refuse time; `model_capacity` records the
# failure_cause marker for the input's own run.
REFUSE = [
    dict(name="member_plain", reason="window_refused", text=EN, role="member"),
    dict(name="owner_technical_tr", reason="upstream_refused:422", text=TR, role="owner"),
    dict(name="roleless_owner_only_de", reason="window_setup_failed", text=DE, owner_only=True),
    dict(name="release_unanswered_owner_de", reason="release_unanswered", text=DE, role="owner", owner_only=True),
    dict(name="release_unanswered_member", reason="release_unanswered", text=EN, role="member"),
    dict(name="roleless_shared_chat", reason="window_refused", text=AMBIGUOUS, recent=["de", "tr", "de"]),
    dict(name="v1_external_short", reason="intake_receipt", text=TR, role="v1_external"),
    dict(name="v1_owner_technical", reason="intake_receipt", text=EN, role="v1_owner"),
    dict(name="withheld_reason_owner", reason="execution_requires_review", text=DE, role="owner"),
    dict(name="withheld_retry_member", reason="deep_run_cancelled", text=EN, role="member",
         retry_withheld="run_started"),
    dict(name="withheld_continued_owner_chat_tr", reason="deep_run_cancelled", text=AMBIGUOUS, role="owner",
         continued={"cause": "deadline"}, recent=["tr", "en", "tr"]),
    dict(name="withheld_reason_member", reason="continuation_provider_changed", text=TR, role="member"),
    dict(name="timer_failure_de", reason="deep_run_failed:provider", text="Scheduled timer: Rapor",
         origin="timer", timer_label="Günlük rapor 🌅", recent=["de"]),
    dict(name="timer_interrupted_default_label", reason="window_ended_without_deep", text="Scheduled timer",
         origin="timer", retry_withheld="run_started", recent=["en", "tr", "tr"]),
    dict(name="timer_empty_label", reason="window_refused", text=DE, origin="timer", timer_label="",
         recent=[]),
    dict(name="timer_post_generic", reason="window_refused", text="post", origin="timer", post=True,
         timer_label="Post", recent=["tr"]),
    dict(name="timer_digest_withheld", reason="window_refused", text="Scheduled digest", origin="timer",
         digest=True, retry_withheld="run_exists", recent=["de", "de"]),
    dict(name="setup_exhausted_member", reason="window_setup_failed", text=TR, role="member",
         exhausted={"minutes": 9, "attempts": 5}),
    dict(name="setup_exhausted_withheld_owner", reason="window_setup_failed", text=EN, role="owner",
         continued={"cause": "release"}, exhausted={"minutes": 3, "attempts": 4}),
    dict(name="setup_exhausted_timer", reason="window_setup_failed", text="Scheduled timer: x",
         origin="timer", timer_label="Weekly", exhausted={"minutes": 12, "attempts": 5}, recent=["en"]),
    dict(name="steered_and_carried_owner", reason="deep_run_failed:provider", text=EN, role="owner",
         steered=2, carried=1),
    dict(name="carried_only_member_tr", reason="window_refused", text=TR, role="member", carried=1),
    dict(name="steered_setup_de", reason="window_setup_failed", text=DE, role="member", steered=1,
         exhausted={"minutes": 1, "attempts": 5}),
    dict(name="notice_stopped_after_answer", reason="answered_by_progress", text=EN, role="owner",
         notice={"template": "stopped_after_answer"}, steered=1),
    dict(name="notice_policy_de", reason="provider_policy_refusal", text=DE, role="member", notice=POLICY),
    dict(name="notice_policy_timer_tr", reason="provider_policy_refusal", text="Scheduled timer: x",
         origin="timer", timer_label="x", notice=POLICY, recent=["tr"]),
    dict(name="notice_steer_unknown_tr", reason="steer_delivery_unknown", text=TR, role="owner",
         notice={"text": STEER_UNKNOWN}),
    dict(name="notice_steer_queued_de", reason="steer_queued_unretired", text=DE, role="owner",
         notice={"text": STEER_QUEUED}),
    dict(name="notice_steer_unknown_en", reason="steer_hold_expired", text=EN, role="owner",
         notice={"text": STEER_UNKNOWN}, steered=2),
    dict(name="notice_model_unavailable_tr", reason="model_unavailable:gpt-x.2", text=TR, role="member",
         notice={"text": RECOVERY["model_unavailable"] % "gpt-x.2"}, alert_model="gpt-x.2", steered=2),
    dict(name="notice_unknown_template_text", reason="window_refused", text=DE, role="owner",
         notice={"template": "no_such_template", "text": "Plain words, kept as they are."}),
    dict(name="notice_template_values", reason="window_refused", text=TR, role="owner",
         notice={"template": "activity_missing", "values": {"minutes": 31}}),
    dict(name="capacity_owner_tr", reason="deep_run_failed:provider", text=TR, role="owner",
         model_capacity=True),
    dict(name="capacity_non_deep_reason", reason="window_refused", text=EN, role="owner",
         model_capacity=True),
    dict(name="capacity_timer_de", reason="deep_run_cancelled", text="Scheduled timer: y", origin="timer",
         timer_label="Abend", model_capacity=True, recent=["de"]),
    dict(name="capacity_withheld_owner_en", reason="deep_run_cancelled", text=EN, role="owner",
         model_capacity=True, retry_withheld="hold_unknown"),
    dict(name="capacity_member_short", reason="deep_run_failed:provider", text=DE, role="member",
         model_capacity=True),
    dict(name="long_reason_truncated", reason=LONG_REASON, text=EN, role="owner"),
    dict(name="empty_reason", reason="", text=DE, role="owner"),
    dict(name="own_text_beats_chat", reason="window_refused", text=DE, role="owner", recent=["tr", "tr", "tr"]),
    dict(name="timer_text_ignored", reason="window_refused", text=DE, origin="timer", timer_label="T",
         recent=["en", "tr"]),
]


def refuse_cases(tmp):
    cases = []
    for index, spec in enumerate(REFUSE):
        spec = dict(spec)
        path = Path(tmp) / ("ledger-%02d.sqlite3" % index)
        ledger = Ledger(path, {"test_scope": "notices"}, max_outstanding=8)
        ledger.owner_only = bool(spec.get("owner_only"))
        role = spec.get("role")
        author = {"role": role, "id": "author-%d" % index, "label": "Author"} if role else None
        body = {"publicMessageId": "input-%d" % index, "publicThreadId": "thread", "chatId": "chat",
                "accountId": "account", "text": spec["text"]}
        data, _ = ledger.enqueue(body, author=author)
        with ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            db.execute("DELETE FROM ledger_meta WHERE key=?", (notices.META_KEY,))
            if spec.get("recent"):
                db.execute("INSERT INTO ledger_meta VALUES (?,?)", (notices.META_KEY, json.dumps(spec["recent"])))
        if spec.get("origin"):
            data["origin"] = spec["origin"]
        if "timer_label" in spec:
            data["timer"] = {"label": spec["timer_label"]}
        if spec.get("post"):
            data["post"] = {"post_id": "post-%d" % index}
        if spec.get("digest"):
            data["digest"] = {"id": "digest-%d" % index}
        for key in ("retry_withheld", "continued"):
            if spec.get(key):
                data[key] = spec[key]
        if spec.get("steered"):
            data["steered"] = ["steered-%d" % n for n in range(spec["steered"])]
        if spec.get("carried"):
            data["held_carry"] = {"inputs": ["carried-%d" % n for n in range(spec["carried"])]}
        if spec.get("exhausted"):
            data["setup_retries_exhausted"] = spec["exhausted"]
        if spec.get("model_capacity"):
            data["deep_failure_cause"] = {"cause": "model_capacity", "run_id": "run-%d" % index}
        unscrubbed = []
        scrub = ledger.scrub

        def capture(message, scrub=scrub, unscrubbed=unscrubbed):
            unscrubbed.append(message.get("text"))
            return scrub(message)
        ledger.scrub = capture
        with contextlib.redirect_stderr(io.StringIO()):
            message = ledger.refuse(data, spec["reason"], notice=spec.get("notice"),
                                    alert_model=spec.get("alert_model"))
        # The fixture inputs carry no paths or attachment markers: scrubbing is a no-op.
        assert unscrubbed == [message["text"]], (spec["name"], unscrubbed, message["text"])
        cases.append({"name": spec.pop("name"), "input": spec, "lang": data["notice_language"],
                      "technical": ledger.technical_audience(data), "text": message["text"],
                      "refusal": message["refusal"]})
    return cases


CONTINUATIONS = [
    ("continue", None, AMBIGUOUS, ["tr"]),
    ("continue", None, AMBIGUOUS, ["de"]),
    ("continue", None, AMBIGUOUS, []),
    ("release_continue", None, DE, ["en"]),
    ("release_continue", None, TR, []),
    ("release_continue", None, EN, ["tr", "tr"]),
    ("server_continue", None, AMBIGUOUS, ["de", "tr", "de"]),
    ("server_continue", None, TR, ["de"]),
    ("server_continue", None, EN, []),
    ("model_recovery", ("gpt-x.2", "claude-y.1"), TR, ["tr"]),
    ("model_recovery", ("unknown", "gpt-x.3"), DE, []),
    ("model_recovery", ("gpt-x.2", "gpt-x.3"), EN, []),
]


def continuation_cases(tmp):
    constants = tables()["continue_notices"]
    cases = []
    for index, (kind, models, text, recent) in enumerate(CONTINUATIONS):
        ledger = Ledger(Path(tmp) / ("continue-%02d.sqlite3" % index), {"test_scope": "notices"})
        body = {"publicMessageId": "continue-%d" % index, "publicThreadId": "thread", "chatId": "chat",
                "accountId": "account", "text": text}
        data, _ = ledger.enqueue(body, author={"role": "owner", "id": "owner"})
        with ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            db.execute("DELETE FROM ledger_meta WHERE key=?", (notices.META_KEY,))
            if recent:
                db.execute("INSERT INTO ledger_meta VALUES (?,?)", (notices.META_KEY, json.dumps(recent)))
        english = RECOVERY["model_recovery"] % models if models else constants[kind]
        message = ledger.continue_notice(data, english)
        case = {"kind": kind, "text": text, "recent": recent, "lang": notices.language_for(memory_db(recent), data),
                "result": message["text"]}
        if models:
            case.update(rejected=models[0], target=models[1])
        cases.append(case)
    return cases


def model_unavailable_cases():
    return [{"model": model, "text": RECOVERY["model_unavailable"] % model}
            for model in ("gpt-x.2", "unknown", "claude-opus-5")]


def generate():
    tmp_parent = args.tmp_dir
    if tmp_parent is not None:
        tmp_parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=tmp_parent) as tmp:
        refuse, continuation = refuse_cases(tmp), continuation_cases(tmp)
    fixture = {
        "tables": tables(),
        "render": render_cases(),
        "detect": detect_cases(),
        "chat_language": chat_language_cases(),
        "remember": remember_cases(),
        "chat_roles": chat_role_cases(),
        "language_for": language_for_cases(),
        "localize": localize_cases(),
        "refusal": refusal_cases(),
        "refuse": refuse,
        "continuation": continuation,
        "model_unavailable": model_unavailable_cases(),
    }
    return json.dumps(fixture, sort_keys=True, indent=1, ensure_ascii=False) + "\n"


def main():
    text = generate()
    if args.check:
        current = FIXTURE.read_bytes() if FIXTURE.exists() else b""
        if current != text.encode():
            print("notices.json is stale: regenerate with gen_notices.py", file=sys.stderr)
            return 1
        return 0
    temporary = FIXTURE.with_name(FIXTURE.name + ".tmp")
    temporary.write_text(text)
    os.replace(temporary, FIXTURE)
    return 0


if __name__ == "__main__":
    sys.exit(main())
