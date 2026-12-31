# Thread-bridge MCP

Core serves `/mcp` when `mcp-oauth.json` is present and valid. The public issuer
and protected resource can use the existing V1 origin via `public_origin`.
The edge must serve the owner consent pages on Core's configured browser origin.
This includes `/api/v2/mcp-oauth/connections`. A browser opening it gets an
owner page that lists the connected assistants, each with a Disconnect button.
API callers keep the JSON answer. A connection has no end date. If the V1 import
runs again, a V1 connection gets V1's end date back until Core's next start.
The SDK and stateless schemas come from `v1-live-server-20261217` of
Metastatebio/orkestr-v1-legacy. The adjacent fixtures retain the original schema
bytes and include replies from the pinned server using synthetic inputs. The
three file tools have changed since.

`thread_id` takes a thread ID, a conversation ID, or the exact name of a chat
while only one listed chat has it. An assistant's text cannot carry the lines
Core reads as chat rules or as a read-only turn; they are made plain words.

The OAuth store validates bearer and grant lifetime. Calls recheck the current
grant, and native admission checks the same bearer and thread in the write
transaction. An authorized send creates a Core input with delegated authorship.
The wait operation follows that input's own run within 45 seconds of receiving
the request, including body extraction and OAuth checks. The
message and its answer are shown in the thread's WhatsApp group
([inventory](../../../../../../docs/architecture/whatsapp-egress-inventory.md)):
in full in the owner's own group, as one line without the text in a group with
other people, unless the owner named that group for the full text. The field
`deliver_to_whatsapp` is still accepted and changes nothing.
The Core metrics listener exposes cumulative operation and error counts.
For the route switch it also counts each tool call by protocol era, operation
and outcome (`orkestr_mcp_tool_calls_total`: `ok`, `tool_error`, `unknown_tool`,
`deadline`). Calls refused for bad arguments, scope or an ended grant are
counted once, in `orkestr_mcp_request_refusals_total`. Labels never carry
arguments, ids or tokens.
The MCP Events subscriptions are retired as recorded in the W4-06 inventory.
SDK `initialize` and stateless `server/discover` return the same
`instructions`. They steer clients to incremental reads through `changesCursor`
and `read_changes`, one `send_message` per task, and a correlated
`wait_for_reply` that backs off on `still_working`.

The journal retains 10,000 changes per owner. The OAuth import can include the
V1 owner journal window so a V1 cursor stays valid within the retained range.
Comments are passive and use the V1 limit of 16,000 UTF-16 code units, including
valid texts above the Core conversation-post limit of 16,000 UTF-8 bytes.

`send_file_to_thread` stores a file like one sent on WhatsApp: sealed in the
chat's attachment store, with a copy in the attachment export directory for the
agents, up to 16 MiB of any type and without a malware scan. The stored file
and the message naming it (name, type, size, SHA-256) commit together. A
repeated `request_id` answers with the first message. The hourly limit and the
queue are checked before the copy is written; a copy whose message could not be
saved is in no list. The bytes come one of three ways:

- ChatGPT fills the `file` parameter (`openai/fileParams`). Core fetches its
  `download_url` over HTTPS on port 443 from the hosts in `file_hosts`, by
  default `files.openai.com`, `*.oaiusercontent.com` and
  `*.blob.core.windows.net` (a list in the config replaces these), from public addresses
  only and without redirects. A refused host is logged by name.
- `content_base64` with `file_name` carries up to 64 KiB in the call.
- Without a file the answer holds an upload link, `/mcp/files/#<secret>`. It
  opens a page to pick one file; a client with a shell sends it by `PUT` or
  `POST` to `/mcp/files/<name>` with the secret as bearer. The secret is never
  part of an address the server sees, so no log holds it, and Core keeps its
  hash only. The link serves one chat and one file for 15 minutes, also when the
  assistant's access token runs out meanwhile, but not after it or the grant was
  revoked. The first whole upload uses it up; one that breaks off leaves it
  valid. The page may send from `public_origin`; no other route accepts it. Links live in memory, so a restart ends them.
  Claude transfers files itself only for connectors in its directory; other
  connectors use this link.

Core lists the files agents can open in `files.tsv` in the export directory
(time, chat, name, type, bytes, SHA-256, path), without hidden and restricted
chats. Every Deep turn is told where it is.

`list_thread_files` and `get_thread_file` read the same files: what the chat's
agent attached and what was sent to it, for chats the assistant may read and
that are not restricted. A file without a local copy is not listed, nor a WhatsApp
file whose message is not in yet. The list comes 200 at a time (`offset`). Text
up to 4 MiB comes back in the answer. Other files come through a download link,
`/mcp/download/#<secret>`: it opens a page that saves the file, and a client with
a shell calls `/mcp/download/file` with the secret as bearer. The link works for
15 minutes and at most five downloads; each one checks the grant, chat and file
again.

A voice key lets one phone or watch ask by voice. The owner makes it on
`/api/v2/mcp-oauth/connections`, sees it once, and ends it there with
Disconnect; it has no end date. It is an access token for the resource
`/mcp/voice`, so `/mcp`, `/api/v2`, files and WhatsApp refuse it. Each key has a
voice chat of its own, which the app shows: questions and answers are posts
there and start no run.

- `POST /mcp/voice/turn` with `{"request_id":"...","text":"..."}` waits up to
  20 seconds. A repeated `request_id` answers for the first question; with
  another text it is refused with 409.
- `GET /mcp/voice/turn/{id}` waits as long for the same question. The id of an
  answer, as in a push, gives that answer.
- `GET /mcp/voice/latest` gives this device's newest answer, with its `id` and the
  time `at`.
- `PUT /mcp/voice/push` with `{"token":"<hex>","sandbox":false,"watch":false}`
  keeps the app's push address. `sandbox` is true for an app installed from Xcode,
  `watch` for the Watch app (`com.orkestr.hush.watchkitapp`, else
  `com.orkestr.hush`). The app sends it at every start.
- `GET /mcp/voice/today` gives what waits for the owner: `questions`, `blockers`
  (those of the owner first) and `inbox`, the entries that need an action. Each is
  null if it could not be read, else has up to 20 `rows` with `title`, `text`,
  `since_ms` and a `link` into the web app. A blocker also has `note` (who must act)
  and `goal`, a question `more` (further ones of its chat). The `more` of a group is
  the number of chats, blockers or entries left out. The text of a question,
  blocker or entry about a chat the key may not read is never given; questions and
  entries of such a chat are counted. An entry can still name a chat in its own words.

Core asks a Claude process without tools, memory, settings or a session
(`voice_ask` in `provider-broker`). A question has at most 3 rounds and 50 seconds,
two are worked on at a time, and a key asks 60 in an hour. The process is told a
few KB: earlier voice lines, open goals with what blocks them, and the chats
last used. It answers, asks for the last messages of one chat, or asks for a
note. Restricted, archived and hidden chats are not there for it, and lines
about passwords or secrets are left out. A question that holds one is refused and
not kept. The model names a chat by an id that Core made for this question; Core
checks again that the chat is still open, has the same name and is the only one
that sounds like it. Other voice chats are not offered.

A note is one short line of at most 400 characters, 10 in an hour for one key,
and not after a chat was read in the same question. Core writes its first line
and its author `v1_agent`, so it answers no approval. Note and spoken answer are
stored together; the answer is Core's own sentence with the chat and the exact
text. An answer is only taken as an action if it is exactly one closed JSON
object. A question that was cut off by a restart is `failed` and can be asked
again.

Each answer has a `status` (`answered`, `working`, `failed`, `none`) and
`spoken`, up to 600 characters without Markdown; `more` says that the voice chat
has the rest. Refusals carry a `spoken` sentence too. Two of them also have a
`code`: `secret` (400) for a question that looks like it holds a password or
secret, and `too_long` (413) for one over 4000 bytes. One that is both is a
`secret`, so the app may keep the words of a `too_long` one. A body over 64 KiB
is not read; it gets 400 without a code.

The app can sign in instead of asking for a pasted key: the same consent flow with
PKCE, one of the fixed clients `orkestr-voice-iphone` and `orkestr-voice-watch`,
the return address `com.orkestr.hush:/signed-in` and the resource `/mcp/voice`.
The code gives a voice key like the one above: no end date and no refresh
token. Each of the two has one device, chat and key for an owner: a new sign-in keeps the chat, and its key replaces the earlier one when the code is
exchanged. A second iPhone therefore needs a pasted key. An exchange with a wrong
value leaves the code unused. `/mcp-oauth/revoke` with the key signs out.

An answer the device did not fetch within a few seconds is announced by one push,
unless it is older than an hour. What a chat answers to a note within a day
becomes such an answer too, with the time the chat ended; it is kept out of what
the model is told. The push says only that there is an answer, and carries its
`id`. An answer counts as heard once Core gave it out, also when the line broke
on the way: the app asks `latest` when it opens. Addresses are in
`<home>/voice-push.json`; one goes when its key is disconnected or Apple says it
is gone. After a network error or a restart in the middle of sending, a push can
go out again; Apple is told to replace the first one. Pushes need
`<home>/apple-push.json`, owned by Core's user and mode 0600, and a restart:
`{"key_id":"...","team_id":"...","key":"<text of the .p8>"}`. Without this file
or without an address nothing is looked up, so answers to notes are only in
their chats.

Going back to a release without this: disconnect every voice key first, since a
key that stays works again after the next upgrade. Notes that wait are ordinary
inputs and would still run. Let them finish, or press Stop in their chats; they
are the queued `reasoning_inbox` rows whose message has a `request_key` like
`mcp:voice_%`. The two push files can stay; an older release does not read them.

For WhatsApp, enroll the native Orkestr account with `whatsapp_account_id` and
the original 64-hex-character `whatsapp_ref_key` to preserve opaque references.
The German read-only bridge uses `german_whatsapp` with the Core `owner_id`,
a loopback `base_url`, a private `token_file`, `owner_approved_at`, and the
optional `assistant_author_ids` and `label`. The OAuth grant must explicitly
include the requested account. The consent page lists each account the owner
has, and approving it grants exactly those. The native account counts as the
owner's when it is enabled and serves one of the owner's groups; the German one
when `owner_id` matches.

A grant stores only the names `orkestr` and `german`, not the account behind
them. Before changing `whatsapp_account_id` or pointing `german_whatsapp` at a
different account, disconnect every assistant that has WhatsApp access, on
`/api/v2/mcp-oauth/connections`. Otherwise its existing connection reads the
new account without the owner's approval. Connect it again after the change.

The German bridge health response must confirm the
expected identity and read-only operation.

The native account's record starts at its newest WhatsApp cut, reported as
`recordsSince`. `coverage` is never `complete` for a `since` before it, and
`completeAfter` is never earlier. An account without a cut, or whose intake
Core does not own now, reports
`known: false`, `complete: false` and null times. The answer can still list
older messages that Core received under an earlier cut.

To compare both complete discovery arrays again (the file tools and the description of
`send_message` differ), run
`node checks/tests/check_v1_mcp_schemas.mjs /path/to/legacy-checkout`
with dependencies installed from that checkout's lockfile. Tests use synthetic
bearers and do not require a Legacy service, vault, provider or WhatsApp login.
