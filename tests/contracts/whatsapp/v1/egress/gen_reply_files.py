"""Freeze the pinned adapter's reply-file step for Core's parity tests.

Runs the real `reply_files.split` and `reply_files.prepare` on synthetic
replies with a stub worker (scripted agent attachment manifests, transient
and definite Core errors) and real delivery copies in a temporary export
directory, and records the chat text, the attachment descriptors, the
manifests read and whether the step raised. `--check` fails when the
committed fixture no longer matches the adapter. Run with
`PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B`.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile
import types
from unittest.mock import patch

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--adapter-root", type=Path, help="installed release root holding v2/compat/v1_runtime")
parser.add_argument("--check", action="store_true")
parser.add_argument("--tmp-dir", type=Path, default=None, help="parent directory for the export directory")
args = parser.parse_args()
root = Path(__file__).resolve().parents[5]
if args.adapter_root is None:
    namespace = types.ModuleType("v2")
    namespace.__path__ = [str(root)]
    sys.modules["v2"] = namespace
else:
    sys.path.insert(0, str(args.adapter_root.resolve()))

from v2.compat.v1_runtime import reply_files  # noqa: E402
from v2.compat.v1_runtime.rust_client import ClientError  # noqa: E402

FIXTURE = Path(__file__).with_name("reply_files.json")
CONVERSATION = "c0c0c0c0-0000-4000-8000-000000000001"
OTHER = "c0c0c0c0-0000-4000-8000-000000000002"
OWNER = "0a0a0a0a-0000-4000-8000-000000000001"
MIB = 1024 * 1024


def ident(n, kind="b"):
    return "%s%s%s%s-0000-4000-8000-%012d" % (kind, kind, kind, kind * 5, n)


def marker(manifest, reference, extra=""):
    return "[orkestr-attachment manifest=%s reference=%s%s]" % (manifest, reference, extra)


BYTES = {}


def ref(n, size=None, **fields):
    """A Core agent attachment reference. Its delivery-copy bytes are a short
    text, or `size` zero bytes (written as a sparse file)."""
    data = ("synthetic file %d\n" % n).encode() if size is None else b"\0" * size
    value = {"reference_id": ident(n, "e"), "message_id": None, "filename": "file-%d.txt" % n,
             "media_type": "text/plain", "byte_length": len(data), "sha256": hashlib.sha256(data).hexdigest(),
             "state": "available"}
    value.update(fields)
    BYTES[value["reference_id"]] = data
    return value


def manifest(n, refs, conversation=CONVERSATION, manifest_id=None):
    return {"schema_version": 1, "manifest_id": manifest_id or ident(n, "d"), "owner_id": OWNER,
            "conversation_id": conversation, "references": refs}


CASES = []


def case(name, text, manifests=None, exports=(), enabled=True, attachments=True):
    """`manifests`: id -> manifest | "not_found" | "transient"; `exports`:
    (reference, valid) delivery copies written before the step."""
    CASES.append({"name": name, "text": text, "manifests": manifests or {}, "enabled": enabled,
                  "attachments": attachments, "exports": list(exports)})


def build_cases():
    r1 = ref(1)
    r2 = ref(2)
    m1 = manifest(1, [r1, r2])
    a = marker(m1["manifest_id"], r1["reference_id"])
    b = marker(m1["manifest_id"], r2["reference_id"], ' name="second.txt"')
    case("no_markers", "Plain answer.\n\n\n\nStill plain.")
    case("inline_marker_kept", "See %s inline." % a, {m1["manifest_id"]: m1})
    case("nil_marker_unchanged", "Text\n%s\n" % marker(reply_files.NIL, r1["reference_id"]))
    case("nil_reference_unchanged", "Text\n%s" % marker(m1["manifest_id"], reply_files.NIL))
    case("one_file", "Here it is.\n\n\n\n%s\n\n\nDone.\n" % a, {m1["manifest_id"]: m1}, [(r1, True)])
    case("two_files_one_manifest_read", "Both:\n%s\n%s" % (a, b), {m1["manifest_id"]: m1},
         [(r1, True), (r2, True)])
    case("repeated_marker", "%s\n%s\nText" % (a, a), {m1["manifest_id"]: m1}, [(r1, True)])
    case("uppercase_ids", "%s\nText" % marker(m1["manifest_id"].upper(), r1["reference_id"].upper()),
         {m1["manifest_id"]: m1}, [(r1, True)])
    case("padded_marker_line", "Text\n \t%s \t\r\n" % marker(m1["manifest_id"], r1["reference_id"],
                                                         ' kind="file" name="" name="padded.txt"'),
         {m1["manifest_id"]: m1}, [(r1, True)])
    case("marker_trailing_text_kept", "Text\n%s x" % a, {m1["manifest_id"]: m1})
    case("marker_bad_separator_kept", "Text\n%s" % a.replace(" reference=", "  reference="))
    case("not_found_named", "Report:\n%s" % marker(ident(7, "d"), ident(7, "e"), ' name="report.pdf"'),
         {ident(7, "d"): "not_found"})
    case("not_found_unnamed", "Report:\n%s" % marker(ident(7, "d"), ident(7, "e")), {ident(7, "d"): "not_found"})
    case("name_too_long", "x\n%s" % marker(ident(7, "d"), ident(7, "e"), ' name="%s"' % ("n" * 121)),
         {ident(7, "d"): "not_found"})
    case("name_at_limit", "x\n%s" % marker(ident(7, "d"), ident(7, "e"), ' name="%s"' % ("ü" * 120)),
         {ident(7, "d"): "not_found"})
    case("only_markers_not_found", marker(ident(7, "d"), ident(7, "e"), ' name=" "'), {ident(7, "d"): "not_found"})
    other = manifest(3, [r1], conversation=OTHER)
    case("other_conversation", "x\n%s" % marker(other["manifest_id"], r1["reference_id"], ' name="m.txt"'),
         {other["manifest_id"]: other}, [(r1, True)])
    moved = manifest(4, [r1], manifest_id=ident(5, "d"))
    case("manifest_id_mismatch", "x\n%s" % marker(ident(4, "d"), r1["reference_id"]), {ident(4, "d"): moved},
         [(r1, True)])
    case("reference_missing", "x\n%s" % marker(m1["manifest_id"], ident(9, "e"), ' name="gone.txt"'),
         {m1["manifest_id"]: m1})
    removed = ref(10, state="removed")
    bad_name = ref(11, filename="a/b.txt")
    empty = ref(12, size=0)
    upper = ref(13)
    upper["sha256"] = upper["sha256"].upper()
    blank_name = ref(14, filename=" ")
    huge = ref(15, size=65 * MIB)
    long_name = ref(16, filename="l" * 256)
    m2 = manifest(2, [removed, bad_name, empty, upper, blank_name, huge, long_name])
    for key, item in (("removed", removed), ("bad_name", bad_name), ("empty", empty), ("upper_digest", upper),
                      ("too_large", huge), ("long_name", long_name)):
        case("reference_%s" % key, "x\n%s" % marker(m2["manifest_id"], item["reference_id"]),
             {m2["manifest_id"]: m2})
    case("blank_filename_missing_copy", "x\n%s" % marker(m2["manifest_id"], blank_name["reference_id"]),
         {m2["manifest_id"]: m2})
    case("blank_filename_sent", "x\n%s" % marker(m2["manifest_id"], blank_name["reference_id"]),
         {m2["manifest_id"]: m2}, [(blank_name, True)])
    big_a = ref(20, size=40 * MIB)
    big_b = ref(21, size=30 * MIB)
    m3 = manifest(6, [big_a, big_b])
    case("total_over_limit", "Big:\n%s\n%s" % (marker(m3["manifest_id"], big_a["reference_id"]),
                                               marker(m3["manifest_id"], big_b["reference_id"])),
         {m3["manifest_id"]: m3}, [(big_a, True)])
    case("copy_missing", "x\n%s" % a, {m1["manifest_id"]: m1})
    case("copy_wrong_bytes", "x\n%s" % a, {m1["manifest_id"]: m1}, [(r1, False)])
    many = [ref(30 + n) for n in range(9)]
    m4 = manifest(8, many)
    case("nine_files", "Many:\n" + "\n".join(marker(m4["manifest_id"], r["reference_id"]) for r in many),
         {m4["manifest_id"]: m4}, [(r, True) for r in many])
    case("paused", "x\n%s\n%s" % (a, b), {m1["manifest_id"]: m1}, [(r1, True)], enabled=False)
    case("no_files_binding", "x\n%s" % b, {m1["manifest_id"]: m1}, [(r2, True)], attachments=False)
    case("transient_raises", "x\n%s" % a, {m1["manifest_id"]: "transient"})
    case("transient_after_file", "x\n%s\n%s" % (a, marker(ident(7, "d"), ident(7, "e"))),
         {m1["manifest_id"]: m1, ident(7, "d"): "transient"}, [(r1, True)])
    case("paused_never_reads", "x\n%s" % marker(ident(7, "d"), ident(7, "e")), {ident(7, "d"): "transient"},
         enabled=False)
    media = []
    for n, value in enumerate(("Image/PNG", "text/html; charset=utf-8", "weird", "", "a/b/c",
                               "application/vnd.oasis.opendocument.text", "K/x")):
        item = ref(40 + n, media_type=value)
        media.append(item)
    m5 = manifest(9, media)
    case("media_types", "Types:\n" + "\n".join(marker(m5["manifest_id"], r["reference_id"]) for r in media),
         {m5["manifest_id"]: m5}, [(r, True) for r in media])
    case("python_whitespace_strip", "\x1c Lead\n%s\n \x85" % a, {m1["manifest_id"]: m1}, [(r1, True)])
    case("bom_not_stripped", "﻿Lead\n%s\n﻿" % a, {m1["manifest_id"]: m1}, [(r1, True)])
    case("crlf_lines", "Line one\r\n%s\r\nLine two" % a, {m1["manifest_id"]: m1}, [(r1, True)])


def write_copy(directory, item, valid):
    folder = Path(directory) / CONVERSATION
    folder.mkdir(parents=True, exist_ok=True)
    data = BYTES[item["reference_id"]]
    with open(folder / (item["sha256"].lower() + ".txt"), "wb") as handle:
        if len(data) >= MIB:
            handle.truncate(len(data))
        else:
            handle.write(data if valid else data[:-1] + b"?")


def run(spec, directory):
    calls = []
    for path in Path(directory).glob("*/*"):
        path.unlink()

    def call(method, route):
        assert method == "GET" and route.startswith("/agent-attachments/")
        manifest_id = route[len("/agent-attachments/"):]
        calls.append(manifest_id)
        value = spec["manifests"].get(manifest_id, "not_found")
        if value == "not_found":
            raise ClientError("unexpected_status", 404)
        if value == "transient":
            raise ClientError("unexpected_status", 503)
        return json.loads(json.dumps(value))

    for item, valid in spec["exports"]:
        write_copy(directory, item, valid)
    worker = types.SimpleNamespace(client=types.SimpleNamespace(conversation=CONVERSATION),
                                   attachments=spec["attachments"], call=call)
    env = {reply_files.EXPORT_DIR_ENV: str(directory),
           reply_files.SWITCH_ENV: "on" if spec["enabled"] else " OFF "}
    split_text, found = reply_files.split(spec["text"])
    result = {"split": {"text": split_text, "found": [list(f) for f in found]}}
    with patch.dict(os.environ, env):
        try:
            text, attachments = reply_files.prepare(worker, spec["text"])
            result.update(raised=False, text=text, attachments=attachments)
        except ClientError as error:
            result.update(raised=True, error=str(error))
    result["calls"] = calls
    return result


def main():
    build_cases()
    with tempfile.TemporaryDirectory(dir=args.tmp_dir) as directory:
        cases = []
        for spec in CASES:
            out = dict(spec)
            out["exports"] = [{"reference_id": item["reference_id"], "valid": valid} for item, valid in spec["exports"]]
            out["expect"] = run(spec, directory)
            cases.append(out)
    fixture = {"source": "compat/v1_runtime/reply_files.py (split, prepare, read_export, mimetype)",
               "generator": "tests/contracts/whatsapp/v1/egress/gen_reply_files.py",
               "conversation": CONVERSATION, "cases": cases}
    output = json.dumps(fixture, sort_keys=True, indent=1, ensure_ascii=False) + "\n"
    if args.check:
        current = FIXTURE.read_text() if FIXTURE.exists() else ""
        if current != output:
            sys.exit("reply_files.json differs from the pinned adapter output (%d cases)" % len(cases))
        print("reply_files.json matches (%d cases)" % len(cases))
    else:
        FIXTURE.write_text(output)
        print("wrote reply_files.json (%d cases)" % len(cases))


main()
