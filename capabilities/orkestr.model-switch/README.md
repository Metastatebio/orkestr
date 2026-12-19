# orkestr.model-switch

Host tool behind the WhatsApp `/model` and `/switch` commands. Core calls it
for an owner command it captured at ingress (`whatsapp::egress::host_tools`).

| Operation | Arguments | Result |
| --- | --- | --- |
| `run` | `{"args": [...]}`: one argument list of the root model-switch tool, built by `whatsapp::egress::commands` | `{"code", "stdout", "stderr"}` of that run |
| `history` | `{}` | `{"records": [...]}`: the switch records, newest first by `at`, then record name |

The tool runs as Root and changes chat model settings, so the package needs
T2 review. Lifecycle is `proposed`: the capability gateway dispatches host
tools only for a running model turn and returns no result to Core, and a
runner result is limited to 6,000 bytes while `--status --json` lists every
chat. The runner entry points ship with the dispatch binding that adds a
run-less call and result custody. Until then the health probe fails and Core
answers like the adapter on a host without the tool.
