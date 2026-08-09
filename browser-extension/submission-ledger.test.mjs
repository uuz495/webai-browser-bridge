import assert from "node:assert/strict";
import test from "node:test";
import ledger from "./submission-ledger.js";

const identity = {
  taskId: "task-one",
  nonce: "nonce-one",
  promptSha256: "a".repeat(64)
};

const appBinding = {
  schemaVersion: 1,
  requiredApp: "Example App",
  requestedApps: ["Example App"],
  selectedApps: ["Example App"],
  selectionVerified: true,
  selectionEvidenceSha256: "c".repeat(64)
};

test("a durable commit makes every later delivery of the same task a duplicate", () => {
  const first = ledger.commit(undefined, identity, 100, 42);
  assert.equal(first.outcome, "committed");
  assert.equal(first.record.state, "submit_planned");

  const replay = ledger.commit(first.ledger, identity, 200, 99);
  assert.equal(replay.outcome, "duplicate");
  assert.equal(replay.record.tabId, 42);
  assert.equal(replay.record.committedAtMs, 100);
});

test("the pre-submit app binding survives normalization and later recovery transitions", () => {
  const first = ledger.commit(undefined, identity, 100, 42, { appBinding });
  assert.deepEqual(first.record.appBinding, appBinding);

  const submitted = ledger.transition(first.ledger, identity, "submitted", 150, {
    userTurnId: "conversation-turn-1"
  });
  const recovered = ledger.inspect(submitted.ledger, identity);
  assert.equal(recovered.outcome, "duplicate");
  assert.deepEqual(recovered.record.appBinding, appBinding);
});

test("invalid app binding evidence is not persisted", () => {
  const first = ledger.commit(undefined, identity, 100, 42, {
    appBinding: { ...appBinding, selectionEvidenceSha256: "not-a-digest" }
  });
  assert.equal(first.record.appBinding, undefined);
});

test("reusing task and nonce with a different prompt fails as an identity conflict", () => {
  const first = ledger.commit(undefined, identity, 100, 42);
  const conflict = ledger.inspect(first.ledger, { ...identity, promptSha256: "b".repeat(64) });
  assert.equal(conflict.outcome, "conflict");
});

test("submission, conversation binding, and completion preserve the original plan while terminal state cannot downgrade", () => {
  const first = ledger.commit(undefined, identity, 100, 42);
  const submitted = ledger.transition(first.ledger, identity, "submitted", 150, {
    userTurnId: "conversation-turn-1"
  });
  assert.equal(submitted.outcome, "transitioned");
  assert.equal(submitted.record.state, "submitted");
  const confirmed = ledger.transition(submitted.ledger, identity, "conversation_bound", 200, {
    conversationUrl: "https://chatgpt.com/c/example",
    userTurnId: "conversation-turn-1"
  });
  assert.equal(confirmed.outcome, "transitioned");
  assert.equal(confirmed.record.state, "conversation_bound");

  const completed = ledger.transition(confirmed.ledger, identity, "completed", 300);
  assert.equal(completed.record.state, "completed");
  assert.equal(completed.record.committedAtMs, 100);

  const lateFailure = ledger.transition(completed.ledger, identity, "failed", 400, { errorKind: "late" });
  assert.equal(lateFailure.outcome, "terminal");
  assert.equal(lateFailure.record.state, "completed");
});

test("pruning removes only old terminal records and never unresolved crash-window commits", () => {
  let state;
  const unresolved = { ...identity, taskId: "unresolved" };
  state = ledger.commit(state, unresolved, 1, 1).ledger;
  for (let index = 0; index < 2_050; index += 1) {
    const item = { taskId: `terminal-${index}`, nonce: `nonce-${index}`, promptSha256: String(index).padStart(64, "0") };
    state = ledger.commit(state, item, index + 2, index + 2).ledger;
    state = ledger.transition(state, item, "submitted", index + 3).ledger;
    state = ledger.transition(state, item, "conversation_bound", index + 4).ledger;
    state = ledger.transition(state, item, "completed", index + 5).ledger;
  }
  assert.equal(ledger.inspect(state, unresolved).outcome, "duplicate");
  const normalized = ledger.normalizeLedger(state);
  const terminals = Object.values(normalized.entries).filter((record) => record.state === "completed");
  assert.equal(terminals.length, ledger.MAX_TERMINAL_ENTRIES);
});
