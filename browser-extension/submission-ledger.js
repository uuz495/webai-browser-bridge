(function initWebAiSubmissionLedger(globalScope) {
  "use strict";

  const SCHEMA_VERSION = 3;
  const MAX_TERMINAL_ENTRIES = 2_048;
  const TERMINAL_STATES = new Set(["completed", "failed"]);
  const STATES = new Set(["submit_planned", "submitted", "conversation_bound", "completed", "failed"]);

  function cleanText(value, maxLength) {
    return typeof value === "string" ? value.slice(0, maxLength) : "";
  }

  function finiteTimestamp(value, fallback = 0) {
    const parsed = Number(value);
    return Number.isFinite(parsed) && parsed >= 0 ? parsed : fallback;
  }

  function normalizeAppBinding(value) {
    if (!value || typeof value !== "object") return undefined;
    const requiredApp = cleanText(value.requiredApp, 128);
    const requestedApps = Array.isArray(value.requestedApps)
      ? value.requestedApps.map((entry) => cleanText(entry, 128)).filter(Boolean).slice(0, 8)
      : [];
    const selectedApps = Array.isArray(value.selectedApps)
      ? value.selectedApps.map((entry) => cleanText(entry, 128)).filter(Boolean).slice(0, 8)
      : [];
    const selectionEvidenceSha256 = cleanText(value.selectionEvidenceSha256, 64);
    if (
      value.schemaVersion !== 1
      || !requiredApp
      || value.selectionVerified !== true
      || requestedApps.length === 0
      || selectedApps.length === 0
      || !/^[0-9a-f]{64}$/u.test(selectionEvidenceSha256)
    ) return undefined;
    return {
      schemaVersion: 1,
      requiredApp,
      requestedApps,
      selectedApps,
      selectionVerified: true,
      selectionEvidenceSha256
    };
  }

  function entryKey(taskId, nonce) {
    return `${encodeURIComponent(cleanText(taskId, 256))}:${encodeURIComponent(cleanText(nonce, 256))}`;
  }

  function normalizeRecord(value) {
    if (!value || typeof value !== "object") return undefined;
    const migratedState = value.state === "committed"
      ? "submit_planned"
      : value.state === "confirmed" ? "conversation_bound" : value.state;
    const state = STATES.has(migratedState) ? migratedState : "submit_planned";
    return {
      schemaVersion: SCHEMA_VERSION,
      taskId: cleanText(value.taskId, 256),
      nonce: cleanText(value.nonce, 256),
      promptSha256: cleanText(value.promptSha256, 64),
      state,
      committedAtMs: finiteTimestamp(value.committedAtMs),
      updatedAtMs: finiteTimestamp(value.updatedAtMs),
      tabId: Number.isInteger(value.tabId) ? value.tabId : null,
      conversationUrl: cleanText(value.conversationUrl, 2_048),
      userTurnId: cleanText(value.userTurnId, 256),
      errorKind: cleanText(value.errorKind, 128),
      appBinding: normalizeAppBinding(value.appBinding)
    };
  }

  function normalizeLedger(value) {
    const rawEntries = value?.entries && typeof value.entries === "object" ? value.entries : {};
    const entries = {};
    for (const [key, raw] of Object.entries(rawEntries)) {
      const record = normalizeRecord(raw);
      if (record?.taskId && record?.nonce && record?.promptSha256) entries[key] = record;
    }
    return { schemaVersion: SCHEMA_VERSION, entries };
  }

  function pruneTerminalEntries(ledger, maxTerminalEntries = MAX_TERMINAL_ENTRIES) {
    const terminal = Object.entries(ledger.entries)
      .filter(([, record]) => TERMINAL_STATES.has(record.state))
      .sort((left, right) => left[1].updatedAtMs - right[1].updatedAtMs);
    const excess = Math.max(0, terminal.length - maxTerminalEntries);
    for (let index = 0; index < excess; index += 1) delete ledger.entries[terminal[index][0]];
    return ledger;
  }

  function inspect(value, identity) {
    const ledger = normalizeLedger(value);
    const key = entryKey(identity.taskId, identity.nonce);
    const record = ledger.entries[key];
    if (!record) return { ledger, key, outcome: "missing" };
    if (record.promptSha256 !== identity.promptSha256) {
      return { ledger, key, record, outcome: "conflict" };
    }
    return { ledger, key, record, outcome: "duplicate" };
  }

  function commit(value, identity, nowMs, tabId, details = {}) {
    const inspected = inspect(value, identity);
    if (inspected.outcome !== "missing") return inspected;
    const now = finiteTimestamp(nowMs, Date.now());
    const record = {
      schemaVersion: SCHEMA_VERSION,
      taskId: cleanText(identity.taskId, 256),
      nonce: cleanText(identity.nonce, 256),
      promptSha256: cleanText(identity.promptSha256, 64),
      state: "submit_planned",
      committedAtMs: now,
      updatedAtMs: now,
      tabId: Number.isInteger(tabId) ? tabId : null,
      conversationUrl: "",
      userTurnId: "",
      errorKind: "",
      appBinding: normalizeAppBinding(details.appBinding)
    };
    inspected.ledger.entries[inspected.key] = record;
    pruneTerminalEntries(inspected.ledger);
    return { ...inspected, record, outcome: "committed" };
  }

  function transition(value, identity, nextState, nowMs, details = {}) {
    const inspected = inspect(value, identity);
    if (inspected.outcome !== "duplicate") return inspected;
    const current = inspected.record;
    if (TERMINAL_STATES.has(current.state)) return { ...inspected, outcome: "terminal" };
    const allowed = current.state === nextState
      || (current.state === "submit_planned" && ["submitted", "failed"].includes(nextState))
      || (current.state === "submitted" && ["conversation_bound", "failed"].includes(nextState))
      || (current.state === "conversation_bound" && TERMINAL_STATES.has(nextState));
    if (!allowed) return { ...inspected, outcome: "invalid-transition" };
    const record = {
      ...current,
      state: nextState,
      updatedAtMs: finiteTimestamp(nowMs, Date.now()),
      conversationUrl: cleanText(details.conversationUrl, 2_048) || current.conversationUrl,
      userTurnId: cleanText(details.userTurnId, 256) || current.userTurnId,
      errorKind: cleanText(details.errorKind, 128) || current.errorKind
    };
    inspected.ledger.entries[inspected.key] = record;
    pruneTerminalEntries(inspected.ledger);
    return { ...inspected, record, outcome: "transitioned" };
  }

  globalScope.WebAiSubmissionLedger = Object.freeze({
    MAX_TERMINAL_ENTRIES,
    commit,
    entryKey,
    inspect,
    normalizeLedger,
    transition
  });
  if (typeof module !== "undefined" && module.exports) module.exports = globalScope.WebAiSubmissionLedger;
})(typeof globalThis !== "undefined" ? globalThis : this);
