# Provider refusals and model evidence

A Claude native synthetic retry with `isSynthetic` and `refused_message_id`, or
its `model_refusal_fallback` notice, is provider policy evidence. It is never an
owner input. The broker emits one scoped refusal for the current issued input,
drops fallback output, and Runtime records the closed `policy` failure class.
It does not fabricate a native result, successful proposal or Stopped receipt.

Dropping the owned transport starts ordinary cleanup. The conversation retains
the original child accounting even if the task outcome was consumed before
reaping finished. Once actual custody is released, the existing authenticated
reconciliation path can close the window without replay. The existing lease
expiry and manager cleanup checks remain in force. Audited settlement may mark
the underlying run cancelled; its original policy failure stays visible in
exact-run status, the UI and the adapter's single frozen refusal notice.

Schema 72 stores bounded model observations under the exact issued provider
admission, with their own replay keys and sequence. Model evidence updates
advance the execution revision independently of canonical provider events,
dispatch, cancellation, acceptance, and retirement.

Claude `system/init.model` records the initialized model; assistant text records
its native `message.model`; a refusal records its declining model. Each Codex
turn starts with empty model and effort evidence. The broker forwards model
evidence from the current native turn acknowledgement, a settings update on
the owned thread for a live committed request, or a matching turn context in
the trusted native rollout. The broker opts into experimental notifications
to receive `thread/settings/updated` and checks any explicit model override
against the reported settings. Runtime checks the request and thread and
pairs the reported evidence with native assistant text. Late evidence can
fill in or correct an existing answer. Scoped `model/rerouted` notifications
take precedence for subsequent output. The selected reply keeps the model of
the item supplying its text, and the original initialization remains visible
through a reroute. A capacity retry opens a new turn and clears the superseded
turn's published evidence. A model can be reported without effort.
Reply footers use the exact producing run's evidence and display `?` when
Codex supplies no model evidence for the current attempt.

For a clean model rejection, the failure carries the original `requested_model`
for recovery. Only a model named by the native error can supply refusal evidence.

Synthetic tests exercise policy-window cleanup over real HTTP, unknown model
reporting, reroutes, foreign identities, replay stability, and refusal notices.
They do not establish actual provider entitlement or selected-model acceptance.
A real selected-model canary must compare the native answering model with the
intended resolved model and must fail qualification if the CLI falls back.
