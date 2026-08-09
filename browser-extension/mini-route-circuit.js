(function initMiniRouteCircuit(globalScope) {
  "use strict";

  const DEFAULT_BASE_COOLDOWN_MS = 10 * 60 * 1000;
  // An explicit account-level limit is stronger evidence than a merely fast
  // or misrouted completion.  Do not spend another Pro request ten minutes
  // later: start its circuit at one hour, then back off exponentially.
  const DEFAULT_ACCOUNT_RATE_LIMIT_BASE_COOLDOWN_MS = 60 * 60 * 1000;
  const DEFAULT_MAX_COOLDOWN_MS = 6 * 60 * 60 * 1000;
  const DEFAULT_PROBE_LEASE_MS = 30 * 60 * 1000;

  function finiteNonNegative(value, fallback) {
    const parsed = Number(value);
    return Number.isFinite(parsed) && parsed >= 0 ? parsed : fallback;
  }

  function isDismissibleTooManyRequestsEvidence(value) {
    const evidence = String(value ?? "").slice(0, 240);
    return /account-rate-limited/i.test(evidence)
      && /too many requests/i.test(evidence)
      && /(?:^|\s)got it(?:\s|$)/i.test(evidence);
  }

  function normalizeState(value) {
    const state = value && typeof value === "object" ? value : {};
    const lastMiniEvidence = typeof state.lastMiniEvidence === "string" ? state.lastMiniEvidence.slice(0, 240) : "";
    const lastMiniAtMs = finiteNonNegative(state.lastMiniAtMs, 0);
    if (isDismissibleTooManyRequestsEvidence(lastMiniEvidence)) {
      // Releases persisted cooldown/quarantine state written by older extension builds
      // that misclassified the dismissible ChatGPT page notice as account throttling.
      // Keep timestamp/evidence only so the runner can correlate and ignore the matching
      // native cooldown file from the same historical incident.
      return {
        schemaVersion: 2,
        streak: 0,
        avoidUntilMs: 0,
        lastMiniAtMs,
        lastMiniEvidence,
        cooldownBaseMs: 0,
        probeTaskId: "",
        probeLeaseUntilMs: 0
      };
    }
    return {
      schemaVersion: 2,
      streak: Math.max(0, Math.trunc(finiteNonNegative(state.streak, 0))),
      avoidUntilMs: finiteNonNegative(state.avoidUntilMs, 0),
      lastMiniAtMs,
      lastMiniEvidence,
      cooldownBaseMs: finiteNonNegative(state.cooldownBaseMs, 0),
      probeTaskId: typeof state.probeTaskId === "string" ? state.probeTaskId.slice(0, 160) : "",
      probeLeaseUntilMs: finiteNonNegative(state.probeLeaseUntilMs, 0)
    };
  }

  function normalizeOptions(options) {
    return {
      baseCooldownMs: finiteNonNegative(options?.baseCooldownMs, DEFAULT_BASE_COOLDOWN_MS),
      maxCooldownMs: finiteNonNegative(options?.maxCooldownMs, DEFAULT_MAX_COOLDOWN_MS),
      probeLeaseMs: finiteNonNegative(options?.probeLeaseMs, DEFAULT_PROBE_LEASE_MS)
    };
  }

  function cooldownMsForStreak(streak, options) {
    const config = normalizeOptions(options);
    const exponent = Math.max(0, Math.min(30, Math.trunc(streak) - 1));
    return Math.min(config.maxCooldownMs, config.baseCooldownMs * (2 ** exponent));
  }

  function decide(stateValue, nowMs, taskId, options) {
    const state = normalizeState(stateValue);
    const now = finiteNonNegative(nowMs, Date.now());
    if (state.streak === 0) return { action: "pro", reason: "circuit-closed", state };
    if (now < state.avoidUntilMs) {
      return { action: "extra-high", reason: "mini-route-cooldown", state };
    }

    const task = String(taskId ?? "").slice(0, 160);
    if (state.probeTaskId && now < state.probeLeaseUntilMs) {
      if (state.probeTaskId === task) {
        return { action: "pro", reason: "half-open-existing-probe", state };
      }
      return { action: "extra-high", reason: "half-open-probe-in-flight", state };
    }

    const config = normalizeOptions(options);
    const nextState = {
      ...state,
      probeTaskId: task,
      probeLeaseUntilMs: now + config.probeLeaseMs
    };
    return { action: "pro", reason: "half-open-probe", state: nextState };
  }

  function recordMini(stateValue, nowMs, evidence, options) {
    const state = normalizeState(stateValue);
    const now = finiteNonNegative(nowMs, Date.now());
    const streak = state.streak + 1;
    const baseCooldownMs = Math.max(normalizeOptions(options).baseCooldownMs, state.cooldownBaseMs);
    return {
      ...state,
      streak,
      cooldownBaseMs: baseCooldownMs,
      avoidUntilMs: now + cooldownMsForStreak(streak, { ...options, baseCooldownMs }),
      lastMiniAtMs: now,
      lastMiniEvidence: String(evidence ?? "mini").slice(0, 240),
      probeTaskId: "",
      probeLeaseUntilMs: 0
    };
  }

  function recordAccountRateLimit(stateValue, nowMs, evidence, options) {
    const state = normalizeState(stateValue);
    const now = finiteNonNegative(nowMs, Date.now());
    const configuredBase = finiteNonNegative(
      options?.accountRateLimitBaseCooldownMs,
      DEFAULT_ACCOUNT_RATE_LIMIT_BASE_COOLDOWN_MS
    );
    const baseCooldownMs = Math.max(configuredBase, state.cooldownBaseMs);
    const streak = state.streak + 1;
    return {
      ...state,
      streak,
      cooldownBaseMs: baseCooldownMs,
      avoidUntilMs: now + cooldownMsForStreak(streak, { ...options, baseCooldownMs }),
      lastMiniAtMs: now,
      lastMiniEvidence: String(evidence ?? "account-rate-limited").slice(0, 240),
      probeTaskId: "",
      probeLeaseUntilMs: 0
    };
  }

  function recordStrictProSuccess() {
    return normalizeState(undefined);
  }

  function releaseProbe(stateValue, taskId) {
    const state = normalizeState(stateValue);
    if (state.probeTaskId !== String(taskId ?? "")) return state;
    return {
      ...state,
      probeTaskId: "",
      probeLeaseUntilMs: 0
    };
  }

  const api = {
    DEFAULT_BASE_COOLDOWN_MS,
    DEFAULT_ACCOUNT_RATE_LIMIT_BASE_COOLDOWN_MS,
    DEFAULT_MAX_COOLDOWN_MS,
    DEFAULT_PROBE_LEASE_MS,
    normalizeState,
    isDismissibleTooManyRequestsEvidence,
    cooldownMsForStreak,
    decide,
    recordMini,
    recordAccountRateLimit,
    recordStrictProSuccess,
    releaseProbe
  };

  globalScope.WebAiMiniRouteCircuit = api;
  if (typeof module !== "undefined" && module.exports) module.exports = api;
})(typeof globalThis !== "undefined" ? globalThis : this);
