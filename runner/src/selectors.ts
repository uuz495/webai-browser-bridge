// Single-source-of-truth registry for ChatGPT/runner DOM selectors.
//
// WHY THIS FILE EXISTS
// --------------------
// Selector string literals used to be scattered across model.ts, download.ts and
// providers/chatgpt.ts. When ChatGPT's UI drifts, the runner breaks and the fix
// previously meant hunting through three files. Collecting them here makes a UI
// drift a single-point edit.
//
// BEHAVIOR CONTRACT
// -----------------
// These values are byte-identical to the literals they replaced and every array
// preserves its original FALLBACK ORDER. Do not reorder, add, or drop entries
// without intending a behavior change.
//
// Arrays are intentionally plain mutable `string[]` (NOT `as const`): the originals
// these replaced were inferred `string[]`, and re-exporting them as readonly tuples
// would change the public TypeScript type for importers. Keep them `string[]`.
//
// IN-PAGE CLOSURE CAVEAT (read before "fixing" a duplicate)
// ---------------------------------------------------------
// Selectors used INSIDE `page.evaluate()` closures run in the BROWSER, where this
// module is not available (the closure is serialized and shipped to the page).
// Those call sites either receive a selector as an `evaluate` argument or keep the
// literal INLINE with a `// MIRROR: selectors.ts#<name>` comment pointing back here.
// If you change a value here, update its MIRROR copies too — grep `MIRROR:`.

// ---------------------------------------------------------------------------
// Model picker (origin: model.ts)
// ---------------------------------------------------------------------------

// The composer "model pill" / model-switcher trigger button. Fallback order matters.
export const MODEL_BUTTON_SELECTORS = [
  "button.__composer-pill[aria-haspopup='menu']",
  "button[aria-haspopup='menu']:has-text('Pro')",
  "button[aria-haspopup='menu']:has-text('Extended')",
  "button[data-testid='model-switcher-dropdown-button']",
  "[data-testid='model-switcher-dropdown-button']",
  "button[aria-label*='Model'][aria-haspopup]",
  "button[aria-label*='model'][aria-haspopup]",
  "button[aria-label*='ChatGPT'][aria-haspopup]",
];

// Containers that hold the opened model menu. Fallback order matters.
export const MODEL_MENU_SELECTORS = [
  "[role='menu']",
  "[role='listbox']",
  "[data-testid='model-switcher-menu']",
  "[data-radix-menu-content]",
  "[data-radix-popper-content-wrapper] [role='menu']",
  "div[role='dialog'] [role='menu']",
];

// Individual rows/options inside the model menu. Fallback order matters.
export const MENU_ITEM_SELECTORS = [
  "[role='menuitemradio']",
  "[role='menuitem']",
  "[role='option']",
  "[data-radix-collection-item]",
  "button",
];

// ---------------------------------------------------------------------------
// Downloads (origin: download.ts)
// ---------------------------------------------------------------------------

// The generated-file download control in an assistant answer bubble. ChatGPT
// renders it as a <button class="behavior-btn"> whose text is the file name.
// Clicking it opens an in-page preview panel (no CDP download event fires), so it
// is intentionally NOT in the CDP-download-expecting auto-click set below.
// HOWEVER (download.ts FIX C): clicking it is what PROVOKES the frontend's
// /interpreter/download network request that the observer captures, so the capture
// session has a SEPARATE provoke-fallback that clicks it ONLY to trigger that
// request (never to wait for a download). The generated-file BYTES are still
// captured out-of-band via the /interpreter/download request observer + re-fetch.
export const BEHAVIOR_FILE_BUTTON_SELECTOR = "button.behavior-btn";

// Per-file download controls to AUTO-CLICK inside the newest assistant message.
// Fallback order matters. button.behavior-btn is deliberately excluded (see above)
// — clicking it only opens a preview and never produces a download.
export const PER_FILE_DOWNLOAD_SELECTORS = [
  "a[download]",
  "button[aria-label*='Download']",
  "[data-testid*='download']",
];

// Assistant message bubble; download clicks are scoped to the newest one so the
// runner does not also click the user's uploaded-file chips / interpreter echoes.
export const ASSISTANT_MESSAGE_SELECTOR = "[data-message-author-role=\"assistant\"]";

// ---------------------------------------------------------------------------
// Composer / send / attach (origin: providers/chatgpt.ts)
// ---------------------------------------------------------------------------

// The prompt composer. Fallback order matters.
export const COMPOSER_SELECTORS = [
  "#prompt-textarea",
  "div#prompt-textarea[contenteditable='true']",
  "textarea[data-testid='prompt-textarea']",
  "div[contenteditable='true']",
];

// The Send button. Fallback order matters.
export const SEND_BUTTON_SELECTORS = [
  "button[data-testid='send-button']",
  "button[aria-label='Send prompt']",
  "button[aria-label='Send message']",
  "button[aria-label*='Send']",
];

// The attach/upload control opened before locating the file input. Fallback order matters.
export const ATTACH_BUTTON_SELECTORS = [
  "button[aria-label*='Attach']",
  "button[aria-label*='Upload']",
  "button:has-text('Attach')",
  "button:has-text('Upload')",
];

// The native file input used to set upload files.
export const FILE_INPUT_SELECTOR = "input[type='file']";

// Password field, used as an auth-required signal in the auth snapshot.
export const PASSWORD_INPUT_SELECTOR = "input[type='password']";

// Combined Send-button selector used inside page.evaluate() to test send-readiness.
// MIRROR copies live in chatgpt.ts (upload-send-ready, answer-snapshot closures).
export const SEND_READY_QUERY = "button[data-testid=\"send-button\"], button[aria-label*=\"Send\"]";

// Stop / generating control used inside page.evaluate() to detect generation.
// MIRROR copy lives in chatgpt.ts (answer-snapshot closure).
export const STOP_BUTTON_QUERY = "button[aria-label*=\"Stop\"], button[data-testid=\"stop-button\"], [data-testid=\"stop-button\"]";

// Any download control, counted inside page.evaluate() for diagnostics.
// MIRROR copy lives in chatgpt.ts (answer-snapshot closure).
export const DOWNLOAD_CONTROL_QUERY = "a[download], button.behavior-btn, button[aria-label*=\"Download\"], [data-testid*=\"download\"]";
