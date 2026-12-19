# orkestr.coordinator-lanes

Host tool behind the WhatsApp `/lanes` command. An enabled chat grant of this
capability also makes Core capture `/lanes` in that chat.

| Operation | Arguments | Result |
| --- | --- | --- |
| `read` | `{}` | `{"file": <lowercase hex of the lane file> \| null}`; `null` when the file is missing or not trusted (owner Root or the service user, no group or other write, at most 2,000,000 bytes) |

Core renders the reply from the exact file bytes (`whatsapp::egress::commands`).
Lifecycle is `proposed`: the capability gateway dispatches host tools only for
a running model turn, returns no result to Core and limits a runner result to
6,000 bytes. The runner entry point ships with the dispatch binding that adds a
run-less call and result custody. Until then the health probe fails and `/lanes`
is not captured.
