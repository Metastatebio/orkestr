# Top resource bar provider quotas (ORK-717)

The authenticated Rust UI independently reads `/api/v2/provider-quotas` every
30 seconds, after its previous request completes. It integrates OpenAI / Codex and
Claude into the CPU/RAM/disk resource navbar. Only reported quota windows appear;
absent short-window limits are omitted. The compact summary shows numeric remaining
percentages or explicit provider-reported availability (available / near limit /
limited). Expand a provider with mouse or keyboard for reset times and observation
freshness. A connected account does not imply a quota observation. Expired or missing
telemetry is labeled explicitly rather than displaying question marks or free quota. A transport
failure clears the previous display to unavailable. Quota polling does not block
the CPU/RAM/disk summary or spend provider allowance.

The server endpoint is browser-owner-only and projects a closed set of safe
fields from the two quota projection files the provider broker writes
([passive-provider-quota.md](passive-provider-quota.md)). Account references
and any other identifier stay out of the answer. The browser cannot supply an
owner selector. Session authority is rechecked after the read; other owners
receive unavailable.

## Source

There is nothing to configure on the server. For a plan with
`codex_quota_projection` or `claude_quota_projection` the service package sets
`ORKESTR_V2_PROVIDER_QUOTA_SOURCES`: the Core owner, the UID that writes the
files, and each provider's file and account reference. A plan may still name
the former bridge file (`provider_quota`). The package carries that path and
checks the file's custody, because release staging requires every enrolled
plan key, but the server never reads it. Remove the key from the plan and its
enrollment before deleting the file; a release that still reads it needs it.

The files hold used percentages, reset times, provider status and observation
times of the account-wide windows, plus the opaque owner and account
references: no credentials, prompts or addresses. Core reads both on every
request, without a cache. It accepts a regular single-link file of at most
8 KiB, owned by that UID and not readable by others, with the enrolled owner,
provider and account. Anything else, a missing file, and a read that takes
longer than 250 ms is "no reading"; at most one read per file runs at a time. A
window that has reset is dropped; the older observation of the remaining
windows decides about "stale" (six hours).

Validation: JS model/request tests cover both providers, zero quota, resets,
stale/limited states, expired/future/invalid/unknown observations, fixed cookie
transport and oversized/malformed replies. Rust tests cover missing, foreign,
malformed, oversized, linked and wrongly permitted files, old and reset windows,
browser versus machine authority, owner binding, requested-owner refusal and
revocation. The browser
scenario checks actual WASM navbar items, omitted absent short windows, status-only Claude, and
keyboard-accessible expanded reset details at desktop
and phone widths. Rust/browser CI execution is required before release.
