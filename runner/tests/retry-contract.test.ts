import assert from "node:assert/strict";
// Named import matches the repo's hand-written node:test shim (which exports `test` as a named
// function), so this new file adds NO new tsc errors over the ~140 baseline — unlike the older test
// files that use a default import and each incur a TS2349. node --test runs both forms identically.
import { test } from "node:test";
import {
  phaseForKind,
  phaseImpliesSubmitted,
  RETRYABLE_PRE_SUBMIT_KINDS,
  RUNNER_RETRY_SCHEMA_VERSION,
  RunnerError,
} from "../src/types.ts";

// The typed retry contract is the SOLE signal the Rust daemon uses to decide a daemon-layer retry.
// These tests pin its shape + the conservative allowlist so a runner change cannot silently widen
// what the daemon will retry.

test("retryable pre-submit kinds advertise retryable=true with a pre-submit phase and submitted=false", () => {
  for (const kind of [
    "cdp-unavailable",
    "browser-identity-unavailable",
    "browser-busy",
    "composer-timeout",
    "composer-input-failed",
    "extension-detached",
    "account-rate-limited",
  ]) {
    const contract = new RunnerError(kind, `simulated ${kind}`).retryContract(4242);
    assert.equal(contract.schema_version, RUNNER_RETRY_SCHEMA_VERSION);
    assert.equal(contract.retryable, true, `${kind} should be retryable`);
    assert.equal(contract.submitted, false, `${kind} must be pre-submit`);
    assert.equal(contract.runner_pid, 4242);
    assert.ok(["cdp-probe", "attach", "composer"].includes(String(contract.phase)), `phase ${contract.phase}`);
  }
});

test("RETRYABLE_PRE_SUBMIT_KINDS is exactly the proven pre-submit kinds", () => {
  assert.deepEqual([...RETRYABLE_PRE_SUBMIT_KINDS].sort(), [
    "account-rate-limited",
    "browser-busy",
    "browser-identity-unavailable",
    "cdp-unavailable",
    "composer-input-failed",
    "composer-timeout",
    "extension-detached",
  ]);
});

test("non-retryable kinds advertise retryable=false", () => {
  for (const kind of [
    "auth-required",
    "model-trust-reject",
    "model-picker-failed",
    "model-unavailable",
    "composer-submit-failed",
    "upload-failed",
    "upload-timeout",
    "upload-exfil-blocked",
    "temp-chat-skip-invalid",
    "chatgpt-response-error",
    "timeout",
    "downloads-error",
    "bad-task",
  ]) {
    const contract = new RunnerError(kind, `simulated ${kind}`).retryContract(7);
    assert.equal(contract.retryable, false, `${kind} must NOT be retryable`);
  }
});

test("an explicit submitted=true at the throw site is never advertised as retryable", () => {
  // Even a normally-retryable kind becomes non-retryable if the throw site states the prompt was
  // already submitted (defense against a pre-submit kind surfacing post-submit).
  const contract = new RunnerError("composer-timeout", "weird", "error", { submitted: true }).retryContract(1);
  assert.equal(contract.submitted, true);
  assert.equal(contract.retryable, false);
});

test("owned_tab_nonce is only present when supplied at the throw site", () => {
  const without = new RunnerError("browser-busy", "x").retryContract(1);
  assert.equal(without.owned_tab_nonce, undefined);
  const withNonce = new RunnerError("browser-busy", "x", "error", { ownedTabNonce: "n-1" }).retryContract(1);
  assert.equal(withNonce.owned_tab_nonce, "n-1");
});

test("phaseForKind maps known kinds to coarse lifecycle phases", () => {
  assert.equal(phaseForKind("cdp-unavailable"), "cdp-probe");
  assert.equal(phaseForKind("browser-busy"), "attach");
  assert.equal(phaseForKind("composer-timeout"), "composer");
  assert.equal(phaseForKind("composer-input-failed"), "composer");
  assert.equal(phaseForKind("extension-detached"), "composer");
  assert.equal(phaseForKind("account-rate-limited"), "composer");
  assert.equal(phaseForKind("model-picker-failed"), "model-select");
  assert.equal(phaseForKind("upload-failed"), "upload");
  assert.equal(phaseForKind("composer-submit-failed"), "submit");
  assert.equal(phaseForKind("timeout"), "answer-wait");
  assert.equal(phaseForKind("auth-required"), "auth");
  assert.equal(phaseForKind("something-new"), "unknown");
});

test("phaseImpliesSubmitted is true only for post-submit phases", () => {
  for (const phase of ["submit", "answer-wait", "accept"]) {
    assert.equal(phaseImpliesSubmitted(phase), true, `${phase} should imply submitted`);
  }
  for (const phase of ["cdp-probe", "open-tab", "attach", "composer", "model-select", "upload", "auth", "task", "unknown"]) {
    assert.equal(phaseImpliesSubmitted(phase), false, `${phase} should NOT imply submitted`);
  }
});
