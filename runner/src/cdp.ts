import { randomBytes } from "node:crypto";
import { spawnSync } from "node:child_process";
import { basename, join, resolve } from "node:path";
import process from "node:process";
import { appendWarning, readJson, writeJsonAtomic } from "./contract.ts";
import { runHammerspoonLua } from "./hammerspoon.ts";
import { RunnerError, type OpenedTabRecord } from "./types.ts";

export interface CdpTab {
  id?: string;
  url?: string;
  type?: string;
  title?: string;
  [key: string]: unknown;
}

export interface AttachedPage {
  browser: any;
  context: any;
  page: any;
}

export interface BrowserViewportDimensions {
  width: number;
  height: number;
}

export const AUTOMATION_VIEWPORT = { width: 1440, height: 900 } as const;
export type BrowserOpenMode = "auto" | "cdp_rest" | "atlas_native";

const DEFAULT_ATLAS_APP = "/Applications/ChatGPT Atlas.app";
const ATLAS_WEB_BUNDLE_ID = "com.openai.atlas.web";
const NATIVE_TAB_OPEN_TIMEOUT_MS = 30_000;

export function atlasLaunchServicesName(value: string): string {
  const trimmed = value.trim();
  return trimmed.toLowerCase().endsWith(".app") ? basename(trimmed, ".app") : trimmed;
}

export function cdpEndpoint(port: number): string {
  return `http://127.0.0.1:${port}`;
}

export async function cdpAvailable(port: number): Promise<boolean> {
  try {
    const response = await fetchWithTimeout(`${cdpEndpoint(port)}/json/version`, { method: "GET" }, 1500);
    return response.status === 200;
  } catch {
    return false;
  }
}

export function browserInstanceIdFromVersion(data: unknown): string | undefined {
  if (!data || typeof data !== "object" || Array.isArray(data)) return undefined;
  const raw = (data as Record<string, unknown>).webSocketDebuggerUrl;
  if (typeof raw !== "string" || !raw.trim()) return undefined;
  try {
    const url = new URL(raw.trim());
    if (url.protocol !== "ws:" && url.protocol !== "wss:") return undefined;
    const segments = url.pathname.split("/").filter(Boolean);
    if (segments.length !== 3 || segments[0] !== "devtools" || segments[1] !== "browser") {
      return undefined;
    }
    const instanceId = decodeURIComponent(segments[2]!).trim();
    if (!instanceId || instanceId.length > 256 || !/^[A-Za-z0-9._-]+$/.test(instanceId)) {
      return undefined;
    }
    return instanceId;
  } catch {
    return undefined;
  }
}

export async function cdpBrowserInstanceId(port: number): Promise<string | undefined> {
  try {
    const response = await fetchWithTimeout(`${cdpEndpoint(port)}/json/version`, { method: "GET" }, 3000);
    if (response.status !== 200) return undefined;
    return browserInstanceIdFromVersion(await response.json());
  } catch {
    return undefined;
  }
}

export function normalizeBrowserOpenMode(value: unknown): BrowserOpenMode {
  const normalized = typeof value === "string" ? value.trim().toLowerCase().replaceAll("-", "_") : "";
  if (!normalized || normalized === "auto") return "auto";
  if (normalized === "cdp" || normalized === "cdp_rest") return "cdp_rest";
  if (normalized === "atlas" || normalized === "atlas_native") return "atlas_native";
  throw new RunnerError(
    "bad-task",
    `unsupported browser_open_mode ${JSON.stringify(value)}; expected auto, cdp_rest, or atlas_native`,
  );
}

export function browserOpenModeFromProcessCommand(command: string): Exclude<BrowserOpenMode, "auto"> {
  return /\/ChatGPT Atlas\.app\//i.test(command) ? "atlas_native" : "cdp_rest";
}

export function resolveBrowserOpenMode(port: number, requested: BrowserOpenMode = "auto"): Exclude<BrowserOpenMode, "auto"> {
  if (requested !== "auto") return requested;
  if (process.platform !== "darwin") return "cdp_rest";

  try {
    const listener = spawnSync(
      "/usr/sbin/lsof",
      ["-nP", `-iTCP:${port}`, "-sTCP:LISTEN", "-Fp"],
      { encoding: "utf8", timeout: 3_000 },
    );
    if (listener.status !== 0) return "cdp_rest";
    const pid = listener.stdout
      .split(/\r?\n/)
      .map((line) => line.trim())
      .find((line) => /^p\d+$/.test(line))
      ?.slice(1);
    if (!pid) return "cdp_rest";
    const ps = spawnSync("/bin/ps", ["-p", pid, "-o", "command="], { encoding: "utf8", timeout: 3_000 });
    if (ps.status !== 0) return "cdp_rest";
    return browserOpenModeFromProcessCommand(ps.stdout);
  } catch {
    return "cdp_rest";
  }
}

export async function cdpTabs(port: number): Promise<CdpTab[]> {
  try {
    const response = await fetchWithTimeout(`${cdpEndpoint(port)}/json`, { method: "GET" }, 3000);
    const data = await response.json();
    return normalizeCdpTabs(data);
  } catch {
    return [];
  }
}

export function normalizeCdpTabs(data: unknown): CdpTab[] {
  if (!Array.isArray(data)) return [];
  return data.filter((item): item is CdpTab => item !== null && typeof item === "object" && !Array.isArray(item));
}

export async function openTabViaCdpRest(port: number, targetUrl: string): Promise<CdpTab & { id: string }> {
  const encoded = encodeURIComponent(targetUrl);
  let data: unknown;
  try {
    const response = await fetchWithTimeout(`${cdpEndpoint(port)}/json/new?${encoded}`, { method: "PUT" }, 8000);
    data = await response.json();
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    throw new RunnerError("tab-open-failed", `failed to open ChatGPT tab via CDP REST: ${message}`);
  }
  return requireOpenedTab(data);
}

export async function openTabForBrowser(
  port: number,
  targetUrl: string,
  requestedMode: BrowserOpenMode = "auto",
): Promise<{ tab: CdpTab & { id: string }; mode: Exclude<BrowserOpenMode, "auto"> }> {
  const mode = resolveBrowserOpenMode(port, requestedMode);
  if (mode === "cdp_rest") {
    return { tab: await openTabViaCdpRest(port, targetUrl), mode };
  }
  return { tab: await openTabViaAtlasNative(port, targetUrl), mode };
}

async function openTabViaAtlasNative(port: number, targetUrl: string): Promise<CdpTab & { id: string }> {
  if (process.platform !== "darwin") {
    throw new RunnerError("tab-open-failed", "atlas_native browser opening is only available on macOS");
  }
  const nonce = parseCkptNonce(targetUrl);
  if (!nonce) {
    throw new RunnerError("tab-open-failed", "atlas_native browser opening requires a target URL with a ckpt nonce");
  }

  const atlasApp = process.env.CHATGPT_ATLAS_APP?.trim() || DEFAULT_ATLAS_APP;
  const atlasApplication = atlasLaunchServicesName(atlasApp);
  if (!atlasApplication) throw new RunnerError("tab-open-failed", "ChatGPT Atlas application name is empty");
  const focusToken = `atlas-open-${process.pid}-${Date.now()}-${randomBytes(6).toString("hex")}`;
  let focusPrepared = false;
  let live: (CdpTab & { id: string }) | undefined;
  let operationError: unknown;
  try {
    runHammerspoonLua(
      `return webaiPastePrepare(${JSON.stringify(ATLAS_WEB_BUNDLE_ID)}, ${JSON.stringify(focusToken)})`,
    );
    focusPrepared = true;
    // A background-only open creates a CDP target but no native Atlas window when the resident app
    // currently has zero windows. Open normally inside the Hammerspoon focus session, then restore
    // the caller's app/Space/mouse as soon as the exact nonce target appears.
    const opened = spawnSync("/usr/bin/open", ["-a", atlasApplication, targetUrl], {
      encoding: "utf8",
      timeout: 10_000,
    });
    if (opened.error || opened.status !== 0) {
      const detail = opened.error?.message || opened.stderr.trim() || `exit ${String(opened.status)}`;
      throw new RunnerError("tab-open-failed", `failed to ask ChatGPT Atlas to open the owned tab: ${detail}`);
    }

    const deadline = Date.now() + NATIVE_TAB_OPEN_TIMEOUT_MS;
    let nativeWindowReady = false;
    do {
      live = await findLiveTabByNonce(port, nonce);
      if (live) {
        nativeWindowReady = runHammerspoonLua(
          `return webaiOpenWindowReady(${JSON.stringify(focusToken)})`,
        ) === "ok:ready";
      }
      if (live && nativeWindowReady) break;
      await sleep(250);
    } while (Date.now() < deadline);
    if (!live || !nativeWindowReady) {
      throw new RunnerError(
        "tab-open-failed",
        `ChatGPT Atlas did not expose both the native window and CDP tab in time (nonce=${JSON.stringify(nonce)})`,
      );
    }
  } catch (err) {
    operationError = err;
  }

  let restoreError: unknown;
  if (focusPrepared) {
    try {
      runHammerspoonLua(`return webaiOpenFinish(${JSON.stringify(focusToken)})`);
    } catch (err) {
      restoreError = err;
    }
  }
  if (operationError) {
    if (live) await closeTabById(port, live.id).catch(() => false);
    throw operationError;
  }
  if (restoreError) {
    if (live) await closeTabById(port, live.id).catch(() => false);
    const detail = restoreError instanceof Error ? restoreError.message : String(restoreError);
    throw new RunnerError("tab-open-failed", `Atlas tab opened but focus restoration failed: ${detail}`);
  }
  return live!;
}

export function requireOpenedTab(data: unknown): CdpTab & { id: string } {
  if (!data || typeof data !== "object" || Array.isArray(data)) {
    throw new RunnerError("tab-open-failed", `CDP REST /json/new returned no usable tab id: ${JSON.stringify(data)}`);
  }
  const tab = data as CdpTab;
  if (typeof tab.id !== "string" || tab.id.trim() === "") {
    throw new RunnerError("tab-open-failed", `CDP REST /json/new returned no usable tab id: ${JSON.stringify(data)}`);
  }
  return tab as CdpTab & { id: string };
}

export function newCkptNonce(): string {
  return randomBytes(12).toString("base64url");
}

export function ownerSessionId(): string {
  return process.env.CHECKPOINT_OWNER_SESSION || `run-${randomBytes(8).toString("base64url")}`;
}

export function buildCkptUrl(rawUrl: string, nonce: string): string {
  const encoded = `ckpt=${encodeURIComponent(nonce)}`;
  try {
    const url = new URL(rawUrl);
    const fragment = url.hash.startsWith("#") ? url.hash.slice(1) : url.hash;
    url.hash = fragment ? `${fragment}&${encoded}` : encoded;
    return url.toString();
  } catch {
    const [base, fragment = ""] = rawUrl.split("#", 2);
    return fragment ? `${base}#${fragment}&${encoded}` : `${base}#${encoded}`;
  }
}

// Mirror of the gate's is_temporary_chat_url (gate/src/disclosure.rs): true only for an
// https chatgpt.com URL whose query carries temporary-chat=true. Used to gate the temp-chat
// secret-content skip on the VERIFIED live tab URL, never on config alone.
export function isTemporaryChatUrl(rawUrl: string): boolean {
  if (!rawUrl) return false;
  let url: URL;
  try {
    url = new URL(rawUrl.trim());
  } catch {
    return false;
  }
  if (url.protocol !== "https:") return false;
  const host = url.hostname.toLowerCase();
  if (host !== "chatgpt.com") return false;
  if (url.searchParams.get("temporary-chat") !== "true") return false;
  // Reject PERSISTENT conversation routes even when they carry temporary-chat=true. A real
  // temporary chat lives at the root ("/" or empty); a saved conversation is /c/<id> (also
  // /g/<gizmo>/c/<id>, /share/<id>). Appending ?temporary-chat=true to one of those does NOT
  // make it ephemeral, so the secret-content skip must not trust it (review C2). Keep parity
  // with the gate's is_temporary_chat_url.
  const path = url.pathname.replace(/\/+$/, ""); // tolerate a trailing slash
  if (path === "") return true;
  return !/^\/(?:c|g|share|gpts?)\b/i.test(path);
}

export function parseCkptNonce(rawUrl: string): string | undefined {
  if (!rawUrl) return undefined;
  let fragment = "";
  let query = "";
  try {
    const url = new URL(rawUrl);
    fragment = url.hash.startsWith("#") ? url.hash.slice(1) : url.hash;
    query = url.search.startsWith("?") ? url.search.slice(1) : url.search;
  } catch {
    const hashIndex = rawUrl.indexOf("#");
    const queryIndex = rawUrl.indexOf("?");
    fragment = hashIndex >= 0 ? rawUrl.slice(hashIndex + 1) : "";
    query = queryIndex >= 0 ? rawUrl.slice(queryIndex + 1, hashIndex >= 0 ? hashIndex : rawUrl.length) : "";
  }

  for (const blob of [fragment, query]) {
    for (const part of blob.split(/[&;]/)) {
      if (!part.startsWith("ckpt=")) continue;
      const value = tolerantDecode(part.slice("ckpt=".length)).trim();
      if (value) return value;
    }
  }
  return undefined;
}

export async function findLiveTabById(port: number, targetId: string): Promise<(CdpTab & { id: string }) | undefined> {
  return selectTabById(await cdpTabs(port), targetId);
}

export function selectTabById(tabs: CdpTab[], targetId: string): (CdpTab & { id: string }) | undefined {
  const expected = targetId.trim();
  if (!expected) return undefined;
  return tabs.find(
    (tab): tab is CdpTab & { id: string } =>
      typeof tab.id === "string"
      && tab.id === expected
      && (typeof tab.type !== "string" || tab.type === "page"),
  );
}

// Stage M (multi-turn follow-up): find the live CDP tab whose URL carries the given #ckpt nonce.
// A follow-up REUSES a parent task's kept-open tab; the daemon resolves the parent's nonce and the
// runner binds to whichever live page still carries it (do NOT assume a single tab — match by nonce,
// never by position). Pure over the supplied tab list so it is unit-testable; the async wrapper just
// lists tabs first. Returns the matching tab (with a usable id) or undefined if the tab is gone.
export function selectTabByNonce(tabs: CdpTab[], nonce: string): (CdpTab & { id: string }) | undefined {
  const expected = nonce.trim();
  if (!expected) return undefined;
  for (const tab of tabs) {
    const id = typeof tab.id === "string" ? tab.id.trim() : "";
    if (!id) continue;
    const url = typeof tab.url === "string" ? tab.url : "";
    if (parseCkptNonce(url) === expected) {
      return { ...tab, id };
    }
  }
  return undefined;
}

export async function findLiveTabByNonce(
  port: number,
  nonce: string,
): Promise<(CdpTab & { id: string }) | undefined> {
  const tabs = await cdpTabs(port);
  return selectTabByNonce(tabs, nonce);
}


export type CloseOwnedTabResult =
  | "closed"
  | "already_gone"
  | "list-unavailable"
  | "refused_conflicting_nonce"
  | "refused_missing_browser_identity"
  | "refused_browser_instance_changed"
  | "refused_no_evidence"
  | "close_failed"
  | "skipped";

export async function closeOwnedTabByNonce(
  port: number,
  openedTab: Pick<OpenedTabRecord, "id" | "ckpt_nonce" | "browser_instance_id">
    | (CdpTab & { ckpt_nonce?: unknown; browser_instance_id?: unknown }),
): Promise<CloseOwnedTabResult> {
  const tabId = typeof openedTab.id === "string" ? openedTab.id.trim() : "";
  const expectedNonce = typeof openedTab.ckpt_nonce === "string" ? openedTab.ckpt_nonce.trim() : "";
  if (!expectedNonce) return "refused_no_evidence";

  const tabs = await cdpTabsForClose(port);
  if (!tabs) return "list-unavailable";

  if (tabId) {
    const live = tabs.find((tab) => tab.id === tabId);
    if (live) {
      const liveNonce = parseCkptNonce(typeof live.url === "string" ? live.url : "");
      if (liveNonce === expectedNonce) return (await closeTabById(port, tabId)) ? "closed" : "close_failed";
      if (liveNonce) return "refused_conflicting_nonce";
      const expectedBrowserInstanceId = typeof openedTab.browser_instance_id === "string"
        ? openedTab.browser_instance_id.trim()
        : "";
      if (!expectedBrowserInstanceId) return "refused_missing_browser_identity";
      if (await cdpBrowserInstanceId(port) !== expectedBrowserInstanceId) {
        return "refused_browser_instance_changed";
      }
      return (await closeTabById(port, tabId)) ? "closed" : "close_failed";
    }
  }

  const matchingIds = tabs
    .filter((tab) => parseCkptNonce(typeof tab.url === "string" ? tab.url : "") === expectedNonce)
    .map((tab) => (typeof tab.id === "string" ? tab.id.trim() : ""))
    .filter(Boolean);
  if (matchingIds.length === 0) return tabId ? "already_gone" : "skipped";

  let closed = false;
  for (const matchingId of matchingIds) {
    closed = (await closeTabById(port, matchingId)) || closed;
  }
  return closed ? "closed" : "close_failed";
}

export async function attachToOpenedTab(
  port: number,
  openedTab: CdpTab,
  targetUrl: string,
  outDir: string,
): Promise<AttachedPage> {
  const playwright = await import("playwright");
  // isLocal:true tells Playwright the CDP browser is co-located on this host, which
  // lifts the 50MB setInputFiles transfer cap that otherwise applies to "remote"
  // CDP-connected browsers. The managed browser runs on 127.0.0.1, so this is
  // always true here.
  // Without it, attachments >50MB fail with "Cannot transfer files larger than 50Mb
  // to a browser not co-located with the server" (the python runner has always set
  // is_local=True for the same reason). noDefaults:true matches the Python runner's
  // no_defaults=True path and avoids Playwright applying default context overrides
  // such as focus emulation or global download behavior to the user's shared browser.
  const browser = await playwright.chromium.connectOverCDP(cdpEndpoint(port), { isLocal: true, noDefaults: true });
  try {
    return await bindOpenedTab(browser, port, openedTab, targetUrl, outDir);
  } catch (err) {
    try {
      await browser.close();
    } catch {
      // Ignore cleanup errors while preserving the primary attach failure.
    }
    throw err;
  }
}

async function bindOpenedTab(
  browser: any,
  port: number,
  openedTab: CdpTab,
  _targetUrl: string,
  outDir: string,
): Promise<AttachedPage> {
  const contexts: any[] = Array.isArray(browser.contexts?.()) ? browser.contexts() : browser.contexts ?? [];
  if (contexts.length === 0) throw new RunnerError("tab-binding-failed", "No browser context found in CDP session.");

  for (const context of contexts) {
    try {
      context.setDefaultTimeout?.(10_000);
    } catch {
      // Best effort only.
    }
  }

  const openedId = openedTab.id;
  const deadline = Date.now() + 30_000;
  const seen: string[] = [];
  while (Date.now() < deadline) {
    for (const context of contexts) {
      const pages: any[] = Array.isArray(context.pages?.()) ? context.pages() : context.pages ?? [];
      for (const page of [...pages].reverse()) {
        const current = safeString(page.url?.());
        if (current && !seen.includes(current)) seen.push(current);
        const targetId = await pageTargetId(context, page);
        if (openedId && targetId === openedId) {
          try {
            page.setDefaultTimeout?.(10_000);
          } catch {
            // Best effort only.
          }
          await ensureInteractiveViewport(page);
          return { browser, context, page };
        }
      }
    }
    await sleep(500);
  }

  if (openedId) {
    await preserveOpenedTabAttachTimeout(outDir, openedTab);
  }
  await writeJsonAtomic(join(resolve(outDir), "cdp-pages.json"), { pages: await cdpTabs(port), seen_urls: seen });
  throw new RunnerError(
    "tab-binding-failed",
    `Opened ChatGPT tab via CDP REST, but Playwright did not see the exact opened target in time. opened_tab_id=${JSON.stringify(openedId)}; pages seen=${JSON.stringify(seen)}`,
  );
}

export function needsAutomationViewport(dimensions: BrowserViewportDimensions): boolean {
  return dimensions.width <= 0 || dimensions.height <= 0;
}

async function ensureInteractiveViewport(page: any): Promise<void> {
  let dimensions: BrowserViewportDimensions | undefined;
  for (let attempt = 0; attempt < 10; attempt += 1) {
    try {
      dimensions = await page.evaluate(() => ({
        width: window.innerWidth,
        height: window.innerHeight,
      }));
      break;
    } catch {
      await sleep(100);
    }
  }

  // A normal visible browser owns its viewport, so leave it untouched. Atlas'
  // OWL host has no native WebViewHost for CDP-created pages and reports 0x0;
  // applying an emulated viewport makes clicks, paste, uploads, and screenshots
  // usable without perturbing browsers that already have a real window.
  if (!dimensions || !needsAutomationViewport(dimensions)) return;
  if (typeof page.setViewportSize !== "function") {
    throw new RunnerError("tab-binding-failed", "CDP page has a zero-sized viewport and cannot be resized.");
  }
  await page.setViewportSize(AUTOMATION_VIEWPORT);
}

// Build a TrimCdp surface (see cookies.ts) over a Playwright context+page using a CDP
// session, mirroring download.ts's Network-domain usage. Scoped to chatgpt.com cookies.
// The session is opened lazily and reused across getCookies/deleteCookie calls.
export async function makeCookieTrimCdp(
  context: any,
  page: any,
): Promise<{
  getCookies(): Promise<Array<{ name: string; value: string; domain?: string; path?: string }>>;
  deleteCookie(cookie: { name: string; domain?: string; path?: string }): Promise<void>;
  dispose(): Promise<void>;
}> {
  const session = await context.newCDPSession(page);
  await session.send("Network.enable").catch(() => {});
  return {
    async getCookies() {
      const result = await session.send("Network.getCookies", { urls: ["https://chatgpt.com/"] });
      const cookies = Array.isArray(result?.cookies) ? result.cookies : [];
      return cookies
        .filter((c: any) => c && typeof c.name === "string" && typeof c.value === "string")
        .map((c: any) => ({ name: c.name, value: c.value, domain: c.domain, path: c.path }));
    },
    async deleteCookie(cookie) {
      const params: Record<string, unknown> = { name: cookie.name };
      if (cookie.domain) params.domain = cookie.domain;
      if (cookie.path) params.path = cookie.path;
      try {
        await session.send("Network.deleteCookies", params);
      } catch {
        // Retry with the url form (some partitioned cookies need it).
        await session.send("Network.deleteCookies", {
          name: cookie.name,
          url: `https://chatgpt.com${cookie.path || "/"}`,
        });
      }
    },
    async dispose() {
      try {
        await session.detach?.();
      } catch {
        // best effort
      }
    },
  };
}

export async function pageTargetId(context: any, page: any): Promise<string | undefined> {
  try {
    const session = await context.newCDPSession(page);
    const info = await session.send("Target.getTargetInfo");
    await session.detach?.();
    const targetId = info?.targetInfo?.targetId;
    return typeof targetId === "string" ? targetId : undefined;
  } catch {
    return undefined;
  }
}

export async function activateTabById(
  port: number,
  tabId: string,
  timeoutMs = 2_000,
): Promise<boolean> {
  const id = tabId.trim();
  if (!id) return false;
  const url = `${cdpEndpoint(port)}/json/activate/${encodeURIComponent(id)}`;
  for (const method of ["PUT", "GET"] as const) {
    try {
      const response = await fetchWithTimeout(url, { method }, Math.max(1, timeoutMs));
      if (response.status >= 200 && response.status < 300) return true;
      if (response.status !== 405 && response.status !== 501) return false;
    } catch {
      return false;
    }
  }
  return false;
}

async function preserveOpenedTabAttachTimeout(outDir: string, openedTab: CdpTab): Promise<void> {
  try {
    const existing = await readJson(join(resolve(outDir), "opened-tab.json"));
    if (existing && typeof existing === "object" && !Array.isArray(existing) && "ckpt_nonce" in existing) {
      await writeJsonAtomic(join(resolve(outDir), "opened-tab.json"), { ...existing, attach_timed_out: true });
      return;
    }
  } catch {
    // Fall through to raw diagnostic.
  }
  await appendWarning(outDir, "tab-binding-failed", "opened-tab.json had no enriched nonce metadata at attach timeout");
  await writeJsonAtomic(join(resolve(outDir), "opened-tab-raw-attach-timeout.json"), {
    ...openedTab,
    attach_timed_out: true,
  });
}


async function cdpTabsForClose(port: number): Promise<CdpTab[] | undefined> {
  try {
    const response = await fetchWithTimeout(`${cdpEndpoint(port)}/json`, { method: "GET" }, 3000);
    const data = await response.json();
    return normalizeCdpTabs(data);
  } catch {
    return undefined;
  }
}

async function closeTabById(port: number, tabId: string): Promise<boolean> {
  const url = `${cdpEndpoint(port)}/json/close/${encodeURIComponent(tabId)}`;
  for (const method of ["PUT", "GET"] as const) {
    try {
      const response = await fetchWithTimeout(url, { method }, 3000);
      if (response.status >= 200 && response.status < 300) return true;
      if (response.status !== 405 && response.status !== 501) return false;
    } catch {
      return false;
    }
  }
  return false;
}

async function fetchWithTimeout(url: string, init: RequestInit, timeoutMs: number): Promise<Response> {
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), timeoutMs);
  try {
    return await fetch(url, { ...init, signal: controller.signal });
  } finally {
    clearTimeout(timeout);
  }
}

function tolerantDecode(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

function safeString(value: unknown): string {
  return typeof value === "string" ? value : "";
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolveSleep) => setTimeout(resolveSleep, ms));
}
