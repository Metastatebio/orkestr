# Capability shadow enrollment and receipt contract

The [source map](shadow-enrollment.json) accounts for all 35 Host rows from the
agent and workspace, desk and attachment, and monitoring waves. A single Host
row can map to several capabilities. The map pins 21 manifests in Product
source and 15 proposed manifests in [draft #43](https://github.com/Metastatebio/orkestr/pull/43).
The catalog's `review_pending_source_commit` identifies the exact tree for
verifying the proposed manifest hashes.
Three rows require a separate authority or ownership decision and two are retired.
Desk autostart and idle-stop are on provenance hold. Their Product configuration
changes after the source map was recorded require refreshed payload parity and
review of the private deny-list and lease-path overlay.
Source custody, package acceptance, Core enrollment and observed parity are
separate evidence. A proposed manifest or a byte match establishes source
custody only. Use the existing provenance files and the draft's per-capability
parity matrix to review producers, runner entry points, overlays, authority and
state before admitting any comparison producer.

## Comparison inputs

A Host collector must enumerate expected inputs from the authoritative legacy
admission, due-slot or event-cursor feed independently of either evaluator.
For each expected input, project both decisions from the same immutable input
and policy revision. Include missing sides as `null`. A collector that cannot
prove its cursor range is complete must hold the observation window. Share no
legacy credentials or write handles with a candidate. Run only a specifically
reviewed read projection with no sender, scheduler, writable business mount or
runner dispatch. Record the denied and accepted cases of the same access policy.

Send newline-delimited JSON to `capabilities/shadow_receipts.py`, with the
reviewed catalog as its argument. Each line contains `capability`, `input_ref`,
`scope_ref`, `expected_access` (`allowed` or `denied`), the `legacy` and
`candidate` observations, and `candidate_effect_attempts` from the external
sink/admission monitor. Unknown sink evidence must stop collection. Each
observation has `decision` (`allow`, `deny`, `skip`, `error`), `effects` (the
identities of proposed actions) and `alerts` (objects with `identity`, `target`
and `priority`, either `urgent` or `routine`). Effects and alerts are empty for
refusals. Observation and receipt refer to proposed work only. The wrapper's
actual delivery and deduplication receipts stay in its existing custody.

Use a Host-held, per-window HMAC key and domain-separated, canonical inputs to
produce lower-case SHA-256 references. Bind the input to capability, occurrence
or event, scope and projection revision. Derive alert identity from capability,
condition/class, episode and stable subject. Commit the intended route separately
as the target reference, and compare the priority separately. Assign a proposed
effect identity from the same canonical business input, effect kind and intended
destination on both sides. Retain the same effect identity across route epochs.
Keep the review record for the exact release, overlay and source cursor interval
alongside comparator output, in Host's private evidence custody. Preserve only
opaque references and closed decisions in the comparison stream. Raw selectors,
contents, credentials and provider errors belong outside this interface.

## Output and review

The reducer emits a paired receipt per input and a summary by capability. It
flags duplicate inputs, unpaired observations, access widening, unexpected
refusals, increased errors, changes to urgent alert identity/target/priority and
candidate effect attempts. Routine variance counts changed alert tuples against
the legacy routine alert count on the paired inputs. A moved routine alert can
count as a removal and an addition. A nonzero change with zero baseline alerts
requires review and blocks. Receipt parity requires the same normalized old and
new decisions, alert set and proposed effects. Coverage requires a successful
paired allowance and a paired denial. The reducer's summary is input to coordinator review of collection
completeness, routine differences and the full observation interval.
