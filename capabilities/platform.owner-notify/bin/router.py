"""Queue, batch and route owner notices using caller-provided delivery and provenance."""
import argparse
import fcntl
import json
import os
import re
import time
import uuid
from datetime import datetime, timezone

RANK = {"ok": 0, "info": 0, "warn": 1, "crit": 2}
EMOJI = {"warn": "⚠️", "crit": "\U0001f6a8", "ok": "✅", "info": "\u2139\ufe0f"}
POLICY_FLAGS = ("impact", "action", "evidence", "route", "case", "case_new", "case_owner", "case_title", "correction_of", "report")


def match_class(args, classes):
    """The first class this alert belongs to, or None. Never crit/ok/info, decisions, explicit routes or reports."""
    if getattr(args, "route", None) or getattr(args, "report", False) or getattr(args, "no_class", False):
        return None
    if args.title.strip().endswith("?"):
        return None
    for c in classes:
        if args.severity in c.get("severities", ["warn"]) and re.search(c["title"], args.title) \
                and re.search(c.get("key", ""), args.key):
            return c
    return None


def mask_text(text, c):
    for pattern, repl in c.get("mask", []):
        text = re.sub(pattern, repl, text)
    return text


def note_class_hit(state, c, now):
    """Count a digested alert of class c; True when it crossed the escalation threshold (then quiet for cooldown_s)."""
    esc = c.get("escalate")
    meta = state.setdefault("_classes", {}).setdefault(c["name"], {"hits": [], "escalated_at": 0})
    meta["hits"] = [t for t in meta["hits"] if now - t < (esc or {}).get("window_s", 3600)] + [now]
    if esc and len(meta["hits"]) >= esc["count"] and now - meta.get("escalated_at", 0) >= esc.get("cooldown_s", 21600):
        meta["escalated_at"] = now
        return True
    return False


def uses_policy_flags(args):
    return any(getattr(args, k, None) for k in POLICY_FLAGS)


def dedup_key(args):
    return "notify:" + args.key


def policy_opts(args, P, ctx, ref, item):
    """Template fields for an alert: title (+ summary) is What happened; 'Reply …' sentences are the decision."""
    who = None
    if P:
        try:
            who = P.resolve(ctx, getattr(args, "provenance", None), "orkestr-notify", alert_key=args.key)["producer"]
        except Exception:
            who = None
    who = (who or "orkestr-notify").replace(".service", "")
    title = ("Resolved: " if args.severity == "ok" else "") + args.title
    evidence = list(getattr(args, "evidence", None) or [])
    if args.link and args.link.startswith(("http://", "https://")):
        evidence.append(args.link)
    report = bool(getattr(args, "report", False))
    text = (args.summary or "").strip() or "\n".join((args.body or "").splitlines()[:3])
    if report:
        text = render_item(item)
    unit = (ctx or {}).get("unit")
    source_ref = "journal:%s@%s" % (unit, P.now_iso()) if unit and P else None
    explicit_case = getattr(args, "case", None) or getattr(args, "case_new", False) or getattr(args, "correction_of", None)
    return dict(text=text, title=title, impact=getattr(args, "impact", None), action=getattr(args, "action", None), who=who,
                evidence=evidence, case=getattr(args, "case", None), case_new=getattr(args, "case_new", False),
                case_owner=getattr(args, "case_owner", None) or ("lead" if getattr(args, "case_new", False) else None),
                case_title=getattr(args, "case_title", None) or args.title,
                dedup_key=None if explicit_case else (("notify-class:" + args.alert_class) if getattr(args, "alert_class", None) else dedup_key(args)), correction_of=getattr(args, "correction_of", None),
                route=getattr(args, "route", None) or ("digest" if getattr(args, "alert_class", None) else "immediate" if report else None), report=report,
                auto_format=True, severity=args.severity, emoji=None if report else EMOJI[args.severity],
                decision=args.title.strip().endswith("?"), resolve=args.severity == "ok", ref=ref, source_ref=source_ref)


def clip(text, n):
    text = " ".join(text.split())
    return text if len(text) <= n else text[: n - 1] + "…"


def render_item(item):
    if item.get("rendered"):
        return item["rendered"]
    head = EMOJI[item["severity"]] + " " + ("Resolved: " if item["severity"] == "ok" else "") + clip(item["title"], 140)
    lines = [clip(l, 200) for l in (item.get("summary") or item["body"]).splitlines() if l.strip()][:4]
    if item.get("link"):
        lines.append(item["link"])
    return "\n".join([head] + lines)


def render_batch(items):
    if len(items) == 1:
        return render_item(items[0])
    return "\U0001f514 %d alerts\n\n" % len(items) + "\n\n".join(render_item(i) for i in items)


def email_message(items):
    subject = items[0].get("email_subject") or "[orkestr] " + items[0]["title"]
    if len(items) > 1:
        subject = "[orkestr] %d alerts: %s" % (len(items), items[0]["title"])
    body = "\n\n".join("%s %s\n%s%s" % (EMOJI[i["severity"]], i["title"], i["body"], ("\n" + i["link"]) if i["link"] else "")
                       for i in items) + "\n\n(Sent by email because WhatsApp delivery to the Orkestr Rust chat failed.)"
    return subject, body


def take(directory):
    return sorted(directory.glob("*.json")) if directory.exists() else []


class Lock:
    def __init__(self, directory):
        self.directory = directory

    def __enter__(self):
        self.directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.fd = os.open(self.directory / "lock", os.O_CREAT | os.O_RDWR, 0o600)
        fcntl.flock(self.fd, fcntl.LOCK_EX)
        return self

    def __exit__(self, *exc):
        os.close(self.fd)


class Router:
    def __init__(self, state, classes, provenance, policy, context, transport):
        self.state_dir = state
        self.state = state / "state.json"
        self.spool = state / "spool"
        self.retry = state / "retry"
        self.log_path = state / "log.jsonl"
        self.classes = classes
        self.provenance = provenance
        self.policy = policy
        self.context = context
        self.transport = transport


    def log(self, **event):
        event["at"] = datetime.now(timezone.utc).isoformat(timespec="seconds")
        try:
            with open(self.log_path, "a") as handle:
                handle.write(json.dumps(event) + "\n")
        except OSError:
            pass


    def load_state(self):
        try:
            return json.loads(self.state.read_text())
        except (OSError, ValueError):
            return {}


    def save_state(self, state):
        tmp = self.state.with_suffix(".tmp")
        tmp.write_text(json.dumps(state, indent=1))
        os.replace(tmp, self.state)


    def spool_write(self, directory, item):
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        name = "%014d-%s.json" % (time.time() * 1000, uuid.uuid4().hex[:8])
        tmp = self.state_dir / ("tmp-" + name)
        tmp.write_text(json.dumps(item))
        os.replace(tmp, directory / name)


    def enqueue(self, args, conf):
        now = time.time()
        cooldown = float(conf.get("cooldownHours", 6)) * 3600
        klass, escalation = match_class(args, self.classes), None
        if klass:
            # Same wording for identical repeats (ids/numbers masked), one case per class, no per-key cooldown:
            # repeats coalesce in the digest with a count instead of being dropped or posted.
            args.title = mask_text(args.title, klass)
            args.summary = mask_text(args.summary or "", klass)
            args.body = mask_text(args.body or "", klass)
            args.alert_class = klass["name"]
        with Lock(self.state_dir):
            state = self.load_state()
            entry = state.get(args.key, {})
            if klass:
                entry.update(active=False, sent_at=now)
                if note_class_hit(state, klass, now):
                    esc = klass["escalate"]
                    escalation = argparse.Namespace(key="class-escalation:" + klass["name"], severity="warn", title=esc["title"],
                        body="", summary="%d alerts of class %s in the last %d min were held for the daily digest." % (
                            len(state["_classes"][klass["name"]]["hits"]), klass["name"], esc["window_s"] // 60),
                        link="", email_subject="", impact=esc["impact"], action="Look at the digest (orkestr-case digest --show); no decision needed yet.",
                        evidence=[], route=None, report=False, no_class=True, case=None, case_new=False, case_owner=None, case_title=None,
                        correction_of=None, provenance=getattr(args, "provenance", None), parent_ref=None, auto_context=getattr(args, "auto_context", None))
            elif args.severity == "ok":
                if not entry.get("active"):
                    self.log(event="suppressed", key=args.key, why="resolved_without_active_alert")
                    return "suppressed (nothing was alerting)"
                entry["active"] = False
            elif args.severity == "info":
                # One-off notice (e.g. a deploy summary): never an alert, never deduped against one.
                entry.update(active=False, sent_at=now)
            else:
                rank = RANK[args.severity]
                if entry.get("active") and now - entry.get("sent_at", 0) < cooldown and rank <= entry.get("rank", 0):
                    C = self.policy
                    case = C.note_duplicate(dedup_key(args)) if C else None
                    self.log(event="suppressed", key=args.key, why="cooldown", case=case)
                    return "suppressed (cooldown)" + (" collapsed into %s" % case if case else "")
                entry.update(active=True, rank=rank, sent_at=now)
            entry.update(severity=args.severity, title=args.title, updated_at=now)
            state[args.key] = entry
            self.save_state(state)
            ref = None
            P = self.provenance
            ctx = {}
            if P:
                ctx = P.decode_ctx(args.auto_context) if getattr(args, "auto_context", None) else self.context
            item = {"key": args.key, "severity": args.severity, "title": args.title, "body": args.body or "", "summary": args.summary or "",
                    "link": args.link or "", "email_subject": args.email_subject or "", "at": now}
            plan, pre_ref, C = None, None, self.policy
            if C:
                try:
                    pre_ref = C.new_ref()
                    plan = C.prepare(policy_opts(args, P, ctx, pre_ref, item), write=True)
                except C.Refused as error:
                    if uses_policy_flags(args):
                        self.log(event="refused", key=args.key, why=str(error)[:300])
                        raise SystemExit("orkestr-notify: refused: %s" % error)
                    self.log(event="policy_refused_fallback", key=args.key, why=str(error)[:300])
                    plan = None
                except Exception as error:  # the policy never costs an alert: old rendering
                    self.log(event="policy_error", key=args.key, why="%s: %s" % (type(error).__name__, str(error)[:200]))
                    plan = None
            status = "queued"
            if plan and plan["collapsed"]:
                status = "collapsed"
            elif plan and plan["route"] == "digest":
                status = "digest_queued"
            if P:
                ref = P.record("orkestr-notify", ctx, getattr(args, "provenance", None), parent_ref=getattr(args, "parent_ref", None),
                               alert_key=args.key, request_key=args.key, author="operator", label="Operator", v1_thread=conf.get("threadId"),
                               chat=conf.get("chatId"), transport="digest" if status == "digest_queued" else "queue", status=status,
                               text=plan["text"] if plan else args.title + "\n" + (args.summary or args.body or ""),
                               note=("severity %s: %s%s" % (args.severity, args.title, (" · " + C.summary_line(plan, pre_ref)) if plan else ""))[:300],
                               **({"ref": pre_ref} if pre_ref else {}))
            if plan:
                C.commit(plan, ref or pre_ref, status)
                item.update(rendered=plan["text"], case_id=plan["case_id"], route=plan["route"])
            if status == "queued":
                item["prov_ref"] = ref
                self.spool_write(self.spool, item)
        if escalation:
            try:
                self.enqueue(escalation, conf)
            except SystemExit as error:
                self.log(event="escalation_refused", key=escalation.key, why=str(error)[:200])
        tag = (" " + C.summary_line(plan, ref)) if plan else ""
        self.log(event=status, key=args.key, severity=args.severity, title=args.title, ref=ref, case=plan and plan["case_id"], route=plan and plan["route"],
            alert_class=getattr(args, "alert_class", None))
        if status == "collapsed":
            return "collapsed (not sent)" + (" ref %s" % ref if ref else "") + tag
        if status == "digest_queued":
            return "digest (queued for the 19:30 daily digest)" + (" ref %s" % ref if ref else "") + tag
        return "queued" + (" ref %s" % ref if ref else "") + tag


    def mark_items(self, items, **fields):
        P = self.provenance
        for i in items:
            if P and i.get("prov_ref"):
                P.update(i["prov_ref"], **fields)


    def record_direct(self, items, conf, text, transport, ok, detail):
        """Provenance for a direct (non-V2) send: one ref chained to the queued alert(s)."""
        P = self.provenance
        if not P:
            return None
        refs = [i.get("prov_ref") for i in items if i.get("prov_ref")]
        meta = {"producer": "orkestr-notify (flush)", "trigger": {"kind": "alert", "id": ",".join(i["key"] for i in items)[:200]},
                "evidence": refs[1:]}
        ref = P.record("orkestr-notify (%s)" % transport, self.context, meta, parent_ref=refs[0] if refs else None,
                       author="operator", label="Operator", v1_thread=conf.get("threadId"), chat=conf.get("chatId"), transport=transport,
                       status="delivered" if ok else "failed", text=text, note=None if ok else str(detail)[:200])
        if ok and ref and transport == "fallback":
            for wa in str(detail).replace("sent ", "", 1).split(","):
                if wa.strip():
                    P.add_delivery(ref, P.stanza(wa.strip()), wa.strip(), None, P.now_iso(), "delivered", "fallback_send")
        return ref


    def deliver(self, items, conf):
        text = render_batch(items)
        try:
            ok, why = self.transport.core(text, conf, items)
        except Exception as error:
            ok, why = False, "v2 %s: %s" % (type(error).__name__, str(error)[:100])
        if ok:
            parts = why.split()
            post = parts[2] if len(parts) > 2 and parts[:2] == ["ok", "v2"] else None
            self.mark_items(items, v2_post_id=post, transport="v2" if post else "dry_run")
            self.log(event="delivered", via="v2", n=len(items), detail=why)
            return True
        if ok is False:
            self.log(event="v2_failed", n=len(items), detail=why)
        try:
            ok, why = self.transport.whatsapp(text, conf)
        except Exception as error:  # proof db / node / socket problems all end in the email fallback
            ok, why = False, "%s: %s" % (type(error).__name__, str(error)[:100])
        ref = self.record_direct(items, conf, text, "fallback", ok, why)
        if ok:
            self.mark_items(items, transport="fallback", status="delivered", note="sent directly as " + str(ref))
            self.log(event="delivered", via="whatsapp", n=len(items), detail=why, ref=ref)
            return True
        self.log(event="whatsapp_failed", n=len(items), detail=why)
        subject, body = email_message(items)
        ok, why2 = self.transport.email(subject, body, conf)
        ref = self.record_direct(items, conf, text, "email", ok, why2)
        self.mark_items(items, transport="email", status="delivered" if ok else "queued", note="email " + str(ref))
        self.log(event="delivered" if ok else "email_failed", via="email", n=len(items), detail=why2)
        return ok


    def flush(self, conf, wait, retry_only):
        if not retry_only and wait:
            time.sleep(wait)  # batch window: everything queued meanwhile goes in the same message
        INFLIGHT = self.state_dir / "inflight"
        with Lock(self.state_dir):  # claim the files, then deliver without holding the lock so enqueues never block
            INFLIGHT.mkdir(mode=0o700, exist_ok=True)
            claimed = []
            for f in (take(self.retry) if retry_only else take(self.spool) + take(self.retry)):
                dest = INFLIGHT / f.name
                os.replace(f, dest)
                claimed.append(dest)
            claimed += [f for f in take(INFLIGHT) if f not in claimed]  # a crashed earlier flush
        items = []
        for f in claimed:
            try:
                items.append((f, json.loads(f.read_text())))
            except ValueError:
                f.rename(f.with_suffix(".bad"))
        if not items:
            return 0
        latest, dropped = {}, set()
        for f, item in sorted(items, key=lambda x: x[1]["at"]):
            old = latest.get(item["key"])
            if old and item["severity"] == "ok" and old["severity"] != "ok":
                dropped.add(item["key"])  # raised and cleared inside one window: nothing to report
            latest[item["key"]] = item
        batch = [i for k, i in sorted(latest.items(), key=lambda kv: kv[1]["at"]) if k not in dropped]
        delivered = self.deliver(batch, conf) if batch else True
        with Lock(self.state_dir):
            for f, _ in items:
                if delivered:
                    f.unlink(missing_ok=True)
                else:
                    self.retry.mkdir(mode=0o700, exist_ok=True)
                    os.replace(f, self.retry / f.name)
        return 0 if delivered else 1
