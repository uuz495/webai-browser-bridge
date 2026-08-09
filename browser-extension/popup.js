const popupQuery = new URLSearchParams(location.search);
if (popupQuery.get("webai-reload") === "1") {
  document.title = "WebAI Extension Reload";
  setTimeout(async () => {
    const enrollWorker = popupQuery.get("enroll-worker") === "1";
    const enrollProfileDirectory = popupQuery.get("enroll-profile-directory");
    const expectedWorkerId = popupQuery.get("expected-worker-id");
    const expectedProfileDirectory = popupQuery.get("expected-profile-directory");
    if (!enrollWorker && (expectedWorkerId || expectedProfileDirectory)) {
      const stored = await chrome.storage.local.get(["bridgeWorkerId", "bridgeProfileDirectory"]);
      if ((expectedWorkerId && stored.bridgeWorkerId !== expectedWorkerId)
          || (expectedProfileDirectory && stored.bridgeProfileDirectory !== expectedProfileDirectory)) {
        document.body.textContent = "This WebAI reload request belongs to a different Chrome profile.";
        return;
      }
    }
    const boundedReloadStep = (operation, timeoutMs = 3_000) => Promise.race([
      Promise.resolve().then(operation),
      new Promise((_, reject) => setTimeout(() => reject(new Error("reload-step-timeout")), timeoutMs))
    ]);
    const reloadWarnings = [];
    if (enrollWorker) {
      try {
        if (!enrollProfileDirectory) throw new Error("missing enroll profile directory");
        const response = await boundedReloadStep(() => chrome.runtime.sendMessage({
          type: "enroll-bridge-worker",
          profileDirectory: enrollProfileDirectory
        }));
        if (!response?.ok
            || response?.result?.profileDirectory !== enrollProfileDirectory
            || typeof response?.result?.workerId !== "string") {
          throw new Error(`worker enrollment was not confirmed: ${JSON.stringify(response)}`);
        }
      } catch (error) {
        reloadWarnings.push(`worker-enrollment:${String(error)}`);
      }
    }
    const requestedBridgeConcurrency = popupQuery.get("bridge-concurrency");
    if (requestedBridgeConcurrency !== null) {
      try {
        const expectedConcurrency = Number(requestedBridgeConcurrency);
        const response = await boundedReloadStep(() => chrome.runtime.sendMessage({
          type: "set-automatic-bridge-concurrency",
          maxConcurrency: expectedConcurrency
        }));
        if (!response?.ok || response?.result?.maxConcurrency !== expectedConcurrency) {
          throw new Error(`bridge concurrency was not applied: ${JSON.stringify(response)}`);
        }
        await boundedReloadStep(() => chrome.runtime.sendMessage({ type: "ping-native-host" }));
      } catch (error) {
        reloadWarnings.push(`bridge-concurrency:${String(error)}`);
      }
    }
    if (popupQuery.get("probe-pro") === "1") {
      try {
        const stored = await boundedReloadStep(() => chrome.storage.local.get("miniRouteCircuit"));
        const state = stored.miniRouteCircuit && typeof stored.miniRouteCircuit === "object"
          ? stored.miniRouteCircuit
          : {};
        if (Number(state.streak) > 0) {
          await boundedReloadStep(() => chrome.storage.local.set({
            miniRouteCircuit: {
              ...state,
              avoidUntilMs: Date.now(),
              probeTaskId: "",
              probeLeaseUntilMs: 0
            }
          }));
        }
      } catch (error) {
        reloadWarnings.push(`pro-probe:${String(error)}`);
      }
    }
    try {
      if (popupQuery.get("disable-bridge") === "1") {
        await boundedReloadStep(() => chrome.runtime.sendMessage({ type: "set-automatic-bridge", enabled: false }));
      } else if (popupQuery.get("enable-bridge") === "1") {
        await boundedReloadStep(() => chrome.runtime.sendMessage({ type: "set-automatic-bridge", enabled: true }));
      }
    } catch (error) {
      reloadWarnings.push(`bridge-state:${String(error)}`);
    }
    if (popupQuery.get("cleanup-task-tabs") === "1") {
      try {
        const stored = await boundedReloadStep(() => chrome.storage.local.get([
          "bridgeTabBindings",
          "bridgeActiveTaskTabs"
        ]));
        const tabs = await boundedReloadStep(() => chrome.tabs.query({ url: "https://chatgpt.com/*" }));
        const nonceTabIds = tabs
          .filter((tab) => typeof tab.url === "string" && /[#&]ckpt=/.test(tab.url))
          .map((tab) => tab.id)
          .filter(Number.isInteger);
        const boundTabIds = Object.values(stored.bridgeTabBindings ?? {})
          .map((binding) => binding?.tabId)
          .filter(Number.isInteger);
        const activeTabIds = Object.values(stored.bridgeActiveTaskTabs ?? {})
          .map((binding) => binding?.tabId)
          .filter(Number.isInteger);
        const taskTabIds = [...new Set([...nonceTabIds, ...boundTabIds, ...activeTabIds])];
        const closeResults = await Promise.allSettled(
          taskTabIds.map((tabId) => boundedReloadStep(() => chrome.tabs.remove(tabId)))
        );
        const rejectedCloses = closeResults.filter((result) => result.status === "rejected").length;
        if (rejectedCloses > 0) reloadWarnings.push(`task-tab-close:${rejectedCloses}`);
        await boundedReloadStep(() => chrome.storage.local.set({
          bridgeTabBindings: {},
          bridgeActiveTaskTabs: {}
        }));
      } catch (error) {
        reloadWarnings.push(`task-tab-cleanup:${String(error)}`);
      }
    }
    document.body.textContent = reloadWarnings.length > 0
      ? `Reloading WebAI extension with warnings: ${reloadWarnings.join(" | ")}`
      : "Reloading WebAI extension…";
    if (popupQuery.get("no-reload") === "1") {
      document.body.textContent = reloadWarnings.length > 0
        ? `WebAI bridge update failed: ${reloadWarnings.join(" | ")}`
        : `WebAI bridge concurrency is ${requestedBridgeConcurrency}.`;
      setTimeout(() => window.close(), 750);
      return;
    }
    chrome.runtime.reload();
  }, 100);
}

const runButton = document.querySelector("#run");
const resultBox = document.querySelector("#result");
const pingButton = document.querySelector("#ping");
const bridgeResultBox = document.querySelector("#bridge-result");
const healthButton = document.querySelector("#health");
const healthResultBox = document.querySelector("#health-result");
const askMathButton = document.querySelector("#ask-math");
const askResultBox = document.querySelector("#ask-result");
const enableBridgeButton = document.querySelector("#enable-bridge");
const disableBridgeButton = document.querySelector("#disable-bridge");
const bridgeConcurrencyInput = document.querySelector("#bridge-concurrency");
const setBridgeConcurrencyButton = document.querySelector("#set-bridge-concurrency");
const autoBridgeResultBox = document.querySelector("#auto-bridge-result");
const profileDirectoryInput = document.querySelector("#profile-directory");
const enrollWorkerButton = document.querySelector("#enroll-worker");
const workerResultBox = document.querySelector("#worker-result");
const privacyConsentInput = document.querySelector("#privacy-consent");
const saveConsentButton = document.querySelector("#save-consent");
const revokeConsentButton = document.querySelector("#revoke-consent");
const privacyResultBox = document.querySelector("#privacy-result");
const privacyGatedButtons = [runButton, askMathButton, enableBridgeButton, enrollWorkerButton];

function applyPrivacyGate(granted) {
  for (const button of privacyGatedButtons) button.disabled = !granted;
  privacyConsentInput.checked = Boolean(granted);
}

async function refreshPrivacyConsent() {
  const response = await chrome.runtime.sendMessage({ type: "privacy-consent-status" });
  const granted = response?.ok === true && response?.result?.granted === true;
  applyPrivacyGate(granted);
  privacyResultBox.textContent = granted
    ? `Consent active (version ${response.result.acceptedVersion}).`
    : "Consent required before ChatGPT task data can be accessed.";
  return granted;
}

saveConsentButton.addEventListener("click", async () => {
  if (!privacyConsentInput.checked) {
    privacyResultBox.textContent = "Check the consent box before saving.";
    applyPrivacyGate(false);
    return;
  }
  saveConsentButton.disabled = true;
  try {
    const response = await chrome.runtime.sendMessage({ type: "set-privacy-consent", accepted: true });
    privacyResultBox.textContent = JSON.stringify(response, null, 2);
    applyPrivacyGate(response?.ok === true && response?.result?.granted === true);
  } finally {
    saveConsentButton.disabled = false;
  }
});

revokeConsentButton.addEventListener("click", async () => {
  revokeConsentButton.disabled = true;
  try {
    const response = await chrome.runtime.sendMessage({ type: "set-privacy-consent", accepted: false });
    privacyResultBox.textContent = JSON.stringify(response, null, 2);
    applyPrivacyGate(false);
    await refreshBridgeState();
  } finally {
    revokeConsentButton.disabled = false;
  }
});

async function refreshWorkerIdentity() {
  const response = await chrome.runtime.sendMessage({ type: "get-bridge-worker-identity" });
  workerResultBox.textContent = JSON.stringify(response, null, 2);
  const directory = response?.result?.profileDirectory;
  if (typeof directory === "string" && directory.trim()) {
    profileDirectoryInput.value = directory;
  }
}

enrollWorkerButton.addEventListener("click", async () => {
  enrollWorkerButton.disabled = true;
  workerResultBox.textContent = "Enrolling…";
  try {
    const response = await chrome.runtime.sendMessage({
      type: "enroll-bridge-worker",
      profileDirectory: profileDirectoryInput.value
    });
    workerResultBox.textContent = JSON.stringify(response, null, 2);
  } catch (error) {
    workerResultBox.textContent = JSON.stringify({ ok: false, error: String(error) }, null, 2);
  } finally {
    enrollWorkerButton.disabled = false;
  }
});

async function refreshBridgeState() {
  const response = await chrome.runtime.sendMessage({ type: "automatic-bridge-status" });
  autoBridgeResultBox.textContent = JSON.stringify(response, null, 2);
  if (response?.result?.maxConcurrency) {
    bridgeConcurrencyInput.value = String(response.result.maxConcurrency);
  }
}

runButton.addEventListener("click", async () => {
  runButton.disabled = true;
  resultBox.textContent = "Checking…";
  try {
    const response = await chrome.runtime.sendMessage({ type: "inspect-chatgpt-read-only" });
    resultBox.textContent = JSON.stringify(response, null, 2);
  } catch (error) {
    resultBox.textContent = JSON.stringify({
      ok: false,
      error: error instanceof Error ? error.message : String(error)
    }, null, 2);
  } finally {
    runButton.disabled = false;
  }
});

healthButton.addEventListener("click", async () => {
  healthButton.disabled = true;
  healthResultBox.textContent = "Checking…";
  try {
    const response = await chrome.runtime.sendMessage({ type: "check-daemon-health" });
    healthResultBox.textContent = JSON.stringify(response, null, 2);
  } catch (error) {
    healthResultBox.textContent = JSON.stringify({
      ok: false,
      error: error instanceof Error ? error.message : String(error)
    }, null, 2);
  } finally {
    healthButton.disabled = false;
  }
});

pingButton.addEventListener("click", async () => {
  pingButton.disabled = true;
  bridgeResultBox.textContent = "Pinging…";
  try {
    const response = await chrome.runtime.sendMessage({ type: "ping-native-host" });
    bridgeResultBox.textContent = JSON.stringify(response, null, 2);
  } catch (error) {
    bridgeResultBox.textContent = JSON.stringify({
      ok: false,
      error: error instanceof Error ? error.message : String(error)
    }, null, 2);
  } finally {
    pingButton.disabled = false;
  }
});

askMathButton.addEventListener("click", async () => {
  askMathButton.disabled = true;
  askResultBox.textContent = "Submitting the authorized test…";
  try {
    const response = await chrome.runtime.sendMessage({ type: "submit-authorized-pro-math-test" });
    askResultBox.textContent = JSON.stringify(response, null, 2);
  } catch (error) {
    askResultBox.textContent = JSON.stringify({
      ok: false,
      error: error instanceof Error ? error.message : String(error)
    }, null, 2);
  } finally {
    askMathButton.disabled = false;
  }
});

enableBridgeButton.addEventListener("click", async () => {
  enableBridgeButton.disabled = true;
  try {
    await chrome.runtime.sendMessage({ type: "set-automatic-bridge", enabled: true });
    await refreshBridgeState();
  } finally {
    enableBridgeButton.disabled = false;
  }
});

disableBridgeButton.addEventListener("click", async () => {
  disableBridgeButton.disabled = true;
  try {
    await chrome.runtime.sendMessage({ type: "set-automatic-bridge", enabled: false });
    await refreshBridgeState();
  } finally {
    disableBridgeButton.disabled = false;
  }
});

setBridgeConcurrencyButton.addEventListener("click", async () => {
  setBridgeConcurrencyButton.disabled = true;
  try {
    const response = await chrome.runtime.sendMessage({
      type: "set-automatic-bridge-concurrency",
      maxConcurrency: Number(bridgeConcurrencyInput.value)
    });
    autoBridgeResultBox.textContent = JSON.stringify(response, null, 2);
    if (response?.result?.maxConcurrency) {
      bridgeConcurrencyInput.value = String(response.result.maxConcurrency);
    }
  } finally {
    setBridgeConcurrencyButton.disabled = false;
  }
});

refreshPrivacyConsent().catch((error) => {
  applyPrivacyGate(false);
  privacyResultBox.textContent = JSON.stringify({ ok: false, error: String(error) }, null, 2);
});
refreshBridgeState().catch((error) => {
  autoBridgeResultBox.textContent = JSON.stringify({ ok: false, error: String(error) }, null, 2);
});
refreshWorkerIdentity().catch((error) => {
  workerResultBox.textContent = JSON.stringify({ ok: false, error: String(error) }, null, 2);
});
