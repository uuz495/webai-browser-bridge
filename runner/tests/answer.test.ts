import { test } from "node:test";
import assert from "node:assert/strict";
import {
  decideThinkingStallAction,
  domIndicatesAnswerComplete,
  effectiveGenerationState,
  looksLikePureError,
} from "../src/answer.ts";

test("domIndicatesAnswerComplete requires a new assistant turn and a completion affordance", () => {
  assert.equal(domIndicatesAnswerComplete({ assistant_after_count: 0, composer_enabled: true }), false);
  assert.equal(domIndicatesAnswerComplete({ assistant_after_count: 1, has_stop: true, composer_enabled: true }), false);
  assert.equal(domIndicatesAnswerComplete({ assistant_after_count: 1, composer_enabled: true }), true);
  assert.equal(domIndicatesAnswerComplete({ assistant_count: 3, send_ready: true }, 2), true);
  assert.equal(domIndicatesAnswerComplete({ assistant_count: 2, send_ready: true }, 2), false);
});

test("effectiveGenerationState narrowly overrides stale generating selector", () => {
  assert.deepEqual(
    effectiveGenerationState({
      generating_signal: true,
      dom_complete: true,
      answer_chars: 12,
      stable_polls_seen: 3,
      stable_polls_required: 3,
      mismatch_seconds: 4,
      false_signal_grace_s: 4,
    }),
    {
      generating: false,
      overrode_false_generating: true,
      selector_dom_mismatch: true,
      mismatch_seconds: 4,
    },
  );
  assert.equal(
    effectiveGenerationState({
      generating_signal: true,
      dom_complete: true,
      answer_chars: 12,
      stable_polls_seen: 2,
      stable_polls_required: 3,
      mismatch_seconds: 10,
    }).generating,
    true,
  );
});

test("decideThinkingStallAction matches Python stall gate ordering", () => {
  assert.equal(
    decideThinkingStallAction({
      generating: false,
      composer_enabled: true,
      stall_elapsed: false,
      reasks_used: 0,
      max_reasks: 1,
      deadline_remaining: 30,
    }),
    "wait",
  );
  assert.equal(
    decideThinkingStallAction({
      generating: true,
      composer_enabled: true,
      stall_elapsed: true,
      reasks_used: 0,
      max_reasks: 1,
      deadline_remaining: 30,
    }),
    "defer",
  );
  assert.equal(
    decideThinkingStallAction({
      generating: false,
      composer_enabled: true,
      stall_elapsed: true,
      reasks_used: 1,
      max_reasks: 1,
      deadline_remaining: 30,
    }),
    "exhausted",
  );
  assert.equal(
    decideThinkingStallAction({
      generating: false,
      composer_enabled: true,
      stall_elapsed: true,
      reasks_used: 0,
      max_reasks: 1,
      deadline_remaining: 0,
    }),
    "timeout",
  );
});

test("pure ChatGPT failure copy is not accepted as an answer", () => {
  assert.equal(looksLikePureError("Something went wrong. Please try again."), true);
  assert.equal(looksLikePureError("A network error occurred"), true);
  assert.equal(looksLikePureError("In the logs, the phrase something went wrong appears as an example."), false);
});

test("multi-sentence ChatGPT network-error banner is detected (help-center URL fragments clauses)", () => {
  assert.equal(
    looksLikePureError(
      "A network error occurred. Please check your connection and try again. If this issue persists please contact us through our help center at help.openai.com.\n\nRetry",
    ),
    true,
  );
  // A real (long) answer that merely starts with such words is NOT an error banner.
  const realAnswer =
    "A network error occurred earlier in the trace, so I refactored the retry path. " +
    "Below I walk through the change in detail across the affected modules, the new backoff schedule, " +
    "the unit tests added for each failure mode, and the rollout considerations for the production daemon. " +
    "This is a substantive review that runs well past the short error-banner length cap and must be accepted.";
  assert.equal(looksLikePureError(realAnswer), false);
});

test("error-in-moderation banner with a fragmenting help-center URL tail is detected", () => {
  // "error in moderation" is a real banner opener; with a trailing help-center URL the clause
  // splitter fragments the URL so the every-clause rule misses it — the first-clause opener rule catches it.
  assert.equal(
    looksLikePureError(
      "Error in moderation. Please try again. If this keeps happening, contact us at help.openai.com.",
    ),
    true,
  );
  // ★ The blocker the reviewer caught: a SHORT substantive answer that merely BEGINS with these
  // words must NOT be flagged (first-clause equality, not prefix — the length cap alone wouldn't help).
  assert.equal(
    looksLikePureError("Error in moderation handling is the first thing I checked, and it is fine."),
    false,
  );
  // A long, substantive answer that merely discusses moderation is NOT a banner (length cap).
  const realModerationAnswer =
    "Error in moderation handling is the central topic of this code review. " +
    "I traced the entire content-filter path end to end, added dedicated unit tests for each rejection " +
    "branch and each fallback, documented the staged rollout plan for the production daemon, and noted the " +
    "backward-compatibility considerations. This substantive multi-paragraph answer runs well past the short " +
    "error-banner length cap and must be accepted as a real answer rather than a pure error banner.";
  assert.equal(looksLikePureError(realModerationAnswer), false);
});
