# orkestr.coordinator-lanes

Host tool behind the WhatsApp `/lanes` command. An enabled chat grant of this
capability also makes Core capture `/lanes` in that chat.

| Operation | Arguments | Result |
| --- | --- | --- |
| `read` | `{}` | `{"file": <lowercase hex of the lane file> \| null}`; `null` when the file is missing or not trusted (owner Root or the service user, no group or other write, at most 2,000,000 bytes) |

Core renders the reply from the exact file bytes (`whatsapp::egress::commands`).
The runner reads `/areas/coordinator-lanes/lanes.json` through the package's
read-only area. Package the Python interpreter and standard library with
`bin/read` for the runner chroot. The private Core call path returns the
bounded result to the requesting chat. Lifecycle is `proposed` until the
package and host grant are reviewed.
