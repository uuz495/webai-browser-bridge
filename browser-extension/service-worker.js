importScripts("bridge-pool.js", "model-picker-policy.js", "mini-route-circuit.js", "surface-adapter.js", "submission-ledger.js", "chatgpt-ui-interruptions.js");

const CHATGPT_URL_PATTERN = /^https:\/\/chatgpt\.com\//i;
const NATIVE_HOST_NAME = "com.webai.dispatch";
const PRIVACY_CONSENT_VERSION = 1;
const PRIVACY_CONSENT_STORAGE_KEY = "privacyConsentVersion";
const MIN_STRICT_PRO_ACTIVITY_SECONDS = 10;
const MIN_TRUSTED_THINKING_SECONDS = 10;
const MIN_INVESTIGATE_ANSWER_CHARACTERS = 160;
const COMPLETED_ANSWER_RECOVERY_MAX_RELOADS = 3;
const BROWSER_RECOVERY_MAX_TASK_ATTEMPTS = 3;
const BROWSER_RECOVERY_BASE_DELAY_MS = 2_000;
const CONVERSATION_REOPEN_MAX_ATTEMPTS = 3;
const CONVERSATION_REOPEN_ATTEMPT_TIMEOUT_MS = 20_000;
const CONVERSATION_REOPEN_EXHAUSTED_LABEL = "conversation-reopen-exhausted-after-task-bound-completion";
const READ_ONLY_INSPECT_MODEL_PROFILE = "chatgpt-read-only-inspect";
const READ_ONLY_RECENT_INDEX_PROMPT = "Read-only recent conversation index. Never submit this text.";
const READ_ONLY_XHIGH_PROJECT_ROOT_PROBE = "Read-only XHigh project-root inheritance probe. Never submit this text.";
const XHIGH_SEED_BINDING_KEY = "verifiedXHighSeedBinding";
const CHATGPT_SURFACE_VERSION = WebAiSurfaceAdapter.SURFACE_VERSION;
const CHATGPT_SURFACE_LOCATORS = WebAiSurfaceAdapter.LOCATORS;
const DISMISSIBLE_UI_SEND_RETRY_LIMIT = 3;
const AUTHORIZED_PRO_MATH_PROMPT = "请使用当前 Pro 模型，完整解答下面这道高考数学压轴风格题。要求只使用高中数学范围内的方法（可用导数，不使用泰勒展开或洛必达法则），写出严谨证明：已知 x≥1。（1）证明 ln x≥2(x-1)/(x+1)；（2）求最大的实数 m，使得对任意 x≥1，恒有 ln x≥2(x-1)/(x+1)+m((x-1)/(x+1))^3。";
const readOnlyInspectionTabReservations = new Set();

async function privacyConsentStatus() {
  const stored = await chrome.storage.local.get([
    PRIVACY_CONSENT_STORAGE_KEY,
    "privacyConsentAcceptedAtMs"
  ]);
  const version = Math.max(0, Math.trunc(Number(stored[PRIVACY_CONSENT_STORAGE_KEY]) || 0));
  return {
    requiredVersion: PRIVACY_CONSENT_VERSION,
    acceptedVersion: version,
    granted: version >= PRIVACY_CONSENT_VERSION,
    acceptedAtMs: Number(stored.privacyConsentAcceptedAtMs || 0) || 0
  };
}

async function requirePrivacyConsent() {
  const status = await privacyConsentStatus();
  if (!status.granted) {
    throw new BridgeExecutionError(
      "privacy-consent-required",
      "WebAI local data handling consent is required before this operation can access ChatGPT task data.",
      false
    );
  }
  return status;
}

async function setPrivacyConsent(accepted) {
  if (accepted === true) {
    await chrome.storage.local.set({
      [PRIVACY_CONSENT_STORAGE_KEY]: PRIVACY_CONSENT_VERSION,
      privacyConsentAcceptedAtMs: Date.now()
    });
    return privacyConsentStatus();
  }
  await setAutomaticBridge(false);
  await chrome.storage.local.set({
    [PRIVACY_CONSENT_STORAGE_KEY]: 0,
    privacyConsentAcceptedAtMs: 0
  });
  return privacyConsentStatus();
}

async function assertSurfaceCanary(probe) {
  const key = "chatgptSurfaceCanary";
  const fingerprint = WebAiSurfaceAdapter.fingerprint(probe);
  const stored = (await chrome.storage.local.get(key))[key];
  if (stored?.surfaceVersion === CHATGPT_SURFACE_VERSION && stored?.fingerprint && stored.fingerprint !== fingerprint) {
    throw new BridgeExecutionError(
      "surface-fingerprint-quarantined",
      "The ChatGPT surface fingerprint changed. The new surface is quarantined before submission.",
      false
    );
  }
  await chrome.storage.local.set({
    [key]: { surfaceVersion: CHATGPT_SURFACE_VERSION, fingerprint, observedAtMs: Date.now() }
  });
  return fingerprint;
}

async function closeSelfReloadSurfaces() {
  const popupUrl = chrome.runtime.getURL("popup.html");
  const tabs = await chrome.tabs.query({});
  const reloadTabs = tabs.filter((tab) => {
    if (!tab.id || typeof tab.url !== "string" || !tab.url.startsWith(popupUrl)) return false;
    try {
      return new URL(tab.url).searchParams.get("webai-reload") === "1";
    } catch {
      return false;
    }
  });
  if (reloadTabs.length > 0) {
    for (const tab of reloadTabs) {
      const siblings = Number.isInteger(tab.windowId)
        ? await chrome.tabs.query({ windowId: tab.windowId })
        : [];
      if (siblings.length === 1) {
        await chrome.tabs.update(tab.id, { url: "https://chatgpt.com/", active: true });
      } else {
        await chrome.tabs.remove(tab.id);
      }
    }
  }
}

closeSelfReloadSurfaces().catch(() => undefined);

async function findChatGptTab() {
  const [active] = await chrome.tabs.query({ active: true, currentWindow: true });
  if (active?.id && CHATGPT_URL_PATTERN.test(active.url ?? "")) {
    return active;
  }

  const tabs = await chrome.tabs.query({ url: "https://chatgpt.com/*" });
  const visible = tabs.find((tab) => tab.id && tab.active) ?? tabs.find((tab) => tab.id);
  if (!visible) {
    throw new Error("Open chatgpt.com in this Chrome profile before running the check.");
  }
  return visible;
}

const READ_ONLY_PAGE_PROBE = `(() => {
  const visible = (element) => {
    if (!element) return false;
    const style = getComputedStyle(element);
    const box = element.getBoundingClientRect();
    return style.display !== "none" && style.visibility !== "hidden" && box.width > 0 && box.height > 0;
  };
  const uiInterruption = (() => {
    const uiVisible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== "none" && style.visibility !== "hidden" && box.width > 0 && box.height > 0;
    };
    const uiNormalize = (value) => String(value ?? "").trim().replace(/\\s+/g, " ");
    const uiExactTitle = (element) => {
      if (!element) return false;
      const candidates = [
        element,
        ...Array.from(element.querySelectorAll?.('h1, h2, h3, [role="heading"], strong, p, span, div') ?? [])
      ];
      return candidates.some((entry) => /^Too many requests$/i.test(uiNormalize(entry.innerText ?? entry.textContent ?? "")));
    };
    const actions = Array.from(document.querySelectorAll?.('button, [role="button"]') ?? [])
      .filter(uiVisible)
      .filter((entry) => /^Got it$/i.test(uiNormalize(
        entry.innerText ?? entry.textContent ?? entry.getAttribute?.('aria-label') ?? entry.getAttribute?.('title') ?? ''
      )));
    for (const action of actions) {
      let scope = action.closest?.('[role="dialog"], [aria-modal="true"], [role="alert"]') ?? null;
      if (!scope) {
        let candidate = action.parentElement;
        for (let depth = 0; candidate && candidate !== document.body && depth < 8; depth += 1) {
          if (uiVisible(candidate) && uiExactTitle(candidate)) {
            scope = candidate;
            break;
          }
          candidate = candidate.parentElement;
        }
      }
      if (!scope || !uiVisible(scope) || !uiExactTitle(scope)) continue;
      const box = action.getBoundingClientRect();
      return {
        kind: "too-many-requests",
        dismissible: true,
        actionLabel: "Got it",
        message: uiNormalize(scope.innerText ?? scope.textContent ?? "").slice(0, 1_000),
        point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
      };
    }
    return null;
  })();
  const firstVisible = (selectors) => selectors
    .map((selector) => document.querySelector(selector))
    .find(visible);
  const loginControl = firstVisible([
    '[data-testid="login-button"]',
    '[data-testid="signup-button"]'
  ]);
  const composer = firstVisible([
    '#prompt-textarea',
    '[data-testid="composer"] [contenteditable="true"]',
    'textarea[placeholder]'
  ]);
  const modelButton = firstVisible([
    'button.__composer-pill[aria-haspopup="menu"]',
    'button[data-testid="model-switcher-dropdown-button"]',
    '[data-testid="model-switcher-dropdown-button"]',
    'button[aria-label*="Model"][aria-haspopup]',
    'button[aria-label*="model"][aria-haspopup]',
    'button[aria-label*="ChatGPT"][aria-haspopup]'
  ]) ?? Array.from(document.querySelectorAll('button[aria-haspopup="menu"]'))
    .find((button) => visible(button) && /^(Pro|Extended)(\\s|$)/i.test((button.textContent ?? '').trim()));
  const modelText = (modelButton?.textContent ?? "").trim().replace(/\\s+/g, " ").slice(0, 120);
  const titleText = document.title.slice(0, 120);
  const visibleProLabel = Array.from(document.querySelectorAll('header, nav, button, [role="button"]'))
    .filter(visible)
    .some((element) => /(^|\\s)(ChatGPT Pro|Pro)(\\s|$)/i.test((element.textContent ?? '').trim()));
  return {
    schemaVersion: 1,
    urlOrigin: location.origin,
    loggedIn: !loginControl,
    loginControlsVisible: Boolean(loginControl),
    composerVisible: Boolean(composer),
    modelButtonVisible: Boolean(modelButton),
    uiInterruption,
    modelText,
    proSignal: /(^|\\s)Pro($|\\s)/i.test(modelText) || visibleProLabel,
    title: titleText
  };
})()`;

async function inspectChatGptTab() {
  const tab = await findChatGptTab();
  const target = { tabId: tab.id };
  let attached = false;
  try {
    await chrome.debugger.attach(target, "1.3");
    attached = true;
    const response = await chrome.debugger.sendCommand(target, "Runtime.evaluate", {
      expression: READ_ONLY_PAGE_PROBE,
      returnByValue: true,
      awaitPromise: true
    });
    if (response?.exceptionDetails) {
      throw new Error("The read-only page probe failed inside the ChatGPT tab.");
    }
    return {
      tabId: tab.id,
      windowId: tab.windowId,
      ...response?.result?.value
    };
  } finally {
    if (attached) {
      await chrome.debugger.detach(target).catch(() => undefined);
    }
  }
}

async function pingNativeHost() {
  const requestId = crypto.randomUUID();
  const response = await chrome.runtime.sendNativeMessage(NATIVE_HOST_NAME, {
    type: "ping",
    protocolVersion: 1,
    requestId
  });
  if (!response?.ok || response.requestId !== requestId || response.protocolVersion !== 1) {
    throw new Error("Native host returned an invalid or uncorrelated ping response.");
  }
  return response;
}

async function checkDaemonHealth() {
  const requestId = crypto.randomUUID();
  const response = await chrome.runtime.sendNativeMessage(NATIVE_HOST_NAME, {
    type: "daemon-health",
    protocolVersion: 1,
    requestId
  });
  if (!response?.ok || response.requestId !== requestId || response.protocolVersion !== 1) {
    throw new Error("Native host returned an invalid daemon-health response.");
  }
  return response;
}

async function submitAuthorizedProMathTest() {
  const tab = await findChatGptTab();
  const target = { tabId: tab.id };
  let attached = false;
  try {
    await chrome.debugger.attach(target, "1.3");
    attached = true;

    const preflight = await chrome.debugger.sendCommand(target, "Runtime.evaluate", {
      expression: READ_ONLY_PAGE_PROBE,
      returnByValue: true,
      awaitPromise: true
    });
    const state = preflight?.result?.value;
    if (preflight?.exceptionDetails || !state?.loggedIn || !state?.composerVisible) {
      throw new Error("The ChatGPT tab is not logged in with a visible composer.");
    }
    if (!state?.modelButtonVisible) {
      throw new Error("The current model control is not visible; refusing to submit.");
    }

    const focusResult = await chrome.debugger.sendCommand(target, "Runtime.evaluate", {
      expression: `(() => {
        const visible = (element) => {
          if (!element) return false;
          const style = getComputedStyle(element);
          const box = element.getBoundingClientRect();
          return style.display !== "none" && style.visibility !== "hidden" && box.width > 0 && box.height > 0;
        };
        const composer = [
          document.querySelector('#prompt-textarea'),
          document.querySelector('[data-testid="composer"] [contenteditable="true"]'),
          document.querySelector('textarea[placeholder]')
        ].find(visible);
        if (!composer) return { ok: false, error: "composer-missing" };
        const currentText = (composer.value ?? composer.innerText ?? composer.textContent ?? "").trim();
        if (currentText) return { ok: false, error: "composer-not-empty" };
        composer.focus();
        return { ok: true };
      })()`,
      returnByValue: true
    });
    if (!focusResult?.result?.value?.ok) {
      throw new Error(`Refusing to overwrite the composer: ${focusResult?.result?.value?.error ?? "unknown"}.`);
    }

    await chrome.debugger.sendCommand(target, "Input.insertText", {
      text: AUTHORIZED_PRO_MATH_PROMPT
    });
    await new Promise((resolve) => setTimeout(resolve, 250));

    const submitResult = await chrome.debugger.sendCommand(target, "Runtime.evaluate", {
      expression: `(() => {
        const visible = (element) => {
          if (!element) return false;
          const style = getComputedStyle(element);
          const box = element.getBoundingClientRect();
          return style.display !== "none" && style.visibility !== "hidden" && box.width > 0 && box.height > 0;
        };
        const selectors = [
          'button[data-testid="send-button"]',
          'button[aria-label="Send prompt"]',
          'button[aria-label="发送提示"]',
          'button[aria-label="Send"]',
          'button[aria-label="发送"]'
        ];
        const send = selectors.map((selector) => document.querySelector(selector)).find(visible);
        if (!send) return { ok: false, error: "send-button-missing" };
        if (send.disabled || send.getAttribute('aria-disabled') === 'true') {
          return { ok: false, error: "send-button-disabled" };
        }
        send.click();
        return { ok: true };
      })()`,
      returnByValue: true
    });
    if (!submitResult?.result?.value?.ok) {
      throw new Error(`The prompt was inserted but not submitted: ${submitResult?.result?.value?.error ?? "unknown"}.`);
    }
    return {
      submitted: true,
      tabId: tab.id,
      windowId: tab.windowId,
      modelText: state.modelText,
      promptKind: "authorized-pro-math-test"
    };
  } finally {
    if (attached) {
      await chrome.debugger.detach(target).catch(() => undefined);
    }
  }
}

class BridgeExecutionError extends Error {
  constructor(kind, message, submitted = false) {
    super(message);
    this.name = "BridgeExecutionError";
    this.kind = kind;
    this.submitted = submitted;
  }
}

// The native host deliberately caps terminal error text at 4096 Unicode scalar
// values. Keep a little headroom here (JS slices UTF-16 code units) so even a
// diagnostic-rich UI failure can always be reported and release its claim.
function boundedNativeTaskError(value) {
  return String(value ?? "").slice(0, 4_000);
}

function boundedTerminalField(value, maximum) {
  if (typeof value !== "string") return value;
  // The native host validates UTF-8 byte length, whereas String#slice counts
  // UTF-16 code units.  A Chinese Activity label could therefore pass this
  // browser-side 256-character cap and still exceed the host's 256-byte field
  // limit, making a completed read-only task look like a bridge failure.
  let result = "";
  let used = 0;
  for (const character of value) {
    const width = new TextEncoder().encode(character).byteLength;
    if (used + width > maximum) break;
    result += character;
    used += width;
  }
  return result;
}

function compactReadOnlyInspectionAnswer(value) {
  // Unlike ordinary answers, inspection output is transport metadata.  Preserve
  // only the fields needed to identify the bound conversation and its routing
  // state; full DOM snippets remain in the browser diagnostics.  This avoids
  // passing escaped turn/activity text through the native-host message.
  try {
    const parsed = JSON.parse(String(value ?? ""));
    if (parsed?.kind === "xhigh-project-root-inheritance") {
      return JSON.stringify({
        schemaVersion: 1, readOnly: true, submitted: false, kind: parsed.kind,
        seedUrl: String(parsed.seedUrl ?? '').slice(0, 512),
        seedModel: String(parsed.seedModel ?? '').slice(0, 160),
        projectUrl: String(parsed.projectUrl ?? '').slice(0, 512),
        projectLink: String(parsed.projectLink ?? '').slice(0, 512),
        rootModel: String(parsed.rootModel ?? '').slice(0, 160),
        rootXHighVerified: Boolean(parsed.rootXHighVerified),
        rootUserCount: Number(parsed.rootUserCount ?? -1),
        rootAssistantCount: Number(parsed.rootAssistantCount ?? -1),
        rootModelControls: Array.isArray(parsed.rootModelControls) ? parsed.rootModelControls.slice(0,20) : [],
        rootNavigationControls: Array.isArray(parsed.rootNavigationControls) ? parsed.rootNavigationControls.slice(0,40) : [],
        blankNewChatAvailable: Boolean(parsed.blankNewChatAvailable),
        blankUrl: String(parsed.blankUrl ?? '').slice(0,512),
        blankModel: String(parsed.blankModel ?? '').slice(0,160),
        blankXHighVerified: Boolean(parsed.blankXHighVerified),
        blankUserCount: Number(parsed.blankUserCount ?? -1),
        blankAssistantCount: Number(parsed.blankAssistantCount ?? -1)
      });
    }
    const turns = Array.isArray(parsed?.turns) ? parsed.turns : [];
    const latestAssistant = [...turns].reverse().find((turn) =>
      String(turn?.turnId ?? "") === String(parsed?.lastAssistantTurnId ?? "")
      || String(turn?.role ?? "").toLowerCase() === "assistant"
    );
    return JSON.stringify({
      schemaVersion: parsed?.schemaVersion ?? 1,
      readOnly: true,
      submitted: false,
      capturedAt: String(parsed?.capturedAt ?? "").slice(0, 64),
      url: String(parsed?.url ?? "").slice(0, 512),
      title: String(parsed?.title ?? "").slice(0, 128),
      userCount: Number(parsed?.userCount ?? 0),
      assistantCount: Number(parsed?.assistantCount ?? 0),
      generating: Boolean(parsed?.generating),
      lastUserTurnId: String(parsed?.lastUserTurnId ?? "").slice(0, 128),
      lastAssistantTurnId: String(parsed?.lastAssistantTurnId ?? "").slice(0, 128),
      modelControls: Array.isArray(parsed?.modelControls)
        ? parsed.modelControls.slice(0, 20).map((entry) => ({
            text: String(entry?.text ?? '').slice(0, 160),
            ariaLabel: String(entry?.ariaLabel ?? '').slice(0, 240),
            testId: String(entry?.testId ?? '').slice(0, 160)
          }))
        : [],
      navigationControls: Array.isArray(parsed?.navigationControls)
        ? parsed.navigationControls.slice(0, 80).map((entry) => ({
            text: String(entry?.text ?? '').slice(0, 160),
            ariaLabel: String(entry?.ariaLabel ?? '').slice(0, 240),
            testId: String(entry?.testId ?? '').slice(0, 160),
            href: String(entry?.href ?? '').slice(0, 512)
          }))
        : [],
      activity: {
        verified: Boolean(parsed?.activity?.verified),
        durationSeconds: Number.isFinite(Number(parsed?.activity?.durationSeconds))
          ? Number(parsed.activity.durationSeconds)
          : null,
        label: String(parsed?.activity?.label ?? "").slice(0, 128)
      },
      recoveredReport: parsed?.recoveredReport && typeof parsed.recoveredReport === "object"
        ? {
            accepted: Boolean(parsed.recoveredReport.accepted),
            artifactStatus: String(parsed.recoveredReport.artifactStatus ?? "").slice(0, 64),
            artifactWarning: String(parsed.recoveredReport.artifactWarning ?? "").slice(0, 160),
            reportName: String(parsed.recoveredReport.reportName ?? "").slice(0, 256),
            reportPath: String(parsed.recoveredReport.reportPath ?? "").slice(0, 2_000),
            size: Number(parsed.recoveredReport.size ?? 0)
          }
        : undefined,
      // This bounded excerpt lets the steward decide whether the recovered
      // answer is usable without putting an unbounded transcript on the
      // native-message path.  The complete answer remains in ChatGPT.
      latestAssistantExcerpt: boundedTerminalField(String(latestAssistant?.text ?? ""), 768),
      latestAssistantText: boundedTerminalField(String(latestAssistant?.text ?? ""), 12_000),
      latestAssistantExcerptTruncated: Boolean(latestAssistant?.truncated)
    });
  } catch (_) {
    return JSON.stringify({ schemaVersion: 1, readOnly: true, submitted: false, inspection: "unparseable" });
  }
}

let automaticBridgeEnabled = false;
let nativeBridgePort;
let bridgePollTimer;
let bridgePool;
let automaticBridgeMaxConcurrency = WebAiBridgePool.DEFAULT_BRIDGE_CONCURRENCY;
let bridgeLastActivity;
let bridgeLastError;
let bridgeBindingWriteChain = Promise.resolve();
let miniRouteCircuitWriteChain = Promise.resolve();
let submissionLedgerWriteChain = Promise.resolve();
const pendingNativeRequests = new Map();

const MINI_ROUTE_CIRCUIT_STORAGE_KEY = "miniRouteCircuit";
const SUBMISSION_LEDGER_STORAGE_KEY = "bridgeSubmissionLedger";
const AUTOMATIC_BRIDGE_ALARM = "webai-automatic-bridge-poll";
// A strict-Pro rejection may need more than one usable XHigh attempt.  Each
// attempt is a separately ledgered conversation, and retries are deliberately
// bounded so an outage cannot turn into unbounded paid work.
const EXTRA_HIGH_FALLBACK_MAX_ATTEMPTS = 3;
const EXTRA_HIGH_FALLBACK_BASE_DELAY_MS = 10_000;
const NATIVE_BRIDGE_HEARTBEAT_TIMEOUT_MS = 5_000;
let bridgeHeartbeatInFlight = false;

async function promptSha256(value) {
  const bytes = new TextEncoder().encode(String(value ?? ""));
  const digest = await crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

async function automaticSubmissionIdentity(task) {
  if (!task?.taskId || !task?.nonce) {
    throw new BridgeExecutionError("bad-task", "Extension task has no durable task id or nonce.");
  }
  return {
    taskId: String(task.taskId),
    // A strict-Pro completion may enter one controlled XHigh fallback lane.
    // That lane uses distinct, bounded retry attempts (with exponential
    // backoff) and reports through the same native task nonce, so scope only
    // the local submission-ledger identity. Ordinary recovery keeps the
    // unsuffixed identity and therefore remains at-most-once.
    nonce: task.submissionAttempt
      ? `${String(task.nonce)}:${String(task.submissionAttempt)}`
      : String(task.nonce),
    promptSha256: await promptSha256(task.prompt)
  };
}

function mutateSubmissionLedger(mutator) {
  const operation = submissionLedgerWriteChain.catch(() => undefined).then(async () => {
    const stored = await chrome.storage.local.get(SUBMISSION_LEDGER_STORAGE_KEY);
    const result = mutator(stored[SUBMISSION_LEDGER_STORAGE_KEY]);
    await chrome.storage.local.set({ [SUBMISSION_LEDGER_STORAGE_KEY]: result.ledger });
    return result;
  });
  submissionLedgerWriteChain = operation.catch(() => undefined);
  return operation;
}

async function inspectAutomaticTaskSubmission(identity) {
  const stored = await chrome.storage.local.get(SUBMISSION_LEDGER_STORAGE_KEY);
  return WebAiSubmissionLedger.inspect(stored[SUBMISSION_LEDGER_STORAGE_KEY], identity);
}

function committedSubmissionError(result) {
  const conflict = result.outcome === "conflict";
  return new BridgeExecutionError(
    conflict ? "submission-identity-conflict" : "duplicate-submit-blocked",
    conflict
      ? "The task id and nonce were already committed for a different prompt; refusing to submit."
      : `The task was already durably committed before a prior send attempt (state=${result.record?.state ?? "committed"}); refusing to submit it again.`,
    true
  );
}

async function commitAutomaticTaskSubmission(identity, tabId, appBinding) {
  const result = await mutateSubmissionLedger((state) =>
    WebAiSubmissionLedger.commit(state, identity, Date.now(), tabId, { appBinding }));
  if (result.outcome === "duplicate" || result.outcome === "conflict") {
    throw committedSubmissionError(result);
  }
  if (result.outcome !== "committed") {
    throw new BridgeExecutionError("submission-ledger-unavailable", `Unexpected submission ledger outcome: ${result.outcome}.`);
  }
  return result.record;
}

function transitionAutomaticTaskSubmission(identity, nextState, details = {}) {
  return mutateSubmissionLedger((state) =>
    WebAiSubmissionLedger.transition(state, identity, nextState, Date.now(), details));
}

async function recordAutomaticTaskProgress(task, phase, details = {}) {
  const identity = await automaticSubmissionIdentity(task);
  return nativeBridgeRequest("record-extension-task-progress", {
    taskId: String(task.taskId),
    nonce: String(task.nonce),
    progressPhase: phase,
    promptSha256: identity.promptSha256,
    userTurnId: String(details.userTurnId ?? ""),
    conversationUrl: String(details.conversationUrl ?? ""),
    capturedAt: new Date().toISOString()
  });
}

function mutateMiniRouteCircuit(mutator) {
  const operation = miniRouteCircuitWriteChain.catch(() => undefined).then(async () => {
    const stored = await chrome.storage.local.get(MINI_ROUTE_CIRCUIT_STORAGE_KEY);
    const result = mutator(stored[MINI_ROUTE_CIRCUIT_STORAGE_KEY]);
    await chrome.storage.local.set({ [MINI_ROUTE_CIRCUIT_STORAGE_KEY]: result.state });
    return result.value;
  });
  miniRouteCircuitWriteChain = operation.catch(() => undefined);
  return operation;
}

function claimMiniRouteCircuit(task) {
  if (task.modelProfile !== "chatgpt-pro" || task.modelFallback === true) {
    return Promise.resolve({ action: "unchanged", reason: "not-a-Pro-root-request" });
  }
  return mutateMiniRouteCircuit((state) => {
    const decision = WebAiMiniRouteCircuit.decide(state, Date.now(), task.taskId);
    return { state: decision.state, value: decision };
  });
}

function recordMiniRouteIncident(error) {
  const evidence = String(error?.miniRouteEvidence ?? error?.message ?? "mini route").slice(0, 240);
  return mutateMiniRouteCircuit((state) => ({
    state: WebAiMiniRouteCircuit.recordMini(state, Date.now(), evidence),
    value: undefined
  }));
}

function recordAccountRateLimitIncident(error) {
  const evidence = String(error?.miniRouteEvidence ?? error?.message ?? "account-rate-limited").slice(0, 240);
  return mutateMiniRouteCircuit((state) => ({
    state: WebAiMiniRouteCircuit.recordAccountRateLimit(state, Date.now(), evidence),
    value: undefined
  }));
}

function recordStrictProRouteSuccess() {
  return mutateMiniRouteCircuit((state) => ({
    state: WebAiMiniRouteCircuit.recordStrictProSuccess(state),
    value: undefined
  }));
}

function markMiniRouteEvidence(error, ...values) {
  const evidence = values.map((value) => String(value ?? "").trim()).filter(Boolean).join(" | ").slice(0, 240);
  if (/\bmini\b/i.test(evidence)) {
    error.miniRouteObserved = true;
    error.miniRouteEvidence = evidence;
  }
  return error;
}

function disconnectNativeBridge() {
  if (bridgePollTimer) clearInterval(bridgePollTimer);
  bridgePollTimer = undefined;
  if (nativeBridgePort) nativeBridgePort.disconnect();
  nativeBridgePort = undefined;
  for (const { reject, timeout } of pendingNativeRequests.values()) {
    clearTimeout(timeout);
    reject(new Error("Native bridge disconnected."));
  }
  pendingNativeRequests.clear();
}

function ensureNativeBridgePort() {
  if (nativeBridgePort) return nativeBridgePort;
  const port = chrome.runtime.connectNative(NATIVE_HOST_NAME);
  nativeBridgePort = port;
  port.onMessage.addListener((message) => {
    const pending = pendingNativeRequests.get(message?.requestId);
    if (!pending) return;
    clearTimeout(pending.timeout);
    pendingNativeRequests.delete(message.requestId);
    if (message?.ok) pending.resolve(message);
    else pending.reject(new Error(message?.error?.message ?? "Native host request failed."));
  });
  port.onDisconnect.addListener(() => {
    const detail = chrome.runtime.lastError?.message;
    if (nativeBridgePort === port) nativeBridgePort = undefined;
    for (const { reject, timeout } of pendingNativeRequests.values()) {
      clearTimeout(timeout);
      reject(new Error(detail || "Native bridge disconnected."));
    }
    pendingNativeRequests.clear();
    if (automaticBridgeEnabled) {
      bridgeLastError = detail || "Native bridge disconnected; reconnecting on the next poll.";
    }
  });
  return port;
}

async function getBridgeWorkerIdentity() {
  const stored = await chrome.storage.local.get([
    "bridgeWorkerId",
    "bridgeProfileDirectory"
  ]);
  let workerId = typeof stored.bridgeWorkerId === "string" ? stored.bridgeWorkerId.trim() : "";
  if (!/^[A-Za-z0-9-]{1,128}$/.test(workerId)) {
    workerId = crypto.randomUUID();
    await chrome.storage.local.set({ bridgeWorkerId: workerId });
  }
  return {
    workerId,
    profileDirectory: typeof stored.bridgeProfileDirectory === "string"
      ? stored.bridgeProfileDirectory.trim()
      : "",
    extensionVersion: chrome.runtime.getManifest().version,
    surfaceVersion: CHATGPT_SURFACE_VERSION
  };
}

async function enrollBridgeWorker(profileDirectory) {
  const normalized = String(profileDirectory ?? "").trim();
  if (!/^[A-Za-z0-9 _.-]{1,128}$/.test(normalized)) {
    throw new Error("Profile directory must contain only letters, numbers, spaces, dot, underscore, or dash.");
  }
  await chrome.storage.local.set({ bridgeProfileDirectory: normalized });
  const worker = await getBridgeWorkerIdentity();
  const response = await nativeBridgeRequest("enroll-extension-worker", {}, worker);
  return { ...response?.result, worker };
}

async function nativeBridgeRequest(type, payload = {}, explicitWorker = undefined) {
  const worker = explicitWorker ?? await getBridgeWorkerIdentity();
  const port = ensureNativeBridgePort();
  const requestId = crypto.randomUUID();
  return new Promise((resolve, reject) => {
    const timeoutMilliseconds = type === "download-task-report"
      ? 180_000
      : type === "heartbeat-extension-worker"
        ? NATIVE_BRIDGE_HEARTBEAT_TIMEOUT_MS
        : 15_000;
    const timeout = setTimeout(() => {
      pendingNativeRequests.delete(requestId);
      reject(new Error(`Native host ${type} request timed out.`));
    }, timeoutMilliseconds);
    pendingNativeRequests.set(requestId, { resolve, reject, timeout });
    try {
      port.postMessage({ type, protocolVersion: 1, requestId, worker, ...payload });
    } catch (error) {
      clearTimeout(timeout);
      pendingNativeRequests.delete(requestId);
      reject(error);
    }
  });
}

// A heartbeat is observability only: task claims and state transitions are the
// authoritative recovery boundary.  Coalesce it so a wedged native port cannot
// accumulate liveness RPCs while a long-running ChatGPT turn is being watched.
function refreshBridgeLiveness(taskId, phase) {
  if (bridgeHeartbeatInFlight) return;
  bridgeHeartbeatInFlight = true;
  void nativeBridgeRequest("heartbeat-extension-worker")
    .catch((error) => {
      bridgeLastError = `Task ${taskId}: ${phase} liveness heartbeat failed: ${String(error)}`;
    })
    .finally(() => {
      bridgeHeartbeatInFlight = false;
    });
}

async function captureTaskSnapshot(target, task, phase, pageState = undefined) {
  const observedUserAnswer = String(pageState?.userAnswer ?? "");
  const page = await evaluate(target, `(() => ({
    url: location.href,
    title: document.title,
    readyState: document.readyState,
    modelControls: [...new Set([
      ...document.querySelectorAll('button.__composer-pill[aria-haspopup="menu"]'),
      ...document.querySelectorAll('[data-testid="model-switcher-dropdown-button"]'),
      ...document.querySelectorAll('button[aria-label*="Model"][aria-haspopup], button[aria-label*="model"][aria-haspopup]')
    ])].filter((entry) => {
      const style = getComputedStyle(entry);
      const box = entry.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    }).map((entry) => ({
      text: (entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
      ariaLabel: (entry.getAttribute('aria-label') ?? '').slice(0, 240),
      testId: entry.getAttribute('data-testid')
    }))
  }))()`);
  const capture = await chrome.debugger.sendCommand(target, "Page.captureScreenshot", {
    format: "jpeg",
    quality: 45,
    fromSurface: true,
    captureBeyondViewport: false
  });
  if (typeof capture?.data !== "string" || capture.data.length === 0) {
    throw new Error("Chrome did not return screenshot data.");
  }
  if (capture.data.length > 700 * 1024) {
    throw new Error("Task screenshot exceeded the native-message safety limit.");
  }
  return nativeBridgeRequest("save-task-snapshot", {
    taskId: task.taskId,
    nonce: task.nonce,
    snapshotPhase: phase,
    screenshotBase64: capture.data,
    pageUrl: page?.url,
    pageTitle: page?.title,
    pageState: {
      readyState: page?.readyState,
      modelControls: page?.modelControls,
      userCount: pageState?.userCount,
      assistantCount: pageState?.assistantCount,
      // Keep both ends of long research prompts. The task-unique transport binding is at the
      // tail, so a prefix-only diagnostic cannot independently prove which long turn was sent.
      // Head + tail remain bounded for native messaging while userAnswerLength tells the runner
      // whether it must use the strict range verifier instead of the legacy whole-text matcher.
      userAnswer: observedUserAnswer.slice(0, 8_000),
      userAnswerTail: observedUserAnswer.slice(-8_000),
      userAnswerLength: observedUserAnswer.length,
      generating: Boolean(pageState?.generating),
      alert: String(pageState?.alert ?? "").slice(0, 1_000),
      errorKind: String(pageState?.errorKind ?? "").slice(0, 128),
      errorMessage: String(pageState?.errorMessage ?? "").slice(0, 8_000),
      generationSignals: pageState?.generationSignals,
      answerComplete: Boolean(pageState?.answerComplete),
      completionSignals: pageState?.completionSignals,
      assistantDebug: pageState?.assistantDebug,
      turnDebug: pageState?.turnDebug
    },
    capturedAt: new Date().toISOString()
  });
}

function chatGptAccountRateLimitMessage(value) {
  const message = String(value ?? "").trim();
  if (!/too many requests|temporarily limited|wait a few minutes|请求过多|请求太快|稍后再试/i.test(message)) {
    return null;
  }
  return message.replace(/\s+/g, " ").slice(0, 1_000);
}

async function loadingTabAccountRateLimit(tabId) {
  const target = { tabId };
  let attached = false;
  try {
    await chrome.debugger.attach(target, "1.3");
    attached = true;
    const interruptionProbe = await chrome.debugger.sendCommand(target, "Runtime.evaluate", {
      expression: WebAiChatGptUiInterruptions.PROBE_EXPRESSION,
      returnByValue: true
    });
    const interruption = interruptionProbe?.result?.value;
    if (interruption?.kind === "too-many-requests" && interruption?.dismissible === true && interruption?.point) {
      await dispatchTrustedClick(target, interruption.point);
      return null;
    }
    const result = await chrome.debugger.sendCommand(target, "Runtime.evaluate", {
      expression: `(() => document.body?.innerText ?? "")()`,
      returnByValue: true
    });
    return chatGptAccountRateLimitMessage(result?.result?.value);
  } catch {
    return null;
  } finally {
    if (attached) await chrome.debugger.detach(target).catch(() => undefined);
  }
}

async function waitForTabReady(tabId, timeoutMilliseconds = 30_000) {
  const deadline = Date.now() + timeoutMilliseconds;
  while (Date.now() < deadline) {
    const tab = await chrome.tabs.get(tabId);
    if (tab.status === "complete" && CHATGPT_URL_PATTERN.test(tab.url ?? "")) return tab;
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
  const rateLimitMessage = await loadingTabAccountRateLimit(tabId);
  if (rateLimitMessage) throw chatGptResponseAlertError(rateLimitMessage, false);
  throw new BridgeExecutionError("composer-timeout", "ChatGPT did not finish loading.");
}

function withOperationTimeout(operation, timeoutMilliseconds, label) {
  return new Promise((resolve, reject) => {
    const timeout = setTimeout(() => {
      // A generic debugger command timeout does not by itself mean the user prompt crossed the
      // durable Send boundary. executeAutomaticTask upgrades the error to submitted=true after
      // commit; before commit, bounded browser recovery may safely start a fresh attempt.
      reject(new BridgeExecutionError(
        "debugger-command-timeout",
        `${label} did not return within ${timeoutMilliseconds}ms.`,
        false
      ));
    }, timeoutMilliseconds);
    Promise.resolve(operation).then(
      (value) => {
        clearTimeout(timeout);
        resolve(value);
      },
      (error) => {
        clearTimeout(timeout);
        reject(error);
      }
    );
  });
}

function withPreSubmitDeadline(operation, deadlineMilliseconds, kind, label) {
  const timeoutMilliseconds = Math.floor(deadlineMilliseconds - Date.now());
  if (timeoutMilliseconds <= 0) {
    return Promise.reject(new BridgeExecutionError(
      kind,
      `${label} did not start before the task submission deadline.`,
      false
    ));
  }
  return new Promise((resolve, reject) => {
    const timeout = setTimeout(() => {
      reject(new BridgeExecutionError(
        kind,
        `${label} did not finish within the remaining ${timeoutMilliseconds}ms submission budget.`,
        false
      ));
    }, timeoutMilliseconds);
    Promise.resolve(operation).then(
      (value) => {
        clearTimeout(timeout);
        resolve(value);
      },
      (error) => {
        clearTimeout(timeout);
        reject(error);
      }
    );
  });
}

// MV3 recovery must never leave a claimed, already-submitted conversation
// permanently busy because Chrome's debugger attach promise stopped settling.
// The caller can then report a bounded failure; the durable ledger makes the
// next recovery read-only rather than sending the prompt again.
function attachDebugger(target, label = "Chrome debugger attach") {
  return withOperationTimeout(chrome.debugger.attach(target, "1.3"), 15_000, label);
}

function debuggerExpressionLabel(expression) {
  const source = String(expression);
  if (typeof READ_ONLY_PAGE_PROBE !== "undefined" && source === READ_ONLY_PAGE_PROBE) return "page-ready probe";
  if (typeof ANSWER_STATE_PROBE !== "undefined" && source === ANSWER_STATE_PROBE) return "answer-state probe";
  if (source.includes("__webaiClipboardRestore")) return "connector clipboard operation";
  if (source.includes("data-inline-selection-pill")) return "connector pill verification";
  if (source.includes("composer-plus-btn")) return "connector menu operation";
  if (source.includes("model-switcher-dropdown-button") || source.includes("button.__composer-pill")) return "model picker operation";
  if (source.includes("send-button") || source.includes("Send prompt")) return "composer submit operation";
  if (source.includes("prompt-textarea") || source.includes("contenteditable")) return "composer operation";
  if (source.includes("screen-threadFlyOut")) return "Pro activity verification";
  return "Chrome Runtime.evaluate";
}

async function evaluate(target, expression, timeoutMilliseconds = 15_000, operationLabel) {
  const label = operationLabel ?? debuggerExpressionLabel(expression);
  const run = (operationTimeoutMilliseconds = timeoutMilliseconds) => withOperationTimeout(
    chrome.debugger.sendCommand(target, "Runtime.evaluate", {
      expression,
      returnByValue: true,
      awaitPromise: true
    }),
    operationTimeoutMilliseconds,
    label
  );
  let response;
  try {
    response = await run();
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    const readOnlyProbe = (
      (typeof READ_ONLY_PAGE_PROBE !== "undefined" && expression === READ_ONLY_PAGE_PROBE)
      || (typeof ANSWER_STATE_PROBE !== "undefined" && expression === ANSWER_STATE_PROBE)
    );
    const readOnlyProbeTimeout = error?.kind === "debugger-command-timeout" && readOnlyProbe;
    const debuggerDetached = /(?:Debugger is not attached to the tab|Detached while handling command)/i.test(message);
    // Chrome 150 can reject an in-flight Runtime.evaluate with either wording when a long-lived
    // debugger session is reclaimed. Both mean the same thing here: the already-submitted task
    // must reattach to its existing ChatGPT tab and continue read-only monitoring, never resubmit.
    // A read-only probe can also leave the debugger command pending until our bounded operation
    // timeout. Detach first to cancel that stale CDP command, then reattach and retry the safe probe
    // once with more time. Never apply this retry to composer/click expressions, which could have
    // completed their side effect before the timeout.
    if ((!debuggerDetached && !readOnlyProbeTimeout) || !Number.isInteger(target?.tabId)) throw error;
    const tab = await chrome.tabs.get(target.tabId).catch(() => undefined);
    if (!tab || !CHATGPT_URL_PATTERN.test(tab.url ?? "")) throw error;
    if (readOnlyProbeTimeout) {
      await withOperationTimeout(
        chrome.debugger.detach(target),
        5_000,
        "detach timed-out read-only probe"
      ).catch(() => undefined);
    }
    await attachDebugger(target, "reattach debugger to ChatGPT tab");
    bridgeLastActivity = `Reattached debugger to ChatGPT tab ${target.tabId}`;
    const retryTimeout = readOnlyProbeTimeout
      ? Math.max(timeoutMilliseconds, 30_000)
      : timeoutMilliseconds;
    response = await run(retryTimeout);
  }
  if (response?.exceptionDetails) {
    const description = response.exceptionDetails.exception?.description
      ?? response.exceptionDetails.text
      ?? "unknown page exception";
    throw new BridgeExecutionError(
      "extension-evaluate-failed",
      `A page operation failed inside ChatGPT: ${String(description).slice(0, 1200)}`
    );
  }
  return response?.result?.value;
}

async function dispatchTrustedClick(target, point) {
  if (!point || !Number.isFinite(point.x) || !Number.isFinite(point.y)) {
    throw new BridgeExecutionError("model-unavailable", "The model picker did not expose a clickable point.");
  }
  // Some current ChatGPT controls (notably the composer plus button) arm their trigger on hover
  // before pointer-down. CDP press/release without a preceding move can therefore be ignored even
  // though the same coordinates and element are valid.
  await chrome.debugger.sendCommand(target, "Input.dispatchMouseEvent", {
    type: "mouseMoved",
    x: point.x,
    y: point.y,
    button: "none"
  });
  await chrome.debugger.sendCommand(target, "Input.dispatchMouseEvent", {
    type: "mousePressed",
    x: point.x,
    y: point.y,
    button: "left",
    clickCount: 1
  });
  await chrome.debugger.sendCommand(target, "Input.dispatchMouseEvent", {
    type: "mouseReleased",
    x: point.x,
    y: point.y,
    button: "left",
    clickCount: 1
  });
}

async function dismissChatGptTooManyRequestsInterruption(target, state, taskId, stage = "browser recovery") {
  const interruption = state?.uiInterruption?.kind === "too-many-requests"
    ? state.uiInterruption
    : await evaluate(
        target,
        WebAiChatGptUiInterruptions.PROBE_EXPRESSION,
        10_000,
        `Too many requests interruption probe during ${stage}`
      );
  if (interruption?.kind !== "too-many-requests" || interruption?.dismissible !== true || !interruption?.point) return false;
  await dispatchTrustedClick(target, interruption.point);
  bridgeLastActivity = taskId
    ? `Task ${taskId}: dismissed ChatGPT Too many requests UI during ${stage}; continuing`
    : `Dismissed ChatGPT Too many requests UI during ${stage}; continuing`;
  await new Promise((resolve) => setTimeout(resolve, 250));
  return true;
}

async function answerStateWithUiInterruptionRecovery(target, taskId, stage) {
  let state = await evaluate(target, ANSWER_STATE_PROBE);
  for (let dismissal = 0; dismissal < 3 && state?.uiInterruption?.kind === "too-many-requests"; dismissal += 1) {
    await dismissChatGptTooManyRequestsInterruption(target, state, taskId, stage);
    state = await evaluate(target, ANSWER_STATE_PROBE);
  }
  return state;
}

const TASK_SURFACE_STATE_PROBE = `(() => {
  const visible = (element) => {
    if (!element) return false;
    const style = getComputedStyle(element);
    const box = element.getBoundingClientRect();
    return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
  };
  const normalize = (value) => String(value ?? '').trim().replace(/\\s+/g, ' ');
  const canonical = (value) => {
    const text = normalize(value).toLowerCase();
    if (/^(?:chat|聊天)$/.test(text)) return 'chat';
    if (/^(?:work|工作)$/.test(text)) return 'work';
    return '';
  };
  const transparent = (value) => value === 'transparent' || /^rgba\\([^)]*,\\s*0(?:\\.0+)?\\)$/.test(value);
  const controls = Array.from(document.querySelectorAll('button, [role="button"], [role="tab"]'))
    .filter(visible)
    .map((entry) => ({ entry, box: entry.getBoundingClientRect(), surface: canonical(entry.textContent) }))
    .filter(({ box, surface }) => surface && box.top < Math.max(180, innerHeight * 0.25))
    .sort((left, right) => left.box.top - right.box.top || left.box.left - right.box.left)
    .filter((candidate, index, all) => all.findIndex((entry) => entry.surface === candidate.surface) === index)
    .map(({ entry, box, surface }) => {
      const style = getComputedStyle(entry);
      const explicit = entry.getAttribute('aria-selected') === 'true'
        || entry.getAttribute('aria-pressed') === 'true'
        || entry.getAttribute('data-state') === 'active'
        || entry.getAttribute('data-state') === 'on'
        || entry.getAttribute('data-selected') === 'true';
      return {
        surface,
        text: normalize(entry.textContent),
        explicit,
        ariaSelected: entry.getAttribute('aria-selected'),
        ariaPressed: entry.getAttribute('aria-pressed'),
        dataState: entry.getAttribute('data-state'),
        dataSelected: entry.getAttribute('data-selected'),
        className: typeof entry.className === 'string' ? entry.className.slice(0, 600) : '',
        backgroundColor: style.backgroundColor,
        color: style.color,
        fontWeight: style.fontWeight,
        point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
      };
    });
  const explicit = controls.find((entry) => entry.explicit);
  let activeSurface = explicit?.surface ?? null;
  let activeEvidence = explicit ? 'explicit-attribute' : 'unresolved';
  if (!activeSurface && controls.length === 2) {
    const filled = controls.filter((entry) => !transparent(entry.backgroundColor));
    const clear = controls.filter((entry) => transparent(entry.backgroundColor));
    if (filled.length === 1 && clear.length === 1) {
      activeSurface = filled[0].surface;
      activeEvidence = 'background-fill';
    }
  }
  // Current Project pages can expose Chat as the sole surface control and omit
  // selected-state attributes entirely. With no Work alternative present, that
  // single control is positive evidence that the page is already on Chat.
  if (!activeSurface && controls.length === 1 && controls[0].surface === 'chat') {
    activeSurface = 'chat';
    activeEvidence = 'single-chat-control';
  }
  return {
    activeSurface,
    activeEvidence,
    controls,
    url: location.href,
    title: document.title
  };
})()`;

const READ_ONLY_RECENT_INDEX_PROBE = `(() => {
  const entries = [];
  const seen = new Set();
  for (const anchor of document.querySelectorAll('a[href^="/c/"], a[href^="https://chatgpt.com/c/"], a[href^="/g/g-p-"], a[href^="https://chatgpt.com/g/g-p-"]')) {
    let parsed;
    try {
      parsed = new URL(anchor.getAttribute('href') ?? '', location.origin);
    } catch {
      continue;
    }
    const normalizedPath = parsed.pathname.endsWith('/') ? parsed.pathname.slice(0, -1) : parsed.pathname;
    const conversationPath = new RegExp('^/c/[A-Za-z0-9-]+$').test(normalizedPath)
      || new RegExp('^/g/g-p-[A-Za-z0-9_-]+/c/[A-Za-z0-9-]+$').test(normalizedPath);
    if (parsed.origin !== 'https://chatgpt.com' || !conversationPath) continue;
    const url = parsed.origin + normalizedPath;
    if (seen.has(url)) continue;
    seen.add(url);
    const title = [
      anchor.getAttribute('aria-label'),
      anchor.getAttribute('title'),
      anchor.innerText,
      anchor.textContent
    ].map((value) => String(value ?? '').trim().replace(/\\s+/g, ' ')).find(Boolean) ?? '';
    entries.push({ url, title: title.slice(0, 512) });
    if (entries.length >= 200) break;
  }
  return {
    schemaVersion: 1,
    url: location.href,
    title: document.title,
    entries
  };
})()`;

async function taskSurfaceState(target) {
  return evaluate(target, TASK_SURFACE_STATE_PROBE);
}

async function clearStaleWebAiConnectorDraft(target, expectedTaskPrompt = "", expectedApp = "") {
  const normalizedExpectedTaskPrompt = String(expectedTaskPrompt ?? "").replace(/\r\n/g, "\n").trim();
  const normalizedExpectedApp = String(expectedApp ?? "").trim();
  const state = await evaluate(target, `(() => {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const composer = [
      document.querySelector('#prompt-textarea'),
      document.querySelector('[data-testid="composer"] [contenteditable="true"]'),
      document.querySelector('textarea[placeholder]')
    ].find(visible);
    if (!composer) return { found: false, stale: false };
    const text = (composer.value ?? composer.innerText ?? composer.textContent ?? '').trim();
    const expectedTaskPrompt = ${JSON.stringify(normalizedExpectedTaskPrompt)};
    const expectedApp = ${JSON.stringify(normalizedExpectedApp)};
    const connectorPillElements = Array.from(composer.querySelectorAll?.('[data-inline-selection-pill]') ?? []);
    const connectorPills = connectorPillElements.length;
    const connectorLabels = connectorPillElements
      .map((pill) => String(pill.innerText ?? pill.textContent ?? '').replace(/\\s+/g, ' ').trim())
      .filter(Boolean);
    const connectorOnlyText = /^(?:(?:@?\\s*(?:Google\\s+Drive|GitHub)|@\\s*Test)\\s*)+$/i.test(text);
    const bareMentionDraft = /^@+$/.test(text.replace(/\\s+/g, ''));
    const normalizedConnectorDraft = Array.from(text.toLowerCase()).filter((ch) => ch.trim()).join('');
    const normalizedExpectedAppDraft = Array.from(expectedApp.toLowerCase()).filter((ch) => ch.trim()).join('');
    const appMentionDraft = Boolean(normalizedExpectedAppDraft)
      && [normalizedExpectedAppDraft, '@' + normalizedExpectedAppDraft, normalizedExpectedAppDraft + '@'].includes(normalizedConnectorDraft);
    let residual = text
      .replace(/[\\u200b\\u2060\\ufeff]/g, ' ')
      .replace(/@?\\s*Google\\s+Drive/gi, ' ')
      .replace(/@?\\s*GitHub/gi, ' ')
      .replace(/@\\s*Test/gi, ' ')
      .replace(/\\s+/g, ' ')
      .trim();
    // App pills contribute their visible label to contenteditable.innerText. Remove exactly one
    // occurrence per concrete pill so the App chrome is not mistaken for
    // user-authored prose. Any additional matching text remains residual and stays protected.
    for (const label of connectorLabels) {
      const index = residual.toLocaleLowerCase().indexOf(label.toLocaleLowerCase());
      if (index >= 0) residual = (residual.slice(0, index) + ' ' + residual.slice(index + label.length)).replace(/\\s+/g, ' ').trim();
    }
    if (/^@+$/.test(residual)) residual = '';
    // ChatGPT now renders this shortcut inside #prompt-textarea. It is fixed UI chrome, not a
    // user draft, but cloning/removing contenteditable=false nodes does not consistently remove it.
    if (/^(?:Create image|Web search)$/i.test(residual)) residual = '';
    const normalizedText = text.replace(/\\r\\n/g, '\\n').trim();
    const markerBoundDraft = normalizedText.includes('[WebAI transport binding: task=task-')
      && normalizedText.includes('; nonce=')
      && normalizedText.includes('Do not discuss this marker.]');
    const currentTaskDraft = expectedTaskPrompt.length >= 32
      && normalizedText.length >= 32
      && (normalizedText === expectedTaskPrompt
        || (expectedTaskPrompt.startsWith(normalizedText)
          && normalizedText.includes('[WebAI transport binding:')));
    const taskOwnedDraft = markerBoundDraft || currentTaskDraft;
    const hasConnectorDraft = connectorPills > 0 || connectorOnlyText || bareMentionDraft || appMentionDraft;
    const stale = appMentionDraft || (hasConnectorDraft && !residual);
    if (stale || taskOwnedDraft) composer.focus();
    return { found: true, stale, taskOwnedDraft, blocked: hasConnectorDraft && Boolean(residual) && !taskOwnedDraft && !appMentionDraft, text: text.slice(0, 300), residual: residual.slice(0, 300), connectorPills, connectorLabels, connectorOnlyText };
  })()`);
  if (state?.blocked) {
    throw new BridgeExecutionError(
      "stale-draft-has-user-text",
      `Refusing to clear a connector draft that also contains user text: ${state.residual}`
    );
  }
  if (!state?.stale && !state?.taskOwnedDraft) return false;
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyDown",
    key: "a",
    code: "KeyA",
    modifiers: 2,
    windowsVirtualKeyCode: 65
  });
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyUp",
    key: "a",
    code: "KeyA",
    modifiers: 2,
    windowsVirtualKeyCode: 65
  });
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyDown",
    key: "Backspace",
    code: "Backspace",
    windowsVirtualKeyCode: 8
  });
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyUp",
    key: "Backspace",
    code: "Backspace",
    windowsVirtualKeyCode: 8
  });
  // Lexical connector pills are atomic contenteditable=false nodes. Ctrl+A can
  // leave the selection beside the atom rather than including it, so collapse
  // the caret after the proven connector-only draft and delete the atom once.
  await evaluate(target, `(() => {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const composer = [
      ...document.querySelectorAll('#prompt-textarea'),
      ...document.querySelectorAll('[data-testid="composer"] [contenteditable="true"]'),
      ...document.querySelectorAll('textarea[placeholder]')
    ].find(visible);
    if (!composer) return false;
    composer.focus();
    const selection = getSelection();
    const range = document.createRange();
    range.selectNodeContents(composer);
    range.collapse(false);
    selection?.removeAllRanges();
    selection?.addRange(range);
    return true;
  })()`);
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyDown",
    key: "Backspace",
    code: "Backspace",
    windowsVirtualKeyCode: 8
  });
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyUp",
    key: "Backspace",
    code: "Backspace",
    windowsVirtualKeyCode: 8
  });
  await new Promise((resolve) => setTimeout(resolve, 250));
  const cleared = await evaluate(target, `(() => {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const composer = [
      ...document.querySelectorAll('#prompt-textarea'),
      ...document.querySelectorAll('[data-testid="composer"] [contenteditable="true"]'),
      ...document.querySelectorAll('textarea[placeholder]')
    ].find(visible);
    if (!composer) return false;
    const connectorPills = composer.querySelectorAll?.('[data-inline-selection-pill]').length ?? 0;
    let residual = String(composer.value ?? composer.innerText ?? composer.textContent ?? '')
      .replace(/[\\u200b\\u2060\\ufeff]/g, ' ')
      .replace(/@?\\s*Google\\s+Drive/gi, ' ')
      .replace(/@?\\s*GitHub/gi, ' ')
      .replace(/@\\s*Test/gi, ' ')
      .replace(/\\s+/g, ' ')
      .trim();
    if (/^@+$/.test(residual)) residual = '';
    if (/^(?:Create image|Web search)$/i.test(residual)) residual = '';
    return connectorPills === 0 && !residual;
  })()`);
  if (!cleared) {
    throw new BridgeExecutionError("stale-draft-clear-failed", `Could not clear a stale WebAI connector draft: ${state.text}`);
  }
  return true;
}

async function taskConnectorPillState(target, connector) {
  return evaluate(target, `(() => {
    const connector = ${JSON.stringify(connector)};
    const canonical = (value) => {
      const text = String(value).toLowerCase().replace(/[^a-z0-9]+/g, '');
      if (text.includes('github')) return 'github';
      if (text.includes('googledrive') || (text.includes('google') && text.includes('drive'))) return 'googledrive';
      return text;
    };
    const wanted = canonical(connector);
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const composer = [
      ...document.querySelectorAll('#prompt-textarea'),
      ...document.querySelectorAll('[data-testid="composer"] [contenteditable="true"]'),
      ...document.querySelectorAll('textarea[placeholder]')
    ].find(visible);
    const composerRoot = composer?.closest('form')
      ?? composer?.closest('[data-testid="composer"]')
      ?? composer?.parentElement?.parentElement
      ?? document.body;
    // The July 2026 composer no longer consistently emits data-inline-selection-pill. Apps may be
    // rendered as a sibling decorator/button outside the contenteditable node, so inspect only the
    // composer container and accept the current pill/mention/app accessibility shapes.
    const candidates = Array.from(composerRoot?.querySelectorAll?.([
      '[data-inline-selection-pill]',
      '[data-testid*="pill" i]',
      '[data-testid*="mention" i]',
      '[data-testid*="connector" i]',
      '[data-testid*="app" i]',
      '[data-lexical-decorator="true"]',
      'button',
      '[role="button"]',
      'a',
      '[contenteditable="false"]'
    ].join(', ')) ?? [])
      .filter((entry) => entry !== composer && !entry.contains(composer));
    const signals = (entry) => [
      entry.textContent,
      entry.getAttribute('aria-label'),
      entry.getAttribute('data-keyword'),
      entry.getAttribute('title')
    ].filter(Boolean);
    const describe = (entry) => signals(entry).join(' ');
    const matching = candidates.filter((entry) => signals(entry).some((value) => canonical(value) === wanted));
    // Nested label spans describe one logical pill. Keep the innermost matching node so two
    // separate pills still count as duplicates while one pill's wrapper chain counts once.
    const logicalPills = matching.filter((entry) => !matching.some(
      (other) => other !== entry && entry.contains(other)
    ));
    const candidateEvidence = candidates.map((entry) => ({
      tag: entry.tagName,
      text: String(entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 100),
      ariaLabel: String(entry.getAttribute('aria-label') ?? '').slice(0, 100),
      testId: String(entry.getAttribute('data-testid') ?? '').slice(0, 100),
      title: String(entry.getAttribute('title') ?? '').slice(0, 100),
      contenteditable: String(entry.getAttribute('contenteditable') ?? '')
    })).filter((entry) => entry.text || entry.ariaLabel || entry.testId || entry.title)
      .sort((left, right) => {
        const rank = (entry) => /github|google|drive|pill|mention|connector|app/i.test(
          [entry.text, entry.ariaLabel, entry.testId, entry.title].join(' ')
        ) ? 0 : 1;
        return rank(left) - rank(right);
      }).slice(0, 24);
    const composerLocalEvidence = composer ? [composer, ...Array.from(composer.querySelectorAll?.('*') ?? [])]
      .filter((entry) => {
        const text = String(entry.textContent ?? entry.innerText ?? '').trim();
        const attrs = [
          entry.getAttribute?.('aria-label'),
          entry.getAttribute?.('data-testid'),
          entry.getAttribute?.('data-keyword'),
          entry.getAttribute?.('title')
        ].filter(Boolean).join(' ');
        return canonical(text).includes(wanted) || canonical(attrs).includes(wanted);
      })
      .slice(0, 24)
      .map((entry) => ({
        tag: entry.tagName,
        text: String(entry.textContent ?? entry.innerText ?? '').trim().replace(/\\s+/g, ' ').slice(0, 240),
        ariaLabel: String(entry.getAttribute?.('aria-label') ?? '').slice(0, 160),
        testId: String(entry.getAttribute?.('data-testid') ?? '').slice(0, 160),
        role: String(entry.getAttribute?.('role') ?? '').slice(0, 80),
        contenteditable: String(entry.getAttribute?.('contenteditable') ?? '').slice(0, 40),
        lexicalDecorator: String(entry.getAttribute?.('data-lexical-decorator') ?? '').slice(0, 40),
        inlineSelectionPill: String(entry.getAttribute?.('data-inline-selection-pill') ?? '').slice(0, 80),
        className: typeof entry.className === 'string' ? entry.className.slice(0, 320) : '',
        outerHtml: String(entry.outerHTML ?? '').replace(/\\s+/g, ' ').slice(0, 1200)
      })) : [];
    const globalEvidence = Array.from(document.querySelectorAll(
      'button, [role="button"], [role="dialog"], [role="menuitem"], [role="option"], a, h1, h2, h3, p, [aria-label]'
    )).filter(visible).map((entry) => ({
      tag: entry.tagName,
      text: String(entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 180),
      ariaLabel: String(entry.getAttribute('aria-label') ?? '').slice(0, 140),
      role: String(entry.getAttribute('role') ?? ''),
      testId: String(entry.getAttribute('data-testid') ?? '').slice(0, 120),
      ariaChecked: String(entry.getAttribute('aria-checked') ?? ''),
      ariaSelected: String(entry.getAttribute('aria-selected') ?? ''),
      dataState: String(entry.getAttribute('data-state') ?? '')
    })).filter((entry) => /github|google\s*drive|connect|authorize|authorise|sign\s*in|log\s*in|allow|permission|app/i.test(
      [entry.text, entry.ariaLabel, entry.testId].join(' ')
    )).slice(0, 24);
    return {
      found: logicalPills.map((entry) => canonical(describe(entry))),
      matchCount: logicalPills.length,
      evidence: logicalPills.map((entry) => ({
        tag: entry.tagName,
        text: String(entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
        ariaLabel: String(entry.getAttribute('aria-label') ?? '').slice(0, 160),
        testId: String(entry.getAttribute('data-testid') ?? '').slice(0, 160)
      })),
      composerRoot: {
        tag: composerRoot?.tagName,
        testId: String(composerRoot?.getAttribute?.('data-testid') ?? '').slice(0, 120),
        className: String(composerRoot?.className ?? '').slice(0, 160),
        text: String(composerRoot?.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 240)
      },
      candidateEvidence,
      composerText: String(composer?.textContent ?? composer?.innerText ?? '').trim().replace(/\\s+/g, ' ').slice(0, 600),
      composerLocalEvidence,
      globalEvidence
    };
  })()`);
}

async function selectTaskSurface(target, surface) {
  const before = await taskSurfaceState(target);
  const selected = before?.controls?.find((entry) => entry.surface === surface);
  if (!selected?.point) {
    if (surface === "chat" && Array.isArray(before?.controls) && before.controls.length === 0) {
      return { ...before, activeSurface: "chat", activeEvidence: "single-surface-default" };
    }
    throw new BridgeExecutionError(
      "surface-unavailable",
      `ChatGPT did not expose the ${surface} surface: ${JSON.stringify(before).slice(0, 2400)}`
    );
  }
  if (before.activeSurface !== surface) {
    await dispatchTrustedClick(target, selected.point);
    await new Promise((resolve) => setTimeout(resolve, 700));
  }
  let after = await taskSurfaceState(target);
  if (after?.activeSurface !== surface) {
    await evaluate(target, `(() => {
      const wanted = ${JSON.stringify(surface)};
      const normalize = (value) => String(value ?? '').trim().replace(/\\s+/g, ' ').toLowerCase();
      const labels = wanted === 'work' ? ['work', '工作'] : ['chat', '聊天'];
      const control = Array.from(document.querySelectorAll('button, [role="button"], [role="tab"]'))
        .find((entry) => labels.includes(normalize(entry.textContent)));
      if (!control) return false;
      control.click();
      return true;
    })()`);
    await new Promise((resolve) => setTimeout(resolve, 700));
    after = await taskSurfaceState(target);
  }
  if (after?.activeSurface !== surface) {
    throw new BridgeExecutionError(
      "surface-activation-failed",
      `ChatGPT did not confirm the ${surface} surface: ${JSON.stringify({ before, after }).slice(0, 4000)}`
    );
  }
  return after;
}

async function selectTaskSurfaceWhenReady(target, surface, timeoutMilliseconds = 6_000) {
  const deadline = Date.now() + timeoutMilliseconds;
  let lastError;
  while (Date.now() < deadline) {
    try {
      return await selectTaskSurface(target, surface);
    } catch (error) {
      if (error?.kind !== "surface-unavailable") throw error;
      lastError = error;
      await new Promise((resolve) => setTimeout(resolve, 400));
    }
  }
  throw lastError ?? new BridgeExecutionError("surface-unavailable", `ChatGPT did not expose the ${surface} surface.`);
}

function canonicalConversationUrl(value) {
  try {
    const url = new URL(value);
    // ChatGPT briefly exposes /c/WEB:<uuid> after submit.  That address is a provisional client
    // identity, not a reload-safe conversation URL; binding it causes the monitor to navigate away
    // from the real /c/<uuid> as soon as server persistence finishes.
    const conversationPath = /^\/c\/[A-Za-z0-9-]+\/?$/.test(url.pathname)
      || /^\/g\/g-p-[A-Za-z0-9_-]+\/c\/[A-Za-z0-9-]+\/?$/.test(url.pathname);
    if (url.protocol !== "https:" || url.hostname !== "chatgpt.com" || !conversationPath) return undefined;
    return `${url.origin}${url.pathname.replace(/\/$/, "")}`;
  } catch {
    return undefined;
  }
}

function canonicalProjectUrl(value) {
  try {
    const url = new URL(value);
    if (
      url.protocol !== "https:"
      || url.hostname !== "chatgpt.com"
      || url.port
      || url.username
      || url.password
      || !/^\/g\/g-p-[A-Za-z0-9_-]+\/project\/?$/.test(url.pathname)
    ) {
      return undefined;
    }
    return `${url.origin}${url.pathname.replace(/\/$/, "")}`;
  } catch {
    return undefined;
  }
}

function automaticTaskStartUrl(task) {
  const configuredProject = String(task?.projectUrl ?? "").trim();
  if (configuredProject && !canonicalProjectUrl(configuredProject)) {
    throw new BridgeExecutionError("project-route-invalid", "The assigned ChatGPT project URL is invalid.");
  }
  // Opening a project URL directly is not equivalent to selecting that project in ChatGPT's SPA.
  // The address bar can briefly show /g/g-p-.../project while the composer remains an ordinary
  // root chat, and the first send then creates /c/WEB:... outside the project. Always start at the
  // account root and enter assigned projects through their real sidebar link below.
  const url = new URL("https://chatgpt.com/");
  url.hash = `ckpt=${encodeURIComponent(task.tabNonce)}`;
  return url.toString();
}

async function enterAssignedProjectContext(task, target) {
  const configuredProject = String(task?.projectUrl ?? "").trim();
  const projectName = String(task?.projectName ?? "").trim();
  if (!configuredProject && !projectName) return undefined;
  let expected = configuredProject ? canonicalProjectUrl(configuredProject) : undefined;
  if (configuredProject && !expected) {
    throw new BridgeExecutionError("project-route-invalid", "The assigned ChatGPT project URL is invalid.");
  }
  let expectedPath = expected ? new URL(expected).pathname.replace(/\/$/, "") : "";
  const deadline = Date.now() + 45_000;
  let lastState;
  let clickedProject = false;
  let projectRowClickedAt = 0;
  let projectDomFallbackUsed = false;
  let projectListDomFallbackUsed = false;
  let projectDirectFallbackUsed = false;
  let clickedProjectEntry = false;
  let projectHomeClickedAt = 0;
  let projectHomeDomFallbackUsed = false;
  let openedSidebar = false;
  let sidebarClickedAt = 0;
  let sidebarDomFallbackUsed = false;
  let expandedProjects = false;
  let projectsToggleClickedAt = 0;
  let projectsToggleDomFallbackUsed = false;
  let projectIndexFallbackUsed = false;
  while (Date.now() < deadline) {
    if (await dismissChatGptTooManyRequestsInterruption(target, undefined, task.taskId, "project routing")) {
      continue;
    }
    lastState = await evaluate(target, `(() => {
      const expectedPath = ${JSON.stringify(expectedPath)};
      const projectName = ${JSON.stringify(projectName)};
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const normalizePath = (value) => {
        try {
          const parsed = new URL(value, location.href);
          return parsed.origin === location.origin ? parsed.pathname.replace(/\\/$/, '') : '';
        } catch {
          return '';
        }
      };
      const currentPath = location.pathname.replace(/\\/$/, '');
      const rateLimitDialog = Array.from(document.querySelectorAll('[role="dialog"], [aria-modal="true"]'))
        .filter(visible)
        .find((entry) => /too many requests|temporarily limited|wait a few minutes|请求过多|请求太快|稍后再试/i.test(entry.innerText ?? entry.textContent ?? ''));
      const rateLimitMessage = String(rateLimitDialog?.innerText ?? rateLimitDialog?.textContent ?? '').trim().slice(0, 1_000);
      const links = Array.from(document.querySelectorAll('a[href]'));
      const matches = expectedPath
        ? links.filter((entry) => normalizePath(entry.href) === expectedPath)
        : [];
      const link = matches.find(visible) ?? matches[0];
      const box = link?.getBoundingClientRect?.();
      const normalizedName = projectName.toLowerCase();
      const projectLinks = links
        .map((entry) => ({
          href: String(entry.href ?? '').slice(0, 512),
          path: normalizePath(entry.href),
          text: String(entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
          visible: visible(entry)
        }))
        .filter((entry) => entry.path.startsWith('/g/g-p-') || (normalizedName && entry.text.toLowerCase().includes(normalizedName)))
        .slice(0, 30);
      const controls = Array.from(document.querySelectorAll('a[href],button,[role="button"]')).filter(visible);
      const normalizeName = (value) => String(value ?? '').trim().replace(/\\s+/g, ' ').toLowerCase();
      const editDistance = (left, right) => {
        const previous = Array.from({ length: right.length + 1 }, (_, index) => index);
        for (let i = 1; i <= left.length; i += 1) {
          const current = [i];
          for (let j = 1; j <= right.length; j += 1) {
            current[j] = Math.min(
              current[j - 1] + 1,
              previous[j] + 1,
              previous[j - 1] + (left[i - 1] === right[j - 1] ? 0 : 1)
            );
          }
          previous.splice(0, previous.length, ...current);
        }
        return previous[right.length];
      };
      const projectControl = normalizedName
        ? controls.find((entry) => {
            const text = normalizeName(entry.textContent);
            return text.length <= Math.max(64, normalizedName.length + 8)
              && text[0] === normalizedName[0]
              && editDistance(text, normalizedName) <= 2;
          })
        : null;
      // The current /projects surface renders project names as table-row text
      // without an anchor, button, role, or href. Restrict this fallback to the
      // dedicated project index and click the exact visible name; the loop still
      // requires the configured canonical /g/g-p-.../project path afterward.
      const projectListNames = currentPath === '/projects' && normalizedName
        ? Array.from(document.querySelectorAll('main *'))
            .filter(visible)
            .filter((entry) => normalizeName(entry.textContent) === normalizedName)
            .map((entry) => {
              const box = entry.getBoundingClientRect();
              return { entry, box, area: box.width * box.height };
            })
            .sort((left, right) => left.area - right.area)
        : [];
      const projectListName = projectListNames[0];
      const projectToggle = controls.find((entry) => /^(?:projects|项目)$/.test(normalizeName(entry.textContent)));
      const sidebarOpen = controls.find((entry) => /^(?:open sidebar|打开侧边栏)$/i.test(String(entry.getAttribute?.('aria-label') ?? '').trim()));
      const controlledId = String(projectControl?.getAttribute?.('aria-controls') ?? '');
      const controlledRoot = controlledId ? document.getElementById(controlledId) : null;
      const controlledItems = controlledRoot
        ? Array.from(controlledRoot.querySelectorAll('a[href],button,[role="button"]'))
            .filter(visible)
            .map((entry) => {
              const box = entry.getBoundingClientRect();
              return {
                tag: String(entry.tagName ?? ''),
                text: String(entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
                aria: String(entry.getAttribute?.('aria-label') ?? '').slice(0, 240),
                path: normalizePath(entry.href ?? ''),
                point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
              };
            })
            .slice(0, 30)
        : [];
      const projectEntry = (expectedPath ? controlledItems.find((entry) => entry.path === expectedPath) : undefined)
        ?? controlledItems.find((entry) => /^(?:new chat|新建聊天|新对话)$/i.test(entry.text) || /new chat|新建聊天|新对话/i.test(entry.aria));
      const projectControlBox = projectControl?.getBoundingClientRect?.();
      const toggleBox = projectToggle?.getBoundingClientRect?.();
      const sidebarOpenBox = sidebarOpen?.getBoundingClientRect?.();
      const projectHomes = controls
        .filter((entry) => /^open project home$/i.test(String(entry.getAttribute?.('aria-label') ?? '').trim()))
        .map((entry) => {
          const box = entry.getBoundingClientRect();
          return {
            box,
            distance: projectControlBox
              ? Math.abs((box.top + box.height / 2) - (projectControlBox.top + projectControlBox.height / 2))
              : Infinity
          };
        })
        .sort((left, right) => left.distance - right.distance);
      const projectHome = projectHomes[0];
      const visibleControls = controls
        .map((entry) => {
          const box = entry.getBoundingClientRect();
          return {
            tag: String(entry.tagName ?? ''),
            text: String(entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 120),
            aria: String(entry.getAttribute?.('aria-label') ?? '').slice(0, 160),
            testId: String(entry.getAttribute?.('data-testid') ?? '').slice(0, 120),
            sidebarItem: String(entry.getAttribute?.('data-sidebar-item') ?? ''),
            point: { x: Math.round(box.left + box.width / 2), y: Math.round(box.top + box.height / 2) }
          };
        })
        .filter((entry) => entry.text || entry.aria || entry.testId || entry.sidebarItem)
        .slice(0, 50);
      return {
        url: location.href,
        currentPath,
        rateLimitMessage,
        atExpected: expectedPath
          ? currentPath === expectedPath
          : /^\\/g\\/g-p-[A-Za-z0-9_-]+\\/project$/.test(currentPath),
        controlledItems,
        linkCount: matches.length,
        projectLinks,
        visibleControls,
        projectControlTag: String(projectControl?.tagName ?? ''),
        projectControlAria: String(projectControl?.getAttribute?.('aria-label') ?? '').slice(0, 240),
        projectControlExpanded: projectControl?.getAttribute?.('aria-expanded') === 'true',
        projectControlTestId: String(projectControl?.getAttribute?.('data-testid') ?? '').slice(0, 240),
        projectControlText: String(projectControl?.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
        projectControlPoint: projectControl && projectControlBox
          ? { x: projectControlBox.left + projectControlBox.width / 2, y: projectControlBox.top + projectControlBox.height / 2 }
          : null,
        projectListRowText: String(projectListName?.entry?.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
        projectListRowPoint: projectListName
          ? { x: projectListName.box.left + projectListName.box.width / 2, y: projectListName.box.top + projectListName.box.height / 2 }
          : null,
        projectHomePoint: projectHome && projectHome.distance <= 8
          ? { x: projectHome.box.left + projectHome.box.width / 2, y: projectHome.box.top + projectHome.box.height / 2 }
          : null,
        projectEntryPoint: projectEntry?.point ?? null,
        linkText: String(link?.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
        linkPoint: link && visible(link) && box
          ? { x: box.left + box.width / 2, y: box.top + box.height / 2 }
          : null,
        togglePoint: projectToggle && toggleBox
          ? { x: toggleBox.left + toggleBox.width / 2, y: toggleBox.top + toggleBox.height / 2 }
          : null,
        sidebarOpenPoint: sidebarOpen && sidebarOpenBox
          ? { x: sidebarOpenBox.left + sidebarOpenBox.width / 2, y: sidebarOpenBox.top + sidebarOpenBox.height / 2 }
          : null,
        projectControlHtml: String(projectControl?.outerHTML ?? '').slice(0, 400)
      };
    })()`);
    if (lastState?.rateLimitMessage) {
      throw new BridgeExecutionError(
        "account-rate-limited",
        String(lastState.rateLimitMessage),
        true
      );
    }
    if (clickedProject && lastState?.atExpected) {
      const observedProject = canonicalProjectUrl(lastState.url);
      if (!expected && !observedProject) {
        throw new BridgeExecutionError("project-context-mismatch", "The selected project did not expose a canonical ChatGPT project URL.");
      }
      if (!expected) {
        expected = observedProject;
        expectedPath = new URL(expected).pathname.replace(/\/$/, "");
        task.projectUrl = expected;
      }
      bridgeLastActivity = `Task ${task.taskId}: entered assigned project ${projectName || expectedPath}`;
      return { expected, ...lastState };
    }
    if (!openedSidebar && lastState?.sidebarOpenPoint) {
      await dispatchTrustedClick(target, lastState.sidebarOpenPoint);
      openedSidebar = true;
      sidebarClickedAt = Date.now();
      await new Promise((resolve) => setTimeout(resolve, 750));
      continue;
    }
    if (
      openedSidebar
      && lastState?.sidebarOpenPoint
      && !sidebarDomFallbackUsed
      && Date.now() - sidebarClickedAt >= 1_500
    ) {
      const clicked = await evaluate(target, `(() => {
        const control = Array.from(document.querySelectorAll('a[href],button,[role="button"]'))
          .find((entry) => /^(?:open sidebar|打开侧边栏)$/i.test(String(entry.getAttribute?.('aria-label') ?? '').trim()));
        if (!control) return false;
        control.click();
        return true;
      })()`);
      sidebarDomFallbackUsed = Boolean(clicked);
      await new Promise((resolve) => setTimeout(resolve, 750));
      continue;
    }
    if (clickedProject && lastState?.projectControlExpanded && !clickedProjectEntry && lastState?.projectEntryPoint) {
      await dispatchTrustedClick(target, lastState.projectEntryPoint);
      clickedProjectEntry = true;
      await new Promise((resolve) => setTimeout(resolve, 750));
      continue;
    }
    // Some current ChatGPT sidebar variants expand a project into its existing
    // conversation rows but expose neither a project-home control nor a
    // "New chat" entry.  There is no sidebar link to click in that shape, so
    // fall back once to the assigned project URL and keep the normal
    // `atExpected` check as the fail-closed context proof.  Never treat an
    // existing conversation row as a project entry.
    if (
      clickedProject
      && lastState?.projectControlExpanded
      && !clickedProjectEntry
      && !lastState?.projectEntryPoint
      && Array.isArray(lastState?.controlledItems)
      && lastState.controlledItems.length > 0
      && expected
      && !projectDirectFallbackUsed
      && Date.now() - projectRowClickedAt >= 1_500
    ) {
      await chrome.tabs.update(target.tabId, { url: expected, active: true });
      projectDirectFallbackUsed = true;
      await new Promise((resolve) => setTimeout(resolve, 1_250));
      continue;
    }
    if (
      clickedProject
      && !lastState?.projectControlExpanded
      && !projectDomFallbackUsed
      && Date.now() - projectRowClickedAt >= 1_500
      && lastState?.projectControlText
    ) {
      const clicked = await evaluate(target, `(() => {
        const expectedText = ${JSON.stringify(String(lastState.projectControlText))};
        const visible = (element) => {
          if (!element) return false;
          const style = getComputedStyle(element);
          const box = element.getBoundingClientRect();
          return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
        };
        const control = Array.from(document.querySelectorAll('a[href],button,[role="button"]'))
          .filter(visible)
          .find((entry) => String(entry.textContent ?? '').trim().replace(/\\s+/g, ' ') === expectedText);
        if (!control) return false;
        control.click();
        return true;
      })()`);
      projectDomFallbackUsed = Boolean(clicked);
      await new Promise((resolve) => setTimeout(resolve, 750));
      continue;
    }
    if (!clickedProject && lastState?.linkPoint) {
      await dispatchTrustedClick(target, lastState.linkPoint);
      clickedProject = true;
      await new Promise((resolve) => setTimeout(resolve, 750));
      continue;
    }
    if (!clickedProject && lastState?.projectControlPoint) {
      await dispatchTrustedClick(target, lastState.projectControlPoint);
      clickedProject = true;
      projectRowClickedAt = Date.now();
      await new Promise((resolve) => setTimeout(resolve, 750));
      continue;
    }
    if (!clickedProject && lastState?.projectListRowPoint) {
      await dispatchTrustedClick(target, lastState.projectListRowPoint);
      clickedProject = true;
      projectRowClickedAt = Date.now();
      await new Promise((resolve) => setTimeout(resolve, 750));
      continue;
    }
    if (
      clickedProject
      && lastState?.projectListRowPoint
      && !lastState?.atExpected
      && !projectListDomFallbackUsed
      && Date.now() - projectRowClickedAt >= 1_500
    ) {
      const clicked = await evaluate(target, `(() => {
        const expectedName = ${JSON.stringify(projectName.toLowerCase())};
        const normalizeName = (value) => String(value ?? '').trim().replace(/\\s+/g, ' ').toLowerCase();
        const visible = (element) => {
          if (!element) return false;
          const style = getComputedStyle(element);
          const box = element.getBoundingClientRect();
          return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
        };
        const candidates = Array.from(document.querySelectorAll('main *'))
          .filter(visible)
          .filter((entry) => normalizeName(entry.textContent) === expectedName)
          .map((entry) => {
            const box = entry.getBoundingClientRect();
            return { entry, area: box.width * box.height };
          })
          .sort((left, right) => left.area - right.area);
        if (!candidates[0]) return false;
        candidates[0].entry.click();
        return true;
      })()`);
      projectListDomFallbackUsed = Boolean(clicked);
      await new Promise((resolve) => setTimeout(resolve, 750));
      continue;
    }
    // The current sidebar renders the project row as a DIV and keeps its
    // adjacent "Open project home" button visually hidden until the row has
    // first been activated.  Clicking the hidden adjacent control first can
    // consume the only entry attempt without navigating.  Activate the row,
    // then use the explicit home action on the next pass if it is still needed.
    if (clickedProject && !clickedProjectEntry && lastState?.projectHomePoint) {
      await dispatchTrustedClick(target, lastState.projectHomePoint);
      clickedProjectEntry = true;
      projectHomeClickedAt = Date.now();
      await new Promise((resolve) => setTimeout(resolve, 750));
      continue;
    }
    // Hover-only project-home buttons can be present in the DOM while their
    // visual hit target is still owned by the surrounding project row. If the
    // trusted click did not navigate, click the exact same aria-labelled
    // element once through the DOM. The loop still requires the canonical
    // project path before it returns, so this cannot bypass context proof.
    if (
      clickedProjectEntry
      && projectHomeClickedAt > 0
      && lastState?.projectHomePoint
      && !projectHomeDomFallbackUsed
      && Date.now() - projectHomeClickedAt >= 1_500
    ) {
      const clicked = await evaluate(target, `(() => {
        const expectedPoint = ${JSON.stringify(lastState.projectHomePoint)};
        const candidates = Array.from(document.querySelectorAll('[aria-label]'))
          .filter((entry) => /^open project home$/i.test(String(entry.getAttribute?.('aria-label') ?? '').trim()))
          .map((entry) => {
            const box = entry.getBoundingClientRect();
            const x = box.left + box.width / 2;
            const y = box.top + box.height / 2;
            return { entry, distance: Math.hypot(x - expectedPoint.x, y - expectedPoint.y) };
          })
          .sort((left, right) => left.distance - right.distance);
        if (!candidates[0] || candidates[0].distance > 2) return false;
        candidates[0].entry.click();
        return true;
      })()`);
      projectHomeDomFallbackUsed = Boolean(clicked);
      await new Promise((resolve) => setTimeout(resolve, 750));
      continue;
    }
    if (!expandedProjects && lastState?.togglePoint) {
      await dispatchTrustedClick(target, lastState.togglePoint);
      expandedProjects = true;
      projectsToggleClickedAt = Date.now();
      await new Promise((resolve) => setTimeout(resolve, 500));
      continue;
    }
    if (
      expandedProjects
      && !clickedProject
      && !lastState?.projectControlPoint
      && lastState?.togglePoint
      && !projectsToggleDomFallbackUsed
      && Date.now() - projectsToggleClickedAt >= 1_500
    ) {
      const clicked = await evaluate(target, `(() => {
        const visible = (element) => {
          if (!element) return false;
          const style = getComputedStyle(element);
          const box = element.getBoundingClientRect();
          return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
        };
        const control = Array.from(document.querySelectorAll('a[href],button,[role="button"]'))
          .filter(visible)
          .find((entry) => /^(?:projects|项目)$/i.test(String(entry.textContent ?? '').trim().replace(/\\s+/g, ' ')));
        if (!control) return false;
        control.click();
        return true;
      })()`);
      projectsToggleDomFallbackUsed = Boolean(clicked);
      await new Promise((resolve) => setTimeout(resolve, 750));
      continue;
    }
    // Some sidebar layouts keep the Projects section virtualized even after
    // both the trusted and exact DOM clicks. The dedicated project index is a
    // stable first-party surface and the next loop still requires an exact
    // visible project-name match followed by the configured canonical project
    // URL, so entering it cannot weaken project binding.
    if (
      expandedProjects
      && !clickedProject
      && !lastState?.projectControlPoint
      && lastState?.currentPath !== '/projects'
      && !projectIndexFallbackUsed
      && Date.now() - projectsToggleClickedAt >= 3_000
    ) {
      await chrome.tabs.update(target.tabId, { url: 'https://chatgpt.com/projects', active: true });
      projectIndexFallbackUsed = true;
      await new Promise((resolve) => setTimeout(resolve, 1_250));
      continue;
    }
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  await captureTaskSnapshot(target, task, "project-route-failed", lastState).catch((error) => {
    bridgeLastError = `Task ${task.taskId}: could not persist project-route diagnostics: ${String(error)}`;
  });
  throw new BridgeExecutionError(
    "project-entry-failed",
    `ChatGPT did not enter the assigned project through its sidebar link: ${JSON.stringify(lastState).slice(0, 12_000)}.`
  );
}

async function assertAssignedProjectContext(task, target, stage) {
  const configuredProject = String(task?.projectUrl ?? "").trim();
  if (!configuredProject) return;
  const expected = canonicalProjectUrl(configuredProject);
  if (!expected) {
    throw new BridgeExecutionError("project-route-invalid", "The assigned ChatGPT project URL is invalid.");
  }
  // A transient SPA pathname is not enough proof that the project composer is
  // usable. ChatGPT can briefly expose the project URL while the document is
  // still reloading and then fall back to the root chat. Require several
  // consecutive project+composer samples before any model, upload, or submit
  // operation is allowed to continue.
  const deadline = Date.now() + 12_000;
  let stableSamples = 0;
  let lastState;
  while (Date.now() < deadline) {
    await dismissChatGptTooManyRequestsInterruption(target, undefined, task.taskId, `project verification before ${stage}`);
    lastState = await evaluate(target, `(() => {
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== "none" && style.visibility !== "hidden" && box.width > 0 && box.height > 0;
      };
      const composer = [
        document.querySelector('#prompt-textarea'),
        document.querySelector('[data-testid="composer"] [contenteditable="true"]'),
        document.querySelector('textarea[placeholder]')
      ].find(visible);
      return {
        url: location.href,
        readyState: document.readyState,
        composerReady: Boolean(composer)
      };
    })()`, 15_000, `project context verification before ${stage}`);
    const actual = canonicalProjectUrl(lastState?.url);
    if (actual === expected && lastState?.readyState === "complete" && lastState?.composerReady === true) {
      stableSamples += 1;
      if (stableSamples >= 3) return;
    } else {
      stableSamples = 0;
    }
    await new Promise((resolve) => setTimeout(resolve, 400));
  }
  throw new BridgeExecutionError(
    "project-context-mismatch",
    `ChatGPT did not hold a stable assigned project before ${stage}; expected ${expected}, observed ${JSON.stringify(lastState).slice(0, 2_000)}.`
  );
}

function projectConversationPathMatches(projectId, observedPath) {
  const projectSegment = String(observedPath ?? "")
    .match(/^\/g\/([^/]+)\/c\/[A-Za-z0-9-]+$/)?.[1] ?? "";
  if (!projectId || !projectSegment) return false;
  if (projectSegment === projectId) return true;
  if (!projectSegment.startsWith(`${projectId}-`)) return false;
  const slug = projectSegment.slice(projectId.length + 1);
  return slug.length > 0 && /^[A-Za-z0-9_-]+$/.test(slug);
}

function assertAssignedProjectConversation(task, conversationUrl) {
  const configuredProject = String(task?.projectUrl ?? "").trim();
  if (!configuredProject) return;
  const expected = canonicalProjectUrl(configuredProject);
  if (!expected) {
    throw new BridgeExecutionError("project-route-invalid", "The assigned ChatGPT project URL is invalid.", true);
  }
  const projectId = new URL(expected).pathname.match(/^\/g\/(g-p-[A-Za-z0-9_-]+)\/project$/)?.[1] ?? "";
  const observedConversation = canonicalConversationUrl(conversationUrl);
  const observedPath = observedConversation ? new URL(observedConversation).pathname : "";
  // Current ChatGPT project conversations append the human-readable project
  // slug to the configured stable project id (for example,
  // g-p-<id>-research). Bind the complete configured id first, then permit
  // only one safe slug suffix so a prefix-colliding project cannot pass.
  if (!projectConversationPathMatches(projectId, observedPath)) {
    throw new BridgeExecutionError(
      "project-conversation-mismatch",
      `The submitted turn persisted outside its assigned project; expected /g/${projectId || "g-p-..."}/c/..., observed ${conversationUrl || "an unavailable conversation URL"}.`,
      true
    );
  }
}

function projectRootSegment(value) {
  try {
    const url = new URL(value);
    if (url.protocol !== "https:" || url.hostname !== "chatgpt.com") return "";
    return url.pathname.match(/^\/g\/([^/]+)\/project\/?$/)?.[1] ?? "";
  } catch {
    return "";
  }
}

function compatibleProjectRoots(left, right) {
  const a = projectRootSegment(left);
  const b = projectRootSegment(right);
  if (!a || !b) return false;
  if (a === b) return true;
  const compatible = (base, candidate) => candidate.startsWith(`${base}-`)
    && /^[A-Za-z0-9_-]+$/.test(candidate.slice(base.length + 1));
  return compatible(a, b) || compatible(b, a);
}

async function verifiedXHighSeedForTask(task) {
  if (task?.reuseTabNonce || task?.modelProfile !== "chatgpt-thinking-max") return undefined;
  const stored = await chrome.storage.local.get(XHIGH_SEED_BINDING_KEY);
  const binding = stored?.[XHIGH_SEED_BINDING_KEY];
  const conversationUrl = canonicalConversationUrl(binding?.conversationUrl ?? "");
  const projectUrl = canonicalProjectUrl(binding?.projectUrl ?? "");
  if (!conversationUrl || !projectUrl || !xhighModelEvidence(binding?.modelText)) return undefined;
  if (task?.projectUrl && !compatibleProjectRoots(task.projectUrl, projectUrl)) return undefined;
  if (task?.projectName && binding?.projectName
      && String(task.projectName).trim().toLocaleLowerCase() !== String(binding.projectName).trim().toLocaleLowerCase()) {
    return undefined;
  }
  return { conversationUrl, projectUrl, modelText: String(binding.modelText), projectName: String(binding.projectName ?? "") };
}

async function enterAssignedProjectFromVerifiedXHighSeed(task, target) {
  const seedUrl = canonicalConversationUrl(task?.xhighSeedConversationUrl ?? "");
  const seedProjectUrl = canonicalProjectUrl(task?.xhighSeedProjectUrl ?? "");
  if (!seedUrl || !seedProjectUrl) return false;
  const tab = await chrome.tabs.get(target.tabId);
  if (canonicalConversationUrl(tab?.url ?? "") !== seedUrl) {
    throw new BridgeExecutionError("xhigh-seed-route-mismatch", `XHigh seed tab opened on ${tab?.url ?? "unknown"}, expected ${seedUrl}.`);
  }
  const seedModel = await waitForSelectedTaskModel(target, "chatgpt-thinking-max", 10);
  if (!seedModel || !xhighModelEvidence(seedModel)) {
    throw new BridgeExecutionError("xhigh-seed-not-verified", `Stored XHigh seed is no longer explicit XHigh: ${seedModel || "unavailable"}.`);
  }
  const expectedProjectSegment = projectRootSegment(seedProjectUrl);
  const projectLink = await evaluate(target, `(() => {
    const expectedSegment = ${JSON.stringify(expectedProjectSegment)};
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const projectSegment = (value) => {
      try {
        const url = new URL(value, location.href);
        return url.pathname.match(/^\\/g\\/([^/]+)\\/project\\/?$/)?.[1] || '';
      } catch { return ''; }
    };
    const compatible = (base, candidate) => base === candidate
      || (candidate.startsWith(base + '-') && /^[A-Za-z0-9_-]+$/.test(candidate.slice(base.length + 1)))
      || (base.startsWith(candidate + '-') && /^[A-Za-z0-9_-]+$/.test(base.slice(candidate.length + 1)));
    const links = Array.from(document.querySelectorAll('a[href]')).filter(visible);
    const entry = links.find((item) => compatible(expectedSegment, projectSegment(item.href)));
    if (!entry) return null;
    const box = entry.getBoundingClientRect();
    return { href: entry.href, point: { x: box.left + box.width / 2, y: box.top + box.height / 2 } };
  })()`);
  if (!projectLink?.point) {
    throw new BridgeExecutionError("xhigh-project-link-missing", "Verified XHigh seed exposed no matching project-home link.");
  }
  await dispatchTrustedClick(target, projectLink.point);
  const deadline = Date.now() + 25_000;
  let rootState;
  while (Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 400));
    rootState = await evaluate(target, `(() => {
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const composer = [
        document.querySelector('#prompt-textarea'),
        document.querySelector('[data-testid="composer"] [contenteditable="true"]')
      ].find(visible);
      return {
        url: location.href,
        readyState: document.readyState,
        composerReady: Boolean(composer),
        userCount: Array.from(document.querySelectorAll('[data-message-author-role="user"]')).filter(visible).length,
        assistantCount: Array.from(document.querySelectorAll('[data-message-author-role="assistant"]')).filter(visible).length
      };
    })()`);
    if (rootState?.readyState === "complete" && rootState?.composerReady
        && compatibleProjectRoots(rootState?.url ?? "", seedProjectUrl)) break;
  }
  if (!rootState?.composerReady || !compatibleProjectRoots(rootState?.url ?? "", seedProjectUrl)
      || canonicalConversationUrl(rootState?.url ?? "")) {
    throw new BridgeExecutionError("xhigh-project-root-unavailable", `XHigh seed did not reach a non-conversation project root: ${JSON.stringify(rootState).slice(0, 1600)}`);
  }
  // The project landing page can visibly preview its most recent conversation while the address
  // remains the non-conversation /project route. Do not mistake that SPA preview for the durable
  // destination. The post-send turn-id gate below proves that the actual submitted task created a
  // fresh conversation rather than appending to this preview.
  task.xhighSeedPreviewUserCount = Number(rootState.userCount ?? 0);
  task.xhighSeedPreviewAssistantCount = Number(rootState.assistantCount ?? 0);
  const rootModel = await waitForSelectedTaskModel(target, "chatgpt-thinking-max", 10);
  if (!rootModel || !xhighModelEvidence(rootModel)) {
    throw new BridgeExecutionError("xhigh-root-not-persisted", `Explicit XHigh did not persist onto the empty project root: ${rootModel || "unavailable"}.`);
  }
  bridgeLastActivity = `Task ${task.taskId}: inherited explicit ${rootModel} onto empty project root`;
  return true;
}

async function resolveAutomaticTaskTab(task) {
  if (!task.tabNonce) throw new BridgeExecutionError("bad-task", "Extension task has no tab nonce.");
  if (!task.reuseTabNonce) {
    // Creating a separate focused Chrome window for every root task is unstable on some Windows
    // profiles: the newly created window can be reclaimed before its first tab reaches complete.
    // Use a normal active tab in the enrolled profile instead. Composer/model interaction is
    // capacity-limited by the bridge pool, and completed roots retain this exact tab for follow-up.
    let lastOpenError;
    const xhighSeed = await verifiedXHighSeedForTask(task);
    if (xhighSeed) {
      task.xhighSeedConversationUrl = xhighSeed.conversationUrl;
      task.xhighSeedProjectUrl = xhighSeed.projectUrl;
      task.xhighSeedModelText = xhighSeed.modelText;
    }
    const startUrl = xhighSeed?.conversationUrl ?? automaticTaskStartUrl(task);
    for (let attempt = 1; attempt <= 3; attempt += 1) {
      const tab = await chrome.tabs.create({
        url: startUrl,
        active: true
      });
      if (!tab?.id) throw new BridgeExecutionError("open-tab-failed", "Chrome did not return a tab id.");
      try {
        let ready = await waitForTabReady(tab.id);
        // `active: true` selects the tab inside its window but does not focus a
        // background Chrome window. ChatGPT drops trusted model-picker input
        // in that state. Focus the existing enrolled window and re-assert the
        // exact task tab before interacting with the composer.
        if (Number.isInteger(ready.windowId)) {
          await withOperationTimeout(
            chrome.windows.update(ready.windowId, { focused: true }),
            15_000,
            "focus automatic task window"
          );
        }
        await withOperationTimeout(
          chrome.tabs.update(ready.id, { active: true }),
          15_000,
          "activate automatic task tab"
        );
        ready = await waitForTabReady(ready.id);
        return ready;
      } catch (error) {
        lastOpenError = error;
        const message = error instanceof Error ? error.message : String(error);
        const tabVanished = /No tab with (?:given )?id/i.test(message);
        if (!tabVanished || attempt === 3) throw error;
        bridgeLastActivity = `Task ${task.taskId}: Chrome reclaimed new tab; retrying open ${attempt + 1}/3`;
        await new Promise((resolve) => setTimeout(resolve, 750 * attempt));
      }
    }
    throw lastOpenError ?? new BridgeExecutionError("open-tab-failed", "Chrome did not retain a task tab.");
  }
  const stored = await chrome.storage.local.get("bridgeTabBindings");
  const binding = stored.bridgeTabBindings?.[task.reuseTabNonce];
  if (!binding?.tabId) throw new BridgeExecutionError("followup-tab-gone", "The parent extension tab binding is missing.");
  let tab;
  try {
    tab = await chrome.tabs.get(binding.tabId);
  } catch {
    throw new BridgeExecutionError("followup-tab-gone", "The parent Chrome tab is no longer open.");
  }
  let actual = canonicalConversationUrl(tab.url ?? "");
  const expected = canonicalConversationUrl(task.parentConversationUrl ?? "");
  if (!expected) {
    throw new BridgeExecutionError(
      "followup-conversation-mismatch",
      `Parent tab is on ${actual ?? "a non-conversation URL"}, expected an invalid URL.`,
      true
    );
  }
  if (!actual || actual !== expected) {
    // Download UI and other transient ChatGPT surfaces can leave the owned follow-up tab on a
    // non-conversation route after a successful turn. The submission has not started yet and the
    // durable binding supplies the exact canonical parent, so navigating that same owned tab back
    // is safe and cannot duplicate a user turn.
    bridgeLastActivity = `Task ${task.taskId}: restoring bound parent conversation before follow-up submission`;
    if (Number.isInteger(tab.windowId)) {
      await withOperationTimeout(
        chrome.windows.update(tab.windowId, { focused: true }),
        15_000,
        "focus follow-up recovery window"
      );
    }
    await withOperationTimeout(
      chrome.tabs.update(tab.id, { url: expected, active: true }),
      30_000,
      "restore follow-up parent conversation"
    );
    tab = await waitForTabReady(tab.id);
    actual = canonicalConversationUrl(tab.url ?? "");
    if (actual !== expected) {
      throw new BridgeExecutionError(
        "followup-conversation-mismatch",
        `Parent tab recovery reached ${actual ?? "a non-conversation URL"}, expected ${expected}.`,
        true
      );
    }
  }
  // ChatGPT ignores model-picker pointer input in an inactive background tab. A root task gets a
  // focused window above, but a later follow-up may reuse that tab long after another window became
  // active. Bring the exact owned conversation back to the foreground before selecting Chat/Pro or
  // submitting, otherwise DOM probes can observe the old page while trusted clicks are discarded.
  if (Number.isInteger(tab.windowId)) {
    await chrome.windows.update(tab.windowId, { focused: true });
  }
  await chrome.tabs.update(tab.id, { active: true });
  tab = await waitForTabReady(tab.id);
  return tab;
}

async function reopenSubmittedTaskConversation(task, conversationUrl) {
  const canonical = canonicalConversationUrl(conversationUrl);
  if (!canonical) {
    throw new BridgeExecutionError(
      "conversation-identity-unresolved",
      "Cannot recover a submitted task tab without its canonical conversation URL.",
      true
    );
  }
  const tab = await chrome.tabs.create({ url: canonical, active: true });
  if (!tab?.id) {
    throw new BridgeExecutionError("open-tab-failed", "Chrome did not return a recovery tab id.", true);
  }
  const ready = await waitForTabReady(tab.id);
  await attachDebugger({ tabId: ready.id }, "attach reopened submitted conversation");
  await rememberActiveTaskTab(task.taskId, ready.id);
  bridgeLastActivity = `Task ${task.taskId}: reopened submitted conversation after Chrome lost its tab`;
  return ready;
}

async function dispatchDebuggerKey(target, key, code, windowsVirtualKeyCode) {
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyDown",
    key,
    code,
    windowsVirtualKeyCode
  });
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyUp",
    key,
    code,
    windowsVirtualKeyCode
  });
}

async function dispatchDebuggerTextKey(target, character) {
  if (!/^[A-Za-z0-9 _.-]$/.test(character)) {
    throw new BridgeExecutionError("connector-search-invalid", `Unsupported plugin-search character: ${JSON.stringify(character)}`);
  }
  const upper = character.toUpperCase();
  const isLetter = /^[A-Za-z]$/.test(character);
  const isDigit = /^[0-9]$/.test(character);
  const code = isLetter ? `Key${upper}` : isDigit ? `Digit${character}` : character === ' ' ? 'Space' : '';
  const windowsVirtualKeyCode = isLetter || isDigit ? upper.charCodeAt(0) : character === ' ' ? 32 : character.charCodeAt(0);
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyDown",
    key: character,
    code,
    text: character,
    unmodifiedText: character,
    windowsVirtualKeyCode
  });
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyUp",
    key: character,
    code,
    windowsVirtualKeyCode
  });
}

async function workSolPowerState(target) {
  return evaluate(target, `(() => {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const slider = Array.from(document.querySelectorAll('[role="slider"]')).find(visible);
    if (!slider) return null;
    const root = slider.closest('[role="menu"], [data-testid="composer-intelligence-picker-content"]') ?? slider.parentElement;
    const text = (root?.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 1200);
    const progress = text.match(/(\\d+)\\s+of\\s+(\\d+)/i);
    const attrNow = Number(slider.getAttribute('aria-valuenow'));
    const attrMax = Number(slider.getAttribute('aria-valuemax'));
    const now = Number.isFinite(attrNow) && attrNow > 0 ? attrNow : Number(progress?.[1]);
    const max = Number.isFinite(attrMax) && attrMax > 0 ? attrMax : Number(progress?.[2]);
    const box = slider.getBoundingClientRect();
    return {
      now,
      max,
      maxed: Number.isFinite(now) && Number.isFinite(max) && now === max,
      valueText: slider.getAttribute('aria-valuetext') ?? '',
      text,
      point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
    };
  })()`);
}

function xhighModelEvidence(value) {
  const text = String(value ?? "");
  return /(?:extra\s+high|xhigh|x-high|heavy)/i.test(text);
}

function staleStopCompletionEvidence(state, answer, complete) {
  if (!answer || !complete || state?.generating !== true) return false;
  if (Number(state?.generationSignals?.streamingMarkers ?? 0) !== 0) return false;
  const completion = String(state?.completionSignals?.matched?.text ?? "").trim();
  return /^(?:Worked for|Thought for|Thinking for)\b/i.test(completion);
}

async function inspectWorkSolPower(target, setMax = false) {
  // On the current project composer the visible pill can say only "Pro" while
  // the already-open compact menu carries the actual model row ("GPT-5.6 Sol")
  // and the five-step Power slider. Recognize that menu before requiring a
  // literal Sol string on the closed pill.
  const openPower = await workSolPowerState(target);
  if (openPower?.point && /(?:GPT[-\s]?)?[\d.]+\s+Sol\b/i.test(openPower.text)) {
    let power = openPower;
    if (setMax && !power.maxed) {
      await dispatchTrustedClick(target, power.point);
      await dispatchDebuggerKey(target, "End", "End", 35);
      await new Promise((resolve) => setTimeout(resolve, 250));
      power = await workSolPowerState(target);
      for (let step = 0; step < 8 && power && !power.maxed; step += 1) {
        await dispatchDebuggerKey(target, "ArrowRight", "ArrowRight", 39);
        await new Promise((resolve) => setTimeout(resolve, 120));
        power = await workSolPowerState(target);
      }
    }
    if (!power?.maxed || !/(?:GPT[-\s]?)?[\d.]+\s+Sol\b/i.test(power.text)) return undefined;
    const modelName = power.text.match(/(?:GPT[-\s]?)?[\d.]+\s+Sol\b/i)?.[0] ?? "Sol";
    return `${modelName} Power ${power.now}/${power.max}`;
  }
  const control = await evaluate(target, `(() => {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const controls = [...new Set([
      ...document.querySelectorAll('button.__composer-pill[aria-haspopup="menu"]'),
      ...document.querySelectorAll('[data-testid="model-switcher-dropdown-button"]')
    ])].filter(visible);
    const entry = controls.find((candidate) => /Sol/i.test((candidate.textContent ?? '').replace(/\\s+/g, ' ')));
    if (!entry) return null;
    const box = entry.getBoundingClientRect();
    return {
      text: (entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
      point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
    };
  })()`);
  if (!control?.point) return undefined;
  await dispatchTrustedClick(target, control.point);
  await new Promise((resolve) => setTimeout(resolve, 400));
  try {
    let power = await workSolPowerState(target);
    if (!power?.point || !/(?:GPT[-\s]?)?[\d.]+\s+Sol\b/i.test(power.text)) return undefined;
    if (setMax && !power.maxed) {
      await dispatchTrustedClick(target, power.point);
      await dispatchDebuggerKey(target, "End", "End", 35);
      await new Promise((resolve) => setTimeout(resolve, 250));
      power = await workSolPowerState(target);
      for (let step = 0; step < 8 && power && !power.maxed; step += 1) {
        await dispatchDebuggerKey(target, "ArrowRight", "ArrowRight", 39);
        await new Promise((resolve) => setTimeout(resolve, 120));
        power = await workSolPowerState(target);
      }
    }
    if (!power?.maxed || !/(?:GPT[-\s]?)?[\d.]+\s+Sol\b/i.test(power.text)) return undefined;
    const modelName = power.text.match(/(?:GPT[-\s]?)?[\d.]+\s+Sol\b/i)?.[0] ?? 'Sol';
    return `${modelName} Power ${power.now}/${power.max}`;
  } finally {
    await dispatchDebuggerKey(target, "Escape", "Escape", 27).catch(() => undefined);
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
}

async function readSelectedTaskModel(target, profile) {
  const policy = WebAiModelPicker.modelPickerPolicy(profile);
  const selected = await evaluate(target, `(() => {
    const policy = ${JSON.stringify(policy)};
    const normalizeModelText = (value) => String(value ?? '')
      .trim()
      .replace(/\\s+/g, ' ')
      .replace(/\\bSol(?=Extra High\\b)/gi, 'Sol ');
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const controls = [...new Set([
      ...document.querySelectorAll('button.__composer-pill[aria-haspopup="menu"]'),
      ...document.querySelectorAll('[data-testid="model-switcher-dropdown-button"]'),
      ...document.querySelectorAll('button[aria-label*="Model"][aria-haspopup], button[aria-label*="model"][aria-haspopup]')
    ])].filter(visible);
    const texts = controls.map((control) => normalizeModelText(control.textContent));
    const direct = texts.find((text) => policy.currentPatterns.some((source) => new RegExp(source, 'i').test(text)));
    if (direct) return direct;
    // Some account rollouts keep effort (for example Extra High) on the composer pill and
    // expose the selected model only in the advanced picker row: Model GPT-5.6 Pro.
    const advancedValues = Array.from(document.querySelectorAll(
      '[data-testid="composer-model-picker-slider-advanced-view"] [role="menuitem"], [data-testid="composer-model-picker-slider-advanced-view"]'
    )).map((entry) => normalizeModelText(entry.textContent))
      .map((text) => /^Model(.+?)(?:Effort.*)?$/i.exec(text)?.[1]?.trim())
      .filter(Boolean);
    return advancedValues.find((text) => policy.currentPatterns.some((source) => new RegExp(source, 'i').test(text)));
  })()`);
  if (selected) return selected;
  return undefined;
}

async function waitForSelectedTaskModel(target, profile, attempts = 8) {
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    const selected = await readSelectedTaskModel(target, profile);
    if (selected) return selected;
    await new Promise((resolve) => setTimeout(resolve, 350));
  }
  return undefined;
}

async function waitForTaskModelSurface(target, profile, attempts = 30) {
  const policy = WebAiModelPicker.modelPickerPolicy(profile);
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    const selected = await readSelectedTaskModel(target, profile);
    if (selected) return { selected, ready: true };
    const ready = await evaluate(target, `(() => {
      const policy = ${JSON.stringify(policy)};
      const normalizeModelText = (value) => String(value ?? '')
        .trim()
        .replace(/\\s+/g, ' ')
        .replace(/\\bSol(?=Extra High\\b)/gi, 'Sol ');
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      return [...new Set([
        ...document.querySelectorAll('button.__composer-pill[aria-haspopup="menu"]'),
        ...document.querySelectorAll('[data-testid="composer"] button[aria-haspopup="menu"]'),
        ...document.querySelectorAll('[data-testid="model-switcher-dropdown-button"]'),
        ...document.querySelectorAll('button[aria-label*="Model"][aria-haspopup], button[aria-label*="model"][aria-haspopup]')
      ])].filter(visible).some((control) => {
        const testId = control.getAttribute('data-testid') ?? '';
        if (testId === 'model-switcher-dropdown-button') return true;
        const text = normalizeModelText(control.textContent);
        const ariaLabel = (control.getAttribute('aria-label') ?? '').trim();
        return policy.controlPatterns.some((source) => {
          const pattern = new RegExp(source, 'i');
          return pattern.test(text) || pattern.test(ariaLabel);
        });
      });
    })()`);
    if (ready) return { selected: undefined, ready: true };
    await new Promise((resolve) => setTimeout(resolve, 400));
  }
  return { selected: undefined, ready: false };
}

async function selectAdvancedChatProModel(target) {
  const policy = WebAiModelPicker.modelPickerPolicy("chatgpt-pro");
  const control = await evaluate(target, `(() => {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const entry = [...new Set([
      ...document.querySelectorAll('button.__composer-pill[aria-haspopup="menu"]'),
      ...document.querySelectorAll('[data-testid="composer"] button[aria-haspopup="menu"]')
    ])].filter(visible).find((candidate) => /extra high|high|medium|standard|sol/i.test(
      (candidate.textContent ?? '').trim().replace(/\\s+/g, ' ')
    ));
    if (!entry) return null;
    const box = entry.getBoundingClientRect();
    return { point: { x: box.left + box.width / 2, y: box.top + box.height / 2 } };
  })()`);
  if (!control?.point) return undefined;
  await dispatchTrustedClick(target, control.point);
  await new Promise((resolve) => setTimeout(resolve, 400));
  // The July 2026 compact picker exposes reasoning tiers through a five-step
  // slider inside an icon-only menu item whose accessible name is "Power".
  // Projects can retain this compact control alongside the Advanced model/effort
  // controls, where no literal Pro model exists. Drive the slider to its maximum
  // with trusted keyboard input, then verify the selected composer value before
  // allowing submission.
  const compactProGateway = await evaluate(target, `(() => {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const directPro = Array.from(document.querySelectorAll(
      '[role="menuitem"], [role="menuitemradio"], [data-radix-collection-item], button'
    )).filter(visible).find((candidate) => /^(?:Pro|Pro Standard|Pro Extended)$/i.test(
      (candidate.textContent ?? '').trim().replace(/\\s+/g, ' ')
    ));
    const powerMenu = Array.from(document.querySelectorAll('[role="menuitem"]'))
      .filter(visible)
      .find((candidate) => /^Power$/i.test((candidate.getAttribute('aria-label') ?? '').trim()));
    const entry = directPro ?? powerMenu?.querySelector('[role="slider"]');
    if (!entry) return null;
    const box = entry.getBoundingClientRect();
    return {
      kind: directPro ? 'direct' : 'slider',
      point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
    };
  })()`);
  if (compactProGateway?.point) {
    await dispatchTrustedClick(target, compactProGateway.point);
    if (compactProGateway.kind === "slider") {
      // Clicking the center focuses the slider and may move it to the middle
      // tier. More Right presses than the number of tiers deterministically
      // saturate it at the maximum without relying on pixel geometry.
      for (let step = 0; step < 6; step += 1) {
        await dispatchDebuggerKey(target, "ArrowRight", "ArrowRight", 39);
        await new Promise((resolve) => setTimeout(resolve, 120));
      }
    }
    const selectedCompactPro = await waitForSelectedTaskModel(target, "chatgpt-pro", 12);
    if (selectedCompactPro) return selectedCompactPro;
    // The accessible name can survive briefly on a stale trigger during a view
    // transition. Reopen the task-local picker and continue with the strict
    // Advanced fallback instead of treating the click itself as proof.
    await dispatchTrustedClick(target, control.point);
    await new Promise((resolve) => setTimeout(resolve, 400));
  }
  for (let stage = 0; stage < 3; stage += 1) {
    const gateway = await evaluate(target, `(() => {
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const describePoint = (entry, action) => {
        const box = entry.getBoundingClientRect();
        return {
          action,
          text: (entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 200),
          point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
        };
      };
      const entries = Array.from(document.querySelectorAll(
        '[role="menuitem"], [role="menuitemradio"], [data-radix-collection-item], button'
      )).filter(visible);
      const advanced = entries.find((entry) => {
        const text = (entry.textContent ?? '').trim().replace(/\\s+/g, ' ');
        const aria = entry.getAttribute('aria-label') ?? '';
        return /^Advanced$/i.test(text) || /show advanced options/i.test(aria);
      });
      // Both simple and advanced views can remain mounted with non-zero geometry. Always enter
      // the explicit Advanced gateway before trusting its Model row.
      if (${stage} === 0 && advanced) return describePoint(advanced, 'advanced');
      const model = entries.find((entry) => {
        const text = (entry.textContent ?? '').trim().replace(/\\s+/g, ' ');
        return /^Model(?:GPT[-\\s]?[\\d.]+\\s+(?:Sol|Pro|Instant).*)?$/i.test(text)
          && (entry.querySelector('[data-testid="menu-item-submenu-chevron"]') || /GPT/i.test(text));
      });
      if (model) return describePoint(model, 'model');
      return advanced ? describePoint(advanced, 'advanced') : null;
    })()`);
    if (!gateway?.point) {
      await dispatchDebuggerKey(target, "Escape", "Escape", 27).catch(() => undefined);
      return undefined;
    }
    if (gateway.action === "model") {
      // Current advanced pickers use a hover-driven Radix submenu. A move immediately followed by
      // press/release can cancel the submenu timer, so dwell on the Model row before scanning it.
      await chrome.debugger.sendCommand(target, "Input.dispatchMouseEvent", {
        type: "mouseMoved",
        x: gateway.point.x,
        y: gateway.point.y,
        button: "none"
      });
      await new Promise((resolve) => setTimeout(resolve, 850));
      // Projects currently expose the Advanced Model row as a click-driven submenu on some
      // accounts even though the ordinary root composer opens the same row on hover. If hover did
      // not materialize a selectable Pro entry, click the row once before failing closed.
      const hoverOpenedModelSubmenu = await evaluate(target, `(() => {
        const policy = ${JSON.stringify(policy)};
        const visible = (element) => {
          if (!element) return false;
          const style = getComputedStyle(element);
          const box = element.getBoundingClientRect();
          return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
        };
        return Array.from(document.querySelectorAll(
          '[role="menuitem"], [role="menuitemradio"], [role="option"], [data-radix-collection-item], button'
        )).filter(visible).some((entry) => {
          const text = (entry.textContent ?? '').trim().replace(/\\s+/g, ' ');
          return policy.optionPatterns.some((source) => new RegExp(source, 'i').test(text));
        });
      })()`);
      if (!hoverOpenedModelSubmenu) {
        await dispatchTrustedClick(target, gateway.point);
        await new Promise((resolve) => setTimeout(resolve, 500));
      }
      break;
    }
    await dispatchTrustedClick(target, gateway.point);
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  let option = await evaluate(target, `(() => {
    const policy = ${JSON.stringify(policy)};
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const entries = Array.from(document.querySelectorAll(
      '[role="menuitem"], [role="menuitemradio"], [role="option"], [data-radix-collection-item], button'
    )).filter(visible).map((entry) => ({
      entry,
      text: (entry.textContent ?? '').trim().replace(/\\s+/g, ' ')
    }));
    const ranked = entries.map((candidate) => {
      const direct = policy.optionPatterns.findIndex((source) => new RegExp(source, 'i').test(candidate.text));
      const gateway = policy.gatewayPatterns.findIndex((source) => new RegExp(source, 'i').test(candidate.text));
      return { ...candidate, rank: direct >= 0 ? direct : (gateway >= 0 ? policy.optionPatterns.length + gateway : -1) };
    }).filter((candidate) => candidate.rank >= 0).sort((left, right) => left.rank - right.rank);
    const selected = ranked[0];
    if (!selected) return null;
    const box = selected.entry.getBoundingClientRect();
    return {
      text: selected.text,
      point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
    };
  })()`);
  if (!option?.point) {
    const submenuDiagnostics = await evaluate(target, `(() => Array.from(document.querySelectorAll(
      '[role="menuitem"], [role="menuitemradio"], [role="option"], [data-radix-collection-item], button'
    )).map((entry) => ({
      text: (entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 300),
      role: entry.getAttribute('role'),
      ariaLabel: (entry.getAttribute('aria-label') ?? '').slice(0, 300),
      ariaChecked: entry.getAttribute('aria-checked'),
      testId: entry.getAttribute('data-testid'),
      rect: (() => { const box = entry.getBoundingClientRect(); return { x: box.x, y: box.y, width: box.width, height: box.height }; })()
    })).filter((entry) => entry.rect.width > 0 && entry.rect.height > 0
      && (/pro|sol|model|instant|thinking/i.test(entry.text) || /menuitem|option/i.test(entry.role ?? '')))
      .slice(0, 120))()`);
    throw new BridgeExecutionError(
      "model-unavailable",
      `Advanced Model submenu exposed no selectable Pro option: ${JSON.stringify(submenuDiagnostics).slice(0, 12_000)}`
    );
  }
  await dispatchTrustedClick(target, option.point);
  await new Promise((resolve) => setTimeout(resolve, 500));
  if (/^Pro$/i.test(option.text)) {
    const secondStage = await evaluate(target, `(() => {
      const policy = ${JSON.stringify(policy)};
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const entries = Array.from(document.querySelectorAll(
        '[role="menuitem"], [role="menuitemradio"], [role="option"], [data-radix-collection-item], button'
      )).filter(visible).map((entry) => ({
        entry,
        text: (entry.textContent ?? '').trim().replace(/\\s+/g, ' ')
      }));
      const ranked = entries.map((candidate) => ({
        ...candidate,
        rank: policy.optionPatterns.findIndex((source) => new RegExp(source, 'i').test(candidate.text))
      })).filter((candidate) => candidate.rank >= 0).sort((left, right) => left.rank - right.rank);
      const selected = ranked[0];
      if (!selected) return null;
      const box = selected.entry.getBoundingClientRect();
      return { point: { x: box.left + box.width / 2, y: box.top + box.height / 2 } };
    })()`);
    if (secondStage?.point) {
      await dispatchTrustedClick(target, secondStage.point);
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
  }
  return waitForSelectedTaskModel(target, "chatgpt-pro", 12);
}

function storeAutomaticTaskTab(task, tabId, conversationUrl, conversationTitle) {
  const operation = bridgeBindingWriteChain.catch(() => undefined).then(async () => {
    const stored = await chrome.storage.local.get("bridgeTabBindings");
    const bindings = stored.bridgeTabBindings && typeof stored.bridgeTabBindings === "object"
      ? stored.bridgeTabBindings
      : {};
    bindings[task.tabNonce] = {
      tabId,
      conversationUrl,
      conversationTitle,
      updatedAt: new Date().toISOString()
    };
    await chrome.storage.local.set({ bridgeTabBindings: bindings });
  });
  bridgeBindingWriteChain = operation.catch(() => undefined);
  return operation;
}

async function selectExplicitXHighModel(target) {
  const already = await readSelectedTaskModel(target, "chatgpt-thinking-max");
  if (already && xhighModelEvidence(already)) return already;
  const control = await evaluate(target, `(() => {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const controls = [...new Set([
      ...document.querySelectorAll('button.__composer-pill[aria-haspopup="menu"]'),
      ...document.querySelectorAll('[data-testid="composer"] button[aria-haspopup="menu"]'),
      ...document.querySelectorAll('[data-testid="model-switcher-dropdown-button"]')
    ])].filter(visible);
    const entry = controls.find((candidate) => {
      const text = (candidate.textContent ?? '').trim().replace(/\\s+/g, ' ');
      return /^(?:Pro|Extra High|XHigh|X-High|Heavy|(?:GPT[-\\s]?)?[\\d.]+.*)$/i.test(text);
    }) ?? controls[0];
    if (!entry) return null;
    const box = entry.getBoundingClientRect();
    return { text: (entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160), point: { x: box.left + box.width / 2, y: box.top + box.height / 2 } };
  })()`);
  if (!control?.point) throw new BridgeExecutionError("xhigh-model-unavailable", "No composer model control was available for explicit XHigh selection.");
  const diagnostics = [];
  const scanExplicit = async (stage) => {
    const snapshot = await evaluate(target, `(() => {
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const explicit = /^(?:Extra High|XHigh|X-High|Heavy|(?:(?:GPT[-\\s]?)?[\\d.]+\\s*(?:Thinking|Sol))\\s+(?:Extra High|XHigh|X-High|Heavy))$/i;
      const roots = Array.from(document.querySelectorAll('[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-radix-menu-content], [data-headlessui-portal]')).filter(visible);
      const raw = roots.length ? roots.flatMap((root) => [root, ...root.querySelectorAll('*')]) : Array.from(document.querySelectorAll('body *'));
      const entries = raw.filter(visible).map((entry) => {
        const text = (entry.textContent ?? '').trim().replace(/\\s+/g, ' ');
        const box = entry.getBoundingClientRect();
        return {
          entry,
          text,
          role: entry.getAttribute?.('role'),
          aria: entry.getAttribute?.('aria-label'),
          testId: entry.getAttribute?.('data-testid'),
          area: box.width * box.height
        };
      }).filter((entry) => entry.text || entry.aria || entry.role || entry.testId);
      const matches = entries.filter((entry) => explicit.test(entry.text)).sort((a,b) => a.text.length - b.text.length || a.area - b.area);
      const choice = matches[0];
      let point = null;
      if (choice) {
        const clickTarget = choice.entry.closest('button, [role="menuitemradio"], [role="menuitem"], [role="option"], [data-radix-collection-item], [tabindex]') ?? choice.entry;
        const box = clickTarget.getBoundingClientRect();
        point = { x: box.left + box.width / 2, y: box.top + box.height / 2 };
      }
      const menuText = [...new Set(entries.map((entry) => entry.text).filter(Boolean))].slice(0,120);
      return { ok: Boolean(choice && point), text: choice?.text ?? null, point, menuText };
    })()`);
    diagnostics.push({ stage, menuText: snapshot?.menuText ?? [] });
    return snapshot;
  };
  const chooseIfPresent = async (stage) => {
    const found = await scanExplicit(stage);
    if (!found?.ok) return undefined;
    await dispatchTrustedClick(target, found.point);
    await new Promise((resolve) => setTimeout(resolve, 500));
    const verified = await waitForSelectedTaskModel(target, "chatgpt-thinking-max", 10);
    if (!verified || !xhighModelEvidence(verified)) {
      throw new BridgeExecutionError("xhigh-selection-not-persisted", `Explicit XHigh selection did not persist; selected=${verified || "unavailable"}; clicked=${found.text}`);
    }
    return verified;
  };
  const findGateway = async (kind) => evaluate(target, `(() => {
    const kind = ${JSON.stringify(kind)};
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const entries = Array.from(document.querySelectorAll('[role="menuitem"], [role="menuitemradio"], [data-radix-collection-item], button')).filter(visible);
    const wanted = entries.find((entry) => {
      const text = (entry.textContent ?? '').trim().replace(/\\s+/g, ' ');
      const aria = (entry.getAttribute?.('aria-label') ?? '').trim();
      if (kind === 'advanced') return /^Advanced$/i.test(text) || /show advanced options/i.test(aria);
      if (kind === 'model') return /^Model(?:GPT[-\\s]?[\\d.]+.*)?$/i.test(text) && (entry.querySelector?.('[data-testid="menu-item-submenu-chevron"]') || /GPT/i.test(text));
      if (kind === 'effort') return /^Effort(?:Pro|High|Extra High|XHigh|X-High|Heavy|Standard|Medium)?$/i.test(text) && (entry.querySelector?.('[data-testid="menu-item-submenu-chevron"]') || /Effort/i.test(text));
      return false;
    });
    if (!wanted) return null;
    const box = wanted.getBoundingClientRect();
    return { text: (wanted.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0,240), point: { x: box.left + box.width / 2, y: box.top + box.height / 2 } };
  })()`);
  await dispatchTrustedClick(target, control.point);
  await new Promise((resolve) => setTimeout(resolve, 500));
  let verified = await chooseIfPresent('root-menu');
  if (verified) return verified;
  const advanced = await findGateway('advanced');
  if (advanced?.point) {
    await dispatchTrustedClick(target, advanced.point);
    await new Promise((resolve) => setTimeout(resolve, 500));
    verified = await chooseIfPresent('advanced-menu');
    if (verified) return verified;
  }
  for (const kind of ['model', 'effort']) {
    const gateway = await findGateway(kind);
    if (!gateway?.point) {
      diagnostics.push({ stage: `${kind}-gateway-missing`, menuText: [] });
      continue;
    }
    await chrome.debugger.sendCommand(target, "Input.dispatchMouseEvent", {
      type: "mouseMoved", x: gateway.point.x, y: gateway.point.y, button: "none"
    });
    await new Promise((resolve) => setTimeout(resolve, 850));
    verified = await chooseIfPresent(`${kind}-submenu-hover`);
    if (verified) return verified;
    await dispatchTrustedClick(target, gateway.point);
    await new Promise((resolve) => setTimeout(resolve, 500));
    verified = await chooseIfPresent(`${kind}-submenu-click`);
    if (verified) return verified;
    await dispatchDebuggerKey(target, "Escape", "Escape", 27).catch(() => undefined);
    await new Promise((resolve) => setTimeout(resolve, 250));
    await dispatchTrustedClick(target, control.point);
    await new Promise((resolve) => setTimeout(resolve, 400));
    const advancedAgain = await findGateway('advanced');
    if (advancedAgain?.point) {
      await dispatchTrustedClick(target, advancedAgain.point);
      await new Promise((resolve) => setTimeout(resolve, 400));
    }
  }
  await dispatchDebuggerKey(target, "Escape", "Escape", 27).catch(() => undefined);
  throw new BridgeExecutionError(
    "xhigh-model-unavailable",
    `Explicit XHigh option was not present anywhere in the current picker; current=${control.text || "unknown"}; topology=${JSON.stringify(diagnostics).slice(0, 18000)}`
  );
}

async function selectTaskModel(target, profile, { allowWorkSol = true } = {}) {
  const policy = WebAiModelPicker.modelPickerPolicy(profile);
  const wanted = policy.wanted;
  // A newly opened Chat page often reports readyState=complete before the composer and model
  // picker are mounted. Wait for the task-local model surface instead of immediately treating
  // that transient empty DOM as an unavailable model.
  const surface = await waitForTaskModelSurface(target, profile);
  const current = surface.selected;
  if (profile === "chatgpt-thinking-max") {
    if (current && xhighModelEvidence(current)) return current;
    return selectExplicitXHighModel(target);
  }
  if (current) return current;
  if (profile === "chatgpt-thinking-max" && allowWorkSol) {
    const workSol = await inspectWorkSolPower(target, true);
    if (workSol) return workSol;
  }
  if (profile === "chatgpt-pro") {
    const advancedPro = await selectAdvancedChatProModel(target);
    if (advancedPro) return advancedPro;
  }
  const diagnostics = [];
  let enteredChatGateway = false;
  let directSelectionRetries = 0;
  for (let candidateIndex = 0; candidateIndex < 12; candidateIndex += 1) {
    let open = await evaluate(target, `(() => {
      const index = ${candidateIndex};
      const policy = ${JSON.stringify(policy)};
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const all = Array.from(document.querySelectorAll('button, [role="button"]')).filter(visible);
      const rankControls = (entries) => [...new Set(entries)].filter(visible).sort((left, right) => {
        const rank = (entry) => {
          const text = (entry.textContent ?? '').trim().replace(/\\s+/g, ' ');
          const found = policy.controlPatterns.findIndex((source) => new RegExp(source, 'i').test(text));
          return found < 0 ? policy.controlPatterns.length + 1 : found;
        };
        return rank(left) - rank(right);
      });
      const safeModelControl = (entry) => {
        if (entry.matches('[role="radio"]') || entry.closest('[aria-label="Select chat surface"]')) return false;
        if (/temporary chat/i.test(entry.getAttribute('aria-label') ?? '')) return false;
        const testId = entry.getAttribute('data-testid') ?? '';
        const ariaLabel = entry.getAttribute('aria-label') ?? '';
        if (/history-item|sidebar/i.test(testId)) return false;
        if (/accounts-profile|account-menu|profile-menu/i.test(testId)) return false;
        if (/conversation options|chat history|open profile menu|account menu/i.test(ariaLabel)) return false;
        if (entry.closest('nav, aside, [data-testid*="history-item"], [data-testid*="sidebar"], [aria-label="Chat history"]')) return false;
        return true;
      };
      // Composer-local controls are authoritative. The page-level Chat / Work mode switch and
      // sidebar account labels may contain the same words, but they are not model pickers.
      const composerControls = rankControls([
        ...document.querySelectorAll('button.__composer-pill[aria-haspopup="menu"]'),
        ...document.querySelectorAll('[data-testid="composer"] button[aria-haspopup="menu"]')
      ]);
      const primaryControls = rankControls([
        ...document.querySelectorAll('[data-testid="model-switcher-dropdown-button"]'),
        ...document.querySelectorAll('button[aria-label*="Model"][aria-haspopup], button[aria-label*="model"][aria-haspopup]')
      ]).filter(safeModelControl);
      const fallbackControls = rankControls(all.filter((entry) => {
          if (!safeModelControl(entry)) return false;
          const ariaLabel = entry.getAttribute('aria-label') ?? '';
          const popup = entry.getAttribute('aria-haspopup');
          if (popup !== 'menu' && popup !== 'listbox') return false;
          const label = ((entry.textContent ?? '') + ' ' + ariaLabel).trim();
          return /chat|聊天|pro|thinking|model|gpt|instant|medium|high|extra high|xhigh|heavy|extended|standard/i.test(label);
        }));
      // Preserve the authority order above. Sorting every candidate only by distance allowed the
      // Chat/Work surface radio or temporary-chat button to outrank the actual composer picker.
      const unique = [...new Set([...composerControls, ...primaryControls, ...fallbackControls])];
      const button = unique[index];
      const describe = (entry) => ({
        text: (entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
        ariaLabel: (entry.getAttribute('aria-label') ?? '').slice(0, 240),
        ariaHasPopup: entry.getAttribute('aria-haspopup'),
        role: entry.getAttribute('role'),
        testId: entry.getAttribute('data-testid'),
        className: typeof entry.className === 'string' ? entry.className.slice(0, 240) : ''
      });
      if (!button) return { ok: false, exhausted: true, controls: unique.map(describe) };
      const box = button.getBoundingClientRect();
      return {
        ok: true,
        candidate: describe(button),
        point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
      };
    })()`);
    if (!open?.ok) {
      if (open?.exhausted) diagnostics.push(`controls=${JSON.stringify(open.controls ?? [])}`);
      if (!open?.exhausted || candidateIndex !== 0) break;
      // Some current Pro layouts expose no clickable model pill until the documented
      // Ctrl+Shift+M shortcut opens the picker. Try that page-scoped route before declaring the
      // model unavailable; it also avoids mistaking the account's "Pro" subscription label for a
      // model control.
      await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
        type: "rawKeyDown",
        key: "m",
        code: "KeyM",
        modifiers: 10,
        windowsVirtualKeyCode: 77
      });
      await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
        type: "keyUp",
        key: "m",
        code: "KeyM",
        modifiers: 10,
        windowsVirtualKeyCode: 77
      });
      await new Promise((resolve) => setTimeout(resolve, 700));
      open = await evaluate(target, `(() => {
        const visible = (element) => {
          if (!element) return false;
          const style = getComputedStyle(element);
          const box = element.getBoundingClientRect();
          return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
        };
        const root = Array.from(document.querySelectorAll(
          '[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-radix-menu-content], [data-headlessui-portal]'
        )).find(visible);
        if (!root) return { ok: false, shortcutFailed: true };
        const box = root.getBoundingClientRect();
        return {
          ok: true,
          keyboardOpened: true,
          candidate: { text: 'Ctrl+Shift+M model picker', ariaLabel: '', ariaHasPopup: 'menu', role: 'shortcut', testId: null, className: '' },
          point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
        };
      })()`);
      if (!open?.ok) {
        diagnostics.push("Ctrl+Shift+M=>no-model-popup");
        break;
      }
    }
    if (!open.keyboardOpened) {
      await dispatchTrustedClick(target, open.point);
      await new Promise((resolve) => setTimeout(resolve, 300));
    }
    const menuOpened = open.keyboardOpened || await evaluate(target, `(() => {
      const policy = ${JSON.stringify(policy)};
      const anchor = ${JSON.stringify(open.point)};
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const popupRoots = Array.from(document.querySelectorAll(
        '[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-radix-menu-content], [data-headlessui-portal]'
      )).filter(visible);
      // The current picker mounts its popup shell before the asynchronously rendered options.
      // Treat a nearby visible shell as an opened menu; otherwise the fallback DOM click closes
      // the menu before Instant/Pro/Extra High can appear.
      if (popupRoots.some((root) => {
        const box = root.getBoundingClientRect();
        const distance = Math.hypot(box.left + box.width / 2 - anchor.x, box.top + box.height / 2 - anchor.y);
        return distance < 700;
      })) return true;
      return Array.from(document.querySelectorAll('button, [role="menuitemradio"], [role="menuitem"], [role="option"]'))
        .filter(visible)
        .some((entry) => {
          const text = (entry.textContent ?? '').trim().replace(/\s+/g, ' ');
          if (!policy.optionPatterns.some((source) => new RegExp(source, 'i').test(text))) return false;
          const box = entry.getBoundingClientRect();
          const distance = Math.hypot(box.left + box.width / 2 - anchor.x, box.top + box.height / 2 - anchor.y);
          return distance > 20 && distance < 500;
        });
    })()`);
    if (!menuOpened) {
      // CDP's trusted pointer event can be dropped when a freshly opened fallback tab is still
      // becoming foreground-active. A DOM click on the same composer control is a safe second
      // activation: it happens only after proving that no model menu opened, so it cannot toggle
      // an already-open menu closed.
      await evaluate(target, `(() => {
        const anchor = ${JSON.stringify(open.point)};
        const control = document.elementFromPoint(anchor.x, anchor.y)
          ?.closest('button.__composer-pill[aria-haspopup="menu"], button[aria-haspopup="menu"], button[aria-haspopup="listbox"]');
        if (!control) return false;
        control.focus({ preventScroll: true });
        control.click();
        return true;
      })()`);
      await new Promise((resolve) => setTimeout(resolve, 500));
      const afterDomMenuOpened = await evaluate(target, `(() => {
        const visible = (element) => {
          if (!element) return false;
          const style = getComputedStyle(element);
          const box = element.getBoundingClientRect();
          return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
        };
        return Array.from(document.querySelectorAll(
          '[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-radix-menu-content], [data-headlessui-portal]'
        )).some(visible);
      })()`);
      if (!afterDomMenuOpened) {
        // Current Chat can ignore both pointer and HTMLElement.click() on the freshly focused
        // composer model pill. Enter is scoped to that proven focused control and is issued only
        // while no popup exists, so it cannot select or close an already-open model menu.
        await dispatchDebuggerKey(target, "Enter", "Enter", 13);
        await new Promise((resolve) => setTimeout(resolve, 500));
        const afterEnterMenuOpened = await evaluate(target, `(() => {
          const visible = (element) => {
            if (!element) return false;
            const style = getComputedStyle(element);
            const box = element.getBoundingClientRect();
            return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
          };
          return Array.from(document.querySelectorAll(
            '[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-radix-menu-content], [data-headlessui-portal]'
          )).some(visible);
        })()`);
        if (!afterEnterMenuOpened) {
          // Chat exposes this exact shortcut in the model-pill tooltip ("Select model
          // Ctrl+Shift+M"). It is page-scoped and avoids depending on pointer activation of a
          // freshly mounted composer control.
          await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
            type: "rawKeyDown",
            key: "m",
            code: "KeyM",
            modifiers: 10,
            windowsVirtualKeyCode: 77
          });
          await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
            type: "keyUp",
            key: "m",
            code: "KeyM",
            modifiers: 10,
            windowsVirtualKeyCode: 77
          });
          await new Promise((resolve) => setTimeout(resolve, 700));
        }
      }
    } else {
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
    // Work Sol exposes its selected Extra High state through a maxed Power row
    // rather than a clickable option. Re-read after opening its popup so that
    // exact Work route can be verified. A Chat composer labelled only "Pro"
    // is deliberately not accepted here: public XHigh requires a literal
    // Extra High/XHigh selection and must click that option before submission.
    const selectedFromOpenMenu = await readSelectedTaskModel(target, profile);
    if (selectedFromOpenMenu) return selectedFromOpenMenu;
    const selected = await evaluate(target, `(() => {
      const policy = ${JSON.stringify(policy)};
      const anchor = ${JSON.stringify(open.point)};
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const popupRoots = Array.from(document.querySelectorAll(
        '[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-radix-menu-content], [data-headlessui-portal]'
      )).filter(visible);
      const rawEntries = [];
      if (popupRoots.length > 0) {
        for (const root of popupRoots) {
          rawEntries.push(root);
          rawEntries.push(...Array.from(root.querySelectorAll('*')));
        }
      } else {
        rawEntries.push(...Array.from(document.querySelectorAll('body *')));
      }
      const exactEntries = rawEntries.filter((entry) => {
        if (!visible(entry)) return false;
        const text = (entry.textContent ?? '').trim().replace(/\\s+/g, ' ');
        const relevant = [...policy.optionPatterns, ...policy.gatewayPatterns]
          .some((source) => new RegExp(source, 'i').test(text));
        if (!relevant) return false;
        const box = entry.getBoundingClientRect();
        const x = box.left + box.width / 2;
        const y = box.top + box.height / 2;
        const distance = Math.hypot(x - anchor.x, y - anchor.y);
        return distance > 20 && distance < 500;
      });
      // Current compact model menus render the exact label (for example
      // "Extra High") in a child span while the nearest clickable ancestor
      // owns the concatenated text of every tier. Preserve the exact child
      // label for ranking and use only its ancestor as the click target.
      // Re-ranking on the ancestor text drops every tier and can then mistake
      // the unrelated page-level Chat surface control for a model gateway.
      const labeledItems = exactEntries.map((label) => ({
        entry: label.closest('button, [role="menuitemradio"], [role="menuitem"], [role="option"], [data-radix-collection-item], [tabindex]') ?? label,
        text: (label.textContent ?? '').trim().replace(/\\s+/g, ' ')
      })).filter((candidate) => visible(candidate.entry));
      const items = [...new Set(labeledItems.map((candidate) => candidate.entry))];
      const ranked = labeledItems.map((candidate) => {
        const rank = policy.optionPatterns.findIndex((source) => new RegExp(source, 'i').test(candidate.text));
        return { ...candidate, rank };
      }).filter((candidate) => candidate.rank >= 0).sort((left, right) => left.rank - right.rank);
      const direct = ranked[0];
      const directItem = direct?.entry;
      const gatewayCandidate = labeledItems.find((candidate) =>
        policy.gatewayPatterns.some((source) => new RegExp(source, 'i').test(candidate.text))
      );
      const gatewayItem = gatewayCandidate?.entry;
      const item = directItem ?? gatewayItem;
      const menuText = rawEntries.filter(visible).map((entry) => ({
        text: (entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 220),
        ariaLabel: (entry.getAttribute('aria-label') ?? '').slice(0, 220),
        role: entry.getAttribute('role'),
        testId: entry.getAttribute('data-testid')
      })).filter((entry) => entry.text || entry.ariaLabel || entry.role || entry.testId)
        .slice(0, 80);
      if (!item) return { ok: false, menuText };
      const gateway = item === gatewayItem && !directItem;
      const box = item.getBoundingClientRect();
      return {
        ok: true,
        gateway,
        selectedText: direct?.text ?? gatewayCandidate?.text ?? (item.textContent ?? '').trim().replace(/\\s+/g, ' '),
        menuText,
        point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
      };
    })()`);
    if (selected?.ok) {
      await dispatchTrustedClick(target, selected.point);
      const verified = await waitForSelectedTaskModel(target, profile);
      if (verified) return verified;
      if (!selected.gateway) {
        diagnostics.push(`${JSON.stringify(open.candidate)}=>selection-not-persisted:${selected.selectedText}:menu=${JSON.stringify(selected.menuText ?? [])}`);
        if (directSelectionRetries < 2) {
          directSelectionRetries += 1;
          candidateIndex = -1;
          await dispatchDebuggerKey(target, "Escape", "Escape", 27).catch(() => undefined);
          await new Promise((resolve) => setTimeout(resolve, 300));
        }
        continue;
      }
      diagnostics.push(`${JSON.stringify(open.candidate)}=>gateway:${selected.selectedText}:menu=${JSON.stringify(selected.menuText ?? [])}`);
      if (!enteredChatGateway) {
        enteredChatGateway = true;
        candidateIndex = -1;
      }
      continue;
    }
    diagnostics.push(`${JSON.stringify(open.candidate)}=>${JSON.stringify(selected?.menuText ?? '')}`);
    await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
      type: "keyDown",
      key: "Escape",
      code: "Escape",
      windowsVirtualKeyCode: 27
    }).catch(() => undefined);
    await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
      type: "keyUp",
      key: "Escape",
      code: "Escape",
      windowsVirtualKeyCode: 27
    }).catch(() => undefined);
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
  throw new BridgeExecutionError(
    "model-unavailable",
    `No model menu exposed ${wanted}: current=${JSON.stringify(current)} || ${diagnostics.join(' || ')}`
  );
}

function rememberActiveTaskTab(taskId, tabId) {
  const operation = bridgeBindingWriteChain.catch(() => undefined).then(async () => {
    const stored = await chrome.storage.local.get("bridgeActiveTaskTabs");
    const active = stored.bridgeActiveTaskTabs && typeof stored.bridgeActiveTaskTabs === "object"
      ? stored.bridgeActiveTaskTabs
      : {};
    active[taskId] = { tabId, updatedAt: new Date().toISOString() };
    await chrome.storage.local.set({ bridgeActiveTaskTabs: active });
  });
  bridgeBindingWriteChain = operation.catch(() => undefined);
  return operation;
}

function forgetActiveTaskTab(taskId) {
  const operation = bridgeBindingWriteChain.catch(() => undefined).then(async () => {
    const stored = await chrome.storage.local.get("bridgeActiveTaskTabs");
    const active = stored.bridgeActiveTaskTabs && typeof stored.bridgeActiveTaskTabs === "object"
      ? stored.bridgeActiveTaskTabs
      : {};
    delete active[taskId];
    await chrome.storage.local.set({ bridgeActiveTaskTabs: active });
  });
  bridgeBindingWriteChain = operation.catch(() => undefined);
  return operation;
}

function requestedTaskConnectors(task) {
  const requiredApp = String(task?.requiredApp ?? "").trim();
  const first = String(task?.prompt ?? "").split(/\r?\n/, 1)[0]?.trim();
  const promptConnectors = first === "@GitHub @Google Drive"
    ? ["GitHub", "Google Drive"]
    : first === "@GitHub"
      ? ["GitHub"]
      : first === "@Google Drive"
        ? ["Google Drive"]
        : [];
  if (!requiredApp) {
    return task?.modelProfile === "chatgpt-thinking-max" ? promptConnectors : [];
  }
  if (requiredApp.length > 128 || /[\u0000-\u001f\u007f]/u.test(requiredApp)) {
    throw new BridgeExecutionError("bad-task", "The required App name is invalid.");
  }
  if (task?.modelProfile !== "chatgpt-thinking-max") {
    throw new BridgeExecutionError("required-app-model-mismatch", "A required Developer Mode App requires Extra High.");
  }
  if (promptConnectors.length > 0 && (promptConnectors.length !== 1 || promptConnectors[0] !== requiredApp)) {
    throw new BridgeExecutionError(
      "required-app-prompt-mismatch",
      `The typed required App ${requiredApp} conflicts with the prompt connector prefix ${JSON.stringify(promptConnectors)}`
    );
  }
  return [requiredApp];
}

function stripTaskConnectorPrefix(prompt) {
  const lines = prompt.split(/\r?\n/);
  if (!["@GitHub @Google Drive", "@GitHub", "@Google Drive"].includes(lines[0]?.trim())) return prompt;
  lines.shift();
  while (lines[0]?.trim() === "") lines.shift();
  return lines.join("\n");
}

function taskBoundPrompt(task) {
  // Long autonomous-research prompts intentionally share a large method and
  // artifact suffix. ChatGPT's rendered turn ids are only page-local (for
  // example, many independent conversations expose `conversation-turn-1`), so
  // ids plus fuzzy template matching cannot safely identify a recovered tab.
  // Persist a task-unique, harmless transport marker in the actual user turn
  // and require it on every submit/recovery/persistence verification path.
  const prompt = stripTaskConnectorPrefix(task.prompt);
  const taskId = String(task?.taskId ?? "").trim();
  const nonce = String(task?.nonce ?? "").trim();
  if (!taskId || !nonce) throw new BridgeExecutionError("bad-task", "Extension task has no durable binding marker.");
  return `${prompt}\n\n[WebAI transport binding: task=${taskId}; nonce=${nonce}. Do not discuss this marker.]`;
}

async function activateConnectorMention(target, connector, menuText, surfaceState) {
  const composer = await evaluate(target, `(() => {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const entry = [
      document.querySelector('#prompt-textarea'),
      document.querySelector('[data-testid="composer"] [contenteditable="true"]'),
      document.querySelector('textarea[placeholder]')
    ].find(visible);
    if (!entry) return null;
    entry.focus();
    const box = entry.getBoundingClientRect();
    return { x: box.left + box.width / 2, y: box.top + box.height / 2 };
  })()`);
  if (!composer) {
    throw new BridgeExecutionError("connector-unavailable", `The composer was missing while activating @${connector}.`);
  }
  // The current ChatGPT mention picker is opened by the standalone @ input event. Inserting
  // the entire mention in one CDP operation bypasses that trigger and leaves plain text behind.
  // Chrome 150 synthesizes printable text for both rawKeyDown and char in this editor, which
  // turned one intended trigger into `@@@`. A single target-scoped insert emits one input event
  // and keeps the draft deterministic without touching the OS clipboard or global keyboard.
  await chrome.debugger.sendCommand(target, "Input.insertText", { text: "@" });
  // The standalone `@` popup already lists connected apps. Typing the connector
  // name through `Input.insertText` races ChatGPT's inline completion on current
  // Chrome and can duplicate the label as `@GitHubGitHub`. Select the exact app
  // from the `@` popup instead of extending the composer draft.
  await new Promise((resolve) => setTimeout(resolve, 700));
  let suggestion = await evaluate(target, `(() => {
    const connector = ${JSON.stringify(connector)};
    const canonical = (value) => {
      const text = String(value).toLowerCase().replace(/[^a-z0-9]+/g, '');
      if (text.includes('github')) return 'github';
      if (text.includes('googledrive') || (text.includes('google') && text.includes('drive'))) return 'googledrive';
      return text;
    };
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const wanted = canonical(connector);
    const composer = [
      ...document.querySelectorAll('#prompt-textarea'),
      ...document.querySelectorAll('[data-testid="composer"] [contenteditable="true"]'),
      ...document.querySelectorAll('textarea[placeholder]')
    ].find(visible);
    const composerBox = composer?.getBoundingClientRect();
    const composerAnchor = composerBox ? {
      x: composerBox.left + composerBox.width / 2,
      y: composerBox.top + composerBox.height / 2
    } : null;
    // ChatGPT's Plugins suggestion popup no longer assigns option/menuitem roles
    // to every connector row. Search visible page nodes and prefer the smallest
    // exact label so clicking its center bubbles through the owning plugin row.
    const candidates = Array.from(document.querySelectorAll('body *'))
      .filter(visible)
      .filter((entry) => !composer || (entry !== composer && !entry.contains(composer) && !composer.contains(entry)))
      .filter((entry) => [
        entry.textContent,
        entry.getAttribute('aria-label'),
        entry.getAttribute('data-keyword'),
        entry.getAttribute('title')
      ].filter(Boolean).some((value) => canonical(value) === wanted))
      .map((entry) => {
        const box = entry.getBoundingClientRect();
        const text = (entry.textContent ?? '').trim().replace(/\\s+/g, ' ');
        const exact = canonical(text) === wanted;
        const distance = composerAnchor
          ? Math.hypot(box.left + box.width / 2 - composerAnchor.x, box.top + box.height / 2 - composerAnchor.y)
          : Number.POSITIVE_INFINITY;
        return { entry, box, text, exact, area: box.width * box.height, distance };
      })
      .filter((candidate) => candidate.box.width > 0 && candidate.box.height > 0 && candidate.distance < 600)
      .sort((left, right) => Number(right.exact) - Number(left.exact) || left.distance - right.distance || left.area - right.area);
    const choice = candidates[0];
    if (!choice) {
      const visibleText = Array.from(document.querySelectorAll('body *'))
        .filter(visible)
        .filter((entry) => !composer || (entry !== composer && !entry.contains(composer) && !composer.contains(entry)))
        .filter((entry) => canonical((entry.textContent ?? '') + ' ' + (entry.getAttribute('data-keyword') ?? '')))
        .map((entry) => (entry.textContent ?? '').trim().replace(/\\s+/g, ' '))
        .filter(Boolean);
      return { ok: false, suggestions: Array.from(new Set(visibleText)).join(' | ').slice(0, 2400) };
    }
    const clickTarget = choice.entry.closest(
      'button, [role="option"], [role="menuitem"], [role="button"], [data-radix-collection-item], [tabindex]'
    ) ?? choice.entry;
    const clickBox = clickTarget.getBoundingClientRect();
    return {
      ok: true,
      text: (choice.entry.textContent ?? '').trim().replace(/\\s+/g, ' '),
      distance: choice.distance,
      targetTag: clickTarget.tagName,
      targetRole: clickTarget.getAttribute('role'),
      point: { x: clickBox.left + clickBox.width / 2, y: clickBox.top + clickBox.height / 2 }
    };
  })()`);
  if (!suggestion?.ok) {
    // Chrome 150's current composer may not show connected apps for a bare `@`. Complete the
    // connector name only after that first probe fails, then require the same exact visible row.
    // Plain composer text still fails closed because the scan excludes the composer subtree.
    await chrome.debugger.sendCommand(target, "Input.insertText", { text: connector });
    await new Promise((resolve) => setTimeout(resolve, 700));
    suggestion = await evaluate(target, `(() => {
      const connector = ${JSON.stringify(connector)};
      const canonical = (value) => {
        const text = String(value).toLowerCase().replace(/[^a-z0-9]+/g, '');
        if (text.includes('github')) return 'github';
        if (text.includes('googledrive') || (text.includes('google') && text.includes('drive'))) return 'googledrive';
        return text;
      };
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const wanted = canonical(connector);
      const composer = [
        ...document.querySelectorAll('#prompt-textarea'),
        ...document.querySelectorAll('[data-testid="composer"] [contenteditable="true"]'),
        ...document.querySelectorAll('textarea[placeholder]')
      ].find(visible);
      const composerBox = composer?.getBoundingClientRect();
      if (!composerBox) return { ok: false, suggestions: '' };
      const anchor = { x: composerBox.left + composerBox.width / 2, y: composerBox.top + composerBox.height / 2 };
      const choices = Array.from(document.querySelectorAll('body *'))
        .filter(visible)
        .filter((entry) => entry !== composer && !entry.contains(composer) && !composer.contains(entry))
        .filter((entry) => [
          entry.textContent,
          entry.getAttribute('aria-label'),
          entry.getAttribute('data-keyword'),
          entry.getAttribute('title')
        ].filter(Boolean).some((value) => canonical(value) === wanted))
        .map((entry) => {
          const box = entry.getBoundingClientRect();
          const text = (entry.textContent ?? '').trim().replace(/\s+/g, ' ');
          const distance = Math.hypot(box.left + box.width / 2 - anchor.x, box.top + box.height / 2 - anchor.y);
          return { entry, box, text, distance, area: box.width * box.height };
        })
        .filter((choice) => choice.distance < 600)
        .sort((left, right) => left.distance - right.distance || left.area - right.area);
      const choice = choices[0];
      if (!choice) return { ok: false, suggestions: '' };
      const clickTarget = choice.entry.closest(
        'button, [role="option"], [role="menuitem"], [role="button"], [data-radix-collection-item], [tabindex]'
      ) ?? choice.entry;
      const box = clickTarget.getBoundingClientRect();
      return { ok: true, text: choice.text, point: { x: box.left + box.width / 2, y: box.top + box.height / 2 } };
    })()`);
  }
  if (!suggestion?.ok) {
    throw new BridgeExecutionError(
      "connector-unavailable",
      `@${connector} was not suggested on ${surfaceState?.activeSurface ?? "unknown"}: ${suggestion?.suggestions ?? ""}; plus menu: ${menuText ?? ""}`
    );
  }
  await dispatchTrustedClick(target, suggestion.point);
  await new Promise((resolve) => setTimeout(resolve, 600));
  let selectedPill = await taskConnectorPillState(target, connector);
  if (selectedPill?.matchCount === 1) return;

  // Current ChatGPT may accept the trusted pointer event visually but leave the mention as plain
  // `@GitHub` text. Re-trigger the exact suggestion and use Enter only while a visible popup is
  // positively proven. Without that popup proof Enter could submit an incomplete connector-only
  // message, so this fallback must fail closed.
  const unresolved = await evaluate(target, `(() => {
    const connector = ${JSON.stringify(connector)};
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const composer = [
      ...document.querySelectorAll('#prompt-textarea'),
      ...document.querySelectorAll('[data-testid="composer"] [contenteditable="true"]'),
      ...document.querySelectorAll('textarea[placeholder]')
    ].find(visible);
    if (!composer) return { ok: false, text: '' };
    const text = String(composer.value ?? composer.innerText ?? composer.textContent ?? '').trim();
    const ok = text.toLowerCase().replace(/\\s+/g, '') === ('@' + connector).toLowerCase().replace(/\\s+/g, '');
    if (ok) composer.focus();
    return { ok, text: text.slice(0, 160) };
  })()`);
  if (!unresolved?.ok) return;
  await dispatchDebuggerKey(target, "Backspace", "Backspace", 8);
  await chrome.debugger.sendCommand(target, "Input.insertText", { text: connector.slice(-1) });
  await new Promise((resolve) => setTimeout(resolve, 700));
  const keyboardFallback = await evaluate(target, `(() => {
    const connector = ${JSON.stringify(connector)};
    const canonical = (value) => {
      const text = String(value).toLowerCase().replace(/[^a-z0-9]+/g, '');
      if (text.includes('github')) return 'github';
      if (text.includes('googledrive') || (text.includes('google') && text.includes('drive'))) return 'googledrive';
      return text;
    };
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const wanted = canonical(connector);
    const composer = [
      ...document.querySelectorAll('#prompt-textarea'),
      ...document.querySelectorAll('[data-testid="composer"] [contenteditable="true"]'),
      ...document.querySelectorAll('textarea[placeholder]')
    ].find(visible);
    const composerBox = composer?.getBoundingClientRect();
    const composerAnchor = composerBox ? {
      x: composerBox.left + composerBox.width / 2,
      y: composerBox.top + composerBox.height / 2
    } : null;
    const popupRoots = Array.from(document.querySelectorAll(
      '[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-radix-menu-content], [data-headlessui-portal], .popover'
    )).filter(visible);
    const exact = popupRoots.flatMap((root) => [root, ...root.querySelectorAll('*')])
      .filter(visible)
      .filter((entry) => [
        entry.textContent,
        entry.getAttribute('aria-label'),
        entry.getAttribute('data-keyword'),
        entry.getAttribute('title')
      ].filter(Boolean).some((value) => canonical(value) === wanted));
    // The current Plugins mention panel can be a plain positioned container without menu/listbox
    // roles or Radix/HeadlessUI markers. Prove that shape by requiring a visible connector row
    // outside the composer and close to its anchor before allowing Enter.
    const nearbyExact = Array.from(document.querySelectorAll('body *'))
      .filter(visible)
      .filter((entry) => !composer || (entry !== composer && !entry.contains(composer) && !composer.contains(entry)))
      .filter((entry) => [
        entry.textContent,
        entry.getAttribute('aria-label'),
        entry.getAttribute('data-keyword'),
        entry.getAttribute('title')
      ].filter(Boolean).some((value) => canonical(value) === wanted))
      .filter((entry) => {
        if (!composerAnchor) return false;
        const box = entry.getBoundingClientRect();
        return Math.hypot(
          box.left + box.width / 2 - composerAnchor.x,
          box.top + box.height / 2 - composerAnchor.y
        ) < 600;
      });
    return { popupOpen: popupRoots.length > 0, exactCount: exact.length, nearbyExactCount: nearbyExact.length };
  })()`);
  if ((keyboardFallback?.popupOpen && keyboardFallback.exactCount > 0) || keyboardFallback?.nearbyExactCount > 0) {
    await dispatchDebuggerKey(target, "Enter", "Enter", 13);
    await new Promise((resolve) => setTimeout(resolve, 700));
    selectedPill = await taskConnectorPillState(target, connector);
    if (selectedPill?.matchCount === 1) return;
  }
}

async function findConnectorMenuCandidate(target, connector, plus) {
  return evaluate(target, `(async () => {
    const connector = ${JSON.stringify(connector)};
    const anchor = ${JSON.stringify(plus)};
    const normalize = (value) => String(value ?? '').trim().replace(/\\s+/g, ' ').toLowerCase();
    const canonical = (value) => {
      const text = normalize(value).replace(/[^a-z0-9]+/g, '');
      if (text === 'github') return 'github';
      if (text === 'googledrive') return 'googledrive';
      return text;
    };
    const wanted = canonical(connector);
    const signalMatches = (value) => {
      const text = canonical(value);
      if (text === wanted) return true;
      // Current ChatGPT plugin search can render the same connected App label twice inside one
      // actionable row. Accept only the exact duplicated canonical App label; never fuzzy-match substrings.
      return Boolean(wanted) && text === wanted + wanted;
    };
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const popupRoots = Array.from(document.querySelectorAll(
      '[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-radix-menu-content], [data-headlessui-portal], .popover'
    )).filter(visible).filter((root) => {
      const box = root.getBoundingClientRect();
      return Math.hypot(box.left + box.width / 2 - anchor.x, box.top + box.height / 2 - anchor.y) < 900;
    });
    const selector = 'button, [role="button"], [role="menuitem"], [role="option"], a, [data-radix-collection-item], [tabindex]';
    let candidates = [...new Set(popupRoots.flatMap((root) => Array.from(root.querySelectorAll(selector))))]
      .filter(visible);
    const signals = (entry) => [
      entry.textContent,
      entry.getAttribute('aria-label'),
      entry.getAttribute('data-keyword'),
      entry.getAttribute('title')
    ].filter(Boolean);
    let rawMatches = candidates.filter((entry) => signals(entry).some(signalMatches));
    let scrolledForSearch = false;
    if (rawMatches.length === 0 && popupRoots.length > 0) {
      const scrollContainers = [...new Set(popupRoots.flatMap((root) => [root, ...Array.from(root.querySelectorAll('*'))]))]
        .filter((entry) => entry.scrollHeight > entry.clientHeight + 8);
      for (const entry of scrollContainers) entry.scrollTop = entry.scrollHeight;
      if (scrollContainers.length > 0) {
        scrolledForSearch = true;
        await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve())));
        candidates = [...new Set(popupRoots.flatMap((root) => Array.from(root.querySelectorAll(selector))))]
          .filter(visible);
        rawMatches = candidates.filter((entry) => signals(entry).some(signalMatches));
      }
    }
    const safeActions = [];
    const navigationOnlyMatches = [];
    for (const entry of rawMatches) {
      const href = entry.getAttribute('href') ?? '';
      let action = entry;
      if (entry.tagName === 'A' && (href.toLowerCase().includes('/plugins/') || href.toLowerCase().startsWith('plugins/'))) {
        const ancestor = entry.closest('button, [role="button"], [role="menuitem"], [role="option"], [data-radix-collection-item]');
        const root = popupRoots.find((candidateRoot) => candidateRoot.contains(entry));
        if (!ancestor || ancestor === entry || !root?.contains(ancestor)) {
          navigationOnlyMatches.push({
            tag: entry.tagName,
            href: href.slice(0, 512),
            text: signals(entry).map(normalize).filter(Boolean).join(' | ').slice(0, 320)
          });
          continue;
        }
        action = ancestor;
      }
      if (!safeActions.includes(action)) safeActions.push(action);
    }
    const item = safeActions.sort((left, right) => {
      const leftBox = left.getBoundingClientRect();
      const rightBox = right.getBoundingClientRect();
      const leftRole = left.getAttribute('role') ?? '';
      const rightRole = right.getAttribute('role') ?? '';
      const priority = (entry, role) => entry.tagName === 'BUTTON' ? 0 : /menuitem|option|button/i.test(role) ? 1 : 2;
      return priority(left, leftRole) - priority(right, rightRole)
        || leftBox.width * leftBox.height - rightBox.width * rightBox.height;
    })[0];
    const menuText = Array.from(new Set(candidates.flatMap(signals).map(normalize).filter(Boolean)))
      .join(' | ').slice(0, 3200);
    const controls = [...new Set(popupRoots.flatMap((root) => Array.from(root.querySelectorAll(
      'input, textarea, [contenteditable="true"], [placeholder], button, [role="button"], [role="menuitem"], [role="option"], a, [tabindex]'
    ))))].slice(0, 80).map((entry) => {
      const box = entry.getBoundingClientRect();
      return {
        tag: entry.tagName,
        role: entry.getAttribute('role'),
        text: normalize(entry.textContent).slice(0, 180),
        ariaLabel: entry.getAttribute('aria-label'),
        placeholder: entry.getAttribute('placeholder'),
        title: entry.getAttribute('title'),
        href: (entry.getAttribute('href') ?? '').slice(0, 512),
        testId: entry.getAttribute('data-testid'),
        contenteditable: entry.getAttribute('contenteditable'),
        disabled: Boolean(entry.disabled),
        box: { left: box.left, top: box.top, width: box.width, height: box.height }
      };
    });
    const searchHintEntries = [...new Set(popupRoots.flatMap((root) => [root, ...Array.from(root.querySelectorAll('*'))]))]
      .filter(visible)
      .filter((entry) => /type to search plugins|search plugins|plugins, files, folders|search your plugins/i.test(normalize(entry.textContent)))
      .sort((left, right) => {
        const a = left.getBoundingClientRect();
        const b = right.getBoundingClientRect();
        return a.width * a.height - b.width * b.height;
      })
      .slice(0, 6);
    const searchHints = searchHintEntries.map((entry) => {
      const chain = [];
      let current = entry;
      const root = popupRoots.find((candidateRoot) => candidateRoot === current || candidateRoot.contains(current));
      for (let depth = 0; current && root && depth < 6; depth += 1) {
        const box = current.getBoundingClientRect();
        chain.push({
          depth,
          tag: current.tagName,
          role: current.getAttribute?.('role') ?? null,
          text: normalize(current.textContent).slice(0, 220),
          ariaLabel: current.getAttribute?.('aria-label') ?? null,
          placeholder: current.getAttribute?.('placeholder') ?? null,
          testId: current.getAttribute?.('data-testid') ?? null,
          contenteditable: current.getAttribute?.('contenteditable') ?? null,
          tabIndex: Number.isFinite(current.tabIndex) ? current.tabIndex : null,
          className: typeof current.className === 'string' ? current.className.slice(0, 400) : '',
          box: { left: box.left, top: box.top, width: box.width, height: box.height }
        });
        if (current === root) break;
        current = current.parentElement;
      }
      return chain;
    });
    if (!item) return {
      ok: false,
      menuText,
      popupCount: popupRoots.length,
      candidateCount: candidates.length,
      rawMatchCount: rawMatches.length,
      scrolledForSearch,
      navigationOnlyMatches,
      controls,
      searchHints
    };
    item.scrollIntoView({ block: 'nearest', inline: 'nearest' });
    await new Promise((resolve) => requestAnimationFrame(() => resolve()));
    const box = item.getBoundingClientRect();
    const point = { x: box.left + box.width / 2, y: box.top + box.height / 2 };
    const inViewport = point.x >= 0 && point.y >= 0 && point.x <= innerWidth && point.y <= innerHeight;
    const hit = inViewport ? document.elementFromPoint(point.x, point.y) : null;
    const hitMatches = Boolean(hit && (hit === item || item.contains(hit)));
    if (!inViewport || !hitMatches) {
      return {
        ok: false,
        menuText,
        popupCount: popupRoots.length,
        candidateCount: candidates.length,
        rawMatchCount: rawMatches.length,
        scrolledForSearch,
        navigationOnlyMatches,
        controls,
        searchHints,
        matchedText: signals(item).map(normalize).filter(Boolean).join(' | ').slice(0, 320),
        reason: !inViewport ? 'matched-item-outside-viewport' : 'matched-item-not-hit-testable',
        box: { left: box.left, top: box.top, width: box.width, height: box.height }
      };
    }
    return {
      ok: true,
      text: signals(item).map(normalize).filter(Boolean).join(' | ').slice(0, 320),
      tag: item.tagName,
      role: item.getAttribute('role'),
      href: (item.getAttribute('href') ?? '').slice(0, 512),
      point
    };
  })()`);
}

async function focusConnectorPickerForTypeahead(target, plus) {
  return evaluate(target, `(() => {
    const anchor = ${JSON.stringify(plus)};
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const roots = Array.from(document.querySelectorAll(
      '[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-radix-menu-content], [data-headlessui-portal], .popover'
    )).filter(visible).map((root) => {
      const box = root.getBoundingClientRect();
      const distance = Math.hypot(
        box.left + box.width / 2 - anchor.x,
        box.top + box.height / 2 - anchor.y
      );
      return { root, box, distance };
    }).filter((entry) => entry.distance < 700)
      .sort((left, right) => left.distance - right.distance);
    const picked = roots[0];
    if (!picked) return { ok: false, reason: 'picker-missing' };
    const root = picked.root;
    if (!root.hasAttribute('tabindex')) root.setAttribute('tabindex', '-1');
    root.focus({ preventScroll: true });
    const acceptsText = ['INPUT', 'TEXTAREA'].includes(root.tagName) || root.isContentEditable === true;
    return {
      ok: document.activeElement === root,
      acceptsText,
      reason: document.activeElement === root ? null : 'picker-focus-rejected',
      tag: root.tagName,
      role: root.getAttribute('role'),
      tabIndex: root.tabIndex,
      className: typeof root.className === 'string' ? root.className.slice(0, 240) : ''
    };
  })()`);
}

async function waitForConnectorMenuCandidate(target, connector, plus, timeoutMilliseconds = 5_000) {
  const deadline = Date.now() + Math.max(0, Math.trunc(timeoutMilliseconds));
  let candidate = await findConnectorMenuCandidate(target, connector, plus);
  while (!candidate?.ok && Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, Math.min(250, Math.max(1, deadline - Date.now()))));
    candidate = await findConnectorMenuCandidate(target, connector, plus);
  }
  return candidate;
}

async function findConnectorMenuCategory(target, plus) {
  return evaluate(target, `(async () => {
    const anchor = ${JSON.stringify(plus)};
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const normalize = (value) => String(value ?? '').trim().replace(/\\s+/g, ' ');
    // "Look something up" toggles Web search in the current composer; it is not an Apps submenu.
    // Only drill into labels that explicitly denote another capability collection.
    const categoryPattern = /^(?:apps?|connectors?|more)(?:\\s|$)/i;
    const popupRoots = Array.from(document.querySelectorAll(
      '[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-radix-menu-content], [data-headlessui-portal], .popover'
    )).filter(visible).filter((root) => {
      const box = root.getBoundingClientRect();
      return Math.hypot(box.left + box.width / 2 - anchor.x, box.top + box.height / 2 - anchor.y) < 900;
    });
    const entries = [...new Set(popupRoots.flatMap((root) => Array.from(root.querySelectorAll(
      'button, [role="button"], [role="menuitem"], [role="option"], a, [data-radix-collection-item], [tabindex]'
    ))))].filter(visible).map((entry) => {
      const box = entry.getBoundingClientRect();
      const text = normalize(entry.textContent || entry.getAttribute('aria-label'));
      const distance = Math.hypot(box.left + box.width / 2 - anchor.x, box.top + box.height / 2 - anchor.y);
      const priority = /^(?:apps?|connectors?)(?:\s|$)/i.test(text)
        ? 0
        : /^more(?:\s|$)/i.test(text)
          ? 1
          : 2;
      return { entry, box, text, distance, area: box.width * box.height, priority };
    }).filter((entry) => entry.distance < 850 && categoryPattern.test(entry.text))
      .sort((left, right) => left.priority - right.priority || left.distance - right.distance || left.area - right.area);
    const choice = entries[0];
    if (!choice) return { ok: false, alternatives: [] };
    choice.entry.scrollIntoView({ block: 'nearest', inline: 'nearest' });
    await new Promise((resolve) => requestAnimationFrame(() => resolve()));
    const box = choice.entry.getBoundingClientRect();
    const point = { x: box.left + box.width / 2, y: box.top + box.height / 2 };
    const inViewport = point.x >= 0 && point.y >= 0 && point.x <= innerWidth && point.y <= innerHeight;
    const hit = inViewport ? document.elementFromPoint(point.x, point.y) : null;
    const hitMatches = Boolean(hit && (hit === choice.entry || choice.entry.contains(hit)));
    if (!inViewport || !hitMatches) {
      return {
        ok: false,
        alternatives: entries.map((entry) => entry.text).slice(0, 12),
        matchedText: choice.text.slice(0, 240),
        reason: !inViewport ? 'matched-category-outside-viewport' : 'matched-category-not-hit-testable',
        box: { left: box.left, top: box.top, width: box.width, height: box.height }
      };
    }
    return {
      ok: true,
      text: choice.text.slice(0, 240),
      alternatives: entries.map((entry) => entry.text).slice(0, 12),
      point
    };
  })()`);
}

async function activateTaskConnectors(target, task, surfaceState) {
  const required = requestedTaskConnectors(task);
  const activationDiagnostics = [];
  for (const connector of required) {
    const existing = await taskConnectorPillState(target, connector);
    if (existing?.matchCount > 1) {
      throw new BridgeExecutionError("connector-activation-duplicated", `@${connector} already has ${existing.matchCount} pills.`);
    }
    if (existing?.matchCount === 1) continue;
    // Never use the native clipboard-paste command here. On Windows it is implemented with the
    // process-global SendInput API, so a foreground-focus race can paste @GitHub into another app.
    // Menu clicks and the mention fallback below remain scoped to the attached Chrome target.
    const clipboardPaste = { ok: false, phase: "disabled-unsafe-os-input" };
    const plus = await evaluate(target, `(() => {
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const composer = [
        document.querySelector('#prompt-textarea'),
        document.querySelector('[data-testid="composer"] [contenteditable="true"]'),
        document.querySelector('textarea[placeholder]')
      ].find(visible);
      const composerBox = composer?.getBoundingClientRect();
      const buttons = Array.from(document.querySelectorAll('button[data-testid="composer-plus-btn"]'))
        .filter(visible)
        .sort((left, right) => {
          if (!composerBox) return 0;
          const distance = (entry) => {
            const box = entry.getBoundingClientRect();
            return Math.hypot(
              box.left + box.width / 2 - (composerBox.left + composerBox.width / 2),
              box.top + box.height / 2 - (composerBox.top + composerBox.height / 2)
            );
          };
          return distance(left) - distance(right);
        });
      const button = buttons[0];
      if (!button) return null;
      const box = button.getBoundingClientRect();
      return {
        x: box.left + box.width / 2,
        y: box.top + box.height / 2,
        ariaLabel: button.getAttribute('aria-label'),
        disabled: button.disabled,
        ariaDisabled: button.getAttribute('aria-disabled'),
        count: buttons.length
      };
    })()`);
    if (!plus) throw new BridgeExecutionError("connector-unavailable", "The ChatGPT connector menu button is missing.");
    await dispatchTrustedClick(target, plus);
    await new Promise((resolve) => setTimeout(resolve, 400));
    const plusState = await evaluate(target, `(() => {
      const anchor = ${JSON.stringify(plus)};
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const button = Array.from(document.querySelectorAll('button[data-testid="composer-plus-btn"]')).find(visible);
      if (!button) return { open: false, missing: true };
      const ariaExpanded = button.getAttribute('aria-expanded');
      const dataState = button.getAttribute('data-state');
      const popupRoots = Array.from(document.querySelectorAll(
        '[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-radix-menu-content], [data-headlessui-portal], .popover'
      )).filter(visible);
      const nearbyPopupCount = popupRoots.filter((root) => {
        const box = root.getBoundingClientRect();
        const distance = Math.hypot(
          box.left + box.width / 2 - anchor.x,
          box.top + box.height / 2 - anchor.y
        );
        return distance < 700;
      }).length;
      return {
        // Current ChatGPT popup triggers do not consistently expose aria-expanded/data-state.
        // A nearby visible popup is authoritative and prevents the fallback click from closing a
        // menu that the first trusted click already opened.
        open: ariaExpanded === 'true' || dataState === 'open' || nearbyPopupCount > 0,
        ariaExpanded,
        dataState,
        popupCount: popupRoots.length,
        nearbyPopupCount,
        ariaLabel: button.getAttribute('aria-label'),
        disabled: button.disabled,
        ariaDisabled: button.getAttribute('aria-disabled')
      };
    })()`);
    if (!plusState?.open) {
      await evaluate(target, `(() => {
        const visible = (element) => {
          if (!element) return false;
          const style = getComputedStyle(element);
          const box = element.getBoundingClientRect();
          return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
        };
        const button = Array.from(document.querySelectorAll('button[data-testid="composer-plus-btn"]')).find(visible);
        if (!button) return false;
        button.click();
        return true;
      })()`);
      await new Promise((resolve) => setTimeout(resolve, 700));
      const domClickOpened = await evaluate(target, `(() => {
        const anchor = ${JSON.stringify(plus)};
        const visible = (element) => {
          if (!element) return false;
          const style = getComputedStyle(element);
          const box = element.getBoundingClientRect();
          return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
        };
        return Array.from(document.querySelectorAll(
          '[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-radix-menu-content], [data-headlessui-portal], .popover'
        )).filter(visible).some((root) => {
          const box = root.getBoundingClientRect();
          return Math.hypot(
            box.left + box.width / 2 - anchor.x,
            box.top + box.height / 2 - anchor.y
          ) < 700;
        });
      })()`);
      if (!domClickOpened) {
        const focused = await evaluate(target, `(() => {
          const visible = (element) => {
            if (!element) return false;
            const style = getComputedStyle(element);
            const box = element.getBoundingClientRect();
            return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
          };
          const button = Array.from(document.querySelectorAll('button[data-testid="composer-plus-btn"]')).find(visible);
          if (!button) return false;
          button.focus({ preventScroll: true });
          return document.activeElement === button;
        })()`);
        if (focused) {
          await dispatchDebuggerKey(target, "Enter", "Enter", 13);
          await new Promise((resolve) => setTimeout(resolve, 700));
        }
      }
    }
    let candidate = await findConnectorMenuCandidate(target, connector, plus);
    candidate.plusState = plusState;
    const hasPluginSearchHint = Array.isArray(candidate?.searchHints)
      && candidate.searchHints.some((chain) => Array.isArray(chain) && chain.some((entry) =>
        /type to search plugins, files, folders & skills/i.test(String(entry?.text ?? ''))
      ));
    if (!candidate?.ok && hasPluginSearchHint) {
      const searchFocus = await focusConnectorPickerForTypeahead(target, plus);
      let searched = candidate;
      if (searchFocus?.ok && searchFocus?.acceptsText) {
        for (const character of connector) await dispatchDebuggerTextKey(target, character);
        // Plugin search results are virtualized and can arrive noticeably later on a reused
        // follow-up conversation. Poll the already-open picker for a bounded interval instead of
        // treating one 700ms snapshot as authoritative absence.
        searched = await waitForConnectorMenuCandidate(target, connector, plus, 5_000);
      }
      searched.plusState = plusState;
      searched.pluginSearchAttempted = true;
      searched.pluginSearchFocus = searchFocus;
      searched.preSearch = {
        popupCount: candidate?.popupCount ?? null,
        candidateCount: candidate?.candidateCount ?? null,
        rawMatchCount: candidate?.rawMatchCount ?? null,
        searchHints: Array.isArray(candidate?.searchHints)
          ? candidate.searchHints.slice(0, 2).map((chain) => Array.isArray(chain) ? chain.slice(0, 3) : chain)
          : []
      };
      candidate = searched;
    }
    if (!candidate?.ok) {
      const category = await findConnectorMenuCategory(target, plus);
      if (category?.ok) {
        await dispatchTrustedClick(target, category.point);
        await new Promise((resolve) => setTimeout(resolve, 700));
        candidate = await findConnectorMenuCandidate(target, connector, plus);
        candidate.category = category.text;
        candidate.categoryAlternatives = category.alternatives;
      }
    }
    activationDiagnostics.push({
      connector,
      popupCount: candidate?.popupCount ?? null,
      candidateCount: candidate?.candidateCount ?? null,
      rawMatchCount: candidate?.rawMatchCount ?? null,
      reason: candidate?.reason ?? null,
      category: candidate?.category ?? null,
      scrolledForSearch: candidate?.scrolledForSearch ?? false,
      pluginSearchAttempted: candidate?.pluginSearchAttempted ?? false,
      pluginSearchFocus: candidate?.pluginSearchFocus ?? null,
      preSearch: candidate?.preSearch ?? null,
      searchHints: Array.isArray(candidate?.searchHints)
        ? candidate.searchHints.slice(0, 2).map((chain) => Array.isArray(chain) ? chain.slice(0, 5) : chain)
        : [],
      navigationOnlyMatches: Array.isArray(candidate?.navigationOnlyMatches)
        ? candidate.navigationOnlyMatches.slice(0, 6)
        : [],
      searchControls: Array.isArray(candidate?.controls)
        ? candidate.controls.filter((control) =>
            control?.tag === 'INPUT'
            || control?.tag === 'TEXTAREA'
            || control?.contenteditable === 'true'
            || Boolean(control?.placeholder)
            || /search|plugin|app|connect/i.test(`${control?.ariaLabel ?? ''} ${control?.title ?? ''} ${control?.text ?? ''}`)
          ).slice(0, 6)
        : []
    });
    if (candidate?.ok) {
      await dispatchTrustedClick(target, candidate.point);
      await new Promise((resolve) => setTimeout(resolve, 500));
      const menuPill = await taskConnectorPillState(target, connector);
      if (menuPill?.matchCount > 1) {
        throw new BridgeExecutionError("connector-activation-duplicated", `@${connector} produced ${menuPill.matchCount} pills.`);
      }
      if (menuPill?.matchCount === 1) continue;
    }
    await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
      type: "keyDown",
      key: "Escape",
      code: "Escape",
      windowsVirtualKeyCode: 27
    }).catch(() => undefined);
    await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
      type: "keyUp",
      key: "Escape",
      code: "Escape",
      windowsVirtualKeyCode: 27
    }).catch(() => undefined);
    await new Promise((resolve) => setTimeout(resolve, 200));
    // Keep the plus-menu path authoritative and run the target-scoped mention fallback against an
    // empty composer. A raw unresolved mention can prevent the plus trigger from opening and cause
    // later fallbacks to duplicate plain text.
    await clearStaleWebAiConnectorDraft(target, "", connector).catch(() => undefined);
    await activateConnectorMention(
      target,
      connector,
      JSON.stringify({ clipboardPaste, plus, candidate }),
      surfaceState
    );
  }
  let appBinding;
  if (required.length > 0) {
    const verified = [];
    for (const connector of required) {
      verified.push({ connector, ...await taskConnectorPillState(target, connector) });
    }
    if (verified.some((entry) => entry.matchCount !== 1)) {
      throw new BridgeExecutionError(
        "connector-activation-failed",
        `Required connector pills were not verified: ${JSON.stringify({ verified, activationDiagnostics }).slice(0, 6000)}`
      );
    }
    if (task?.requiredApp) {
      const boundedEvidence = verified.map((entry) => ({
        connector: entry.connector,
        matchCount: entry.matchCount,
        evidence: Array.isArray(entry.evidence) ? entry.evidence.slice(0, 4) : []
      }));
      appBinding = {
        schemaVersion: 1,
        requiredApp: String(task.requiredApp),
        requestedApps: [...required],
        selectedApps: verified.map((entry) => entry.connector),
        selectionVerified: true,
        selectionEvidenceSha256: await promptSha256(JSON.stringify(boundedEvidence))
      };
    }
  }
  return { prompt: taskBoundPrompt(task), appBinding };
}

async function uploadTaskAttachments(target, paths) {
  if (!Array.isArray(paths) || paths.length === 0) return;
  let objectId;
  for (let attempt = 0; attempt < 20; attempt += 1) {
    const response = await chrome.debugger.sendCommand(target, "Runtime.evaluate", {
      expression: "document.querySelector('input[type=\"file\"]')",
      returnByValue: false
    });
    if (response?.result?.objectId) {
      objectId = response.result.objectId;
      break;
    }
    if (attempt === 0) {
      await evaluate(target, `(() => {
        const button = document.querySelector('button[data-testid="composer-plus-btn"], button[aria-label*="Attach"], button[aria-label*="Upload"]');
        if (button) button.click();
        return Boolean(button);
      })()`);
    }
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
  if (!objectId) throw new BridgeExecutionError("upload-failed", "ChatGPT file input was not found.");
  const described = await chrome.debugger.sendCommand(target, "DOM.describeNode", { objectId });
  const backendNodeId = described?.node?.backendNodeId;
  if (!backendNodeId) throw new BridgeExecutionError("upload-failed", "ChatGPT file input node could not be resolved.");
  await chrome.debugger.sendCommand(target, "DOM.setFileInputFiles", { files: paths, backendNodeId });
  const names = paths.map((path) => path.split(/[\\/]/).at(-1));
  const patterns = names.map(attachmentReadyPatternSource);
  const deadline = Date.now() + 10 * 60_000;
  while (Date.now() < deadline) {
    const state = await evaluate(target, `(() => {
      const patterns = ${JSON.stringify(patterns)};
      const composer = document.querySelector('[data-testid="composer"], form') ?? document.body;
      const surfaces = [
        composer.innerText ?? composer.textContent ?? '',
        ...Array.from(composer.querySelectorAll('[aria-label], [title]')).flatMap((entry) => [
          entry.getAttribute('aria-label') ?? '',
          entry.getAttribute('title') ?? ''
        ])
      ];
      const text = surfaces.join('\\n');
      const send = document.querySelector('button[data-testid="send-button"], button[aria-label*="Send"]');
      return {
        namesReady: patterns.every((pattern) => new RegExp(pattern, 'u').test(text)),
        sendReady: Boolean(send && !send.disabled && send.getAttribute('aria-disabled') !== 'true')
      };
    })()`);
    if (state?.namesReady && state?.sendReady) return;
    await new Promise((resolve) => setTimeout(resolve, 1000));
  }
  throw new BridgeExecutionError("upload-timeout", "ChatGPT attachments did not become ready before the upload deadline.");
}

async function recoverTaskOwnedPartialDraft(target, task, prompt) {
  const names = Array.isArray(task?.attachments)
    ? task.attachments.map((path) => String(path).split(/[\\/]/).at(-1)).filter(Boolean)
    : [];
  if (names.length === 0) return { recovered: false, attachmentsReady: false };
  const patterns = names.map(attachmentReadyPatternSource);
  const state = await evaluate(target, `(() => {
    const expectedPrompt = ${JSON.stringify(String(prompt ?? "").trim())};
    const patterns = ${JSON.stringify(patterns)};
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const composer = [
      document.querySelector('#prompt-textarea'),
      document.querySelector('[data-testid="composer"] [contenteditable="true"]'),
      document.querySelector('textarea[placeholder]')
    ].find(visible);
    if (!composer) return { recovered: false, attachmentsReady: false };
    const text = String(composer.value ?? composer.innerText ?? composer.textContent ?? '').trim();
    const attachmentScope = document.querySelector('[data-testid="composer"], form') ?? document.body;
    const surfaces = [
      attachmentScope.innerText ?? attachmentScope.textContent ?? '',
      ...Array.from(attachmentScope.querySelectorAll('[aria-label], [title]')).flatMap((entry) => [
        entry.getAttribute('aria-label') ?? '',
        entry.getAttribute('title') ?? ''
      ])
    ];
    const attachmentText = surfaces.join('\\n');
    const attachmentsReady = patterns.every((pattern) => new RegExp(pattern, 'u').test(attachmentText));
    const taskOwnedPartial = attachmentsReady
      && text.length >= 8
      && expectedPrompt.startsWith(text);
    if (taskOwnedPartial) composer.focus();
    return {
      recovered: false,
      attachmentsReady,
      taskOwnedPartial,
      text: text.slice(0, 300)
    };
  })()`);
  if (!state?.taskOwnedPartial) return state ?? { recovered: false, attachmentsReady: false };
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyDown",
    key: "a",
    code: "KeyA",
    modifiers: 2,
    windowsVirtualKeyCode: 65
  });
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyUp",
    key: "a",
    code: "KeyA",
    modifiers: 2,
    windowsVirtualKeyCode: 65
  });
  await dispatchDebuggerKey(target, "Backspace", "Backspace", 8);
  await new Promise((resolve) => setTimeout(resolve, 250));
  const cleared = await evaluate(target, `(() => {
    const composer = document.querySelector('#prompt-textarea')
      ?? document.querySelector('[data-testid="composer"] [contenteditable="true"]')
      ?? document.querySelector('textarea[placeholder]');
    const text = String(composer?.value ?? composer?.innerText ?? composer?.textContent ?? '').trim();
    return { cleared: Boolean(composer) && !text, text: text.slice(0, 300) };
  })()`);
  if (!cleared?.cleared) {
    throw new BridgeExecutionError(
      "composer-input-failed",
      `Task-owned partial draft could not be cleared safely: ${JSON.stringify(cleared).slice(0, 600)}.`
    );
  }
  return { recovered: true, attachmentsReady: true };
}

// A newly opened Project chat can prefill this exact title-like placeholder before
// it has any turns. It is not a user draft, but treating it as one makes every
// automatic investigate task fail before submission. Keep the exception narrow:
// no existing conversation, no connectors, and the exact observed placeholder.
async function clearFreshProjectInvestigatePlaceholder(target) {
  const state = await evaluate(target, `(() => {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const composer = [
      document.querySelector('#prompt-textarea'),
      document.querySelector('[data-testid="composer"] [contenteditable="true"]'),
      document.querySelector('textarea[placeholder]')
    ].find(visible);
    const text = String(composer?.value ?? composer?.innerText ?? composer?.textContent ?? '').trim();
    const connectorPills = composer?.querySelectorAll?.('[data-inline-selection-pill]').length ?? 0;
    const userTurns = document.querySelectorAll('[data-message-author-role="user"]').length;
    const assistantTurns = document.querySelectorAll('[data-message-author-role="assistant"]').length;
    const safe = /^#\\s*Pro\\s+investigate$/i.test(text)
      && connectorPills === 0
      && userTurns === 0
      && assistantTurns === 0;
    if (safe) composer.focus();
    return { safe, text: text.slice(0, 120), connectorPills, userTurns, assistantTurns };
  })()`);
  if (!state?.safe) return state;
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyDown", key: "a", code: "KeyA", modifiers: 2, windowsVirtualKeyCode: 65
  });
  await chrome.debugger.sendCommand(target, "Input.dispatchKeyEvent", {
    type: "keyUp", key: "a", code: "KeyA", modifiers: 2, windowsVirtualKeyCode: 65
  });
  await dispatchDebuggerKey(target, "Backspace", "Backspace", 8);
  await new Promise((resolve) => setTimeout(resolve, 250));
  const cleared = await evaluate(target, `(() => {
    const composer = document.querySelector('#prompt-textarea')
      ?? document.querySelector('[data-testid="composer"] [contenteditable="true"]')
      ?? document.querySelector('textarea[placeholder]');
    return { cleared: Boolean(composer) && !String(composer.value ?? composer.innerText ?? composer.textContent ?? '').trim() };
  })()`);
  if (!cleared?.cleared) {
    throw new BridgeExecutionError("composer-input-failed", "Fresh Project investigate placeholder could not be cleared safely.");
  }
  return { ...state, cleared: true };
}

function attachmentReadyPatternSource(filename) {
  const name = String(filename ?? "").trim();
  const extensionIndex = name.lastIndexOf(".");
  const hasExtension = extensionIndex > 0;
  const stem = hasExtension ? name.slice(0, extensionIndex) : name;
  const extension = hasExtension ? name.slice(extensionIndex) : "";
  const escape = (value) => value.replace(/[.*+?^$()|[\]{}\\]/g, "\\$&");
  return `(?:^|[\\s"'(:])${escape(stem)}(?:\\([1-9]\\d*\\))?${escape(extension)}(?=$|[\\s"'),:])`;
}

function parseActivityDurationSeconds(value) {
  const text = String(value ?? "");
  const pattern = /(\d+(?:\.\d+)?)\s*(hours?|hrs?|hr|h|minutes?|mins?|min|m|seconds?|secs?|sec|s|小时|分钟|分|秒)/gi;
  let total = 0;
  let matched = false;
  for (const match of text.matchAll(pattern)) {
    matched = true;
    const amount = Number(match[1]);
    const unit = match[2].toLowerCase();
    if (/^(?:hours?|hrs?|hr|h|小时)$/.test(unit)) total += amount * 3600;
    else if (/^(?:minutes?|mins?|min|m|分钟|分)$/.test(unit)) total += amount * 60;
    else total += amount;
  }
  return matched ? total : undefined;
}

async function verifyTaskActivity(target, activityRequirement, assistantTurnId) {
  if (activityRequirement === "not-required") {
    return { verified: false, label: "not-required" };
  }
  const targetTurnId = String(assistantTurnId ?? "");
  await evaluate(target, `(() => {
    const targetTurnId = ${JSON.stringify(targetTurnId)};
    const scope = Array.from(document.querySelectorAll('[data-testid^="conversation-turn-"]'))
      .find((turn) => targetTurnId && turn.getAttribute('data-testid') === targetTurnId)
      ?? Array.from(document.querySelectorAll('[data-message-author-role="assistant"]')).at(-1)?.closest('[data-testid^="conversation-turn-"]');
    scope?.scrollIntoView?.({ block: 'end', inline: 'nearest' });
    return Boolean(scope);
  })()`).catch(() => false);
  await new Promise((resolve) => setTimeout(resolve, 750));
  const scanActivityControl = () => evaluate(target, `(() => {
    const targetTurnId = ${JSON.stringify(targetTurnId)};
    const assistant = Array.from(document.querySelectorAll('[data-message-author-role="assistant"]'))
      .find((entry) => targetTurnId && entry.closest('[data-testid^="conversation-turn-"]')?.getAttribute('data-testid') === targetTurnId)
      ?? Array.from(document.querySelectorAll('[data-message-author-role="assistant"]')).at(-1);
    if (!assistant) return { clicked: false, controls: [] };
    const scope = assistant.closest('[data-testid^="conversation-turn-"]') ?? assistant;
    // Current ChatGPT layouts can render Activity and turn-action controls as siblings of the
    // assistant content container. The last matching global control belongs to the latest turn;
    // the flyout's "Pro thinking" text is still required before accepting it as provenance.
    const localControls = Array.from(scope.querySelectorAll?.('button, [role="button"]') ?? []);
    const isLatestTurn = scope === Array.from(document.querySelectorAll('[data-testid^="conversation-turn-"]')).at(-1);
    const globalControls = isLatestTurn
      ? Array.from(document.querySelectorAll('button, [role="button"]'))
      : [];
    const controls = Array.from(new Set([...localControls, ...globalControls]));
    const scopeText = (scope.innerText ?? scope.textContent ?? '').trim().replace(/\\s+/g, ' ');
    const activityControls = (entries) => entries.filter((entry) => /^\\s*(?:Activity\\b|Worked for\\b|Thought for\\b|Thinking for\\b|思考了|思考)/i.test(entry.textContent ?? ''));
    const button = activityControls(localControls).at(-1) ?? activityControls(globalControls).at(-1);
    if (!button) return {
      clicked: false,
      scope: {
        tag: scope.tagName,
        testid: scope.getAttribute?.('data-testid'),
        text: scopeText.slice(0, 600)
      },
      ancestors: (() => {
        const values = [];
        let current = assistant;
        for (let index = 0; current && index < 10; index += 1, current = current.parentElement) {
          values.push({
            tag: current.tagName,
            testid: current.getAttribute?.('data-testid'),
            role: current.getAttribute?.('role'),
            className: String(current.className ?? '').slice(0, 160),
            text: (current.innerText ?? current.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 300)
          });
        }
        return values;
      })(),
      controls: controls.slice(-100).map((entry) => ({
        text: (entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 200),
        aria: entry.getAttribute('aria-label'),
        title: entry.getAttribute('title'),
        testid: entry.getAttribute('data-testid')
      }))
    };
    button.click();
    return {
      clicked: true,
      buttonText: (button.textContent ?? '').trim().replace(/\\s+/g, ' ')
    };
  })()`);
  let clicked = await scanActivityControl();
  const activityControlDeadline = Date.now() + 20_000;
  while (
    !clicked?.clicked &&
    Date.now() < activityControlDeadline
  ) {
    await new Promise((resolve) => setTimeout(resolve, 1_000));
    clicked = await scanActivityControl();
  }
  if (!clicked?.clicked) {
    const turnDurationSeconds = parseActivityDurationSeconds(clicked?.scope?.text);
    return {
      verified: false,
      durationSeconds: turnDurationSeconds,
      label: `activity-control-missing:${JSON.stringify(clicked ?? {})}`
    };
  }
  const durationSeconds = parseActivityDurationSeconds(clicked.buttonText);
  const thinkingDurationVerified = Number.isFinite(durationSeconds)
    && durationSeconds >= MIN_STRICT_PRO_ACTIVITY_SECONDS;
  if (activityRequirement === "thinking-evidence") {
    return {
      verified: thinkingDurationVerified,
      durationSeconds,
      label: thinkingDurationVerified
        ? `Thinking evidence; ${clicked.buttonText}`
        : `thinking-evidence-rejected:button=${clicked.buttonText};duration=${String(durationSeconds)};minimum=${MIN_STRICT_PRO_ACTIVITY_SECONDS}`
    };
  }
  await new Promise((resolve) => setTimeout(resolve, 500));
  const readActivityFlyout = () => evaluate(target, `(() => {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      return style.display !== 'none' && style.visibility !== 'hidden';
    };
    const flyout = document.querySelector('section[data-testid="screen-threadFlyOut"]');
    const text = visible(flyout) ? (flyout.innerText ?? flyout.textContent ?? '') : '';
    const lines = text.split(/\\r?\\n/).map((line) => line.trim()).filter(Boolean);
    return { visible: visible(flyout), verified: lines.some((line) => line === 'Pro thinking'), lines: lines.slice(0, 200) };
  })()`);
  let activity = await readActivityFlyout();
  if (!activity?.visible) {
    const stepClicked = await evaluate(target, `(() => {
      const targetTurnId = ${JSON.stringify(targetTurnId)};
      const assistant = Array.from(document.querySelectorAll('[data-message-author-role="assistant"]'))
        .find((entry) => targetTurnId && entry.closest('[data-testid^="conversation-turn-"]')?.getAttribute('data-testid') === targetTurnId)
        ?? Array.from(document.querySelectorAll('[data-message-author-role="assistant"]')).at(-1);
      const scope = assistant?.closest('[data-testid^="conversation-turn-"]') ?? assistant;
      const step = scope?.querySelector('button:has([data-testid="cot-v5-tool-icon-pile"])');
      if (!step) return false;
      step.click();
      return true;
    })()`);
    if (stepClicked) {
      await new Promise((resolve) => setTimeout(resolve, 700));
      activity = await readActivityFlyout();
    }
  }
  const activityFlyoutDeadline = Date.now() + 10_000;
  while (!activity?.verified && Date.now() < activityFlyoutDeadline) {
    await new Promise((resolve) => setTimeout(resolve, 500));
    activity = await readActivityFlyout();
  }
  const exactProThinking = Boolean(activity?.verified);
  const strictProDurationVerified = Number.isFinite(durationSeconds)
    && durationSeconds >= MIN_STRICT_PRO_ACTIVITY_SECONDS;
  return {
    verified: exactProThinking && strictProDurationVerified,
    durationSeconds,
    label: exactProThinking && strictProDurationVerified
      ? `Pro thinking; ${clicked.buttonText}`
      : `strict-pro-evidence-rejected:button=${clicked.buttonText};duration=${String(durationSeconds)};minimum=${MIN_STRICT_PRO_ACTIVITY_SECONDS};proThinking=${exactProThinking};lines=${JSON.stringify(activity?.lines ?? [])}`
  };
}

async function observeTaskBoundProThinking(target, assistantTurnId) {
  const targetTurnId = String(assistantTurnId ?? "");
  const deadline = Date.now() + 8_000;
  while (Date.now() < deadline) {
    const observed = await evaluate(target, `(() => {
      const targetTurnId = ${JSON.stringify(targetTurnId)};
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const latestAssistant = Array.from(document.querySelectorAll('[data-message-author-role="assistant"]')).at(-1);
      const scope = latestAssistant?.closest('[data-testid^="conversation-turn-"]') ?? latestAssistant;
      const scoped = scope && (!targetTurnId || scope.getAttribute?.('data-testid') === targetTurnId);
      const exact = Array.from((scoped ? scope : document).querySelectorAll('*')).find((element) =>
        visible(element)
        && element.children.length === 0
        && (element.textContent ?? '').trim() === 'Pro thinking'
      );
      return { verified: Boolean(exact), text: (exact?.textContent ?? '').trim() };
    })()`).catch(() => ({ verified: false }));
    if (observed?.verified) return observed;
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  return { verified: false, text: "" };
}

const ANSWER_STATE_PROBE = `(() => {
  const uiInterruption = (() => {
    const uiVisible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== "none" && style.visibility !== "hidden" && box.width > 0 && box.height > 0;
    };
    const uiNormalize = (value) => String(value ?? "").trim().replace(/\\s+/g, " ");
    const uiExactTitle = (element) => {
      if (!element) return false;
      const candidates = [
        element,
        ...Array.from(element.querySelectorAll?.('h1, h2, h3, [role="heading"], strong, p, span, div') ?? [])
      ];
      return candidates.some((entry) => /^Too many requests$/i.test(uiNormalize(entry.innerText ?? entry.textContent ?? "")));
    };
    const actions = Array.from(document.querySelectorAll?.('button, [role="button"]') ?? [])
      .filter(uiVisible)
      .filter((entry) => /^Got it$/i.test(uiNormalize(
        entry.innerText ?? entry.textContent ?? entry.getAttribute?.('aria-label') ?? entry.getAttribute?.('title') ?? ''
      )));
    for (const action of actions) {
      let scope = action.closest?.('[role="dialog"], [aria-modal="true"], [role="alert"]') ?? null;
      if (!scope) {
        let candidate = action.parentElement;
        for (let depth = 0; candidate && candidate !== document.body && depth < 8; depth += 1) {
          if (uiVisible(candidate) && uiExactTitle(candidate)) {
            scope = candidate;
            break;
          }
          candidate = candidate.parentElement;
        }
      }
      if (!scope || !uiVisible(scope) || !uiExactTitle(scope)) continue;
      const box = action.getBoundingClientRect();
      return {
        kind: "too-many-requests",
        dismissible: true,
        actionLabel: "Got it",
        message: uiNormalize(scope.innerText ?? scope.textContent ?? "").slice(0, 1_000),
        point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
      };
    }
    return null;
  })();
  const boundedMessageText = (value) => {
    const text = String(value ?? '').trim();
    if (text.length <= 240_000) return text;
    return text.slice(0, 180_000) + '\\n[... generated response middle omitted ...]\\n' + text.slice(-60_000);
  };
  const visible = (element) => {
    if (!element) return false;
    const style = getComputedStyle(element);
    const box = element.getBoundingClientRect();
    return style.display !== "none" && style.visibility !== "hidden" && box.width > 0 && box.height > 0;
  };
  const assistantMessages = Array.from(document.querySelectorAll('[data-message-author-role="assistant"]'));
  const last = assistantMessages.at(-1);
  const lastAssistantScope = last?.closest('[data-testid^="conversation-turn-"]') ?? last;
  const scopedAssistantMessages = lastAssistantScope
    ? assistantMessages.filter((message) =>
        (message.closest('[data-testid^="conversation-turn-"]') ?? message) === lastAssistantScope)
    : [];
  const scopedContent = lastAssistantScope
    ? Array.from(lastAssistantScope.querySelectorAll?.('.markdown, [class*="markdown"], [class*="prose"]') ?? [])
        .filter(visible)
    : [];
  const answer = Array.from(new Set([...scopedAssistantMessages, ...scopedContent].filter(Boolean)))
    .map((message) => boundedMessageText(message.innerText ?? message.textContent ?? ""))
    .filter(Boolean)
    .sort((left, right) => right.length - left.length)[0]
    ?? boundedMessageText(lastAssistantScope?.innerText ?? lastAssistantScope?.textContent ?? "");
  const userMessages = Array.from(document.querySelectorAll('[data-message-author-role="user"]'));
  const lastUser = userMessages.at(-1);
  const lastUserScope = lastUser?.closest('[data-testid^="conversation-turn-"]') ?? lastUser;
  const composer = [
    document.querySelector?.('#prompt-textarea'),
    document.querySelector?.('[data-testid="composer"] [contenteditable="true"]'),
    document.querySelector?.('textarea[placeholder]')
  ].find(visible);
  const composerClone = composer?.cloneNode?.(true);
  composerClone?.querySelectorAll?.('[data-inline-selection-pill], button, [role="button"], [contenteditable="false"]')
    ?.forEach((decoration) => decoration.remove());
  const composerDraftText = String(composerClone?.value ?? composerClone?.innerText ?? composerClone?.textContent ?? '').trim();
  const visibleButtons = Array.from(document.querySelectorAll('button')).filter(visible);
  const stop = visibleButtons.find((button) => {
    const testid = String(button.getAttribute('data-testid') ?? '').trim();
    const aria = String(button.getAttribute('aria-label') ?? '').trim();
    const title = String(button.getAttribute('title') ?? '').trim();
    const exactLabel = /^(?:stop answering|stop generating(?: response)?|stop streaming|stop responding|停止生成|停止响应|中止生成)$/i;
    return /^(?:stop-button|stop-(?:generating|streaming|response)-button)$/i.test(testid)
      || exactLabel.test(aria)
      || exactLabel.test(title);
  });
  const streamingMarkers = Array.from(document.querySelectorAll(
    '[data-message-streaming="true"], [data-is-streaming="true"], .result-streaming, [class~="result-streaming"]'
  )).filter(visible);
  const completionControls = Array.from(lastAssistantScope?.querySelectorAll?.('button, [role="button"]') ?? []);
  const completionControl = completionControls.find((control) => {
    const signal = [
      control.textContent,
      control.getAttribute?.('data-testid'),
      control.getAttribute?.('aria-label'),
      control.getAttribute?.('title')
    ].filter(Boolean).join(' ');
    return /(?:^|\\s)(?:Activity|Worked for|Thought for|Thinking for)(?:\\s|$)|copy-turn-action|copy (?:message|response)|good response|bad response|regenerate|思考了|复制|重新生成/i.test(signal);
  });
  const alert = Array.from(document.querySelectorAll('[role="alert"]')).filter(visible).at(-1);
  // Account throttling is currently rendered as an aria-modal dialog, not an
  // alert. Without this probe its still-mounted Stop button looks like an
  // indefinitely generating task.
  const rateLimitDialog = uiInterruption ? null : Array.from(document.querySelectorAll('[role="dialog"], [aria-modal="true"]'))
    .filter(visible)
    .find((entry) => /too many requests|temporarily limited|wait a few minutes|请求过多|请求太快|稍后再试/i.test(entry.innerText ?? entry.textContent ?? ''));
  const rateLimitMessage = (rateLimitDialog?.innerText ?? rateLimitDialog?.textContent ?? '').trim();
  const conversationTurns = Array.from(document.querySelectorAll('[data-testid^="conversation-turn-"]')).map((turn, index) => {
    const user = turn.querySelector?.('[data-message-author-role="user"]');
    const assistants = Array.from(turn.querySelectorAll?.('[data-message-author-role="assistant"]') ?? []);
    const assistantContent = Array.from(turn.querySelectorAll?.('.markdown, [class*="markdown"], [class*="prose"]') ?? [])
      .filter(visible);
    // Current Pro/XHigh activity cards can render model output in a
    // conversation-turn without data-message-author-role="assistant". The
    // turn container remains task-bound; when it has no user message but has
    // visible text, classify it as an assistant fallback rather than leaving
    // an already-generating answer invisible to completion monitoring.
    const inferredAssistant = !user && assistants.length === 0
      && Boolean((turn.innerText ?? turn.textContent ?? '').trim());
    const role = user ? 'user' : assistants.length > 0 || inferredAssistant ? 'assistant' : '';
    const text = role === 'user'
      ? (user.innerText ?? user.textContent ?? '').trim()
      : Array.from(new Set([...assistants, ...assistantContent]))
        .map((entry) => boundedMessageText(entry.innerText ?? entry.textContent ?? ''))
        .filter(Boolean)
        .sort((left, right) => right.length - left.length)[0]
        ?? boundedMessageText(turn.innerText ?? turn.textContent ?? '');
    const controls = role === 'assistant'
      ? Array.from(turn.querySelectorAll?.('button, [role="button"]') ?? [])
      : [];
    const controlSignalsComplete = controls.some((control) => {
      const signal = [
        control.textContent,
        control.getAttribute?.('data-testid'),
        control.getAttribute?.('aria-label'),
        control.getAttribute?.('title')
      ].filter(Boolean).join(' ');
      return /(?:^|\\s)(?:Activity|Worked for|Thought for|Thinking for)(?:\\s|$)|copy-turn-action|copy (?:message|response)|good response|bad response|regenerate|思考了|复制|重新生成/i.test(signal);
    });
    const lastVisibleLine = boundedMessageText(turn.innerText ?? turn.textContent ?? '')
      .split(/\\r?\\n/)
      .map((line) => line.trim())
      .filter(Boolean)
      .at(-1) ?? '';
    // Extra High can finish after tool use with only its roleless Activity
    // timeline mounted. In that completed state ChatGPT removes the Stop
    // control and the final activity label is past tense. Treat the stable
    // task-bound turn as complete so the Goal harness can validate the answer
    // and, when the model omitted its strict receipt, issue the one permitted
    // protocol-repair follow-up in the original conversation.
    const rolelessActivityComplete = inferredAssistant
      && !stop
      && streamingMarkers.length === 0
      && /^(?:Assessed|Read|Fixed|Implemented|Completed|Inspected|Validated|Reviewed)\\b/i.test(lastVisibleLine);
    return {
      index,
      turnId: turn.getAttribute?.('data-testid') ?? '',
      role,
      text,
      inferredAssistant,
      answerComplete: controlSignalsComplete || rolelessActivityComplete
    };
  }).filter((turn) => turn.role && turn.text);
  return {
    assistantCount: assistantMessages.length,
    answer,
    assistantAnswer: (last?.innerText ?? last?.textContent ?? "").trim(),
    userCount: userMessages.length,
    userAnswer: (lastUser?.innerText ?? lastUser?.textContent ?? "").trim(),
    composerDraftText,
    uiInterruption,
    lastUserTurnId: lastUserScope?.getAttribute?.('data-testid') ?? null,
    lastAssistantTurnId: lastAssistantScope?.getAttribute?.('data-testid') ?? null,
    conversationTurns,
    generating: Boolean(stop || streamingMarkers.length),
    answerComplete: Boolean(completionControl),
    completionSignals: {
      controls: completionControls.length,
      matched: completionControl ? {
        text: (completionControl.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
        testid: completionControl.getAttribute?.('data-testid'),
        aria: completionControl.getAttribute?.('aria-label'),
        title: completionControl.getAttribute?.('title')
      } : null
    },
    generationSignals: {
      stop: stop ? {
        testid: stop.getAttribute('data-testid'),
        aria: stop.getAttribute('aria-label'),
        title: stop.getAttribute('title')
      } : null,
      streamingMarkers: streamingMarkers.length
    },
    assistantDebug: assistantMessages.slice(-12).map((message) => {
      const turn = message.closest?.('[data-testid^="conversation-turn-"]');
      const text = (message.innerText ?? message.textContent ?? '').trim();
      return {
        tag: message.tagName,
        turn: turn?.getAttribute?.('data-testid'),
        textLength: text.length,
        textStart: text.slice(0, 160),
        textEnd: text.slice(-160)
      };
    }),
    turnDebug: Array.from(document.querySelectorAll('[data-testid^="conversation-turn-"]')).slice(-8).map((turn) => {
      const text = (turn.innerText ?? turn.textContent ?? '').trim();
      return {
        testid: turn.getAttribute('data-testid'),
        textLength: text.length,
        assistants: turn.querySelectorAll?.('[data-message-author-role="assistant"]').length ?? 0,
        buttons: turn.querySelectorAll?.('button, [role="button"]').length ?? 0,
        textStart: text.slice(0, 160),
        textEnd: text.slice(-160)
      };
    }),
    alert: (rateLimitMessage || alert?.innerText || alert?.textContent || "").trim().slice(0, 1000),
    errorKind: rateLimitMessage ? "account-rate-limited" : "",
    errorMessage: rateLimitMessage.slice(0, 1000),
    url: location.href,
    title: document.title
  };
})()`;

function toolContinuationOnlyTurn(state, expectedUserTurnId) {
  if (!state || state.generating === true) return false;
  const expected = String(expectedUserTurnId ?? "").trim();
  if (!expected) return false;
  const turns = Array.isArray(state.turnDebug) ? state.turnDebug : [];
  const userIndex = turns.findIndex((turn) => String(turn?.testid ?? "") === expected);
  if (userIndex < 0 || userIndex >= turns.length - 1) return false;
  const laterTurns = turns.slice(userIndex + 1);
  if (laterTurns.some((turn) => Number(turn?.assistants ?? 0) > 0)) return false;
  const latest = laterTurns[laterTurns.length - 1];
  const text = `${String(latest?.textStart ?? "")}
${String(latest?.textEnd ?? "")}`;
  return /(?:^|\s)Called tool(?:\s|$)/u.test(text)
    && Number(state.assistantCount ?? 0) === 0
    && !String(state.lastAssistantTurnId ?? "").trim();
}

function preferPersistedAssistantAnswer(currentAnswer, persistedPair) {
  const current = String(currentAnswer ?? "");
  const persisted = String(persistedPair?.assistant?.text ?? "").trim();
  if (!persisted) return current;
  return persisted.length > current.trim().length ? persisted : current;
}

function normalizeConversationVerificationText(value) {
  return String(value ?? "")
    // ChatGPT renders Markdown inline/fenced code as text and removes the source backticks from
    // the persisted user turn. Treat that deterministic presentation change like whitespace.
    .replace(/`/g, "")
    // A collapsed long turn can append this control label to the persisted text after reload.
    // It is UI chrome, not submitted prompt or assistant content.
    .replace(/(?:\s*Show more\s*)+$/i, "")
    .replace(/[\u200b\u2060\ufeff]/g, " ")
    .trim()
    .replace(/\s+/g, " ");
}

function webAiTransportBindingIdentity(value) {
  const match = String(value ?? "").match(/\[WebAI transport binding:\s*task=([A-Za-z0-9_.:-]+);\s*nonce=([A-Za-z0-9-]+)\./i);
  return match ? `${match[1]}|${match[2]}` : "";
}

function persistedConversationTextMatches(actualValue, expectedValue) {
  let actual = normalizeConversationVerificationText(actualValue);
  let expected = normalizeConversationVerificationText(expectedValue);
  const connectorPrefix = /^(?:(?:@?GitHub|@?Google\s+Drive)\s+)+/i;
  const expectedConnectorPrefix = expected.match(connectorPrefix)?.[0] ?? "";
  if (expectedConnectorPrefix) {
    const connectorNames = [...expectedConnectorPrefix.matchAll(/@?(GitHub|Google\s+Drive)/gi)]
      .map((match) => match[1].replace(/\s+/g, "\\s+"));
    const actualConnectorPrefix = new RegExp(`^(?:(?:@?(?:${connectorNames.join("|")}))\\s+)+`, "i");
    if (connectorPrefix.test(actual) && !actualConnectorPrefix.test(actual)) return false;
    expected = expected.replace(connectorPrefix, "");
    actual = actual.replace(actualConnectorPrefix, "");
  }
  if (!actual || !expected) return false;
  if (actual === expected || actual.includes(expected) || expected.includes(actual)) return true;
  // Attachment-backed ChatGPT turns can persist as file chips followed only by
  // the visible `# Pro investigate` marker.  The caller already binds this
  // matcher to the task's nonce/ledger and canonical conversation; accepting
  // this exact collapsed representation lets a suspended worker recover the
  // same submitted turn without treating arbitrary short text as a match.
  const investigateMarker = "# pro investigate";
  const markerIndex = actual.toLowerCase().indexOf(investigateMarker);
  if (
    markerIndex > 0
    && expected.toLowerCase().startsWith(investigateMarker)
    && /\b(?:file|zip archive)\b/i.test(actual.slice(0, markerIndex))
  ) {
    return true;
  }
  if (expected.length < 80 || actual.length < Math.min(80, expected.length)) return false;
  const markerLength = Math.min(240, Math.max(80, Math.floor(expected.length / 4)));
  const start = expected.slice(0, markerLength);
  const end = expected.slice(-markerLength);
  return actual.includes(start) && actual.includes(end) && actual.length >= expected.length * 0.75;
}

function persistedGeneratedArtifactAnswer(value) {
  const source = String(value ?? "");
  const blocks = [...source.matchAll(/<webai-artifacts>\s*([\s\S]*?)\s*<\/webai-artifacts>/gi)];
  if (blocks.length !== 1) return undefined;
  let parsed;
  try { parsed = JSON.parse(blocks[0][1]); }
  catch { return undefined; }
  if (!parsed || !Array.isArray(parsed.files) || parsed.files.length === 0 || parsed.files.length > 8) {
    return undefined;
  }
  const seen = new Set();
  const files = [];
  for (const entry of parsed.files) {
    const name = String(entry?.name ?? "").trim();
    const type = String(entry?.type ?? "").trim().toLowerCase();
    const expectedType = name.toLowerCase().endsWith(".md")
      ? "markdown"
      : name.toLowerCase().endsWith(".zip") ? "zip" : "";
    const key = name.toLowerCase();
    if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,239}\.(?:md|zip)$/i.test(name)
      || name.includes("..") || !expectedType || type !== expectedType || seen.has(key)) {
      return undefined;
    }
    seen.add(key);
    files.push({ name, type });
  }
  let body = source
    .replace(blocks[0][0], " ")
    .replace(/:contentReference\[[^\]]*\]\{[^}]*\}/gi, " ");
  for (const file of files) {
    const escaped = file.name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    body = body.replace(new RegExp(escaped, "gi"), " ");
  }
  body = normalizeConversationVerificationText(body)
    .replace(/(?:\b(?:download|open file|document|file|zip archive)\b|下载)/gi, " ")
    // Removing a generated-file card can leave separators such as `|` or `｜`
    // on only one rendering of the same persisted turn. Manifest identity is
    // checked above, so compare the remaining answer body semantically.
    .replace(/[\p{P}\p{S}]+/gu, " ")
    .replace(/\s+/g, " ")
    .trim();
  return {
    identity: files.map((file) => `${file.name.toLowerCase()}:${file.type}`).sort().join("|"),
    body
  };
}

// ChatGPT may render a newly sent attachment-backed prompt as just its attachment
// chips while generation is underway.  That is a presentation limitation, not a
// second draft: the new user turn plus active generation is the durable send
// acknowledgement.  Keep this deliberately narrow and use it only immediately
// after our own send click; persisted-conversation verification remains strict.
function submittedTurnAcknowledgesPrompt(submitState, baseline, prompt) {
  if (persistedTaskUserTurnMatches(submitState?.userAnswer, prompt)) return true;
  const userCountIncreased = Number(submitState?.userCount ?? 0) > Number(baseline?.userCount ?? 0);
  const lastUserChanged = Boolean(submitState?.userAnswer)
    && submitState.userAnswer !== baseline?.userAnswer;
  const attachmentOnlyTurn = /\b(?:File|Zip Archive)\b/i.test(String(submitState?.userAnswer ?? ""));
  return Boolean((userCountIncreased || lastUserChanged) && submitState?.generating && attachmentOnlyTurn);
}

function persistedTaskUserTurnMatches(actualValue, expectedValue) {
  if (persistedConversationTextMatches(actualValue, expectedValue)) return true;
  const actualBinding = webAiTransportBindingIdentity(actualValue);
  const expectedBinding = webAiTransportBindingIdentity(expectedValue);
  return Boolean(actualBinding && expectedBinding && actualBinding === expectedBinding);
}

function persistedAssistantTurnTextMatches(actualValue, expectedValue) {
  if (persistedConversationTextMatches(actualValue, expectedValue)) return true;
  const actualArtifactAnswer = persistedGeneratedArtifactAnswer(actualValue);
  const expectedArtifactAnswer = persistedGeneratedArtifactAnswer(expectedValue);
  if (actualArtifactAnswer && expectedArtifactAnswer
    && actualArtifactAnswer.identity === expectedArtifactAnswer.identity
    && actualArtifactAnswer.body
    && actualArtifactAnswer.body === expectedArtifactAnswer.body) {
    return true;
  }
  const stripActivityDecoration = (value) => normalizeConversationVerificationText(value)
    .replace(/^Worked for\s+(?:(?:\d+)\s*[hms]\s*)+/i, "")
    .replace(/\s+Sources$/i, "")
    .trim();
  const actual = stripActivityDecoration(actualValue);
  const expected = stripActivityDecoration(expectedValue);
  const semanticBody = (value) => stripActivityDecoration(value)
    .replace(/\bCalled tool\b/gi, " ")
    .replace(/[\p{P}\p{S}]+/gu, " ")
    .replace(/\s+/g, " ")
    .trim();
  const actualSemantic = semanticBody(actual);
  const expectedSemantic = semanticBody(expected);
  if (expectedSemantic.length >= 32 && actualSemantic.includes(expectedSemantic)) return true;
  const shorter = Math.min(actual.length, expected.length);
  const longer = Math.max(actual.length, expected.length);
  if (longer === 0) return false;
  // Short but non-empty answers can be presented differently around generated-file cards after
  // reload. The caller only reaches this matcher for the exact bound assistant turn, so a stable
  // body prefix remains a stronger identity check than volatile card chrome.
  const shortPrefixLength = Math.min(160, shorter);
  if (shortPrefixLength >= 120
    && actual.slice(0, shortPrefixLength) === expected.slice(0, shortPrefixLength)) return true;
  if (shorter < 400) return false;
  // The exact persisted turn id plus a stable answer-body prefix is stronger evidence than
  // presentation-dependent length parity. Generated-file cards and activity decorations may be
  // inserted or removed on reload and can otherwise make the same answer look much shorter.
  const stablePrefixLength = Math.min(320, shorter);
  if (stablePrefixLength >= 240
    && actual.slice(0, stablePrefixLength) === expected.slice(0, stablePrefixLength)) return true;
  if (shorter / longer < 0.65) return false;
  // Completion controls, citation cards, and the collapsed Sources footer can change after reload.
  // For the exact persisted assistant turn, require a substantial identical answer body prefix and
  // comparable lengths rather than binding trust to that mutable presentation tail.
  const prefixLength = Math.min(1_200, Math.max(400, Math.floor(shorter / 4)));
  if (actual.slice(0, prefixLength) === expected.slice(0, prefixLength)) return true;

  // Generated-file cards and citation widgets can move across a reload, including ahead of the
  // answer's first paragraph. That changes the long literal prefix even though the same persisted
  // assistant turn and answer body are present. Compare several punctuation-insensitive body
  // anchors as a fallback; the caller additionally binds this check to the exact assistant turn id.
  const semanticShorter = Math.min(actualSemantic.length, expectedSemantic.length);
  const semanticLonger = Math.max(actualSemantic.length, expectedSemantic.length);
  if (semanticShorter < 400 || semanticLonger === 0 || semanticShorter / semanticLonger < 0.65) return false;
  const width = Math.min(96, Math.max(48, Math.floor(expectedSemantic.length / 80)));
  const positions = [0.12, 0.32, 0.52, 0.72, 0.88];
  const anchors = positions.map((fraction) => {
    const start = Math.min(
      Math.max(0, expectedSemantic.length - width),
      Math.floor((expectedSemantic.length - width) * fraction)
    );
    return expectedSemantic.slice(start, start + width);
  });
  return anchors.filter((anchor) => anchor.length >= 48 && actualSemantic.includes(anchor)).length >= 3;
}

function findConversationTaskTurn(turnsValue, expectedPrompt, expectedAnswer, preferredUserTurnId, preferredAssistantTurnId) {
  const turns = Array.isArray(turnsValue)
    ? turnsValue.filter((turn) => turn && (turn.role === "user" || turn.role === "assistant"))
    : [];
  const matchingUsers = turns
    .map((turn, index) => ({ turn, index }))
    .filter(({ turn }) => turn.role === "user" && persistedTaskUserTurnMatches(turn.text, expectedPrompt));
  const preferredUser = matchingUsers.find(({ turn }) => preferredUserTurnId && turn.turnId === preferredUserTurnId);
  const user = preferredUser ?? matchingUsers.at(-1);
  if (!user) return undefined;

  const nextUserIndex = turns.findIndex((turn, index) => index > user.index && turn.role === "user");
  const pairEnd = nextUserIndex === -1 ? turns.length : nextUserIndex;
  const assistantCandidates = turns
    .map((turn, index) => ({ turn, index }))
    .filter(({ turn, index }) => index > user.index && index < pairEnd && turn.role === "assistant");
  const answerMatches = ({ turn }) => expectedAnswer === undefined
    || persistedConversationTextMatches(turn.text, expectedAnswer)
    || (
      preferredAssistantTurnId
      && turn.turnId === preferredAssistantTurnId
      && persistedAssistantTurnTextMatches(turn.text, expectedAnswer)
    );
  const preferredAssistant = assistantCandidates.find(({ turn }) =>
    preferredAssistantTurnId && turn.turnId === preferredAssistantTurnId && answerMatches({ turn }));
  const assistant = preferredAssistant ?? assistantCandidates.find(answerMatches);
  if (!assistant) return { user: user.turn, userIndex: user.index };
  return {
    user: user.turn,
    assistant: assistant.turn,
    userIndex: user.index,
    assistantIndex: assistant.index,
    laterTurnCount: Math.max(0, turns.length - assistant.index - 1)
  };
}

async function verifyPersistedConversation(
  target,
  conversationUrl,
  expectedPrompt,
  expectedAnswer,
  expectedUserTurnId,
  expectedAssistantTurnId
) {
  const expectedUrl = canonicalConversationUrl(conversationUrl);
  if (!expectedUrl) {
    throw new BridgeExecutionError("conversation-persistence-reject", "Cannot verify an invalid conversation URL.", true);
  }
  let state;
  let lastEvaluationError;
  let lastNavigationError;
  for (let navigationAttempt = 1; navigationAttempt <= CONVERSATION_REOPEN_MAX_ATTEMPTS; navigationAttempt += 1) {
    try {
      // Reloading the current tab is insufficient here: ChatGPT can redirect a
      // completed /c/ URL to the home page, after which a plain reload only keeps
      // refreshing the wrong page. Explicitly reopen the task-bound canonical
      // URL, then verify that exact conversation without touching the composer.
      bridgeLastActivity = `Reopening persisted conversation ${expectedUrl} (attempt ${navigationAttempt}/${CONVERSATION_REOPEN_MAX_ATTEMPTS})`;
      await chrome.tabs.update(target.tabId, { url: expectedUrl, active: true });
      await waitForTabReady(target.tabId, 15_000);
      lastNavigationError = undefined;
    } catch (error) {
      lastNavigationError = error instanceof Error ? error.message : String(error);
      continue;
    }
    const deadline = Date.now() + CONVERSATION_REOPEN_ATTEMPT_TIMEOUT_MS;
    while (Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 500));
      try {
        state = await evaluate(target, ANSWER_STATE_PROBE);
        lastEvaluationError = undefined;
      } catch (error) {
        lastEvaluationError = error instanceof Error ? error.message : String(error);
        continue;
      }
      const actualUrl = canonicalConversationUrl(state?.url);
      const pair = findConversationTaskTurn(
        state?.conversationTurns,
        expectedPrompt,
        expectedAnswer,
        expectedUserTurnId,
        expectedAssistantTurnId
      );
      if (actualUrl === expectedUrl && pair?.assistant) {
        return {
          verified: true,
          label: pair.laterTurnCount > 0
            ? `conversation-reopened-with-matching-task-turns-and-${pair.laterTurnCount}-later-turns`
            : "conversation-reopened-with-matching-task-turns",
          state,
          pair
        };
      }
      // ChatGPT can normalize the completed assistant rendering after reopen
      // (notably generated-file cards and whitespace), while preserving the
      // exact bound user/assistant turn IDs on the same canonical URL.  That is
      // not a conversation misbinding.  Keep the pair bound and let the caller
      // apply the strict Pro/Thinking provenance gate.
      const boundPair = findConversationTaskTurn(
        state?.conversationTurns,
        expectedPrompt,
        undefined,
        expectedUserTurnId,
        expectedAssistantTurnId
      );
      if (actualUrl === expectedUrl && boundPair?.assistant) {
        return {
          verified: false,
          label: "conversation-reopened-with-bound-task-turns-answer-normalization-drift",
          state,
          pair: boundPair
        };
      }
    }
  }
  // The answer and assistant turn were already bound before this read-only
  // verification began. Preserve that result after bounded explicit reopens,
  // but label it narrowly so the runner can require post-submit evidence and,
  // for investigate tasks, a locally staged verified report.
  if (expectedUserTurnId && expectedAssistantTurnId) {
    return {
      verified: false,
      label: CONVERSATION_REOPEN_EXHAUSTED_LABEL,
      state,
      pair: undefined
    };
  }
  throw new BridgeExecutionError(
    "conversation-persistence-reject",
    "Reopened ChatGPT conversation did not preserve the submitted prompt and recovered answer: " + JSON.stringify({
      expectedUrl,
      actualUrl: canonicalConversationUrl(state?.url),
      navigationAttempts: CONVERSATION_REOPEN_MAX_ATTEMPTS,
      userCount: state?.userCount,
      assistantCount: state?.assistantCount,
      promptVerified: Boolean(findConversationTaskTurn(state?.conversationTurns, expectedPrompt, undefined, expectedUserTurnId)),
      answerVerified: Boolean(findConversationTaskTurn(
        state?.conversationTurns,
        expectedPrompt,
        expectedAnswer,
        expectedUserTurnId,
        expectedAssistantTurnId
      )?.assistant),
      expectedUserTurnId,
      expectedAssistantTurnId,
      actualPromptLength: normalizeConversationVerificationText(state?.userAnswer).length,
      expectedPromptLength: normalizeConversationVerificationText(expectedPrompt).length,
      lastUser: normalizeConversationVerificationText(state?.userAnswer).slice(0, 240),
      lastUserTail: normalizeConversationVerificationText(state?.userAnswer).slice(-240),
      expectedPromptTail: normalizeConversationVerificationText(expectedPrompt).slice(-240),
      lastAssistant: normalizeConversationVerificationText(state?.assistantAnswer || state?.answer).slice(0, 240),
      lastEvaluationError,
      lastNavigationError
    }),
    true
  );
}

async function reloadConversationAnswerState(target, expectedPrompt, expectedUserTurnId) {
  await chrome.debugger.sendCommand(target, "Page.reload", { ignoreCache: false });
  const deadline = Date.now() + 30_000;
  let state;
  let lastError;
  while (Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 500));
    try {
      state = await evaluate(target, ANSWER_STATE_PROBE, 30_000, "reloaded answer-state probe");
      lastError = undefined;
    } catch (error) {
      lastError = error instanceof Error ? error.message : String(error);
      continue;
    }
    const promptPair = findConversationTaskTurn(
      state?.conversationTurns,
      expectedPrompt,
      undefined,
      expectedUserTurnId
    );
    if (promptPair?.user && (promptPair.assistant || state?.generating)) return state;
  }
  if (lastError) bridgeLastError = `Reloaded answer-state probe remained unavailable: ${lastError}`;
  return state;
}

async function waitForCanonicalTaskConversation(
  target,
  expectedPrompt,
  expectedUserTurnId,
  timeoutMilliseconds = 45_000,
  allowLiveProjectRoot = false
) {
  const deadline = Date.now() + timeoutMilliseconds;
  let lastState;
  while (Date.now() < deadline) {
    lastState = await evaluate(target, ANSWER_STATE_PROBE);
    const conversationUrl = canonicalConversationUrl(lastState?.url);
    const pair = findConversationTaskTurn(
      lastState?.conversationTurns,
      expectedPrompt,
      undefined,
      expectedUserTurnId
    );
    // Immediately after an attachment-backed send, ChatGPT can navigate to its
    // canonical /c/ URL while still rendering the user turn as attachment chips.
    // The turn ID was captured from this task-owned tab at submit confirmation,
    // so it is sufficient to bind the conversation for monitoring.  Do not use
    // this narrow hydration exception as final evidence: completed-answer
    // persistence below still requires the full prompt/answer pair.
    const submittedTurnStillVisible = Boolean(expectedUserTurnId)
      && lastState?.lastUserTurnId === expectedUserTurnId;
    if (conversationUrl && (pair?.user || submittedTurnStillVisible)) {
      return { conversationUrl, state: lastState };
    }
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  const pendingPair = findConversationTaskTurn(
    lastState?.conversationTurns,
    expectedPrompt,
    undefined,
    expectedUserTurnId
  );
  const submittedTurnStillVisible = Boolean(expectedUserTurnId)
    && lastState?.lastUserTurnId === expectedUserTurnId;
  if (allowLiveProjectRoot
      && (pendingPair?.user || submittedTurnStillVisible)
      && (lastState?.generating || pendingPair?.assistant)) {
    return { conversationUrl: "", state: lastState, canonicalPending: true };
  }
  throw new BridgeExecutionError(
    "conversation-identity-unresolved",
    "The submitted task never acquired a canonical conversation URL with its own user turn: " + JSON.stringify({
      url: lastState?.url,
      lastUserTurnId: lastState?.lastUserTurnId
    }),
    true
  );
}

async function restoreBoundTaskConversation(tabId, target, conversationUrl) {
  const current = await chrome.tabs.get(tabId).catch(() => undefined);
  const actual = canonicalConversationUrl(current?.url ?? "");
  if (actual === conversationUrl) return false;
  bridgeLastActivity = `Restoring task-bound conversation ${conversationUrl} after unexpected navigation to ${actual ?? current?.url ?? "an unknown page"}`;
  await chrome.tabs.update(tabId, { url: conversationUrl, active: true });
  await waitForTabReady(tabId);
  await withOperationTimeout(evaluate(target, ANSWER_STATE_PROBE), 10_000, "restored task conversation probe");
  return true;
}

async function stopBoundGenerationIfPresent(target, conversationUrl) {
  if (!conversationUrl) return false;
  const state = await evaluate(target, ANSWER_STATE_PROBE).catch(() => undefined);
  if (canonicalConversationUrl(state?.url) !== conversationUrl) return false;
  return stopOwnedGenerationIfPresent(target);
}

function chatGptResponseAlertError(alert, submitted = true) {
  const message = String(alert ?? "").trim();
  const rateLimited = Boolean(chatGptAccountRateLimitMessage(message));
  return new BridgeExecutionError(
    rateLimited ? "account-rate-limited" : "chatgpt-response-error",
    message,
    submitted
  );
}

function verifiedConversationError(kind, message, conversationUrl, conversationTitle, verification) {
  const error = new BridgeExecutionError(kind, message, true);
  error.conversationUrl = conversationUrl;
  error.conversationTitle = conversationTitle;
  error.conversationVerified = Boolean(verification?.verified);
  error.conversationVerificationLabel = verification?.label;
  return error;
}

async function stopOwnedGenerationIfPresent(target) {
  const stopped = await evaluate(target, `(() => {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
    };
    const button = Array.from(document.querySelectorAll('button')).filter(visible).find((entry) => {
      const signal = [entry.getAttribute('data-testid'), entry.getAttribute('aria-label'), entry.getAttribute('title')]
        .filter(Boolean).join(' ');
      return /(?:^|[-_\\s])stop(?:[-_\\s]|$)|stop generating|stop streaming|停止生成|停止响应|中止生成/i.test(signal);
    });
    if (!button) return false;
    button.click();
    return true;
  })()`);
  if (stopped) await new Promise((resolve) => setTimeout(resolve, 2_000));
  return Boolean(stopped);
}

function automaticTaskActivityRequirement(task) {
  if (task?.routeDiagnostic === true) return "not-required";
  if (task?.activityRequirement === "not-required") return "not-required";
  // Route policy is deliberately literal: without the Activity flyout text
  // `Pro thinking`, this client treats the turn as mini-routed. This applies
  // to a direct Extra High request as well as a strict-Pro root, so a generic
  // `Worked for ...` duration cannot silently validate the wrong route.
  if (task?.modelProfile === "chatgpt-thinking-max" || task?.activityRequirement === "thinking-evidence") {
    return "thinking-evidence";
  }
  return "pro-thinking";
}

let lastArtifactCaptureDiagnostic = null;

function isTaskBoundInterpreterDownloadUrl(rawUrl, reportName) {
  try {
    const url = new URL(String(rawUrl ?? ""));
    const sandboxPath = url.searchParams.get("sandbox_path") ?? "";
    return url.protocol === "https:"
      && (url.hostname === "chatgpt.com" || url.hostname === "www.chatgpt.com")
      && /^\/backend-api\/conversation\/[A-Za-z0-9-]+\/interpreter\/download$/.test(url.pathname)
      && sandboxPath === `/mnt/data/${reportName}`;
  } catch {
    return false;
  }
}

function isTrustedGeneratedDownloadUrl(rawUrl, reportName) {
  if (isTaskBoundInterpreterDownloadUrl(rawUrl, reportName)) return true;
  try {
    const url = new URL(String(rawUrl ?? ""));
    const trustedTemporaryHost = url.hostname === "files.oaiusercontent.com"
      || url.hostname.endsWith(".files.oaiusercontent.com")
      || /^sdmnt[a-z0-9-]*\.oaiusercontent\.com$/i.test(url.hostname);
    const trustedChatGptFile = (url.hostname === "chatgpt.com" || url.hostname === "www.chatgpt.com")
      && /^\/backend-api\/(?:files|estuary\/content)(?:\/|$)/.test(url.pathname);
    return url.protocol === "https:" && (trustedTemporaryHost || trustedChatGptFile);
  } catch {
    return false;
  }
}

function isPreviewGeneratedContentUrl(rawUrl) {
  try {
    const url = new URL(String(rawUrl ?? ""));
    return url.protocol === "https:"
      && /^sdmnt[a-z0-9-]*\.oaiusercontent\.com$/i.test(url.hostname)
      && /^\/files\/[A-Za-z0-9-]+\/raw$/.test(url.pathname);
  } catch {
    return false;
  }
}

function isPreviewFileContentUrl(rawUrl) {
  try {
    const url = new URL(String(rawUrl ?? ""));
    return url.protocol === "https:"
      && (url.hostname === "chatgpt.com" || url.hostname === "www.chatgpt.com")
      && /^\/backend-api\/files\/file_[A-Za-z0-9]+\/simple$/.test(url.pathname);
  } catch {
    return false;
  }
}

async function captureTaskBoundInterpreterDownload(target, task, reportName, assistantTurnId, timeoutMs = 180_000) {
  const downloadDir = String(task?.reportDownloadDir ?? "").trim();
  if (!downloadDir) {
    lastArtifactCaptureDiagnostic = { downloadBehavior: "unavailable", reason: "task-download-dir-missing" };
    return null;
  }
  lastArtifactCaptureDiagnostic = null;
  const observed = [];
  const headersByRequestId = new Map();
  let downloadUiGuarded = false;
  let downloadBehaviorMethod = "";
  let previewProbe = null;
  let previewDiscoveryActive = false;
  let capturedRequest = null;
  let resolveCapturedRequest;
  const requestCaptured = new Promise((resolve) => { resolveCapturedRequest = resolve; });
  let activeDownload = null;
  let resolveCompleted;
  const completed = new Promise((resolve) => { resolveCompleted = resolve; });
  const observe = (rawUrl, phase) => {
    try {
      const url = new URL(String(rawUrl ?? ""));
      const redacted = `${url.origin}${url.pathname}`;
      if (!observed.some((entry) => entry.url === redacted && entry.phase === phase)) {
        observed.push({ phase, url: redacted });
      }
    } catch {}
  };
  const onBeforeRequest = (details) => {
    if (details?.tabId === target.tabId) observe(details.url, "before-request");
  };
  const onBeforeSendHeaders = (details) => {
    if (details?.tabId !== target.tabId) return;
    const allowed = new Set(["accept", "authorization", "cookie", "oai-device-id", "referer", "user-agent", "x-csrf-token"]);
    const capturedHeaders = {};
    for (const header of details.requestHeaders ?? []) {
      const name = String(header?.name ?? "").toLowerCase();
      if (!allowed.has(name) || typeof header?.value !== "string") continue;
      capturedHeaders[name] = header.value;
    }
    headersByRequestId.set(details.requestId, capturedHeaders);
  };
  const onHeadersReceived = (details) => {
    if (details?.tabId !== target.tabId) return;
    observe(details.url, `headers-received-${Number(details.statusCode ?? 0) || "unknown"}`);
    const attachment = Array.from(details.responseHeaders ?? []).some((header) =>
      String(header?.name ?? "").toLowerCase() === "content-disposition"
      && /attachment/i.test(String(header?.value ?? ""))
    );
    const exactInterpreterDownload = isTaskBoundInterpreterDownloadUrl(details.url, reportName);
    const previewFileContent = previewDiscoveryActive && isPreviewFileContentUrl(details.url);
    const previewGeneratedContent = previewDiscoveryActive && isPreviewGeneratedContentUrl(details.url);
    const successfulResponse = Number(details.statusCode ?? 0) > 0
      && Number(details.statusCode ?? 0) < 400;
    if (successfulResponse
      && (attachment || exactInterpreterDownload || previewFileContent || previewGeneratedContent)
      && isTrustedGeneratedDownloadUrl(details.url, reportName)) {
      capturedRequest = { url: details.url, headers: headersByRequestId.get(details.requestId) ?? {} };
      resolveCapturedRequest(capturedRequest);
    }
  };
  const onDebuggerEvent = (source, method, params) => {
    if (source?.tabId !== target.tabId) return;
    if (method === "Browser.downloadWillBegin"
      && !activeDownload
      && isTrustedGeneratedDownloadUrl(params?.url, reportName)) {
      activeDownload = {
        guid: String(params.guid ?? ""),
        url: String(params.url ?? ""),
        suggestedFilename: String(params.suggestedFilename ?? "")
      };
      observe(params.url, "download-will-begin");
      return;
    }
    if (method === "Browser.downloadProgress"
      && activeDownload?.guid
      && params?.guid === activeDownload.guid) {
      if (params.state === "completed") {
        const root = downloadDir.replace(/[\\/]+$/, "");
        resolveCompleted({
          reportPath: `${root}\\${activeDownload.guid}`,
          url: activeDownload.url,
          suggestedFilename: activeDownload.suggestedFilename
        });
      } else if (params.state === "canceled") {
        resolveCompleted(null);
      }
    }
  };
  chrome.webRequest.onBeforeRequest.addListener(onBeforeRequest, {
    urls: ["https://chatgpt.com/*", "https://www.chatgpt.com/*", "https://*.oaiusercontent.com/*"],
    tabId: target.tabId
  });
  chrome.webRequest.onBeforeSendHeaders.addListener(onBeforeSendHeaders, {
    urls: ["https://chatgpt.com/*", "https://www.chatgpt.com/*", "https://*.oaiusercontent.com/*"],
    tabId: target.tabId
  }, ["requestHeaders", "extraHeaders"]);
  chrome.webRequest.onHeadersReceived.addListener(onHeadersReceived, {
    urls: ["https://chatgpt.com/*", "https://www.chatgpt.com/*", "https://*.oaiusercontent.com/*"],
    tabId: target.tabId
  }, ["responseHeaders"]);
  chrome.debugger.onEvent.addListener(onDebuggerEvent);
  try {
    // The interpreter endpoint is deterministic for a conversation and sandbox basename. Issue a
    // credentialed fetch from the signed-in page, cancel its body after headers, and let the native
    // host perform the full task-bound download into D-drive staging. A fetch response never opens
    // Chrome's native Save As dialog and remains usable when Chrome blocks download-behavior CDP.
    const directFetch = await evaluate(target, `(() => {
      const reportName = ${JSON.stringify(reportName)};
      const match = location.pathname.match(/^\\/c\\/([A-Za-z0-9-]+)(?:\\/|$)/);
      if (!match) return { started: false, reason: 'conversation-id-missing' };
      const url = new URL('/backend-api/conversation/' + match[1] + '/interpreter/download', location.origin);
      url.searchParams.set('sandbox_path', '/mnt/data/' + reportName);
      const controller = new AbortController();
      fetch(url.href, { credentials: 'include', signal: controller.signal })
        .then((response) => {
          try { response.body?.cancel(); } catch {}
          controller.abort();
        })
        .catch(() => {});
      return { started: true, url: url.href };
    })()`);
    if (directFetch?.started) {
      const directRequest = await Promise.race([
        requestCaptured,
        new Promise((resolve) => setTimeout(() => resolve(null), Math.min(timeoutMs, 30_000)))
      ]);
      if (directRequest) {
        downloadBehaviorMethod = "authenticated-fetch";
        return directRequest;
      }
    }

    // The current ChatGPT UI may address generated files through a message/file pointer rather
    // than the legacy deterministic interpreter endpoint. Opening the preview is safe and does not
    // start a browser download. Inventory its visible controls so the recovery path can use the
    // actual file URL instead of guessing or clicking a Save As-producing control.
    previewDiscoveryActive = true;
    const previewOpened = await evaluate(target, `(() => {
      const reportName = ${JSON.stringify(reportName)};
      const turnId = ${JSON.stringify(String(assistantTurnId ?? ""))};
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const turn = Array.from(document.querySelectorAll('[data-testid^="conversation-turn-"]'))
        .find((entry) => turnId && entry.getAttribute('data-testid') === turnId);
      const scope = turn ?? Array.from(document.querySelectorAll('[data-message-author-role="assistant"]')).at(-1);
      const normalizedReportName = reportName.toLowerCase();
      const exact = Array.from(scope?.querySelectorAll('button, [role="button"], a[href]') ?? [])
        .filter(visible)
        .find((entry) => [entry.textContent, entry.getAttribute('aria-label'), entry.getAttribute('title')]
          .some((signal) => {
            const normalizedSignal = String(signal ?? '').trim().toLowerCase();
            return normalizedSignal === normalizedReportName
              || normalizedSignal === 'download ' + normalizedReportName
              || normalizedSignal === 'download the completed ' + normalizedReportName
              || normalizedSignal === '下载 ' + normalizedReportName;
          }));
      if (!exact) return { opened: false, reason: 'artifact-control-missing' };
      const reactKey = Object.keys(exact).find((key) => key.startsWith('__reactProps$')) ?? '';
      const reactProps = reactKey ? exact[reactKey] : null;
      const onClickSource = typeof reactProps?.onClick === 'function' ? String(reactProps.onClick) : '';
      if (/action\s*:/.test(onClickSource) && /preview/.test(onClickSource)) {
        reactProps.onClick();
        return { opened: true, invoked: 'react-preview-onClick' };
      }
      if (exact.matches?.('button.behavior-btn')) {
        exact.click();
        return { opened: true, invoked: 'behavior-button-dom-click' };
      }
      if (typeof reactProps?.onClick === 'function') {
        reactProps.onClick();
        return { opened: true, invoked: 'react-onClick' };
      }
      return { opened: false, reason: 'artifact-control-not-preview-safe' };
    })()`);
    if (previewOpened?.opened) await new Promise((resolve) => setTimeout(resolve, 1_500));
    // Preview hydration can issue its authenticated file request after the React click returns.
    // Do not fall through to a second, less-specific download click while that request is still
    // arriving: recent ChatGPT file previews commonly load after the initial 1.5s paint delay.
    if (previewOpened?.opened && !capturedRequest) {
      const previewRequest = await Promise.race([
        requestCaptured,
        new Promise((resolve) => setTimeout(() => resolve(null), 12_000))
      ]);
      if (previewRequest) capturedRequest = previewRequest;
    }
    previewProbe = await evaluate(target, `(() => {
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const dialogs = Array.from(document.querySelectorAll('[role="dialog"], [data-radix-portal]')).filter(visible);
      const controls = Array.from(document.querySelectorAll('button, [role="button"], a[href]'))
        .filter(visible)
        .map((entry) => {
          const reactKey = Object.keys(entry).find((key) => key.startsWith('__reactProps$')) ?? '';
          const reactProps = reactKey ? entry[reactKey] : null;
          const primitiveProps = {};
          for (const [key, value] of Object.entries(reactProps ?? {})) {
            if (typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean') {
              primitiveProps[key] = String(value).slice(0, 300);
            }
          }
          return {
            tag: entry.tagName,
            text: String(entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
            ariaLabel: String(entry.getAttribute('aria-label') ?? '').slice(0, 160),
            title: String(entry.getAttribute('title') ?? '').slice(0, 160),
            href: entry instanceof HTMLAnchorElement ? String(entry.href ?? '').slice(0, 1000) : '',
            download: String(entry.getAttribute('download') ?? '').slice(0, 160),
            testId: String(entry.getAttribute('data-testid') ?? '').slice(0, 160),
            primitiveProps,
            onClick: typeof reactProps?.onClick === 'function' ? String(reactProps.onClick).slice(0, 1000) : ''
          };
        })
        .filter((entry) => /download|integration\\.md|save|下载|保存/i.test(
          [entry.text, entry.ariaLabel, entry.title, entry.download, entry.testId].join(' ')
        ))
        .slice(0, 20);
      return { locationHref: location.href, visibleDialogCount: dialogs.length, controls };
    })()`);
    previewProbe = { previewOpened, ...previewProbe };
    if (capturedRequest) {
      try {
        const simpleUrl = new URL(capturedRequest.url);
        const fileMatch = simpleUrl.pathname.match(/^\/backend-api\/files\/(file_[A-Za-z0-9]+)\/simple$/);
        const conversationMatch = new URL(directFetch?.url ?? "").pathname
          .match(/^\/backend-api\/conversation\/([A-Za-z0-9-]+)\/interpreter\/download$/);
        if (fileMatch && conversationMatch) {
          const linkUrl = new URL(`/backend-api/files/download/${fileMatch[1]}`, simpleUrl.origin);
          linkUrl.searchParams.set("conversation_id", conversationMatch[1]);
          linkUrl.searchParams.set("download_intent", "true");
          capturedRequest = { ...capturedRequest, url: linkUrl.href };
          previewProbe.downloadLinkEndpoint = `${linkUrl.origin}${linkUrl.pathname}`;
        }
      } catch {}
      downloadBehaviorMethod = "preview-file-fetch";
      return capturedRequest;
    }

    // Provoke the exact task-bound request without ever allowing Chrome to save it. Some Chrome
    // builds still honor the user's global "ask where to save" preference despite allowAndName,
    // which leaks a native Save As dialog. `deny` keeps the browser silent while webRequest captures
    // the authenticated URL/headers for the native host to download and verify independently.
    try {
      await chrome.debugger.sendCommand(target, "Browser.setDownloadBehavior", {
        behavior: "deny",
        eventsEnabled: true
      });
      downloadUiGuarded = true;
      downloadBehaviorMethod = "BrowserDeny";
    } catch (error) {
      try {
        await chrome.debugger.sendCommand(target, "Page.setDownloadBehavior", {
          behavior: "deny"
        });
        downloadUiGuarded = true;
        downloadBehaviorMethod = "PageDeny";
      } catch (fallbackError) {
        lastArtifactCaptureDiagnostic = {
          observed: [],
          previewProbe,
          downloadBehavior: error instanceof Error ? error.message : String(error),
          fallbackDownloadBehavior: fallbackError instanceof Error
            ? fallbackError.message
            : String(fallbackError)
        };
        return null;
      }
    }
    const invoked = await evaluate(target, `(() => {
      const reportName = ${JSON.stringify(reportName)};
      const turnId = ${JSON.stringify(String(assistantTurnId ?? ""))};
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const dialogs = Array.from(document.querySelectorAll('[role="dialog"], [data-radix-portal]')).filter(visible);
      const turn = Array.from(document.querySelectorAll('[data-testid^="conversation-turn-"]'))
        .find((entry) => turnId && entry.getAttribute('data-testid') === turnId);
      const scopes = [turn, dialogs.at(-1), document].filter(Boolean);
      const normalizedName = reportName.toLowerCase();
      // Newer ChatGPT renders the completed artifact as an unlabeled action icon.
      // It is only safe to use such a generic control when it is inside the exact
      // task-bound assistant turn and that turn itself names the required artifact.
      const turnMentionsReport = String(turn?.textContent ?? '').toLowerCase().includes(normalizedName);
      let exact = null;
      for (const scope of scopes) {
        const controls = Array.from(scope.querySelectorAll('button, [role="button"], a[href]')).filter(visible);
        exact = controls.find((entry) => {
          const signal = [entry.textContent, entry.getAttribute('aria-label'), entry.getAttribute('title')]
            .filter(Boolean).join(' ').toLowerCase();
          return signal.includes('download') && signal.includes(normalizedName);
        });
        if (!exact && scope === turn && turnMentionsReport) {
          exact = controls.find((entry) => /download|下载/.test([
            entry.textContent,
            entry.getAttribute('aria-label'),
            entry.getAttribute('title'),
            entry.getAttribute('data-testid')
          ].filter(Boolean).join(' ').toLowerCase()));
        }
        if (exact) break;
      }
      if (!exact) return null;
      const reactKey = Object.keys(exact).find((key) => key.startsWith('__reactProps$')) ?? '';
      const reactProps = reactKey ? exact[reactKey] : null;
      if (typeof reactProps?.onClick === 'function') {
        reactProps.onClick();
        return { invoked: 'react-onClick' };
      }
      exact.click();
      return { invoked: 'dom-click' };
    })()`);
    if (!invoked?.invoked) return "";
    const localResult = await Promise.race([
      requestCaptured,
      new Promise((resolve) => setTimeout(() => resolve(null), Math.min(timeoutMs, 30_000)))
    ]);
    return localResult ?? capturedRequest;
  } finally {
    chrome.webRequest.onBeforeRequest.removeListener(onBeforeRequest);
    chrome.webRequest.onBeforeSendHeaders.removeListener(onBeforeSendHeaders);
    chrome.webRequest.onHeadersReceived.removeListener(onHeadersReceived);
    chrome.debugger.onEvent.removeListener(onDebuggerEvent);
    if (downloadUiGuarded) {
      if (downloadBehaviorMethod === "BrowserDeny") {
        await chrome.debugger.sendCommand(target, "Browser.setDownloadBehavior", {
          behavior: "default",
          eventsEnabled: false
        }).catch(() => {});
      } else {
        await chrome.debugger.sendCommand(target, "Page.setDownloadBehavior", {
          behavior: "default"
        }).catch(() => {});
      }
    }
    const setupFailure = !downloadUiGuarded && lastArtifactCaptureDiagnostic
      ? lastArtifactCaptureDiagnostic
      : {};
    lastArtifactCaptureDiagnostic = {
      ...setupFailure,
      observed: observed.slice(-12),
      downloadBehavior: downloadBehaviorMethod === "authenticated-fetch"
        || downloadBehaviorMethod === "preview-file-fetch"
        ? downloadBehaviorMethod
        : downloadUiGuarded
          ? `${downloadBehaviorMethod === "BrowserDeny" ? "browser-deny" : "page-deny"}-then-default`
          : setupFailure.downloadBehavior ?? "unavailable",
      activeDownload
    };
  }
}

async function captureInvestigateReport(target, task, assistantTurnId) {
  if (task?.intent !== "investigate") return undefined;
  const reportName = String(task.requiredReportName ?? "").trim();
  if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,239}\.(?:md|zip)$/i.test(reportName) || reportName.includes("..")) {
    return { artifactStatus: "unavailable", artifactWarning: "Investigate task omitted its safe artifact basename." };
  }
  try {
    const controlResult = await evaluate(target, `(() => {
      const reportName = ${JSON.stringify(reportName)};
      const turnId = ${JSON.stringify(String(assistantTurnId ?? ""))};
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
      };
      const turn = Array.from(document.querySelectorAll('[data-testid^="conversation-turn-"]'))
        .find((entry) => turnId && entry.getAttribute('data-testid') === turnId);
      const scope = turn ?? Array.from(document.querySelectorAll('[data-message-author-role="assistant"]')).at(-1);
      if (!scope) return { clicked: false, reason: 'assistant-turn-missing' };
      // Current ChatGPT artifact links can be rendered as a plain button whose
      // visible label carries the filename (rather than an anchor or the older
      // behavior-btn).  Include visible buttons, then still require the exact
      // task-bound basename below before any download path is activated.
      const candidates = Array.from(scope.querySelectorAll('a[download], a[href], button, [data-testid*="download"]'))
        .filter(visible);
      const normalizedName = reportName.toLowerCase();
      const exact = candidates.find((entry) => [
        entry.textContent,
        entry.getAttribute('download'),
        entry.getAttribute('aria-label'),
        entry.getAttribute('title'),
        entry.getAttribute('href')
      ].filter(Boolean).join(' ').toLowerCase().includes(normalizedName));
      const assistantMentionsReport = String(scope.textContent ?? '').toLowerCase().includes(normalizedName);
      const genericDownload = !exact && assistantMentionsReport
        ? candidates.find((entry) => /download|下载/.test([
            entry.textContent,
            entry.getAttribute('aria-label'),
            entry.getAttribute('title'),
            entry.getAttribute('data-testid')
          ].filter(Boolean).join(' ').toLowerCase()))
        : null;
      const selected = exact ?? genericDownload;
      if (!selected) return { found: false, reason: 'report-control-missing', controls: candidates.length };
      selected.scrollIntoView?.({ block: 'center', inline: 'nearest' });
      const anchor = selected.matches?.('a[href]') ? selected : selected.closest?.('a[href]');
      const href = anchor?.href ?? '';
      const rawHref = anchor?.getAttribute?.('href') ?? '';
      if (href.startsWith('https://') || href.startsWith('http://')) {
        return { found: true, href, tag: selected.tagName, text: String(selected.textContent ?? '').trim().slice(0, 160) };
      }
      if (rawHref.startsWith('sandbox:/mnt/data/')) {
        const sandboxPath = rawHref.slice('sandbox:'.length);
        const conversationId = location.pathname.match(
          /^(?:\\/c|\\/g\\/g-p-[A-Za-z0-9_-]+\\/c)\\/([A-Za-z0-9-]+)(?:\\/|$)/
        )?.[1] ?? '';
        const messageNode = scope.matches?.('[data-message-id]') ? scope : scope.querySelector?.('[data-message-id]');
        const messageId = messageNode?.getAttribute?.('data-message-id') ?? '';
        if (conversationId && messageId && /^\\/mnt\\/data\\/[A-Za-z0-9][A-Za-z0-9._-]{0,239}$/.test(sandboxPath)) {
          const download = new URL('/backend-api/conversation/' + encodeURIComponent(conversationId) + '/interpreter/download', location.origin);
          download.searchParams.set('message_id', messageId);
          download.searchParams.set('sandbox_path', sandboxPath);
          return { found: true, href: download.href, tag: selected.tagName, text: String(selected.textContent ?? '').trim().slice(0, 160) };
        }
        return { found: true, reason: 'sandbox-download-identity-missing', rawHref, conversationId, messageId, tag: selected.tagName };
      }
      const previewOnly = selected.matches?.('button.behavior-btn') || /file|artifact|sandbox/i.test(String(selected.getAttribute?.('data-testid') ?? ''));
      if (!previewOnly) {
        return { found: true, reason: 'download-url-missing', rawHref, tag: selected.tagName, text: String(selected.textContent ?? '').trim().slice(0, 160) };
      }
      const reactKey = Object.keys(selected).find((key) => key.startsWith('__reactProps$')) ?? '';
      const reactProps = reactKey ? selected[reactKey] : null;
      const primitiveProps = {};
      for (const [key, value] of Object.entries(reactProps ?? {})) {
        if (typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean') {
          primitiveProps[key] = String(value).slice(0, 300);
        }
      }
      return {
        found: true,
        nativeCaptureRequired: true,
        tag: selected.tagName,
        className: String(selected.className ?? '').slice(0, 300),
        text: String(selected.textContent ?? '').trim().slice(0, 160),
        attributes: Array.from(selected.attributes ?? []).map((entry) => [entry.name, entry.value]).slice(0, 20),
        primitiveProps,
        onClick: typeof reactProps?.onClick === 'function' ? String(reactProps.onClick).slice(0, 1000) : ''
      };
    })()`);
    if (!controlResult?.found) {
      return {
        artifactStatus: "unavailable",
        artifactWarning: `The completed Pro turn did not expose a download control for ${reportName}: ${JSON.stringify(controlResult)}`
      };
    }
    // Invoke the exact control while Browser.setDownloadBehavior points at a task-bound
    // D-drive staging directory. A direct href remains a fallback for signed URLs.
    let downloadRequest = await captureTaskBoundInterpreterDownload(
      target,
      task,
      reportName,
      assistantTurnId
    );
    if (!downloadRequest && typeof controlResult.href === "string" && controlResult.href) {
      downloadRequest = { url: controlResult.href, headers: {} };
    }
    if (downloadRequest?.url) {
      const normalizedFileDownloadUrl = await evaluate(target, `(() => {
        try {
          const candidate = new URL(${JSON.stringify(String(downloadRequest.url))}, location.origin);
          const fileMatch = candidate.pathname.match(/^\\/backend-api\\/files\\/(file_[A-Za-z0-9]+)(?:\\/simple)?$/);
          const conversationId = location.pathname.match(
            /^(?:\\/c|\\/g\\/g-p-[A-Za-z0-9_-]+\\/c)\\/([A-Za-z0-9-]+)(?:\\/|$)/
          )?.[1] ?? '';
          if (!fileMatch || !conversationId) return '';
          const download = new URL('/backend-api/files/download/' + fileMatch[1], candidate.origin);
          download.searchParams.set('conversation_id', conversationId);
          download.searchParams.set('download_intent', 'true');
          return download.href;
        } catch {
          return '';
        }
      })()`).catch(() => "");
      if (normalizedFileDownloadUrl) {
        downloadRequest = { ...downloadRequest, url: normalizedFileDownloadUrl };
      }
    }
    if (!downloadRequest || (!downloadRequest.reportPath
      && !isTrustedGeneratedDownloadUrl(downloadRequest.url, reportName))) {
      return {
        artifactStatus: "unavailable",
        artifactWarning: `ChatGPT exposed ${reportName}, but no task-bound download completed and no trusted fallback URL was available. Control: ${JSON.stringify(controlResult)} Capture: ${JSON.stringify(lastArtifactCaptureDiagnostic)}`
      };
    }
    const staged = downloadRequest.reportPath
      ? await nativeBridgeRequest("stage-task-report", {
          taskId: task.taskId,
          nonce: task.nonce,
          reportName,
          reportPath: downloadRequest.reportPath
        })
      : await nativeBridgeRequest("download-task-report", {
          taskId: task.taskId,
          nonce: task.nonce,
          reportName,
          reportUrl: downloadRequest.url,
          reportHeaders: downloadRequest.headers
        });
    if (!staged?.result?.accepted) {
      return { artifactStatus: "hash_failed", artifactWarning: "Native host did not accept the downloaded investigate report." };
    }
    return { ...staged.result, artifactStatus: "downloaded" };
  } catch (error) {
    const kind = error instanceof BridgeExecutionError ? error.kind : "investigate-report-unavailable";
    return {
      artifactStatus: /hash|unreadable|invalid-report/i.test(kind) ? "hash_failed" : "unavailable",
      artifactWarning: error instanceof Error ? error.message : String(error)
    };
  }
}

function linkedGeneratedArtifactNames(answer) {
  const names = [];
  const seen = new Set();
  const pattern = /(?:sandbox:\/mnt\/data\/|\/mnt\/data\/)([A-Za-z0-9][A-Za-z0-9._-]{0,239}\.(?:md|zip))(?=$|[?#)\]}\s"'])/gi;
  for (const match of String(answer ?? "").matchAll(pattern)) {
    const name = String(match[1] ?? "");
    const key = name.toLowerCase();
    if (!key || key.includes("..") || seen.has(key)) continue;
    seen.add(key);
    names.push(name);
    if (names.length >= 8) break;
  }
  return names;
}

function generatedArtifactManifest(answer) {
  const blocks = [...String(answer ?? "").matchAll(/<webai-artifacts>\s*([\s\S]*?)\s*<\/webai-artifacts>/gi)];
  if (blocks.length === 0) return { present: false, files: [] };
  if (blocks.length !== 1) throw new BridgeExecutionError("artifact-manifest-invalid", "The answer contained more than one webai-artifacts manifest.", true);
  let parsed;
  try { parsed = JSON.parse(blocks[0][1]); }
  catch { throw new BridgeExecutionError("artifact-manifest-invalid", "The webai-artifacts manifest was not valid JSON.", true); }
  if (!parsed || !Array.isArray(parsed.files) || parsed.files.length > 8) {
    throw new BridgeExecutionError("artifact-manifest-invalid", "The webai-artifacts manifest must contain at most 8 files.", true);
  }
  const seen = new Set();
  const files = parsed.files.map((entry) => {
    const name = String(entry?.name ?? "").trim();
    const type = String(entry?.type ?? "").trim().toLowerCase();
    const expectedType = name.toLowerCase().endsWith(".md") ? "markdown" : name.toLowerCase().endsWith(".zip") ? "zip" : "";
    const key = name.toLowerCase();
    if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,239}\.(?:md|zip)$/i.test(name) || name.includes("..") || !expectedType || type !== expectedType || seen.has(key)) {
      throw new BridgeExecutionError("artifact-manifest-invalid", `Invalid generated artifact declaration: ${name || "unnamed"}.`, true);
    }
    seen.add(key);
    return { name, type };
  });
  return { present: true, files };
}

function hasCompleteGeneratedArtifactManifest(answer) {
  try {
    return generatedArtifactManifest(answer).present;
  } catch (_) {
    // A manifest can be temporarily malformed while the assistant turn is
    // still streaming. Treat it as incomplete here; the terminal capture
    // performs the strict validation once the complete block is stable.
    return false;
  }
}

async function captureGeneratedArtifacts(
  target,
  task,
  assistantTurnId,
  answer,
  expectedUserTurnId
) {
  const requiredName = String(task?.requiredReportName ?? "").toLowerCase();
  const manifest = generatedArtifactManifest(answer);
  const linkedNames = linkedGeneratedArtifactNames(answer).filter((name) => name.toLowerCase() !== requiredName);
  const declaredNames = manifest.files.map((entry) => entry.name).filter((name) => name.toLowerCase() !== requiredName);
  const declaredSet = new Set(declaredNames.map((name) => name.toLowerCase()));
  if (!manifest.present && linkedNames.length > 0) {
    throw new BridgeExecutionError("artifact-manifest-missing", "The answer linked generated files without a webai-artifacts manifest.", true);
  }
  // Current ChatGPT renders generated files as task-bound buttons and may not
  // expose the underlying sandbox URL in assistant text. Undeclared textual
  // links are still forbidden; declared files are proven below by finding and
  // downloading their exact controls from the bound assistant turn.
  if (linkedNames.some((name) => !declaredSet.has(name.toLowerCase()))) {
    throw new BridgeExecutionError("artifact-manifest-mismatch", "The webai-artifacts manifest and task-bound download links did not match.", true);
  }
  const artifacts = [];
  let currentAssistantTurnId = assistantTurnId;
  for (const reportName of declaredNames) {
    let captured;
    for (let attempt = 1; attempt <= 5; attempt += 1) {
      captured = await captureInvestigateReport(
        target,
        { ...task, intent: "investigate", requiredReportName: reportName },
        currentAssistantTurnId
      );
      if (captured?.artifactStatus === "downloaded") break;
      if (attempt < 5) {
        // Artifact preview state and signed download controls can lag the
        // completed turn. Reloading the same bound conversation is read-only
        // recovery: it resets stale preview UI without risking a resubmit.
        const refreshed = await reloadConversationAnswerState(
          target,
          taskBoundPrompt(task),
          expectedUserTurnId
        ).catch(() => undefined);
        const refreshedPair = findConversationTaskTurn(
          refreshed?.conversationTurns,
          taskBoundPrompt(task),
          undefined,
          expectedUserTurnId,
          currentAssistantTurnId
        );
        currentAssistantTurnId = refreshedPair?.assistant?.turnId || currentAssistantTurnId;
        await new Promise((resolve) => setTimeout(resolve, Math.min(8_000, attempt * 2_000)));
      }
    }
    if (captured?.artifactStatus !== "downloaded") {
      throw new BridgeExecutionError(
        "generated-artifact-download-failed",
        `ChatGPT advertised ${reportName}, but the task-bound download did not complete after 5 attempts. ${String(captured?.artifactWarning ?? "No accepted download was produced.")}`,
        true
      );
    }
    artifacts.push({
      reportName: captured.reportName,
      reportPath: captured.reportPath,
      reportSha256: captured.reportSha256,
      size: captured.size
    });
  }
  return artifacts;
}

function requireVerifiedInvestigateArtifact(task, artifact) {
  if (task?.intent !== "investigate") return;
  if (artifact?.artifactStatus === "downloaded") return;
  throw new BridgeExecutionError(
    "investigate-artifact-missing",
    `Investigate completion did not yield the required verified artifact: ${String(task?.requiredReportName ?? "unknown")}. ${String(artifact?.artifactWarning ?? "No task-bound download was accepted.")}`,
    true
  );
}

function investigateAnswerCompletionIssue(task, answer) {
  if (task?.intent !== "investigate") return null;
  const normalized = String(answer ?? "").replace(/\s+/g, " ").trim();
  // ChatGPT can append a transport failure card after a long partial answer.
  // Length alone must not promote that interrupted turn to a completed
  // investigation or misclassify it later as a missing artifact control.
  if (/message delivery timed out|please try again\s*retry|消息(?:传递|发送|投递).{0,24}超时/i.test(normalized)) {
    return {
      kind: "delivery-timeout",
      message: "Investigate completion ended with a ChatGPT message-delivery timeout after a partial answer."
    };
  }
  // A completion affordance can appear even when ChatGPT has emitted only a
  // short, interrupted acknowledgement. Do not misdiagnose that condition as
  // a missing download control: it produced neither a usable research answer
  // nor an artifact and must be retained as a distinct terminal failure.
  if (normalized.length >= MIN_INVESTIGATE_ANSWER_CHARACTERS) return null;
  return {
    kind: "too-short",
    message: `Investigate completion contained only ${normalized.length} characters; the task-bound response is incomplete.`
  };
}

function recoverableInvestigateAnswerIssue(task, answer) {
  return investigateAnswerCompletionIssue(task, answer)?.kind === "too-short";
}

function requireSubstantiveInvestigateAnswer(task, answer) {
  const issue = investigateAnswerCompletionIssue(task, answer);
  if (!issue) return;
  throw new BridgeExecutionError(
    "investigate-response-incomplete",
    issue.message,
    true
  );
}

async function inspectRecoverableSubmission(task, primary) {
  // Each XHigh retry deliberately has a distinct local submission identity
  // while native correlation keeps the original nonce.  Prefer the latest
  // durable fallback attempt before the original Pro identity, so an MV3
  // restart resumes its actual route instead of reclassifying a live XHigh
  // turn as a second strict-Pro rejection.
  for (let attempt = EXTRA_HIGH_FALLBACK_MAX_ATTEMPTS; attempt >= 1; attempt -= 1) {
    const fallbackIdentity = await automaticSubmissionIdentity({ ...task, submissionAttempt: `xhigh-${attempt}` });
    const fallback = await inspectAutomaticTaskSubmission(fallbackIdentity);
    if (fallback.outcome === "duplicate") return { record: fallback.record, fallback: true, fallbackAttempt: attempt };
    if (fallback.outcome === "conflict") return { conflict: fallback };
  }
  if (primary.outcome === "duplicate") return { record: primary.record, fallback: false };
  if (primary.outcome === "conflict") return { conflict: primary };
  return { record: undefined, fallback: false };
}

async function resumeSubmittedAutomaticTask(task, record, fallback, fallbackAttempt = 0) {
  const recoveredAppBinding = record?.appBinding;
  if (task?.requiredApp && !recoveredAppBinding) {
    throw new BridgeExecutionError(
      "required-app-binding-recovery-missing",
      "Recovered submitted required-App task has no durable App binding; refusing the long answer wait because final binding validation cannot succeed.",
      true
    );
  }
  // Prefer an operator-recovered canonical URL from browser history over a
  // stale provisional WEB ledger URL. The prompt and user-turn id are still
  // verified against the opened conversation before any result is accepted.
  let conversationUrl = canonicalConversationUrl(task?.recoveryConversationUrl)
    || canonicalConversationUrl(task?.parentConversationUrl)
    || canonicalConversationUrl(record?.conversationUrl);
  const expectedUserTurnId = String(task?.recoveryUserTurnId || record?.userTurnId || "");
  if (expectedUserTurnId && ["submitted", "conversation_bound", "completed"].includes(String(record?.state ?? ""))) {
    await recordAutomaticTaskProgress(task, "submitted", {
      conversationUrl: record?.conversationUrl,
      userTurnId: expectedUserTurnId
    });
  }
  let tab;
  let target;
  let attached = false;
  try {
    if (conversationUrl) {
      tab = await openReadOnlyInspectionTab(conversationUrl);
      target = { tabId: tab.id };
    } else {
      // ChatGPT can expose /c/WEB:<uuid> between the accepted send and server
      // persistence.  That provisional URL must never be re-opened, but the
      // original ledgered tab is safe to inspect.  Recover its canonical URL
      // in-place rather than abandoning an already-submitted task or sending it
      // again after an MV3 suspension.
      const provisional = /^https:\/\/chatgpt\.com\/(?:g\/g-p-[A-Za-z0-9_-]+\/)?c\/WEB:[A-Za-z0-9-]+\/?$/i
        .test(String(record?.conversationUrl ?? ""));
      const committedTabId = Number(record?.tabId);
      if (!provisional || !Number.isInteger(committedTabId)) {
        throw new BridgeExecutionError(
          "submitted-recovery-unavailable",
          "The recovered claim has no canonical conversation URL or live provisional task tab.",
          true
        );
      }
      try {
        tab = await chrome.tabs.get(committedTabId);
      } catch {
        throw new BridgeExecutionError(
          "submitted-recovery-tab-gone",
          "The recovered provisional task tab no longer exists, so the task cannot be safely re-opened.",
          true
        );
      }
      target = { tabId: tab.id };
      await attachDebugger(target, "attach provisional submitted conversation");
      attached = true;
      const hydrated = await waitForCanonicalTaskConversation(target, taskBoundPrompt(task), expectedUserTurnId);
      conversationUrl = hydrated.conversationUrl;
      const identity = await automaticSubmissionIdentity({
        ...task,
        submissionAttempt: fallback ? `xhigh-${fallbackAttempt || 1}` : undefined
      });
      await transitionAutomaticTaskSubmission(identity, "conversation_bound", {
        conversationUrl,
        userTurnId: expectedUserTurnId
      });
      await recordAutomaticTaskProgress(task, "conversation_bound", {
        conversationUrl,
        userTurnId: expectedUserTurnId
      });
    }
    if (!attached) {
      await attachDebugger(target, "attach recovered submitted conversation");
      attached = true;
    }
    const deadline = Date.now() + Math.max(60_000, Number(task.timeoutSeconds || 1800) * 1_000 - 10_000);
    let stableAnswer = "";
    let stablePolls = 0;
    let staleStopAnswer = "";
    let staleStopPolls = 0;
    let incompleteCompletedAnswerSince;
    let completedAnswerReloads = 0;
    let toolContinuationSince;
    let toolContinuationReloads = 0;
    let lastBridgeLivenessAt = Date.now();
    let lastProgressSnapshotAt = Date.now();
    let accountRateLimitRecorded = false;
    while (Date.now() < deadline) {
      const state = await answerStateWithUiInterruptionRecovery(target, task.taskId, "submitted-task recovery");
      if (state?.errorKind === "account-rate-limited") {
        const rateLimitError = new BridgeExecutionError(
          "account-rate-limited",
          String(state?.errorMessage || state?.alert || "ChatGPT temporarily limited this account."),
          true
        );
        if (!accountRateLimitRecorded) {
          rateLimitError.miniRouteEvidence = `account-rate-limited | ${rateLimitError.message}`;
          await recordAccountRateLimitIncident(rateLimitError);
          accountRateLimitRecorded = true;
        }
        bridgeLastActivity = `Task ${task.taskId}: retaining submitted conversation during account cooldown`;
        refreshBridgeLiveness(task.taskId, "rate-limit-recovery");
        if (Date.now() - lastProgressSnapshotAt >= 120_000) {
          lastProgressSnapshotAt = Date.now();
          captureTaskSnapshot(target, task, "rate-limit-recovery", state).catch((error) => {
            bridgeLastError = `Task ${task.taskId}: rate-limit recovery snapshot failed: ${String(error)}`;
          });
        }
        await new Promise((resolve) => setTimeout(resolve, 30_000));
        continue;
      }
      const observedUrl = canonicalConversationUrl(state?.url);
      if (observedUrl !== conversationUrl) {
        await restoreBoundTaskConversation(tab.id, target, conversationUrl);
        continue;
      }
      if (Date.now() - lastBridgeLivenessAt >= 60_000) {
        lastBridgeLivenessAt = Date.now();
        refreshBridgeLiveness(task.taskId, "recovery");
      }
      if (Date.now() - lastProgressSnapshotAt >= 120_000) {
        lastProgressSnapshotAt = Date.now();
        captureTaskSnapshot(target, task, "recovery-progress", state).catch((error) => {
          bridgeLastError = `Task ${task.taskId}: recovery progress snapshot failed: ${String(error)}`;
        });
      }
      const pair = findConversationTaskTurn(state?.conversationTurns, taskBoundPrompt(task), undefined, expectedUserTurnId);
      const answer = String(pair?.assistant?.text ?? "");
      const assistantIsLatest = Boolean(pair?.assistant?.turnId)
        && pair.assistant.turnId === state?.lastAssistantTurnId;
      const complete = Boolean(pair?.assistant?.answerComplete)
        || (assistantIsLatest && Boolean(state?.answerComplete));
      const staleStopCandidate = staleStopCompletionEvidence(state, answer, complete);
      if (staleStopCandidate) {
        staleStopPolls = answer === staleStopAnswer ? staleStopPolls + 1 : 1;
        staleStopAnswer = answer;
      } else {
        staleStopPolls = 0;
        staleStopAnswer = "";
      }
      const staleStopSettled = staleStopPolls >= 8;
      const generating = assistantIsLatest && Boolean(state?.generating) && !staleStopSettled;
      const toolContinuationOnly = !answer
        && !Boolean(state?.generating)
        && toolContinuationOnlyTurn(state, expectedUserTurnId);
      if (toolContinuationOnly) {
        stableAnswer = "";
        stablePolls = 0;
        if (toolContinuationReloads >= COMPLETED_ANSWER_RECOVERY_MAX_RELOADS) {
          await captureTaskSnapshot(target, task, "tool-continuation-stalled", state).catch(() => undefined);
          throw new BridgeExecutionError(
            "tool-continuation-stalled",
            "Submitted task completed one or more tool calls but produced no final assistant answer after bounded canonical conversation recovery.",
            true
          );
        }
        toolContinuationSince ??= Date.now();
        if (Date.now() - toolContinuationSince >= 10_000) {
          await reloadConversationAnswerState(
            target,
            taskBoundPrompt(task),
            expectedUserTurnId
          );
          toolContinuationReloads += 1;
          toolContinuationSince = undefined;
        }
        await new Promise((resolve) => setTimeout(resolve, 2_000));
        continue;
      }
      toolContinuationSince = undefined;
      const incompleteCompletedAnswer = Boolean(answer)
        && complete
        && !generating
        && recoverableInvestigateAnswerIssue(task, answer);
      if (
        incompleteCompletedAnswer
        && completedAnswerReloads < COMPLETED_ANSWER_RECOVERY_MAX_RELOADS
      ) {
        incompleteCompletedAnswerSince ??= Date.now();
        stableAnswer = "";
        stablePolls = 0;
        // A resumed MV3 worker can observe the same collapsed source-card
        // excerpt as the normal post-submit monitor. Give the completed turn a
        // short hydration window, then reload the exact canonical conversation
        // and re-extract it without ever returning to the submission pipeline.
        if (Date.now() - incompleteCompletedAnswerSince >= 15_000) {
          await reloadConversationAnswerState(
            target,
            taskBoundPrompt(task),
            expectedUserTurnId
          );
          completedAnswerReloads += 1;
          incompleteCompletedAnswerSince = undefined;
        }
        await new Promise((resolve) => setTimeout(resolve, 2_000));
        continue;
      }
      incompleteCompletedAnswerSince = undefined;
      if (answer && complete && !generating) {
        stablePolls = answer === stableAnswer ? stablePolls + 1 : 1;
        stableAnswer = answer;
        if (stablePolls >= 3) {
          const activityRequirement = fallback ? "not-required" : automaticTaskActivityRequirement(task);
          const activity = await verifyTaskActivity(target, activityRequirement, pair.assistant?.turnId);
          const recoveredStrictProUnverified = !fallback
            && activityRequirement === "pro-thinking"
            && activity.verified !== true;
          const persisted = await verifyPersistedConversation(
            target, conversationUrl, taskBoundPrompt(task), stableAnswer, expectedUserTurnId, pair.assistant?.turnId
          );
          requireSubstantiveInvestigateAnswer(task, stableAnswer);
          const artifact = await captureInvestigateReport(target, task, pair.assistant?.turnId);
          const generatedArtifacts = await captureGeneratedArtifacts(
            target,
            task,
            pair.assistant?.turnId,
            stableAnswer,
            expectedUserTurnId
          );
          // A historical completed turn may have lost its transient download
          // control even though its self-contained Markdown answer is intact.
          // Return that answer with explicit artifact-unavailable provenance;
          // the runner can preserve it as a reconstructed local report.
          await captureTaskSnapshot(target, task, "recovered-completed", persisted.state).catch(() => undefined);
          const recoveredModelText = fallback
            ? "Extra High"
            : await waitForSelectedTaskModel(target, task.modelProfile, 6);
          const recoveredDirectExtraHigh = !fallback
            && task.modelProfile === "chatgpt-thinking-max"
            && xhighModelEvidence(recoveredModelText);
          return {
            answer: stableAnswer,
            modelText: recoveredModelText,
            conversationUrl,
            conversationTitle: state?.title && state.title !== "ChatGPT" ? state.title : `WebAI ${task.taskId}`,
            assistantTurnId: pair.assistant?.turnId,
            appBinding: recoveredAppBinding
              ? { ...recoveredAppBinding, assistantTurnId: pair.assistant?.turnId }
              : undefined,
            tabId: tab.id,
            tabNonce: task.tabNonce,
            activityVerified: activity.verified,
            activityLabel: activity.label,
            activityDurationSeconds: activity.durationSeconds,
            provenance: fallback
              ? "mismatch"
              : recoveredDirectExtraHigh && activity.verified
                ? "xhigh_verified"
                : activity.verified ? "pro_verified" : "unverified",
            requestedModelProfile: recoveredDirectExtraHigh
              ? "chatgpt-thinking-max"
              : fallback ? "chatgpt-pro" : undefined,
            effectiveModelProfile: (recoveredDirectExtraHigh || fallback)
              ? "chatgpt-thinking-max"
              : undefined,
            modelFallback: fallback,
            modelFallbackReason: fallback
              ? "strict-pro-activity-rejected"
              : recoveredStrictProUnverified
                ? "recovered-strict-pro-activity-unverified"
                : undefined,
            routeRetryCount: fallback ? Math.max(0, fallbackAttempt - 1) : undefined,
            artifactStatus: artifact?.artifactStatus,
            artifactWarning: artifact?.artifactWarning,
            generatedArtifacts,
            conversationVerified: persisted.verified,
            conversationVerificationLabel: `${persisted.label};resumed-after-service-worker-suspension`
          };
        }
      } else {
        stablePolls = 0;
      }
      await new Promise((resolve) => setTimeout(resolve, 2_000));
    }
    throw new BridgeExecutionError("submitted-recovery-timeout", "Recovered submitted task did not settle before its answer deadline.", true);
  } catch (error) {
    // A recovery can fail before a canonical tab is opened. Preserve the
    // original bridge error instead of replacing it with a TypeError and
    // thereby losing the durable submitted boundary.
    if (error && typeof error === "object" && Number.isInteger(tab?.id)) error.taskTabId = tab.id;
    throw error;
  } finally {
    if (attached) await chrome.debugger.detach(target).catch(() => undefined);
    if (Number.isInteger(tab?.id)) readOnlyInspectionTabReservations.delete(tab.id);
  }
}

async function executeAutomaticTask(task) {
  if (!task || task.schemaVersion !== 1 || typeof task.prompt !== "string") {
    throw new BridgeExecutionError("bad-task", "Native host returned an invalid extension task.");
  }
  const taskSubmissionDeadline = Date.now()
    + Math.max(5_000, Number(task.submissionTimeoutSeconds || 120) * 1_000 - 10_000);
  const submissionIdentity = await automaticSubmissionIdentity(task);
  // Keep this explicit primary inspection before opening any tab: it is the
  // normal at-most-once gate, while the helper below additionally checks the
  // one XHigh replacement identity for MV3 recovery.
  const priorSubmission = await inspectAutomaticTaskSubmission(submissionIdentity);
  const recoverableSubmission = await inspectRecoverableSubmission(task, priorSubmission);
  const claimRecovery = task.claimRecovery === true;
  const operatorRecoveryUrl = task.resumeSubmitted === true
    ? canonicalConversationUrl(task.recoveryConversationUrl)
    : "";
  const recoveryRecord = operatorRecoveryUrl
    ? {
        ...(recoverableSubmission.record ?? {}),
        conversationUrl: operatorRecoveryUrl,
        userTurnId: String(task.recoveryUserTurnId || recoverableSubmission.record?.userTurnId || "")
      }
    : recoverableSubmission.record;
  if (recoveryRecord && (task.resumeSubmitted === true || claimRecovery)) {
    bridgeLastActivity = `Task ${task.taskId}: resuming submitted conversation after service-worker suspension`;
    return resumeSubmittedAutomaticTask(
      task,
      recoveryRecord,
      operatorRecoveryUrl ? false : recoverableSubmission.fallback,
      recoverableSubmission.fallbackAttempt
    );
  }
  // Neither a runner timeout hint nor native claim recovery is the browser send
  // boundary. The task-bound ledger is authoritative because
  // commitAutomaticTaskSubmission persists it before the browser receives any
  // click. Therefore an exact record resumes read-only above, a conflict still
  // fails below, and a clean miss proves this task/nonce did not reach Send.
  if ((task.resumeSubmitted === true || claimRecovery)
      && !recoveryRecord && !recoverableSubmission.conflict) {
    bridgeLastActivity = claimRecovery
      ? `Task ${task.taskId}: recovered pre-submit claim; continuing original identity`
      : `Task ${task.taskId}: retrying verified pre-submit identity`;
  }
  if (recoverableSubmission.record || recoverableSubmission.conflict) {
    throw committedSubmissionError(recoverableSubmission.conflict ?? { outcome: "duplicate", record: recoverableSubmission.record });
  }
  // Chrome's tabs API can occasionally leave a create/load promise unresolved after an extension
  // reload. resolveAutomaticTaskTab has retry logic, but an unresolved browser promise bypasses
  // those internal deadlines and used to consume the runner's whole submission watchdog.
  let tab;
  try {
    tab = await withOperationTimeout(
      resolveAutomaticTaskTab(task),
      120_000,
      "task tab open/load"
    );
  } catch (error) {
    throw new BridgeExecutionError(
      "open-tab-timeout",
      error instanceof Error ? error.message : String(error)
    );
  }
  await rememberActiveTaskTab(task.taskId, tab.id);
  const target = { tabId: tab.id };
  let attached = false;
  let submitted = false;
  let completed = false;
  let boundConversationUrl;
  let preSubmitSnapshotTimer;
  let preSubmitSnapshotInFlight = false;
  try {
    await attachDebugger(target, "attach automatic task tab");
    attached = true;
    await dismissChatGptTooManyRequestsInterruption(target, undefined, task.taskId, "initial composer preparation");
    // Upload and project routing happen before the durable send boundary. If that path stalls,
    // preserve actual page evidence rather than leaving a claimed task indistinguishable from a
    // healthy one until the runner's submission watchdog expires.
    preSubmitSnapshotTimer = setInterval(() => {
      if (submitted || preSubmitSnapshotInFlight) return;
      preSubmitSnapshotInFlight = true;
      evaluate(target, ANSWER_STATE_PROBE)
        .then((state) => captureTaskSnapshot(target, task, "pre-submit-progress", state))
        .catch((error) => {
          bridgeLastError = `Task ${task.taskId}: pre-submit progress snapshot failed: ${String(error)}`;
        })
        .finally(() => { preSubmitSnapshotInFlight = false; });
    }, 60_000);
    const inheritedXHighRoot = await enterAssignedProjectFromVerifiedXHighSeed(task, target);
    if (!inheritedXHighRoot) await enterAssignedProjectContext(task, target);

    let state;
    const composerDeadline = Date.now() + 30_000;
    while (Date.now() < composerDeadline) {
      state = await evaluate(target, READ_ONLY_PAGE_PROBE);
      if (state?.uiInterruption?.kind === "too-many-requests") {
        await dismissChatGptTooManyRequestsInterruption(target, state, task.taskId, "composer readiness");
        continue;
      }
      if (state?.loginControlsVisible) {
        throw new BridgeExecutionError("auth-required", "The Default ChatGPT profile is not logged in.");
      }
      if (state?.loggedIn && state?.composerVisible && state?.modelButtonVisible) break;
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
    if (!state?.loggedIn || !state?.composerVisible || !state?.modelButtonVisible) {
      throw new BridgeExecutionError("composer-timeout", "A logged-in ChatGPT composer and model control did not become ready.");
    }
    await assertSurfaceCanary(state);
    await assertAssignedProjectContext(task, target, "composer preparation");

    // A timed-out owned follow-up may leave ChatGPT's server-side generation running after the
    // native request has returned. Stop only when reusing that owned conversation, so the next
    // follow-up never types into a still-generating turn.
    if (task.reuseTabNonce) await stopOwnedGenerationIfPresent(target);
    await clearStaleWebAiConnectorDraft(target, taskBoundPrompt(task), task?.requiredApp);
    const activityRequirement = automaticTaskActivityRequirement(task);
    // Keep automatic research on Chat. Model recovery may retry Pro as Extra High, but connector
    // failures must fail closed on the requested surface instead of changing to Work, whose plugin
    // and conversation semantics are separate.
    const requiredConnectors = requestedTaskConnectors(task);
    const taskSurface = "chat";
    const surfaceState = await selectTaskSurfaceWhenReady(target, taskSurface);
    const modelText = await withPreSubmitDeadline(
      selectTaskModel(target, task.modelProfile, { allowWorkSol: false }),
      taskSubmissionDeadline,
      "model-selection-timeout",
      "task model selection"
    );
    // Project conversations can omit the Chat/Work switch entirely. Reuse the
    // bounded surface selector so its verified single-surface Chat fallback is
    // applied both before and after model selection.
    const selectedSurfaceState = await selectTaskSurfaceWhenReady(target, taskSurface);
    if (selectedSurfaceState?.activeSurface !== taskSurface) {
      throw new BridgeExecutionError(
        "surface-route-mismatch",
        `Model selection left the required ${taskSurface} surface: ${JSON.stringify(selectedSurfaceState).slice(0, 1200)}`
      );
    }
    const connectorActivation = await activateTaskConnectors(target, task, selectedSurfaceState);
    const prompt = connectorActivation.prompt;
    const recoveredDraft = await recoverTaskOwnedPartialDraft(target, task, prompt);
    await clearFreshProjectInvestigatePlaceholder(target);
    if (!recoveredDraft?.attachmentsReady) {
      await uploadTaskAttachments(target, task.attachments);
    }
    const baseline = await answerStateWithUiInterruptionRecovery(target, task.taskId, "pre-submit baseline");
    const focus = await evaluate(target, `(() => {
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== "none" && style.visibility !== "hidden" && box.width > 0 && box.height > 0;
      };
      const composer = [
        document.querySelector('#prompt-textarea'),
        document.querySelector('[data-testid="composer"] [contenteditable="true"]'),
        document.querySelector('textarea[placeholder]')
      ].find(visible);
      if (!composer) return { ok: false, error: "composer-missing" };
      const currentText = (composer.value ?? composer.innerText ?? composer.textContent ?? "").trim();
      const clone = composer.cloneNode(true);
      clone.querySelectorAll?.('[data-inline-selection-pill], button, [role="button"], [contenteditable="false"]')
        .forEach((decoration) => decoration.remove());
      const residualText = (clone.value ?? clone.innerText ?? clone.textContent ?? "").trim();
      const connectorPills = composer.querySelectorAll?.('[data-inline-selection-pill]').length ?? 0;
      const allowConnectorPills = ${JSON.stringify(requiredConnectors.length > 0)};
      const connectorMentions = ${JSON.stringify(requiredConnectors.map((name) => `@${name}`))};
      let nonConnectorResidual = residualText;
      for (const mention of connectorMentions) {
        nonConnectorResidual = nonConnectorResidual.replaceAll(mention, "");
      }
      nonConnectorResidual = nonConnectorResidual
        .replace(/[\\u200b\\u2060\\ufeff]/g, " ")
        .replace(/@?\\s*Google\\s+Drive/gi, " ")
        .replace(/@?\\s*GitHub/gi, " ")
        .replace(/\\s+/g, " ")
        .trim();
      if (/^(?:Create image|Web search)$/i.test(nonConnectorResidual)) nonConnectorResidual = "";
      const expectedConnectorPills = ${JSON.stringify(requiredConnectors.length)};
      if (currentText && (!allowConnectorPills || connectorPills !== expectedConnectorPills || nonConnectorResidual)) return {
        ok: false,
        error: "composer-not-empty",
        currentText: currentText.slice(0, 300),
        residualText: residualText.slice(0, 300),
        nonConnectorResidual: nonConnectorResidual.slice(0, 300),
        connectorPills,
        tagName: composer.tagName,
        id: composer.id,
        testid: composer.getAttribute('data-testid'),
        contenteditable: composer.getAttribute('contenteditable')
      };
      composer.focus();
      if (typeof composer.setSelectionRange === "function") {
        const length = String(composer.value ?? "").length;
        composer.setSelectionRange(length, length);
      } else {
        const selection = getSelection();
        const range = document.createRange();
        range.selectNodeContents(composer);
        range.collapse(false);
        selection.removeAllRanges();
        selection.addRange(range);
      }
      return { ok: true };
    })()`);
    if (!focus?.ok) {
      throw new BridgeExecutionError("composer-input-failed", `Refusing to use composer: ${JSON.stringify(focus).slice(0, 1200)}.`);
    }
    await chrome.debugger.sendCommand(target, "Input.insertText", { text: prompt });
    await new Promise((resolve) => setTimeout(resolve, 300));
    await dismissChatGptTooManyRequestsInterruption(target, undefined, task.taskId, "prompt-ready verification");
    const submitReady = await evaluate(target, `(() => {
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== "none" && style.visibility !== "hidden" && box.width > 0 && box.height > 0;
      };
      const selectors = ${JSON.stringify(CHATGPT_SURFACE_LOCATORS.sendButton)};
      const send = selectors.map((selector) => document.querySelector(selector)).find(visible);
      if (!send) return { ok: false, error: "send-button-missing" };
      if (send.disabled || send.getAttribute('aria-disabled') === 'true') return { ok: false, error: "send-button-disabled" };
      return { ok: true };
    })()`);
    if (!submitReady?.ok) {
      throw new BridgeExecutionError("composer-submit-failed", `Prompt is ready but cannot be submitted: ${submitReady?.error ?? "unknown"}.`);
    }
    // Persist visual proof while this is still safely pre-submit. No diagnostic,
    // screenshot, or other browser operation may sit between the durable commit
    // and the send action: doing so widens the crash window into a committed but
    // never-clicked task.
    try {
      await captureTaskSnapshot(target, task, "submit-planned", baseline);
    } catch (error) {
      throw new BridgeExecutionError("submit-plan-evidence-failed", `The pre-submit project checkpoint could not be published: ${String(error)}`);
    }
    // Project assignment is a pre-submit contract. Snapshot capture and all
    // prior model/upload interactions can trigger client-side navigation, so
    // verify the stable project composer once more immediately before commit.
    await assertAssignedProjectContext(task, target, "submission");
    await dismissChatGptTooManyRequestsInterruption(target, undefined, task.taskId, "final atomic boundary");
    // Snapshot/project verification above may remount the composer. Resolve the final enabled Send
    // control once more immediately before the durable commit and capture only its click point.
    // After the commit, no Runtime.evaluate call may own the send side effect: a navigation can
    // destroy that JS execution context and leave the command pending even though the click fired.
    const finalSend = await evaluate(target, `(() => {
      const visible = (element) => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const box = element.getBoundingClientRect();
        return style.display !== "none" && style.visibility !== "hidden" && box.width > 0 && box.height > 0;
      };
      const selectors = ${JSON.stringify(CHATGPT_SURFACE_LOCATORS.sendButton)};
      const send = selectors.map((selector) => document.querySelector(selector)).find(visible);
      if (!send) return { ok: false, error: "send-button-missing" };
      if (send.disabled || send.getAttribute('aria-disabled') === 'true') return { ok: false, error: "send-button-disabled" };
      const box = send.getBoundingClientRect();
      return { ok: true, point: { x: box.left + box.width / 2, y: box.top + box.height / 2 } };
    })()`, 15_000, "final send-point verification");
    if (!finalSend?.ok || !finalSend?.point) {
      throw new BridgeExecutionError("composer-submit-failed", `Prompt is ready but final Send verification failed: ${finalSend?.error ?? "unknown"}.`);
    }
    // This durable commit is the at-most-once boundary. It must be persisted before the browser
    // receives the trusted input sequence, and dispatchTrustedClick must be the very next browser
    // operation. The later read-only answer probe decides whether ChatGPT actually accepted it.
    await commitAutomaticTaskSubmission(submissionIdentity, tab.id, connectorActivation.appBinding);
    submitted = true;
    await dispatchTrustedClick(target, finalSend.point);
    // A DOM click can be accepted by the button without ChatGPT actually creating a user
    // message (for example when a background window or connector draft is stale). Treat the
    // click as potentially submitted, but do not enter the long answer wait until the page
    // exposes a new user turn.
    const submitStartedAt = Date.now();
    const initialSubmitDeadline = submitStartedAt + 12_000;
    let submitState;
    let submitConfirmed = false;
    let acceptedTransientObserved = false;
    let dismissibleUiSendRetries = 0;
    let quiescentSince = 0;
    while (Date.now() < taskSubmissionDeadline) {
      await new Promise((resolve) => setTimeout(resolve, 500));
      submitState = await evaluate(target, ANSWER_STATE_PROBE);
      const userCountIncreased = Number(submitState?.userCount ?? 0) > Number(baseline?.userCount ?? 0);
      const lastUserChanged = Boolean(submitState?.userAnswer)
        && submitState.userAnswer !== baseline?.userAnswer;
      if (userCountIncreased || lastUserChanged) {
        submitConfirmed = true;
        break;
      }
      if (submitState?.uiInterruption?.kind === "too-many-requests") {
        await dismissChatGptTooManyRequestsInterruption(target, submitState, task.taskId, "send acknowledgement");
        const recoveryDeadline = Date.now() + 1_500;
        while (Date.now() < recoveryDeadline) {
          await new Promise((resolve) => setTimeout(resolve, 250));
          submitState = await evaluate(target, ANSWER_STATE_PROBE);
          const recoveredUserCountIncreased = Number(submitState?.userCount ?? 0) > Number(baseline?.userCount ?? 0);
          const recoveredLastUserChanged = Boolean(submitState?.userAnswer)
            && submitState.userAnswer !== baseline?.userAnswer;
          if (recoveredUserCountIncreased || recoveredLastUserChanged) {
            submitConfirmed = true;
            break;
          }
          if (submitState?.uiInterruption?.kind === "too-many-requests") {
            await dismissChatGptTooManyRequestsInterruption(target, submitState, task.taskId, "send acknowledgement recovery");
            continue;
          }
          if (submitState?.generating) break;
        }
        if (submitConfirmed) break;
        const provisionalAfterInterruption = /^https:\/\/chatgpt\.com\/(?:g\/g-p-[A-Za-z0-9_-]+\/)?c\/WEB:[A-Za-z0-9-]+\/?$/i
          .test(String(submitState?.url ?? ""));
        if (submitState?.generating || provisionalAfterInterruption) {
          acceptedTransientObserved = true;
          continue;
        }
        const promptStillOwnedByComposer = persistedConversationTextMatches(submitState?.composerDraftText, prompt);
        if (promptStillOwnedByComposer && dismissibleUiSendRetries < DISMISSIBLE_UI_SEND_RETRY_LIMIT) {
          const retrySend = await evaluate(target, `(() => {
            const visible = (element) => {
              if (!element) return false;
              const style = getComputedStyle(element);
              const box = element.getBoundingClientRect();
              return style.display !== "none" && style.visibility !== "hidden" && box.width > 0 && box.height > 0;
            };
            const selectors = ${JSON.stringify(CHATGPT_SURFACE_LOCATORS.sendButton)};
            const send = selectors.map((selector) => document.querySelector(selector)).find(visible);
            if (!send || send.disabled || send.getAttribute('aria-disabled') === 'true') return null;
            const box = send.getBoundingClientRect();
            return { x: box.left + box.width / 2, y: box.top + box.height / 2 };
          })()`, 15_000, "dismissible interruption send retry verification");
          if (retrySend) {
            dismissibleUiSendRetries += 1;
            await dispatchTrustedClick(target, retrySend);
            bridgeLastActivity = `Task ${task.taskId}: Too many requests UI dismissed; retried the same committed send plan (${dismissibleUiSendRetries}/${DISMISSIBLE_UI_SEND_RETRY_LIMIT})`;
          }
        }
        continue;
      }
      if (submitState?.errorKind === "account-rate-limited") {
        // The durable submit plan is written before the click to close the
        // crash window, but an explicit rate-limit rejection with no new user
        // turn proves ChatGPT did not accept this prompt. Mark this ledger
        // attempt terminal and report it as pre-submit so the daemon may retry
        // later with a fresh nonce. This is distinct from a rate-limit dialog
        // observed after a hydrated user turn, which must keep monitoring the
        // existing conversation in place.
        await transitionAutomaticTaskSubmission(submissionIdentity, "failed", {
          errorKind: "account-rate-limited"
        });
        submitted = false;
        throw new BridgeExecutionError(
          "account-rate-limited",
          String(submitState?.errorMessage || submitState?.alert || "ChatGPT temporarily limited this account."),
          false
        );
      }
      if (submitState?.alert && /error|failed|try again|错误|重试/i.test(submitState.alert)) {
        throw chatGptResponseAlertError(submitState.alert, true);
      }
      const provisionalConversation = /^https:\/\/chatgpt\.com\/(?:g\/g-p-[A-Za-z0-9_-]+\/)?c\/WEB:[A-Za-z0-9-]+\/?$/i
        .test(String(submitState?.url ?? ""));
      if (submitState?.generating || provisionalConversation) {
        acceptedTransientObserved = true;
        if (submitState?.generating) {
          quiescentSince = 0;
        } else {
          if (!quiescentSince) quiescentSince = Date.now();
          if (Date.now() - quiescentSince >= 30_000) break;
        }
        // Keep fallback execution observable.  The same durable task nonce is
        // intentionally reused for an XHigh replacement, so the generic
        // hydration message used to make a live fallback look indistinguishable
        // from a first Pro submission in bridge status.
        const routeLabel = task.modelFallback === true
          ? `XHigh fallback ${task.submissionAttempt ?? ""}`.trim()
          : task.modelProfile === "chatgpt-thinking-max"
            ? "XHigh"
            : "Pro";
        bridgeLastActivity = `Task ${task.taskId}: ${routeLabel} send accepted; waiting for submitted turn hydration`;
        continue;
      }
      if (Date.now() >= initialSubmitDeadline && !acceptedTransientObserved) break;
    }
    if (!submitConfirmed) {
      throw new BridgeExecutionError(
        "composer-submit-unconfirmed",
        "ChatGPT did not expose a new user message after the send click: " + JSON.stringify({
          baselineUserCount: baseline?.userCount,
          baselineUserAnswer: String(baseline?.userAnswer ?? "").slice(0, 240),
          observedUserCount: submitState?.userCount,
          observedUserAnswer: String(submitState?.userAnswer ?? "").slice(0, 240),
          generating: submitState?.generating,
          url: submitState?.url
        }),
        true
      );
    }
    const submittedUserTurnId = String(submitState?.lastUserTurnId ?? "");
    if (task.xhighSeedConversationUrl && !task.reuseTabNonce && submittedUserTurnId !== "conversation-turn-1") {
      throw new BridgeExecutionError(
        "xhigh-root-context-leak",
        `Seeded XHigh root appended to an existing conversation instead of creating a fresh turn-1 conversation: ${submittedUserTurnId || "missing turn id"}.`,
        true
      );
    }
    if (!submittedTurnAcknowledgesPrompt(submitState, baseline, prompt)) {
      throw new BridgeExecutionError(
        "composer-submit-unconfirmed",
        "The newly observed user turn does not match the submitted task prompt.",
        true
      );
    }
    await transitionAutomaticTaskSubmission(submissionIdentity, "submitted", {
      conversationUrl: submitState?.url,
      userTurnId: submittedUserTurnId
    });
    await recordAutomaticTaskProgress(task, "submitted", {
      conversationUrl: submitState?.url,
      userTurnId: submittedUserTurnId
    });
    try {
      await captureTaskSnapshot(target, task, "post-submit", submitState);
    } catch (error) {
      throw new BridgeExecutionError(
        "post-submit-evidence-failed",
        `The prompt appeared in the conversation, but durable post-submit evidence could not be saved: ${String(error)}`,
        true
      );
    }
    const boundConversation = await waitForCanonicalTaskConversation(
      target,
      prompt,
      submittedUserTurnId,
      45_000,
      true
    );
    boundConversationUrl = boundConversation.conversationUrl;
    submitState = boundConversation.state;
    if (boundConversationUrl) {
      assertAssignedProjectConversation(task, boundConversationUrl);
      await transitionAutomaticTaskSubmission(submissionIdentity, "conversation_bound", {
        conversationUrl: boundConversationUrl,
        userTurnId: submittedUserTurnId
      });
      await recordAutomaticTaskProgress(task, "conversation_bound", {
        conversationUrl: boundConversationUrl,
        userTurnId: submittedUserTurnId
      });
    } else {
      bridgeLastActivity = `Task ${task.taskId}: submitted user turn is live; waiting for canonical conversation hydration`;
    }
    const submittedProThinking = activityRequirement === "pro-thinking"
      ? await observeTaskBoundProThinking(target, submitState?.lastAssistantTurnId)
      : { verified: false, text: "" };
    let submittedRouteEvidence = "";
    if (task.modelProfile === "chatgpt-pro" && activityRequirement === "pro-thinking") {
      const submittedModelText = await waitForSelectedTaskModel(target, task.modelProfile, 6);
      if (!submittedModelText) {
        const observedRoute = await evaluate(target, READ_ONLY_PAGE_PROBE).catch(() => undefined);
        submittedRouteEvidence = String(observedRoute?.modelText ?? "").trim();
        bridgeLastActivity = `Task ${task.taskId}: completion-time Pro control is unavailable; continuing the submitted turn and recording provenance`;
      }
    }

    // The caller owns the research timeout. Pro investigations can legitimately run longer than
    // two hours, so do not silently clamp a 150-minute task to the old 120-minute bridge ceiling.
    const maxWait = Math.max(60_000, Number(task.timeoutSeconds || 1800) * 1000 - 10_000);
    const answerDeadline = Date.now() + maxWait;
    const submittedAt = Date.now();
    const thinkStallMilliseconds = Number.isFinite(Number(task.thinkStallSeconds))
      && Number(task.thinkStallSeconds) > 0
      ? Math.max(60_000, Math.floor(Number(task.thinkStallSeconds) * 1_000))
      : 0;
    let observedGenerating = Boolean(submitState?.generating);
    let stableAnswer = "";
    let stablePolls = 0;
    let staleStopAnswer = "";
    let staleStopPolls = 0;
    // Plain ask answers are complete chat results even when no file was generated.
    // Their artifact manifest is optional; strict artifact-producing routes still
    // wait for the declared manifest before accepting a completed answer.
    const artifactManifestRequired = task.intent !== "ask" && /<webai-artifacts>/i.test(prompt);
    let completedTaskPair;
    let hiddenAnswerSince = 0;
    let lastHiddenAnswerReloadAt = 0;
    let hiddenAnswerReloads = 0;
    // A successful post-submit capture proves the message was sent, but long Pro turns used to
    // leave no durable evidence between submission and completion. Keep a deliberately low-rate,
    // best-effort progress trail. It must never affect the submitted task's control flow: a
    // diagnostic screenshot failure is not a reason to abandon or resubmit a valid Pro turn.
    let lastProgressSnapshotAt = submittedAt;
    let lastBridgeLivenessAt = submittedAt;
    let lastObservableProgressAt = submittedAt;
    let lastObservableSignature = "";
    let accountRateLimitRecorded = false;
    while (Date.now() < answerDeadline) {
      await new Promise((resolve) => setTimeout(resolve, 2_000));
      let answerState;
      try {
        answerState = await answerStateWithUiInterruptionRecovery(target, task.taskId, "answer monitoring");
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        if (!/No tab with (?:given )?id/i.test(message)) throw error;
        if (!boundConversationUrl) {
          throw new BridgeExecutionError(
            "conversation-identity-unresolved",
            "The live submitted project-root tab was reclaimed before its canonical conversation URL hydrated.",
            true
          );
        }
        // The send is already committed and the canonical conversation is known. Reopening that
        // exact URL is read/monitor recovery, not a resubmission, so it preserves at-most-once
        // semantics while surviving Chrome reclaiming a long-running Pro tab.
        tab = await reopenSubmittedTaskConversation(task, boundConversationUrl);
        target.tabId = tab.id;
        attached = true;
        answerState = await answerStateWithUiInterruptionRecovery(target, task.taskId, "answer monitoring after tab reopen");
      }
      const observedCanonicalUrl = canonicalConversationUrl(answerState?.url);
      if (!boundConversationUrl && observedCanonicalUrl) {
        assertAssignedProjectConversation(task, observedCanonicalUrl);
        boundConversationUrl = observedCanonicalUrl;
        await transitionAutomaticTaskSubmission(submissionIdentity, "conversation_bound", {
          conversationUrl: boundConversationUrl,
          userTurnId: submittedUserTurnId
        });
        await recordAutomaticTaskProgress(task, "conversation_bound", {
          conversationUrl: boundConversationUrl,
          userTurnId: submittedUserTurnId
        });
        bridgeLastActivity = `Task ${task.taskId}: canonical conversation hydrated during answer monitoring`;
      } else if (boundConversationUrl && observedCanonicalUrl !== boundConversationUrl) {
        await restoreBoundTaskConversation(tab.id, target, boundConversationUrl);
        answerState = await answerStateWithUiInterruptionRecovery(target, task.taskId, "answer monitoring after conversation restore");
      }
      if (answerState?.errorKind === "account-rate-limited") {
        const rateLimitError = new BridgeExecutionError(
          "account-rate-limited",
          String(answerState?.errorMessage || answerState?.alert || "ChatGPT temporarily limited this account."),
          true
        );
        if (!accountRateLimitRecorded) {
          rateLimitError.miniRouteEvidence = `account-rate-limited | ${rateLimitError.message}`;
          await recordAccountRateLimitIncident(rateLimitError);
          accountRateLimitRecorded = true;
        }
        bridgeLastActivity = `Task ${task.taskId}: retaining submitted conversation during account cooldown`;
        refreshBridgeLiveness(task.taskId, "rate-limit-monitoring");
        if (Date.now() - lastProgressSnapshotAt >= 120_000) {
          lastProgressSnapshotAt = Date.now();
          captureTaskSnapshot(target, task, "rate-limit-progress", answerState).catch((error) => {
            bridgeLastError = `Task ${task.taskId}: rate-limit progress snapshot failed: ${String(error)}`;
          });
        }
        await new Promise((resolve) => setTimeout(resolve, 30_000));
        continue;
      }
      observedGenerating ||= Boolean(answerState?.generating);
      // Keep the durable worker liveness signal fresh during multi-hour Pro work
      // without polling the queue.  Polling here could claim another task while
      // this task owns the only bridge slot; this request only refreshes the
      // enrolled worker heartbeat and is deliberately best-effort.
      if (Date.now() - lastBridgeLivenessAt >= 60_000) {
        lastBridgeLivenessAt = Date.now();
        refreshBridgeLiveness(task.taskId, "monitoring");
      }
      if (Date.now() - lastProgressSnapshotAt >= 120_000) {
        lastProgressSnapshotAt = Date.now();
        captureTaskSnapshot(target, task, "progress", answerState).catch((error) => {
          bridgeLastError = `Task ${task.taskId}: progress snapshot failed: ${String(error)}`;
        });
      }
      let taskPair = findConversationTaskTurn(
        answerState?.conversationTurns,
        prompt,
        undefined,
        submittedUserTurnId
      );
      let taskAnswer = String(taskPair?.assistant?.text ?? "");
      let taskAssistantIsLatest = Boolean(taskPair?.assistant?.turnId)
        && taskPair.assistant.turnId === answerState?.lastAssistantTurnId;
      let taskAnswerComplete = Boolean(taskPair?.assistant?.answerComplete)
        || (taskAssistantIsLatest && Boolean(answerState?.answerComplete));
      let hasNewAnswer = Boolean(taskPair?.assistant) && Boolean(taskAnswer);
      const staleStopCandidate = staleStopCompletionEvidence(answerState, taskAnswer, taskAnswerComplete);
      if (staleStopCandidate) {
        staleStopPolls = taskAnswer === staleStopAnswer ? staleStopPolls + 1 : 1;
        staleStopAnswer = taskAnswer;
      } else {
        staleStopPolls = 0;
        staleStopAnswer = "";
      }
      const staleStopSettled = staleStopPolls >= 8;
      let taskAnswerGenerating = taskAssistantIsLatest && Boolean(answerState?.generating) && !staleStopSettled;
      // Treat actual task-bound state changes as progress. A live extension worker or a
      // permanently visible Stop button alone is not progress: those used to hide a frozen
      // Pro page until the full task timeout elapsed.
      const observableSignature = JSON.stringify({
        userCount: Number(answerState?.userCount ?? 0),
        assistantCount: Number(answerState?.assistantCount ?? 0),
        generating: Boolean(answerState?.generating),
        lastUserTurnId: String(answerState?.lastUserTurnId ?? ""),
        lastAssistantTurnId: String(answerState?.lastAssistantTurnId ?? ""),
        answerComplete: Boolean(taskAnswerComplete),
        taskAnswerTail: taskAnswer.slice(-4_096)
      });
      if (observableSignature !== lastObservableSignature) {
        lastObservableSignature = observableSignature;
        lastObservableProgressAt = Date.now();
      } else if (thinkStallMilliseconds > 0 && Date.now() - lastObservableProgressAt >= thinkStallMilliseconds) {
        await captureTaskSnapshot(target, task, "thinking-stalled", answerState).catch((error) => {
          bridgeLastError = `Task ${task.taskId}: stalled-task snapshot failed: ${String(error)}`;
        });
        throw new BridgeExecutionError(
          "thinking-stalled",
          `No task-bound page progress for ${Math.floor(thinkStallMilliseconds / 1_000)} seconds.`,
          true
        );
      }

      // Current Pro can leave its Activity flyout mounted after the visible "Worked for ..."
      // completion. In that state the submitted user turn is still present, the stop control is
      // gone, but the final assistant turn is not mounted under data-message-author-role. A
      // non-interface reload closes the stale flyout and restores the canonical answer DOM.
      const incompleteCompletedAnswer = taskAnswerComplete
        && recoverableInvestigateAnswerIssue(task, taskAnswer);
      const hiddenCompletedAnswer = observedGenerating
        && !answerState?.generating
        && (!hasNewAnswer || incompleteCompletedAnswer)
        && Boolean(canonicalConversationUrl(answerState?.url))
        && Boolean(findConversationTaskTurn(answerState?.conversationTurns, prompt, undefined, submittedUserTurnId)?.user);
      if (hiddenCompletedAnswer) {
        if (!hiddenAnswerSince) hiddenAnswerSince = Date.now();
        const reloadDue = Date.now() - hiddenAnswerSince >= 10_000
          && Date.now() - lastHiddenAnswerReloadAt >= 30_000
          && hiddenAnswerReloads < 3;
        if (reloadDue) {
          const recoveredState = await reloadConversationAnswerState(target, prompt, submittedUserTurnId);
          if (recoveredState) answerState = recoveredState;
          hiddenAnswerReloads += 1;
          lastHiddenAnswerReloadAt = Date.now();
          hiddenAnswerSince = 0;
          observedGenerating ||= Boolean(answerState?.generating);
          taskPair = findConversationTaskTurn(
            answerState?.conversationTurns,
            prompt,
            undefined,
            submittedUserTurnId
          );
          taskAnswer = String(taskPair?.assistant?.text ?? "");
          taskAssistantIsLatest = Boolean(taskPair?.assistant?.turnId)
            && taskPair.assistant.turnId === answerState?.lastAssistantTurnId;
          taskAnswerGenerating = taskAssistantIsLatest && Boolean(answerState?.generating) && !staleStopSettled;
          taskAnswerComplete = Boolean(taskPair?.assistant?.answerComplete)
            || (taskAssistantIsLatest && Boolean(answerState?.answerComplete));
          hasNewAnswer = Boolean(taskPair?.assistant) && Boolean(taskAnswer);
        }
        const recoveryStillNeeded = !hasNewAnswer
          || (taskAnswerComplete && recoverableInvestigateAnswerIssue(task, taskAnswer));
        // Current Extra High research pages can finish with the Activity flyout
        // mounted and expose only a short Decision/source-card assistant node.
        // That node is non-empty, so the old hidden-answer recovery path treated
        // it as the final answer and failed the investigation before the full
        // response or artifact could be collected. Keep the task read-only,
        // reload the canonical conversation, and suppress answer stabilization
        // until the bounded recovery attempts are exhausted.
        if (recoveryStillNeeded && hiddenAnswerReloads < COMPLETED_ANSWER_RECOVERY_MAX_RELOADS) {
          stableAnswer = "";
          stablePolls = 0;
          await new Promise((resolve) => setTimeout(resolve, 1_000));
          continue;
        }
        if (
          recoveryStillNeeded
          && hiddenAnswerReloads >= COMPLETED_ANSWER_RECOVERY_MAX_RELOADS
          && toolContinuationOnlyTurn(answerState, submittedUserTurnId)
        ) {
          await captureTaskSnapshot(target, task, "tool-continuation-stalled", answerState).catch(() => undefined);
          throw new BridgeExecutionError(
            "tool-continuation-stalled",
            "Submitted task completed one or more tool calls but produced no final assistant answer after bounded canonical conversation recovery.",
            true
          );
        }
      } else {
        hiddenAnswerSince = 0;
      }
      // The task-bound turn id can briefly lag the page's streaming state.  Do
      // not stabilize an answer while the page-level Stop control still says
      // generation is active, even when that turn is momentarily not "latest".
      if (
        hasNewAnswer
        && (!Boolean(answerState?.generating) || staleStopSettled)
        && !taskAnswerGenerating
        && taskAnswerComplete
        && (!artifactManifestRequired || hasCompleteGeneratedArtifactManifest(taskAnswer))
      ) {
        if (taskAnswer === stableAnswer) stablePolls += 1;
        else {
          stableAnswer = taskAnswer;
          stablePolls = 1;
        }
        if (stablePolls >= 5) {
          await evaluate(target, `(() => {
            const targetTurnId = ${JSON.stringify(String(taskPair.assistant.turnId ?? ""))};
            const scope = Array.from(document.querySelectorAll('[data-testid^="conversation-turn-"]'))
              .find((turn) => targetTurnId && turn.getAttribute('data-testid') === targetTurnId);
            scope?.scrollIntoView?.({ block: 'end', inline: 'nearest' });
            return Boolean(scope);
          })()`).catch(() => false);
          await new Promise((resolve) => setTimeout(resolve, 1_000));
          const settledState = await evaluate(target, ANSWER_STATE_PROBE);
          observedGenerating ||= Boolean(settledState?.generating);
          const settledPair = findConversationTaskTurn(
            settledState?.conversationTurns,
            prompt,
            undefined,
            submittedUserTurnId,
            taskPair.assistant.turnId
          );
          const settledAnswer = String(settledPair?.assistant?.text ?? "");
          const settledAssistantIsLatest = Boolean(settledPair?.assistant?.turnId)
            && settledPair.assistant.turnId === settledState?.lastAssistantTurnId;
          const settledComplete = Boolean(settledPair?.assistant?.answerComplete)
            || (settledAssistantIsLatest && Boolean(settledState?.answerComplete));
          const settledStaleStop = staleStopSettled
            && settledAnswer === stableAnswer
            && staleStopCompletionEvidence(settledState, settledAnswer, settledComplete);
          const settledPageGenerating = Boolean(settledState?.generating) && !settledStaleStop;
          const settledGenerating = settledAssistantIsLatest && settledPageGenerating;
          if (
            settledPageGenerating
            || settledGenerating
            || settledAnswer !== stableAnswer
            || (artifactManifestRequired && !hasCompleteGeneratedArtifactManifest(settledAnswer))
          ) {
            answerState = settledState;
            stableAnswer = settledAnswer;
            stablePolls = 0;
            continue;
          }
          answerState = settledState;
          taskPair = settledPair;
          completedTaskPair = settledPair;
          const observedRoute = await evaluate(target, READ_ONLY_PAGE_PROBE).catch(() => undefined);
          const conversationUrl = canonicalConversationUrl(answerState.url);
          if (!conversationUrl) {
            throw new BridgeExecutionError("conversation-identity-unresolved", "ChatGPT did not expose a canonical conversation URL.", true);
          }
          const conversationTitle = answerState.title && answerState.title !== "ChatGPT"
            ? answerState.title
            : `WebAI ${task.taskId}`;
          const elapsedSeconds = (Date.now() - submittedAt) / 1000;
          // Route policy must run before persistence verification.  A reload can reject a
          // rendered assistant-turn comparison even when the task-bound Activity already proves
          // ordinary Thinking; in that case we need the one allowed XHigh replacement, not a
          // generic persistence error that hides the routing signal.
          const confirmedModelText = await waitForSelectedTaskModel(target, task.modelProfile, 12);
          const activity = await verifyTaskActivity(
            target,
            activityRequirement,
            completedTaskPair?.assistant?.turnId
          );
          const routeSignals = [submittedRouteEvidence, observedRoute?.modelText, confirmedModelText, modelText]
            .filter(Boolean)
            .join(" | ");
          // ChatGPT can silently route a requested Pro turn to Extra High before
          // the send.  Do not call that strict Pro, but it is already the
          // controlled XHigh fallback lane: validate ordinary Thinking and
          // retain it instead of finishing a useful XHigh turn then sending a
          // duplicate XHigh replacement.
          const routedToExtraHigh = task.modelProfile === "chatgpt-pro"
            && task.modelFallback !== true
            && /\bextra\s+high\b/i.test(routeSignals)
            && !/\b(?:gpt[-\s]?[\d.]+\s+)?pro\b/i.test(routeSignals);
          const routedExtraHighActivity = routedToExtraHigh
            ? await verifyTaskActivity(target, "thinking-evidence", completedTaskPair?.assistant?.turnId)
            : undefined;
          const compositeProVerified = activityRequirement === "pro-thinking"
            && activity.verified !== true
            && submittedProThinking.verified === true
            && Boolean(confirmedModelText)
            && observedGenerating
            && Number.isFinite(activity.durationSeconds)
            && Number(activity.durationSeconds) >= MIN_STRICT_PRO_ACTIVITY_SECONDS;
          const verifiedActivity = routedToExtraHigh
            ? routedExtraHighActivity
            : compositeProVerified
            ? {
                verified: true,
                durationSeconds: activity.durationSeconds,
                label: `Task-bound Pro thinking; Worked for ${activity.durationSeconds}s; completed picker=${confirmedModelText}`
              }
            : activity;
          // Activity UI is completion provenance, not answer validity.  Once the
          // bound assistant turn is complete and substantive, a missing Activity
          // control must retain that answer as `unverified`; it must never trigger
          // another submission.  Explicit mini / Extra High route evidence is
          // still reported below as `mismatch`.
          // Compact model controls concatenate the family and effort labels
          // ("5.6 SolExtra High"), so Extra High cannot require a leading word
          // boundary here.  The picker can disappear after completion; retain
          // task-bound submission, generating, and completion probes rather
          // than reducing the verdict to the final picker read alone.
          const selectedExtraHigh = xhighModelEvidence(routeSignals);
          if (
            activityRequirement === "thinking-evidence"
            && task.modelProfile === "chatgpt-thinking-max"
            && !selectedExtraHigh
          ) {
            const xhighReject = new BridgeExecutionError(
              "xhigh-thinking-activity-rejected",
              `XHigh replacement was unusable (${verifiedActivity.label ?? "missing Thinking evidence"}; selected=${routeSignals || "missing Extra High"}).`,
              true
            );
            xhighReject.taskTabId = tab.id;
            xhighReject.activityLabel = verifiedActivity.label;
            throw xhighReject;
          }
          requireSubstantiveInvestigateAnswer(task, stableAnswer);
          const investigateArtifact = await captureInvestigateReport(
            target,
            task,
            completedTaskPair?.assistant?.turnId
          );
          const generatedArtifacts = await captureGeneratedArtifacts(
            target,
            task,
            completedTaskPair?.assistant?.turnId,
            stableAnswer,
            submittedUserTurnId
          );
          // The task-bound answer is the primary research result.  A complete,
          // substantive answer must survive even when ChatGPT omits the
          // requested download control; report that axis as unavailable rather
          // than turning a completed investigation into a failed task.
          const persistedConversation = await verifyPersistedConversation(
            target,
            conversationUrl,
            prompt,
            stableAnswer,
            submittedUserTurnId,
            completedTaskPair?.assistant?.turnId
          );
          // The pre-reopen monitor can transiently stabilize a prefix while ChatGPT is
          // remounting the completed assistant turn. Once persistence verification has rebound the
          // same canonical conversation and assistant turn, prefer the more complete persisted text.
          stableAnswer = preferPersistedAssistantAnswer(stableAnswer, persistedConversation.pair);
          const explicitMiniRoute = /\bmini\b/i.test(routeSignals);
          // A controlled XHigh replacement has already been selected by the
          // local fallback controller. It must retain mismatch provenance even
          // if the ChatGPT page does not independently expose an Extra High
          // route label during its final-state probe.
          const controlledExtraHighFallback = task.modelFallback === true;
          const selectedControlledExtraHigh = controlledExtraHighFallback
            && selectedExtraHigh;
          const directExtraHigh = task.modelProfile === "chatgpt-thinking-max"
            && selectedExtraHigh
            && task.modelFallback !== true;
          const provenance = explicitMiniRoute || routedToExtraHigh || selectedControlledExtraHigh
            ? "mismatch"
            : directExtraHigh && verifiedActivity.verified
              ? "xhigh_verified"
            : activityRequirement === "pro-thinking" && Boolean(confirmedModelText) && verifiedActivity.verified
              ? "pro_verified"
              : "unverified";
          if (explicitMiniRoute || routedToExtraHigh) {
            const incident = explicitMiniRoute
              ? markMiniRouteEvidence(new Error("visible mini route"), routeSignals)
              : Object.assign(new Error("visible Extra High route"), { miniRouteEvidence: routeSignals });
            await recordMiniRouteIncident(incident).catch((error) => {
              bridgeLastError = `Visible non-Pro route was recorded as a provenance mismatch, but circuit persistence failed: ${String(error)}`;
            });
          }
          const activitySeconds = verifiedActivity.durationSeconds ?? elapsedSeconds;
          if (task.keepOpen !== false) {
            await storeAutomaticTaskTab(task, tab.id, conversationUrl, conversationTitle);
          }
          await captureTaskSnapshot(target, task, "completed", persistedConversation.state).catch((error) => {
            bridgeLastError = `Task ${task.taskId} completed, but completion evidence failed: ${String(error)}`;
          });
          completed = true;
          return {
            answer: stableAnswer,
            modelText: confirmedModelText ?? modelText,
            conversationUrl,
            conversationTitle,
            assistantTurnId: completedTaskPair?.assistant?.turnId,
            appBinding: connectorActivation.appBinding
              ? { ...connectorActivation.appBinding, assistantTurnId: completedTaskPair?.assistant?.turnId }
              : undefined,
            tabId: tab.id,
            tabNonce: task.tabNonce,
            activityVerified: verifiedActivity.verified,
            activityLabel: verifiedActivity.label,
            activityDurationSeconds: activitySeconds,
            provenance,
            requestedModelProfile: directExtraHigh
              ? "chatgpt-thinking-max"
              : (routedToExtraHigh || controlledExtraHighFallback) ? "chatgpt-pro" : undefined,
            effectiveModelProfile: (directExtraHigh || routedToExtraHigh || controlledExtraHighFallback)
              ? "chatgpt-thinking-max"
              : undefined,
            // A picker that silently changes the original Pro task to Extra High
            // is route evidence only.  The already-completed bound answer survives
            // with mismatch provenance; no second conversation is submitted.
            modelFallback: controlledExtraHighFallback || undefined,
            modelFallbackReason: controlledExtraHighFallback ? "strict-pro-activity-rejected" : undefined,
            routeRetryCount: controlledExtraHighFallback ? 0 : undefined,
            artifactStatus: investigateArtifact?.artifactStatus,
            artifactWarning: investigateArtifact?.artifactWarning,
            generatedArtifacts,
            conversationVerified: persistedConversation.verified,
            conversationVerificationLabel: persistedConversation.label
          };
        }
      } else {
        stablePolls = 0;
      }
      if (answerState?.alert && /error|failed|try again|错误|重试/i.test(answerState.alert)) {
        throw chatGptResponseAlertError(answerState.alert, true);
      }
    }
    const timeoutState = await evaluate(target, ANSWER_STATE_PROBE).catch(() => null);
    await stopBoundGenerationIfPresent(target, boundConversationUrl).catch(() => false);
    throw new BridgeExecutionError(
      "timeout",
      "Timed out waiting for the ChatGPT answer: " + JSON.stringify({
        generating: timeoutState?.generating,
        assistantCount: timeoutState?.assistantCount,
        answerBytes: new TextEncoder().encode(String(timeoutState?.answer ?? "")).length,
        alert: String(timeoutState?.alert ?? "").slice(0, 240),
        url: timeoutState?.url
      }),
      true
    );
  } catch (error) {
    if (attached) {
      const errorState = await evaluate(target, ANSWER_STATE_PROBE).catch(() => undefined);
      await captureTaskSnapshot(target, task, "error", {
        ...errorState,
        errorKind: error instanceof BridgeExecutionError ? error.kind : "extension-task-failed",
        errorMessage: error instanceof Error ? error.message : String(error)
      }).catch(() => undefined);
    }
    if (error instanceof BridgeExecutionError) {
      if (submitted) error.submitted = true;
      error.taskTabId = tab.id;
      throw error;
    }
    const wrapped = new BridgeExecutionError("extension-task-failed", error instanceof Error ? error.message : String(error), submitted);
    wrapped.taskTabId = tab.id;
    throw wrapped;
  } finally {
    if (preSubmitSnapshotTimer) clearInterval(preSubmitSnapshotTimer);
    if (attached && !submitted) {
      await withOperationTimeout(
        clearStaleWebAiConnectorDraft(target, taskBoundPrompt(task), task?.requiredApp),
        5_000,
        "stale draft cleanup"
      ).catch(() => undefined);
    }
    if (attached && submitted && !completed) {
      await withOperationTimeout(
        stopBoundGenerationIfPresent(target, boundConversationUrl),
        5_000,
        "task-bound generation cleanup"
      ).catch(() => false);
    }
    if (attached) {
      await withOperationTimeout(chrome.debugger.detach(target), 5_000, "debugger detach").catch(() => undefined);
    }
    await withOperationTimeout(
      forgetActiveTaskTab(task.taskId),
      5_000,
      "active task tab cleanup"
    ).catch(() => undefined);
  }
}

async function closeReportedTaskTab(task, tabId, taskTabOwned = true) {
  if (task.reuseTabNonce || taskTabOwned !== true || !Number.isInteger(tabId)) return;
  await withOperationTimeout(chrome.tabs.remove(tabId), 5_000, "reported task tab close").catch(() => undefined);
}

function extraHighFallbackTask(task, attempt) {
  return {
    ...task,
    model: "chatgpt-thinking-max",
    modelProfile: "chatgpt-thinking-max",
    activityRequirement: "thinking-evidence",
    modelFallback: true,
    submissionAttempt: `xhigh-${attempt}`
  };
}

async function executeExtraHighFallback(task, reason, initialMiniError, incidentAlreadyRecorded = false) {
  const reportAsProFallback = task.modelProfile === "chatgpt-pro";
  // Extra High fallback is allowed only before a task has been submitted.  Once
  // any bound turn was sent, its answer or error must be recovered in place;
  // missing Activity UI is provenance, never permission to send another copy.
  if (initialMiniError?.submitted === true) {
    throw initialMiniError;
  }
  if (initialMiniError) {
    await closeReportedTaskTab(extraHighFallbackTask(task, 1), initialMiniError.taskTabId);
    if (!incidentAlreadyRecorded) {
      await recordMiniRouteIncident(initialMiniError).catch((stateError) => {
        bridgeLastError = `Visible mini route was observed, but circuit persistence failed: ${String(stateError)}`;
      });
    }
  }
  const attempt = 1;
  const executionTask = extraHighFallbackTask(task, attempt);
  const result = await executeAutomaticTask(executionTask);
  if (!reportAsProFallback) return result;
  return {
    ...result,
    requestedModelProfile: "chatgpt-pro",
    effectiveModelProfile: "chatgpt-thinking-max",
    modelFallback: true,
    modelFallbackReason: reason,
    routeRetryCount: attempt - 1
  };
}

async function executeAutomaticTaskWithModelFallback(task) {
  // Recovery is a read-only operation over an already-submitted conversation.
  // It must preserve the original Pro identity and must not be rewritten into
  // a new XHigh submission merely because the route circuit is open.
  if (task.resumeSubmitted === true || task.claimRecovery === true) {
    return executeAutomaticTask(task);
  }
  const circuitDecision = await withOperationTimeout(
    claimMiniRouteCircuit(task),
    10_000,
    "mini-route circuit state"
  ).catch((error) => {
    bridgeLastError = `Mini-route circuit state could not be read: ${String(error)}`;
    // A strict-Pro root request must not hang forever or fall back to a route
    // that the durable circuit may have locked out. Extra High is the safe
    // pre-submit fallback when Chrome storage cannot return the circuit state.
    return task.modelProfile === "chatgpt-pro"
      ? { action: "extra-high", reason: "circuit-state-unavailable" }
      : { action: "unchanged", reason: "circuit-state-unavailable" };
  });
  if (circuitDecision.action === "extra-high") {
    bridgeLastActivity = `Task ${task.taskId}: mini-route circuit open; using Extra High`;
    return executeExtraHighFallback(task, circuitDecision.reason);
  }

  try {
    const result = await executeAutomaticTask(task);
    // A service-worker restart can resume the one already-submitted XHigh
    // replacement through the original native task.  It is already marked as
    // the controlled fallback.
    if (result.modelFallback === true) return result;
    if (task.modelProfile === "chatgpt-pro" && result.provenance === "pro_verified") {
      await recordStrictProRouteSuccess().catch((stateError) => {
        bridgeLastError = `Strict Pro succeeded, but the half-open route circuit could not close: ${String(stateError)}`;
      });
    } else if (task.modelProfile === "chatgpt-pro") {
      bridgeLastActivity = `Task ${task.taskId}: completed answer retained with ${result.provenance ?? "unverified"} provenance`;
    }
    return result;
  } catch (error) {
    // An explicit ChatGPT account-rate-limit response is stronger evidence than
    // a merely fast completion: keep the shared Pro circuit open with the same
    // 10m/20m/40m... backoff used for a visible mini route.  A task already
    // submitted to ChatGPT is deliberately not resent here (its result could
    // still exist); the open circuit makes every *subsequent* root request use
    // XHigh; time alone never re-enables Pro.
    if (error?.kind === "account-rate-limited") {
      error.miniRouteEvidence = `account-rate-limited | ${error.message ?? "ChatGPT account temporarily limited"}`;
      await recordAccountRateLimitIncident(error).catch((stateError) => {
        bridgeLastError = `Account rate limit was observed, but XHigh backoff persistence failed: ${String(stateError)}`;
      });
      bridgeLastActivity = `Task ${task.taskId}: account rate limited; opening XHigh exponential-backoff circuit`;
    }
    if (error?.miniRouteObserved === true) {
      await recordMiniRouteIncident(error).catch((stateError) => {
        bridgeLastError = `Mini route was observed, but circuit persistence failed: ${String(stateError)}`;
      });
      if (error.miniRouteObserved === true && error.submitted !== true) {
        return executeExtraHighFallback(task, "observed-mini-route", error, true);
      }
      throw error;
    }
    throw error;
  }
}

function canRetryBrowserExecution(error, task) {
  return error instanceof BridgeExecutionError
    && [
      "conversation-persistence-reject",
      "connector-activation-failed",
      "connector-unavailable",
      "composer-input-failed",
      "debugger-command-timeout",
      "submit-plan-evidence-failed",
      // This happens before the durable send boundary when Chrome leaves a
      // newly opened ChatGPT tab loading after an extension reload.  It owns
      // no user turn, so retrying the bounded browser-open path is safe.
      "open-tab-timeout",
      "model-route-mismatch",
      "model-unavailable",
      "pro-model-reject"
    ].includes(error.kind)
    && (!["model-route-mismatch", "model-unavailable", "pro-model-reject"].includes(error.kind)
      || task.modelProfile === "chatgpt-pro")
    && error.submitted !== true
    && !task.reuseTabNonce;
}

async function executeAutomaticTaskWithRecovery(task) {
  for (let attempt = 1; attempt <= BROWSER_RECOVERY_MAX_TASK_ATTEMPTS; attempt += 1) {
    try {
      const result = await executeAutomaticTaskWithModelFallback(task);
      if (attempt > 1) {
        result.conversationVerificationLabel = [
          result.conversationVerificationLabel,
          `recovered-after-browser-attempt-${attempt}`
        ].filter(Boolean).join(";");
      }
      return result;
    } catch (error) {
      if (!canRetryBrowserExecution(error, task)) throw error;
      if (attempt >= BROWSER_RECOVERY_MAX_TASK_ATTEMPTS) {
        error.message = `${error.message} (after ${attempt} bounded browser recovery attempts)`;
        throw error;
      }
      await closeReportedTaskTab(task, error.taskTabId);
      const delayMs = Math.min(
        15_000,
        BROWSER_RECOVERY_BASE_DELAY_MS * (2 ** Math.max(0, attempt - 1))
      );
      bridgeLastActivity = `Task ${task.taskId}: ${error.kind}; retrying browser attempt ${attempt + 1}/${BROWSER_RECOVERY_MAX_TASK_ATTEMPTS} in ${delayMs}ms`;
      await new Promise((resolve) => setTimeout(resolve, delayMs));
    }
  }
  throw new BridgeExecutionError(
    "browser-recovery-exhausted",
    "Browser recovery exhausted unexpectedly.",
    true
  );
}

async function bestEffortSubmissionTransition(task, nextState, details = {}) {
  try {
    const identity = await automaticSubmissionIdentity(task);
    const result = await transitionAutomaticTaskSubmission(identity, nextState, details);
    if (["conflict", "invalid-transition"].includes(result.outcome)) {
      bridgeLastError = `Task ${task.taskId}: submission ledger transition ${nextState} returned ${result.outcome}`;
    }
  } catch (error) {
    bridgeLastError = `Task ${task?.taskId ?? "unknown"}: submission ledger transition ${nextState} failed: ${String(error)}`;
  }
}

function canonicalReadOnlyInspectionUrl(value) {
  let parsed;
  try {
    parsed = new URL(String(value ?? ""));
  } catch {
    return "";
  }
  if (parsed.protocol !== "https:" || parsed.hostname !== "chatgpt.com") return "";
  const conversationPath = /^\/c\/[A-Za-z0-9-]+\/?$/.test(parsed.pathname)
    || /^\/g\/g-p-[A-Za-z0-9_-]+\/c\/[A-Za-z0-9-]+\/?$/.test(parsed.pathname);
  if (!conversationPath) return "";
  return `${parsed.origin}${parsed.pathname}`.replace(/\/$/, "");
}

function boundedInspectionTurns(turns) {
  // Read-only inspection is transported through native messaging. The full generated artifact is
  // staged separately on D:, so keep this envelope comfortably below the native-host *field*
  // limit. 48KB was safe for a frame but not for one `answer` field once JSON escaping and the
  // surrounding completion payload were included.
  let remainingCharacters = 16_000;
  // A long project conversation can contain hundreds of turns. Even empty per-turn metadata
  // exceeds native messaging's per-field ceiling, so retain only the current tail needed to bind
  // the most recent user/assistant pair.
  return Array.from(turns ?? []).slice(-4).map((turn) => {
    const source = String(turn?.text ?? "");
    const take = Math.max(0, Math.min(12_000, remainingCharacters));
    const text = source.slice(0, take);
    remainingCharacters -= text.length;
    return {
      index: Number(turn?.index ?? 0),
      turnId: String(turn?.turnId ?? "").slice(0, 256),
      role: String(turn?.role ?? "").slice(0, 32),
      text,
      truncated: source.length > text.length,
      answerComplete: Boolean(turn?.answerComplete)
    };
  });
}

async function openReadOnlyInspectionTab(conversationUrl) {
  let lastError;
  for (let attempt = 1; attempt <= 3; attempt += 1) {
    let reservedTabId;
    let taskTabOwned = false;
    const normalWindows = await withOperationTimeout(
      chrome.windows.getAll({ windowTypes: ["normal"] }),
      15_000,
      "enumerate read-only inspection windows"
    );
    const targetWindow = normalWindows.find((window) => window.focused && Number.isInteger(window.id))
      ?? normalWindows.find((window) => Number.isInteger(window.id));
    let tab;
    if (targetWindow?.id != null) {
      try {
        const windowTabs = await withOperationTimeout(
          chrome.tabs.query({ windowId: targetWindow.id }),
          15_000,
          "enumerate read-only inspection tabs"
        );
        const canonicalTarget = canonicalConversationUrl(conversationUrl);
        const reusable = windowTabs.find((candidate) =>
          !readOnlyInspectionTabReservations.has(candidate.id)
            && canonicalTarget
            && canonicalConversationUrl(candidate.url) === canonicalTarget)
          ?? windowTabs.find((candidate) =>
            !readOnlyInspectionTabReservations.has(candidate.id)
              && /^https:\/\/chatgpt\.com\/?(?:[?#].*)?$/i.test(candidate.url ?? ""));
        if (Number.isInteger(reusable?.id)) {
          reservedTabId = reusable.id;
          readOnlyInspectionTabReservations.add(reservedTabId);
          tab = await withOperationTimeout(
              chrome.tabs.update(reusable.id, { url: conversationUrl, active: true }),
              15_000,
              "reuse read-only inspection tab"
            );
        } else {
          tab = await withOperationTimeout(
              chrome.tabs.create({
                windowId: targetWindow.id,
                url: conversationUrl,
                active: true
              }),
              15_000,
              "create read-only inspection tab"
            );
          if (Number.isInteger(tab?.id)) {
            reservedTabId = tab.id;
            taskTabOwned = true;
            readOnlyInspectionTabReservations.add(reservedTabId);
          }
        }
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        if (Number.isInteger(reservedTabId)) readOnlyInspectionTabReservations.delete(reservedTabId);
        reservedTabId = undefined;
        if (!/No current window/i.test(message)) throw error;
      }
    }
    if (!tab) {
      const createdWindow = await withOperationTimeout(
        chrome.windows.create({
          url: conversationUrl,
          focused: true,
          type: "normal"
        }),
        15_000,
        "create read-only inspection window"
      );
      tab = Array.isArray(createdWindow?.tabs) ? createdWindow.tabs[0] : undefined;
      if (Number.isInteger(tab?.id)) {
        reservedTabId = tab.id;
        taskTabOwned = true;
        readOnlyInspectionTabReservations.add(reservedTabId);
      }
    }
    if (!tab?.id) {
      if (Number.isInteger(reservedTabId)) readOnlyInspectionTabReservations.delete(reservedTabId);
      throw new BridgeExecutionError("open-tab-failed", "Chrome did not return an inspection tab id.", false);
    }
    try {
      const readyTab = await waitForTabReady(tab.id, 45_000);
      return { ...readyTab, taskTabOwned };
    } catch (error) {
      if (Number.isInteger(reservedTabId)) readOnlyInspectionTabReservations.delete(reservedTabId);
      lastError = error;
      const message = error instanceof Error ? error.message : String(error);
      if (!/No tab with (?:given )?id/i.test(message) || attempt === 3) throw error;
      await new Promise((resolve) => setTimeout(resolve, 750 * attempt));
    }
  }
  throw lastError ?? new BridgeExecutionError("open-tab-failed", "Chrome did not retain the inspection tab.", false);
}

function isReadOnlyRecentIndexTask(task) {
  return task?.modelProfile === READ_ONLY_INSPECT_MODEL_PROFILE
    && task?.prompt === READ_ONLY_RECENT_INDEX_PROMPT
    && /^https:\/\/chatgpt\.com\/?(?:[?#].*)?$/i.test(String(task?.parentConversationUrl ?? ""));
}

async function executeReadOnlyRecentConversationIndex(task) {
  const rootUrl = "https://chatgpt.com/";
  const tab = await openReadOnlyInspectionTab(rootUrl);
  const target = { tabId: tab.id };
  let attached = false;
  try {
    await attachDebugger(target, "attach read-only recent index tab");
    attached = true;
    const projectRoute = await enterAssignedProjectContext(task, target);
    const deadline = Date.now() + Math.min(45_000, Number(task.timeoutSeconds || 90) * 1_000);
    let page;
    while (Date.now() < deadline) {
      const state = await evaluate(target, READ_ONLY_PAGE_PROBE, 30_000, "recent-index page probe");
      if (state?.loggedIn) {
        page = await evaluate(target, READ_ONLY_RECENT_INDEX_PROBE, 30_000, "recent conversation index probe");
        if (Array.isArray(page?.entries) && page.entries.length > 0) break;
      }
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
    if (!Array.isArray(page?.entries) || page.entries.length === 0) {
      throw new BridgeExecutionError(
        "inspection-recent-index-unavailable",
        "The enrolled ChatGPT session exposed no visible recent-conversation links.",
        false
      );
    }
    const payload = {
      schemaVersion: 1,
      readOnly: true,
      recentIndex: true,
      submitted: false,
      capturedAt: new Date().toISOString(),
      url: String(page?.url ?? projectRoute?.url ?? rootUrl),
      title: String(page.title ?? "").slice(0, 512),
      projectRoute: projectRoute
        ? {
            expected: projectRoute.expected,
            observed: projectRoute.url,
            linkText: projectRoute.linkText,
            entered: projectRoute.atExpected
          }
        : undefined,
      entries: Array.from(page.entries).slice(0, 200)
    };
    return {
      answer: JSON.stringify(payload),
      modelText: "",
      conversationUrl: payload.url,
      conversationTitle: payload.title,
      tabId: tab.id,
      taskTabOwned: tab.taskTabOwned,
      tabNonce: task.tabNonce,
      activityVerified: false,
      activityLabel: "read-only-recent-index",
      conversationVerified: true,
      conversationVerificationLabel: "read-only-recent-index-no-submit"
    };
  } catch (error) {
    if (error && typeof error === "object") {
      error.taskTabId = tab.id;
      error.taskTabOwned = tab.taskTabOwned;
    }
    throw error;
  } finally {
    if (attached) await chrome.debugger.detach(target).catch(() => undefined);
    readOnlyInspectionTabReservations.delete(tab.id);
  }
}

async function executeReadOnlyConversationInspectionImpl(task) {
  if (isReadOnlyRecentIndexTask(task)) {
    return executeReadOnlyRecentConversationIndex(task);
  }
  const conversationUrl = canonicalReadOnlyInspectionUrl(task?.parentConversationUrl);
  if (!conversationUrl) {
    throw new BridgeExecutionError(
      "inspection-url-invalid",
      "Read-only inspection requires a canonical ChatGPT conversation URL.",
      false
    );
  }
  const tab = await openReadOnlyInspectionTab(conversationUrl);
  const target = { tabId: tab.id };
  let attached = false;
  try {
    await attachDebugger(target, "attach read-only inspection tab");
    attached = true;

    const loadDeadline = Date.now() + Math.min(45_000, Number(task.timeoutSeconds || 90) * 1_000);
    let answerState;
    let inspectionReloaded = false;
    while (Date.now() < loadDeadline) {
      try {
        answerState = await evaluate(target, ANSWER_STATE_PROBE, 30_000, "read-only answer-state probe");
      } catch (error) {
        if (inspectionReloaded) throw error;
        await chrome.debugger.sendCommand(target, "Page.reload", { ignoreCache: false });
        inspectionReloaded = true;
        await new Promise((resolve) => setTimeout(resolve, 1_000));
        continue;
      }
      if (Number(answerState?.userCount) > 0 && Number(answerState?.assistantCount) > 0) break;
      if (!inspectionReloaded && Number(answerState?.userCount) > 0 && !answerState?.generating) {
        await chrome.debugger.sendCommand(target, "Page.reload", { ignoreCache: false });
        inspectionReloaded = true;
        await new Promise((resolve) => setTimeout(resolve, 1_000));
        continue;
      }
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
    if (!(Number(answerState?.userCount) > 0) || !(Number(answerState?.assistantCount) > 0)) {
      throw new BridgeExecutionError(
        "inspection-conversation-unavailable",
        "The target conversation did not expose a readable user/assistant turn pair in the enrolled Chrome session.",
        false
      );
    }


    if (task?.prompt === READ_ONLY_XHIGH_PROJECT_ROOT_PROBE) {
      const seedModel = await readSelectedTaskModel(target, "chatgpt-thinking-max");
      if (!seedModel || !xhighModelEvidence(seedModel)) {
        throw new BridgeExecutionError("xhigh-seed-not-verified", `Seed conversation is not explicit XHigh: ${seedModel || "unavailable"}`, false);
      }
      const projectLink = await evaluate(target, `(() => {
        const visible = (element) => {
          if (!element) return false;
          const style = getComputedStyle(element);
          const box = element.getBoundingClientRect();
          return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
        };
        const links = Array.from(document.querySelectorAll('a[href]')).filter(visible);
        const entry = links.find((item) => /open .*project/i.test(item.getAttribute('aria-label') || '') && /\\/project(?:$|[?#])/.test(item.href))
          || links.find((item) => /\\/g\\/g-p-[^/]+\\/project(?:$|[?#])/.test(item.href));
        if (!entry) return null;
        const box = entry.getBoundingClientRect();
        return { href: entry.href, text: (entry.textContent || '').trim().replace(/\\s+/g, ' ').slice(0,160), point: { x: box.left + box.width/2, y: box.top + box.height/2 } };
      })()`);
      if (!projectLink?.point) {
        throw new BridgeExecutionError("xhigh-project-link-missing", "Seed conversation exposed no visible project-home link.", false);
      }
      await chrome.storage.local.set({
        [XHIGH_SEED_BINDING_KEY]: {
          schemaVersion: 1,
          conversationUrl,
          projectUrl: projectLink.href,
          projectName: String(projectLink.text ?? '').trim() || 'Research',
          modelText: seedModel,
          verifiedAt: new Date().toISOString()
        }
      });
      await dispatchTrustedClick(target, projectLink.point);
      const navigationDeadline = Date.now() + 20_000;
      let rootState;
      while (Date.now() < navigationDeadline) {
        await new Promise((resolve) => setTimeout(resolve, 400));
        rootState = await evaluate(target, `(() => {
          const visible = (element) => {
            if (!element) return false;
            const style = getComputedStyle(element);
            const box = element.getBoundingClientRect();
            return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
          };
          const composer = [document.querySelector('#prompt-textarea'), document.querySelector('[data-testid="composer"] [contenteditable="true"]')].find(visible);
          const userCount = Array.from(document.querySelectorAll('[data-message-author-role="user"]')).filter(visible).length;
          const assistantCount = Array.from(document.querySelectorAll('[data-message-author-role="assistant"]')).filter(visible).length;
          const controls = [...new Set([
            ...document.querySelectorAll('button.__composer-pill[aria-haspopup="menu"]'),
            ...document.querySelectorAll('[data-testid="model-switcher-dropdown-button"]'),
            ...document.querySelectorAll('button[aria-label*="Model"][aria-haspopup], button[aria-label*="model"][aria-haspopup]')
          ])].filter(visible).map((entry) => ({
            text: (entry.textContent || '').trim().replace(/\\s+/g, ' ').slice(0,160),
            ariaLabel: (entry.getAttribute('aria-label') || '').slice(0,240),
            testId: entry.getAttribute('data-testid')
          }));
          const navigationControls = Array.from(document.querySelectorAll('a[href],button,[role="button"]')).filter(visible)
            .map((entry) => ({
              text: (entry.textContent || '').trim().replace(/\\s+/g, ' ').slice(0,160),
              ariaLabel: (entry.getAttribute('aria-label') || '').slice(0,240),
              testId: entry.getAttribute('data-testid') || '',
              href: (entry.getAttribute('href') || '').slice(0,512)
            }))
            .filter((entry) => /new chat|new conversation|project|research/i.test(entry.text + ' ' + entry.ariaLabel))
            .slice(0,40);
          return { url: location.href, readyState: document.readyState, composerReady: Boolean(composer), userCount, assistantCount, modelControls: controls, navigationControls };
        })()`);
        if (/\/g\/g-p-[^/]+\/project(?:$|[?#])/.test(String(rootState?.url ?? '')) && rootState?.readyState === 'complete' && rootState?.composerReady) break;
      }
      const rootModel = await readSelectedTaskModel(target, "chatgpt-thinking-max");
      const newChat = await evaluate(target, `(() => {
        const visible = (element) => {
          if (!element) return false;
          const style = getComputedStyle(element);
          const box = element.getBoundingClientRect();
          return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
        };
        const entries = Array.from(document.querySelectorAll('a[href],button,[role="button"]')).filter(visible);
        const item = entries.find((entry) => entry.getAttribute('data-testid') === 'create-new-chat-button')
          || entries.find((entry) => /^New chat$/i.test((entry.getAttribute('aria-label') || '').trim()))
          || entries.find((entry) => /^New chat(?:CtrlShiftO)?$/i.test((entry.textContent || '').trim().replace(/\\s+/g, ' ')));
        if (!item) return null;
        const box = item.getBoundingClientRect();
        return { point: { x: box.left + box.width / 2, y: box.top + box.height / 2 } };
      })()`);
      let blankState = null;
      let blankModel = null;
      if (newChat?.point) {
        await dispatchTrustedClick(target, newChat.point);
        const blankDeadline = Date.now() + 20_000;
        while (Date.now() < blankDeadline) {
          await new Promise((resolve) => setTimeout(resolve, 400));
          blankState = await evaluate(target, `(() => {
            const visible = (element) => {
              if (!element) return false;
              const style = getComputedStyle(element);
              const box = element.getBoundingClientRect();
              return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
            };
            const composer = [document.querySelector('#prompt-textarea'), document.querySelector('[data-testid="composer"] [contenteditable="true"]')].find(visible);
            return {
              url: location.href,
              readyState: document.readyState,
              composerReady: Boolean(composer),
              userCount: Array.from(document.querySelectorAll('[data-message-author-role="user"]')).filter(visible).length,
              assistantCount: Array.from(document.querySelectorAll('[data-message-author-role="assistant"]')).filter(visible).length
            };
          })()`);
          if (blankState?.readyState === 'complete' && blankState?.composerReady && !canonicalConversationUrl(blankState?.url ?? '')) break;
        }
        blankModel = await waitForSelectedTaskModel(target, "chatgpt-thinking-max", 10);
      }
      const payload = {
        schemaVersion: 1, readOnly: true, submitted: false, kind: 'xhigh-project-root-inheritance',
        seedUrl: conversationUrl, seedModel, projectUrl: String(rootState?.url ?? ''),
        projectLink: projectLink.href, rootModel: rootModel ?? null,
        rootXHighVerified: Boolean(rootModel && xhighModelEvidence(rootModel)),
        rootUserCount: Number(rootState?.userCount ?? -1), rootAssistantCount: Number(rootState?.assistantCount ?? -1),
        rootModelControls: Array.from(rootState?.modelControls ?? []).slice(0,20),
        rootNavigationControls: Array.from(rootState?.navigationControls ?? []).slice(0,40),
        blankNewChatAvailable: Boolean(newChat?.point),
        blankUrl: String(blankState?.url ?? ''),
        blankModel: String(blankModel ?? ''),
        blankXHighVerified: Boolean(blankModel && xhighModelEvidence(blankModel)),
        blankUserCount: Number(blankState?.userCount ?? -1),
        blankAssistantCount: Number(blankState?.assistantCount ?? -1)
      };
      return {
        answer: JSON.stringify(payload),
        modelText: String(rootModel ?? ''),
        conversationUrl: conversationUrl, conversationTitle: String(answerState?.title ?? 'XHigh root inheritance probe'),
        tabId: tab.id, taskTabOwned: tab.taskTabOwned, tabNonce: task.tabNonce,
        activityVerified: false, activityLabel: 'read-only-xhigh-project-root-inheritance', activityDurationSeconds: null,
        conversationVerified: true, conversationVerificationLabel: 'read-only-xhigh-project-root-inheritance-no-submit'
      };
    }
    const page = await evaluate(target, `(() => ({
      url: location.href,
      title: document.title,
      modelControls: [...new Set([
        ...document.querySelectorAll('button.__composer-pill[aria-haspopup="menu"]'),
        ...document.querySelectorAll('[data-testid="model-switcher-dropdown-button"]'),
        ...document.querySelectorAll('button[aria-label*="Model"][aria-haspopup], button[aria-label*="model"][aria-haspopup]')
      ])].map((entry) => ({
        text: (entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
        ariaLabel: (entry.getAttribute('aria-label') ?? '').slice(0, 240),
        testId: entry.getAttribute('data-testid')
      })),
      navigationControls: Array.from(document.querySelectorAll('a[href], button, [role="button"]'))
        .filter((entry) => {
          const style = getComputedStyle(entry);
          const box = entry.getBoundingClientRect();
          return style.display !== 'none' && style.visibility !== 'hidden' && box.width > 0 && box.height > 0;
        })
        .map((entry) => ({
          text: (entry.textContent ?? '').trim().replace(/\\s+/g, ' ').slice(0, 160),
          ariaLabel: (entry.getAttribute('aria-label') ?? '').slice(0, 240),
          testId: entry.getAttribute('data-testid'),
          href: (entry.getAttribute('href') ?? '').slice(0, 512)
        }))
        .filter((entry) => /new chat|new conversation|project|research/i.test(String(entry.text ?? '') + ' ' + String(entry.ariaLabel ?? '')))
        .slice(0, 80)
    }))()`);
    const activity = await verifyTaskActivity(
      target,
      "pro-thinking",
      answerState.lastAssistantTurnId
    );
    const activityFlyout = await evaluate(target, `(() => {
      const flyout = document.querySelector('section[data-testid="screen-threadFlyOut"]');
      const text = (flyout?.innerText ?? flyout?.textContent ?? '').trim();
      const allLines = text.split(/\\r?\\n/).map((line) => line.trim()).filter(Boolean);
      const takeWithin = (source, budget) => {
        const selected = [];
        let used = 0;
        for (const line of source) {
          const bounded = line.slice(0, 4000);
          if (used + bounded.length > budget) break;
          selected.push(bounded);
          used += bounded.length;
        }
        return selected;
      };
      const head = takeWithin(allLines, 160);
      const tail = takeWithin([...allLines].reverse(), 160).reverse();
      const truncated = head.length + tail.length < allLines.length;
      return {
        visible: Boolean(flyout && text),
        lineCount: allLines.length,
        truncated,
        lines: truncated ? [...head, '[... activity middle omitted ...]', ...tail] : allLines
      };
    })()`).catch(() => ({ visible: false, lines: [] }));
    const recoveryReportName = String(task?.requiredReportName ?? "").trim();
    const recoveredReport = recoveryReportName
      ? await captureInvestigateReport(
          target,
          task,
          answerState.lastAssistantTurnId
        )
      : undefined;
    const recoveredReportSummary = recoveredReport
      ? {
          accepted: Boolean(recoveredReport.accepted),
          artifactStatus: String(recoveredReport.artifactStatus ?? "").slice(0, 64),
          artifactWarning: String(recoveredReport.artifactWarning ?? "").slice(0, 160),
          reportName: String(recoveredReport.reportName ?? recoveryReportName).slice(0, 256),
          reportPath: String(recoveredReport.reportPath ?? "").slice(0, 2_000),
          size: Number(recoveredReport.size ?? recoveredReport.length ?? 0)
        }
      : undefined;
    // verifyTaskActivity intentionally keeps rich DOM diagnostics in its rejection label for
    // task-local evidence. Do not put that unbounded diagnostic into the read-only native-message
    // envelope; the inspection caller only needs a compact provenance verdict.
    const inspectionActivity = {
      verified: Boolean(activity?.verified),
      durationSeconds: Number.isFinite(Number(activity?.durationSeconds))
        ? Number(activity.durationSeconds)
        : null,
      label: String(activity?.label ?? "read-only-inspection").slice(0, 600)
    };
    const payload = {
      schemaVersion: 1,
      readOnly: true,
      submitted: false,
      capturedAt: new Date().toISOString(),
      url: canonicalReadOnlyInspectionUrl(page?.url) || conversationUrl,
      title: String(page?.title ?? "").slice(0, 512),
      modelControls: Array.from(page?.modelControls ?? []).slice(0, 20),
      navigationControls: Array.from(page?.navigationControls ?? []).slice(0, 80),
      userCount: Number(answerState.userCount),
      assistantCount: Number(answerState.assistantCount),
      generating: Boolean(answerState.generating),
      lastUserTurnId: answerState.lastUserTurnId,
      lastAssistantTurnId: answerState.lastAssistantTurnId,
      activity: inspectionActivity,
      activityFlyout,
      recoveredReport: recoveredReportSummary,
      turns: boundedInspectionTurns(answerState.conversationTurns)
    };
    return {
      answer: JSON.stringify(payload),
      modelText: Array.from(page?.modelControls ?? []).map((entry) => entry?.text).filter(Boolean).join(" | ").slice(0, 256),
      conversationUrl: payload.url,
      conversationTitle: payload.title,
      tabId: tab.id,
      taskTabOwned: tab.taskTabOwned,
      tabNonce: task.tabNonce,
      activityVerified: inspectionActivity.verified,
      activityLabel: inspectionActivity.label.slice(0, 256),
      activityDurationSeconds: inspectionActivity.durationSeconds,
      conversationVerified: true,
      conversationVerificationLabel: "read-only-inspection-no-submit"
    };
  } catch (error) {
    if (error && typeof error === "object") {
      error.taskTabId = tab.id;
      error.taskTabOwned = tab.taskTabOwned;
    }
    throw error;
  } finally {
    if (attached) await chrome.debugger.detach(target).catch(() => undefined);
    readOnlyInspectionTabReservations.delete(tab.id);
  }
}

async function executeReadOnlyConversationInspection(task) {
  // The CLI's inspection request has a deliberately short deadline.  Individual
  // DOM probes and artifact capture can otherwise outlive that caller, leaving
  // the single-worker pool occupied by a read-only task long after the caller
  // has received its timeout.  Bound the whole inspection below the caller's
  // deadline so processAutomaticTask can send a terminal failure and release
  // the slot.  This path never submits a prompt.
  const requestedMilliseconds = Number(task?.timeoutSeconds || 90) * 1_000;
  const timeoutMilliseconds = Math.max(
    20_000,
    Math.min(60_000, requestedMilliseconds - 25_000)
  );
  return withOperationTimeout(
    executeReadOnlyConversationInspectionImpl(task),
    timeoutMilliseconds,
    "read-only conversation inspection"
  );
}

async function processAutomaticTask(task) {
  const readOnlyInspection = task?.modelProfile === READ_ONLY_INSPECT_MODEL_PROFILE;
  let submitted = false;
  try {
    const result = readOnlyInspection
      ? await executeReadOnlyConversationInspection(task)
      : await executeAutomaticTaskWithRecovery(task);
    submitted = !readOnlyInspection;
    await withOperationTimeout(nativeBridgeRequest("complete-extension-task", {
      taskId: task.taskId,
      nonce: task.nonce,
      taskOk: true,
      submitted,
      // Keep this envelope within the native-host field and frame limits.  Rich
      // diagnostics stay in task-local snapshots; terminal delivery needs only
      // the bounded canonical result.
      // Inspection payloads are JSON strings and can expand substantially
      // after escaping. Native messaging has a stricter per-field limit than
      // ordinary task answers, so keep read-only observations compact; their
      // purpose is recovery/provenance, not transporting a full transcript.
      // Native messaging applies its smaller per-field ceiling after JSON
      // escaping.  A nominal 8KiB inspection JSON can exceed that ceiling
      // because it contains quoted conversation snippets.  Two KiB still
      // preserves the leading identity, Activity verdict, and generation
      // state while reliably leaving room for envelope encoding.
      answer: readOnlyInspection
        ? compactReadOnlyInspectionAnswer(result.answer)
        : boundedTerminalField(result.answer, 512 * 1024),
      modelText: boundedTerminalField(result.modelText, 256),
      conversationUrl: boundedTerminalField(result.conversationUrl, 2048),
      conversationTitle: boundedTerminalField(result.conversationTitle, 512),
      assistantTurnId: boundedTerminalField(result.assistantTurnId, 256),
      appBinding: result.appBinding,
      tabId: result.tabId,
      tabNonce: result.tabNonce,
      activityVerified: result.activityVerified,
      activityLabel: boundedTerminalField(result.activityLabel, 256),
      activityDurationSeconds: result.activityDurationSeconds,
      conversationVerified: result.conversationVerified,
      conversationVerificationLabel: boundedTerminalField(result.conversationVerificationLabel, 256),
      requestedModelProfile: boundedTerminalField(result.requestedModelProfile, 128),
      effectiveModelProfile: boundedTerminalField(result.effectiveModelProfile, 128),
      modelFallback: result.modelFallback,
      modelFallbackReason: boundedTerminalField(result.modelFallbackReason, 256),
      routeRetryCount: result.routeRetryCount,
      routeDiagnosticLabel: boundedTerminalField(result.routeDiagnosticLabel, 1024),
      provenance: result.provenance,
      artifactStatus: result.artifactStatus,
      artifactWarning: boundedTerminalField(result.artifactWarning, 2048),
      generatedArtifacts: Array.isArray(result.generatedArtifacts)
        ? result.generatedArtifacts.slice(0, 8)
        : undefined,
      surfaceVersion: CHATGPT_SURFACE_VERSION
    }), 15_000, "successful terminal task report");
    if (!readOnlyInspection) {
      await bestEffortSubmissionTransition(task, "completed", {
        conversationUrl: result.conversationUrl
      });
    }
    if (task.keepOpen === false) {
      await closeReportedTaskTab(task, result.tabId, readOnlyInspection ? result.taskTabOwned : true);
    }
    bridgeLastActivity = `Completed ${task.taskId}`;
    bridgeLastError = undefined;
  } catch (error) {
    submitted = readOnlyInspection
      ? false
      : error instanceof BridgeExecutionError ? error.submitted : submitted;
    await withOperationTimeout(nativeBridgeRequest("complete-extension-task", {
      taskId: task.taskId,
      nonce: task.nonce,
      taskOk: false,
      submitted,
      errorKind: error instanceof BridgeExecutionError ? error.kind : "extension-task-failed",
      taskError: boundedNativeTaskError(error instanceof Error ? error.message : error),
      conversationUrl: error?.conversationUrl,
      conversationTitle: error?.conversationTitle,
      conversationVerified: error?.conversationVerified,
      conversationVerificationLabel: error?.conversationVerificationLabel,
      routeRetryCount: error?.routeRetryCount,
      routeDiagnosticLabel: error?.routeDiagnosticLabel
    }), 15_000, "failed terminal task report").catch((reportError) => {
      bridgeLastError = `Task failed and reporting also failed: ${String(reportError)}`;
    });
    if (!readOnlyInspection) {
      await bestEffortSubmissionTransition(task, "failed", {
        conversationUrl: error?.conversationUrl,
        errorKind: error instanceof BridgeExecutionError ? error.kind : "extension-task-failed"
      });
    }
    await closeReportedTaskTab(task, error?.taskTabId, readOnlyInspection ? error?.taskTabOwned : true);
    throw error;
  }
}

function ensureBridgePool() {
  if (bridgePool) return bridgePool;
  bridgePool = WebAiBridgePool.createBridgeTaskPool({
    maxConcurrency: automaticBridgeMaxConcurrency,
    claimTask: async () => {
      // Native claims survive MV3 suspension, while this pool's active set
      // does not. Tell the host which claims this live worker already owns so
      // it can recover only orphaned claims and use remaining slots for fresh
      // pending tasks.
      const activeTaskIds = ensureBridgePool().snapshot().activeTaskIds;
      const response = await nativeBridgeRequest("poll-extension-task", { activeTaskIds });
      return response?.result?.task ?? null;
    },
    processTask: processAutomaticTask,
    onTaskError: (error, task) => {
      const taskPrefix = task?.taskId ? `Task ${task.taskId}: ` : "";
      bridgeLastError = `${taskPrefix}${error instanceof Error ? error.message : String(error)}`;
      void persistAutomaticBridgeStatus();
    },
    onStateChange: (state) => {
      // State transitions are the authoritative task-level liveness signal.
      // Persist them so an external steward does not mistake a stale reload
      // receipt for an idle bridge while a worker is actively claiming work.
      if (automaticBridgeEnabled) void persistAutomaticBridgeStatus();
      if (!automaticBridgeEnabled && state.activeTasks === 0 && nativeBridgePort) {
        disconnectNativeBridge();
      }
    }
  });
  return bridgePool;
}

async function automaticBridgeTick() {
  if (!automaticBridgeEnabled) return;
  try {
    await ensureBridgePool().fill();
  } catch (error) {
    bridgeLastError = error instanceof Error ? error.message : String(error);
  }
}

async function setAutomaticBridge(enabled) {
  if (enabled === true) await requirePrivacyConsent();
  automaticBridgeEnabled = Boolean(enabled);
  await chrome.storage.local.set({ automaticBridgeEnabled });
  const pool = ensureBridgePool();
  pool.setEnabled(automaticBridgeEnabled);
  if (!automaticBridgeEnabled) {
    if (bridgePollTimer) clearInterval(bridgePollTimer);
    bridgePollTimer = undefined;
    await chrome.alarms.clear(AUTOMATIC_BRIDGE_ALARM);
    const state = pool.snapshot();
    if (state.activeTasks === 0) disconnectNativeBridge();
    else bridgeLastActivity = `Draining ${state.activeTasks} active task(s)`;
  } else {
    ensureNativeBridgePort();
    chrome.alarms.create(AUTOMATIC_BRIDGE_ALARM, { periodInMinutes: 0.5 });
    if (!bridgePollTimer) bridgePollTimer = setInterval(automaticBridgeTick, 2_000);
    // MV3 may suspend a worker as soon as the popup message resolves.  Do not
    // fire-and-forget the first poll: it is the only opportunity to reclaim an
    // already-submitted conversation after a reload, and the native host call
    // itself is the liveness proof (not a separately awaited heartbeat).
    await automaticBridgeTick();
    await persistAutomaticBridgeStatus();
  }
  return automaticBridgeStatus();
}

async function setAutomaticBridgeConcurrency(value) {
  automaticBridgeMaxConcurrency = WebAiBridgePool.normalizeBridgeConcurrency(
    value,
    automaticBridgeMaxConcurrency
  );
  await chrome.storage.local.set({ automaticBridgeMaxConcurrency });
  ensureBridgePool().setMaxConcurrency(automaticBridgeMaxConcurrency);
  if (automaticBridgeEnabled) void automaticBridgeTick();
  return automaticBridgeStatus();
}

async function automaticBridgeStatus() {
  const poolState = ensureBridgePool().snapshot();
  const stored = await chrome.storage.local.get(MINI_ROUTE_CIRCUIT_STORAGE_KEY);
  const miniRouteCircuit = WebAiMiniRouteCircuit.normalizeState(stored[MINI_ROUTE_CIRCUIT_STORAGE_KEY]);
  const now = Date.now();
  const circuitStatus = miniRouteCircuit.streak === 0
    ? "closed"
    : now < miniRouteCircuit.avoidUntilMs
      ? "cooldown"
      : miniRouteCircuit.probeTaskId && now < miniRouteCircuit.probeLeaseUntilMs
        ? "half-open-probe"
        : "half-open-ready";
  const consent = await privacyConsentStatus();
  return {
    privacyConsentGranted: consent.granted,
    privacyConsentVersion: consent.acceptedVersion,
    privacyConsentRequiredVersion: consent.requiredVersion,
    enabled: automaticBridgeEnabled,
    connected: Boolean(nativeBridgePort),
    busy: poolState.busy,
    activeTasks: poolState.activeTasks,
    activeTaskIds: poolState.activeTaskIds,
    maxConcurrency: poolState.maxConcurrency,
    availableWorkers: poolState.availableWorkers,
    lastActivity: bridgeLastActivity,
    lastError: bridgeLastError,
    miniRouteCircuit: {
      ...miniRouteCircuit,
      status: circuitStatus,
      avoidUntil: miniRouteCircuit.avoidUntilMs > 0
        ? new Date(miniRouteCircuit.avoidUntilMs).toISOString()
        : null
    }
  };
}

async function persistAutomaticBridgeStatus() {
  const state = await automaticBridgeStatus();
  await nativeBridgeRequest("record-bridge-status", { bridgeState: state });
  return state;
}

async function restoreAutomaticBridge() {
  const stored = await chrome.storage.local.get([
    "automaticBridgeEnabled",
    "automaticBridgeMaxConcurrency",
    "bridgeProfileDirectory",
    PRIVACY_CONSENT_STORAGE_KEY
  ]);
  automaticBridgeMaxConcurrency = WebAiBridgePool.normalizeBridgeConcurrency(
    stored.automaticBridgeMaxConcurrency
  );
  ensureBridgePool().setMaxConcurrency(automaticBridgeMaxConcurrency);
  // Default is intentionally ineligible even if an older extension persisted
  // an enabled bridge bit. Non-Default workers may restore only their explicit
  // opt-in; the native routing policy provides the second fail-closed layer.
  const storedProfile = String(stored.bridgeProfileDirectory || "").trim();
  const consentGranted = Number(stored[PRIVACY_CONSENT_STORAGE_KEY] || 0) >= PRIVACY_CONSENT_VERSION;
  automaticBridgeEnabled = consentGranted
    && storedProfile.toLowerCase() !== "default"
    && stored.automaticBridgeEnabled === true;
  if (automaticBridgeEnabled) {
    await setAutomaticBridge(true);
  } else {
    ensureBridgePool().setEnabled(false);
    await chrome.alarms.clear(AUTOMATIC_BRIDGE_ALARM);
  }
}

chrome.runtime.onStartup.addListener(() => restoreAutomaticBridge().catch(() => undefined));
chrome.runtime.onInstalled.addListener(() => restoreAutomaticBridge().catch(() => undefined));
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm?.name === AUTOMATIC_BRIDGE_ALARM) {
    void restoreAutomaticBridge().then(automaticBridgeTick).catch(() => undefined);
  }
});
restoreAutomaticBridge().catch(() => undefined);

chrome.runtime.onMessage.addListener((message, _sender, sendResponse) => {
  const operation = message?.type === "inspect-chatgpt-read-only"
    ? async () => { await requirePrivacyConsent(); return inspectChatGptTab(); }
    : message?.type === "ping-native-host"
      ? pingNativeHost
      : message?.type === "check-daemon-health"
        ? checkDaemonHealth
        : message?.type === "submit-authorized-pro-math-test"
          ? async () => { await requirePrivacyConsent(); return submitAuthorizedProMathTest(); }
          : message?.type === "set-privacy-consent"
            ? () => setPrivacyConsent(message.accepted === true)
            : message?.type === "privacy-consent-status"
              ? privacyConsentStatus
              : message?.type === "set-automatic-bridge"
                ? () => setAutomaticBridge(message.enabled)
                : message?.type === "set-automatic-bridge-concurrency"
                  ? () => setAutomaticBridgeConcurrency(message.maxConcurrency)
                  : message?.type === "get-bridge-worker-identity"
                    ? getBridgeWorkerIdentity
                    : message?.type === "enroll-bridge-worker"
                      ? async () => { await requirePrivacyConsent(); return enrollBridgeWorker(message.profileDirectory); }
                      : message?.type === "automatic-bridge-status"
                        ? async () => automaticBridgeStatus()
                        : undefined;
  if (!operation) return false;
  operation()
    .then((result) => sendResponse({ ok: true, result }))
    .catch((error) => sendResponse({
      ok: false,
      error: error instanceof Error ? error.message : String(error)
    }));
  return true;
});
