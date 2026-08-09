import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import test from "node:test";
import { normalizeTaskProvider } from "../src/cli.ts";
import {
  classifyGeminiAuthSnapshot,
  dispatchGeminiSubmitAtomically,
  geminiAuthCheck,
  geminiDomIndicatesAnswerComplete,
  runGeminiTask,
  submitGeminiPrompt,
} from "../src/providers/gemini.ts";
import { RunnerError } from "../src/types.ts";

test("Gemini auth classifier detects signed-in composer", () => {
  assert.equal(
    classifyGeminiAuthSnapshot({
      url: "https://gemini.google.com/app#ckpt=abc",
      title: "Gemini",
      text: "Ask Gemini",
      has_composer: true,
    }),
    "ok",
  );
});

test("Gemini auth classifier detects signed-out account walls", () => {
  assert.equal(
    classifyGeminiAuthSnapshot({
      url: "https://accounts.google.com/signin/v2/identifier",
      title: "Sign in - Google Accounts",
      text: "Use your Google Account. Sign in to continue to Gemini.",
      has_password: true,
    }),
    "signed-out",
  );
});

test("Gemini auth classifier detects region and temporary block signals", () => {
  for (const text of [
    "LOCATION_REJECTED",
    "TemporarilyBlocked",
    "Gemini is not currently available in your country.",
    "This service is unavailable for your location.",
  ]) {
    assert.equal(
      classifyGeminiAuthSnapshot({
        url: "https://gemini.google.com/app",
        title: "Gemini",
        text,
      }),
      "region-blocked",
    );
  }
});

test("Gemini auth classifier returns timeout when no decisive signal is present", () => {
  assert.equal(classifyGeminiAuthSnapshot({ url: "about:blank", text: "" }), "timeout");
  assert.equal(classifyGeminiAuthSnapshot({ timed_out: true }), "timeout");
  assert.equal(classifyGeminiAuthSnapshot({ error: "navigation failed" }), "timeout");
});

test("geminiAuthCheck accepts a fake browser snapshot without CDP", async () => {
  const page = {
    evaluate: async () => ({
      url: "https://gemini.google.com/app#ckpt=fake",
      title: "Gemini",
      text: "Ask Gemini",
      has_composer: true,
    }),
  };

  assert.equal(await geminiAuthCheck(page, { timeoutMs: 20, pollMs: 1 }), "ok");
});

test("Gemini answer completion helper waits for a post-submit answer and idle UI", () => {
  assert.equal(
    geminiDomIndicatesAnswerComplete(
      {
        response_count: 2,
        response_after_count: 1,
        newest_response_text: "Final answer",
        has_stop: false,
        generating_signal: false,
        composer_enabled: true,
      },
      1,
    ),
    true,
  );

  assert.equal(
    geminiDomIndicatesAnswerComplete(
      {
        response_count: 2,
        response_after_count: 1,
        newest_response_text: "Still streaming",
        has_stop: true,
        generating_signal: true,
        composer_enabled: false,
      },
      1,
    ),
    false,
  );

  assert.equal(
    geminiDomIndicatesAnswerComplete(
      {
        response_count: 1,
        response_after_count: 0,
        newest_response_text: "Old answer",
        has_stop: false,
        generating_signal: false,
        composer_enabled: true,
      },
      1,
    ),
    false,
  );
});

test("CLI provider dispatch recognizes Gemini tasks", () => {
  assert.equal(normalizeTaskProvider({ provider: "chatgpt" }), "chatgpt");
  assert.equal(normalizeTaskProvider({ provider: "gemini" }), "gemini");
  assert.throws(() => normalizeTaskProvider({ provider: "unknown" }), /unsupported provider/);
});

test("Gemini runner fails explicitly for attachments in v1", async () => {
  const outDir = await mkdtemp(join(tmpdir(), "webai-gemini-test-"));
  try {
    await assert.rejects(
      () =>
        runGeminiTask(
          {
            provider: "gemini",
            prompt: "hello",
            attachments: ["/tmp/input.txt"],
          },
          outDir,
        ),
      /text-only prompts/,
    );
    const status = JSON.parse(await readFile(join(outDir, "status.json"), "utf8"));
    assert.equal(status.status, "error");
    assert.equal(status.error_kind, "attachments-unsupported");
    assert.equal(status.cleanup_complete, true);
  } finally {
    await rm(outDir, { recursive: true, force: true });
  }
});

test("Gemini post-dispatch acknowledgement failure is submitted and never falls back to Enter", async () => {
  let modelSubmitActions = 0;
  const keyPresses: string[] = [];
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    click: async () => undefined,
    evaluate: async () => "div",
  };
  const page = {
    locator: () => ({ first: () => composer }),
    keyboard: {
      insertText: async () => undefined,
      press: async (key: string) => keyPresses.push(key),
    },
    evaluate: async () => {
      modelSubmitActions += 1;
      throw new Error("renderer acknowledgement lost after click");
    },
  };

  await assert.rejects(
    submitGeminiPrompt(page, "one turn only"),
    (error: unknown) => error instanceof RunnerError
      && error.kind === "submit-ambiguous"
      && error.submitted === true,
  );
  assert.equal(modelSubmitActions, 1);
  assert.equal(keyPresses.includes("Enter"), false);
});

test("Gemini atomic pre-submit mismatch dispatches nothing", async () => {
  let evaluateCalls = 0;
  const result = await dispatchGeminiSubmitAtomically({
    evaluate: async () => {
      evaluateCalls += 1;
      return { status: "prompt-mismatch", detail: "stale draft" };
    },
  }, "expected prompt");
  assert.deepEqual(result, { status: "prompt-mismatch", detail: "stale draft" });
  assert.equal(evaluateCalls, 1);
});

test("Gemini publishes done only after browser and busy-marker cleanup", async () => {
  const source = await readFile(new URL("../src/providers/gemini.ts", import.meta.url), "utf8");
  const runBody = source.split("export async function runGeminiTask", 2)[1]!
    .split("function readRunConfig", 1)[0]!;
  assert.ok(runBody.indexOf('resources.busyMarker = startBusyMarker("gemini")') >= 0);
  const replyIndex = runBody.indexOf("await writeReply");
  const cleanupIndex = runBody.indexOf("await closeResources", replyIndex);
  const doneIndex = runBody.indexOf('await writeStatus(outDir, "done"', cleanupIndex);
  assert.ok(replyIndex >= 0);
  assert.ok(cleanupIndex > replyIndex);
  assert.ok(doneIndex > cleanupIndex);
  const cleanupBody = source.split("async function closeResources", 2)[1]!
    .split("function matchesRegionBlock", 1)[0]!;
  assert.ok(cleanupBody.indexOf("resources.busyMarker?.stop()") >= 0);
  assert.ok(cleanupBody.indexOf("resources.cleanupComplete = true") > cleanupBody.indexOf("resources.busyMarker?.stop()"));
});
