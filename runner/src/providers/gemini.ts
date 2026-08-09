import { mkdir, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { performance } from "node:perf_hooks";
import { effectiveGenerationState, looksLikePureError } from "../answer.ts";
import { startBusyMarker, type BusyMarker } from "../browser-busy.ts";
import { appendWarning, writeOpenedTab, writeReply, writeStatus } from "../contract.ts";
import {
  attachToOpenedTab,
  buildCkptUrl,
  cdpAvailable,
  cdpBrowserInstanceId,
  closeOwnedTabByNonce,
  findLiveTabById,
  newCkptNonce,
  openTabViaCdpRest,
  ownerSessionId,
  type AttachedPage,
} from "../cdp.ts";
import { asBoolean, asPositiveInteger, RunnerError, type ChatGptTask, type OpenedTabRecord } from "../types.ts";

const DEFAULT_GEMINI_URL = "https://gemini.google.com/app";
const DEFAULT_CDP_PORT = 9222;
const DEFAULT_CLOSE_DELAY_SECONDS = 3600;
const DEFAULT_TIMEOUT_MINUTES = 120;
const DEFAULT_THINK_STALL_SECONDS = 1800;
const AUTH_CHECK_TIMEOUT_MS = 30_000;
const AUTH_CHECK_POLL_MS = 500;
const STABLE_POLLS_REQUIRED = 3;

const GEMINI_COMPOSER_SELECTORS = [
  "rich-textarea [contenteditable='true']",
  "rich-textarea textarea",
  "div[role='textbox'][contenteditable='true']",
  "div[contenteditable='true'][aria-label*='Enter']",
  "div[contenteditable='true'][aria-label*='prompt']",
  "div[contenteditable='true']",
  "textarea",
];

const GEMINI_SEND_BUTTON_SELECTORS = [
  "button[aria-label='Send message']",
  "button[aria-label='Send']",
  "button[aria-label*='Send']",
  "button[data-testid*='send']",
  "button:has-text('Send')",
];

export type GeminiAuthState = "ok" | "signed-out" | "region-blocked" | "timeout";

export interface GeminiAuthSnapshot {
  url?: unknown;
  title?: unknown;
  text?: unknown;
  has_composer?: unknown;
  has_password?: unknown;
  has_sign_in?: unknown;
  timed_out?: unknown;
  error?: unknown;
}

export interface GeminiAnswerSnapshot {
  error?: unknown;
  response_count?: unknown;
  response_after_count?: unknown;
  newest_response_text?: unknown;
  has_stop?: unknown;
  generating_signal?: unknown;
  composer_enabled?: unknown;
  send_ready?: unknown;
}

interface GeminiRunConfig {
  cdpPort: number;
  timeoutMinutes: number;
  thinkStallSeconds: number;
  closeDelaySeconds: number;
  keepOpen: boolean;
  baseUrl: string;
  ownerSessionId: string;
}

interface GeminiRunResources {
  openedRecord?: OpenedTabRecord;
  attached?: AttachedPage;
  busyMarker?: BusyMarker;
  cleanupComplete?: boolean;
}

export type AtomicGeminiSubmitStatus =
  | "clicked"
  | "composer-absent"
  | "composer-ambiguous"
  | "prompt-mismatch"
  | "generation-active"
  | "send-absent"
  | "send-disabled"
  | "send-ambiguous";

export interface AtomicGeminiSubmitResult {
  status: AtomicGeminiSubmitStatus;
  detail?: string;
}

export function classifyGeminiAuthSnapshot(snapshot: GeminiAuthSnapshot | null | undefined): GeminiAuthState {
  if (!snapshot || typeof snapshot !== "object") return "timeout";

  const url = String(snapshot.url || "").toLowerCase();
  const title = String(snapshot.title || "").toLowerCase();
  const text = normalizeText(`${String(snapshot.text || "")} ${title}`);
  const hasComposer = Boolean(snapshot.has_composer);
  const hasPassword = Boolean(snapshot.has_password);
  const hasSignIn = Boolean(snapshot.has_sign_in);

  if (matchesRegionBlock(url, text)) return "region-blocked";
  if (matchesSignedOut(url, text, hasPassword, hasSignIn)) return "signed-out";
  if (hasComposer) return "ok";
  if (Boolean(snapshot.timed_out) || snapshot.error) return "timeout";
  return "timeout";
}

export function geminiDomIndicatesAnswerComplete(snapshot: GeminiAnswerSnapshot, beforeResponseCount = 0): boolean {
  if (!snapshot || typeof snapshot !== "object" || snapshot.error) return false;
  if (Boolean(snapshot.has_stop)) return false;

  let after = toInt(snapshot.response_after_count, 0);
  if (after <= 0) {
    after = Math.max(0, toInt(snapshot.response_count, 0) - toInt(beforeResponseCount, 0));
  }
  if (after <= 0) return false;

  const answerText = String(snapshot.newest_response_text || "").trim();
  if (!answerText) return false;

  return Boolean(snapshot.composer_enabled || snapshot.send_ready || !snapshot.generating_signal);
}

export async function geminiAuthCheck(
  page: any,
  options: { timeoutMs?: number; pollMs?: number } = {},
): Promise<GeminiAuthState> {
  const timeoutMs = Math.max(1, toInt(options.timeoutMs, AUTH_CHECK_TIMEOUT_MS));
  const pollMs = Math.max(1, toInt(options.pollMs, AUTH_CHECK_POLL_MS));
  const deadline = Date.now() + timeoutMs;
  let lastState: GeminiAuthState = "timeout";

  while (Date.now() < deadline) {
    const snapshot = await readGeminiAuthSnapshot(page, Math.min(1500, Math.max(250, deadline - Date.now())));
    lastState = classifyGeminiAuthSnapshot(snapshot);
    if (lastState !== "timeout") return lastState;
    await sleep(pollMs);
  }

  return lastState;
}

export async function runGeminiTask(task: ChatGptTask, outDir: string): Promise<void> {
  if (task.provider !== "gemini") {
    throw new RunnerError("bad-task", `unsupported provider for Gemini runner: ${String(task.provider)}`);
  }
  if (typeof task.prompt !== "string" || task.prompt.trim() === "") {
    throw new RunnerError("bad-task", "task prompt must be a non-empty string");
  }

  const config = readRunConfig(task);
  const attachments = readAttachmentPaths(task);
  await mkdir(resolve(outDir), { recursive: true });
  await ensureWarningsFile(outDir);
  await writeStatus(outDir, "starting", { keep_open: config.keepOpen, model: modelName(task) });

  const resources: GeminiRunResources = {};
  try {
    // Every Gemini Web-lane task gets an independent lease before any provider preflight. It is
    // released only by the same cleanup barrier that clears browser and owned-tab resources.
    resources.busyMarker = startBusyMarker("gemini");

    if (attachments.length > 0) {
      const error = new RunnerError(
        "attachments-unsupported",
        "Gemini TypeScript runner v1 supports text-only prompts; attachments are not implemented and were not uploaded.",
      );
      await closeResources(outDir, config.cdpPort, resources, true);
      await writeStatus(outDir, "error", {
        error_kind: error.kind,
        error: error.message,
        message: error.message,
        keep_open: config.keepOpen,
        model: modelName(task),
        cleanup_complete: true,
      });
      throw error;
    }

    if (!(await cdpAvailable(config.cdpPort))) {
      throw new RunnerError("cdp-unavailable", `CDP endpoint is not available on 127.0.0.1:${config.cdpPort}`);
    }
    let browserInstanceId = await cdpBrowserInstanceId(config.cdpPort);
    if (!browserInstanceId) {
      throw new RunnerError(
        "browser-identity-unavailable",
        `Gemini CDP endpoint on 127.0.0.1:${config.cdpPort} did not expose a stable browser instance id`,
        "error",
        { phase: "cdp-probe", submitted: false },
      );
    }
    const nonce = newCkptNonce();
    const targetUrl = buildCkptUrl(config.baseUrl, nonce);
    const openedTab = await openTabViaCdpRest(config.cdpPort, targetUrl);
    const openedRecord: OpenedTabRecord = {
      ...openedTab,
      id: openedTab.id,
      ckpt_nonce: nonce,
      browser_instance_id: browserInstanceId,
      owner_session_id: config.ownerSessionId,
      cdp_port: config.cdpPort,
      keep_open: config.keepOpen,
      close_delay_seconds: config.closeDelaySeconds,
      run_dir: outDir,
      target_url: targetUrl,
      created_at: new Date().toISOString(),
      provider: "gemini",
    };
    resources.openedRecord = openedRecord;
    await writeOpenedTab(outDir, openedRecord);
    const observedBrowserInstanceId = await cdpBrowserInstanceId(config.cdpPort);
    const reboundTab = observedBrowserInstanceId
      ? await findLiveTabById(config.cdpPort, openedTab.id)
      : undefined;
    if (observedBrowserInstanceId && reboundTab) {
      browserInstanceId = observedBrowserInstanceId;
      openedRecord.browser_instance_id = browserInstanceId;
      await writeOpenedTab(outDir, openedRecord);
    }
    const confirmedBrowserInstanceId = await cdpBrowserInstanceId(config.cdpPort);
    if (
      !observedBrowserInstanceId
      || confirmedBrowserInstanceId !== observedBrowserInstanceId
      || !reboundTab
    ) {
      throw new RunnerError(
        "browser-identity-changed",
        "the Gemini CDP browser instance or target changed while opening the owned tab",
        "error",
        { phase: "open-tab", submitted: false, ownedTabNonce: nonce },
      );
    }
    await writeStatus(outDir, "waiting", {
      model: modelName(task),
      opened_tab_id: openedRecord.id,
      keep_open: config.keepOpen,
    });

    const attached = await attachToOpenedTab(config.cdpPort, openedTab, targetUrl, outDir);
    resources.attached = attached;
    const page = attached.page;
    await page.bringToFront?.();
    await waitForPageUsable(page);

    const authState = await geminiAuthCheck(page);
    if (authState !== "ok") throw authStateToError(authState);
    await waitForComposer(page, config.timeoutMinutes);

    await writeStatus(outDir, "running", {
      model: modelName(task),
      opened_tab_id: openedRecord.id,
      keep_open: config.keepOpen,
    });

    const beforeResponseCount = await geminiResponseCount(page);
    const submitStartedAt = performance.now();
    await submitGeminiPrompt(page, task.prompt);
    const answer = await waitForGeminiAnswer(page, {
      beforeResponseCount,
      timeoutMinutes: config.timeoutMinutes,
      thinkStallSeconds: config.thinkStallSeconds,
    });
    const elapsedS = (performance.now() - submitStartedAt) / 1000;

    await writeReply(outDir, ensureTrailingNewline(answer));
    await closeResources(outDir, config.cdpPort, resources, !config.keepOpen);
    await writeStatus(outDir, "done", {
      model: modelName(task),
      result_role: "final",
      activity_verified: false,
      answer_chars: answer.length,
      elapsed_s: elapsedS,
      message: "accepted Gemini answer",
      keep_open: config.keepOpen,
      downloads: [],
      cleanup_complete: true,
    });
  } catch (err) {
    await closeResources(outDir, config.cdpPort, resources, true);
    throw err;
  }
}

function readRunConfig(task: ChatGptTask): GeminiRunConfig {
  return {
    cdpPort: asPositiveInteger(task.cdp_port, DEFAULT_CDP_PORT),
    timeoutMinutes: asPositiveInteger(task.timeout_minutes, DEFAULT_TIMEOUT_MINUTES),
    thinkStallSeconds: asPositiveInteger(task.think_stall_seconds, DEFAULT_THINK_STALL_SECONDS),
    closeDelaySeconds: asPositiveInteger(task.close_delay_seconds, DEFAULT_CLOSE_DELAY_SECONDS),
    keepOpen: asBoolean(task.keep_open, false),
    baseUrl: typeof task.url === "string" && task.url.trim() ? task.url : DEFAULT_GEMINI_URL,
    ownerSessionId: ownerSessionId(),
  };
}

function readAttachmentPaths(task: ChatGptTask): string[] {
  if (task.attachments === undefined) return [];
  if (!Array.isArray(task.attachments)) {
    throw new RunnerError("bad-task", "task attachments must be an array of file paths");
  }
  return task.attachments.map((value, index) => {
    if (typeof value !== "string" || value.trim() === "") {
      throw new RunnerError("bad-task", `task attachment at index ${index} must be a non-empty string path`);
    }
    return value;
  });
}

async function ensureWarningsFile(outDir: string): Promise<void> {
  const path = join(resolve(outDir), "warnings.jsonl");
  await mkdir(resolve(outDir), { recursive: true });
  await writeFile(path, "", { encoding: "utf8", flag: "a" });
}

async function waitForPageUsable(page: any): Promise<void> {
  try {
    await page.waitForLoadState?.("domcontentloaded", { timeout: 15_000 });
  } catch {
    // Gemini is an SPA; auth and composer probing below are authoritative.
  }
}

async function waitForComposer(page: any, timeoutMinutes: number): Promise<void> {
  const deadline = Date.now() + timeoutMinutes * 60_000;
  let lastError: unknown;
  while (Date.now() < deadline) {
    const authState = await geminiAuthCheck(page, { timeoutMs: 1500, pollMs: 300 });
    if (authState === "signed-out" || authState === "region-blocked") throw authStateToError(authState);

    for (const selector of GEMINI_COMPOSER_SELECTORS) {
      try {
        const locator = page.locator(selector).first();
        if ((await locator.count()) > 0 && (await locator.isVisible().catch(() => false))) return;
      } catch (err) {
        lastError = err;
      }
    }
    await sleep(500);
  }
  const suffix = lastError instanceof Error ? ` last error: ${lastError.message}` : "";
  throw new RunnerError("composer-timeout", `Timed out waiting for Gemini composer.${suffix}`);
}

export async function submitGeminiPrompt(page: any, prompt: string): Promise<void> {
  let locator: any;
  for (const selector of GEMINI_COMPOSER_SELECTORS) {
    try {
      const candidate = page.locator(selector).first();
      if ((await candidate.count()) <= 0) continue;
      if (!(await candidate.isVisible().catch(() => false))) continue;
      locator = candidate;
      break;
    } catch {
      // Selecting a composer is pre-mutation; another selector may still identify it.
    }
  }
  if (!locator) {
    throw new RunnerError("composer-submit-failed", "Could not find a visible Gemini composer.");
  }

  try {
    await locator.click({ timeout: 5000 });
    const tagName = await locator.evaluate((el: Element) => el.tagName.toLowerCase()).catch(() => "");
    if (tagName === "textarea") {
      await locator.fill(prompt);
    } else {
      await page.keyboard.insertText(prompt);
    }
  } catch (err) {
    throw new RunnerError(
      "composer-submit-failed",
      `Could not type into the selected Gemini composer: ${errorMessage(err)}`,
      "error",
      { phase: "composer", submitted: false },
    );
  }

  let result: AtomicGeminiSubmitResult;
  try {
    result = await dispatchGeminiSubmitAtomically(page, prompt);
  } catch (err) {
    // page.evaluate can throw after the in-renderer click was dispatched. That uncertainty is a
    // submitted, terminal boundary: never try another selector and never press Enter.
    throw new RunnerError(
      "submit-ambiguous",
      `The atomic Gemini Send operation may have dispatched, but acknowledgement failed: ${errorMessage(err)}`,
      "error",
      { phase: "submit", submitted: true },
    );
  }
  if (result.status !== "clicked") {
    throw new RunnerError(
      result.status === "generation-active" ? "submit-state-ambiguous" : "composer-submit-failed",
      `Atomic Gemini submit refused to dispatch: ${result.status}${result.detail ? ` (${result.detail})` : ""}.`,
      "error",
      { phase: "submit", submitted: false },
    );
  }
}

export async function dispatchGeminiSubmitAtomically(
  page: any,
  prompt: string,
): Promise<AtomicGeminiSubmitResult> {
  return await page.evaluate(
    ({ composerSelectors, sendButtonSelectors, expectedPrompt }: {
      composerSelectors: string[];
      sendButtonSelectors: string[];
      expectedPrompt: string;
    }): AtomicGeminiSubmitResult => {
      const visible = (element: Element): element is HTMLElement => {
        if (!(element instanceof HTMLElement) || !element.isConnected || element.hidden) return false;
        const rect = element.getBoundingClientRect();
        const style = window.getComputedStyle(element);
        return rect.width > 0
          && rect.height > 0
          && style.display !== "none"
          && style.visibility !== "hidden"
          && style.visibility !== "collapse";
      };
      const usableComposer = (element: Element): element is HTMLElement => {
        if (!visible(element)) return false;
        if (element instanceof HTMLTextAreaElement || element instanceof HTMLInputElement) {
          return !element.disabled && !element.readOnly;
        }
        return element.getAttribute("contenteditable") === "true"
          || element.querySelector("[contenteditable='true']") !== null;
      };
      const unique = (selectors: readonly string[], root: ParentNode = document): HTMLElement[] => {
        const seen = new Set<Element>();
        const out: HTMLElement[] = [];
        for (const selector of selectors) {
          for (const element of Array.from(root.querySelectorAll(selector))) {
            if (seen.has(element) || !(element instanceof HTMLElement)) continue;
            seen.add(element);
            out.push(element);
          }
        }
        return out;
      };
      const normalize = (value: string): string => value.replace(/\u00a0/g, " ").replace(/\s+/g, " ").trim();
      const composers = unique(composerSelectors).filter(usableComposer);
      const active = document.activeElement;
      const activeComposers = composers.filter((composer) => active === composer || (active !== null && composer.contains(active)));
      const composer = activeComposers.length === 1
        ? activeComposers[0]!
        : composers.length === 1 ? composers[0]! : undefined;
      if (!composer) return { status: composers.length === 0 ? "composer-absent" : "composer-ambiguous" };

      const observed = composer instanceof HTMLTextAreaElement || composer instanceof HTMLInputElement
        ? composer.value
        : composer.innerText || composer.textContent || "";
      if (normalize(observed) !== normalize(expectedPrompt)) {
        return { status: "prompt-mismatch", detail: normalize(observed).slice(0, 200) };
      }

      const generating = Array.from(document.querySelectorAll(
        'button[aria-label*="Stop"], button[aria-label*="Cancel"], button[data-testid*="stop"], [data-testid*="stop"]',
      )).some(visible);
      if (generating) return { status: "generation-active" };

      const scope = composer.closest("form")
        ?? composer.closest("rich-textarea")?.parentElement
        ?? composer.parentElement
        ?? document.body;
      const buttons = unique(sendButtonSelectors, scope).filter(visible);
      if (buttons.length === 0) return { status: "send-absent" };
      const usable = buttons.filter((element): element is HTMLButtonElement => element instanceof HTMLButtonElement
        && !element.disabled
        && element.getAttribute("aria-disabled") !== "true"
        && element.closest("[inert]") === null
        && window.getComputedStyle(element).pointerEvents !== "none");
      if (usable.length === 0) return { status: "send-disabled" };
      if (usable.length !== 1) return { status: "send-ambiguous" };
      usable[0]!.click();
      return { status: "clicked" };
    },
    {
      composerSelectors: [...GEMINI_COMPOSER_SELECTORS],
      sendButtonSelectors: [...GEMINI_SEND_BUTTON_SELECTORS],
      expectedPrompt: prompt,
    },
  );
}

interface WaitForGeminiAnswerOptions {
  beforeResponseCount: number;
  timeoutMinutes: number;
  thinkStallSeconds: number;
}

async function waitForGeminiAnswer(page: any, options: WaitForGeminiAnswerOptions): Promise<string> {
  const deadline = Date.now() + options.timeoutMinutes * 60_000;
  const stallMs = options.thinkStallSeconds * 1000;
  let lastText = "";
  let lastChangeAt = Date.now();
  let stablePollsSeen = 0;
  let mismatchStartedAt: number | undefined;

  while (Date.now() < deadline) {
    const authState = await geminiAuthCheck(page, { timeoutMs: 1500, pollMs: 300 });
    if (authState === "signed-out" || authState === "region-blocked") throw authStateToError(authState);

    const snapshot = await geminiAnswerSnapshot(page, options.beforeResponseCount);
    const answerText = String(snapshot.newest_response_text || "").trim();
    if (answerText !== lastText) {
      lastText = answerText;
      lastChangeAt = Date.now();
      stablePollsSeen = answerText ? 1 : 0;
      mismatchStartedAt = undefined;
    } else if (answerText) {
      stablePollsSeen += 1;
    }

    const domComplete = geminiDomIndicatesAnswerComplete(snapshot, options.beforeResponseCount);
    const generatingSignal = Boolean(snapshot.generating_signal || snapshot.has_stop);
    if (generatingSignal && domComplete) {
      mismatchStartedAt ??= Date.now();
    } else {
      mismatchStartedAt = undefined;
    }
    const generation = effectiveGenerationState({
      generating_signal: generatingSignal,
      dom_complete: domComplete,
      answer_chars: answerText.length,
      stable_polls_seen: stablePollsSeen,
      stable_polls_required: STABLE_POLLS_REQUIRED,
      mismatch_seconds: mismatchStartedAt ? (Date.now() - mismatchStartedAt) / 1000 : 0,
    });

    if (answerText && !generation.generating && domComplete && stablePollsSeen >= STABLE_POLLS_REQUIRED) {
      if (looksLikePureError(answerText)) {
        throw new RunnerError("gemini-response-error", answerText);
      }
      return answerText;
    }

    if (Date.now() - lastChangeAt >= stallMs && !generation.generating && Boolean(snapshot.composer_enabled)) {
      throw new RunnerError("thinking-stalled", `No Gemini answer text change for ${options.thinkStallSeconds} seconds.`);
    }

    await sleep(1000);
  }
  throw new RunnerError("timeout", `Timed out waiting ${options.timeoutMinutes} minute(s) for Gemini answer.`);
}

export async function geminiAnswerSnapshot(page: any, beforeResponseCount = 0): Promise<GeminiAnswerSnapshot> {
  try {
    return await page.evaluate((before: number) => {
      const responseEls = collectResponseElements();
      const responseTexts = uniqueTexts(responseEls.map((el) => (el.innerText || "").trim()).filter(Boolean));
      const composer = findComposerElement();
      const sendReady = Array.from(document.querySelectorAll('button[aria-label*="Send"], button[data-testid*="send"]')).some(
        (button) => !(button as HTMLButtonElement).disabled,
      );
      const hasStop = Boolean(
        document.querySelector(
          'button[aria-label*="Stop"], button[aria-label*="Cancel"], button[data-testid*="stop"], [data-testid*="stop"]',
        ),
      );
      return {
        response_count: responseTexts.length,
        response_after_count: Math.max(0, responseTexts.length - before),
        newest_response_text: responseTexts.length > before ? responseTexts[responseTexts.length - 1] : "",
        has_stop: hasStop,
        generating_signal: hasStop || Boolean(document.querySelector('[aria-label*="Generating"], [data-testid*="loading"]')),
        composer_enabled: composerIsUsable(composer),
        send_ready: sendReady,
      };

      function collectResponseElements(): HTMLElement[] {
        const selectors = [
          "message-content",
          "div[data-response-index]",
          ".model-response-text",
          ".markdown",
          "div[class*='response-content']",
          "div[class*='response']",
        ];
        const seen = new Set<Element>();
        const out: HTMLElement[] = [];
        for (const selector of selectors) {
          for (const element of Array.from(document.querySelectorAll(selector))) {
            if (!(element instanceof HTMLElement)) continue;
            if (seen.has(element) || isInComposer(element)) continue;
            const text = (element.innerText || "").trim();
            if (!text) continue;
            seen.add(element);
            out.push(element);
          }
        }
        return out;
      }

      function uniqueTexts(texts: string[]): string[] {
        const seen = new Set<string>();
        const out: string[] = [];
        for (const text of texts) {
          const normalized = text.replace(/\s+/g, " ").trim();
          if (!normalized || seen.has(normalized)) continue;
          seen.add(normalized);
          out.push(text);
        }
        return out;
      }

      function isInComposer(element: Element): boolean {
        return Boolean(element.closest("rich-textarea, textarea, div[contenteditable='true'][role='textbox']"));
      }

      function findComposerElement(): Element | null {
        const selectors = [
          "rich-textarea [contenteditable='true']",
          "rich-textarea textarea",
          "div[role='textbox'][contenteditable='true']",
          "div[contenteditable='true'][aria-label*='Enter']",
          "div[contenteditable='true'][aria-label*='prompt']",
          "div[contenteditable='true']",
          "textarea",
        ];
        for (const selector of selectors) {
          const element = document.querySelector(selector);
          if (element) return element;
        }
        return null;
      }

      function composerIsUsable(element: Element | null): boolean {
        if (!element) return false;
        const rect = element.getBoundingClientRect();
        const style = window.getComputedStyle(element);
        if (rect.width <= 0 || rect.height <= 0 || style.visibility === "hidden" || style.display === "none") return false;
        if (element instanceof HTMLTextAreaElement) return !element.disabled && !element.readOnly;
        return element.getAttribute("contenteditable") === "true" || element.getAttribute("role") === "textbox";
      }
    }, beforeResponseCount);
  } catch (err) {
    return { error: errorMessage(err) };
  }
}

async function geminiResponseCount(page: any): Promise<number> {
  const snapshot = await geminiAnswerSnapshot(page, 0);
  return toInt(snapshot.response_count, 0);
}

async function readGeminiAuthSnapshot(page: any, timeoutMs: number): Promise<GeminiAuthSnapshot> {
  const read = async (): Promise<GeminiAuthSnapshot> => {
    try {
      return await page.evaluate(() => {
        const text = (document.body?.innerText || "").slice(0, 8000);
        const composer = findComposerElement();
        const signIn = Array.from(document.querySelectorAll("a, button")).some((element) =>
          /sign\s*in/i.test((element.textContent || "") + " " + (element.getAttribute("aria-label") || "")),
        );
        return {
          url: window.location.href,
          title: document.title || "",
          text,
          has_composer: Boolean(composer && composerIsUsable(composer)),
          has_password: Boolean(document.querySelector("input[type='password']")),
          has_sign_in: signIn,
        };

        function findComposerElement(): Element | null {
          const selectors = [
            "rich-textarea [contenteditable='true']",
            "rich-textarea textarea",
            "div[role='textbox'][contenteditable='true']",
            "div[contenteditable='true'][aria-label*='Enter']",
            "div[contenteditable='true'][aria-label*='prompt']",
            "div[contenteditable='true']",
            "textarea",
          ];
          for (const selector of selectors) {
            const element = document.querySelector(selector);
            if (element) return element;
          }
          return null;
        }

        function composerIsUsable(element: Element): boolean {
          const rect = element.getBoundingClientRect();
          const style = window.getComputedStyle(element);
          if (rect.width <= 0 || rect.height <= 0 || style.visibility === "hidden" || style.display === "none") return false;
          if (element instanceof HTMLTextAreaElement) return !element.disabled && !element.readOnly;
          return element.getAttribute("contenteditable") === "true" || element.getAttribute("role") === "textbox";
        }
      });
    } catch (err) {
      return { error: errorMessage(err) };
    }
  };

  return await Promise.race([
    read(),
    sleep(timeoutMs).then(() => ({ timed_out: true } satisfies GeminiAuthSnapshot)),
  ]);
}

function authStateToError(state: GeminiAuthState): RunnerError {
  if (state === "signed-out") {
    return new RunnerError(
      "signed-out",
      "Gemini requires a signed-in Google session before the runner can submit.",
      "auth-required",
    );
  }
  if (state === "region-blocked") {
    return new RunnerError(
      "region-blocked",
      "Gemini is not available from this browser/network region. Route gemini.google.com through the owner-provided system TUN and retry.",
      "auth-required",
    );
  }
  return new RunnerError("gemini-auth-timeout", "Timed out waiting for Gemini auth/composer state.");
}

async function closeResources(
  outDir: string,
  cdpPort: number,
  resources: GeminiRunResources,
  closeTab: boolean,
): Promise<void> {
  if (resources.cleanupComplete) return;
  if (closeTab && resources.openedRecord) {
    try {
      const result = await closeOwnedTabByNonce(cdpPort, resources.openedRecord);
      if (!["closed", "already_gone", "skipped"].includes(result)) {
        await appendWarning(outDir, "owned-tab-close", `closeOwnedTabByNonce returned ${result} for tab ${resources.openedRecord.id}`);
      }
    } catch (err) {
      await appendWarning(outDir, "owned-tab-close", `closeOwnedTabByNonce failed: ${errorMessage(err)}`);
    }
  }

  if (resources.attached) {
    try {
      const browser = resources.attached.browser;
      if (typeof browser?._connection?.close === "function") {
        // The local Playwright transport is the cancellable ownership primitive. Close it
        // synchronously and do not start a browser.close() promise that could outlive the barrier.
        browser._connection.close();
      } else {
        // Non-Playwright test doubles may not expose the transport. Join their close operation
        // directly rather than publishing a terminal status while it is still running.
        await browser.close({ reason: "webai Gemini task reached cleanup barrier" });
      }
    } catch (err) {
      await appendWarning(outDir, "browser-disconnect", errorMessage(err)).catch(() => undefined);
    }
  }
  resources.busyMarker?.stop();
  resources.cleanupComplete = true;
}

function matchesRegionBlock(url: string, text: string): boolean {
  return (
    url.includes("location_rejected") ||
    url.includes("temporarilyblocked") ||
    /\blocation_rejected\b/.test(text) ||
    /\btemporarily\s*blocked\b/.test(text) ||
    /\btemporarilyblocked\b/.test(text) ||
    /not\s+(currently\s+)?available\s+in\s+(your\s+)?(country|region|location)/.test(text) ||
    /not\s+(currently\s+)?supported\s+in\s+(your\s+)?(country|region|location)/.test(text) ||
    /gemini\s+(isn['’]?t|is\s+not)\s+(currently\s+)?(available|supported)/.test(text) ||
    /service\s+is\s+unavailable\s+for\s+your\s+location/.test(text)
  );
}

function matchesSignedOut(url: string, text: string, hasPassword: boolean, hasSignIn: boolean): boolean {
  return (
    hasPassword ||
    url.includes("accounts.google.com") ||
    url.includes("/signin") ||
    url.includes("/servicelogin") ||
    /\bsign\s+in\s+to\s+(gemini|continue|your\s+google\s+account)\b/.test(text) ||
    /\bsign\s+in\s+with\s+google\b/.test(text) ||
    /\buse\s+your\s+google\s+account\b/.test(text) ||
    /\bchoose\s+an\s+account\b/.test(text) ||
    (hasSignIn && /\bsign\s+in\b/.test(text) && !/\bsigned\s+in\b/.test(text))
  );
}

function modelName(task: ChatGptTask): string {
  return typeof task.model === "string" && task.model.trim() ? task.model.trim() : "gemini";
}

function normalizeText(value: string): string {
  return value.toLowerCase().split(/\s+/).join(" ").trim();
}

function ensureTrailingNewline(text: string): string {
  return text.endsWith("\n") ? text : `${text}\n`;
}

function toInt(value: unknown, fallback: number): number {
  const parsed = typeof value === "number" ? value : Number(value);
  return Number.isFinite(parsed) ? Math.trunc(parsed) : fallback;
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolveSleep) => setTimeout(resolveSleep, ms));
}
