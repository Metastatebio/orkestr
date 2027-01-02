# New WhatsApp chat

"New WhatsApp chat" creates a conversation and a WhatsApp group with the
owner's numbers. The WhatsApp Web leaf creates the group, and Core connects it
to the conversation. This needs Core to own the account's WhatsApp route
([route switch](route.md)); otherwise the
request answers `404 whatsapp_chats_unconfigured`.

## Request

`POST /api/v2/whatsapp-chats` takes the owner's password-signed-in browser
session and CSRF.

```json
{"client_request_id": "<uuid>", "name": "Chat name", "provider": "codex",
 "model": null, "reasoning_effort": "low", "workspace": "/absolute/path"}
```

- `client_request_id` is the idempotency key. A retry with the same id continues
  the same chat from its last completed stage. The same id with another name or
  workspace returns `409 whatsapp_chat_conflict`.
- Provider, model and effort become the conversation settings (revision 1). Claude
  is refused (`409 provider_unavailable`) when the server has no Claude turns.
- `workspace` (optional, absolute) is recorded with the chat. Which folder an
  agent works in stays operator configuration. The browser never assigns it.
- Participants never come from the browser.
  `GET /api/v2/whatsapp-chats` reports only `available`, `providers`, how many
  numbers a group gets (`participants`), and the owner's provisions.

## Stages

Each stage is idempotent and recorded in `whatsapp_chat_provisions`
(migration 0058). Stages only move forward. A failed stage records a code in
`error`, and the response is `202`. Reaching `ready` returns `201`. The stage
names are from the time of the older runtime and stay as stored.

| Stage (stored) | What happens |
| --- | --- |
| `conversation` (0) | the conversation, keyed by the request id |
| `settings` (1) | provider, model, effort (only while the settings are still defaults) |
| `v1_thread` (2) | nothing is created |
| `group` (3) | the leaf runs `create_group` with the provision's request id, the name as title and the owner numbers as participants and admins. The leaf journals the request and answers a retry from that journal, or settles an earlier attempt by reading the account's groups back. It never creates a second group for a request |
| `adapter_binding` (4) | with `agent_timers`, the conversation's agent-timer grant (issued once, `<grant_dir>/<conversation>.grant`, 0600); with `rules_dir`, the generated rules file `<rules_dir>/chat-<conversation>.md` (create-only, 0640); then Core enrolls the binding: ingress binding, owner aliases and egress binding in one transaction |
| `relay_pending` (5) | passed over |
| `ready` (6) | the binding is enrolled and the leaf reported the group. A group that holds only owner accounts then gets the chat's Orkestr icon as its picture, once and after the answer. If that fails, the chat is ready all the same |

- `remote_thread_id` holds the Core binding id. `v1_thread_id` holds
  `whatsapp-core:<binding id>`. Thread ids of the older runtime never contain
  `:`, so the two cannot collide.
- Every configured `participants` and `allowed_principals` entry becomes an owner
  alias with participant `owner` and label `Owner`, each once. So the chat takes
  messages from the numbers that Core added to the group, also when WhatsApp
  names them by their private `@lid` ID. `ready` needs at least one `@c.us` or
  `@lid` alias. Existing chats keep their aliases. There are no member aliases, and no
  verified owner-only membership is recorded. An operator records it after a
  fresh membership read shows only the owner's accounts.
- Codes: `whatsapp_owner_address_missing` (no configured `@c.us` or `@lid` owner
  address; no group was created), `whatsapp_leaf_unavailable` (no leaf session; nothing was sent),
  `whatsapp_group_unconfirmed` (the command was sent and no result came back;
  the retry asks the leaf journal), `whatsapp_group_outcome_unknown` (the leaf
  cannot prove whether a group exists), `whatsapp_group_failed`,
  `whatsapp_binding_refused` (Core does not own the account, or another binding
  holds the group), `conversation_archived` (the chat was archived meanwhile)
  and `whatsapp_route_changed` (begun before Core owned the route, with no group
  recorded, so one may already exist: an operator decides).

`GET /api/v2/whatsapp-chats/{id}/members` reads the group's current members
through the leaf (`group_metadata`) for the account on the verified chat
binding. Each member carries `admin` and `owner`. Owner accounts are the
configured owner numbers and the group's creator, which is the account Core
created the group with. `owner_only` is true when every member is an owner
account. `owner_sender` is true when the chat's sender list holds an owner's `@c.us`
or `@lid` address. `name` is the chat's present name; the provision keeps the name
it was created with. `status_footer` and `task_line` say whether its messages
carry the debug footer and the line with goals, tasks and questions
(`status_footer` is `null` while the chat has no stored policy). The operator's
finish helper uses all of these.

## Chat rules

The generated rules file names the conversation and group. It says that no
desktop is granted yet, that desktops, grants and shares come from Root, that
desk-login needs Root's setup first, and that timers do not go through the
older timer API. With `agent_timers` its Timers section is the chat's own agent
timer command (`docs/use/agent-timers.md`), so the chat's agent can list, pause,
resume, skip and cancel this chat's timers from the first message; without it,
Root changes timers. A retry never overwrites the file, so operators extend it
in place: a desktop section after granting a desktop, desk-login, business
rules.

Agents must not hand-roll these stages in scripts. Use
`POST /api/v2/whatsapp-chats`, or ask Root.

## Desktop (operator step)

A chat that needs a browser desk gets a desktop binding for its conversation
and a grant env file from `issue-desktop-grant.py` (root:<service group> 0640).
The operator then adds the desktop section, with the hold template, to the
chat's rules file.

While the owner shares all desks with all chats
([conversation resources](../use/conversation-resources.md#sharing-all-desks-with-all-chats)),
the binding needs no slugs: it reaches every desk.

## Name and group picture

Chat settings in the app have a name field and a button for the group picture.
Both routes take the owner's password-signed-in browser session and CSRF. They are the
only way Orkestr changes a group that holds other people.

- `PUT /api/v2/conversations/{id}/name` with `{"name": "Chat name"}` (1 to 100
  characters) renames the chat and then its WhatsApp group.
- `PUT /api/v2/conversations/{id}/group-picture` with `{}` sets the chat's
  Orkestr icon, drawn from its current name. `{"png": "<base64>"}` sets a PNG
  of at most 150 KB and 192 to 4096 pixels a side; WhatsApp shows its middle
  square.

The answer is the chat's `name` and what happened to the `group`:

| `group` | Meaning |
| --- | --- |
| `changed` | the group has the new name or picture |
| `refused` | WhatsApp did not accept it, mostly because the sending account may not change this group or is not in it; or the PNG cannot be drawn |
| `unknown` | sent without a clear answer; it can be repeated |
| `unavailable` | nothing was sent: WhatsApp is not connected or did not show the group in time, or Core does not own the account |
| `no_group`, `several_groups` | the chat has no WhatsApp group, or more than one; no group was changed |

The chat's own name changes in every case. A rename does not redraw the group's
picture. An archived chat answers `409 conversation_archived`. The chat's rules
file and its creation record keep the first name.

## Presentation

`/api/v2/conversations/{conversation}/whatsapp-presentation` corrects how
messages of one WhatsApp chat look. It takes the owner's password-signed-in
browser session; a machine token is refused.

- `GET` answers `revision`, `owner_only`, `footer_suppressed`, `reply_prefix`
  and `work_notices`.
- `PUT` takes `expected_revision` and all three values (`reply_prefix` may be
  `null`; at most 64 bytes). Every other stored value stays. The sender uses
  the new values from its next pass and repeats nothing already sent.
- `409 whatsapp_presentation_changed`: the revision moved; read again.
  `409 whatsapp_send_open`: a message is still queued or on its way and would
  be lost; try again.
- `404`: the owner has no such conversation with a WhatsApp chat on Core.

A new chat that holds only the owner starts with the debug footer, also when
the route manifest's `default_egress_policy` has `footer_suppressed: true`;
`append_debug_footer: false` there keeps it off for every new chat. The task
line of a new chat is on as well; the chat's settings turn it off.

The debug footer shows the owner's provider quota. Check `owner_only` before
turning it on. Work notices only appear in an owner-only chat. Switching them
starts the chat's observer over: the next reading is its new baseline.

## Archive

The owner archives any chat with "Archive chat" in its settings
(`POST /api/v2/conversations/{id}/archive`, see
[archive](../use/conversation-sidebar.md#archive)). That needs no
operator step. The older mark below is for provisions only.

`POST /api/v2/whatsapp-chats/{id}/archive` marks a provision archived. The row
and its links are retained.

## Private configuration

`ORKESTR_V2_WHATSAPP_CHATS_CONFIG` names a private file: 0600, owned by the
service user. A packaged service sets it with the plan key `whatsapp_chats`.
The packager copies only the path.

```json
{"participants": ["<owner number>@c.us"],
 "allowed_principals": ["<owner number>@c.us"],
 "max_outstanding_inputs": 24, "attachments": true,
 "rules_dir": "/absolute/rules/dir",
 "agent_timers": {"grant_dir": "/absolute/private/grant/dir",
                  "tool": "/usr/local/libexec/orkestr-agent-timer/agent_timer.py",
                  "v2_url": "http://127.0.0.1:<V2 port>"}}
```

`max_outstanding_inputs` defaults to 24. Unknown top-level settings are
ignored; an unknown one inside `agent_timers` is refused.
`rules_dir` is optional. When it is set, it must be an absolute
directory that the service user can write, and that the agents can read. `agent_timers` is optional and needs `rules_dir`; its paths are plain
absolute paths (they appear in a shell command) and `v2_url` is a loopback
URL. `grant_dir` belongs to the service user and is neither group- nor
world-writable.

Without this file the UI says that new WhatsApp chats
are not configured.
