import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import {
  AUTOMATION_VIEWPORT,
  atlasLaunchServicesName,
  browserInstanceIdFromVersion,
  browserOpenModeFromProcessCommand,
  buildCkptUrl,
  closeOwnedTabByNonce,
  isTemporaryChatUrl,
  needsAutomationViewport,
  newCkptNonce,
  normalizeBrowserOpenMode,
  normalizeCdpTabs,
  parseCkptNonce,
  requireOpenedTab,
  selectTabById,
  selectTabByNonce,
} from "../src/cdp.ts";

test("browser instance identity accepts only a canonical CDP browser websocket", () => {
  assert.equal(
    browserInstanceIdFromVersion({
      webSocketDebuggerUrl: "ws://127.0.0.1:9222/devtools/browser/browser-instance-123",
    }),
    "browser-instance-123",
  );
  assert.equal(browserInstanceIdFromVersion({ webSocketDebuggerUrl: "ws://127.0.0.1:9222/devtools/page/tab" }), undefined);
  assert.equal(browserInstanceIdFromVersion({ webSocketDebuggerUrl: "https://127.0.0.1/devtools/browser/id" }), undefined);
  assert.equal(browserInstanceIdFromVersion({ webSocketDebuggerUrl: "ws://127.0.0.1/devtools/browser/bad%2Fid" }), undefined);
  assert.equal(browserInstanceIdFromVersion({}), undefined);
});

test("browser open mode keeps Atlas native tabs visible and preserves CDP REST fallback", () => {
  assert.equal(atlasLaunchServicesName("/Applications/ChatGPT Atlas.app"), "ChatGPT Atlas");
  assert.equal(atlasLaunchServicesName("ChatGPT Atlas Preview"), "ChatGPT Atlas Preview");
  assert.equal(normalizeBrowserOpenMode(undefined), "auto");
  assert.equal(normalizeBrowserOpenMode("atlas"), "atlas_native");
  assert.equal(normalizeBrowserOpenMode("cdp-rest"), "cdp_rest");
  assert.throws(() => normalizeBrowserOpenMode("safari"), /unsupported browser_open_mode/);
  assert.equal(
    browserOpenModeFromProcessCommand(
      "/Applications/ChatGPT Atlas.app/Contents/Support/ChatGPT Atlas.app/Contents/MacOS/ChatGPT Atlas --remote-debugging-port=9222",
    ),
    "atlas_native",
  );
  assert.equal(
    browserOpenModeFromProcessCommand("/Applications/Comet.app/Contents/MacOS/Comet --remote-debugging-port=9222"),
    "cdp_rest",
  );
  const source = readFileSync(fileURLToPath(new URL("../src/cdp.ts", import.meta.url)), "utf8");
  assert.match(source, /webaiPastePrepare/);
  assert.match(source, /webaiOpenWindowReady/);
  assert.match(source, /webaiOpenFinish/);
  assert.match(source, /spawnSync\("\/usr\/bin\/open", \["-a", atlasApplication, targetUrl\]/);
  assert.doesNotMatch(source, /spawnSync\("\/usr\/bin\/open", \["-g", "-a", atlasApp/);
  assert.match(source, /if \(operationError\) \{\s*if \(live\) await closeTabById/);
});

test("isTemporaryChatUrl only accepts a confirmed https chatgpt.com temporary-chat URL", () => {
  // Positive: temporary-chat=true on chatgpt.com over https (with/without nonce or other params)
  assert.equal(isTemporaryChatUrl("https://chatgpt.com/?temporary-chat=true"), true);
  assert.equal(isTemporaryChatUrl("https://chatgpt.com/?temporary-chat=true#ckpt=abc"), true);
  assert.equal(isTemporaryChatUrl("https://chatgpt.com/?foo=1&temporary-chat=true"), true);
  // Scheme is case-insensitive (RFC 3986); URL.protocol normalizes to lowercase, so uppercase
  // HTTPS is accepted — parity with the gate's eq_ignore_ascii_case check.
  assert.equal(isTemporaryChatUrl("HTTPS://chatgpt.com/?temporary-chat=true"), true);
  // Negative: not temporary, wrong value, wrong host/scheme, deep-research-style persistent chat
  assert.equal(isTemporaryChatUrl("https://chatgpt.com/"), false);
  assert.equal(isTemporaryChatUrl("https://chatgpt.com/?temporary-chat=false"), false);
  assert.equal(isTemporaryChatUrl("https://chatgpt.com/c/abc123"), false);
  assert.equal(isTemporaryChatUrl("https://chatgpt.com/g/deep-research"), false);
  // Persistent conversation routes with the flag bolted on must STILL be rejected (review C2):
  // appending ?temporary-chat=true to a saved conversation does not make it ephemeral.
  assert.equal(isTemporaryChatUrl("https://chatgpt.com/c/abc123?temporary-chat=true"), false);
  assert.equal(isTemporaryChatUrl("https://chatgpt.com/g/g-xyz/c/abc?temporary-chat=true"), false);
  assert.equal(isTemporaryChatUrl("https://chatgpt.com/share/abc?temporary-chat=true"), false);
  assert.equal(isTemporaryChatUrl("http://chatgpt.com/?temporary-chat=true"), false); // not https
  assert.equal(isTemporaryChatUrl("https://evil.com/?temporary-chat=true"), false);
  assert.equal(isTemporaryChatUrl("https://chatgpt.com.evil.com/?temporary-chat=true"), false);
  assert.equal(isTemporaryChatUrl(""), false);
  assert.equal(isTemporaryChatUrl("not a url"), false);
});

test("ckpt nonce generation and URL parse/build are compatible with fragment and query forms", () => {
  const nonce = newCkptNonce();
  assert.ok(nonce.length >= 12);
  assert.equal(parseCkptNonce(`https://chatgpt.com/?temporary-chat=true#ckpt=${encodeURIComponent(nonce)}`), nonce);
  assert.equal(parseCkptNonce(`https://chatgpt.com/?temporary-chat=true&ckpt=${encodeURIComponent(nonce)}`), nonce);
  assert.equal(parseCkptNonce("https://chatgpt.com/?temporary-chat=true#other=1"), undefined);

  const built = buildCkptUrl("https://chatgpt.com/?temporary-chat=true#existing=1", "abc 123");
  assert.equal(parseCkptNonce(built), "abc 123");
  assert.match(built, /#existing=1&ckpt=/);
});

test("selectTabByNonce binds a follow-up to the live parent tab by #ckpt nonce (Stage M)", () => {
  const nonce = "parent-nonce-XYZ";
  const tabs = [
    { id: "T-other", url: "https://chatgpt.com/?temporary-chat=true#ckpt=someone-else" },
    { id: "T-parent", url: `https://chatgpt.com/?temporary-chat=true#ckpt=${encodeURIComponent(nonce)}` },
    { id: "T-noid-but-match", url: `https://chatgpt.com/?temporary-chat=true#ckpt=${encodeURIComponent(nonce)}` },
  ];
  // Matches by nonce, NEVER by position; returns the live tab carrying the nonce with a usable id.
  const found = selectTabByNonce(tabs, nonce);
  assert.ok(found, "must find the parent tab by nonce");
  assert.equal(found!.id, "T-parent");

  // Gone parent tab => undefined (the follow-up then fails terminally rather than open a new tab).
  assert.equal(selectTabByNonce(tabs, "no-such-nonce"), undefined);
  // Empty nonce is never a match.
  assert.equal(selectTabByNonce(tabs, ""), undefined);
  // Tabs without a usable id are skipped even if the URL matches.
  assert.equal(
    selectTabByNonce([{ url: `https://chatgpt.com/?temporary-chat=true#ckpt=${nonce}` }], nonce),
    undefined,
  );
});

test("selectTabById binds only one exact page target after canonical navigation removes the nonce", () => {
  const tabs = [
    { id: "target-parent", type: "page", url: "https://chatgpt.com/c/root" },
    { id: "target-worker", type: "worker", url: "https://chatgpt.com/c/root" },
    { id: "target-other", type: "page", url: "https://chatgpt.com/c/other" },
  ];
  assert.equal(selectTabById(tabs, " target-parent ")?.id, "target-parent");
  assert.equal(selectTabById(tabs, "target-worker"), undefined);
  assert.equal(selectTabById(tabs, ""), undefined);
});

test("owned-tab cleanup uses browser instance identity after canonical navigation removes the nonce", async () => {
  const originalFetch = globalThis.fetch;
  let observedInstance = "browser-current";
  let closed = false;
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input);
    if (url.endsWith("/json")) {
      return new Response(JSON.stringify(closed ? [] : [{
        id: "target-parent",
        type: "page",
        url: "https://chatgpt.com/c/root",
      }]), { status: 200, headers: { "content-type": "application/json" } });
    }
    if (url.endsWith("/json/version")) {
      return new Response(JSON.stringify({
        webSocketDebuggerUrl: `ws://127.0.0.1/devtools/browser/${observedInstance}`,
      }), { status: 200, headers: { "content-type": "application/json" } });
    }
    if (url.includes("/json/close/target-parent") && init?.method === "PUT") {
      closed = true;
      return new Response("", { status: 200 });
    }
    return new Response("", { status: 404 });
  }) as typeof fetch;
  try {
    assert.equal(await closeOwnedTabByNonce(9222, {
      id: "target-parent",
      ckpt_nonce: "nonce-parent",
      browser_instance_id: "browser-current",
    }), "closed");
    assert.equal(closed, true);

    closed = false;
    observedInstance = "browser-restarted";
    assert.equal(await closeOwnedTabByNonce(9222, {
      id: "target-parent",
      ckpt_nonce: "nonce-parent",
      browser_instance_id: "browser-current",
    }), "refused_browser_instance_changed");
    assert.equal(closed, false);

    assert.equal(await closeOwnedTabByNonce(9222, {
      id: "target-parent",
      ckpt_nonce: "nonce-parent",
    }), "refused_missing_browser_identity");
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("normalizeCdpTabs tolerates malformed CDP tab listings", () => {
  assert.deepEqual(normalizeCdpTabs({ error: "nope" }), []);
  assert.deepEqual(normalizeCdpTabs(null), []);
  assert.deepEqual(normalizeCdpTabs([{ id: "1" }, null, "bad", { id: "2", url: "u" }]), [
    { id: "1" },
    { id: "2", url: "u" },
  ]);
});

test("requireOpenedTab fails closed without a usable target id", () => {
  assert.equal(requireOpenedTab({ id: "target-1", url: "https://chatgpt.com" }).id, "target-1");
  assert.throws(() => requireOpenedTab({ error: "transient" }), /no usable tab id/);
  assert.throws(() => requireOpenedTab([]), /no usable tab id/);
});

test("attachToOpenedTab connects with isLocal:true and noDefaults:true", () => {
  // Regression guard for two invariants on the rust_ts CDP attach:
  //  - isLocal:true lifts the 50MB setInputFiles cap (the browser is on 127.0.0.1);
  //    without it, large attachments regress to "Cannot transfer files larger than 50Mb".
  //  - noDefaults:true matches the Python runner's no_defaults=True: it stops Playwright
  //    applying default-context overrides (focus emulation etc.) to the user's shared
  //    browser, so a background run does not steal focus / perturb the active tab.
  // connectOverCDP is reached through a dynamic import("playwright"), so we assert at the
  // source level rather than spinning up a real browser.
  const src = readFileSync(fileURLToPath(new URL("../src/cdp.ts", import.meta.url)), "utf8");
  assert.match(src, /connectOverCDP\(\s*cdpEndpoint\(port\)\s*,\s*\{[^}]*\bisLocal:\s*true\b[^}]*\}\s*\)/);
  assert.match(src, /connectOverCDP\(\s*cdpEndpoint\(port\)\s*,\s*\{[^}]*\bnoDefaults:\s*true\b[^}]*\}\s*\)/);
  assert.match(src, /await ensureInteractiveViewport\(page\)/);
});

test("only zero-sized OWL pages receive the automation viewport", () => {
  assert.deepEqual(AUTOMATION_VIEWPORT, { width: 1440, height: 900 });
  assert.equal(needsAutomationViewport({ width: 0, height: 0 }), true);
  assert.equal(needsAutomationViewport({ width: 1440, height: 0 }), true);
  assert.equal(needsAutomationViewport({ width: 0, height: 900 }), true);
  assert.equal(needsAutomationViewport({ width: 1280, height: 720 }), false);
});
