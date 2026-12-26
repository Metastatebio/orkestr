# New WhatsApp chat from the Rust UI

> Operator reference. Stage and field names below are internal identifiers (the server and relay still use the older "V1" and "V2" names); the owner and the chat agents are shown plain wording only.

"New WhatsApp chat" is the Rust UI counterpart of V1's
`orkestr create "<name>" --wa-participant …`. It creates a native V2
conversation and a WhatsApp group with the owner's numbers. The group's V1
thread is delegated to that conversation from the start, so the group talks to
the Rust app.

## Request

`POST /api/v2/whatsapp-chats` takes a browser owner session and CSRF.

```json
{"client_request_id": "<uuid>", "name": "Chat name", "provider": "codex",
 "model": null, "reasoning_effort": "low", "workspace": "/absolute/path"}
```

- `client_request_id` is the idempotency key. A retry with the same id continues
  the same chat from its last completed stage. The same id with another name or
  workspace returns `409 whatsapp_chat_conflict`.
- Provider, model and effort become the conversation settings (revision 1). Claude
  is refused (`409 provider_unavailable`) when the server has no Claude turns.
- `workspace` (optional, absolute) is recorded with the chat and becomes the V1
  thread's `cwd`. Worker command execution in a directory stays operator
  configuration (`workspace_exec` in the beta config). The browser never assigns
  it.
- Participants, accounts and the adapter token never come from the browser.
  `GET /api/v2/whatsapp-chats` reports only `available`, `providers`, how many
  numbers a group gets (`participants`), and the owner's provisions.

## Stages

Each stage is idempotent and recorded in `whatsapp_chat_provisions`
(migration 0058). Stages only move forward. A failed stage records a code in
`error`, and the response is `202`. Reaching `relay_pending` returns `201`.

| Stage | Done by |
| --- | --- |
| `conversation` | V2 conversation keyed by the request id |
| `settings` | provider, model, effort (only while the settings are still defaults) |
| `v1_thread` | V1 `POST /api/threads` with the provision's own fresh id. V1 returns an existing thread when the *name* matches, so a different id stops with `v1_thread_name_taken` instead of taking that thread over |
| `group` | V1 `POST /api/connectors/whatsapp/thread-groups` with the owner numbers (admins) and `mirrorToWhatsApp: false`. V1 journals the operation and reuses the bound group on a retry |
| `adapter_binding` | with `agent_timers`, the conversation's agent-timer grant (issued once, `<grant_dir>/<conversation>.grant`, 0600); with `rules_dir`, the generated rules file `<rules_dir>/chat-<conversation>.md` (create-only, 0640), then adapter `PUT /bindings/<route>` (create-only, `enabled: true`) with the onboarding template below. `excluded_public_ids` lists the V1 thread's existing user inputs (none for a fresh thread) |
| `relay_pending` | V1 `PUT /api/threads/:id/binding` with `remoteBackend`, `remoteThreadId`, `remoteRuntimeEnabled: true`, `remoteMirrorEnabled: true`, `mirrorToWhatsApp: false`, read back and checked |
| `ready` | the operator registered the group with the scoped relay (`POST /api/v2/whatsapp-chats/{id}/relay-registered`) |

The sidebar links the new conversation to its V1 thread, so the group appears
once, as the V2 chat. Old V1 deep links to the thread open the conversation.

## Onboarding template

Every new binding gets the same setup as a hand-onboarded chat:

| Field | Value |
| --- | --- |
| `fast_reply_policy` | `owner_only` (config `fast_reply_policy`); a retired compatibility field, still stored and sent unchanged. It is not shown to the owner or written into the chat rules |
| `max_outstanding_inputs` | 24 (config `max_outstanding_inputs`) |
| `participants` | `[]`: only the owner instructs the chat |
| `owner_only_verified` | `false` |
| `instructions_path` | the generated rules file, when `rules_dir` is configured |

The generated rules file names the conversation, thread and group. It says
that no desktop is granted yet, that desktops, grants and shares come from
Root, that desk-login needs Root's setup first, and that timers do not go
through the older timer API. With `agent_timers` its Timers section is the chat's own agent
timer command (`docs/v2/agent-timers.md`), so the chat's agent can list, pause,
resume, skip and cancel this chat's timers from the first message; without
it, Root changes timers. A retry never overwrites it, so operators extend it in place: a
desktop section after granting a desktop, desk-login, business rules.

`owner_only_verified: true` is never set at creation. An operator sets it after
a fresh membership read shows only the owner's accounts in the group. If the
group has other members, the operator lists them in `participants` instead.

Agents must not hand-roll these stages (V1 thread, group, adapter `PUT`) in
scripts. A hand-written binding skips this template. Use
`POST /api/v2/whatsapp-chats`, or ask Root.

## Relay registration (operator step)

Inbound group messages reach V1 (and through the delegation, V2) only for groups
in the scoped relay allowlist. That allowlist is `all-threads.json` and
`relay-only.json`, plus the DE owner-groups config. The group map is hash-bound
to the transport journals. Adding a group means four steps:

- append the group;
- migrate each journal's `group_meta.contract`;
- restart the WA worker, the relay and the DE bridge in a quiet window;
- run the probe.

This briefly interrupts routing for every group. A browser request therefore
never triggers it. The private ops runbook (`deployments/thread-migration/new-chat/`
in the ops repository) registers pending chats with these guards:

- no active turn on delegated threads;
- zero `sending`/`uncertain` sends;
- the deploy lock is free;
- backups and contract checks first;
- an observation check of every group afterwards.

The runbook then marks the chat `ready`. Registration without restarts is a
follow-up V1 change.

## Desktop (operator step)

A chat that needs a browser desk gets a desktop binding for its conversation
and a grant env file from `issue-desktop-grant.py` (root:<service group> 0640).
The operator then adds the desktop section, with the hold template, to the
chat's rules file.

While the owner shares all desks with all chats
([conversation resources](conversation-resources.md#sharing-all-desks-with-all-chats)),
the binding needs no slugs: it reaches every desk.

## While Core owns the WhatsApp route

When the [route switch](../architecture/whatsapp-route-switch.md) has moved
the configured account to Core, the same request runs without the older
runtime, the relay or the adapter. The request, its idempotency key and the
`201`/`202`/`409` answers stay the same. The route is checked on every request
from the account's route report. Without the route selector, or while the
adapter route owns the account, the stages above run unchanged.

Creating a group on the Core route requires the owner's password-signed-in browser session.

| Stage (stored) | On the Core route |
| --- | --- |
| `conversation` (0) | as above |
| `settings` (1) | as above |
| `v1_thread` (2) | the provision belongs to the Core route. Nothing is created |
| `group` (3) | the WhatsApp Web leaf runs `create_group` with the provision's request id, the name as title and the owner numbers as participants and admins. The leaf journals the request and answers a retry from that journal, or settles an earlier attempt by reading the account's groups back. It never creates a second group for a request |
| `adapter_binding` (4) | the agent-timer grant and the rules file exactly as above, then Core enrolls the binding: ingress binding, owner aliases and egress binding in one transaction |
| `relay_pending` (5) | not used: no relay registration |
| `ready` (6) | the binding is enrolled and the leaf reported the group. `201` |

- `remote_thread_id` holds the Core binding id, the same id the route switch
  uses for a switched adapter binding. `v1_thread_id` holds
  `whatsapp-core:<binding id>`. Thread ids of the older runtime never contain
  `:`, so the two cannot collide, and the sidebar finds no older thread to link.
- The binding gets the template's audience. Every configured
  `allowed_principals` entry becomes an owner alias with participant `owner`
  and label `Owner`. There are no member aliases (`participants: []`), and no
  verified owner-only membership is recorded (`owner_only_verified: false`).
  The pending limit is `max_outstanding_inputs` and attachments follow
  `attachments`.
- Codes of this route: `whatsapp_leaf_unavailable` (no leaf session; nothing
  was sent), `whatsapp_group_unconfirmed` (the command was sent and no result
  came back; the retry asks the leaf journal), `whatsapp_group_outcome_unknown`
  (the leaf cannot prove whether a group exists), `whatsapp_group_failed`,
  `whatsapp_binding_refused` (Core does not own the account, or another
  binding holds the group), `conversation_archived` (the chat was archived
  meanwhile) and `whatsapp_route_changed`. The last one means the
  provision was started on the adapter route and has no group recorded, so
  that route may already have created one. An operator decides.
- A chat started on the Core route is refused on the adapter route
  (`409 whatsapp_route_changed`). Moving the account back to the adapter
  route leaves such a chat without transport until Core owns the account
  again.
- `adapter_url`, `adapter_token` and `remote_backend` stay in the
  configuration and are not used on this route. `GET /api/v2/whatsapp-chats`
  reports `available` when the configuration exists and either the older
  runtime client is configured or Core owns the route.
- `GET /api/v2/whatsapp-chats/{id}/members` reads the group's current members
  through the leaf (`group_metadata`) for the account on the verified chat binding. Each member carries `admin` and `owner`.
  Owner accounts are the configured owner numbers and the group's creator,
  which is the account Core created the group with. `owner_only` is true when
  every member is an owner account. The route answers only while Core owns the
  account. The operator's finish helper uses it for its member check.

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

The debug footer shows the owner's provider quota. Check `owner_only` before
turning it on. Work notices only appear in an owner-only chat. Switching them
starts the chat's observer over: the next reading is its new baseline.

An edit can block handing the chat back to the Legacy sender. The handback
closes every export under the policy revision it was planned with, so one
refused or expired send from before the edit refuses it (`policy_moved`). This
ends when the handback itself is retired with the final close of the switch.

## Archive

The owner archives any chat with "Archive chat" in its settings
(`POST /api/v2/conversations/{id}/archive`, see
[conversation-sidebar.md](conversation-sidebar.md#archive)). That needs no
operator step. The older mark below is for provisions only.

`POST /api/v2/whatsapp-chats/{id}/archive` marks a provision archived. The row
and its links are retained. The operator retires the V1 thread, revokes the
adapter binding (file edit) and removes the group from the relay allowlist.

## Private configuration

`ORKESTR_V2_WHATSAPP_CHATS_CONFIG` names a private file: 0600, owned by the
service user. A packaged service sets it with the plan key `whatsapp_chats`.
The packager copies only the path. The V1 side uses the existing loopback client
(`ORKESTR_V2_DESKTOP_BROKER_CONFIG`).

```json
{"adapter_url": "http://127.0.0.1:<adapter port>", "adapter_token": "<adapter token>",
 "remote_backend": "<V1 remote backend key>", "participants": ["<owner number>@c.us"],
 "allowed_principals": ["<adapter owner principal>"],
 "receiving_account_id": "<V1 account>", "reply_account_id": "<V1 account>",
 "reply_prefix": null, "max_outstanding_inputs": 24, "attachments": true,
 "fast_reply_policy": "owner_only", "rules_dir": "/absolute/rules/dir",
 "agent_timers": {"grant_dir": "/absolute/private/grant/dir",
                  "tool": "/usr/local/libexec/orkestr-agent-timer/agent_timer.py",
                  "v2_url": "http://127.0.0.1:<V2 port>"}}
```

`fast_reply_policy` defaults to `owner_only` and `max_outstanding_inputs`
defaults to 24. `rules_dir` is optional. When it is set, it must be an absolute
directory that the service user can write, and that the adapter and the agents
can read. `agent_timers` is optional and needs `rules_dir`; its paths are plain
absolute paths (they appear in a shell command) and `v2_url` is a loopback
URL. `grant_dir` belongs to the service user and is neither group- nor
world-writable.

Without this file, or without the V1 client, the UI says that new WhatsApp chats
are not configured.
