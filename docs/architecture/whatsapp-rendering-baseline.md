# WhatsApp rendering baseline

The [rendering fixture](../../tests/contracts/whatsapp/v1/rendering-baseline.json)
records UTF-8 output and destination classes for synthetic inputs using the
scoped connector, adapter, and Core settings and ledger routes. It pins the
clock, quota values, load, and process CPU readings. The model name, text,
chat IDs, and quota observations are synthetic.

| Output | Observed selection |
| --- | --- |
| Model, provider quota, and queue/load footer | Eligible replies in owner and shared groups, including replies to a participant. The group debug-footer setting and tenant isolation gate this block. An observed reply identity supplies the model line. |
| Routine goal and `This thread` blocks | Eligible finals use the explicit shared `goal_footer` setting when set, then the adapter binding default. Existing append order is work, Needs you, goals, then debug footer in the combined final fixture. |
| Needs you | Core supplies the enrolled conversation's questions and the exact request numbers and revisions. The routine footer setting can hide work and goals while the question remains. The destination fixture describes who sees the text. [Answer authorization](../v2/task-ledger-architecture.md#157-needs-you-in-whatsapp) still uses verified owner input. |
| Proactive work notices | The work relay flag, enabled binding, progress and heartbeat settings, verified owner-only membership, and absence of listed participants gate eligibility. The standalone `work-status` export is an update. |
| Operator and system | A system post and the configured operator group fallback carry compact quota and queue/load lines. The direct operator path carries the original body. The operator fixture with stacked legacy debug footers yields one footer. |

The settings route and scoped WhatsApp pipeline differ on the bare
`NO_REPLY` sentinel. This is a visibility decision for the renderer handoff.

| Setting and decoration | Core settings render | Installed adapter and scoped relay |
| --- | --- | --- |
| `honor_no_reply=true` | `suppressed` with reason `no_reply` | No reply bytes |
| `honor_no_reply=false` with no decoration | `deliver` with literal `NO_REPLY` | The adapter refuses `render_shape`. The relay also recognizes the bare text as silent when presented with it. |
| `honor_no_reply=false` with prefix `agent:` | `deliver` with `agent: NO_REPLY` | The adapter passes the decorated text and the relay considers it visible. |

A production renderer needs one reviewed rule for the undecorated setting-off
case before it can replace these stages. For outbound custody and transport
receipts, see the [transport contract](whatsapp-contract.md). The TypeScript
leaf's provider test checks exact text forwarding for a synthetic Core
envelope. A complete delivery test also needs the Core producer to dispatch
the selected bytes and audience through that envelope.

## Reproduce the baseline

From the Product checkout, run the focused Core route tests and the read-only
adapter check. The Legacy script takes the root of a pinned connectors
checkout with its existing dependencies or a prepared release. These checks
use synthetic inputs and do not send messages.

```sh
cargo test --locked -p orkestr-v2-server --lib whatsapp_rendering_baseline_preserves_settings_render_outcomes
cargo test --locked -p orkestr-v2-server --lib whatsapp_footer_requires_adapter_credentials_and_enrollment
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B tests/contracts/whatsapp/v1/check_rendering_adapter.py
node tests/contracts/whatsapp/v1/check_rendering_legacy.mjs /path/to/legacy/connectors
```
