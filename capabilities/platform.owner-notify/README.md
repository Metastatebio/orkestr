# platform.owner-notify

Previews the Host alert-class routing override. Pass a notice as JSON on stdin
and supply the reviewed rules with the runner's `ORKESTR_ALERT_CLASSES`
binding. The preview has no delivery side effects.

`deliver-immediate` requests a plain operator post in the conversation bound
to the installed capability. `deliver-batch` requests one post containing the
exact text of an already-rendered batch within the dispatch output limit.
Reuse the same `event_id` for retries of one effect.

`enqueue` and enrolled watchers submit to `notice-ingress`. The ingress owns
the durable router state. Its protected `capability-route.json` supplies the
classes, owners, route, and the Core `delivery_conversation`. Enroll
`platform.owner-notify-delivery` with that exact conversation as its qualified
target and Core alert route. The Product gateway confirms the named post after
Core commits. The router keeps frozen state through a missing reply and
retires the batch on the matching receipt. The scheduled digest is frozen as
one or more posts within the same delivery limit as immediate batches. Parts
go out in order, and each part retires its digest items on its own receipt.

The private Host ingress accepts `notice_kind: digest-episode` for reviewed
episode producers and `notice_kind: scheduled-report` for reviewed report
producers. It requires the digest or immediate route respectively, and passes
the original report Markdown and evidence reference to the router. A reply
acknowledges router acceptance. Provider delivery uses the router's receipts.

When Core refuses a batch or digest part, the gateway returns a rejected
receipt. The router hands that text, with a refusal note, to the spool of the
legacy owner router and continues with the next batch. Ingress and rendering
replace the control characters that Core refuses. Ingress still refuses NUL.
The queue drops settled receipts after an hour.

[Host parity and required interfaces](../source-maps/w1-11e.md)
