# orkestr.whatsapp-model-switch

Host tool behind the WhatsApp `/model` and `/switch` commands. Core calls it
for an owner command it captured at ingress (`whatsapp::egress::host_tools`).

| Operation | Arguments | Result |
| --- | --- | --- |
| `run` | `{"args": [...]}`: one argument list of the root model-switch tool, built by `whatsapp::egress::commands` | `{"code", "stdout", "stderr"}` of that run |
| `history` | `{}` | `{"records": [...]}`: the switch records, newest first by `at`, then record name |

The private W1 capability gateway runs the pinned Host model-switch tool
as Root. It accepts a Core request tied to a verified owner message in a
binding Core owns. An owner can grant the proposed package to individual
WhatsApp conversations through `chat:whatsapp-owner`. The managed agent
gateway cannot invoke it. The package requires T2 review and exact-source
approval before installation and activation.
