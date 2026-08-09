import { existsSync, readFileSync } from "node:fs";
import { mkdir, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { RunnerError } from "./types.ts";
import {
  MODEL_BUTTON_SELECTORS as MODEL_BUTTON_SELECTORS_REGISTRY,
  MODEL_MENU_SELECTORS as MODEL_MENU_SELECTORS_REGISTRY,
  MENU_ITEM_SELECTORS as MENU_ITEM_SELECTORS_REGISTRY,
} from "./selectors.ts";

export type PickerPresence = "match" | "hierarchical" | "absent";

export interface ModelEffortPolicy {
  name: string;
  label_pattern: string;
}

export interface ChatGptModelPolicy {
  schema_version: 1 | 2;
  policy_name: string;
  model_label_pattern: string;
  tier_label_pattern: string;
  effort_preference: ModelEffortPolicy[];
  allow_tier_without_effort: boolean;
}

const BUNDLED_MODEL_POLICY_PATH = fileURLToPath(new URL("../chatgpt-model-policy.json", import.meta.url));
const STATE_MODEL_POLICY_PATH = join(homedir(), ".webai-dispatch", "chatgpt-model-policy.json");

// Selector strings live in selectors.ts (single drift point). Re-exported here so
// existing importers/tests keep their original import paths and these names.
export const MODEL_BUTTON_SELECTORS = MODEL_BUTTON_SELECTORS_REGISTRY;
export const MODEL_MENU_SELECTORS = MODEL_MENU_SELECTORS_REGISTRY;
export const MENU_ITEM_SELECTORS = MENU_ITEM_SELECTORS_REGISTRY;

const DEFAULT_MODEL_PILL_TIMEOUT_MS = 20_000;
const POST_CLICK_VERIFY_TIMEOUT_MS = 8_000;

export interface EnsureModelOptions {
  outDir?: string;
  skipSelect?: boolean;
  pillTimeoutMs?: number;
  profile?: string;
}

interface VisibleMenu {
  locator: any;
  text: string;
}

export function loadModelPolicy(path = defaultModelPolicyPath(), profileName?: string): ChatGptModelPolicy {
  let parsed: unknown;
  try {
    parsed = JSON.parse(readFileSync(path, "utf8"));
  } catch (err) {
    throw new RunnerError("model-policy-invalid", `Could not read ChatGPT model policy ${JSON.stringify(path)}: ${errorMessage(err)}`);
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new RunnerError("model-policy-invalid", "ChatGPT model policy must be a JSON object.");
  }
  const value = parsed as Record<string, unknown>;
  const schemaVersion = Number(value.schema_version);
  let selected = value;
  let policyName = String(value.policy_name ?? "");
  if (schemaVersion === 2) {
    const profiles = value.profiles;
    if (!profiles || typeof profiles !== "object" || Array.isArray(profiles)) {
      throw new RunnerError("model-policy-invalid", "ChatGPT model policy schema 2 requires a profiles object.");
    }
    const requested = profileName?.trim() || String(value.default_profile ?? "chatgpt-pro");
    const profile = (profiles as Record<string, unknown>)[requested];
    if (!profile || typeof profile !== "object" || Array.isArray(profile)) {
      throw new RunnerError("model-policy-invalid", `Unknown ChatGPT model profile: ${requested}`);
    }
    selected = profile as Record<string, unknown>;
    policyName = requested;
  }
  const efforts = selected.effort_preference;
  const policy: ChatGptModelPolicy = {
    schema_version: schemaVersion as 1 | 2,
    policy_name: policyName,
    model_label_pattern: String(selected.model_label_pattern ?? ""),
    tier_label_pattern: String(selected.tier_label_pattern ?? ""),
    effort_preference: Array.isArray(efforts)
      ? efforts.map((item) => ({
          name: String((item as Record<string, unknown>)?.name ?? ""),
          label_pattern: String((item as Record<string, unknown>)?.label_pattern ?? ""),
        }))
      : [],
    allow_tier_without_effort: selected.allow_tier_without_effort === true,
  };
  validateModelPolicy(policy);
  return policy;
}

export function defaultModelPolicyPath(): string {
  const configured = process.env.WEBAI_CHATGPT_MODEL_POLICY?.trim();
  if (configured) return resolve(configured);
  return existsSync(STATE_MODEL_POLICY_PATH) ? STATE_MODEL_POLICY_PATH : BUNDLED_MODEL_POLICY_PATH;
}

export function compileModelRegex(pattern?: string | RegExp, policy = loadModelPolicy()): RegExp {
  if (pattern instanceof RegExp) return pattern;
  const source = typeof pattern === "string" && pattern.trim() ? pattern.trim() : policy.model_label_pattern;
  return new RegExp(source, "i");
}

export function preferredEffortName(labels: readonly string[], policy: ChatGptModelPolicy): string | undefined {
  for (const effort of policy.effort_preference) {
    const effortRe = new RegExp(effort.label_pattern, "i");
    if (labels.some((label) => regexSearch(effortRe, label))) return effort.name;
  }
  return undefined;
}

export function normalizeModelCandidate(value: unknown): string {
  if (typeof value !== "string") return "";
  return value
    .replace(/\u00a0/g, " ")
    .split(/\r?\n/)
    .map((line) => line.trim().replace(/\s+/g, " "))
    .filter(Boolean)
    .join("\n")
    .trim();
}

export function _any_candidate_matches(candidates: readonly string[], modelRe: RegExp): boolean {
  for (const candidate of candidates) {
    const lines = String(candidate).split(/\r?\n/);
    for (const line of lines) {
      const normalized = line.trim();
      if (normalized && regexSearch(modelRe, normalized)) return true;
    }
  }
  return false;
}

export function pillTextMatches(text: string, modelRe: RegExp): boolean {
  return _any_candidate_matches([text], modelRe);
}

export function _picker_presence(menuText: string, modelRe: RegExp, tierRe = new RegExp(loadModelPolicy().tier_label_pattern, "i")): PickerPresence {
  const lines = String(menuText)
    .split(/\r?\n/)
    .map((line) => line.trim().replace(/^[•*\-]+\s*/, "").trim())
    .filter(Boolean);
  if (lines.some((line) => regexSearch(modelRe, line))) return "match";
  if (lines.some((line) => regexSearch(tierRe, line))) return "hierarchical";
  return "absent";
}

export async function selectedModelText(page: any): Promise<string> {
  return (await selectedModelCandidates(page)).join(" | ");
}

export async function selectedModelCandidates(page: any): Promise<string[]> {
  const candidates: string[] = [];
  const seen = new Set<string>();
  for (const selector of MODEL_BUTTON_SELECTORS) {
    let locator: any;
    let count = 0;
    try {
      locator = page.locator(selector);
      count = Math.min(await locator.count(), 5);
    } catch {
      continue;
    }
    for (let idx = 0; idx < count; idx += 1) {
      const item = locator.nth(idx);
      try {
        if (!(await item.isVisible({ timeout: 600 }).catch(() => false))) continue;
      } catch {
        continue;
      }
      for (const label of await itemLabels(item)) {
        if (seen.has(label)) continue;
        seen.add(label);
        candidates.push(label);
      }
    }
  }
  return candidates;
}

/// Read only the page-level model selector, excluding the composer effort pill. Atlas mini opens
/// with the requested Pro model already selected, while the composer `Pro` pill opens a separate
/// "Pro thinking effort" menu. Retry verification must not confuse those controls.
export async function selectedPrimaryModelCandidates(page: any): Promise<string[]> {
  const selector = "button[data-testid='model-switcher-dropdown-button']";
  const candidates: string[] = [];
  const seen = new Set<string>();
  let locator: any;
  let count = 0;
  try {
    locator = page.locator(selector);
    count = Math.min(await locator.count(), 5);
  } catch {
    return candidates;
  }
  for (let idx = 0; idx < count; idx += 1) {
    const item = locator.nth(idx);
    if (!(await item.isVisible({ timeout: 600 }).catch(() => false))) continue;
    for (const label of await itemLabels(item)) {
      if (seen.has(label)) continue;
      seen.add(label);
      candidates.push(label);
    }
  }
  return candidates;
}

export async function ensureModel(page: any, pattern?: string | RegExp, options: EnsureModelOptions = {}): Promise<string> {
  const policy = loadModelPolicy(defaultModelPolicyPath(), options.profile);
  const modelRe = compileModelRegex(pattern, policy);
  const tierRe = new RegExp(policy.tier_label_pattern, "i");
  const initial = await waitForModelCandidates(page, options.pillTimeoutMs ?? DEFAULT_MODEL_PILL_TIMEOUT_MS);
  const initiallyMatched = _any_candidate_matches(initial.candidates, modelRe);

  if (options.skipSelect) {
    const primary = await selectedPrimaryModelCandidates(page);
    if (_any_candidate_matches(primary, modelRe)) return primary.join(" | ");
    throw new RunnerError(
      "model-selection-failed",
      `The page-level model selector did not verify the requested model. Current model text: ${JSON.stringify(initial.current)}`,
    );
  }

  if (!(await openModelPicker(page))) {
    if (initiallyMatched && policy.allow_tier_without_effort) return initial.current;
    throw new RunnerError("model-picker-failed", `Could not open model picker. Current model text: ${JSON.stringify(initial.current)}`);
  }

  const menuText = await modelPickerText(page);
  await writeModelPickerDiagnostic(options.outDir, menuText);
  const presence = _picker_presence(menuText, modelRe, tierRe);
  if (presence === "absent") {
    throw new RunnerError("model-unavailable", `${policy.policy_name} was not found in the model picker. See model-picker.txt.`);
  }

  let clicked = await selectTierAndEffort(page, policy, tierRe);
  let direct: { clicked: boolean; lastError?: unknown } = { clicked: true };
  if (!clicked) direct = await clickDirectModel(page, modelRe);
  clicked = direct.clicked;
  if (!clicked) {
    const suffix = direct.lastError ? `: ${errorMessage(direct.lastError)}` : "";
    throw new RunnerError("model-selection-failed", `Found the model in the picker but could not select it${suffix}`);
  }

  try {
    await page.keyboard?.press?.("Escape");
  } catch {
    // Best effort; the strict pill verification below is authoritative.
  }

  const verified = await waitForMatchingModelCandidates(page, modelRe, policy, POST_CLICK_VERIFY_TIMEOUT_MS);
  if (
    !_any_candidate_matches(verified.candidates, modelRe)
    && preferredEffortName(verified.candidates, policy) === undefined
  ) {
    throw new RunnerError("model-selection-failed", `Model selection could not be verified after click. Current model text: ${JSON.stringify(verified.current)}`);
  }
  return verified.current;
}

/// Select Pro through Atlas mini's page-level model switcher. The composer `Pro` pill is a
/// reasoning-effort control and must never be used as the model picker on this route.
export async function ensurePrimaryModel(
  page: any,
  pattern?: string | RegExp,
  options: EnsureModelOptions = {},
): Promise<string> {
  const policy = loadModelPolicy(defaultModelPolicyPath(), options.profile);
  const modelRe = compileModelRegex(pattern, policy);
  let current = await waitForPrimaryModelCandidates(
    page,
    options.pillTimeoutMs ?? DEFAULT_MODEL_PILL_TIMEOUT_MS,
  );
  if (_any_candidate_matches(current, modelRe)) return current.join(" | ");

  const button = await firstVisibleLocator(page, [
    "button[data-testid='model-switcher-dropdown-button']",
  ]);
  if (!button || !(await openModelPickerFromButton(page, button))) {
    throw new RunnerError(
      "model-picker-failed",
      `Could not open the page-level model picker. Current model text: ${JSON.stringify(current.join(" | "))}`,
    );
  }
  const menuText = await modelPickerText(page);
  await writeModelPickerDiagnostic(options.outDir, menuText);
  const proItem = await findVisiblePrimaryProItem(page);
  if (!proItem || !(await clickModelMenuItem(proItem, page, 1_000))) {
    throw new RunnerError(
      "model-unavailable",
      `${policy.policy_name} was not found in the page-level model picker. See model-picker.txt.`,
    );
  }
  try {
    await page.keyboard?.press?.("Escape");
  } catch {
    // The strict page-level selector verification below is authoritative.
  }
  current = await waitForPrimaryModelCandidates(page, POST_CLICK_VERIFY_TIMEOUT_MS);
  if (!_any_candidate_matches(current, modelRe)) {
    throw new RunnerError(
      "model-selection-failed",
      `Page-level model selection could not be verified after click. Current model text: ${JSON.stringify(current.join(" | "))}`,
    );
  }
  return current.join(" | ");
}

async function waitForModelCandidates(page: any, timeoutMs: number): Promise<{ candidates: string[]; current: string }> {
  const deadline = Date.now() + Math.max(0, timeoutMs);
  let candidates: string[] = [];
  let current = "";
  do {
    candidates = await selectedModelCandidates(page);
    current = candidates.join(" | ");
    if (current) break;
    await waitForTimeout(page, 1000);
  } while (Date.now() < deadline);
  return { candidates, current };
}

async function waitForPrimaryModelCandidates(page: any, timeoutMs: number): Promise<string[]> {
  const deadline = Date.now() + Math.max(0, timeoutMs);
  let candidates: string[] = [];
  do {
    candidates = await selectedPrimaryModelCandidates(page);
    if (candidates.length > 0) break;
    await waitForTimeout(page, 500);
  } while (Date.now() < deadline);
  return candidates;
}

async function waitForMatchingModelCandidates(
  page: any,
  modelRe: RegExp,
  policy: ChatGptModelPolicy,
  timeoutMs: number,
): Promise<{ candidates: string[]; current: string }> {
  const deadline = Date.now() + Math.max(0, timeoutMs);
  let candidates: string[] = [];
  let current = "";
  do {
    candidates = await selectedModelCandidates(page);
    current = candidates.join(" | ");
    if (
      _any_candidate_matches(candidates, modelRe)
      || preferredEffortName(candidates, policy) !== undefined
    ) break;
    await waitForTimeout(page, 500);
  } while (Date.now() < deadline);
  return { candidates, current };
}

async function openModelPicker(page: any): Promise<boolean> {
  const button = await firstVisibleLocator(page, MODEL_BUTTON_SELECTORS);
  if (!button) return false;
  return openModelPickerFromButton(page, button);
}

async function openModelPickerFromButton(page: any, button: any): Promise<boolean> {
  try {
    await button.click({ timeout: 3000 });
  } catch {
    try {
      await button.click({ timeout: 3000, force: true });
    } catch {
      // Verify the menu below before trying the DOM-click fallback.
    }
  }
  await waitForTimeout(page, 1000);
  if ((await visibleModelMenus(page)).length > 0) return true;

  try {
    await button.evaluate((element: HTMLElement) => element.click());
  } catch {
    // Continue to the Radix pointer-event fallback.
  }
  await waitForTimeout(page, 1000);
  if ((await visibleModelMenus(page)).length > 0) return true;

  if (!(await dispatchRadixPointerClick(button))) return false;
  await waitForTimeout(page, 1000);
  return (await visibleModelMenus(page)).length > 0;
}

async function findVisiblePrimaryProItem(page: any): Promise<any | undefined> {
  for (const menu of await visibleModelMenus(page)) {
    const items = menu.locator.locator(
      '[role="menuitemradio"][data-testid*="model-switcher-"][data-testid*="-pro"]',
    );
    const count = Math.min(await items.count().catch(() => 0), 10);
    for (let index = 0; index < count; index += 1) {
      const item = items.nth(index);
      if (await item.isVisible({ timeout: 800 }).catch(() => false)) return item;
    }
  }
  return undefined;
}

async function visibleModelMenus(page: any): Promise<VisibleMenu[]> {
  const menus: VisibleMenu[] = [];
  for (const selector of MODEL_MENU_SELECTORS) {
    let locator: any;
    let count = 0;
    try {
      locator = page.locator(selector);
      count = Math.min(await locator.count(), 10);
    } catch {
      continue;
    }
    for (let idx = 0; idx < count; idx += 1) {
      const item = locator.nth(idx);
      try {
        if (!(await item.isVisible({ timeout: 800 }).catch(() => false))) continue;
        const text = normalizeModelCandidate(await item.innerText({ timeout: 1000 }));
        if (text) menus.push({ locator: item, text });
      } catch {
        // Try the next menu candidate.
      }
    }
  }
  return menus;
}

async function modelPickerText(page: any): Promise<string> {
  const menus = await visibleModelMenus(page);
  return menus.map((menu) => menu.text).join("\n\n--- menu ---\n\n");
}

async function clickDirectModel(page: any, modelRe: RegExp): Promise<{ clicked: boolean; lastError?: unknown }> {
  let lastError: unknown;
  for (const menu of await visibleModelMenus(page)) {
    try {
      const option = menu.locator.getByText?.(modelRe) ?? menu.locator.locator(`text=${modelRe.source}`);
      const count = Math.min(await option.count(), 30);
      for (let idx = count - 1; idx >= 0; idx -= 1) {
        const item = option.nth(idx);
        if (await item.isVisible({ timeout: 800 }).catch(() => false)) {
          if (!(await clickModelMenuItem(item, page, 1500))) continue;
          return { clicked: true, lastError };
        }
      }
    } catch (err) {
      lastError = err;
    }
  }
  return { clicked: false, lastError };
}

async function selectTierAndEffort(page: any, policy: ChatGptModelPolicy, tierRe: RegExp): Promise<boolean> {
  const pro = await findMenuItem(page, (labels) => _any_candidate_matches(labels, tierRe));
  if (!pro) return false;
  for (const action of [
    () => pro.hover({ timeout: 1000 }),
    () => pro.press("ArrowRight"),
  ]) {
    try {
      await action();
      await waitForTimeout(page, 400);
    } catch {
      // Continue through the reveal fallbacks.
    }
  }

  let effort = await findConfiguredEffort(page, policy);
  if (!effort) {
    try {
      if (!(await clickModelMenuItem(pro, page, 700))) return false;
    } catch {
      return false;
    }
    effort = await findConfiguredEffort(page, policy);
  }
  if (!effort) return policy.allow_tier_without_effort;
  try {
    return await clickModelMenuItem(effort, page, 1500);
  } catch {
    return false;
  }
}

async function findConfiguredEffort(page: any, policy: ChatGptModelPolicy): Promise<any | undefined> {
  for (const effort of policy.effort_preference) {
    const effortRe = new RegExp(effort.label_pattern, "i");
    const item = await findMenuItem(page, (labels) => labels.some((label) => regexSearch(effortRe, label)));
    if (item) return item;
  }
  return undefined;
}

async function clickModelMenuItem(item: any, page: any, settleMs: number): Promise<boolean> {
  try {
    await item.click({ timeout: 3000 });
    await waitForTimeout(page, settleMs);
    if (!(await item.isVisible().catch(() => false))) return true;
  } catch {
    // Try the Atlas-compatible fallbacks below.
  }
  try {
    await item.click({ timeout: 3000, force: true });
    await waitForTimeout(page, 300);
    if (!(await item.isVisible().catch(() => false))) {
      await waitForTimeout(page, Math.max(0, settleMs - 300));
      return true;
    }
  } catch {
    // Try a direct DOM click before the Radix pointer-event fallback.
  }
  try {
    await item.evaluate((element: HTMLElement) => element.click());
    await waitForTimeout(page, settleMs);
    if (!(await item.isVisible().catch(() => false))) return true;
  } catch {
    // Some Radix triggers require pointerdown instead of click.
  }
  if (!(await dispatchRadixPointerClick(item))) return false;
  await waitForTimeout(page, settleMs);
  return true;
}

async function dispatchRadixPointerClick(item: any): Promise<boolean> {
  try {
    await item.dispatchEvent("pointerdown", {
      button: 0,
      buttons: 1,
      pointerType: "mouse",
      isPrimary: true,
    });
    await item.dispatchEvent("pointerup", {
      button: 0,
      buttons: 0,
      pointerType: "mouse",
      isPrimary: true,
    });
    return true;
  } catch {
    return false;
  }
}

function validateModelPolicy(policy: ChatGptModelPolicy): void {
  if (policy.schema_version !== 1 && policy.schema_version !== 2) {
    throw new RunnerError("model-policy-invalid", `Unsupported ChatGPT model policy schema: ${String(policy.schema_version)}`);
  }
  if (!policy.policy_name || !policy.model_label_pattern || !policy.tier_label_pattern) {
    throw new RunnerError("model-policy-invalid", "ChatGPT model policy is missing a required string field.");
  }
  if (policy.effort_preference.length === 0 && !policy.allow_tier_without_effort) {
    throw new RunnerError("model-policy-invalid", "ChatGPT model policy has no selectable effort or tier fallback.");
  }
  try {
    new RegExp(policy.model_label_pattern, "i");
    new RegExp(policy.tier_label_pattern, "i");
    for (const effort of policy.effort_preference) {
      if (!effort.name || !effort.label_pattern) throw new Error("effort entries require name and label_pattern");
      new RegExp(effort.label_pattern, "i");
    }
  } catch (err) {
    throw new RunnerError("model-policy-invalid", `ChatGPT model policy contains an invalid pattern: ${errorMessage(err)}`);
  }
}

async function findMenuItem(page: any, pred: (labels: string[]) => boolean): Promise<any | undefined> {
  for (const menu of await visibleModelMenus(page)) {
    for (const selector of MENU_ITEM_SELECTORS) {
      let locator: any;
      let count = 0;
      try {
        locator = menu.locator.locator(selector);
        count = Math.min(await locator.count(), 30);
      } catch {
        continue;
      }
      for (let idx = 0; idx < count; idx += 1) {
        const item = locator.nth(idx);
        try {
          if (!(await item.isVisible({ timeout: 400 }).catch(() => false))) continue;
          const labels = await itemLabels(item);
          if (labels.length > 0 && pred(labels)) return item;
        } catch {
          // Try the next item candidate.
        }
      }
    }
  }
  return undefined;
}

async function firstVisibleLocator(page: any, selectors: readonly string[]): Promise<any | undefined> {
  for (const selector of selectors) {
    try {
      const locator = page.locator(selector).first();
      if ((await locator.count()) > 0 && (await locator.isVisible({ timeout: 800 }).catch(() => false))) return locator;
    } catch {
      // Try the next selector.
    }
  }
  return undefined;
}

async function itemLabels(item: any): Promise<string[]> {
  const out: string[] = [];
  for (const value of [
    await safeInnerText(item),
    await safeAttribute(item, "aria-label"),
    await safeAttribute(item, "title"),
  ]) {
    const text = normalizeModelCandidate(value);
    if (text && !out.includes(text)) out.push(text);
  }
  return out;
}

async function safeInnerText(item: any): Promise<string | undefined> {
  try {
    return await item.innerText({ timeout: 600 });
  } catch {
    return undefined;
  }
}

async function safeAttribute(item: any, name: string): Promise<string | undefined> {
  try {
    return (await item.getAttribute(name)) ?? undefined;
  } catch {
    return undefined;
  }
}

async function writeModelPickerDiagnostic(outDir: string | undefined, text: string): Promise<void> {
  if (!outDir) return;
  try {
    const dir = resolve(outDir);
    await mkdir(dir, { recursive: true });
    await writeFile(join(dir, "model-picker.txt"), text, { encoding: "utf8" });
  } catch {
    // Diagnostics must not mask the strict model-selection gate.
  }
}

async function waitForTimeout(page: any, ms: number): Promise<void> {
  if (typeof page.waitForTimeout === "function") {
    await page.waitForTimeout(ms);
    return;
  }
  await new Promise((resolveSleep) => setTimeout(resolveSleep, ms));
}

function regexSearch(regex: RegExp, text: string): boolean {
  regex.lastIndex = 0;
  return regex.test(text);
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}
