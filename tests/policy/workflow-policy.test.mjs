import assert from "node:assert/strict";
import test from "node:test";
import fs from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { parse } from "yaml";
import { validateWorkflow, actionPins, awsRunnerSelections, checkWorkflows, publishRunAllowed } from "../../scripts/security/workflow-policy.mjs";

const fixture = `on: [pull_request, push]
permissions: {contents: read}
jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@${actionPins["actions/checkout"]}
        with: {persist-credentials: false}
      - run: echo fixture
`;
test("ordinary read-only immutable workflow passes", () => assert.deepEqual(validateWorkflow(fixture), { jobs: 1, actions: 1 }));
test("existing Rust cache workflows require the reviewed immutable upstream pin", () => {
  const cache = fixture.replace(`actions/checkout@${actionPins["actions/checkout"]}`, `Swatinem/rust-cache@${actionPins["Swatinem/rust-cache"]}`);
  assert.deepEqual(validateWorkflow(cache), { jobs: 1, actions: 1 });
  for (const pin of ["v2.9.3", "a".repeat(40)]) {
    assert.throws(() => validateWorkflow(cache.replace(actionPins["Swatinem/rust-cache"], pin)), /workflow_action_pin/);
  }
});
for (const [name, before, after] of [
  ["mutable action", actionPins["actions/checkout"], "v6"],
  ["unreviewed immutable action", actionPins["actions/checkout"], "a".repeat(40)],
  ["credential persistence", "persist-credentials: false", "persist-credentials: true"],
  ["implicit credentials", "with: {persist-credentials: false}", "with: {}"],
  ["write token", "contents: read", "contents: write"],
  ["OIDC token", "contents: read", "contents: read, id-token: write"],
  ["privileged event", "pull_request, push", "pull_request_target"],
  ["workflow run event", "pull_request, push", "workflow_run"],
  ["self hosted runner", "ubuntu-24.04", "self-hosted"],
  ["dynamic runner", "ubuntu-24.04", "${{ matrix.runner }}"],
  ["duplicate key", "permissions: {contents: read}", "permissions: {contents: read}\npermissions: {contents: write}"],
  ["anchor", "{contents: read}", "&policy {contents: read}"],
  ["local action bypass", `actions/checkout@${actionPins["actions/checkout"]}`, "./unreviewed"],
  ["secret expression", "echo fixture", "echo '${{ secrets.TOKEN }}'"],
  ["job permission escalation", "runs-on: ubuntu-24.04", "runs-on: ubuntu-24.04\n    permissions: write-all"],
  ["ignored gate", "runs-on: ubuntu-24.04", "runs-on: ubuntu-24.04\n    continue-on-error: true"],
]) test(`rejects ${name}`, () => assert.throws(() => validateWorkflow(fixture.replace(before, after)), /workflow_/));

const attestFixture = `on: [pull_request, push]
permissions: {contents: read}
jobs:
  provenance:
    if: \${{ github.event_name == 'push' || github.event_name == 'workflow_dispatch' }}
    runs-on: ubuntu-24.04
    permissions:
      contents: read
      id-token: write
      attestations: write
    steps:
      - uses: actions/download-artifact@${actionPins["actions/download-artifact"]}
        with: {name: runtime-dist}
      - run: sha256sum file > subjects.sha256
      - uses: actions/attest-build-provenance@${actionPins["actions/attest-build-provenance"]}
        with: {subject-checksums: subjects.sha256}
`;
test("trusted-event attestation job may hold OIDC and attestation write permissions", () => assert.deepEqual(validateWorkflow(attestFixture), { jobs: 1, actions: 2 }));
test("Rust cache remains forbidden in privileged attestation jobs", () => {
  const cache = attestFixture.replace("    steps:\n", `    steps:\n      - uses: Swatinem/rust-cache@${actionPins["Swatinem/rust-cache"]}\n`);
  assert.throws(() => validateWorkflow(cache), /workflow_attestation_actions/);
});
for (const [name, before, after] of [
  ["attestation on pull requests", "github.event_name == 'push' || ", "github.event_name == 'pull_request' || "],
  ["attestation without event gate", "    if: ${{ github.event_name == 'push' || github.event_name == 'workflow_dispatch' }}\n", ""],
  ["attestation job running npm", "run: sha256sum file", "run: npm ci && sha256sum file"],
  ["attestation job with extra write scope", "      attestations: write", "      attestations: write\n      contents: write"],
  ["attestation job with packages scope", "      attestations: write", "      attestations: write\n      packages: write"],
  ["OIDC without attestation action", `      - uses: actions/attest-build-provenance@${actionPins["actions/attest-build-provenance"]}\n        with: {subject-checksums: subjects.sha256}\n`, ""],
  ["unpinned attestation action", actionPins["actions/attest-build-provenance"], "v4"],
]) test(`rejects ${name}`, () => assert.throws(() => validateWorkflow(attestFixture.replace(before, after)), /workflow_/));

const publishGate = "${{ (github.event_name == 'push' || github.event_name == 'workflow_dispatch') && (startsWith(github.ref, 'refs/tags/v') && !startsWith(github.ref, 'refs/tags/v2.')) }}";
const publishFixture = `on: [pull_request, push]
permissions: {contents: read}
jobs:
  image-publish:
    if: ${publishGate}
    runs-on: ubuntu-24.04
    permissions:
      contents: read
      packages: write
    steps:
      - uses: actions/download-artifact@${actionPins["actions/download-artifact"]}
        with: {name: runtime-image, path: image}
      - run: docker load --input image/orkestr-image.tar.gz
      - env:
          GHCR_TOKEN: \${{ github.token }}
        run: echo "$GHCR_TOKEN" | docker login ghcr.io --username "$GITHUB_ACTOR" --password-stdin
      - run: |
          set -euo pipefail
          IMAGE="ghcr.io/\${GITHUB_REPOSITORY,,}"
          docker tag orkestr-ci:candidate "$IMAGE:main"
          docker push "$IMAGE:main"
`;
test("trusted-ref publish job may hold packages write permission", () => assert.deepEqual(validateWorkflow(publishFixture), { jobs: 1, actions: 1 }));
for (const [name, before, after] of [
  ["publish job running npm", "docker load --input", "npm ci && docker load --input"],
  ["publish job running npx", "docker load --input", "npx something; docker load --input"],
  ["publish job running node", "docker load --input", "node build.js && docker load --input"],
  ["publish job running a non-docker command", "docker push \"$IMAGE:main\"", "curl -X POST https://example.invalid"],
  ["publish job running a candidate container", "docker push \"$IMAGE:main\"", "docker run orkestr-ci:candidate"],
  ["publish job running a candidate build", "docker push \"$IMAGE:main\"", "docker build ."],
  ["publish job command substitution", "docker push \"$IMAGE:main\"", "docker push \"$(cat tag)\""],
  ["publish job redirection", "docker push \"$IMAGE:main\"", "echo x > run.sh"],
  ["publish job custom shell", "      - run: docker load", "      - shell: python {0}\n        run: docker load"],
  ["publish on pull requests", "github.event_name == 'push' || ", "github.event_name == 'pull_request' || "],
  ["publish without event gate", `    if: ${publishGate}\n`, ""],
  ["publish from main", "startsWith(github.ref, 'refs/tags/v')", "github.ref == 'refs/heads/main'"],
  ["publish on V2 tags", " && !startsWith(github.ref, 'refs/tags/v2.')", ""],
  ["publish with extra permissions", "      packages: write", "      packages: write\n      id-token: write"],
  ["publish with contents write", "      contents: read\n      packages", "      contents: write\n      packages"],
  ["publish job checking out candidate code", "    steps:\n", `    steps:\n      - uses: actions/checkout@${actionPins["actions/checkout"]}\n        with: {persist-credentials: false}\n`],
  ["publish artifact from another run", "path: image}", "path: image, run-id: '1', github-token: x}"],
  ["unpinned publish action", actionPins["actions/download-artifact"], "v4"],
  ["publish secret expression", "${{ github.token }}", "${{ secrets.GHCR }}"],
  ["packages write on an ordinary job", "      packages: write\n    steps:", "      packages: write\n    steps:\n      - run: npm test"],
]) test(`rejects ${name}`, () => {
  const source = publishFixture.replace(before, after);
  assert.notEqual(source, publishFixture, `fixture replacement for ${name} did not apply`);
  assert.throws(() => validateWorkflow(source), /^Error: workflow_(?!yaml)/);
});
const v2PublishGate = "${{ github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v2.0.0-beta.') }}";
const v2PublishFixture = `on:
  push:
    tags: ['v2.0.0-beta.*']
permissions: {contents: read}
jobs:
  image-publish:
    if: ${v2PublishGate}
    runs-on: ubuntu-24.04
    permissions:
      contents: read
      packages: write
    steps:
      - uses: actions/download-artifact@${actionPins["actions/download-artifact"]}
        with: {name: v2-image-amd64, path: amd64}
      - run: docker load --input amd64/orkestr-v2-amd64.tar.gz
      - run: |
          set -euo pipefail
          [[ "$GITHUB_REF_NAME" =~ ^v2\\.0\\.0-beta\\.[0-9]+(-rc\\.[0-9]+)?$ ]]
          IMAGE="ghcr.io/\${GITHUB_REPOSITORY,,}"
          docker tag orkestr-v2:amd64 "$IMAGE:$GITHUB_REF_NAME-amd64"
          docker push "$IMAGE:$GITHUB_REF_NAME-amd64"
          docker buildx imagetools create --tag "$IMAGE:$GITHUB_REF_NAME" "$IMAGE:$GITHUB_REF_NAME-amd64"
`;
test("V2 beta publish is accepted only from v2-publish.yml", () => {
  assert.deepEqual(validateWorkflow(v2PublishFixture, "v2-publish.yml"), { jobs: 1, actions: 1 });
  assert.throws(() => validateWorkflow(v2PublishFixture, "ci.yml"), /workflow_publish_event/);
  assert.throws(() => validateWorkflow(publishFixture, "v2-publish.yml"), /workflow_publish_event/);
});
for (const [name, before, after] of [
  ["V2 publish moving latest", '--tag "$IMAGE:$GITHUB_REF_NAME"', '--tag "$IMAGE:latest" --tag "$IMAGE:$GITHUB_REF_NAME"'],
  ["V2 publish pushing main", 'docker push "$IMAGE:$GITHUB_REF_NAME-amd64"', 'docker push "$IMAGE:main"'],
  ["V2 publish pushing a V1 tag", 'docker push "$IMAGE:$GITHUB_REF_NAME-amd64"', 'docker push "$IMAGE:v0.1.0-alpha.99"'],
  ["V2 publish with a derived tag", 'docker push "$IMAGE:$GITHUB_REF_NAME-amd64"', 'docker push "$IMAGE:$TAG"'],
  ["V2 publish without the ref guard", '          [[ "$GITHUB_REF_NAME" =~ ^v2\\.0\\.0-beta\\.[0-9]+(-rc\\.[0-9]+)?$ ]]\n', ""],
  ["V2 publish from any tag", "startsWith(github.ref, 'refs/tags/v2.0.0-beta.')", "startsWith(github.ref, 'refs/tags/v')"],
  ["V2 publish on dispatch", "github.event_name == 'push' && ", "github.event_name == 'workflow_dispatch' && "],
]) test(`rejects ${name}`, () => {
  const source = v2PublishFixture.replace(before, after);
  assert.notEqual(source, v2PublishFixture, `fixture replacement for ${name} did not apply`);
  assert.throws(() => validateWorkflow(source, "v2-publish.yml"), /^Error: workflow_(?!yaml)/);
});
test("packages write is rejected on a job that is not a publish job", () => assert.throws(() => validateWorkflow(fixture.replace("runs-on: ubuntu-24.04", "runs-on: ubuntu-24.04\n    permissions: {contents: read, packages: write}")), /workflow_/));
test("publish run allowlist accepts docker/builtins only", () => {
  assert.equal(publishRunAllowed("set -euo pipefail\n[[ \"$GITHUB_REF_NAME\" =~ ^v[0-9A-Za-z._-]+$ ]]\ndocker tag a b"), true);
  for (const run of ["docker exec c sh", "sh -c 'docker push x'", "bash script.sh", "./publish.sh", "eval \"$X\"", undefined])
    assert.equal(publishRunAllowed(run), false, String(run));
});

test("the image gate depends on the native candidates and publishing remains tag-only", async () => {
  const read = async name => parse(await fs.readFile(new URL(`../../.github/workflows/${name}`, import.meta.url), "utf8"));
  const image = await read("v2-image.yml");
  assert.deepEqual(image.jobs.image.needs, ["linux-image-amd64", "linux-image-arm64"]);
  assert.match(image.jobs.image.steps[0].run, /test "\$AMD64" = success/);
  const publish = await read("v2-publish.yml");
  assert.deepEqual(publish.on.push.tags, ["v2.0.0-beta.*"]);
  assert.equal(publish.jobs["image-publish"].permissions.packages, "write");
  assert.ok(publish.jobs["image-publish"].needs.includes("provenance"));
  assert.equal(publish.jobs.provenance.permissions.attestations, "write");
});

test("both native image jobs preview the same dependency layers they publish", async () => {
  const image = parse(await fs.readFile(new URL("../../.github/workflows/v2-image.yml", import.meta.url), "utf8"));
  for (const name of ["linux-image-amd64", "linux-image-arm64"]) {
    const steps = image.jobs[name].steps;
    const preview = steps.find(step => step.with?.["cache-to"]?.startsWith("type=local,"));
    const publish = steps.find(step => step.with?.["cache-to"]?.startsWith("type=gha,"));
    assert.equal(preview.with.target, "dependency-build");
    assert.equal(publish.with.target, preview.with.target);
    assert.equal(publish.with["build-args"], preview.with["build-args"]);
    assert.equal(publish.with["cache-from"], preview.with["cache-from"]);
    assert.match(preview.with["cache-to"], /,mode=min(?:,|$)/);
    assert.match(publish.with["cache-to"], /,mode=min(?:,|$)/);
    assert.match(publish.if, /steps\.cache-budget\.outputs\.allowed == 'true'/);
  }
});

test("all repository workflows satisfy policy and retain readable version annotations", async () => {
  const directory = new URL("../../.github/workflows/", import.meta.url);
  assert.equal((await checkWorkflows(fileURLToPath(directory))).ok, true);
  const ci = await fs.readFile(new URL("ci.yml", directory), "utf8");
  for (const line of ci.split("\n").filter(line => /uses:/.test(line))) assert.match(line, /@[a-f0-9]{40} # v\d+\.\d+\.\d+/);
  assert.match(ci, /run: node scripts\/security\/workflow-policy\.mjs/);
});

test("proposed landing contract preserves scans and requires durable evidence gates", async () => {
  const contract = JSON.parse(await fs.readFile(new URL("../../.github/dependency-required-checks.json", import.meta.url), "utf8"));
  const workflow = parse(await fs.readFile(new URL("../../.github/workflows/ci.yml", import.meta.url), "utf8"));
  assert.equal(contract.state, "proposed-not-applied", "a repository file cannot attest live enforcement");
  for (const check of ["secret-scan", "secret-policy", "dependency-policy"]) {
    assert.ok(contract.requiredChecks.includes(check));
    assert.ok(workflow.jobs[check]);
  }
  const secretGate = workflow.jobs["secret-policy"];
  assert.equal(secretGate.if, "${{ always() && !cancelled() }}");
  assert.equal(secretGate.needs, "secret-scan");
  const secretEvidence = secretGate.steps[0];
  assert.match(secretEvidence.env.RESULT, /\.result/);
  assert.match(secretEvidence.env.EVIDENCE_ID, /outputs\.evidence-id/);
  assert.match(secretEvidence.env.EVIDENCE_DIGEST, /outputs\.evidence-digest/);
  assert.match(secretEvidence.run, /test "\$RESULT" = success/);

  const dependencyGate = workflow.jobs["dependency-policy"];
  assert.equal(dependencyGate.if, undefined);
  assert.equal(dependencyGate.needs, undefined);
  assert.notEqual(dependencyGate["continue-on-error"], true);
  const scan = dependencyGate.steps.find(step => step.name?.startsWith("Exact lockfile"));
  assert.match(scan.run, /process\.exitCode = blocking \? 2 : 0/);
  assert.notEqual(scan["continue-on-error"], true);
  const dependencyEvidence = dependencyGate.steps.at(-1);
  assert.equal(dependencyEvidence.if, undefined);
  assert.equal(dependencyEvidence.env.EVIDENCE_ID, "${{ steps.evidence.outputs.artifact-id }}");
  assert.equal(dependencyEvidence.env.EVIDENCE_DIGEST, "${{ steps.evidence.outputs.artifact-digest }}");
  assert.ok(workflow.jobs.tests.needs.includes("dependency-policy"));

  for (const step of [secretEvidence, dependencyEvidence]) {
    assert.match(step.run, /test -n "\$EVIDENCE_ID"/);
    assert.match(step.run, /test -n "\$EVIDENCE_DIGEST"/);
  }
  for (const job of [workflow.jobs["secret-scan"], dependencyGate]) {
    const publisher = job.steps.find(step => step.id === "evidence");
    assert.equal(publisher.if, "${{ always() }}");
    assert.equal(publisher.with["if-no-files-found"], "error");
  }
  for (const file of ["ci/browser-dependencies/package.json", "ci/browser-dependencies/package-lock.json", "Cargo.lock", ".github/workflows/**", "scripts/security/**"])
    assert.ok(contract.protectedPolicyPaths.includes(file));
});

test("secret scanning executes immutable base policy, not candidate scanner or suppressions", async () => {
  const source = await fs.readFile(new URL("../../.github/workflows/ci.yml", import.meta.url), "utf8");
  const job = parse(source).jobs["secret-scan"];
  assert.equal(job.env.POLICY_REF, "${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha || github.sha }}");
  assert.equal(job.env.SCAN_BASE, "${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha || github.event.before }}");
  assert.equal(job.env.SCAN_COMMIT, "${{ github.sha }}");
  const checkout = job.steps.find(step => step.with?.path === ".secret-policy");
  assert.equal(checkout.uses, `actions/checkout@${actionPins["actions/checkout"]}`);
  assert.equal(checkout.with.ref, "${{ env.POLICY_REF }}");
  assert.equal(checkout.with["persist-credentials"], false);
  const run = job.steps.find(step => step.name === "Pinned redacted secret scan").run;
  assert.ok(job.steps.indexOf(checkout) < job.steps.findIndex(step => step.run === run));
  assert.match(run, /node \.secret-policy\/scripts\/security\/secret-scan\.mjs/);
  assert.match(run, /--repository "\$GITHUB_WORKSPACE"/);
  assert.match(run, /--target-ref HEAD --expected-commit "\$SCAN_COMMIT"/);
  assert.doesNotMatch(run, /node scripts\/security\/secret-scan|\|\||continue-on-error/);
  assert.match(run, /sha256sum --check --status/);
});

const iosFixture = fixture
  .replace("on: [pull_request, push]", "on:\n  pull_request: {branches: ['v2/**']}\n  push: {branches: ['v2/**']}")
  .replace("ubuntu-24.04", "macos-15");
test("pinned macOS runner is allowed only in the dedicated v2 iOS workflow", () => {
  assert.deepEqual(validateWorkflow(iosFixture, "v2-ios.yml"), { jobs: 1, actions: 1 });
  for (const filename of ["", "ci.yml", "v2-rust.yml", "other-ios.yml", "v2-ios.yaml"])
    assert.throws(() => validateWorkflow(iosFixture, filename), /workflow_runner/, filename);
});
for (const runner of ["macos-latest", "macos-14", "macos-15-large", "self-hosted", "[self-hosted, macOS]", "${{ matrix.runner }}"])
  test(`dedicated iOS workflow rejects runner ${runner}`, () => {
    assert.throws(() => validateWorkflow(iosFixture.replace("macos-15", runner), "v2-ios.yml"), /workflow_runner/);
  });
test("dedicated iOS workflow may target exactly the integration branch", () => {
  const integration = iosFixture.replaceAll("['v2/**']", "[integration]");
  assert.deepEqual(validateWorkflow(integration, "v2-ios.yml"), { jobs: 1, actions: 1 });
  assert.deepEqual(validateWorkflow(iosFixture.replaceAll("['v2/**']", "[integration, 'v2/**']"), "v2-ios.yml"), { jobs: 1, actions: 1 });
  for (const branch of ["integration*", "integration/**", "integrations", "'*integration'", "main"])
    assert.throws(() => validateWorkflow(iosFixture.replaceAll("['v2/**']", `[${branch}]`), "v2-ios.yml"), /workflow_ios_branch/, branch);
});
for (const [name, before, after] of [
  ["main branch", "v2/**", "main"],
  ["unbounded branch", "v2/**", "**"],
  ["negated branch", "v2/**", "!v2/private"],
  ["tag trigger", "push: {branches: ['v2/**']}", "push: {branches: ['v2/**'], tags: ['v*']}"],
  ["missing branch filter", "{branches: ['v2/**']}", "{}"],
  ["manual trigger", "pull_request:", "workflow_dispatch:"],
  ["job write token", "runs-on: macos-15", "runs-on: macos-15\n    permissions: {contents: write}"],
  ["secret", "echo fixture", "echo '${{ secrets.TOKEN }}'"],
]) test(`dedicated iOS workflow rejects ${name}`, () => {
  assert.throws(() => validateWorkflow(iosFixture.replace(before, after), "v2-ios.yml"), /workflow_/);
});

// ORK-774: ephemeral AWS runners only through the exact reviewed selections.
const awsFixture = (selection) => fixture.replace("runs-on: ubuntu-24.04", `runs-on: ${JSON.stringify(selection)}`);
test("exact AWS runner selections pass only in the V2 build and test workflows", () => {
  for (const selection of Object.values(awsRunnerSelections)) {
    for (const filename of ["v2-rust.yml", "v2-image.yml", "v2-browser.yml"])
      assert.deepEqual(validateWorkflow(awsFixture(selection), filename), { jobs: 1, actions: 1 }, filename);
    for (const filename of ["", "ci.yml", "v2-publish.yml", "external-reachability.yml", "v2-rust.yaml"])
      assert.throws(() => validateWorkflow(awsFixture(selection), filename), /workflow_runner/, filename);
  }
});
test("AWS runner selections keep forks, other events and the kill switch on GitHub-hosted runners", () => {
  const { x64, arm64 } = awsRunnerSelections;
  for (const selection of [x64, arm64]) {
    assert.match(selection, /^\$\{\{ vars\.ORKESTR_AWS_RUNNERS == 'on' && github\.repository == 'Metastatebio\/orkestr' && /);
    assert.match(selection, /github\.event_name == 'pull_request' && github\.event\.pull_request\.head\.repo\.full_name == github\.repository/);
    assert.doesNotMatch(selection, /pull_request_target|workflow_run|merge_group/);
  }
  assert.match(x64, /fromJSON\('\["self-hosted","orkestr-aws-x64"\]'\) \|\| 'ubuntu-24\.04' \}\}$/);
  assert.match(arm64, /fromJSON\('\["self-hosted","orkestr-aws-arm64"\]'\) \|\| 'ubuntu-24\.04-arm' \}\}$/);
});
// Hosted images follow the production host's Ubuntu release: a floating label
// changed Python, Bubblewrap and libffi under unchanged pull requests.
for (const runner of ["ubuntu-latest", "ubuntu-26.04", "ubuntu-22.04", "ubuntu-latest-arm", "ubuntu-26.04-arm"])
  test(`rejects the unpinned or non-production hosted runner ${runner}`, () => {
    assert.throws(() => validateWorkflow(fixture.replace("runs-on: ubuntu-24.04", `runs-on: ${runner}`)), /workflow_runner/);
  });
for (const [name, before, after] of [
  ["without the fork check", " && github.event.pull_request.head.repo.full_name == github.repository", ""],
  ["without the kill switch", "vars.ORKESTR_AWS_RUNNERS == 'on' && ", ""],
  ["for every branch push", "(github.event_name == 'push' && (github.ref == 'refs/heads/integration' || startsWith(github.ref, 'refs/tags/')))", "github.event_name == 'push'"],
  ["with another label", "orkestr-aws-x64", "orkestr-aws-gpu"],
  ["with a floating hosted fallback", "'ubuntu-24.04' }}", "'ubuntu-latest' }}"],
]) test(`rejects an AWS runner selection ${name}`, () => {
  const changed = awsRunnerSelections.x64.replace(before, after);
  assert.notEqual(changed, awsRunnerSelections.x64);
  assert.throws(() => validateWorkflow(awsFixture(changed), "v2-rust.yml"), /workflow_runner/);
});
for (const runner of ["[self-hosted, orkestr-aws-x64]", "orkestr-aws-x64", "${{ fromJSON('[\"self-hosted\",\"orkestr-aws-x64\"]') }}"])
  test(`rejects a direct AWS runner label ${runner}`, () => {
    assert.throws(() => validateWorkflow(fixture.replace("runs-on: ubuntu-24.04", `runs-on: ${runner}`), "v2-rust.yml"), /workflow_runner/);
  });
test("AWS runner jobs hold read permissions only", () => {
  const job = awsFixture(awsRunnerSelections.x64);
  assert.deepEqual(validateWorkflow(job.replace("    steps:", "    permissions: {contents: read, actions: read}\n    steps:"), "v2-image.yml"), { jobs: 1, actions: 1 });
  for (const permissions of ["{contents: read, packages: write}", "{contents: read, id-token: write, attestations: write}", "write-all"])
    assert.throws(() => validateWorkflow(job.replace("    steps:", `    permissions: ${permissions}\n    steps:`), "v2-image.yml"), /workflow_/);
});

test("Product release uploads require a protected integration push", async () => {
  const path = new URL("../../.github/workflows/release-debs.yml", import.meta.url);
  const source = await fs.readFile(path, "utf8");
  validateWorkflow(source, "release-debs.yml");
  const workflow = parse(source);
  assert.deepEqual(Object.keys(workflow.on).sort(), ["pull_request", "push"]);
  assert.deepEqual(workflow.on.push.branches, ["integration"]);
  assert.equal(workflow.on.push.tags, undefined);
  const trusted = "${{ github.repository == 'Metastatebio/orkestr' && github.event_name == 'push' && " +
    "github.ref == 'refs/heads/integration' && github.ref_protected }}";
  const { policy, sources, "product-debs": producer } = workflow.jobs;
  assert.equal(policy.if, "${{ github.repository == 'Metastatebio/orkestr' && github.event_name == 'pull_request' && " +
    "github.event.pull_request.head.repo.full_name == github.repository }}");
  assert.equal(sources.if, trusted);
  assert.equal(producer.if, trusted);
  assert.equal(producer.needs, "sources");
  assert.deepEqual(Object.entries(workflow.jobs).filter(([, job]) =>
    job.steps.some(step => step.uses?.startsWith("actions/upload-artifact@"))).map(([name]) => name), ["product-debs"]);
});
