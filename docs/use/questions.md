# Questions to you

Task Center and the Needs you strip are navigation views of canonical ledger
requests. A card identifies the question, whether it blocks work and what its
answer enables. Its primary action is **Open in thread**. Opening a card does
not send input, record an answer, create work or approve an action.

The URL `#conversation/<conversation-id>/request/<request-id>` selects the
original conversation and opens that request's context beside its normal
history. There is one normal composer for discussion. The contextual answer,
choice and approval controls are deliberate decisions about that request.
A question such as “Why?”, a request to edit a draft, “looks better” or a bare
“yes” in the web composer is ordinary conversation.

## Canonical publication and source repair

For blocking information or choice questions on a task linked to an active
goal, `request-open --in-thread` prepares the question for the accepted final
reply. Each exact `R-n question` line can stand anywhere in the reply, on a line
of its own and without indentation; the whole line may be bold. A line in code,
in a `>` quote or in a `[Replying to …` block cannot publish a request. Changes
of the task or goal since the preparation do not matter as long as the task is
open and the goal is active. Acceptance records the canonical request and its accepted
completion-event source together, without creating a conversation post.

For other questions and source repair, the agent tool exposes:

```text
request-publish --key sample-address --task TASK_ID --kind information \
  --question 'Which address belongs on the sample report?' \
  --context 'The final report needs the confirmed shipping address.' \
  --after-answer 'Finish the report and verify its three sections.'

request-attach-source REQUEST_ID --revision 1 --source-kind result \
  --source-id COMPLETION_EVENT_ID
```

`request.publish` calls the existing canonical request implementation and
publishes its complete question, context, choice labels, recommendation, action
summary and next step in one database transaction. A reserved `agent` post
author and the label `Task question` preserve truthful attribution. The post is
visible through the ordinary conversation-post API. It is not owner input and
does not start a provider run. The existing post delivery journal handles
WhatsApp delivery, deterministic export identity and acknowledgement retries.
Agents must not repeat the published question in their final reply.
Each question uses one publication path. A prepared key cannot also create an
immediate post or another legacy request. If acceptance-side source publication
fails, its accepted reply remains visible and the preparation stays in agent
reconciliation. The next turn of the chat is told in a plain line that the
question is not recorded. `request-record R-n` then records it with its prepared
ID and number, without asking again, if the accepted reply has the question in
plain text, the task is open, the goal is active and the question has not
expired. Core refuses it once the owner has written in the chat since: his
message may already be the answer. Core does not see what he types directly
into an attached terminal. The chat then goes on with that answer, or
asks again with the same key, which keeps the number. A question that is
recorded late is listed under open questions and in the daily list like any
other.

The request key remains stable. Replaying a lost command acknowledgement returns
the stored receipt. Repeating unchanged content with a new command ID neither
reposts nor reopens it. Changing a published question or action creates the
normal new request revision and a new source for that revision. Each revision
keeps its original source. A source publication failure rolls back the request,
event, source and receipt together.

To adopt an existing question while registering it, add `--source-kind` and
`--source-id` to `request-publish`. To repair an existing unlinked request, use
`request-attach-source`. Source kinds and IDs are:

| Kind | Stable identity |
| --- | --- |
| `post` | Conversation-post UUID |
| `result` | Accepted completion-event UUID |
| `update` | Visible update payload UUID |

Core reads the source in the authenticated request's own conversation, using
the same accepted-result/update visibility checks as transcript quoting. The
actual source must contain the exact question. It records the source identity
and text digest, not a copied replacement message. A foreign, removed, silent,
missing or mismatched source is refused.

Source repair cannot add or replace a task link or current source, alter the question,
change its revision, erase its answer, reopen an answered request, or dispatch
work. Adoption with changed existing request content is refused. Repeating an
old unlinked request without a source is also refused, so a retry cannot resend
an old question. Repair is explicit; there is no fuzzy historical matching or
assumption that a prior conversation approved an action.
An optional task argument can affirm an existing link only. Changing where a
future answer continues uses the owner browser's `request.link_task` command,
which requires the current request and task revisions and exact approval digest.
It advances the request revision, preserves the canonical source and its digest
for that revision, and records no answer or continuation. A canonical Result
requires its exact accepted-message anchor; Post and Update sources are read
and verified directly in the same conversation. Without a canonical source,
legacy in-reply requests still require their original plain opening question.

## Reading old context

`GET /api/v2/conversations/<conversation-id>/ledger/requests/<request-id>` is an
owner-authenticated, read-only endpoint. It returns one canonical request plus
its source and original text, even when that source is older than the newest
transcript page. This is a bounded direct read, not an unbounded history crawl.
It does not load neighboring timeline messages. A missing or changed source
is reported as unavailable. Known sources whose original text is unavailable
do not expose confirmation controls. Legacy requests without a source still
show their canonical details and can be repaired separately.
Accepted-result sources also offer **View original message**, preserving the
bounded historical transcript fetch and the old accepted-question permalink.
Beside that focused original message, **Open R-n request** returns to the
canonical request details and their existing controls. This covers the
source-adjacent decision flow without adding another answer form or composer.
Both directions are read-only navigation and leave ordinary discussion active.
Focusing a request or its accepted source collapses the duplicated Needs you
cards. The header pill restores access to other requests. This does not save a
Hide preference, and expanded context leaves room for the original transcript.

Both request and conversation are scoped to the authenticated owner. The
browser transport permits exactly this GET shape and refuses mutation methods
or additional query parameters. The original source is rendered as ordinary
rich text. Cards, badges and the selected request continue to use the existing
live Needs you snapshot; an accepted answer removes the same request from
all open-card views. A response being checked is labelled accordingly rather
than asking the owner to answer again.

## Explicit answers and approval authority

The conversation has one Message composer. Information, review, access and
direction requests offer **Answer this request**, which explicitly changes
that composer to **Send answer** mode. **Discuss instead** restores ordinary
discussion and preserves the draft. Opening a request never activates answer
mode. Switching threads or authenticated sessions clears the intent; returning
to the thread does not re-arm it. Attachments and quoted replies stay available
through ordinary discussion, with a visible instruction to send them before
the scoped text answer rather than silently dropping them.

Answer mode and the inline approval/choice buttons send the existing
authenticated `request.respond` command, current request revision and, for
approval, current action digest. They preserve drafts across live revisions
and require the owner to acknowledge changed request details before submitting.
A failed or uncertain send keeps the answer draft and idempotent retry key;
success clears only the submitted draft if it has not been edited meanwhile.
Navigation is never confirmation. Approval records the owner's decision; it
does not itself execute the action.

Answers opened with an accepted-message anchor retain that exact identity and
submit it for transaction-time validation. A refresh that loses or replaces
the anchor blocks the existing answer intent instead of silently turning it
into an unanchored answer. Canonical Post and Update sources are re-read with
their stored conversation, revision and text digest on browser submission.
Removing or changing source content keeps its source obligation and request
open; no answer or continuation is recorded. The UI refreshes the context,
explains the refusal and preserves the draft. Existing unanchored command
serialization and explicit non-browser answer channels remain compatible.

The original-thread context renders the request's existing durable answer,
including when a pause or another blocker prevents admitting a continuation
input. This reads the canonical response journal; it creates no second reply,
execution input or conversation journal. Existing continuation rules remain
unchanged.

An authenticated web composer can also carry an explicit versioned form:

```text
R-1@2 answer: Example street 1
R-2@1 choose: plain
R-3@4 approve: <exact current action digest>
R-3@4 decline: <exact current action digest>
```

These are backend forms for explicit scoped answers. The UI supplies revision
and digest through controls, so owners do not need to type them. The binder
accepts these forms only from genuine browser-composer provenance, not generic
API messages, bearer hints, relayed agents or edited/deleted sources. The
accepted owner message carries its existing continuation; binding adds no
second owner input or execution queue item. Stale revision/digest, ambiguous
words and discussion leave the request open.

Existing explicit WhatsApp approval channels remain supported. For a newly
source-linked information request, a WhatsApp reply starts with its request
reference, or uses an explicit `Answer:` marker with its delivered question
context.
The footer shows a question once per revision and never says how to word an
answer. A message that starts with the number of an open question of its chat
(`12 - …`, `12: …`, `12 -> …`, `12-We …`, `#12 …`) answers it without a quote; `12 …`
does so only with a plain yes, no or option. A refusal closes the question. Several
numbered lines are several answers, each to an open question that was shown in the
chat. A line that is no clear answer, or whose number is not open, records nothing and
does not stop the others: the agent of the chat reads which lines are left. A yes to an
approval counts only if every other line is clear and starts with a number, because
another line can be its condition. Ranges, times and
figures (`12 people`, `12-15`, `12:30`) are ordinary text. A question back (`12 - is it
ready?`) is never an answer: about a question of another chat, that chat gets the words
and the question stays open.
A quoted “Why?” or “looks better” is discussion. Legacy unlinked information
requests retain their existing answer handling.

An answer counts in any wording. The agent that serves the chat records it
with `request.bind_message` and names the owner's message as the proof; one
message settles a second request only when the agent repeats the call with
`covers_several`. Core refuses
unless the message is the owner's own (its own WhatsApp intake or the web
composer; no timer, note, system input, connector, API client or other person),
arrived after the request's current text was shown, and does not refuse, quote
an earlier text, or name only other requests. The automatic binder follows the
same proof and receive time. In a chat on WhatsApp, shown means that WhatsApp
had taken a message with the request before the answer arrived. WhatsApp knows
whole seconds only: an answer or a card from the second in which the text
changed does not count for the changed text. The owner's words are stored with
the answer.

The message may be older than the turn or stand in another conversation of the
same owner. The agent of the asking chat can cite it, and the agent of the chat
where it stands can record it for the asking chat: `snapshot` lists open
approvals of other chats that the input names in `named_elsewhere`. The asking
chat then gets the answer as its own input, like an answer on the web, and only
that chat does the work. Agents record first and act once on the accepted
answer; a repeated record gives no new permission.
No text tells the owner how to word an answer, and an unclear answer gets no
automatic post: the agent asks about the matter once.

The same checks hold for every other question, with these differences. The
message must stand in the chat that asked. For a choice the agent names the
option, and the card shows it with the owner's words; Core refuses when the
message is only a question back, only the name of another option, or a refusal
where the agent read the recommended option. With several open questions, a
bare "Go" or "yes" that names or quotes none of them answers only the one asked
last. Core's own questions do not count here.
