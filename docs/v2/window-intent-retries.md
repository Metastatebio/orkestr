# Window admission retries and idle native continuation

A scheduled occurrence commits its input and window intent together. Once the
timer advances, that intent is the durable record of pending work. Local window
admission errors keep the same intent queued and retry with exponential backoff
from five to sixty seconds. They never create another input or silently withdraw
the occurrence. FIFO order remains per conversation; other conversations can
continue. A server restart rediscovers the original queued rows.

The same holds for every accepted input (WhatsApp, web, a note, a timer, an
automatic result). When its window fails to open, or ends without running it,
Core puts it back in line under a new key (`...:retry<n>`), in its old place
within the conversation. There is no last attempt: the next opening follows 5,
10, 20, 40 and then 60 seconds after the last failure, and five minutes apart
after the twentieth. The waits come from durable rows, so a restart keeps them.
Every 30 seconds the dispatcher also takes back accepted inputs that have
neither a window nor a place in the queue, when they are at least two minutes
and at most 24 hours old. An older one, or one whose turn may have run, is only
reported once per process: `window_input_left` with cause `too_old` or
`may_have_run`. An input of which a turn began is never started again. One that
was only claimed when its process died counts as waiting again once no run took
it, the claim has lapsed and the conversation has no window left.

A release cut keeps the same rule. After it, every held input that never started
goes on in its old order, whoever sent it: one still in the queue keeps its
place, and any other gets one back. Two kinds do not start: an input accepted
more than 24 hours ago (one alert; a WhatsApp chat is asked to send it again),
and an older firing of a timer whose newer firing waits as well (recorded as
covered by it). An input whose turn may have begun is never started again.

Fresh windows open one after the other when the host is slow: while an opening
takes longer than five seconds, or after one failed, the next one waits until
the running one is ready, has failed, or is 15 seconds old. There is no fixed
number of conversations (`window_runtime/opening_pace.rs`).

`GET /api/v2/conversations/{id}/inputs/{message}` tells the owner's session what
became of one input: `waiting`, `running`, `done`, `not_run` (it never runs:
retired, withdrawn or too old, with the reason) or `failed`. It changes nothing.
The peer-note tool asks it before it answers that a chat already has a note.

A WhatsApp message that waits more than five minutes for nothing but Core gets
one notice that it is delayed. It is never closed for its age.

After three failures the server emits a value-free `window_queue_deferred` alert.
Withdrawals required by an unavailable input emit
`window_queue_withdrawn` alerts. These contain only conversation/event IDs and a
closed cause vocabulary. Operators must inspect terminal withdrawals before
deciding whether any business action may be retried; migration never requeues
historical withdrawals.

Native readiness checks for an execution window consider only inputs admitted
to that window, matching the claim gate. An older unadmitted input cannot start
an idle continuation or spend its setup reservation.

Migration 0071 retains every native metadata reservation and scopes uniqueness
to the prior run and supervisor incarnation. A new reservation after already
confirmed idle setup requires a separately admitted successor window, exact
proven retirement and predecessor CAS, and matching prior context, terminal
event, binding and generation. Existing records are preserved. Issued or
mismatched setup remains fenced; the old incarnation cannot spend the new
reservation, and the generic non-window restart discovery remains unchanged.

Claude initialization records also retain their incarnation. A resumed process
needs its own matching native observation for the newly consumed run. Observing
that run updates only the current incarnation; an older unobserved initialization
remains unobserved. Missing current initialization evidence fails closed.

A definite fence during read-only window-intent inspection returns `409
window_fenced`; storage or uncertain transport failures remain `503`. This
refusal does not retire the admitted source message. The adapter keeps the
original frozen request and holds later window admissions for owner review.
It never replaces keys or opens a successor from that refusal.

`409 provider_policy_handoff_blocked` is definite but refuses nothing: the
input is already queued behind a standing operator provider switch that waits
for earlier work in its conversation (see `provider-routing.md`). The adapter
keeps waiting and retries the same frozen request, which then reports the
queue row.

Only `409 window_input_retired` permits terminal settlement: Core authenticates
the exact owner, conversation, message, event and original input request key,
and checks immutable retirement plus absence of run/window admission effects.
Retire an obsolete input through the existing owner input-retirement API before
releasing its adapter head. No automatic retirement or replay is introduced.
