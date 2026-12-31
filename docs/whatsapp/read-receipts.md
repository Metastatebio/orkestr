# WhatsApp read receipts and "typing…"

Both are on for every enabled chat of an account that Core serves. There is no
switch; the `read_receipts_enabled` column of the ingress bindings is not used.

The leaf asks Core for `chat_signals` every 2 seconds. Core answers from its
ingress and run rows and writes nothing:

- `accepted`: all messages Core durably accepted in the last hour. The leaf
  sends the read receipt for exactly these messages, once per session. A message
  Core did not accept stays unread. In a group, WhatsApp shows the blue ticks
  once every member has read the message.
- `working`: a message of the chat is queued, or the Deep run that took it holds
  a valid lease. The leaf repeats "typing…" every 8 seconds and clears it when
  the work ends, whether by an answer, an error, a stop or `NO_REPLY`. Work with
  no new event in the conversation for 15 minutes no longer counts. Timer and
  internal turns never count.

"typing…" needs the account to be online. When the last chat has ended, the
leaf sets the account back to unavailable.

The leaf picks each step from Core's latest answer, and a chat whose work ended
goes first. Steps are at least 300 ms apart and wait up to 4 seconds. A receipt
or "typing…" call that takes longer stays the only one of its kind until it
returns. After three failures in a row the leaf pauses that kind for a minute.
It logs `whatsapp_leaf chat_signal_failed` once until the operation works again.
A failure never touches the session, a message or an answer. With an older Core
the leaf asks once a minute and shows nothing.
