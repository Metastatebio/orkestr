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
admission, with their own replay keys and sequence. They advance the execution
revision but never the canonical provider event ordinal, dispatch, cancellation,
acceptance, or retirement state. Requested settings are not answering evidence.

Claude `system/init.model` records the initialized model; assistant text records
its native `message.model`; a refusal records its declining model. The Codex
native thread-start/resume model is retained for turns using that default, or
overriding with exactly that native-reported model (Codex sends no settings
update for an unchanged value), and
scoped `model/rerouted` notifications update the model attached to subsequent
assistant output. For a different explicit Codex override, a native
`thread/settings/updated` notification can confirm the model. The owned broker
channel opts into Codex's experimental notifications to receive it. A fresh
Fast thread starts with its explicit model so Codex can also confirm it in the
native start reply. A resume request omits the model. The broker accepts the
notification only for the owned thread and a live committed request whose
expected model matches the native report. It forwards the model, any matching
observed effort, and the current request ID. Runtime checks the request and
thread and pairs the evidence with native assistant text. A late confirmation
can fill in an existing answer but cannot overwrite a native reroute. At
completion the broker can also read a matching context record from a trusted
native rollout. A model can be reported when effort is absent. Unconfirmed
per-turn overrides and legacy runs without evidence remain unreported. Reply
footers use the exact producing run's evidence.

Synthetic tests exercise policy-window cleanup over real HTTP, unknown model
reporting, reroutes, foreign identities, replay stability, and refusal notices.
They do not establish actual provider entitlement or selected-model acceptance.
A real selected-model canary must compare the native answering model with the
intended resolved model and must fail qualification if the CLI falls back.
