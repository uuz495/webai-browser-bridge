(function initWebAiSurfaceAdapter(globalScope) {
  "use strict";

  const SURFACE_VERSION = "chatgpt-2026-08-01.1";
  const LOCATORS = Object.freeze({
    composer: Object.freeze(["#prompt-textarea", "[data-testid='composer'] [contenteditable='true']", "textarea[placeholder]"]),
    sendButton: Object.freeze(["button[data-testid='send-button']", "button[aria-label='Send prompt']", "button[aria-label='发送提示']", "button[aria-label='Send']", "button[aria-label='发送']"]),
    modelPicker: Object.freeze(["button[data-testid='model-switcher-dropdown-button']", "button.__composer-pill[aria-haspopup='menu']", "[data-testid='composer'] button[aria-haspopup='menu']"]),
    projectIdentity: Object.freeze(["nav a[href*='/g/g-p-']", "aside a[href*='/g/g-p-']", "a[data-testid*='project'][href]"]),
    latestUserTurn: Object.freeze(["[data-message-author-role='user']", "[data-testid^='conversation-turn-'] [data-message-author-role='user']"]),
    boundAssistantTurn: Object.freeze(["[data-message-author-role='assistant']", "[data-testid^='conversation-turn-'] [data-message-author-role='assistant']"]),
    artifactControls: Object.freeze(["a[download]", "a[href]", "button", "[data-testid*='download']"])
  });

  function fingerprint(probe) {
    return JSON.stringify({
      composer: Boolean(probe?.composerVisible),
      model: Boolean(probe?.modelButtonVisible),
      projectScoped: /\/g\/g-p-/i.test(String(probe?.projectUrl ?? probe?.url ?? "")),
      locale: String(probe?.locale ?? "unknown").slice(0, 32)
    });
  }

  globalScope.WebAiSurfaceAdapter = Object.freeze({ LOCATORS, SURFACE_VERSION, fingerprint });
  if (typeof module !== "undefined" && module.exports) module.exports = globalScope.WebAiSurfaceAdapter;
})(typeof globalThis !== "undefined" ? globalThis : this);
