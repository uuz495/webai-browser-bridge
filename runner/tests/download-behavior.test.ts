import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

// Q5 regression guard (2026-06-22): download capture must keep using CDP
// Page.setDownloadBehavior, NOT Playwright's default-context download events.
//
// Why this matters: cdp.ts attaches with connectOverCDP(..., { noDefaults: true })
// to avoid perturbing the user's shared browser (focus emulation, default context
// overrides). noDefaults leaves acceptDownloads at the browser's setting rather than
// forcing Playwright's context default. That is SAFE only because download capture
// is CDP-native (Page/Browser.setDownloadBehavior over a raw CDP session) and does
// not depend on page.on("download") / waitForEvent("download") / acceptDownloads.
// If someone ever switches download.ts back to Playwright download events, that would
// silently break under noDefaults — this source-level guard turns that into a red test.
const src = readFileSync(fileURLToPath(new URL("../src/download.ts", import.meta.url)), "utf8");

test("download capture uses CDP Page.setDownloadBehavior (compatible with connectOverCDP noDefaults)", () => {
  assert.match(src, /Page\.setDownloadBehavior/);
  assert.match(src, /newCDPSession/);
});

test("download capture does NOT rely on Playwright download events / acceptDownloads", () => {
  // These would couple capture to the Playwright default context, which noDefaults:true
  // intentionally does not configure — keep them out of the download path.
  assert.doesNotMatch(src, /\.on\(\s*["']download["']/);
  assert.doesNotMatch(src, /waitForEvent\(\s*["']download["']/);
  assert.doesNotMatch(src, /acceptDownloads/);
});
