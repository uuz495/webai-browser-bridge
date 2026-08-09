import assert from "node:assert/strict";
import test from "node:test";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const circuit = require("./mini-route-circuit.js");
const minute = 60_000;
const options = { baseCooldownMs: 10 * minute, maxCooldownMs: 60 * minute, probeLeaseMs: 30 * minute };

test("mini route opens a cooldown and then admits one half-open Pro probe", () => {
  const first = circuit.recordMini(undefined, 1_000, "GPT mini", options);
  assert.equal(first.streak, 1);
  assert.equal(first.avoidUntilMs, 1_000 + 10 * minute);
  assert.equal(circuit.decide(first, 2_000, "task-2", options).action, "extra-high");

  const later = circuit.decide(first, first.avoidUntilMs, "later-task", options);
  assert.equal(later.action, "pro");
  assert.equal(later.reason, "half-open-probe");
  assert.equal(later.state.probeTaskId, "later-task");
  const blocked = circuit.decide(later.state, first.avoidUntilMs + 1, "other-task", options);
  assert.equal(blocked.action, "extra-high");
  assert.equal(blocked.reason, "half-open-probe-in-flight");
  const second = circuit.recordMini(later.state, first.avoidUntilMs + 1, "GPT mini again", options);
  assert.equal(second.streak, 2);
  assert.equal(second.avoidUntilMs, first.avoidUntilMs + 1 + 20 * minute);
  assert.equal(second.probeTaskId, "");
});

test("an explicit account rate limit starts with a one-hour XHigh-only cooldown", () => {
  const rateLimitOptions = { ...options, maxCooldownMs: 6 * 60 * minute };
  const limited = circuit.recordAccountRateLimit(undefined, 1_000, "temporarily limited", rateLimitOptions);
  assert.equal(limited.streak, 1);
  assert.equal(limited.cooldownBaseMs, 60 * minute);
  assert.equal(limited.avoidUntilMs, 1_000 + 60 * minute);
  assert.equal(circuit.decide(limited, limited.avoidUntilMs - 1, "task-xhigh", rateLimitOptions).action, "extra-high");

  const subsequentMini = circuit.recordMini(limited, limited.avoidUntilMs, "mini again", rateLimitOptions);
  assert.equal(subsequentMini.streak, 2);
  assert.equal(subsequentMini.avoidUntilMs, limited.avoidUntilMs + 120 * minute);
});

test("only one Pro probe is admitted after cooldown", () => {
  const open = circuit.recordMini(undefined, 0, "mini", options);
  const first = circuit.decide(open, open.avoidUntilMs, "probe-a", options);
  assert.equal(first.action, "pro");
  assert.equal(first.reason, "half-open-probe");
  assert.equal(circuit.decide(first.state, open.avoidUntilMs + 1, "probe-b", options).action, "extra-high");
  assert.equal(circuit.decide(first.state, open.avoidUntilMs + 1, "probe-a", options).action, "pro");
});

test("strict Pro success closes the circuit", () => {
  const open = circuit.recordMini(undefined, 0, "mini", options);
  const closed = circuit.recordStrictProSuccess(open);
  assert.equal(closed.streak, 0);
  assert.equal(circuit.decide(closed, 1, "task", options).action, "pro");
});

test("probe release clears only the matching lease", () => {
  const open = circuit.recordMini(undefined, 0, "mini", options);
  const claimed = circuit.decide(open, open.avoidUntilMs, "probe-a", options).state;
  const unchanged = circuit.releaseProbe(claimed, "probe-b");
  assert.equal(unchanged.probeTaskId, "probe-a");
  const released = circuit.releaseProbe(claimed, "probe-a");
  assert.equal(released.probeTaskId, "");
  assert.equal(circuit.decide(released, open.avoidUntilMs + 1, "probe-b", options).action, "pro");
});

test("cooldown is capped", () => {
  let state;
  for (let index = 0; index < 10; index += 1) {
    state = circuit.recordMini(state, index, "mini", options);
  }
  assert.equal(circuit.cooldownMsForStreak(state.streak, options), 60 * minute);
});

test("legacy dismissible Too many requests evidence releases the route circuit", () => {
  const legacy = circuit.normalizeState({
    streak: 16,
    avoidUntilMs: 999_999,
    lastMiniAtMs: 123_456,
    lastMiniEvidence: "account-rate-limited | Too many requests\nPlease wait a few minutes before trying again.\nGot it",
    cooldownBaseMs: 60 * minute,
    probeTaskId: "old-probe",
    probeLeaseUntilMs: 888_888,
  });
  assert.equal(legacy.streak, 0);
  assert.equal(legacy.avoidUntilMs, 0);
  assert.equal(legacy.cooldownBaseMs, 0);
  assert.equal(legacy.probeTaskId, "");
  assert.equal(legacy.lastMiniAtMs, 123_456);
  assert.match(legacy.lastMiniEvidence, /Got it/);
  assert.equal(circuit.decide(legacy, 200_000, "fresh-task").action, "pro");

  const nondismissible = circuit.normalizeState({
    streak: 2,
    avoidUntilMs: 999_999,
    lastMiniEvidence: "account-rate-limited | Too many requests",
  });
  assert.equal(nondismissible.streak, 2);
  assert.equal(nondismissible.avoidUntilMs, 999_999);
});
