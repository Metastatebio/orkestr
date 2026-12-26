# Conversation sidebar: activity order and sub-chats

The web UI sidebar lists every chat the owner has, newest activity first,
the way a messaging app does. One request, `GET /api/v2/sidebar` (owner
Bearer or browser cookie), returns the whole list. The UI polls it every
4 s. Nothing in it admits input, starts execution or grants authority.

## Entries

| Field | Conversation (`v2:<uuid>`) |
| --- | --- |
| `last_activity_ms` | newest event (`events.occurred_at`) or newest imported message |
| `preview` | latest owner message or accepted reply (the reply's last progress payload); imported history if there is no message |
| `unread` | accepted replies after `max(read mark, owner's latest message)` |
| `activity` | durable rows: an open window (opening/active/retiring), a running Fast role (`typing…`), a running Deep role or an opening window (`thinking…`), running Worker runs |
| `coordinator` | the working coordinator is in this chat |
| `parent_key` | the parent from durable lineage, else the saved V1 registry |
| `whatsapp` | the WhatsApp group name from the saved V1 registry |

`source`, `read_only` and `v1_status` always hold the same value. They stay
for app pages that are still open from before.

Previews are one line of at most 160 characters. Connector headers such as
`[WhatsApp: …]` are skipped. The list holds at most 400 entries
(`truncated`). A parent cut off by truncation leaves its children at the
top level.

Activity costs one durable window read per conversation. The Fast, Deep and
Worker roles are read only for open windows. Observation never sweeps or
reconciles a window. Fast replies live in the Fast store and do not count
toward unread or the preview.

## Saved V1 registry

`v1-registry.json` next to `ORKESTR_V2_DESKTOP_BROKER_CONFIG` holds
`{"saved_registry":{"threads":[...]}}`, private like that file. Chat names,
icons, WhatsApp group names, parents and old links come from it; it
is read once, when Core starts. A missing or unusable file means an empty
list: Core still starts and logs one
`ALERT orkestr-v2-server v1_registry_unusable`.

## Old V1 deep links

V1 links such as `/instance/ins_…/thread/thr_…` keep working on the Rust app's
domain. The public references are V1's (`packages/storage/src/public-references.js`:
a prefix and 22 base64url characters); V1 reports them as `publicRef` and
`canonicalPath` in its thread summary.

- `GET /instance/{ins}/thread/{thr}` (also with a trailing slash) answers
  `303` to `/#v1-link/{ins}/{thr}` without authentication and reveals nothing.
  Malformed references are a plain `404`.
- After sign-in the UI calls `GET /api/v2/v1-links/{thr}?instance={ins}` (owner
  only). A thread imported into a V2 conversation (lineage or archived source)
  answers `{"kind":"conversation","conversation_id":…}`. Anything else is
  `404`.
- The UI then replaces the fragment with the conversation's own. When a link does
  not resolve, it says so and keeps the default conversation.

## Read marks

`PUT /api/v2/sidebar/read {"key": "...", "marker": N}` (cookie + CSRF, or
Bearer) stores the owner's last view. The marker is the
conversation sequence and is refused past the current sequence. Marks only move forward: a database trigger
refuses moving one back, and an older mark is a no-op. The UI marks the open
entry at every poll in which its marker advanced or it shows unread.

## Archive

`POST /api/v2/conversations/{id}/archive` archives a chat for good. "Archive
chat" in the chat's settings uses it after one confirmation. Only the owner's
own password sign-in may call it (cookie + CSRF); service sessions and machine
tokens are refused. `GET` answers `{"name": …, "archived": …, "whatsapp_link":
…}`; the link field is absent for a chat without one.

Archiving, in one transaction:

- switches the chat's WhatsApp link off: Core ignores incoming messages and
  sends nothing. What was queued is refused. One message already handed to the
  leaf may still go out; it is never tried again;
- pauses all timers of the chat without an end;
- hides the chat from the list, the Task Center and Needs You. Its history
  opens by its URL and under "Show system threads".

An archived chat takes nothing new. Messages, posts, timers and a new WhatsApp
link are refused with `conversation_archived`; the app shows no composer and no
"Resume all". A capability alert for the chat goes to the operator instead. The
answer to a question the chat had asked another chat stays recorded with the
question and starts no run.

**A partly sent reply.** Archiving is refused while one part of a reply is out
and another still waits, because cutting it there would block the next route
change of the whole account. The answer says why it waits:

- `archive_reply_sending`: the parts are going out now. An unconfirmed text
  holds the next part for one minute, an unconfirmed file for three; then the
  rest goes out and the chat can be archived;
- `archive_whatsapp_disconnected`: they go out once WhatsApp is connected;
- `archive_sending_held`: nothing moved for five minutes although WhatsApp is
  connected, or the chat's link was already off. The operator has to find what
  holds the chat's sending.

Repeating the request changes nothing. The state is the chat's hidden entry
with one of two exact reasons that only archiving writes. A Core start accepts a
switched-off link only with the one that says archiving switched it off. It
skips an archived chat of the route manifest that has no link yet, with a log
line, and starts the others.
`PUT /api/v2/sidebar/visibility` can neither write such a reason nor change the
entry of an archived chat.

**Operator: bringing a chat back.** There is no route, no command and no tested
way. Never edit the database by hand: removing only the entry, or changing only
the link, makes the next Core start refuse WhatsApp for all chats.

**Operator: going back to an older release.**

- One release back is safe: that release already starts with archived chats. It
  still accepts new posts to them; they stay in Core and nothing goes to
  WhatsApp. Exception: that release does not know skipped chats and refuses
  WhatsApp for all chats if the current cut was opened without one. Take the
  chat out of the manifest and the handover first.
- Don't go back two releases while a chat of the WhatsApp route is archived.
  There is no tested way to bring it back yet; fix forward instead. An archived
  chat that is not in the route manifest does not block the start.

## Sub-chats and lineage

V1 worker sub-threads (`threadKind: worker`, `parentThreadId`, for example
`worker-<parent>-<id>` "Parent / Worker 1") are grouped under their parent:

- A group is collapsed by default and sorts by the newest activity of any
  member.
- A collapsed parent shows the unread replies and the working state of its
  sub-chats.
- Selecting a sub-chat opens its group.

An imported conversation keeps its parent link in durable lineage. The
`conversation_lineage` table was added in migration 0057:
`PUT /api/v2/conversations/{id}/lineage {source_instance, source_thread_id,
source_parent_thread_id}`.

- **Write-once.** An identical replay returns `200`, a first write `201`, and a
  different lineage `409 lineage_conflict`. Triggers refuse updates and
  deletes.
- **Validated.** The source must be one of the conversation's archived history
  sources. Otherwise the request fails with `409 lineage_source_not_imported`.
- **Recorded at import.** `thread_history.py v2-import` records lineage after
  every applied import. The bundle registry now keeps `threadKind` next to
  `parentThreadId`. Task agents never get a parent.

Until lineage is recorded, the sidebar fills the parent from the saved V1
registry.

## Sub-chat toggle placement

A parent's sub-chat toggle (`N ▸`) sits at the right edge of its row. Earlier
the toggle sat at the left and pushed the parent's avatar and name to the
right, so a top-level chat with sub-chats (for example "Orkestr Rust") looked
indented under the chat above it. The data was correct; only the rendering
misled. Top-level rows now always share one avatar column (checked headlessly),
and only real sub-chats are indented, with a guide line.

## Chat icons

Chats show their Orkestr icon from the V1 app: "ORKESTR" over the chat name,
or "W<n>" for worker sub-threads, on the green WhatsApp-style disc.
`GET /api/v2/thread-icons/{thread}` (owner cookie or Bearer) serves it for
the V1 thread of an imported conversation. Other chats keep their initials.

- **V1's saved picture.** When the operator makes V1's saved icon directory
  readable (`ORKESTR_V2_V1_CHAT_ICONS_DIR=<V1 home>/whatsapp-bridge/outbound-media/chat-icons`),
  the server serves V1's own JPG. The file is found through V1's association:
  `<name>-<sha1(chatId:title)[..10]>.jpg`, where the title is the binding
  display name.
- **Drawn icon.** Otherwise, and for chats V1 never saved a picture for, the
  server draws the same SVG with V1's algorithm. Long lines are squeezed
  into the canvas when V1's narrow font is unavailable.
- **Label.** As in the V1 web UI, the binding display name labels a chat
  (or its chat id, if there is no display name), and a worker uses its
  thread name.

## Composer: Enter, Attach and Paste text

- **Enter and Shift+Enter.** Enter sends; Shift+Enter inserts a newline.
  Enter never sends while an input method is composing (`isComposing`, or
  keyCode 229) or while the composer is busy.
- **Attach.** Opens the file picker: up to 8 files, 1 GB each, sent encrypted
  (`encrypted-browser-uploads.md`).
- **Paste text.** Opens a box for long text, which is attached as
  `pasted-text-<time>.txt`. Files upload at once and show as removable chips
  until the message is sent.
- **Small unencrypted uploads** (`POST /api/v2/conversations/{id}/message-attachments`):
  - **Storage.** The server stores the files in the conversation attachment
    store, idempotent per request key.
  - **Local copy.** It writes each file, readable by the group, as
    `<dir>/<conversation>/<sha256><ext>`. `<dir>` is
    `ORKESTR_V2_ATTACHMENT_EXPORT_DIR`, or `<home>/message-attachments` by
    default; the group is `ORKESTR_V2_ATTACHMENT_EXPORT_GROUP`. The provider
    must be able to read that directory.
  - **Note.** The server returns a note in the WhatsApp adapter's format:
    file name, type, size, reference and local file. The composer appends
    the note to the message, so the model opens the file with its file or
    image tool. The note is part of the frozen input, so a retry resends the
    same text.

## Work slots

The owner-wide "N of M work slots in use" line is no longer shown in the chat
list. It remains in a conversation's "Connection and work details"
diagnostics.

## Message times and receipts

Every message shows its time in Europe/Berlin, with EU summer time: switch
at 01:00 UTC on the last Sunday of March and of October. Today's messages
show `16:42`; older ones `21 Oct, 16:42` or `21 Oct 2025, 16:42`. Hovering
(title) or tapping the time shows the full date (`Tue 21 Oct 2026, 16:42:05 CEST`)
and any recorded receipts.

- **Native conversations.** `GET /api/v2/conversations/{id}/message-times?after=&limit=`
  returns the durable event time (`events.occurred_at`) of each owner input
  (`message_accepted`) and each accepted reply (`execution_accepted`), keyed
  by conversation sequence.
- **Archived (imported) messages** show their V1 `createdAt` the same way.
- **Nothing is inferred.** A receipt without a recorded time shows no time.
