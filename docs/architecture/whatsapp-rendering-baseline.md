# WhatsApp rendering in Core

The [WhatsApp renderer](../../apps/server/src/whatsapp/rendering/mod.rs)
takes a verified destination, shared conversation settings, and scoped
Core snapshots. It returns the destination scope and final UTF-8 bytes
with any displayed Needs you references. The dispatcher can persist the
decision before sending. The WhatsApp Web leaf forwards the text from the
[transport envelope](whatsapp-contract.md) verbatim.

| Output | Selection |
| --- | --- |
| Model, provider quota, and queue/load | Enabled groups, including replies to participants, use the reply's observed model identity. The group debug-footer setting and tenant isolation gate this block. An unobserved model stays out of the identity. A verified coordinator post supplies its own activity label and message type. |
| Routine goals and `This thread` | The shared `goal_footer` setting takes precedence over the binding default. The combined final appends the work block, Needs you, goals, then the debug footer. The ledger footer uses the adapter's local path rewrite. It neutralizes local links for every audience and rewrites bare local paths in shared or unverified chats. |
| Needs you | The enrolled conversation's questions and exact request numbers and revisions come from Core's ledger. The routine setting can hide work and goals while the questions remain. [Answer authorization](../v2/task-ledger-architecture.md#157-needs-you-in-whatsapp) uses verified owner input. |
| Proactive work notices | The relay flag, enabled binding, progress and heartbeat settings, and verified owner-only group membership gate delivery. A group with participants receives no proactive work notice. |
| Operator and system | Eligible group notices carry compact quota and queue/load lines. An operator direct message carries its original body. Existing trailing legacy debug footers are replaced with one current footer in eligible groups. |

A final whose entire trimmed text is exactly `NO_REPLY` returns a
`silent` Core outcome and a receipt with reason `no_reply` and the
settings revision. The check runs before prefix, footer, or other
decoration for every WhatsApp audience and either `honor_no_reply` value.
A reply containing other text is rendered normally.

The installed adapter still uses `/settings/render`, which applies
`ConversationSettings::render_reply`. With `honor_no_reply=false` and no
decoration, it returns the bare text as deliverable and the adapter
refuses it with `render_shape`. On this path the operator web mirror
only emits its acknowledgement when the route returns a suppressed
outcome. The fixtures exercise the compatibility response and the new
renderer against the same inputs.

## Verify the renderer

The [fixtures](../../tests/contracts/whatsapp/v1/rendering-baseline.json)
use synthetic text, chat IDs, and a fixed quota and telemetry snapshot.
The focused Core tests check byte and audience parity, settings, and the
silent receipt. The installed adapter and Legacy connector checks use
synthetic inputs with no messages sent.

```sh
cargo test --locked -p orkestr-v2-server --lib whatsapp_rendering
cargo test --locked -p orkestr-v2-server --lib whatsapp_footer_requires_adapter_credentials_and_enrollment
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B tests/contracts/whatsapp/v1/check_rendering_adapter.py
node tests/contracts/whatsapp/v1/check_rendering_legacy.mjs /path/to/legacy/connectors
```

The [Core render result](../../crates/contracts/src/whatsapp_transport/rendering.rs)
carries a deliverable scope, audience, text and optional ledger references,
or a silent receipt. The dispatch producer owns persistent receipt identity,
part sizing, queue admission, and retries. The synthetic leaf check passes
the same golden text and destination to a mock provider.
