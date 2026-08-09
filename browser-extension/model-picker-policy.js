(function initWebAiModelPickerPolicy(global) {
  const POLICIES = Object.freeze({
    thinking: Object.freeze({
      currentPatterns: Object.freeze([
        "^Extra High$",
        "^(?:XHigh|X-High|Heavy)$",
        "^(?:(?:GPT[-\\s]?[\\d.]+\\s*)?Thinking)(?:\\s+(?:Extra High|XHigh|X-High|Heavy))?$",
        "^(?:GPT[-\\s]?)?[\\d.]+\\s+Sol(?:\\s+Extra High)?$"
      ]),
      optionPatterns: Object.freeze([
        "^Extra High$",
        "^(?:XHigh|X-High|Heavy)$",
        "^High$",
        "^(?:Extended|Medium|Standard)$",
        "^(?:(?:GPT[-\\s]?[\\d.]+\\s*)?Thinking)(?:\\s+(?:Extra High|XHigh|X-High|Heavy|High|Extended|Medium|Standard))?$",
        "^(?:GPT[-\\s]?)?[\\d.]+\\s+Sol(?:\\s+Extra High)?$"
      ]),
      gatewayPatterns: Object.freeze(["^(?:Chat|聊天|Instant(?:\\s*\\d+(?:\\.\\d+)*)?)$"]),
      controlPatterns: Object.freeze([
        "^(?:GPT[-\\s]?)?[\\d.]+\\s+Sol(?:\\s+(?:Light|Extra High))?$",
        "^(?:Instant(?:\\s*\\d+(?:\\.\\d+)*)?|Medium|High|Extra High|XHigh|X-High|Heavy|Extended|Standard)$",
        "^(?:Chat|聊天)$",
        "^Pro(?:\\s+(?:Standard|Extended))?$"
      ])
    }),
    chat: Object.freeze({
      currentPatterns: Object.freeze(["^(?:Chat|聊天|Instant(?:\\s*\\d+(?:\\.\\d+)*)?)$"]),
      // The June 2026 page-level surface switch is also labelled "Chat". Never treat that
      // control as a model-menu option; the actual fast model is labelled Instant (optionally
      // followed by its version). Legacy Chat labels remain valid only as the selected composer
      // value above.
      optionPatterns: Object.freeze(["^Instant(?:\\s*\\d+(?:\\.\\d+)*)?$"]),
      gatewayPatterns: Object.freeze([]),
      controlPatterns: Object.freeze(["^(?:Chat|聊天|Instant(?:\\s*\\d+(?:\\.\\d+)*)?)$"])
    }),
    pro: Object.freeze({
      currentPatterns: Object.freeze([
        "^Pro Extended$",
        "^Pro Standard$",
        "^Pro$",
        "^(?:GPT[-\\s]?)?[\\d.]+\\s+Pro(?:\\s+(?:Standard|Extended))?$"
      ]),
      // The current Chat picker can expose a bare "Pro" row as a gateway to the actual
      // Standard / Extended choices. Keep bare Pro valid as a persisted current value for
      // older layouts, but do not rank it as a terminal menu choice before checking whether
      // it opens a second picker stage.
      optionPatterns: Object.freeze([
        "^Pro Extended$",
        "^Pro Standard$",
        "^(?:GPT[-\\s]?)?[\\d.]+\\s+Pro(?:\\s+(?:Standard|Extended))?$"
      ]),
      gatewayPatterns: Object.freeze(["^Pro$"]),
      controlPatterns: Object.freeze([
        "^Pro(?:\\s+(?:Standard|Extended))?$",
        "^(?:GPT[-\\s]?)?[\\d.]+\\s+Pro(?:\\s+(?:Standard|Extended))?$",
        "^(?:Chat|聊天|Instant(?:\\s*\\d+(?:\\.\\d+)*)?)$"
      ])
    })
  });

  function normalizeModelPickerText(value) {
    return String(value ?? "")
      .trim()
      .replace(/\s+/g, " ")
      // React can render the visible "Sol Extra High" label in adjacent spans
      // whose textContent concatenates without a space. Normalize only this
      // exact model/effort boundary; do not fuzzy-match arbitrary Sol tiers.
      .replace(/\bSol(?=Extra High\b)/gi, "Sol ");
  }

  function matchesAnyModelPattern(value, patterns) {
    const normalized = normalizeModelPickerText(value);
    return patterns.some((source) => new RegExp(source, "i").test(normalized));
  }

  function preferredModelOption(value, patterns) {
    const normalized = normalizeModelPickerText(value);
    const rank = patterns.findIndex((source) => new RegExp(source, "i").test(normalized));
    return rank < 0 ? undefined : { text: normalized, rank };
  }

  function modelPickerPolicy(profile) {
    const wanted = profile === "chatgpt-thinking-max"
      ? "thinking"
      : profile === "chatgpt-chat"
        ? "chat"
        : "pro";
    return { wanted, ...POLICIES[wanted] };
  }

  const api = Object.freeze({
    matchesAnyModelPattern,
    modelPickerPolicy,
    normalizeModelPickerText,
    preferredModelOption
  });
  global.WebAiModelPicker = api;
  if (typeof module !== "undefined" && module.exports) module.exports = api;
})(typeof self !== "undefined" ? self : globalThis);
