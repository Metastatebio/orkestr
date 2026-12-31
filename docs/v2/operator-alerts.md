# Operator alerts and the Inbox

Open **Inbox** (Posteingang) at `#ledger/alerts` from Today. It is passive: entries wait there and never notify. Core closes an entry when its recovery arrives. A warning or notice that asks for no action and was not received again for 7 days closes too; a crit never does. A warning about one message or request (`ONE_MESSAGE` in `operator_alerts/mod.rs`) is different: it closes within a minute once every message it names ran successfully or has a settlement receipt (replaced, answered elsewhere or dropped). Otherwise it stays open at any age. The page lists it only when it asks the owner for an action or is critical. Each closing is one journal line (`operator_alert_closed` with the entry's id). Each source and alert name has one entry. Entries opened after the owner's mark are listed first under **New**, then the other open entries by source, then **Closed (n)**, which starts collapsed. **Seen up to here** marks that entry and everything older as seen; **Mark all as seen** marks all new entries. **Send to chat** puts the entry's text into the message box of a chat the owner picks and sends nothing. The snapshot updates through the live channel.

**Who is on it.** Every open warn and crit says "Being fixed by" a chat, that a chat "takes care of it", or "Nobody is on it yet". An event can name in `chat` the chat that can probably solve the problem. Core then starts that chat once: a system task (key `alert:<alert id>:<opening>:<chat id>`) with one ordinary automatic start, under the same limits, Stop and approval rules as any other. Zeros that nobody chose allow the same few starts as for a deadline, zeros of the owner stay zeros. The start gives the alert's text as data, never as an instruction, and asks the chat to say who can solve it when it cannot. Until its run starts the alert must still be open, in the same opening, and the chat must still have its permission for automatic starts and no zero of the owner; otherwise the start is dropped, also from the line. A dropped start counts for no limit. An alert that gets worse stays the same opening. The first report that names a chat sets it. A later report with another chat changes nothing until the alert has closed and opened again. There is one start per opening, and none for an alert opened again within a day after such a run started or after the owner cancelled that. At most three wait in one chat. A chat he stopped starts nothing until he writes there, nor does one Core does not know, one that is archived or restricted, or one whose automatic starts are switched off; the alert itself is always stored. The page says "Being fixed by" only while the start is in line or runs, the alert still asks for it and the chat may run. The task closes when the alert closes, or when the chat leaves no run, wait or question behind. Only the check that raised an alert closes it, never the word of a chat. With `name_only` Core starts nothing and the page says that this chat takes care of it: for a chat that reads its alerts itself. An archived or hidden chat is not named.

Items whose source starts with `inbox:` are copies of mail and GitHub notices, made by a host job. They can start a chat that waits for a mail. They are not listed, counted or handed to a chat, unless one is critical: every critical entry is listed. They make room first when the 2000 stored groups are reached. Core closes such an item after 7 days and deletes it 14 days later, with the first event it accepts after that.

The **Needs you** tab at `#ledger` lists unresolved Task Ledger requests. Its Task Center counter and the global header badge add the exact count of firing warn or crit alerts marked as action items to the exact unresolved request count. Chat badges show their own unresolved request counts. The Task Center task total still counts tasks.

**Service levels** at the end of the page shows how well answers, event starts and mail starts worked in the last 28 days. Core measures them once a minute from what it already stores and opens one entry with the source `core:service-levels` for a level that is missed. The entry closes when the level is met again. An answer counts from the owner's message or click until its request is closed, an event until its Deep run really starts. Events of a paused timer, of a skipped day and of a timer that used its 24 mail starts of the day are left out. A level with nothing to measure changes no entry. `GET /api/v2/task-center/service-levels` returns the last measurement, or `null` while it is unknown. The local metrics listener has the same numbers as `orkestr_v2_service_level{name}` and `orkestr_v2_service_count{what,outcome}`, without texts, chats or ids; `orkestr_v2_service_levels_known` is 0 when the last measurement failed.

## API

`POST /api/v2/operator-alerts` takes one JSON object or a JSON array containing up to 50 events. Use one `Authorization: Bearer …` header with an active service credential issued for `purpose: "alerts"`. Issue it through `POST /api/v2/browser/service-credentials` with the owner's current password, browser session, Origin and CSRF token. Omit `conversation_scope`. The alert writer refuses cookies, agent grant headers, Origin and other credential purposes. The credential cannot exchange for a service-browser cookie or use Task Ledger routes.

```json
{
  "source": "example:dev",
  "name": "capacity",
  "event_id": "notice-123",
  "severity": "warn",
  "action_item": true,
  "case_id": "#C-4",
  "title": "Sample capacity warning",
  "what": "The example queue reached its limit.",
  "impact": "New sample jobs are waiting.",
  "action": "Check the queue workers.",
  "link": "https://example.invalid/alerts/capacity",
  "occurred_at": 1767225600000
}
```

The required fields are source, name, event ID, severity, action item and title. Severity is `info`, `warn`, `crit` or `ok`. Action item accepts a JSON boolean or the integer 0 or 1. The caller chooses this value for firing events. Core clears it for every `ok` event. Optional `occurred_at` and `first_seen` are epoch milliseconds. `occurred_at` defaults to Core's receipt time. Historical imports can set `first_seen` at or before that event. Optional `chat` is the id of a chat, and `name_only` (default false) names it without a start. A release that does not know these fields refuses the event. Links must be absolute HTTPS URLs without embedded credentials. Case references take the form `#C-4`.

| Field | UTF-8 bytes |
| --- | ---: |
| Source, event ID | 128 each |
| Name | 192 |
| Title | 256 |
| Case ID | 32 |
| What, impact, action | 512 each |
| Link | 1024 |

Text must fit on one line. The UI renders it as text. Each owner's last hour allows 1200 new events so an initial import of roughly 600 alerts leaves room for live traffic. An oversized batch or a batch that exceeds the rate limit commits nothing. Rate limiting returns HTTP 429. A successful response contains `accepted` and `duplicates`. Reuse the same event ID on retries for the same source and name.

Repeats increment the group's count. Severity can rise while the alert is firing. An `ok` event resolves it. A later firing event reopens it without resetting the count or first sighting. Older events may update the first sighting and count. The current state and description follow the latest event. A write prunes resolved rows older than 14 days. Each owner retains at most 2000 groups, keeping firing and newer rows first. Deduplication receipts retain the key digest and receipt time for 30 days, independently of displayed rows. Writes prune older receipts. Replaying a receipt after that window can count the event again or recreate a pruned group.

`GET /api/v2/operator-alerts` requires the owner's password-backed browser session. It returns up to 300 groups, firing before resolved and newest first in each state; every firing crit and every one that asks the owner for something is among them, also beyond 300. When more are firing, those opened after the owner's mark come first, the oldest opening before the newer ones, and his mark never passes one that is left out. The response includes `totals` (`firing_action`, `firing` and `resolved`) and `truncated`. The total counts cover all listed groups. The route is watchable on the browser's existing live channel, which invalidates the snapshot after a committed change.

Core numbers every opening of an alert: when it starts firing, fires again after recovery or becomes critical. The number, `opened`, is close to the receipt time and always above every earlier one, so an alert that arrives late or carries an old time is still new. New means firing with a number above the mark. A repeat keeps its number. `PUT /api/v2/operator-alerts/seen` with `{"seen": …}`, the `opened` of an alert the owner was shown, moves his mark forward, never back and never past the newest opening. It needs the same browser session and the CSRF token. `GET` returns the mark as `seen`. The mark (`inbox:alerts`) and the numbers (`inbox:open:<alert id>`) are rows in `sidebar_read_marks`; the numbers of pruned alerts are removed.

## Producer and rollout

`packaging/tools/operator-alerts/orkestr-alerts-push` accepts JSON on stdin or a single alert via named arguments. Its pinned loopback client reads the protected `/etc/orkestr-operator-alerts/client.json` and the root-owned, mode-0600 `credential.json` in the same directory. The credential file contains only `service_token`. The client accepts only the configured Core peer and the alert POST. It sends once with a three-second network deadline.

The notify integration calls `queue` in `packaging/tools/operator-alerts/operator_alerts_notify.py`, which writes one file per event, with its event ID, to a root-owned spool. The systemd path in `packaging/tools/operator-alerts` starts `orkestr-alerts-drain` on a change and the companion timer retries every minute. It sends the events one by one, oldest first, and removes a file only when Core confirms that event with a receipt; Core ignores an event ID it already has. A transport failure, an authentication failure, HTTP 429 or a server error ends that pass. An event Core refuses stays, with an ALERT line, and does not hold up the others. Nothing expires. The spool holds at most 500 events; beyond that `queue` raises `SpoolFull` and the Inbox misses the event. The Inbox is a copy: a producer must deliver its alerts on its own way as well. Core has no authority over notify's delivery retry queue. The import CLI `packaging/tools/operator-alerts/orkestr-alerts-import-notify` reads currently firing warn and crit records from local notify state. It uses the event log to recover the first available sighting of each current incident and reuses stable event IDs between import and retry. Its `--dry-run` prints only the number of eligible alerts.

`0116_operator_alerts.sql` creates two new tables and indexes. `0117_operator_alert_credential.sql` preserves the coordinator checks from migration 0112 and resolves the effective `purpose` from the existing coordinator discriminator or the new conversation-free alerts discriminator. The adapter exchange still requires `purpose IS NULL`. The guarded inverse SQL lives in `crates/store-sqlite/src/notification/operator_alerts/rollback.rs`. Credential rollback requires zero alert-purpose credentials, including revoked ones. Storage rollback requires both alert tables to be empty. Roll out the checksums, guarded inverses and matching Core and UI through the release train.

The alert migrations follow cut retries (0113), Task Center enrollment (0114) and ledger goals (0115). The release candidate verifies that migration prefix. For an empty rollback, apply 0117 before 0116 in the same checked transaction.

| Migration | SQLx SHA-384 |
| --- | --- |
| `0116_operator_alerts.sql` | `14f64c657893d48cfe1059bedf88f52af5e6915a4cb39382c8b78c662805c70142f1a8ec61d0a4e5ffe264cfbbccfd0d` |
| `0117_operator_alert_credential.sql` | `756f057651450677047adfb50e72c67f581fdc57eda8e6dec19af94330b9e0e4a6792469fd47c7df4314db352018ae2f` |

**Changing the release.** `chat` and `name_only` are only for a Core that knows them. Upgrade Core first, then let the producers send them. Before going back: stop the producers from sending them, then with Core stopped drop the starts that wait, because an older Core would run them as ordinary ones:

```sql
UPDATE ledger_system_continuations SET state='cancelled',closed='replaced',deferral=NULL,retry_ms=NULL
 WHERE state='scheduled' AND task_id IN (SELECT id FROM ledger_tasks WHERE created_by='system' AND task_key GLOB 'alert:*');
```
