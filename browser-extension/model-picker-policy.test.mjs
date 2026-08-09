import assert from "node:assert/strict";
import test from "node:test";
import { readFile } from "node:fs/promises";
import vm from "node:vm";

const source = await readFile(new URL("./model-picker-policy.js", import.meta.url), "utf8");
const context = { globalThis: {} };
vm.createContext(context);
vm.runInContext(source, context);
const picker = context.globalThis.WebAiModelPicker;

test("Thinking max accepts the renamed Extra High picker label", () => {
  const policy = picker.modelPickerPolicy("chatgpt-thinking-max");
  assert.equal(policy.wanted, "thinking");
  assert.equal(picker.matchesAnyModelPattern("Extra High", policy.currentPatterns), true);
  assert.equal(picker.matchesAnyModelPattern("Pro Extended", policy.currentPatterns), false);
  assert.equal(picker.matchesAnyModelPattern("Pro, 5 of 5.", policy.currentPatterns), false);
});

test("Thinking option preference follows the June 2026 picker order", () => {
  const policy = picker.modelPickerPolicy("chatgpt-thinking-max");
  assert.equal(picker.preferredModelOption("Extra High", policy.optionPatterns).rank, 0);
  assert.ok(
    picker.preferredModelOption("Extra High", policy.optionPatterns).rank
      < picker.preferredModelOption("GPT-5.6 Sol", policy.optionPatterns).rank
  );
  assert.ok(
    picker.preferredModelOption("High", policy.optionPatterns).rank
      < picker.preferredModelOption("Medium", policy.optionPatterns).rank
  );
  assert.equal(picker.matchesAnyModelPattern("Chat", policy.gatewayPatterns), true);
  assert.equal(picker.matchesAnyModelPattern("Instant 5.5", policy.gatewayPatterns), true);
});

test("Chat accepts the versioned Instant picker label", () => {
  const policy = picker.modelPickerPolicy("chatgpt-chat");
  assert.equal(picker.matchesAnyModelPattern("Instant 5.5", policy.currentPatterns), true);
  assert.equal(picker.matchesAnyModelPattern("Instant5.5", policy.currentPatterns), true);
  assert.equal(picker.preferredModelOption("Instant 5.5", policy.optionPatterns).rank, 0);
  assert.equal(picker.preferredModelOption("Instant5.5", policy.optionPatterns).rank, 0);
  assert.equal(picker.preferredModelOption("Chat", policy.optionPatterns), undefined);
  assert.equal(picker.matchesAnyModelPattern("Instant 5.5", policy.controlPatterns), true);
});

test("Thinking max recognizes the Work surface full Sol tier but rejects Sol Light", () => {
  const policy = picker.modelPickerPolicy("chatgpt-thinking-max");
  assert.equal(picker.matchesAnyModelPattern("5.6 Sol", policy.currentPatterns), true);
  assert.equal(picker.matchesAnyModelPattern("GPT-5.6 Sol", policy.currentPatterns), true);
  assert.equal(picker.matchesAnyModelPattern("5.6 Sol Extra High", policy.currentPatterns), true);
  assert.equal(picker.matchesAnyModelPattern("5.6 SolExtra High", policy.currentPatterns), true);
  assert.equal(picker.normalizeModelPickerText("5.6 SolExtra High"), "5.6 Sol Extra High");
  assert.equal(picker.matchesAnyModelPattern("5.6 Sol Light", policy.currentPatterns), false);
  assert.equal(picker.matchesAnyModelPattern("5.6 Sol High", policy.currentPatterns), false);
  assert.ok(picker.preferredModelOption("5.6 Sol", policy.optionPatterns));
});

test("Pro treats bare Pro as a gateway while retaining it as a persisted current value", () => {
  const policy = picker.modelPickerPolicy("chatgpt-pro");
  assert.equal(picker.preferredModelOption("Pro Extended", policy.optionPatterns).rank, 0);
  assert.equal(picker.preferredModelOption("Pro", policy.optionPatterns), undefined);
  assert.equal(picker.matchesAnyModelPattern("Pro", policy.gatewayPatterns), true);
  assert.equal(picker.matchesAnyModelPattern("Pro", policy.currentPatterns), true);
  assert.equal(picker.matchesAnyModelPattern("GPT-5.6 Pro", policy.currentPatterns), true);
  assert.ok(picker.preferredModelOption("GPT-5.6 Pro", policy.optionPatterns));
});
