# platform.owner-notify

Previews the Host alert-class routing override. Pass a notice as JSON on stdin and supply the reviewed rules with the runner's `ORKESTR_ALERT_CLASSES` binding. The preview has no delivery side effects.

`deliver-immediate` requests a plain operator post in the conversation bound to
the installed capability. `deliver-batch` requests one post containing the
exact text of an already-rendered batch within the dispatch output limit.
Reuse the same `event_id` for retries of one event or batch.
A committed receipt means Core has recorded the post for the conversation and
its adapter. The caller supplies the decision to post. Legacy case formatting,
cooldowns, and digest state are available through `enqueue` with the reviewed
`owner-route/settings.json` file and backed capability state. The router can
freeze a batch and advance it only on a bound terminal receipt. `notice-ingress`
passes enrolled watcher notices to the pinned Host router while it owns delivery.

[Host parity and required interfaces](../source-maps/w1-11e.md)
