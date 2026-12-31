import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";
import { blocksCargoRelease, minimizeCargoAdvisory, validateCargoPolicy } from "../../scripts/security/cargo-policy.mjs";

const day = 86400000, now = Date.parse("2026-06-15T12:00:00Z");
const pkg = { package: "sample-crate", version: "1.2.3" };
const policy = (days, start = now, advisoryId = "RUSTSEC-2026-0001") => ({ schemaVersion: 1, exceptions: [{
  ...pkg, advisoryId, approvedBy: "sample-owner", reviewRef: "ORK-1",
  approvedAt: new Date(start).toISOString(), expiresAt: new Date(start + days * day).toISOString(), rationale: "Synthetic",
}] });
const advisory = id => ({ id, modified: "2026-06-01T00:00:00Z",
  affected: [{ package: { ecosystem: "crates.io", name: pkg.package }, ranges: [{ type: "SEMVER", events: [{ introduced: "0.0.0" }] }] }] });

test("a crate exception lasts at most 30 days", () => {
  validateCargoPolicy(policy(30), now);
  assert.throws(() => validateCargoPolicy(policy(30 + 1 / day), now), /invalid_or_expired_cargo_exception/);
});

test("an expired or future exception fails the gate", () => {
  assert.throws(() => validateCargoPolicy(policy(30, now - 30 * day), now), /invalid_or_expired_cargo_exception/);
  assert.throws(() => validateCargoPolicy(policy(30, now + 1), now), /invalid_or_expired_cargo_exception/);
});

test("an exception covers only its own advisory; a new one blocks at once", () => {
  const status = id => minimizeCargoAdvisory(pkg, advisory(id), policy(30), now);
  assert.equal(blocksCargoRelease(status("RUSTSEC-2026-0001")), false);
  assert.equal(blocksCargoRelease(status("RUSTSEC-2026-0002")), true);
});

test("the checked-in policy keeps to the rules on the day it was approved", () => {
  const checkedIn = JSON.parse(fs.readFileSync(new URL("../../scripts/security/cargo-policy.json", import.meta.url)));
  validateCargoPolicy(checkedIn, Math.max(0, ...checkedIn.exceptions.map(row => Date.parse(row.approvedAt))));
});
