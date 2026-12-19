# orkestr.model-switch

Host tool behind the WhatsApp `/model` and `/switch` commands. Core calls it
for an owner command it captured at ingress (`whatsapp::egress::host_tools`).

| Operation | Arguments | Result |
| --- | --- | --- |
| `run` | `{"args": [...]}`: one argument list of the root model-switch tool, built by `whatsapp::egress::commands` | `{"code", "stdout", "stderr"}` of that run |
| `history` | `{}` | `{"records": [...]}`: the switch records, newest first by `at`, then record name |

The tool runs as Root and changes chat model settings, so the package needs
T2 review. Core keeps call and result custody and grants the chat only its
declared operations. The Root model-switch runner must be qualified
before this package can be installed. Lifecycle is `proposed`.
