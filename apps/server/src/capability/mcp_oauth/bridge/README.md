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
WhatsApp reply goes through the thread's eligible native binding, if present.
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

A voice key lets one phone or watch ask one chat. The owner makes it on
`/api/v2/mcp-oauth/connections`, sees it once, and ends it there with
Disconnect; it has no end date. It is an access token for the resource
`/mcp/voice` under a grant that names one conversation, so `/mcp`, `/api/v2`,
files and WhatsApp refuse it. Its input has the author `v1_agent`: a spoken
"yes" is not the owner's answer to an approval.

A lost device must not reach a chat with a shell. So a key can be made, and
works, only for a chat listed in the package's `beta.json`:
`"voice_conversations": ["<conversation id>"]`. Such a chat reads other chats
and sends notes, nothing else. It needs the `claude` and `managed_host`
profiles and Claude as the chat's provider; Codex is refused, because its
native has no start without a shell. The chat has no Fast lane and no Workers.

| Layer | Limit |
| --- | --- |
| Claude start (`codex_service/voice_chat.py`) | No built-in tools, no settings files, no `@file` reading; only three Root tools |
| Root manager | Refuses other launchers, tools and requests before it records them |
| Core (`window_runtime/voice_chat.rs`) | Refuses every request but the list, read and note commands |

The vault tool is one of the refused requests, so the rule that every chat may
give itself a vault entry does not reach this chat.

Each note starts with a line that says it is dictated and not an approval. A
broken `beta.json` stops the package; a chat that is no longer listed answers
no voice key.

- `POST /mcp/voice/turn` with `{"request_id":"...","text":"..."}` waits up to
  20 seconds. A repeated `request_id` answers for the first question; with
  another text it is refused with 409.
- `GET /mcp/voice/turn/{id}` waits as long for the same question.
- `GET /mcp/voice/latest` gives the chat's newest answer from Core, not from an
  imported archive.

The key's chat is found by its Core conversation id only. Every read checks
that the chat is listed and not restricted, and the key once more before an
answer goes out. One key has at most 3 requests at a time, all keys 12;
two of them use the database at the same time.

Each answer has a `status` (`answered`, `working`, `done`, `failed`, `none`)
and `spoken`, up to 600 characters without Markdown; `more` says that the chat
has the rest. Refusals carry a `spoken` sentence too.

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

To compare both complete discovery arrays again (the file tools differ), run
`node tests/check_v1_mcp_schemas.mjs /path/to/legacy-checkout`
with dependencies installed from that checkout's lockfile. Tests use synthetic
bearers and do not require a Legacy service, vault, provider or WhatsApp login.
