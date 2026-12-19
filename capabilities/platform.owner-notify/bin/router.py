"""Queue, batch and route owner notices using caller-provided delivery and provenance."""
import argparse
from bisect import bisect_left
from contextlib import contextmanager
import fcntl
import hashlib
import json
import os
import re
import tempfile
import time
import uuid
from datetime import datetime, timezone

DELIVERY_RESULT_LIMIT = 6000
RANK = {"ok": 0, "info": 0, "warn": 1, "crit": 2}
EMOJI = {"warn": "⚠️", "crit": "\U0001f6a8", "ok": "✅", "info": "\u2139\ufe0f"}
POLICY_FLAGS = ("impact", "action", "evidence", "route", "case", "case_new", "case_owner", "case_title", "correction_of", "report")
# Core refuses post text with control characters other than tab, newline and carriage return.
CONTROL = re.compile("[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]")


class DeliveryPending(Exception):
    """The active transport has no terminal receipt yet."""


def episode_step(ep, severity, now, r, wake=False):
    """Advance one key's episode state (ep, mutated) with a warn/crit/ok sighting; returns what it means:
    post (new problem), rise (severity went up), restart (silent too long: new problem), remind (always-wake reminder),
    repeat (same problem, still alerting: digest count only), resolve (one 'resolved' post), none (ok with nothing alerting)."""
    if severity == "ok":
        was = ep.get("active")
        ep.clear()
        return "resolve" if was else "none"
    rank = RANK[severity]
    if not ep.get("active"):
        ep.update(active=True, rank=rank, since=now, posted_at=now, seen=now, iv=0)
        return "post"
    gap = now - ep.get("seen", now)
    iv = ep.get("iv") or 0
    limit = min(max(float(r.get("gapS", 3600)), 3 * iv) if iv else float(r.get("gapFirstS", 46800)), float(r.get("gapMaxS", 129600)))
    ep["iv"] = (iv + gap) / 2 if iv else gap
    ep["seen"] = now
    if gap > limit:
        # A cadence just under the cap (a daily monitor) is learned, so its next sighting is a repeat, not another new problem.
        ep.update(rank=rank, since=now, posted_at=now, iv=gap if gap <= float(r.get("gapMaxS", 129600)) else 0)
        return "restart"
    if rank > ep.get("rank", 0):
        ep.update(rank=rank, posted_at=now)
        return "rise"
    if wake and now - ep.get("posted_at", now) >= float(r.get("reminderHours", 24)) * 3600:
        ep["posted_at"] = now
        return "remind"
    return "repeat"


def route_decision(r, key, severity, title):
    """Deterministic target and wake flag for an alert. First matching route wins; no match = platform (Orkestr Rust)."""
    wake = any(severity in w.get("severities", ["crit"]) and (not w.get("key") or re.search(w["key"], key))
               and (not w.get("title") or re.search(w["title"], title)) for w in r.get("alwaysWake", []))
    target = "platform"
    for rule in r.get("routes", []):
        if re.search(rule["key"], key) and (not rule.get("title") or re.search(rule["title"], title)):
            target = rule["target"]
            break
    return target, wake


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
                route=("digest" if getattr(args, "alert_repeat", False) else None) or getattr(args, "router_route", None) or getattr(args, "route", None) or ("digest" if getattr(args, "alert_class", None) else "immediate" if report else None), report=report,
                auto_format=True, severity=args.severity, emoji=None if report else EMOJI[args.severity],
                decision=args.title.strip().endswith("?"), resolve=args.severity == "ok", ref=ref, source_ref=source_ref)


def clip(text, n):
    text = " ".join(text.split())
    return text if len(text) <= n else text[: n - 1] + "…"


def clean_text(text):
    """Replace control characters that Core refuses in post text."""
    return CONTROL.sub("\ufffd", text)


def render_item(item):
    if item.get("rendered"):
        return clean_text(item["rendered"])
    head = EMOJI[item["severity"]] + " " + ("Resolved: " if item["severity"] == "ok" else "") + clip(item["title"], 140)
    lines = [clip(l, 200) for l in (item.get("summary") or item["body"]).splitlines() if l.strip()][:4]
    if item.get("link"):
        lines.append(item["link"])
    return clean_text("\n".join([head] + lines))


def render_batch(items):
    if len(items) == 1:
        return render_item(items[0])
    return "\U0001f514 %d alerts\n\n" % len(items) + "\n\n".join(render_item(i) for i in items)


def delivery_result(effect, conversation):
    return json.dumps(dict(operator_alerts=[effect], owner_delivery_target=conversation),
                      ensure_ascii=False, separators=(',', ':')).encode()


def delivery_size(text):
    # The attempt hash and canonical conversation UUID occupy fixed-width fields.
    effect = dict(event_id='owner:' + '0' * 64, text=text)
    return len(delivery_result(effect, '00000000-0000-0000-0000-000000000000'))


def route_fallback(target):
    return '' if target == 'platform' else (
        "(meant for the %s thread; its route could not be used, so it came here)\n" % target
    )


def bounded_batch(items, target):
    prefix = route_fallback(target)
    result = []
    for item in sorted(items, key=lambda row: row['severity'] != 'crit'):
        if delivery_size(prefix + render_batch([*result, item])) >= DELIVERY_RESULT_LIMIT:
            if not result:
                text = render_item(item)
                suffix = '…'
                end = bisect_left(range(len(text)), DELIVERY_RESULT_LIMIT,
                                  key=lambda size: delivery_size(prefix + text[:size] + suffix))
                result.append(dict(item, rendered=text[:end - 1] + suffix))
            break
        result.append(item)
    return result


def notice_slot(item):
    return item['key'], item.get('target', 'platform')


def email_message(items):
    subject = items[0].get("email_subject") or "[orkestr] " + items[0]["title"]
    if len(items) > 1:
        subject = "[orkestr] %d alerts: %s" % (len(items), items[0]["title"])
    body = "\n\n".join("%s %s\n%s%s" % (EMOJI[i["severity"]], i["title"], i["body"], ("\n" + i["link"]) if i["link"] else "")
                       for i in items) + "\n\n(Sent by email because WhatsApp delivery to the Orkestr Rust chat failed.)"
    return subject, body


def take(directory):
    return sorted(directory.glob("*.json")) if directory.exists() else []


def store_json(path, value, *, indent=None):
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as stream:
        temporary = stream.name
        try:
            json.dump(value, stream, indent=indent)
            stream.flush()
            os.fsync(stream.fileno())
            os.replace(temporary, path)
        finally:
            if os.path.exists(temporary):
                os.unlink(temporary)
    sync_directory(path.parent)


def sync_directory(directory):
    fd = os.open(directory, os.O_DIRECTORY | os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


class Lock:
    def __init__(self, directory, name="lock"):
        self.directory = directory
        self.name = name

    def __enter__(self):
        self.directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.fd = os.open(self.directory / self.name, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
        fcntl.flock(self.fd, fcntl.LOCK_EX)
        return self

    def __exit__(self, *exc):
        os.close(self.fd)


class Router:
    def __init__(self, state, classes, provenance, policy, context, transport,
                 routing=None, route_bindings=None):
        self.state_dir = state
        self.state = state / "state.json"
        self.spool = state / "spool"
        self.retry = state / "retry"
        self.log_path = state / "log.jsonl"
        self.enqueue_journal = state / "enqueue-pending.json"
        self.classes = classes
        self.provenance = provenance
        self.policy = policy
        self.context = context
        self.transport = transport
        self.routing = routing
        self.route_bindings = route_bindings or {}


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
        except FileNotFoundError:
            return {}


    def save_state(self, state):
        store_json(self.state, state, indent=1)


    def spool_write(self, directory, item, name):
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        store_json(directory / name, item)
        sync_directory(directory.parent)


    def recover_enqueue(self):
        try:
            pending = json.loads(self.enqueue_journal.read_bytes())
        except FileNotFoundError:
            return
        for name, item in pending["spool"].items():
            self.spool_write(self.spool, item, name)
        if pending["custody"] is not None:
            store_json(self.provenance.path, pending["custody"])
        self.save_state(pending["state"])
        self.enqueue_journal.unlink()
        sync_directory(self.state_dir)
        return pending


    @contextmanager
    def enqueue_lock(self):
        with Lock(self.state_dir):
            if hasattr(self.provenance, "enqueue_custody"):
                with self.provenance.enqueue_custody(self.recover_enqueue) as recovered:
                    yield recovered
            else:
                yield self.recover_enqueue()


    def commit_enqueue(self, state, queued, now, request=None, status=None):
        batch = {f"{int(now * 1000):014d}-{uuid.uuid4().hex}.json": row for row in queued}
        store_json(self.enqueue_journal, {"state": state, "spool": batch,
                   "custody": getattr(self.provenance, "_enqueue_data", None),
                   "request": request, "status": status})
        self.recover_enqueue()


    def enqueue(self, args, conf):
        request = hashlib.sha256(json.dumps(vars(args), sort_keys=True).encode()).hexdigest()
        now = time.time()
        cooldown = float(conf.get("cooldownHours", 6)) * 3600
        router, target, wake = self.routing, "platform", False
        try:  # a broken router config must never cost an alert: log it and carry on with the old path
            if router:
                target, wake = route_decision(router, args.key, args.severity, args.title)
        except Exception as error:
            self.log(event="router_error", key=args.key, why="%s: %s" % (type(error).__name__, str(error)[:200]))
            router, target, wake = None, "platform", False
        live = bool(router) and router["mode"] == "live"
        # One-off posts are never episode-deduped: escalations, decisions, scheduled reports, explicit case handling.
        eligible = bool(router) and not (getattr(args, "no_class", False) or getattr(args, "report", False) or args.title.strip().endswith("?")
                                         or getattr(args, "case", None) or getattr(args, "case_new", False) or getattr(args, "correction_of", None))
        dedupe = live and eligible
        klass, escalation = (None if (live and wake) else match_class(args, self.classes)), None
        episode = None
        if klass:
            # Same wording for identical repeats (ids/numbers masked), one case per class, no per-key cooldown:
            # repeats coalesce in the digest with a count instead of being dropped or posted.
            args.title = mask_text(args.title, klass)
            args.summary = mask_text(args.summary or "", klass)
            args.body = mask_text(args.body or "", klass)
            args.alert_class = klass["name"]
        with self.enqueue_lock() as recovered:
            if recovered and recovered.get("request") == request:
                return {"queued": "queued (recovered)", "digest_queued": "digest (recovered)",
                        "collapsed": "collapsed (recovered)"}[recovered["status"]]
            state = self.load_state()
            entry = state.get(args.key, {})
            was_wake, was_posted = False, False
            if eligible and args.severity != "info" and not klass:
                try:
                    ep = entry.get("ep")
                    if ep is None:  # first sighting under the router: continue an alert that is already active instead of re-posting it
                        ep = {"active": True, "rank": entry.get("rank", 0), "seen": entry.get("updated_at", now), "posted_at": entry.get("sent_at", now),
                              "iv": 0} if entry.get("active") else {}
                    elif not entry.get("active"):
                        ep = {}  # info / class / resolution reset the alert behind the episode's back: a new sighting is a new problem
                    entry["ep"] = ep
                    was_wake = bool(ep.get("wake"))
                    was_posted = bool(ep.get("posted"))
                    if args.severity == "ok":
                        wake = was_wake  # a resolution follows the route of the alert it resolves (always-wake included)
                    episode = episode_step(ep, args.severity, now, router, wake)
                    if args.severity != "ok":
                        ep["wake"] = wake
                        if episode in ("post", "rise", "restart", "remind") and getattr(args, "route", None) != "digest":
                            ep["posted"] = True
                except Exception as error:
                    self.log(event="router_error", key=args.key, why="%s: %s" % (type(error).__name__, str(error)[:200]))
                    episode, dedupe, live, router = None, False, False, None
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
                if live and was_posted and (target != "platform" or wake):  # an owned alert's resolution is posted where the alert was
                    args.router_route = (router.get("resolveRoute") or {}).get("owned", "immediate")
            elif args.severity == "info":
                # One-off notice (e.g. a deploy summary): never an alert, never deduped against one.
                entry.update(active=False, sent_at=now)
            else:
                rank = RANK[args.severity]
                if dedupe and episode == "repeat":
                    args.alert_repeat = True  # same problem, still alerting: counted in the digest, never posted (whatever --route says)
                    entry["active"] = True
                elif dedupe:
                    entry.update(active=True, rank=rank, sent_at=now)
                elif entry.get("active") and now - entry.get("sent_at", 0) < cooldown and rank <= entry.get("rank", 0):
                    C = self.policy
                    case = C.note_duplicate(dedup_key(args)) if C else None
                    self.log(event="suppressed", key=args.key, why="cooldown", case=case)
                    if router and episode:
                        self.log(event="router_shadow", key=args.key, severity=args.severity, episode=episode, target=target, wake=wake, actual="suppressed", case=case)
                        state[args.key] = entry
                    self.commit_enqueue(state, [], now)
                    return "suppressed (cooldown)" + (" collapsed into %s" % case if case else "")
                entry.update(active=True, rank=rank, sent_at=now)
            entry.update(severity=args.severity, title=args.title, updated_at=now)
            state[args.key] = entry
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
            queued = []
            if status == "queued":
                item["prov_ref"] = ref
                if live and (target != "platform" or wake):
                    item["target"] = target
                    if wake and target != "platform":
                        queued.append(dict(item, target="platform"))
                queued.insert(0, item)
            self.commit_enqueue(state, queued, now, request, status)
        if escalation:
            try:
                self.enqueue(escalation, conf)
            except SystemExit as error:
                self.log(event="escalation_refused", key=escalation.key, why=str(error)[:200])
        tag = (" " + C.summary_line(plan, ref)) if plan else ""
        self.log(event=status, key=args.key, severity=args.severity, title=args.title, ref=ref, case=plan and plan["case_id"], route=plan and plan["route"],
            alert_class=getattr(args, "alert_class", None))
        if router and episode:
            self.log(event="router_shadow" if not live else "router", key=args.key, severity=args.severity, episode=episode, target=target, wake=wake,
                actual=status, case=plan and plan["case_id"])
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


    def target_thread(self, target):
        expected = ((self.routing or {}).get("targets") or {}).get(target)
        if expected:
            bound = self.route_bindings.get(expected["threadId"])
            if (bound and bound.get("backend") == "v2" and bound.get("name") == expected["name"]
                    and bound.get("conversation") == expected["conversation"]):
                return expected["threadId"]
        return None


    def deliver(self, items, conf, target="platform"):
        try:
            return self.deliver_confirmed(items, conf, target)
        except DeliveryPending:
            self.log(event="delivery_pending", target=target, n=len(items))
            return False


    def deliver_confirmed(self, items, conf, target):
        text = render_batch(items)
        if target != "platform":
            thread = self.target_thread(target)
            if thread:
                try:
                    ok, why = self.transport.core(text, dict(conf, threadId=thread), items)
                except DeliveryPending:
                    raise
                except Exception as error:
                    ok, why = False, "v2 %s: %s" % (type(error).__name__, str(error)[:100])
                if ok:
                    parts = why.split()
                    self.mark_items(items, v2_post_id=parts[2] if len(parts) > 2 else None, transport="v2")
                    self.log(event="delivered", via="v2:" + target, n=len(items), detail=why)
                    return True
                self.log(event="router_target_failed", target=target, n=len(items), detail=why)
            else:
                self.log(event="router_target_unverified", target=target, n=len(items))
            text = route_fallback(target) + text
        try:
            ok, why = self.transport.core(text, conf, items)
        except DeliveryPending:
            raise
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
        # Explicitly bound receipts need the source notices for stable retry keys.
        receipts = getattr(self.transport, 'confirmed_receipts', False)
        try:
            ok, why = (self.transport.whatsapp(text, conf, items) if receipts else
                       self.transport.whatsapp(text, conf))
        except DeliveryPending:
            raise
        except Exception as error:  # proof db / node / socket problems all end in the email fallback
            ok, why = False, "%s: %s" % (type(error).__name__, str(error)[:100])
        ref = self.record_direct(items, conf, text, "fallback", ok, why)
        if ok:
            self.mark_items(items, transport="fallback", status="delivered", note="sent directly as " + str(ref))
            self.log(event="delivered", via="whatsapp", n=len(items), detail=why, ref=ref)
            return True
        self.log(event="whatsapp_failed", n=len(items), detail=why)
        subject, body = email_message(items)
        ok, why2 = (self.transport.email(subject, body, conf, items) if receipts else
                    self.transport.email(subject, body, conf))
        ref = self.record_direct(items, conf, text, "email", ok, why2)
        self.mark_items(items, transport="email", status="delivered" if ok else "queued", note="email " + str(ref))
        self.log(event="delivered" if ok else "email_failed", via="email", n=len(items), detail=why2)
        return ok


    def flush(self, conf, wait, retry_only):
        if not retry_only and wait:
            time.sleep(wait)  # batch window: everything queued meanwhile goes in the same message
        with Lock(self.state_dir, "flush.lock"):
            return self.flush_claimed(conf, retry_only)


    def flush_claimed(self, conf, retry_only):
        INFLIGHT = self.state_dir / "inflight"
        frozen = self.state_dir / "frozen-batch.json"
        confirmed = getattr(self.transport, 'confirmed_receipts', False)
        if confirmed and frozen.exists():
            return self.flush_frozen(frozen, INFLIGHT, conf, json.loads(frozen.read_text()))
        with self.enqueue_lock():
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
            slot = notice_slot(item)
            old = latest.get(slot)
            if old and item["severity"] == "ok" and old["severity"] != "ok":
                dropped.add(slot)  # raised and cleared inside one window: nothing to report
            latest[slot] = item
        batch = [i for k, i in sorted(latest.items(), key=lambda kv: kv[1]["at"]) if k not in dropped]
        groups = {}
        for item in batch:
            groups.setdefault(item.get("target", "platform"), []).append(item)
        if confirmed:
            groups = {target: bounded_batch(group, target) for target, group in groups.items()}
            selected = dropped | {notice_slot(item) for group in groups.values() for item in group}
            files = []
            with self.enqueue_lock():
                for path, item in items:
                    if notice_slot(item) in selected:
                        files.append(path.name)
                    else:
                        self.retry.mkdir(mode=0o700, exist_ok=True)
                        os.replace(path, self.retry / path.name)
                if self.retry.exists():
                    sync_directory(self.retry)
                sync_directory(INFLIGHT)
                plan = {"groups": groups, "files": files, "delivered": [], "attempts": {}}
                store_json(frozen, plan)
            return self.flush_frozen(frozen, INFLIGHT, conf, plan)
        delivered = {target: self.deliver(group, conf, target) for target, group in groups.items()}
        with Lock(self.state_dir):
            for f, item in items:
                if delivered.get(item.get("target", "platform"), True):
                    f.unlink(missing_ok=True)
                else:
                    self.retry.mkdir(mode=0o700, exist_ok=True)
                    os.replace(f, self.retry / f.name)
        return 0 if all(delivered.values()) else 1


    def flush_frozen(self, path, inflight, conf, plan):
        for target, group in plan['groups'].items():
            if target in plan['delivered']:
                continue
            generation = plan['attempts'].get(target, 0)
            try:
                accepted = self.deliver_confirmed(
                    [dict(item, delivery_generation=generation) for item in group], conf, target)
            except DeliveryPending:
                self.log(event="delivery_pending", target=target, n=len(group))
                continue
            if accepted:
                plan['delivered'].append(target)
            else:
                plan['attempts'][target] = generation + 1
            store_json(path, plan)
        if len(plan['delivered']) != len(plan['groups']):
            return 1
        for name in plan['files']:
            (inflight / name).unlink(missing_ok=True)
        path.unlink()
        return 0
