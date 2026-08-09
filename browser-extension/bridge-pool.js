(function installWebAiBridgePool(root) {
  "use strict";

  const DEFAULT_BRIDGE_CONCURRENCY = 10;
  const MAX_BRIDGE_CONCURRENCY = 10;

  function normalizeBridgeConcurrency(value, fallback = DEFAULT_BRIDGE_CONCURRENCY) {
    const parsed = Number(value);
    if (!Number.isInteger(parsed)) return fallback;
    return Math.max(1, Math.min(MAX_BRIDGE_CONCURRENCY, parsed));
  }

  function createBridgeTaskPool(options) {
    if (!options || typeof options.claimTask !== "function" || typeof options.processTask !== "function") {
      throw new TypeError("bridge pool requires claimTask and processTask functions");
    }

    let enabled = false;
    let maxConcurrency = normalizeBridgeConcurrency(options.maxConcurrency);
    let fillPromise;
    let refillScheduled = false;
    const active = new Map();

    function snapshot() {
      return {
        enabled,
        busy: active.size > 0,
        activeTasks: active.size,
        activeTaskIds: Array.from(active.keys()),
        maxConcurrency,
        availableWorkers: Math.max(0, maxConcurrency - active.size)
      };
    }

    function notify() {
      if (typeof options.onStateChange === "function") options.onStateChange(snapshot());
    }

    function scheduleFill() {
      if (!enabled || refillScheduled) return;
      refillScheduled = true;
      queueMicrotask(() => {
        refillScheduled = false;
        void fill().catch((error) => {
          if (typeof options.onTaskError === "function") options.onTaskError(error);
        });
      });
    }

    function start(task) {
      const taskId = String(task?.taskId ?? "");
      if (!taskId) throw new Error("claimed bridge task has no taskId");
      if (active.has(taskId)) throw new Error(`bridge task ${taskId} is already active`);

      const execution = Promise.resolve()
        .then(() => options.processTask(task))
        .catch((error) => {
          if (typeof options.onTaskError === "function") options.onTaskError(error, task);
        })
        .finally(() => {
          active.delete(taskId);
          notify();
          scheduleFill();
        });
      active.set(taskId, execution);
      notify();
    }

    async function fill() {
      if (!enabled) return snapshot();
      if (fillPromise) return fillPromise;

      const operation = (async () => {
        while (enabled && active.size < maxConcurrency) {
          const task = await options.claimTask();
          if (!task) break;
          start(task);
        }
        return snapshot();
      })();
      fillPromise = operation.finally(() => {
        fillPromise = undefined;
        notify();
      });
      return fillPromise;
    }

    function setEnabled(value) {
      enabled = Boolean(value);
      notify();
      if (enabled) scheduleFill();
      return snapshot();
    }

    function setMaxConcurrency(value) {
      maxConcurrency = normalizeBridgeConcurrency(value, maxConcurrency);
      notify();
      scheduleFill();
      return snapshot();
    }

    return {
      fill,
      setEnabled,
      setMaxConcurrency,
      snapshot
    };
  }

  root.WebAiBridgePool = Object.freeze({
    DEFAULT_BRIDGE_CONCURRENCY,
    MAX_BRIDGE_CONCURRENCY,
    normalizeBridgeConcurrency,
    createBridgeTaskPool
  });
})(globalThis);
