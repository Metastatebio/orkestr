# Web Surfer upstream validation

Version 0.1.0 supports a credential-free fixture trial over its supervisor-driven MCP callback surface. Orkestr owns the action sequence and validates the result. The private source pin, lockfile digest, harness and raw results are available to the workstream coordinator.

## Build and fixture results

The Linux x86-64 trial used Node 22.23.1, npm 12.2.3 and a rootless bubblewrap sandbox with an empty home and disposable browser profile. Package retrieval had network access. The build, tests and fixture run used a separate network namespace with loopback only. The install used `npm ci --ignore-scripts --no-audit --no-fund` against the pinned lockfile.

The build succeeded and `npm test` passed all 1,550 tests and the documentation citation check. The suite needs Git history for two parity checks. A source archive or shallow checkout omits the historical revision they read.

The callback smoke used Chrome Headless Shell 149.0.7827.3 over CDP. A Node supervisor called the compiled server over MCP stdio. The fixture server accepted GET and HEAD and served synthetic content. The supervisor verified each result with an assertion before ending the session.

| Fixture task | Expected result | Outcome |
| --- | --- | --- |
| Read a page title and heading | Northwind catalogue, Research supplies | Pass |
| Read a specific price from a table | Daily 1.7 costs €23.50 | Pass |
| Follow a GET link and read the destination | Pelican sensor, lead time 12 days | Pass |
| Read a separate-origin iframe | Hummingbird kit, 17 units | Pass |

Teardown returned an empty session list. The smoke used zero model calls. The upstream recorder stayed idle and produced no spool. CDP keeps an in-memory request buffer during normal navigation, so fixture results cover the read-only callback path with no traffic exports. Live public-site behavior, autonomous completion, the Playwright browser path, and warm-memory gains remain unmeasured.

## License and distribution

Upstream declares MIT in its source license and npm metadata. Copies or substantial portions must carry the copyright and permission notices. Private GitHub access controls who can fetch the pinned source. A build from that source in restricted infrastructure or an access-controlled artifact can preserve that boundary. The package name is unscoped, and private packages on the public npm registry require a scope. [MIT license](https://opensource.org/license/mit), [npm private package requirements](https://docs.npmjs.com/about-private-packages/).

The local package dry run listed 470 paths, including the license, compiled CLI and MCP entry points, and the extension. The source lockfile is absent from that package, so preserve it with the build recipe. The upstream package-path check passed with npm 11.6.2. Its parser expects an array, while npm 12.2.3 returns a keyed object.

The installed Linux Agent SDK binary carries a proprietary notice. Anthropic documents conditions for hosting the unmodified binary and requires end-user authentication under the applicable agreement. Those terms apply separately to a distribution that bundles the binary. [Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance).

## Provider availability and marginal rates

The public rates below are USD per million tokens, checked 2026-12-20. The example uses 10,000 uncached input tokens and 1,000 output tokens with no other charges.

| Provider and upstream route | Uncached input / cached input / output | Example |
| --- | --- | ---: |
| DeepSeek, default `deepseek-flash` | Peak $0.30 / $0.006 / $1.20. Off-peak $0.15 / $0.003 / $0.60. [DeepSeek pricing](https://api-docs.deepseek.com/quick_start/pricing/) | $0.0042 peak, $0.0021 off-peak |
| Z.AI, standard API at the upstream default model `glm-4.6v` | $0.30 / $0.05 / $0.90. The optional perception model `glm-5.3-flash` is $0.15 / $0.03 / $0.50. [Z.AI pricing](https://docs.z.ai/guides/overview/pricing) | $0.0039 for GLM-4.6V |
| Claude Code, default `haiku` resolves to Haiku 5.5 on first-party API | $0.10 / $0.01 / $0.50 for prompts up to 100K tokens. The rates above that threshold are $0.50 / $0.05 / $2.50. Cache writes have distinct rates. [Claude Code model aliases](https://code.claude.com/docs/en/model-config#model-aliases), [Claude API pricing](https://platform.claude.com/docs/en/about-claude/pricing) | $0.0015 at the lower rate |

- **DeepSeek** requires an authorized `DEEPSEEK_API_KEY` for inference.
- **Z.AI** requires an authorized `ZAI_API_KEY`. Upstream defaults to the Coding Plan endpoint. General browser workloads should use the standard API endpoint through `ZAI_BASE_URL`. Subscription pricing is tied to coding-plan eligibility and quota, so it supplies no verified marginal rate for these tasks. [Z.AI endpoint and billing docs](https://docs.z.ai/api-reference/introduction), [Z.AI coding and general API scopes](https://zcode.z.ai/en/docs/configuration).
- **Claude Code** requires an authorized Claude Code authentication context. Upstream strips inherited Anthropic authentication variables and expects the CLI to authenticate independently. Eligible subscription usage consumes quota with no per-call bill inside the allowance. Billable usage credits and API usage depend on the billing route and model. The first-party API figures above are list prices. [Claude Code costs](https://code.claude.com/docs/en/costs), [Anthropic plans](https://claude.com/pricing).

Actual provider spend per task remains unmeasured. No model credentials were provisioned for this trial, and live provider account availability is unknown.

## Callback fit

The supervisor-driven route handles known, bounded workflows with zero inner-model tokens. A caller can use a fixed sequence of navigation and observation operations, assert the result against application-specific evidence and close the session. In the smoke, the only click followed a known local GET link. Tool availability upstream includes recording, arbitrary evaluation and write-capable actions, so the caller's allowlist and browser egress boundary determine the scope.

Codex is absent from the upstream provider list. Orkestr can drive callbacks directly or choose to use a separately billed supervisor model. The supervisor owns planning and recovery. The autonomous model loop uses a separate learned-hint recall path.
