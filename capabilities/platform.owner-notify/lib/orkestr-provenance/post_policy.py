"""Owner-post policy for every alert / notify / system / operator / coordinator post (owner GO 2026-10-30 20:00Z).

1. Cases: every post belongs to one case #C-nnnn (sequential) with exactly one owner (lead or a named thread),
   a title, state open/resolved, a dedup key and its linked p-refs (table cases + case_refs in the provenance
   ledger; no message text there). Follow-ups render "#C-nnnn ↩ ..." (the V2 posts API and the operator send
   class have no reply-to for our own messages, so the case id is the reply marker); corrections render
   "Correction to #C-nnnn: ...".
2. Format: alerts/system/operator/coordinator posts are at most 4 lines:
      What happened: ... / Impact on you: ... / Action/decision: ... / Source: <who> · <evidence ref> · p-xxxxxxxx
   Free-form answers to Can's direct questions are exempt (answer=True), as are scheduled reports (report=True).
3. Evidence: a line claiming "checked:" / verified / sent / delivered / on your phone needs an evidence ref
   (--evidence: log cursor, screenshot path, delivery receipt id, p-ref or page-text hash) or one in the line
   itself; otherwise it is refused (or, for automated senders with auto_format, rewritten to "suspected:").
4. Routing: immediate (owner impact, a decision needed, an answer) or digest (no impact and no action:
   monitor OK, auto-fixed, info attributions, recoveries). Digest items wait in post-digest.sqlite (root 0600,
   holds text) for the daily digest (orkestr-case digest, timer 19:30 Berlin). Identical posts in a case
   collapse (count + last time) instead of being sent again.
Every function is called as root by the post tools; read-only helpers work for group orkestr.
"""
import hashlib, json, os, re, sqlite3, time
from datetime import datetime, timezone
from pathlib import Path

import provenance_ledger as P

DIGEST_DB = P.DIR / "post-digest.sqlite"
ROUTE = Path("/var/lib/orkestr-coordinator/route.json")
MAP = Path("/var/lib/orkestr-coordinator/map.json")
DUP_WINDOW = float(os.environ.get("ORKESTR_CASE_DUP_HOURS", "6")) * 3600
FIELD_MAX = 300
DIGEST_MAX_ITEMS = 15
DIGEST_MAX_AGE_S = 7 * 86400  # a no-impact item nobody saw for a week stops counting; a repeat brings it back

CASE_SCHEMA = """
CREATE TABLE IF NOT EXISTS cases (
  n INTEGER PRIMARY KEY AUTOINCREMENT,
  case_id TEXT UNIQUE NOT NULL,       -- #C-0001
  owner TEXT NOT NULL,                -- lead | a named thread (exactly one)
  title TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'open', -- open | resolved
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  dedup_key TEXT,
  first_ref TEXT,                     -- p-ref of the case's first message
  reply_mode TEXT,                    -- prefix: '#C-nnnn ↩' (no reply-to for our own posts in V2/operator send)
  dup_count INTEGER NOT NULL DEFAULT 0,
  last_dup_at TEXT,
  resolved_at TEXT,
  note TEXT
);
CREATE INDEX IF NOT EXISTS cases_dedup ON cases(dedup_key, state);
CREATE TABLE IF NOT EXISTS case_refs (
  case_id TEXT NOT NULL,
  ref TEXT NOT NULL,
  at TEXT NOT NULL,
  role TEXT NOT NULL,                 -- first | followup | correction | duplicate | digest | digest_sent | resolve
  route TEXT,                         -- immediate | digest
  body_hash TEXT,                     -- normalized hash of the content lines (duplicate detection)
  status TEXT,
  PRIMARY KEY (case_id, ref)
);
CREATE INDEX IF NOT EXISTS case_refs_ref ON case_refs(ref);
"""

DIGEST_SCHEMA = """
CREATE TABLE IF NOT EXISTS digest_items (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  case_id TEXT NOT NULL,
  body_hash TEXT NOT NULL,
  lines TEXT NOT NULL,                -- JSON [line1 without case prefix, impact, action, source]
  emoji TEXT,
  count INTEGER NOT NULL DEFAULT 1,
  first_at TEXT NOT NULL,
  last_at TEXT NOT NULL,
  refs TEXT NOT NULL,                 -- JSON list of p-refs
  sent_at TEXT,
  digest_ref TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS digest_open ON digest_items(case_id, body_hash) WHERE sent_at IS NULL;
CREATE TABLE IF NOT EXISTS digest_runs (
  at TEXT NOT NULL, items INTEGER, ref TEXT, outcome TEXT, detail TEXT
);
"""

LABELS = (("what", "What happened"), ("impact", "Impact on you"), ("action", "Action/decision"), ("source", "Source"))
LABEL_RE = re.compile(r"(?i)^\s*(what(?: happened)?|impact(?: on you)?|action(?:/decision)?|decision|source)\s*:\s*(.*)$")
NONE_RE = re.compile(r"(?i)^\s*(none|no impact|nothing|n/?a|no action|no decision|not needed|none needed|none requested)\b")
CHECKED_RE = re.compile(r"(?i)\bchecked:")
# Delivery/verification claims only (owner fix 2026-10-31): sent / delivered / verified / confirmed, "checked:" and
# "<is|now|…> on your phone". Negated or future/conditional forms ("not sent", "will be sent", "if delivered") are not claims;
# words like dropped / put back / queued / re-queued never were.
_CLAIM_NEG = r"(?<!not )(?<!n't )(?<!never )(?<!if )(?<!be )(?<!whether )(?<!once )"
CLAIM_RE = re.compile(r"(?i)" + _CLAIM_NEG + r"\b(verified|sent|delivered|confirmed)\b|"
                      r"\b(?:is|are|was|were|now|already|landed|arrived|appears?|appeared|shows?|showed)\s+(?:\w+\s+)?on your phone\b")
SUSPECTED_RE = re.compile(r"(?i)\bsuspected:")
# WhatsApp provider ids: true_/false_<chat>@g.us|c.us|s.whatsapp.net|lid_<message id>[_<participant>@lid]
_WA_PROVIDER = r"(?:true|false)_[\w.+-]+@(?:g\.us|c\.us|s\.whatsapp\.net|lid|broadcast|newsletter)_[0-9A-Za-z]{8,}(?:_[\w.+-]+@[\w.]+)?"
_UUID = r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}"
EVIDENCE_IN_LINE = re.compile(
    r"(\bp-[0-9a-f]{8}\b|(?<![0-9A-Za-z])3EB0[0-9A-F]{6,}(?![0-9A-Za-z])|(?<![0-9A-Za-z])[0-9A-F]{20,}(?![0-9A-Za-z])|"
    r"" + _WA_PROVIDER + r"|(?<![\w-])" + _UUID + r"(?![\w-])|sha256:[0-9a-f]{12,}|"
    r"\b(?:journal|cursor|receipt|log|screenshot|page|delivery|post|message|wa):\S+|(?<![\w/])/[\w.@/-]+\.(?:png|jpe?g|webp|txt|jsonl?|log|md|html)\b|"
    r"COORDINATION\.md:\d+)")
# --evidence values: p-ref, bare WA message id (3EB0…, 16+ hex), WA provider id (true_/false_…@g.us_…), V2 post/message
# UUID, wa:/post:/message:/journal:/… prefixed refs, sha256 page hash, path, URL, COORDINATION.md:<line>.
EVIDENCE_OK = re.compile(
    r"^(p-[0-9a-f]{8}|3EB0[0-9A-F]{6,}|[0-9A-Fa-f]{16,}|" + _WA_PROVIDER + r"|" + _UUID + r"|(wa|post|message):\S+|"
    r"sha256:[0-9a-f]{12,64}|(journal|cursor|receipt|log|screenshot|page|delivery):\S.*|/\S+|https?://\S+|"
    r"(/var/lib/orkestr-coordinator/)?COORDINATION\.md:\d+)$")
ACTION_SENTENCE = re.compile(r"(?i)^(reply|please|approve|decide|answer|choose|confirm|ignore|run|say)\b|\breply `")
CASE_RE = re.compile(r"^#?C-?(\d{1,6})$", re.I)


class Refused(Exception):
    pass


# ---------------------------------------------------------------- storage

def now_iso():
    return P.now_iso()


def connect(write=True):
    db = P.connect(write=write)
    if write:
        db.executescript(CASE_SCHEMA)
    db.row_factory = sqlite3.Row
    return db


def digest_connect():
    new = not DIGEST_DB.exists()
    old = os.umask(0o077)
    try:
        db = sqlite3.connect(str(DIGEST_DB), timeout=10)
    finally:
        os.umask(old)
    if new:
        try:
            os.chmod(DIGEST_DB, 0o600)
        except OSError:
            pass
    db.execute("PRAGMA journal_mode=DELETE")
    db.executescript(DIGEST_SCHEMA)
    db.row_factory = sqlite3.Row
    return db


def new_ref():
    with P.connect() as db:
        return P.new_ref(db)


def norm_case(value):
    if not value:
        return None
    m = CASE_RE.match(str(value).strip())
    if not m:
        raise Refused("case id must look like #C-0001 (got %r)" % value)
    return "#C-%04d" % int(m.group(1))


def get_case(db, case_id):
    row = db.execute("SELECT * FROM cases WHERE case_id=?", (case_id,)).fetchone()
    return dict(row) if row else None


def known_owners():
    names = {"lead": "lead"}
    try:
        for t in json.loads(ROUTE.read_text()).get("threads", {}).values():
            if t.get("name"):
                names[t["name"].lower()] = t["name"]
    except (OSError, ValueError):
        pass
    try:
        for v in json.loads(MAP.read_text()).get("views", []):
            if v.get("name"):
                names[v["name"].lower()] = v["name"]
    except (OSError, ValueError, AttributeError):
        pass
    return names


def canonical_owner(owner):
    owner = (owner or "").strip()
    if owner.lower() in ("orkestr-bb", "lead session"):
        owner = "lead"
    names = known_owners()
    if owner.lower() not in names:
        raise Refused("case owner must be 'lead' or a named thread (route.json / map.json name), got %r" % owner)
    return names[owner.lower()]


def create_case(db, owner, title, dedup_key=None, note=None):
    """Sequential #C-nnnn; caller holds BEGIN IMMEDIATE."""
    at = now_iso()
    cur = db.execute("INSERT INTO cases(case_id, owner, title, state, created_at, updated_at, dedup_key, reply_mode, note) "
                     "VALUES (?,?,?,?,?,?,?,?,?)", ("pending-%d" % time.time_ns(), owner, P.scrub(title, 120) or "untitled",
                                                    "open", at, at, P.scrub(dedup_key, 200), "prefix", note))
    case_id = "#C-%04d" % cur.lastrowid
    db.execute("UPDATE cases SET case_id=? WHERE n=?", (case_id, cur.lastrowid))
    return case_id


def next_case_preview(db):
    try:
        row = db.execute("SELECT MAX(n) FROM cases").fetchone()
        return "#C-%04d" % ((row[0] or 0) + 1)
    except sqlite3.Error:
        return "#C-0001"


# ---------------------------------------------------------------- text

def one_line(value, limit=FIELD_MAX):
    text = " ".join(str(value or "").split())
    return text if len(text) <= limit else text[: limit - 1] + "…"


def body_hash(fields):
    """Duplicate identity: the content lines, ignoring clock times, dates, case ids and p-refs (other numbers count)."""
    raw = "|".join(fields.get(k, "") for k in ("what", "impact", "action")).lower()
    raw = re.sub(r"#c-\d+|p-[0-9a-f]{8}|\d{4}-\d\d-\d\d(t[\d:.]+z?)?|\b\d{1,2}:\d\d(:\d\d)?(z|\s*(utc|berlin|cet|cest))?", "", raw)
    return hashlib.sha256(" ".join(raw.split()).encode()).hexdigest()[:16]


def parse_template(text):
    """(fields, extra_lines) when the text uses the labelled lines, else (None, lines)."""
    fields, extra = {}, []
    for line in [l for l in (text or "").splitlines() if l.strip()]:
        m = LABEL_RE.match(line)
        if not m:
            extra.append(line)
            continue
        label, value = m.group(1).lower(), m.group(2).strip()
        key = "what" if label.startswith("what") else "impact" if label.startswith("impact") else \
            "source" if label == "source" else "action"
        fields[key] = value
    if not fields.get("what"):
        return None, extra
    return fields, extra


def split_sentences(text):
    parts = []
    for line in (text or "").splitlines():
        parts += [s.strip() for s in re.split(r"(?<=[.!?])\s+(?=[A-Z`\"(])", line) if s.strip()]
    return parts


def auto_format(text, severity=None, title=None):
    """Free text -> template fields (used for automated senders; interactive callers must opt in)."""
    sentences = split_sentences(text)
    action = [s for s in sentences if ACTION_SENTENCE.search(s)]
    rest = [s for s in sentences if s not in action]
    if title:
        rest = [s for s in rest if s.strip().rstrip(".?!").lower() != title.strip().rstrip(".?!").lower()]
    body = " ".join(rest)
    what = (title + (" — " + body if body else "")) if title else body
    quiet = severity in ("info", "ok")
    return {"what": one_line(what or title or text),
            "impact": "none" if quiet else "not stated by the sender",
            "action": one_line(" ".join(action)) if action else ("none" if quiet else "none requested from you")}


def claim_problem(line, evidence):
    if not line or SUSPECTED_RE.search(line) or evidence or EVIDENCE_IN_LINE.search(line):
        return None
    if CHECKED_RE.search(line):
        return "checked:"
    m = CLAIM_RE.search(line)
    return m.group(0).lower() if m else None


def soften(line, word):
    if word == "checked:":
        return CHECKED_RE.sub("suspected:", line, count=1)
    return "suspected: " + line


# ---------------------------------------------------------------- prepare / commit

def classify(route, severity, fields, answer, correction, decision):
    if route in ("immediate", "digest"):
        return route
    if answer or correction or decision:
        return "immediate"
    quiet = fields and NONE_RE.match(fields.get("impact") or "") and NONE_RE.match(fields.get("action") or "")
    if severity in ("warn", "crit"):
        return "immediate"
    if severity in ("info", "ok"):
        return "digest" if quiet or not fields else "immediate"
    return "digest" if quiet else "immediate"


def render(fields, case_id, mode, ref, who, evidence, emoji=None, source_ref=None):
    what = fields["what"]
    if mode == "correction":
        first = "Correction to %s: %s" % (case_id, what)
    elif case_id:
        first = "%s %s What happened: %s" % (case_id, "↩" if mode == "followup" else "·", what)
    else:
        first = "What happened: " + what
    if emoji:
        first = emoji + " " + first
    ev = one_line(", ".join(evidence), 140) if evidence else (one_line(source_ref, 140) if source_ref else "no evidence ref")
    return "\n".join([first, "Impact on you: " + fields["impact"], "Action/decision: " + fields["action"],
                      "Source: %s · %s · %s" % (one_line(who, 60), ev, ref)])


def prepare(o, write=True):
    """o: dict(text, what, impact, action, who, evidence[], case, case_new, case_owner, case_title, dedup_key,
    correction_of, answer, report, auto_format, route, severity, emoji, decision, ref, resolve, source_ref).
    source_ref: display-only evidence for the Source line (e.g. the sending unit's journal); it never backs a claim.
    Returns a plan dict; raises Refused with all problems joined."""
    errs, notes = [], []
    answer, report = bool(o.get("answer")), bool(o.get("report"))
    exempt = answer or report
    auto = bool(o.get("auto_format"))
    evidence = [one_line(e, 300) for e in (o.get("evidence") or []) if e and str(e).strip()]
    for e in evidence:
        if not EVIDENCE_OK.match(e):
            errs.append("--evidence %r is not an evidence ref (use a log/journal cursor, screenshot path, delivery receipt, "
                        "WhatsApp message/provider id, V2 post UUID, p-ref, page-text sha256:<hash>, URL or COORDINATION.md:<line>)" % e)
    text = (o.get("text") or "").strip()
    fields = None
    if not exempt:
        if o.get("what"):
            fields = {"what": o["what"], "impact": o.get("impact") or "", "action": o.get("action") or ""}
            if text and not auto:
                errs.append("give the message either as --what/--impact/--action or as text on stdin, not both")
        else:
            fields, extra = parse_template(text)
            if fields is not None:
                fields.setdefault("impact", o.get("impact") or "")
                fields.setdefault("action", o.get("action") or "")
            if fields is None or extra:
                if auto:
                    fields = auto_format(text, o.get("severity"), o.get("title"))
                    for k in ("impact", "action"):
                        if o.get(k):
                            fields[k] = o[k]
                    notes.append("auto-formatted free text into the 4-line template")
                else:
                    errs.append("not in the 4-line template. Use 'What happened: …' / 'Impact on you: …' / "
                                "'Action/decision: …' (Source is added) or --what/--impact/--action; --auto-format to "
                                "convert free text; --answer for a free-form answer to Can's direct question")
        if fields:
            if fields.get("source") and not o.get("who"):
                who_part = fields["source"].split("·")[0].strip()
                if who_part:
                    o["who"] = who_part
                for part in fields["source"].split("·")[1:]:
                    part = part.strip()
                    if part and not re.fullmatch(r"p-[0-9a-f]{8}", part) and part != "no evidence ref":
                        if EVIDENCE_OK.match(part):
                            evidence.append(part)
            for k in ("what", "impact", "action"):
                fields[k] = one_line(fields.get(k))
                if not fields[k]:
                    if auto:
                        fields[k] = "not stated by the sender" if k == "impact" else "none requested from you"
                    else:
                        errs.append("missing '%s:' line" % dict(LABELS)[k])
    # Evidence discipline (answers included: no unbacked delivery claims anywhere).
    if fields:
        for k in ("what", "impact", "action"):
            word = claim_problem(fields[k], evidence)
            if word:
                if auto:
                    fields[k] = soften(fields[k], word)
                    notes.append("'%s' without evidence rewritten as suspected:" % word)
                else:
                    errs.append("%s line claims %r without an evidence ref: add --evidence <receipt id | log cursor | "
                                "screenshot path | page sha256> or write 'suspected: …'" % (dict(LABELS)[k], word))
    elif text:
        out = []
        for line in text.splitlines():
            word = claim_problem(line, evidence)
            if word and auto:
                line = soften(line, word)
                notes.append("'%s' without evidence rewritten as suspected:" % word)
            elif word:
                errs.append("line %r claims %r without an evidence ref: add --evidence <receipt id | log cursor | "
                            "screenshot path | page sha256> or write 'suspected: …'" % (one_line(line, 60), word))
            out.append(line)
        text = "\n".join(out)
    try:
        correction_of = norm_case(o.get("correction_of"))
        explicit = norm_case(o.get("case"))
    except Refused as e:
        errs.append(str(e))
        correction_of = explicit = None
    owner = None
    if o.get("case_new") or o.get("case_owner"):
        try:
            owner = canonical_owner(o.get("case_owner"))
        except Refused as e:
            errs.append(str(e))
    if o.get("case_new") and not o.get("case_owner"):
        errs.append("--case-new needs --case-owner <lead|thread name> (and --case-title)")
    if sum(bool(x) for x in (o.get("case_new"), explicit, correction_of)) > 1:
        errs.append("use only one of --case, --case-new, --correction-of")
    if not exempt and not text and not fields:
        errs.append("empty message")
    if exempt and not text:
        errs.append("empty message")
    if errs:
        raise Refused("; ".join(dict.fromkeys(errs)))

    hashed = body_hash(fields) if fields else hashlib.sha256(" ".join(text.lower().split()).encode()).hexdigest()[:16]
    route = classify(o.get("route"), o.get("severity"), fields, answer or report, bool(correction_of), bool(o.get("decision")))
    title = o.get("case_title") or (fields or {}).get("what") or one_line(text, 80)
    dedup = o.get("dedup_key") or (None if (exempt or explicit or correction_of or o.get("case_new")) else "auto:" + hashed)
    plan = {"route": route, "body_hash": hashed, "notes": notes, "evidence": evidence, "fields": fields, "answer": answer,
            "report": report, "ref": o.get("ref"), "collapsed": False, "dry_run": not write, "resolve": bool(o.get("resolve")),
            "emoji": o.get("emoji"), "who": o.get("who") or "unknown"}
    db = None
    if write:
        db = connect(write=True)
    elif P.DB.exists():
        try:
            db = connect(write=False)
            db.execute("SELECT 1 FROM cases LIMIT 1")
        except sqlite3.Error:
            db = None
    try:
        if db is not None and write:
            db.isolation_level = None
            db.execute("BEGIN IMMEDIATE")
        case, mode = None, "first"
        target = correction_of or explicit
        if target:
            case = get_case(db, target) if db is not None else None
            if not case:
                raise Refused("case %s does not exist (orkestr-case list)" % target)
            mode = "correction" if correction_of else "followup"
        elif o.get("case_new"):
            mode = "first"
        elif dedup and db is not None:
            row = db.execute("SELECT * FROM cases WHERE dedup_key=? AND state='open' ORDER BY n DESC LIMIT 1", (dedup,)).fetchone()
            case = dict(row) if row else None
            mode = "followup" if case else "first"
        if case is None and (o.get("case_new") or dedup):
            if write:
                cid = create_case(db, owner or "lead", title, dedup)
                case = get_case(db, cid)
            else:
                case = {"case_id": (next_case_preview(db) if db is not None else "#C-0001") + " (new, dry run)", "owner": owner or "lead"}
            mode = "first"
        if case and mode == "followup" and not case.get("first_ref"):
            mode = "first"
        plan.update(case_id=case["case_id"] if case else None, case_owner=case.get("owner") if case else None, mode=mode)
        # Duplicate collapse (identical content inside one case).
        if case and mode != "correction" and db is not None and "dry run" not in case["case_id"]:
            if route == "immediate":
                cutoff = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - DUP_WINDOW))
                dup = db.execute("SELECT ref, at FROM case_refs WHERE case_id=? AND body_hash=? AND route='immediate' AND "
                                 "role IN ('first','followup','duplicate') AND COALESCE(status,'') NOT IN ('failed','refused','collapsed') "
                                 "AND at>? ORDER BY at DESC LIMIT 1",
                                 (case["case_id"], hashed, cutoff)).fetchone()
                if dup:
                    plan.update(collapsed=True, duplicate_of=dup["ref"])
            else:
                try:
                    with digest_connect() as ddb:
                        hit = ddb.execute("SELECT id, count FROM digest_items WHERE case_id=? AND body_hash=? AND sent_at IS NULL",
                                          (case["case_id"], hashed)).fetchone()
                    if hit:
                        plan.update(collapsed=True, duplicate_of="digest item %d" % hit["id"])
                except sqlite3.Error:
                    pass
        ref = plan["ref"] or "p-????????"
        cid = plan["case_id"].split(" ")[0] if plan["case_id"] else None
        if fields:
            plan["text"] = render(fields, cid, mode, ref, plan["who"], evidence, plan["emoji"], o.get("source_ref"))
        else:
            prefix = ("Correction to %s: " % cid) if mode == "correction" else ("%s ↩ " % cid) if cid and mode == "followup" else \
                ("%s · " % cid) if cid else ""
            plan["text"] = prefix + text
        if write and db is not None:
            db.execute("COMMIT")
    except Exception:
        if write and db is not None and db.in_transaction:
            db.execute("ROLLBACK")
        raise
    finally:
        if db is not None:
            db.close()
    return plan


def digest_lines(plan):
    lines = plan["text"].splitlines()
    first = lines[0]
    cid = plan["case_id"]
    for marker in ("%s · " % cid, "%s ↩ " % cid):
        first = first.replace(marker, "", 1)
    if plan.get("emoji") and first.startswith(plan["emoji"] + " "):
        first = first[len(plan["emoji"]) + 1:]
    return [first] + lines[1:4]


def commit(plan, ref, status):
    """Link the ref to its case, count duplicates, queue digest items. Best effort after a post; never raises."""
    if plan.get("dry_run") or not plan.get("case_id"):
        return None
    cid, at = plan["case_id"], now_iso()
    role = "duplicate" if plan["collapsed"] else ("digest" if plan["route"] == "digest" else plan["mode"])
    try:
        db = connect()
        with db:
            db.execute("INSERT OR REPLACE INTO case_refs VALUES (?,?,?,?,?,?,?)", (cid, ref, at, role, plan["route"], plan["body_hash"], status))
            if plan["collapsed"]:
                db.execute("UPDATE cases SET dup_count=dup_count+1, last_dup_at=?, updated_at=? WHERE case_id=?", (at, at, cid))
            else:
                db.execute("UPDATE cases SET updated_at=?, first_ref=COALESCE(first_ref, ?) WHERE case_id=?", (at, ref, cid))
            if plan.get("resolve"):
                db.execute("UPDATE cases SET state='resolved', resolved_at=?, updated_at=? WHERE case_id=?", (at, at, cid))
        db.close()
        if plan["route"] == "digest" and status not in ("failed", "refused"):
            with digest_connect() as ddb:
                hit = ddb.execute("SELECT id, count, refs FROM digest_items WHERE case_id=? AND body_hash=? AND sent_at IS NULL",
                                  (cid, plan["body_hash"])).fetchone()
                if hit:
                    refs = json.loads(hit["refs"]) + [ref]
                    ddb.execute("UPDATE digest_items SET count=count+1, last_at=?, refs=? WHERE id=?", (at, json.dumps(refs[-50:]), hit["id"]))
                else:
                    ddb.execute("INSERT INTO digest_items(case_id, body_hash, lines, emoji, count, first_at, last_at, refs) VALUES (?,?,?,?,?,?,?,?)",
                                (cid, plan["body_hash"], json.dumps(digest_lines(plan), ensure_ascii=False), plan.get("emoji"), 1, at, at, json.dumps([ref])))
        return role
    except Exception:
        return None


def note_duplicate(dedup_key, ref=None, status="suppressed"):
    """A sender-side dedupe (e.g. orkestr-notify cooldown) hit: count it on the open case for that key."""
    try:
        db = connect()
        with db:
            row = db.execute("SELECT case_id FROM cases WHERE dedup_key=? AND state='open' ORDER BY n DESC LIMIT 1", (dedup_key,)).fetchone()
            if not row:
                return None
            at = now_iso()
            db.execute("UPDATE cases SET dup_count=dup_count+1, last_dup_at=?, updated_at=? WHERE case_id=?", (at, at, row["case_id"]))
            if ref:
                db.execute("INSERT OR REPLACE INTO case_refs VALUES (?,?,?,?,?,?,?)", (row["case_id"], ref, at, "duplicate", None, None, status))
        db.close()
        return row["case_id"]
    except Exception:
        return None


def summary_line(plan, ref):
    """What the post tools print, e.g. 'case #C-0003 (followup, immediate)'."""
    if not plan.get("case_id"):
        return "no case (answer)"
    bits = [plan["mode"], plan["route"]]
    if plan["collapsed"]:
        bits.append("duplicate of %s" % plan.get("duplicate_of"))
    return "case %s (%s)" % (plan["case_id"], ", ".join(bits))


# ---------------------------------------------------------------- digest

def berlin(iso, fmt="%H:%M"):
    try:
        from zoneinfo import ZoneInfo
        t = datetime.strptime(iso[:19], "%Y-%m-%dT%H:%M:%S").replace(tzinfo=timezone.utc)
        return t.astimezone(ZoneInfo("Europe/Berlin")).strftime(fmt)
    except Exception:
        return iso


def pending_digest():
    if not DIGEST_DB.exists():
        return []
    with digest_connect() as ddb:
        # Newest first: only DIGEST_MAX_ITEMS go out per day, so oldest-first hid recent warnings behind the backlog.
        cutoff = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - DIGEST_MAX_AGE_S))
        return [dict(r) for r in ddb.execute(
            "SELECT * FROM digest_items WHERE sent_at IS NULL AND last_at >= ? ORDER BY last_at DESC, case_id", (cutoff,))]


def render_digest(items, now=None):
    from zoneinfo import ZoneInfo
    day = datetime.fromtimestamp(now or time.time(), ZoneInfo("Europe/Berlin")).strftime("%d %b")
    cases = sorted({i["case_id"] for i in items})
    head = "\U0001f5d2️ Daily digest %s · %d item%s in %d case%s · no impact on you, nothing to decide" % (
        day, len(items), "" if len(items) == 1 else "s", len(cases), "" if len(cases) == 1 else "s")
    blocks = []
    for i in items[:DIGEST_MAX_ITEMS]:
        lines = json.loads(i["lines"])
        rep = " (×%d, last %s)" % (i["count"], berlin(i["last_at"])) if i["count"] > 1 else " (%s)" % berlin(i["first_at"])
        lines[0] = "%s · %s%s" % (i["case_id"], lines[0], rep)
        blocks.append("\n".join(lines[:4]))
    text = head + "\n\n" + "\n\n".join(blocks)
    if len(items) > DIGEST_MAX_ITEMS:
        text += "\n\n+%d more: orkestr-case digest --show" % (len(items) - DIGEST_MAX_ITEMS)
    return text[:15000]


def mark_digest_sent(items, ref):
    at = now_iso()
    with digest_connect() as ddb:
        ddb.executemany("UPDATE digest_items SET sent_at=?, digest_ref=? WHERE id=?", [(at, ref, i["id"]) for i in items])
        ddb.execute("INSERT INTO digest_runs VALUES (?,?,?,?,?)", (at, len(items), ref, "sent", None))
    try:
        db = connect()
        with db:
            for cid in {i["case_id"] for i in items}:
                db.execute("INSERT OR REPLACE INTO case_refs VALUES (?,?,?,?,?,?,?)", (cid, ref, at, "digest_sent", "digest", None, "posted"))
        db.close()
    except Exception:
        pass


def log_digest_run(n, outcome, detail=None, ref=None):
    try:
        with digest_connect() as ddb:
            ddb.execute("INSERT INTO digest_runs VALUES (?,?,?,?,?)", (now_iso(), n, ref, outcome, (detail or "")[:300]))
    except sqlite3.Error:
        pass


# ---------------------------------------------------------------- self-test (orkestr-case selftest)

def selftest():
    """Pure regex/claim checks (no ledger access). Returns a list of failures (empty = OK)."""
    fails = []
    ok_refs = ["3EB0E07AA5F67823B20847", "3EB0D1A5D12B979CEC2BD1", "BAE5F3C1D2E4A6B7",
               "false_120363429424598478@g.us_3EB0D1A5D12B979CEC2BD1_51346837356638@lid",
               "true_120363429424598478@g.us_3EB0E07AA5F67823B20847_51346837356638@lid",
               "true_491701234567@c.us_3EB0E07AA5F67823B20847", "2468922a-59eb-4a87-afd3-9706e6df136e",
               "p-e470a656", "wa:3EB0629D80DAAEAF604F75", "post:2468922a", "journal:orkestr-x@2026-10-31T03:19Z",
               "sha256:0123456789abcdef", "/tmp/x.png", "https://example.org/x", "COORDINATION.md:5864"]
    bad_refs = ["ghcr.io/otcan/orkestr:v2.0.0-beta.6-rc.1", "done", "true_", "trust me"]
    for e in ok_refs:
        if not EVIDENCE_OK.match(e):
            fails.append("evidence %r should be accepted" % e)
    for e in bad_refs:
        if EVIDENCE_OK.match(e):
            fails.append("evidence %r should be refused" % e)
    claims = ["The reply was sent to Can.", "It is now on your phone.", "Delivered at 03:20.", "verified the fix",
              "checked: the page", "The owner confirmed it.", "Lead re-sent it."]
    not_claims = ["That stop also dropped your queued 'Add it'.", "The lead put it back in academic at 03:19.",
                  "It was re-queued and academic is working on it now.", "nothing needs retrying", "It was not sent.",
                  "It will be sent at 09:00.", "I haven't verified it yet.", "suspected: it was sent",
                  "Please confirm the time.", "Unconfirmed so far.", "He gave consent; the doc is absent."]
    for line in claims:
        if not claim_problem(line, []):
            fails.append("claim not detected: %r" % line)
        if claim_problem(line, ["3EB0E07AA5F67823B20847"]):
            fails.append("claim with --evidence still refused: %r" % line)
    for line in not_claims:
        w = claim_problem(line, [])
        if w:
            fails.append("false claim %r in %r" % (w, line))
    for line in ["Sent, WA false_120363429424598478@g.us_3EB0D1A5D12B979CEC2BD1_51346837356638@lid",
                 "Sent as post 2468922a-59eb-4a87-afd3-9706e6df136e", "Delivered as 3EB0629D80DAAEAF604F75"]:
        if claim_problem(line, []):
            fails.append("in-line evidence not seen: %r" % line)
    return fails
