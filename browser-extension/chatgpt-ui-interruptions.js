(function initWebAiChatGptUiInterruptions(globalScope) {
  "use strict";

  function probeTooManyRequestsInterruption() {
    const visible = (element) => {
      if (!element) return false;
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      return style.display !== "none" && style.visibility !== "hidden" && box.width > 0 && box.height > 0;
    };
    const normalize = (value) => String(value ?? "").trim().replace(/\s+/g, " ");
    const exactTitle = (element) => {
      if (!element) return false;
      const candidates = [
        element,
        ...Array.from(element.querySelectorAll?.('h1, h2, h3, [role="heading"], strong, p, span, div') ?? [])
      ];
      return candidates.some((entry) => /^Too many requests$/i.test(normalize(entry.innerText ?? entry.textContent ?? "")));
    };
    const actionText = (element) => normalize(element.innerText ?? element.textContent ?? element.getAttribute?.("aria-label") ?? element.getAttribute?.("title") ?? "");
    const actions = Array.from(document.querySelectorAll('button, [role="button"]'))
      .filter(visible)
      .filter((entry) => /^Got it$/i.test(actionText(entry)));
    for (const action of actions) {
      let scope = action.closest?.('[role="dialog"], [aria-modal="true"], [role="alert"]') ?? null;
      if (!scope) {
        let candidate = action.parentElement;
        for (let depth = 0; candidate && candidate !== document.body && depth < 8; depth += 1) {
          if (visible(candidate) && exactTitle(candidate)) {
            scope = candidate;
            break;
          }
          candidate = candidate.parentElement;
        }
      }
      if (!scope || !visible(scope) || !exactTitle(scope)) continue;
      const box = action.getBoundingClientRect();
      return {
        kind: "too-many-requests",
        dismissible: true,
        actionLabel: "Got it",
        message: normalize(scope.innerText ?? scope.textContent ?? "").slice(0, 1_000),
        point: { x: box.left + box.width / 2, y: box.top + box.height / 2 }
      };
    }
    return null;
  }

  const PROBE_EXPRESSION = `(${probeTooManyRequestsInterruption.toString()})()`;

  globalScope.WebAiChatGptUiInterruptions = Object.freeze({
    PROBE_EXPRESSION,
    probeTooManyRequestsInterruption
  });
  if (typeof module !== "undefined" && module.exports) module.exports = globalScope.WebAiChatGptUiInterruptions;
})(typeof globalThis !== "undefined" ? globalThis : this);
