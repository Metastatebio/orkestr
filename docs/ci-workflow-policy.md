# CI workflow policy (ORK-507 / ORK-508)

All external actions use reviewed immutable commits with adjacent version
comments. Checkout explicitly disables credential persistence. The workflow
and jobs inherit only `contents: read`: no write or OIDC permission is needed.
The inventory in `scripts/security/workflow-policy.mjs` is deliberately narrow:
official checkout v6.1.0, setup-node v6.5.0, upload-artifact v4.6.2 and
download-artifact v4.3.0. Tag refs were resolved through the official GitHub
`actions/*` repository API, not a third-party mirror.

`node scripts/security/workflow-policy.mjs` parses every workflow with pinned YAML 2.9.1 and
rejects duplicate keys, aliases/anchors/tags, mutable or unreviewed actions,
credential persistence, elevated permissions, privileged triggers, self-hosted
or dynamic runners (except the two exact AWS runner selections described
below), local/reusable actions and secret expressions. Build runs
the checker before compilation; ordinary test shards include policy fixtures.
Fixtures are parsed only: no synthetic credential or untrusted action executes.

## Hosted runner image

GitHub-hosted jobs run on `ubuntu-24.04` (x64) and `ubuntu-24.04-arm`, the
Ubuntu release of the production host and of the AWS runner image. The policy
rejects floating labels such as `ubuntu-latest`. On 2026-11-18
`ubuntu-latest` moved to Ubuntu 26.04 (Python 3.14, Bubblewrap 0.11, libffi
3.5) without a change in this repository, and V2 tests that use the system
`/usr/bin/python3` failed on unrelated pull requests. `actions/setup-python`
would not help: the worker sandbox runs `/usr/bin/python3` from root-owned
paths, never a tool-cache Python. The Rust dependency cache key also does not
include the Ubuntu release, so mixed images would share build outputs. Move to
a newer release deliberately, together with the production host: change the
labels here, in `scripts/security/workflow-policy.mjs` and in the AWS image.

## Replacing superseded checks

GitHub-hosted runners are shared, and most of a run's time is spent waiting
for one. Runs whose result nobody will use are therefore cancelled or skipped.
`tests/policy/ci-run-scheduling.test.mjs` evaluates the rules below from the workflow
files for every event type.

Each pull request has one concurrency group per workflow (`ci.yml`,
`v2-rust.yml`, `v2-browser.yml`, `v2-image.yml`). A newer run replaces older
pending and running checks for that PR; the current revision still runs the
complete check set. The group uses the PR number, so matching branch names in
different forks cannot cancel each other's checks.

Pushes to `integration` also share one group per workflow. A newer merge
cancels the older integration run: the release train needs complete checks on
the commit it selects, which is normally the newest. Only a newer push to
`integration` can cancel an integration run; PRs, manual runs and every other
event use other groups. A commit whose run was cancelled has no complete
checks. To qualify it anyway, start a `workflow_dispatch` run on it.

Version-tag pushes (`v*`), merge groups, scheduled scans, explicit manual runs
and the `ci/image-cache/**` branches each get a unique run group. Nothing
cancels them; this preserves exact-source validation and publication. A
shared group with `cancel-in-progress: false` would still evict older pending
runs, so these events use `github.run_id` instead. `v2-publish.yml` keeps its
own per-tag group that never cancels.

General CI accepts branch pushes only on `integration`. The image publisher
has a separate beta-tag trigger. Feature branches run through `pull_request`,
avoiding a duplicate push build for each PR update. Use `workflow_dispatch` when a branch needs an explicit independent
run. These rules change scheduling only; job names, checkout refs,
permissions, and immutable scanner policy remain intact. See GitHub's
[workflow concurrency documentation](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax#concurrency).

The dependency and secret gates require completed scans and published evidence.
The Rust and image summary jobs require their applicable upstream jobs to
succeed. These jobs stop on workflow cancellation.

## Draft and documentation pull requests

General CI runs the syntax, policy and scanner checks on drafts. The Cargo
advisory checks also run. Drafts skip the Rust build and test matrix, headless
rendering and native image jobs. Marking a PR ready starts the applicable
checks on the same commit, and manual dispatch can validate an exact draft
branch on GitHub Actions.

Rust and browser workflows filter pushes and pull requests by source paths.
Image CI filters pushes and reports the required `image` check on every pull
request. Merge groups run on the combined candidate SHA. Image publication
uses the dedicated beta-tag workflow.

## Ephemeral AWS runners for the heavy V2 jobs (ORK-774)

Most CI time used to be spent queueing for a GitHub-hosted runner. The jobs
that build or test Rust (`http` and the `unit` shards in `v2-rust.yml`, both
image builds in `v2-image.yml`, and headless rendering) can run on ephemeral
self-hosted runners in the owner's AWS account instead. `lint` and `service`
are short and stay on GitHub-hosted runners, which leaves the AWS runners for
the longer jobs (ORK-791). Pull requests build only the amd64 image; the arm64
image is built on integration pushes, cache-warming pushes and manual runs.
The policy accepts exactly two runner selections for them
(`awsRunnerSelections` in `scripts/security/workflow-policy.mjs`), only in
those three workflows and only in jobs that hold read permissions. Plain
`self-hosted` labels, other expressions and every other workflow are still
rejected; `v2-publish.yml` and the release gates never use these runners.

A job goes to AWS only if all of these hold, otherwise it runs on the
GitHub-hosted runner named at the end of the selection:

- the repository variable `ORKESTR_AWS_RUNNERS` is `on` (set it to anything
  else to send every job back to GitHub-hosted runners at once);
- the run belongs to `Metastatebio/orkestr`, so forks of the repository never wait
  for runners they do not have;
- the event is a push to `integration` or a tag, a schedule, a manual run, or
  a pull request whose head branch is in this repository. Pull requests from
  forks always use GitHub-hosted runners.

A fork pull request could rewrite `runs-on` in its own copy of a workflow, so
the selection is not the only barrier. The runner side, which lives in the
private operations repository, checks the same rules twice more: the scaler
starts a runner only for a queued job in a trusted run (allowed event, head
repository is this repository), and on the instance a job-start hook fails
any job whose event or head repository is not allowed before a single step
runs. Each instance takes one just-in-time registration, runs one job and
terminates. Instances have no cloud credentials, accept no inbound
connections, cannot reach the production host, and are capped in number,
size, lifetime and monthly spend.

The runner image mirrors the hosted Ubuntu 24.04 paths (user `runner`,
`/home/runner/work`, `/home/runner/.cargo`), so the Rust dependency caches
are shared with GitHub-hosted runs. It ships the per-executable Bubblewrap
user-namespace profile that `tests/ci_lifetime_namespace.py` loads on
hosted runners. On a self-hosted runner that script only verifies the
prerequisite and never changes the host.

## Updating or reverting

1. Review the official upstream action release and resolve its tag to the full
   commit via `gh api repos/actions/<action>/git/ref/tags/<version>` (dereference
   an annotated tag object if present). Review the commit/diff and permissions.
2. Update the inventory and every corresponding workflow SHA and version comment
   together. Do not substitute a moving tag, local action or permission exception.
3. Run `node scripts/security/workflow-policy.mjs` and the workflow/secret/dependency security
   tests. Run the exact candidate's CI before requesting integration.
4. Revert through a reviewed commit restoring the previous known-good pin and
   inventory together. Do not bypass failures by granting write credentials.

## What this does not enforce

These are repository checks, not a sandbox or administrative branch protection.
Candidate code can modify candidate checks; therefore protected reviews of
workflows, scanner/config/policy and lockfiles remain essential. No privileged
`pull_request_target` or `workflow_run` execution is introduced. Dependency
advisory/lifecycle checks retain their existing immutable base-policy checkout.
The secret scanner, configuration and exact-finding reviews also execute from
the immutable PR/merge-queue base checkout (`.secret-policy`), never from the
candidate tree being scanned. For main, scheduled and explicitly dispatched
workflows, policy is pinned to the event SHA. Candidate scanner/config changes
cannot change that run's detector rules or write fabricated passing evidence.
There is no fallback when the trusted base lacks the new scanner interface: the
bootstrap fails closed and requires owner-reviewed local qualification and
initial landing before subsequent PR validation. Do not disable checks to make
the bootstrap pass.

The workflow definition itself still requires protected review or an externally
managed required workflow. A contributor able to rewrite the CI job and its
checks can bypass candidate-side validation; a trusted base checkout alone is
not administrative enforcement. No live enforcement claim is made here.

ORK-478 owns live ruleset/required-review activation. No ruleset, protected
branch setting, credential, runner configuration or production service is changed
by this patch. `secret-policy` should be reviewed as a required check alongside
the existing dependency gate; adding a job alone does not enforce merges.

ORK-508 qualification still needs exact-candidate CI evidence and a separately
approved inventory of remote refs before claiming complete private-repository
history coverage. A clean synthetic or range scan does not qualify all refs or
justify closing security alerts. Retain only aggregate schema-v2 evidence; never
attach raw/redacted finding payloads to Jira or CI artifacts.
