import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { evaluateResilient, isAuthLikeUrl } from "../src/providers/chatgpt.ts";
import { RunnerError } from "../src/types.ts";

test("isAuthLikeUrl detects auth, login, and challenge URLs", () => {
  assert.equal(isAuthLikeUrl("https://chatgpt.com/auth/login"), true);
  assert.equal(isAuthLikeUrl("https://chatgpt.com/login"), true);
  assert.equal(isAuthLikeUrl("https://chatgpt.com/challenge?x=1"), true);
  assert.equal(isAuthLikeUrl("HTTPS://CHATGPT.COM/Challenge?x=1"), true);

  assert.equal(isAuthLikeUrl("https://chatgpt.com/?temporary-chat=true#ckpt=x"), false);
  assert.equal(isAuthLikeUrl("https://chatgpt.com/c/abc-123"), false);
  assert.equal(isAuthLikeUrl(""), false);
});

test("evaluateResilient retries a transient navigation failure and returns success", async () => {
  let calls = 0;
  const page = {
    evaluate: async () => {
      calls += 1;
      if (calls === 1) throw new Error("page.evaluate: Execution context was destroyed, most likely because of a navigation");
      return "ok";
    },
  };

  const result = await evaluateResilient(page, () => "unused", {
    fallback: "fallback",
    timeoutMs: 100,
    retries: 2,
    retryDelayMs: 1,
    phase: "test-evaluate",
  });

  assert.equal(result, "ok");
  assert.equal(calls, 2);
});

test("evaluateResilient stops retrying when transient failure navigated to auth URL", async () => {
  let calls = 0;
  const page = {
    evaluate: async () => {
      calls += 1;
      throw new Error("page.evaluate: Execution context was destroyed, most likely because of a navigation");
    },
    url: () => "https://chatgpt.com/auth/login",
  };

  await assert.rejects(
    () => evaluateResilient(page, () => "unused", {
      fallback: "fallback",
      timeoutMs: 100,
      retries: 2,
      retryDelayMs: 1,
      phase: "test-evaluate",
    }),
    (err: unknown) => {
      assert.ok(err instanceof RunnerError);
      assert.equal(err.kind, "auth-required");
      assert.equal(
        err.message,
        "page navigated to an auth/login/challenge URL during evaluate (https://chatgpt.com/auth/login); not retrying",
      );
      return true;
    },
  );
  assert.equal(calls, 1);
});

test("evaluateResilient retries transient failure when URL is normal session URL", async () => {
  let calls = 0;
  const page = {
    evaluate: async () => {
      calls += 1;
      if (calls === 1) throw new Error("page.evaluate: Execution context was destroyed, most likely because of a navigation");
      return "ok";
    },
    url: () => "https://chatgpt.com/?temporary-chat=true#ckpt=test",
  };

  const result = await evaluateResilient(page, () => "unused", {
    fallback: "fallback",
    timeoutMs: 100,
    retries: 2,
    retryDelayMs: 1,
    phase: "test-evaluate",
  });

  assert.equal(result, "ok");
  assert.equal(calls, 2);
});

test("evaluateResilient stops immediately when the owned tab was closed", async () => {
  let calls = 0;
  const page = {
    evaluate: async () => {
      calls += 1;
      throw new Error("page.evaluate: Target page, context or browser has been closed");
    },
    url: () => "",
  };

  await assert.rejects(
    () => evaluateResilient(page, () => "unused", {
      fallback: "fallback",
      timeoutMs: 100,
      retries: 2,
      retryDelayMs: 1,
      phase: "test-evaluate",
    }),
    (err: unknown) => {
      assert.ok(err instanceof RunnerError);
      assert.equal(err.kind, "tab-closed");
      assert.match(err.message, /stopping without opening another attempt/);
      return true;
    },
  );
  assert.equal(calls, 1);
});

test("evaluateResilient returns fallback and writes diagnostics after transient retries are exhausted", async () => {
  let calls = 0;
  const outDir = mkdtempSync(join(tmpdir(), "evaluate-resilient-"));
  const page = {
    evaluate: async () => {
      calls += 1;
      throw new Error("frame was detached during navigation");
    },
    url: () => "https://chatgpt.com/?temporary-chat=true#ckpt=test",
  };

  try {
    const result = await evaluateResilient(page, () => "unused", {
      fallback: "fallback",
      timeoutMs: 100,
      retries: 1,
      retryDelayMs: 1,
      outDir,
      cdpPort: 9,
      phase: "test-evaluate",
    });

    assert.equal(result, "fallback");
    assert.equal(calls, 2);
    const dump = JSON.parse(readFileSync(join(outDir, "evaluate-failure.json"), { encoding: "utf8" }));
    assert.equal(dump.phase, "test-evaluate");
    assert.equal(dump.page_url, "https://chatgpt.com/?temporary-chat=true#ckpt=test");
    assert.deepEqual(dump.cdp_tabs, []);
  } finally {
    rmSync(outDir, { recursive: true, force: true });
  }
});
