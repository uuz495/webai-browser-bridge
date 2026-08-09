#!/usr/bin/env -S node --experimental-strip-types
// Stage N2 — live CDP smoke test (operator-gated, zero ChatGPT quota).
//
// PURPOSE
// -------
// Catch ChatGPT/browser UI drift BEFORE a real run. Against the already-running,
// already-logged-in Atlas CDP host, this opens a TEMPORARY chat, then asserts
// that the load-bearing selector GROUPS in selectors.ts still RESOLVE to a
// locatable element. It is strictly READ-ONLY: it never clicks, types, submits,
// or downloads, so it spends NO ChatGPT quota and is safe to run repeatedly.
//
// If a load-bearing selector group resolves nothing, the smoke exits non-zero —
// that non-zero exit is the drift alarm: a real run would have broken.
//
// OPERATOR-GATED / NEVER IN CI
// ----------------------------
// Runs only when BOTH conditions hold:
//   1. env WEBAI_SMOKE=1 is set explicitly, and
//   2. a CDP endpoint is reachable on the port (default 9222).
// Otherwise it prints "skipped (operator-gated)" and exits 0. This guarantees it
// never runs under CI or `npm test`.
//
// SAFETY
// ------
// The temp tab is opened with a unique #ckpt nonce and is ALWAYS closed by that
// nonce in a finally block (closeOwnedTabByNonce), so a failure never leaks a
// tab and we never touch other tabs.
//
// SINGLE DRIFT POINT
// ------------------
// Every selector is imported from ./selectors.ts. This file hardcodes NO
// selector literals — that is the whole point.
import process from "node:process";
import { mkdtemp } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  attachToOpenedTab,
  buildCkptUrl,
  cdpAvailable,
  closeOwnedTabByNonce,
  newCkptNonce,
  normalizeBrowserOpenMode,
  openTabForBrowser,
  ownerSessionId,
  type CdpTab,
} from "./cdp.ts";
import {
  MODEL_BUTTON_SELECTORS,
  COMPOSER_SELECTORS,
  SEND_BUTTON_SELECTORS,
  PER_FILE_DOWNLOAD_SELECTORS,
  DOWNLOAD_CONTROL_QUERY,
} from "./selectors.ts";

const PORT = Number(process.env.CDP_PORT ?? process.env.WEBAI_CDP_PORT ?? "9222");
const TEMP_CHAT_URL = "https://chatgpt.com/?temporary-chat=true";
// SPA render grace before probing — model pill/composer mount asynchronously.
const RENDER_WAIT_MS = Number(process.env.WEBAI_SMOKE_RENDER_MS ?? "4000");

function log(step: string, detail: unknown): void {
  const text = typeof detail === "string" ? detail : JSON.stringify(detail);
  process.stdout.write(`[smoke] ${step}: ${text}\n`);
}

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

// closeOwnedTabByNonce outcomes that mean the owned tab is GONE (not leaked).
// Anything else (close_failed / list-unavailable / refused_* / skipped) means we
// could NOT confirm the tab was closed — treat it as a cleanup failure.
const TAB_CONFIRMED_GONE = new Set<string>(["closed", "already_gone"]);

// A load-bearing selector GROUP: the runner needs AT LEAST ONE selector in the
// group to resolve to a locatable element. `optional` groups are probed for
// visibility (drift signal) but never fail the smoke — e.g. the model pill on a
// brand-new temp chat, or download controls which only exist once an assistant
// answer has rendered (we never produce one here — zero quota).
interface SelectorGroup {
  name: string;
  selectors: string[];
  optional: boolean;
}

// Resolve a group READ-ONLY. Returns the first selector whose locator finds a
// matching element (preferring a visible one), or undefined if none match.
async function resolveGroup(page: any, selectors: string[]): Promise<string | undefined> {
  let firstPresent: string | undefined;
  for (const sel of selectors) {
    try {
      const loc = page.locator(sel).first();
      const count = await loc.count();
      if (count > 0) {
        if (firstPresent === undefined) firstPresent = sel;
        const visible = await loc.isVisible().catch(() => false);
        if (visible) return sel; // prefer a visible match
      }
    } catch {
      // Malformed/unsupported selector for this engine — try the next one.
    }
  }
  // No visible match; fall back to "present in DOM" so a hidden-but-existing
  // control still counts as resolved (it has not drifted away).
  return firstPresent;
}

async function main(): Promise<number> {
  // --- Hard CI exclusion (checked FIRST, absolute) -------------------------
  // Even if WEBAI_SMOKE=1 AND a debug browser is somehow reachable on the port,
  // NEVER run the live probe under CI. WEBAI_SMOKE + reachable-CDP is the operator
  // gate; this `CI` check is the airtight "never in CI" guarantee (review fix).
  if (process.env.CI) {
    log("skipped", "CI environment detected — the live CDP smoke never runs in CI");
    return 0;
  }
  // --- Operator gate -------------------------------------------------------
  if (process.env.WEBAI_SMOKE !== "1") {
    log("skipped", "operator-gated (set WEBAI_SMOKE=1 to run the live CDP smoke)");
    return 0;
  }
  const available = await cdpAvailable(PORT);
  if (!available) {
    log("skipped", `operator-gated (no CDP endpoint reachable on 127.0.0.1:${PORT})`);
    return 0;
  }

  const outDir = await mkdtemp(join(tmpdir(), "webai-smoke-"));
  log("out-dir", outDir);
  log("cdp-available", available);

  // Load-bearing groups, asserted read-only. Model pill + download controls are
  // optional because they may legitimately be absent on a fresh, empty temp chat
  // (no answer yet) — we still probe + report them as a soft drift signal.
  const groups: SelectorGroup[] = [
    { name: "MODEL_BUTTON_SELECTORS", selectors: MODEL_BUTTON_SELECTORS, optional: true },
    { name: "COMPOSER_SELECTORS", selectors: COMPOSER_SELECTORS, optional: false },
    { name: "SEND_BUTTON_SELECTORS", selectors: SEND_BUTTON_SELECTORS, optional: false },
    { name: "PER_FILE_DOWNLOAD_SELECTORS", selectors: PER_FILE_DOWNLOAD_SELECTORS, optional: true },
    { name: "DOWNLOAD_CONTROL_QUERY", selectors: [DOWNLOAD_CONTROL_QUERY], optional: true },
  ];

  const nonce = newCkptNonce();
  const targetUrl = buildCkptUrl(TEMP_CHAT_URL, nonce);
  log("nonce", nonce);

  const requestedMode = normalizeBrowserOpenMode(process.env.WEBAI_BROWSER_OPEN_MODE);
  const openedResult = await openTabForBrowser(PORT, targetUrl, requestedMode);
  const opened = openedResult.tab;
  log("browser-open-mode", openedResult.mode);
  log("opened-tab-id", opened.id);
  // Closure record for closeOwnedTabByNonce: id + the nonce we own.
  const record: CdpTab & { ckpt_nonce: string; owner_session_id: string } = {
    ...opened,
    ckpt_nonce: nonce,
    owner_session_id: ownerSessionId(),
  };

  let attached: any;
  const missingRequired: string[] = [];
  let authenticationFailed = false;
  let cleanupFailed = false;
  try {
    attached = await attachToOpenedTab(PORT, opened, targetUrl, outDir);
    const page = attached.page;
    // Bounded poll for the REQUIRED groups instead of a blind fixed wait: a slow
    // A slow browser/SPA load must not trigger a false drift alarm. We retry the required
    // groups (read-only) until they all resolve OR the render budget elapses, then
    // do the single reporting pass below. (review fix: replaces a static 4s sleep.)
    const requiredGroups = groups.filter((g) => !g.optional);
    const deadline = Date.now() + RENDER_WAIT_MS;
    while (Date.now() < deadline) {
      const hits = await Promise.all(requiredGroups.map((g) => resolveGroup(page, g.selectors)));
      if (hits.every((h) => h !== undefined)) break;
      await delay(250);
    }
    log("page-url", String(page.url?.()));

    // The logged-out landing page deliberately exposes a composer-like control and several of the
    // same test IDs as an authenticated temporary chat. Selector resolution alone therefore cannot
    // prove the runner is usable. Fail closed when ChatGPT renders its explicit login/signup actions.
    const loginActions = page.locator(
      '[data-testid="login-button"], [data-testid="signup-button"]',
    );
    if ((await loginActions.count()) > 0) {
      authenticationFailed = true;
      log("NOT-AUTHENTICATED", "ChatGPT login/signup controls are visible");
    } else {
      log("authenticated", "ChatGPT login/signup controls are absent");
    }

    for (const group of groups) {
      const hit = await resolveGroup(page, group.selectors);
      if (hit) {
        log("resolved", `${group.name} -> ${hit}`);
      } else if (group.optional) {
        log("absent-optional", `${group.name} (no match; expected on an empty temp chat — soft drift signal)`);
      } else {
        log("MISSING-REQUIRED", `${group.name} (no selector resolved — UI DRIFT)`);
        missingRequired.push(group.name);
      }
    }
  } finally {
    // Always drop the Playwright CDP browser connection...
    if (attached?.browser) {
      try {
        await attached.browser.close();
      } catch {
        /* ignore cleanup error */
      }
    }
    // ...and ALWAYS close our owned temp tab by nonce so we never leak it. A
    // cleanup that cannot CONFIRM the tab is gone is a smoke FAILURE: a smoke that
    // leaks its temp tab must not report success (review fix — was swallowed).
    try {
      const closeResult = await closeOwnedTabByNonce(PORT, record);
      log("close-by-nonce", closeResult);
      if (!TAB_CONFIRMED_GONE.has(String(closeResult))) {
        cleanupFailed = true;
        log("close-by-nonce-LEAK", `owned tab not confirmed closed (result=${closeResult})`);
      }
    } catch (err) {
      cleanupFailed = true;
      log("close-by-nonce-error", err instanceof Error ? err.message : String(err));
    }
  }

  if (missingRequired.length > 0) {
    log("DRIFT", `load-bearing selector groups failed to resolve: ${missingRequired.join(", ")}`);
    return 1;
  }
  if (authenticationFailed) {
    log("AUTH-REQUIRED", "the CDP browser profile must be logged in before web tasks can run");
    return 1;
  }
  if (cleanupFailed) {
    log("LEAK", "owned temp tab could not be confirmed closed — failing the smoke (do not report success)");
    return 1;
  }
  log("done", "all load-bearing selector groups resolved (no drift); owned tab closed");
  return 0;
}

main()
  .then((code) => {
    process.exitCode = code;
  })
  .catch((err: unknown) => {
    process.stderr.write(`[smoke] FAILED: ${err instanceof Error ? err.stack ?? err.message : String(err)}\n`);
    process.exitCode = 1;
  });
