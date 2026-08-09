import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import vm from "node:vm";

const source = await readFile(new URL("./bridge-pool.js", import.meta.url), "utf8");
const context = { queueMicrotask };
context.globalThis = context;
vm.runInNewContext(source, context, { filename: "bridge-pool.js" });
const {
  DEFAULT_BRIDGE_CONCURRENCY,
  MAX_BRIDGE_CONCURRENCY,
  createBridgeTaskPool,
  normalizeBridgeConcurrency
} = context.WebAiBridgePool;

function deferred() {
  let resolve;
  const promise = new Promise((done) => { resolve = done; });
  return { promise, resolve };
}

async function waitFor(predicate, timeoutMs = 1_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  assert.fail("condition was not reached before timeout");
}

test("bridge concurrency is bounded and normalized", () => {
  assert.equal(DEFAULT_BRIDGE_CONCURRENCY, 10);
  assert.equal(MAX_BRIDGE_CONCURRENCY, 10);
  assert.equal(normalizeBridgeConcurrency(undefined), 10);
  assert.equal(normalizeBridgeConcurrency(0), 1);
  assert.equal(normalizeBridgeConcurrency(4), 4);
  assert.equal(normalizeBridgeConcurrency(10), 10);
  assert.equal(normalizeBridgeConcurrency(99), MAX_BRIDGE_CONCURRENCY);
});

test("pool runs three independent tasks and refills the freed worker", async () => {
  const tasks = ["one", "two", "three", "four"].map((taskId) => ({ taskId }));
  const gates = new Map(tasks.map((task) => [task.taskId, deferred()]));
  const started = [];
  let claimIndex = 0;
  const pool = createBridgeTaskPool({
    maxConcurrency: 3,
    claimTask: async () => tasks[claimIndex++] ?? null,
    processTask: async (task) => {
      started.push(task.taskId);
      await gates.get(task.taskId).promise;
    }
  });

  pool.setEnabled(true);
  await pool.fill();
  await waitFor(() => started.length === 3);
  assert.deepEqual(started, ["one", "two", "three"]);
  assert.equal(pool.snapshot().activeTasks, 3);

  gates.get("two").resolve();
  await waitFor(() => started.includes("four"));
  assert.equal(pool.snapshot().activeTasks, 3);

  pool.setEnabled(false);
  gates.get("one").resolve();
  gates.get("three").resolve();
  gates.get("four").resolve();
  await waitFor(() => pool.snapshot().activeTasks === 0);
  assert.equal(claimIndex, 4);
});

test("task failure releases its worker and does not stop later tasks", async () => {
  const tasks = [{ taskId: "bad" }, { taskId: "good" }];
  const errors = [];
  const completed = [];
  let claimIndex = 0;
  const pool = createBridgeTaskPool({
    maxConcurrency: 1,
    claimTask: async () => tasks[claimIndex++] ?? null,
    processTask: async (task) => {
      if (task.taskId === "bad") throw new Error("expected failure");
      completed.push(task.taskId);
    },
    onTaskError: (error) => errors.push(error.message)
  });

  pool.setEnabled(true);
  await pool.fill();
  await waitFor(() => completed.length === 1 && pool.snapshot().activeTasks === 0);
  pool.setEnabled(false);
  assert.deepEqual(errors, ["expected failure"]);
  assert.deepEqual(completed, ["good"]);
});
