import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  BrowserBackendRouter,
  CdpBrowserBackend,
  browserBackendIdFromProcessCommand,
  browserBundleIdFromProcessCommand,
  buildBrowserBackendOrder,
  nativePasteBundleIdForBackend,
  type BrowserBackendDependencies,
  type BrowserBackendEvents,
} from "../src/browser-backends.ts";

const quietEvents: BrowserBackendEvents = {
  phase: () => undefined,
  warning: () => undefined,
};

test("browser backend identity and native-paste policy cover Atlas, Comet, and Chrome profiles", () => {
  const cases = [
    [
      "/Applications/ChatGPT Atlas.app/Contents/Support/ChatGPT Atlas.app/Contents/MacOS/ChatGPT Atlas --remote-debugging-port=9222",
      "atlas",
      "com.openai.atlas.web",
    ],
    [
      "/Applications/Comet.app/Contents/MacOS/Comet --remote-debugging-port=9223",
      "comet",
      "ai.perplexity.comet",
    ],
    [
      "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --remote-debugging-port=9333",
      "chrome",
      "com.google.Chrome",
    ],
    [
      "/Applications/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing --remote-debugging-port=9444",
      "chrome-for-testing",
      "com.google.Chrome.forTesting",
    ],
    [
      "/Applications/Chromium.app/Contents/MacOS/Chromium --remote-debugging-port=9555",
      "chromium",
      "org.chromium.Chromium",
    ],
  ] as const;
  for (const [command, id, bundle] of cases) {
    assert.equal(browserBackendIdFromProcessCommand(command), id);
    assert.equal(browserBundleIdFromProcessCommand(command), bundle);
    assert.equal(nativePasteBundleIdForBackend(id), bundle);
  }
  assert.equal(browserBackendIdFromProcessCommand("/Applications/Safari.app/Contents/MacOS/Safari"), undefined);
});

test("backend router selects and starts the next ordered backend without ChatGPT-provider logic", async () => {
  const ready = new Set<number>();
  const starts: string[] = [];
  const opens: Array<{ port: number; mode: string; url: string }> = [];
  const attaches: number[] = [];
  const warnings: string[] = [];
  const dependencies: BrowserBackendDependencies = {
    available: async (port) => ready.has(port),
    instanceId: async (port) => `browser-${port}`,
    open: async (port, targetUrl, mode) => {
      opens.push({ port, mode, url: targetUrl });
      return { tab: { id: `tab-${port}`, url: targetUrl }, mode: mode === "auto" ? "cdp_rest" : mode };
    },
    attach: async (port) => {
      attaches.push(port);
      return { browser: {}, context: {}, page: {} };
    },
    findByNonce: async (port, nonce) => ({ id: `${port}-${nonce}` }),
    findById: async (port, targetId) => ({ id: targetId, port }),
    start: (command) => {
      starts.push(command);
      ready.add(9223);
      return { ok: true };
    },
    listenerProcesses: (port) => port === 9223
      ? [{
          command: "/Applications/Comet.app/Contents/MacOS/Comet --remote-debugging-port=9223",
          executablePath: "/Applications/Comet.app/Contents/MacOS/Comet",
        }]
      : [],
    sleep: async () => undefined,
  };
  const router = new BrowserBackendRouter(buildBrowserBackendOrder({
    primaryCdpPort: 9222,
    fallbackCdpPort: 9223,
    fallbackStartCommand: "start-comet 9223",
    fallbackReadyTimeoutMs: 1,
  }, dependencies));
  const selected = await router.selectInitial({
    ...quietEvents,
    warning: (_kind, message) => {
      warnings.push(message);
    },
  });

  assert.ok(selected);
  assert.equal(selected.id, "comet");
  assert.equal(selected.role, "fallback");
  assert.equal(selected.cdpPort, 9223);
  assert.equal(await selected.instanceId(), "browser-9223");
  assert.deepEqual(starts, ["start-comet 9223"]);
  assert.match(warnings.join("\n"), /comet fallback/);
  const opened = await selected.openTab("https://chatgpt.com/#ckpt=one");
  assert.equal(opened.tab.id, "tab-9223");
  await selected.attach(opened.tab, "https://chatgpt.com/#ckpt=one", "/tmp/out");
  assert.deepEqual(opens, [{ port: 9223, mode: "cdp_rest", url: "https://chatgpt.com/#ckpt=one" }]);
  assert.deepEqual(attaches, [9223]);
  const reused = await selected.findTabByNonce("parent");
  assert.ok(reused);
  assert.equal(reused.id, "9223-parent");
  assert.equal((await selected.findTabById("target-parent"))?.id, "target-parent");
  assert.equal(selected.nativePasteBundleId(), "ai.perplexity.comet");
});

test("a stock Chrome debug profile satisfies the same backend contract as Atlas and Comet", async () => {
  const chromeCommand = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/tmp/chrome-owner --remote-debugging-port=9333";
  const dependencies: BrowserBackendDependencies = {
    available: async () => true,
    instanceId: async () => "chrome-instance",
    open: async (_port, targetUrl) => ({ tab: { id: "chrome-tab", url: targetUrl }, mode: "cdp_rest" }),
    attach: async () => ({ browser: {}, context: {}, page: {} }),
    findByNonce: async () => undefined,
    findById: async (_port, targetId) => ({ id: targetId }),
    start: () => ({ ok: true }),
    listenerProcesses: () => [{
      command: chromeCommand,
      executablePath: "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    }],
    sleep: async () => undefined,
  };
  const backend = new CdpBrowserBackend({
    id: "cdp",
    role: "primary",
    cdpPort: 9333,
    openMode: "auto",
    readyTimeoutMs: 0,
  }, dependencies);

  assert.equal(await backend.ensureReady(quietEvents), true);
  assert.equal(backend.id, "chrome");
  assert.equal(await backend.instanceId(), "chrome-instance");
  assert.equal(backend.nativePasteBundleId(), "com.google.Chrome");
  assert.equal((await backend.openTab("https://chatgpt.com/")).tab.id, "chrome-tab");
  assert.equal(typeof backend.attach, "function");
  assert.equal(typeof backend.findTabByNonce, "function");
  assert.equal(typeof backend.findTabById, "function");
  assert.equal(typeof backend.selectSecretExemptProfile, "function");
});

test("ChatGPT orchestration depends on the backend contract rather than browser primitives", () => {
  const source = readFileSync(
    fileURLToPath(new URL("../src/providers/chatgpt.ts", import.meta.url)),
    "utf8",
  );
  assert.doesNotMatch(source, /\b(?:cdpAvailable|openTabForBrowser|attachToOpenedTab|findLiveTabByNonce)\b/);
  assert.match(source, /config\.browser\.openTab\(targetUrl\)/);
  assert.match(source, /config\.browser\.instanceId\(\)/);
  assert.match(source, /config\.browser\.findTabById\(config\.reuseTabId\)/);
  assert.match(source, /config\.browser\.attach\(openedTab, targetUrl, outDir\)/);
  assert.match(source, /config\.browserRouter\.selectNext/);
});

test("browser fallback launch is detached and CDP readiness remains authoritative", () => {
  const source = readFileSync(
    fileURLToPath(new URL("../src/browser-backends.ts", import.meta.url)),
    "utf8",
  );
  const launcher = source.slice(source.indexOf("function startBrowserCommand"));
  assert.match(launcher, /spawn\("\/bin\/zsh"/);
  assert.match(launcher, /detached:\s*true/);
  assert.match(launcher, /stdio:\s*"ignore"/);
  assert.match(launcher, /child\.unref\(\)/);
  assert.doesNotMatch(launcher, /spawnSync\(/);
  assert.match(source, /dependencies\.available\(this\.cdpPort\)/);
});
