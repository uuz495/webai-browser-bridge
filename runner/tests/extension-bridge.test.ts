import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdtemp, mkdir, readFile, rename, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import {
  canonicalChatGptProjectUrl,
  captureExtensionSubmissionRecovery,
  defaultExtensionClaimTimeoutSeconds,
  defaultExtensionSubmissionTimeoutSeconds,
  extensionBridgeErrorKind,
  extensionAllowsSecretLikeUpload,
  extensionRequiresConversationProgress,
  hasControlledExtraHighFallbackEvidence,
  hasVerifiedDirectExtraHighEvidence,
  hasStrictProActivityEvidence,
  hasTaskBoundConversationRecoveryEvidence,
  hasTrustedExtraHighFallbackEvidence,
  isExactProModelText,
  requiredWorkerContract,
  runChatGptExtensionTask,
  requiredInvestigateReportName,
  submissionPromptMatches,
  submissionSnapshotPromptMatches,
  validateExtensionTaskAttachments,
  validatedAppBinding,
  verifiedExtensionTaskProgress,
  workerProjectRoute,
} from "../src/extension-bridge.ts";
import { RunnerError, type ChatGptTask } from "../src/types.ts";

const TEST_WORKER_ID = "worker-profile-test";
const TEST_PROFILE_DIRECTORY = "Profile Test";

test("a rejected rate-limited send is retryable only before a user turn exists", () => {
  const rejected = new RunnerError(
    "account-rate-limited",
    "Too many requests",
    "error",
    { phase: "composer", submitted: false },
  );
  assert.equal(rejected.retryContract(123).submitted, false);
  assert.equal(rejected.retryContract(123).retryable, true);

  const hydrated = new RunnerError(
    "account-rate-limited",
    "Too many requests",
    "error",
    { phase: "answer-wait", submitted: true },
  );
  assert.equal(hydrated.retryContract(123).submitted, true);
  assert.equal(hydrated.retryContract(123).retryable, false);
});


test("typed Example App App binding is normalized only for the exact assistant turn", () => {
  const task: ChatGptTask = {
    provider: "chatgpt",
    intent: "ask",
    prompt: "@Example App\nInspect the fixture.",
    model: "chatgpt-thinking-max",
    required_app: "Example App",
    attachments: [],
  };
  const response = {
    schemaVersion: 1,
    taskId: "task-test-app",
    nonce: "nonce-test-app",
    ok: true,
    submitted: true,
    assistantTurnId: "assistant-turn-1",
    appBinding: {
      schemaVersion: 1,
      requiredApp: "Example App",
      requestedApps: ["Example App"],
      selectedApps: ["Example App"],
      selectionVerified: true,
      selectionEvidenceSha256: "a".repeat(64),
      assistantTurnId: "assistant-turn-1",
    },
  };
  assert.deepEqual(validatedAppBinding(task, response), {
    schema_version: 1,
    required_app: "Example App",
    requested_apps: ["Example App"],
    selected_apps: ["Example App"],
    selection_verified: true,
    selection_evidence_sha256: "a".repeat(64),
    assistant_turn_id: "assistant-turn-1",
  });
  assert.throws(
    () => validatedAppBinding(task, { ...response, appBinding: undefined }),
    (error: unknown) => error instanceof RunnerError && error.kind === "required-app-binding-reject",
  );
  assert.throws(
    () => validatedAppBinding(task, {
      ...response,
      appBinding: { ...response.appBinding, assistantTurnId: "assistant-turn-2" },
    }),
    /assistant-turn-bound App selection record/,
  );
  assert.throws(
    () => validatedAppBinding(task, {
      ...response,
      appBinding: { ...response.appBinding, selectionEvidenceSha256: "A".repeat(64) },
    }),
    /assistant-turn-bound App selection record/,
  );
});

test("a pre-submit MV3 command detach is normalized for typed daemon retry", () => {
  assert.equal(extensionBridgeErrorKind({
    submitted: false,
    errorKind: "extension-task-failed",
    error: "Detached while handling command",
  }), "extension-detached");
  assert.equal(extensionBridgeErrorKind({
    submitted: true,
    errorKind: "extension-task-failed",
    error: "Detached while handling command",
  }), "extension-task-failed");
});

test("post-submit tool continuation stalls remain typed and non-retryable", () => {
  assert.equal(extensionBridgeErrorKind({
    submitted: true,
    errorKind: "tool-continuation-stalled",
    error: "tool calls completed without a final assistant answer",
  }), "tool-continuation-stalled");
  const error = new RunnerError(
    "tool-continuation-stalled",
    "tool calls completed without a final assistant answer",
    "error",
    { phase: "answer-wait", submitted: true },
  );
  const retry = error.retryContract(123);
  assert.equal(retry.phase, "answer-wait");
  assert.equal(retry.submitted, true);
  assert.equal(retry.retryable, false);
});

test("a pre-submit chrome debugger collision is normalized for typed daemon retry", () => {
  assert.equal(extensionBridgeErrorKind({
    submitted: false,
    errorKind: "extension-task-failed",
    error: "Another debugger is already attached to the tab with id: 551044636.",
  }), "browser-busy");
  assert.equal(extensionBridgeErrorKind({
    submitted: true,
    errorKind: "extension-task-failed",
    error: "Another debugger is already attached to the tab with id: 551044636.",
  }), "extension-task-failed");
});

test("runner exposes prompt_sent then conversation_created before terminal completion", async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-extension-conversation-gate-"));
  const bridge = join(root, "bridge");
  const outDir = join(root, "task-conversation-gate");
  const previous = process.env.WEBAI_EXTENSION_BRIDGE_DIR;
  process.env.WEBAI_EXTENSION_BRIDGE_DIR = bridge;
  try {
    await enrollTestWorker(bridge);
    const task: ChatGptTask = {
      provider: "chatgpt",
      intent: "ask",
      prompt: "Verify the real-time conversation creation gate.",
      model: "chatgpt-thinking-max",
      attachments: [],
      timeout_minutes: 1,
    };
    const running = runChatGptExtensionTask(task, outDir);
    const pending = join(bridge, "pending", "task-conversation-gate.json");
    let request: Record<string, unknown> | undefined;
    // The full runner/browser suite executes many filesystem-heavy tests in parallel. Give the
    // synthetic runner enough wall-clock slack to publish its pending request before asserting;
    // this remains far below the runner's real claim timeout and does not change production logic.
    for (let attempt = 0; attempt < 300; attempt += 1) {
      try { request = JSON.parse(await readFile(pending, { encoding: "utf8" })) as Record<string, unknown>; break; }
      catch { await delay(20); }
    }
    assert.ok(request);
    await mkdir(join(bridge, "claimed"), { recursive: true });
    await rename(pending, join(bridge, "claimed", "task-conversation-gate.json"));
    await mkdir(join(bridge, "claims"), { recursive: true });
    await writeFile(join(bridge, "claims", "task-conversation-gate.json"), JSON.stringify({
      schemaVersion: 1, taskId: request.taskId, nonce: request.nonce, workerId: TEST_WORKER_ID,
      profileDirectory: TEST_PROFILE_DIRECTORY, extensionVersion: "0.11.0", claimedAt: "2026-07-15T00:00:01Z",
    }));
    await mkdir(join(bridge, "diagnostics"), { recursive: true });
    await writeFile(join(bridge, "diagnostics", "task-conversation-gate-post-submit-test.json"), JSON.stringify({
      schemaVersion: 1, taskId: request.taskId, nonce: request.nonce, phase: "post-submit",
      capturedAt: "2026-07-15T00:00:02Z", pageUrl: "https://chatgpt.com/g/g-p-project/project",
      pageTitle: "Submitted", pageState: { userCount: 1, userAnswer: request.prompt, generating: true },
    }));
    await writeTestConversationProgress(bridge, "task-conversation-gate", request, "submitted");

    let submittedEventObserved = false;
    for (let attempt = 0; attempt < 100; attempt += 1) {
      try {
        const events = await readFile(join(outDir, "workflow-events.jsonl"), { encoding: "utf8" });
        if (events.includes('"phase":"Submitted"')) { submittedEventObserved = true; break; }
      } catch {}
      await delay(20);
    }
    assert.equal(submittedEventObserved, true);
    await delay(100);
    const submittedStatus = JSON.parse(await readFile(join(outDir, "status.json"), { encoding: "utf8" })) as Record<string, unknown>;
    assert.equal(submittedStatus.prompt_sent, true);
    assert.equal(submittedStatus.conversation_created, false);
    assert.equal(submittedStatus.conversation_gate, "prompt_sent");
    assert.equal(submittedStatus.submitted_user_turn_id, "conversation-turn-1");
    assert.equal(existsSync(join(bridge, "completed", "task-conversation-gate.json")), false);

    await writeTestConversationProgress(bridge, "task-conversation-gate", request, "conversation_bound");
    let boundEventObserved = false;
    for (let attempt = 0; attempt < 100; attempt += 1) {
      const events = await readFile(join(outDir, "workflow-events.jsonl"), { encoding: "utf8" });
      if (events.includes('"phase":"ConversationBound"')) { boundEventObserved = true; break; }
      await delay(20);
    }
    assert.equal(boundEventObserved, true);
    await delay(100);
    const boundStatus = JSON.parse(await readFile(join(outDir, "status.json"), { encoding: "utf8" })) as Record<string, unknown>;
    assert.equal(boundStatus.conversation_gate, "conversation_bound");
    assert.equal(boundStatus.conversation_url, "https://chatgpt.com/c/task-conversation-gate");
    assert.equal(existsSync(join(bridge, "completed", "task-conversation-gate.json")), false);

    await mkdir(join(bridge, "completed"), { recursive: true });
    await writeFile(join(bridge, "completed", "task-conversation-gate.json"), JSON.stringify({
      schemaVersion: 1, taskId: request.taskId, nonce: request.nonce, ok: true, submitted: true,
      answer: "Gate passed.", modelText: "Extra High", conversationUrl: "https://chatgpt.com/c/task-conversation-gate",
      conversationTitle: "Gate", tabId: 42, tabNonce: request.tabNonce, activityVerified: true,
      activityLabel: "Thinking evidence; Worked for 11s", activityDurationSeconds: 11, conversationVerified: true,
      conversationVerificationLabel: "conversation-reloaded-with-matching-user-and-assistant-turns",
      requestedModelProfile: "chatgpt-thinking-max", effectiveModelProfile: "chatgpt-thinking-max", modelFallback: false,
      workerId: TEST_WORKER_ID, profileDirectory: TEST_PROFILE_DIRECTORY, extensionVersion: "0.11.0",
    }));
    await running;
    const terminal = JSON.parse(await readFile(join(outDir, "status.json"), { encoding: "utf8" })) as Record<string, unknown>;
    assert.equal(terminal.conversation_gate, "terminal_verified");
    assert.equal(terminal.conversation_created, true);
    assert.equal(terminal.conversation_verified, true);
  } finally {
    if (previous === undefined) delete process.env.WEBAI_EXTENSION_BRIDGE_DIR;
    else process.env.WEBAI_EXTENSION_BRIDGE_DIR = previous;
    await rm(root, { recursive: true, force: true });
  }
});

test("extension bridge honors the global secret-detection switch for uploads", () => {
  assert.equal(extensionAllowsSecretLikeUpload({}), false);
  assert.equal(extensionAllowsSecretLikeUpload({ allow_secret_like_upload: true }), true);
  assert.equal(extensionAllowsSecretLikeUpload({ secret_detection_enabled: false }), true);
  assert.equal(
    extensionAllowsSecretLikeUpload({
      allow_secret_like_upload: false,
      secret_detection_enabled: false,
    }),
    true,
  );
});

test("extension claim timeout survives concurrent admission and waits through an existing worker queue", () => {
  assert.equal(defaultExtensionClaimTimeoutSeconds(160, 0), 300);
  assert.equal(defaultExtensionClaimTimeoutSeconds(160, 1), 160 * 60);
  assert.equal(defaultExtensionClaimTimeoutSeconds(160, 4), 160 * 60);
  assert.equal(defaultExtensionClaimTimeoutSeconds(160, 1, 15), 15);
  assert.equal(defaultExtensionClaimTimeoutSeconds(1, 1, 120), 60);
  assert.equal(defaultExtensionClaimTimeoutSeconds(2, 1, "invalid"), 120);
});

test("extension submission timeout bounds a stalled pre-submit bridge regardless of attachment bytes", () => {
  assert.equal(defaultExtensionSubmissionTimeoutSeconds(0, 0), 180);
  assert.equal(defaultExtensionSubmissionTimeoutSeconds(0, 1), 300);
  assert.equal(defaultExtensionSubmissionTimeoutSeconds(1, 1), 300);
  assert.equal(defaultExtensionSubmissionTimeoutSeconds(10 * 1024 * 1024, 1), 300);
  assert.equal(defaultExtensionSubmissionTimeoutSeconds(98 * 1024 * 1024, 1), 300);
  assert.equal(defaultExtensionSubmissionTimeoutSeconds(500 * 1024 * 1024, 1), 300);
});

test("strict Pro evidence rejects transient or sub-10-second activity", () => {
  assert.equal(hasStrictProActivityEvidence(true, 10), true);
  assert.equal(hasStrictProActivityEvidence(true, 11), true);
  assert.equal(hasStrictProActivityEvidence(true, 9), false);
  assert.equal(hasStrictProActivityEvidence(true, undefined), false);
  assert.equal(hasStrictProActivityEvidence(false, 600), false);
});

test("strict Pro model recognition accepts legacy and versioned labels", () => {
  assert.equal(isExactProModelText("Pro"), true);
  assert.equal(isExactProModelText("Pro Extended"), true);
  assert.equal(isExactProModelText("GPT-5.6 Pro"), true);
  assert.equal(isExactProModelText("GPT-5.6 Sol"), false);
  assert.equal(isExactProModelText("Extra High"), false);
});

test("Extra High fallback evidence rejects a picker-only silent route", () => {
  const response = {
    modelFallback: true,
    requestedModelProfile: "chatgpt-pro",
    effectiveModelProfile: "chatgpt-thinking-max",
    modelText: "Extra High",
    activityVerified: false,
    activityDurationSeconds: 61,
  };
  assert.equal(hasTrustedExtraHighFallbackEvidence(response), false);
  assert.equal(hasControlledExtraHighFallbackEvidence(response), true);
  assert.equal(
    hasControlledExtraHighFallbackEvidence({ ...response, modelText: "5.6 SolExtra High Power 4/4" }),
    true,
  );
  assert.equal(hasTrustedExtraHighFallbackEvidence({ ...response, activityVerified: true }), true);
  assert.equal(hasTrustedExtraHighFallbackEvidence({ ...response, activityVerified: true, activityDurationSeconds: 9 }), false);
});

test("direct Extra High evidence requires the bound picker and thinking duration", () => {
  const response = {
    modelFallback: false,
    requestedModelProfile: "chatgpt-thinking-max",
    effectiveModelProfile: "chatgpt-thinking-max",
    modelText: "Extra High",
    activityVerified: true,
    activityDurationSeconds: 61,
  };
  assert.equal(hasVerifiedDirectExtraHighEvidence(response), true);
  assert.equal(hasVerifiedDirectExtraHighEvidence({ ...response, activityVerified: false }), false);
  assert.equal(hasVerifiedDirectExtraHighEvidence({ ...response, activityDurationSeconds: 9 }), false);
  assert.equal(hasVerifiedDirectExtraHighEvidence({ ...response, modelText: "Pro" }), false);
  assert.equal(hasVerifiedDirectExtraHighEvidence({ ...response, requestedModelProfile: "chatgpt-pro" }), false);
});

test("project routing accepts only canonical ChatGPT project roots", () => {
  assert.equal(
    canonicalChatGptProjectUrl("https://chatgpt.com/g/g-p-6a61a6e1006081918ed8a828f7691564/project"),
    "https://chatgpt.com/g/g-p-6a61a6e1006081918ed8a828f7691564/project",
  );
  assert.equal(
    canonicalChatGptProjectUrl("https://chatgpt.com/g/g-p-6a61a6e1006081918ed8a828f7691564/project/"),
    "https://chatgpt.com/g/g-p-6a61a6e1006081918ed8a828f7691564/project",
  );
  assert.equal(canonicalChatGptProjectUrl("https://chatgpt.com/c/not-a-project"), undefined);
  assert.equal(canonicalChatGptProjectUrl("https://example.com/g/g-p-project/project"), undefined);
});

test("worker project routing binds Profile 17 and leaves Profile Test unbound", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-project-routing-"));
  try {
    await writeFile(join(bridge, "project-routing.json"), JSON.stringify({
      schemaVersion: 1,
      profiles: {
        "Profile 17": {
          projectName: "Research",
          projectUrl: "https://chatgpt.com/g/g-p-6a61a6e1006081918ed8a828f7691564/project",
        },
        "Profile Test": {
          projectName: null,
          projectUrl: null,
        },
      },
    }));
    assert.deepEqual(await workerProjectRoute(bridge, { profileDirectory: "Profile 17" }), {
      projectName: "Research",
      projectUrl: "https://chatgpt.com/g/g-p-6a61a6e1006081918ed8a828f7691564/project",
    });
    assert.equal(await workerProjectRoute(bridge, { profileDirectory: "Profile Test" }), undefined);
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

async function enrollTestWorker(bridge: string): Promise<void> {
  await mkdir(bridge, { recursive: true });
  await writeFile(join(bridge, "worker-contract.json"), JSON.stringify({
    schemaVersion: 1,
    workerId: TEST_WORKER_ID,
    profileDirectory: TEST_PROFILE_DIRECTORY,
    enrolledAt: "2026-07-15T00:00:00Z",
  }));
  await allowTestWorkers(bridge, TEST_WORKER_ID);
}

async function allowTestWorkers(bridge: string, ...workerIds: string[]): Promise<void> {
  const policyPath = join(bridge, "worker-routing-policy.json");
  let existingPolicy: Record<string, unknown> = {};
  let existing: string[] = [];
  try {
    const policy = JSON.parse(await readFile(policyPath, { encoding: "utf8" })) as {
      allowedWorkerIds?: unknown;
    };
    existingPolicy = policy;
    if (Array.isArray(policy.allowedWorkerIds)) {
      existing = policy.allowedWorkerIds.filter((value): value is string => typeof value === "string");
    }
  } catch {
    // A fresh test bridge has no routing policy yet.
  }
  await writeFile(policyPath, JSON.stringify({
    ...existingPolicy,
    schemaVersion: 1,
    allowedWorkerIds: Array.from(new Set([...existing, ...workerIds])),
  }));
}

async function registerPoolWorker(
  bridge: string,
  workerId: string,
  profileDirectory: string,
): Promise<void> {
  const directory = join(bridge, "workers", workerId);
  await mkdir(directory, { recursive: true });
  await writeFile(join(directory, "contract.json"), JSON.stringify({
    schemaVersion: 1,
    workerId,
    profileDirectory,
    enrolledAt: String(Date.now()),
  }));
  await writeFile(join(directory, "heartbeat.json"), JSON.stringify({
    schemaVersion: 1,
    workerId,
    profileDirectory,
    extensionVersion: "0.11.77",
    observedAt: String(Date.now()),
  }));
  await allowTestWorkers(bridge, workerId);
}

test("worker routing rejects Default even when its worker id is explicitly allowlisted", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-default-worker-denied-"));
  try {
    await registerPoolWorker(bridge, "worker-default-denied", "Default");
    await assert.rejects(
      requiredWorkerContract(bridge, {}),
      (error: unknown) => error instanceof RunnerError && error.kind === "extension-worker-not-enrolled",
    );
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("root tasks rotate across fresh account workers and skip a cooling account", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-pool-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await registerPoolWorker(bridge, "worker-profile-test", "Profile Test");
    const first = await requiredWorkerContract(bridge, {});
    const second = await requiredWorkerContract(bridge, {});
    assert.deepEqual(new Set([first.workerId, second.workerId]), new Set(["worker-profile-17", "worker-profile-test"]));

    const cooling = join(bridge, "workers", first.workerId, "cooldown.json");
    await writeFile(cooling, JSON.stringify({ avoidUntilMs: Date.now() + 60_000 }));
    const selected = await requiredWorkerContract(bridge, {});
    assert.equal(selected.workerId, second.workerId);
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("account rate-limit bridge evidence quarantines an expired native cooldown", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-account-rate-limit-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await registerPoolWorker(bridge, "worker-profile-test", "Profile Test");
    await writeFile(join(bridge, "workers", "worker-profile-test", "cooldown.json"), JSON.stringify({
      avoidUntilMs: Date.now() - 1,
    }));
    await writeFile(join(bridge, "workers", "worker-profile-test", "bridge-status.json"), JSON.stringify({
      state: {
        miniRouteCircuit: {
          streak: 1,
          lastMiniAtMs: Date.now() - 60 * 60_000,
          lastMiniEvidence: "account-rate-limited | Too many requests",
        },
      },
    }));
    const selected = await requiredWorkerContract(bridge, { model_profile: "chatgpt-thinking-max" });
    assert.equal(selected.workerId, "worker-profile-17");
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("legacy dismissible Too many requests evidence does not quarantine the worker", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-dismissible-rate-limit-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await registerPoolWorker(bridge, "worker-profile-test", "Profile Test");
    const incidentAt = Date.now() - 1_000;
    await writeFile(join(bridge, "workers", "worker-profile-17", "cooldown.json"), JSON.stringify({
      avoidUntilMs: Date.now() + 120_000,
      lastRateLimitAtMs: incidentAt - 10_000,
      reason: "account-rate-limited",
    }));
    await writeFile(join(bridge, "workers", "worker-profile-test", "cooldown.json"), JSON.stringify({
      avoidUntilMs: Date.now() + 60_000,
      lastRateLimitAtMs: incidentAt + 2,
      reason: "account-rate-limited",
    }));
    await writeFile(join(bridge, "workers", "worker-profile-test", "bridge-status.json"), JSON.stringify({
      state: {
        miniRouteCircuit: {
          streak: 0,
          lastMiniAtMs: incidentAt,
          lastMiniEvidence: "account-rate-limited | Too many requests\nPlease wait a few minutes before trying again.\nGot it",
        },
      },
    }));
    const selected = await requiredWorkerContract(bridge, { model_profile: "chatgpt-thinking-max" });
    assert.equal(selected.workerId, "worker-profile-test");
    assert.equal(existsSync(join(bridge, "workers", "worker-profile-test", "cooldown.json")), false);
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("worker routing allowlist prevents an enrolled alternate profile from receiving root tasks", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-allowlist-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await registerPoolWorker(bridge, "worker-profile-test", "Profile Test");
    await writeFile(join(bridge, "worker-routing-policy.json"), JSON.stringify({
      schemaVersion: 1,
      allowedWorkerIds: ["worker-profile-17"],
    }));
    const assignments = await Promise.all(
      Array.from({ length: 6 }, () => requiredWorkerContract(bridge, { model_profile: "chatgpt-thinking-max" })),
    );
    assert.deepEqual(new Set(assignments.map((worker) => worker.workerId)), new Set(["worker-profile-17"]));
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("worker routing accepts a UTF-8 BOM policy written by Windows PowerShell", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-policy-bom-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-test", "Profile Test");
    await writeFile(join(bridge, "worker-routing-policy.json"), `\uFEFF${JSON.stringify({
      schemaVersion: 1,
      allowedWorkerIds: ["worker-profile-test"],
    })}`);
    const selected = await requiredWorkerContract(bridge, { model_profile: "chatgpt-thinking-max" });
    assert.equal(selected.workerId, "worker-profile-test");
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("required extension version fails closed until the live worker heartbeat matches", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-version-gate-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await writeFile(join(bridge, "worker-routing-policy.json"), JSON.stringify({
      schemaVersion: 1,
      requiredExtensionVersion: "0.11.108",
      allowedWorkerIds: ["worker-profile-17"],
    }));
    await assert.rejects(
      () => requiredWorkerContract(bridge, { model_profile: "chatgpt-pro" }),
      (error: unknown) => error instanceof RunnerError && error.kind === "extension-worker-pool-unavailable",
    );
    await writeFile(join(bridge, "workers", "worker-profile-17", "heartbeat.json"), JSON.stringify({
      schemaVersion: 1,
      workerId: "worker-profile-17",
      profileDirectory: "Profile 17",
      extensionVersion: "0.11.108",
      observedAt: String(Date.now()),
    }));
    assert.equal((await requiredWorkerContract(bridge, { model_profile: "chatgpt-pro" })).workerId, "worker-profile-17");
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("two equally capable idle account workers receive a five-five root-task split", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-pool-equal-split-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await registerPoolWorker(bridge, "worker-profile-test", "Profile Test");

    const assignments = await Promise.all(
      Array.from({ length: 10 }, () => requiredWorkerContract(bridge, { model_profile: "chatgpt-pro" })),
    );
    const counts = assignments.reduce<Record<string, number>>((result, worker) => {
      result[worker.profileDirectory] = (result[worker.profileDirectory] ?? 0) + 1;
      return result;
    }, {});

    assert.deepEqual(counts, {
      "Profile 17": 5,
      "Profile Test": 5,
    });
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("a stale heartbeat is a selection preference rather than a task-admission gate", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-stale-heartbeat-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    const heartbeatPath = join(bridge, "workers", "worker-profile-17", "heartbeat.json");
    const heartbeat = JSON.parse(await readFile(heartbeatPath, "utf8"));
    heartbeat.observedAt = String(Date.now() - 10 * 60_000);
    await writeFile(heartbeatPath, JSON.stringify(heartbeat));

    const selected = await requiredWorkerContract(bridge, { model_profile: "chatgpt-pro" });
    assert.equal(selected.workerId, "worker-profile-17");
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("a fresh cooling worker beats a stale non-cooling worker so it can route XHigh", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-cooling-live-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await registerPoolWorker(bridge, "worker-profile-test", "Profile Test");
    const stalePath = join(bridge, "workers", "worker-profile-17", "heartbeat.json");
    const stale = JSON.parse(await readFile(stalePath, "utf8"));
    stale.observedAt = String(Date.now() - 10 * 60_000);
    await writeFile(stalePath, JSON.stringify(stale));
    await writeFile(join(bridge, "workers", "worker-profile-test", "cooldown.json"), JSON.stringify({
      avoidUntilMs: Date.now() + 60_000,
    }));
    const selected = await requiredWorkerContract(bridge, { model_profile: "chatgpt-pro" });
    assert.equal(selected.workerId, "worker-profile-test");
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("an XHigh-locked account remains eligible during its account-rate-limit quarantine", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-xhigh-lock-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await writeFile(join(bridge, "workers", "worker-profile-17", "bridge-status.json"), JSON.stringify({
      state: {
        miniRouteCircuit: {
          streak: 1,
          lastMiniAtMs: Date.now(),
          lastMiniEvidence: "account-rate-limited | Too many requests",
        },
      },
    }));
    const selected = await requiredWorkerContract(bridge, { model_profile: "chatgpt-pro" });
    assert.equal(selected.workerId, "worker-profile-17");
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("worker load ignores completed and expired bridge claims", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-pool-live-load-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await registerPoolWorker(bridge, "worker-profile-test", "Profile Test");
    await mkdir(join(bridge, "claimed"), { recursive: true });
    await mkdir(join(bridge, "completed"), { recursive: true });
    await writeFile(join(bridge, "worker-selection.json"), JSON.stringify({
      schemaVersion: 1,
      lastWorkerId: "worker-profile-17",
    }));
    const oldClaim = {
      requiredWorkerId: "worker-profile-test",
      createdAt: new Date(Date.now() - 120_000).toISOString(),
      timeoutSeconds: 60,
    };
    await writeFile(join(bridge, "claimed", "completed.json"), JSON.stringify(oldClaim));
    await writeFile(join(bridge, "completed", "completed.json"), JSON.stringify({ ok: true }));
    await writeFile(join(bridge, "claimed", "expired.json"), JSON.stringify(oldClaim));
    await writeFile(join(bridge, "claimed", "expired-numeric.json"), JSON.stringify({
      ...oldClaim,
      createdAt: String(Date.now() - 120_000),
    }));

    const ignoresHistoricalLoad = await requiredWorkerContract(bridge, { model_profile: "chatgpt-pro" });
    assert.equal(ignoresHistoricalLoad.workerId, "worker-profile-test");

    await writeFile(join(bridge, "claimed", "active.json"), JSON.stringify({
      requiredWorkerId: "worker-profile-test",
      createdAt: new Date().toISOString(),
      timeoutSeconds: 60,
    }));
    const respectsLiveLoad = await requiredWorkerContract(bridge, { model_profile: "chatgpt-pro" });
    assert.equal(respectsLiveLoad.workerId, "worker-profile-17");
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("strict Pro negative capability expires after a bounded quarantine", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-capabilities-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await registerPoolWorker(bridge, "worker-profile-test", "Profile Test");
    await writeFile(join(bridge, "workers", "worker-profile-17", "capabilities.json"), JSON.stringify({
      schemaVersion: 1,
      workerId: "worker-profile-17",
      profileDirectory: "Profile 17",
      strictPro: "unavailable",
      observedAtMs: Date.now(),
      evidence: "Model submenu exposed only GPT-5.6 Sol",
    }));
    const pro = await requiredWorkerContract(bridge, { model_profile: "chatgpt-pro" });
    assert.equal(pro.workerId, "worker-profile-test");
    await writeFile(join(bridge, "workers", "worker-profile-test", "cooldown.json"), JSON.stringify({
      avoidUntilMs: Date.now() + 60_000,
    }));
    const thinking = await requiredWorkerContract(bridge, { model_profile: "chatgpt-thinking-max" });
    assert.equal(thinking.workerId, "worker-profile-17");
    const coolingProFallback = await requiredWorkerContract(bridge, { model_profile: "chatgpt-pro" });
    assert.equal(coolingProFallback.workerId, "worker-profile-test");
    await writeFile(join(bridge, "workers", "worker-profile-17", "capabilities.json"), JSON.stringify({
      schemaVersion: 1,
      workerId: "worker-profile-17",
      profileDirectory: "Profile 17",
      strictPro: "unavailable",
      observedAtMs: Date.now() - 7 * 60 * 60 * 1000,
      evidence: "Expired model-menu evidence",
    }));
    const reprobe = await requiredWorkerContract(bridge, { model_profile: "chatgpt-pro" });
    assert.equal(reprobe.workerId, "worker-profile-17");
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("non-strict root tasks preserve the strict Pro account for Pro work", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-non-pro-preference-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await registerPoolWorker(bridge, "worker-profile-test", "Profile Test");
    await writeFile(join(bridge, "workers", "worker-profile-17", "capabilities.json"), JSON.stringify({
      schemaVersion: 1,
      workerId: "worker-profile-17",
      profileDirectory: "Profile 17",
      strictPro: "unavailable",
      observedAtMs: Date.now(),
      evidence: "Model submenu exposed no Pro option",
    }));
    await writeFile(join(bridge, "worker-selection.json"), JSON.stringify({
      schemaVersion: 1,
      lastWorkerId: "worker-profile-17",
    }));

    const first = await requiredWorkerContract(bridge, { model_profile: "chatgpt-thinking-max" });
    const second = await requiredWorkerContract(bridge, { model_profile: "chatgpt-thinking-max" });
    assert.equal(first.workerId, "worker-profile-17");
    assert.equal(second.workerId, "worker-profile-17");
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("follow-ups inherit the exact parent account even while that account is cooling", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-affinity-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await registerPoolWorker(bridge, "worker-profile-test", "Profile Test");
    await mkdir(join(bridge, "claims"), { recursive: true });
    await writeFile(join(bridge, "claims", "parent-task.json"), JSON.stringify({
      schemaVersion: 1,
      taskId: "parent-task",
      nonce: "parent-nonce",
      workerId: "worker-profile-17",
      profileDirectory: "Profile 17",
      claimedAt: String(Date.now()),
    }));
    await writeFile(join(bridge, "workers", "worker-profile-17", "cooldown.json"), JSON.stringify({
      avoidUntilMs: Date.now() + 60_000,
    }));
    const selected = await requiredWorkerContract(bridge, {
      parent_task_id: "parent-task",
      reuse_tab_nonce: "parent-tab",
    });
    assert.equal(selected.workerId, "worker-profile-17");
    assert.equal(selected.profileDirectory, "Profile 17");
  } finally {
    await rm(bridge, { recursive: true, force: true });
  }
});

test("follow-ups recover account affinity from the parent's durable run receipt", async () => {
  const bridge = await mkdtemp(join(tmpdir(), "webai-worker-durable-affinity-"));
  const runs = await mkdtemp(join(tmpdir(), "webai-worker-durable-runs-"));
  try {
    await registerPoolWorker(bridge, "worker-profile-17", "Profile 17");
    await registerPoolWorker(bridge, "worker-profile-test", "Profile Test");
    await mkdir(join(runs, "parent-task"), { recursive: true });
    await writeFile(join(runs, "parent-task", "extension-claim.json"), JSON.stringify({
      schemaVersion: 1,
      taskId: "parent-task",
      nonce: "parent-nonce",
      workerId: "worker-profile-test",
      profileDirectory: "Profile Test",
      claimedAt: String(Date.now()),
    }));
    const selected = await requiredWorkerContract(bridge, {
      parent_task_id: "parent-task",
      reuse_tab_nonce: "parent-tab",
    }, runs);
    assert.equal(selected.workerId, "worker-profile-test");
    assert.equal(selected.profileDirectory, "Profile Test");
  } finally {
    await rm(bridge, { recursive: true, force: true });
    await rm(runs, { recursive: true, force: true });
  }
});

async function writeTestConversationProgress(
  bridge: string,
  taskId: string,
  request: Record<string, unknown>,
  phase: "submitted" | "conversation_bound" = "conversation_bound",
): Promise<void> {
  const prompt = String(request.prompt ?? "");
  const promptSha256 = createHash("sha256").update(prompt).digest("hex");
  await mkdir(join(bridge, "progress"), { recursive: true });
  await writeFile(join(bridge, "progress", `${taskId}.json`), JSON.stringify({
    schemaVersion: 1,
    taskId: request.taskId,
    nonce: request.nonce,
    phase,
    promptSha256,
    userTurnId: "conversation-turn-1",
    conversationUrl: phase === "conversation_bound" ? `https://chatgpt.com/c/${taskId}` : `https://chatgpt.com/`,
    capturedAt: phase === "conversation_bound" ? "2026-07-15T00:00:03Z" : "2026-07-15T00:00:02Z",
    workerId: TEST_WORKER_ID,
    profileDirectory: TEST_PROFILE_DIRECTORY,
  }));
}

async function claimTestTask(
  bridge: string,
  pending: string,
  taskId: string,
  request: Record<string, unknown>,
  phase = "post-submit",
): Promise<void> {
  await mkdir(join(bridge, "claimed"), { recursive: true });
  await rename(pending, join(bridge, "claimed", `${taskId}.json`));
  await mkdir(join(bridge, "claims"), { recursive: true });
  await writeFile(join(bridge, "claims", `${taskId}.json`), JSON.stringify({
    schemaVersion: 1,
    taskId: request.taskId,
    nonce: request.nonce,
    workerId: TEST_WORKER_ID,
    profileDirectory: TEST_PROFILE_DIRECTORY,
    extensionVersion: "0.11.0",
    claimedAt: "2026-07-15T00:00:01Z",
  }));
  await mkdir(join(bridge, "diagnostics"), { recursive: true });
  await writeFile(join(bridge, "diagnostics", `${taskId}-${phase}-test.json`), JSON.stringify({
    schemaVersion: 1,
    taskId: request.taskId,
    nonce: request.nonce,
    phase,
    capturedAt: "2026-07-15T00:00:02Z",
    pageUrl: `https://chatgpt.com/c/${taskId}`,
    pageTitle: "Submitted test task",
    pageState: {
      userCount: 1,
      userAnswer: request.prompt,
      generating: true,
    },
    imagePath: join(bridge, "diagnostics", `${taskId}-post-submit-test.jpg`),
  }));
  await writeTestConversationProgress(bridge, taskId, request, "submitted");
}

test("conversation creation progress requires exact task identity and a canonical bound URL", () => {
  const expected = {
    taskId: "task-progress",
    nonce: "nonce-progress",
    promptSha256: "a".repeat(64),
    workerId: TEST_WORKER_ID,
    profileDirectory: TEST_PROFILE_DIRECTORY,
  };
  const submitted = verifiedExtensionTaskProgress({
    schemaVersion: 1,
    taskId: expected.taskId,
    nonce: expected.nonce,
    phase: "submitted",
    promptSha256: expected.promptSha256,
    userTurnId: "conversation-turn-1",
    conversationUrl: "https://chatgpt.com/",
    workerId: expected.workerId,
    profileDirectory: expected.profileDirectory,
  }, expected);
  assert.equal(submitted?.phase, "submitted");
  assert.equal(verifiedExtensionTaskProgress({ ...submitted, nonce: "wrong" }, expected), undefined);
  assert.equal(verifiedExtensionTaskProgress({
    ...submitted,
    phase: "conversation_bound",
    conversationUrl: "https://chatgpt.com/g/g-p-project/project",
  }, expected), undefined);
  const bound = verifiedExtensionTaskProgress({
    ...submitted,
    phase: "conversation_bound",
    conversationUrl: "https://chatgpt.com/g/g-p-project/c/abc-123",
  }, expected);
  assert.equal(bound?.phase, "conversation_bound");
  assert.equal(bound?.conversationUrl, "https://chatgpt.com/g/g-p-project/c/abc-123");
});

test("extension 0.11.183 and newer require real-time conversation progress", () => {
  assert.equal(extensionRequiresConversationProgress("0.11.182"), false);
  assert.equal(extensionRequiresConversationProgress("0.11.183"), true);
  assert.equal(extensionRequiresConversationProgress("0.11.999"), true);
  assert.equal(extensionRequiresConversationProgress("0.12.0"), true);
  assert.equal(extensionRequiresConversationProgress("1.0.0"), true);
  assert.equal(extensionRequiresConversationProgress("invalid"), false);
});

test("submission prompt matching rejects unrelated visible turns", () => {
  assert.equal(submissionPromptMatches("Exact task prompt", "Exact task prompt"), true);
  assert.equal(submissionPromptMatches("Unrelated visible message", "Exact task prompt"), false);
});

test("post-submit range evidence binds the tail of prompts beyond the snapshot head", () => {
  const taskId = "task-long-range";
  const nonce = "nonce-long-range";
  const prompt = `# Long follow-up\n${"bounded evidence ".repeat(1_400)}\nReturn the final action bundle.`;
  const rendered = `project.zip Zip Archive ${prompt}\n\n[WebAI transport binding: task=${taskId}; nonce=${nonce}. Do not discuss this marker.]`;
  const pageState = {
    userAnswer: rendered.slice(0, 8_000),
    userAnswerTail: rendered.slice(-8_000),
    userAnswerLength: rendered.length,
  };

  assert.equal(submissionSnapshotPromptMatches(pageState, prompt, taskId, nonce), true);
  assert.equal(submissionSnapshotPromptMatches(pageState, prompt, taskId, "wrong-nonce"), false);
  assert.equal(submissionSnapshotPromptMatches({ ...pageState, userAnswerTail: "unrelated tail" }, prompt, taskId, nonce), false);
});

test("submission binding preserves a literal Example App prefix", () => {
  const taskId = "task-test-app";
  const nonce = "nonce-test-app";
  const body = `Use the local MCP and report the result.\n${"bounded local evidence ".repeat(1_000)}`;
  const prompt = `@Example App\n\n${body}`;
  const rendered = `${prompt}\n\n[WebAI transport binding: task=${taskId}; nonce=${nonce}. Do not discuss this marker.]`;
  assert.equal(submissionSnapshotPromptMatches({
    userAnswer: rendered.slice(0, 8_000),
    userAnswerTail: rendered.slice(-8_000),
    userAnswerLength: rendered.length,
  }, prompt, taskId, nonce), true);
});

test("investigate artifact marker accepts ZIP and legacy Markdown", () => {
  assert.equal(requiredInvestigateReportName({
    intent: "investigate",
    prompt: "# Pro investigate\nWEBAI-REQUIRED-ARTIFACT: reproduction-01.zip\n",
  }), "reproduction-01.zip");
  assert.equal(requiredInvestigateReportName({
    intent: "investigate",
    prompt: "# Legacy investigate\nWEBAI-REQUIRED-REPORT: report-01.md\n",
  }), "report-01.md");
  assert.equal(requiredInvestigateReportName({ intent: "ask", prompt: "plain ask" }), undefined);
  assert.throws(() => requiredInvestigateReportName({
    intent: "investigate",
    prompt: "WEBAI-REQUIRED-REPORT: ../report.md\n",
  }), /safe Markdown or ZIP basename/);
  assert.throws(() => requiredInvestigateReportName({
    intent: "investigate",
    prompt: "WEBAI-REQUIRED-REPORT: one.md\nWEBAI-REQUIRED-REPORT: two.md\n",
  }), /exactly one/);
});

test("bounded conversation reopen recovery requires the exact label and a staged investigate report", () => {
  const task = {
    intent: "investigate",
    prompt: "Investigate.\nWEBAI-REQUIRED-ARTIFACT: REPORT.md\n",
  } as const;
  const response = {
    schemaVersion: 1,
    taskId: "task-reopen-recovery",
    nonce: "nonce",
    ok: true,
    submitted: true,
    answer: "A task-bound completed research answer.",
    conversationUrl: "https://chatgpt.com/c/reopen-recovery",
    conversationTitle: "Recovered research",
    conversationVerified: false,
    conversationVerificationLabel: "conversation-reopen-exhausted-after-task-bound-completion",
    artifactStatus: "downloaded" as const,
    reportName: "REPORT.md",
    reportPath: "D:\\staging\\REPORT.md",
  };
  assert.equal(hasTaskBoundConversationRecoveryEvidence(task, response), true);
  assert.equal(hasTaskBoundConversationRecoveryEvidence(task, {
    ...response,
    conversationVerificationLabel: "arbitrary-unverified-state",
  }), false);
  assert.equal(hasTaskBoundConversationRecoveryEvidence(task, {
    ...response,
    artifactStatus: "unavailable",
    reportPath: undefined,
  }), false);
});

test("submission prompt matching accepts ChatGPT-rendered connector turns", () => {
  const expected = `@GitHub\n\n# Evidence collection round 1\nUse \`webai_tasks\` for bounded evidence.\nPrepare evidence for the next Pro turn.`;
  const rendered = `00-implement.md File MANIFEST.md File attachments-bundle.zip Zip Archive GitHub\n# Evidence collection round 1\nUse webai_tasks for bounded evidence.\nPrepare evidence for the next Pro turn.\nShow more`;
  assert.equal(submissionPromptMatches(rendered, expected), true);
});

test("submission prompt matching accepts an attachment-collapsed Pro investigate turn", () => {
  const expected = "# Pro investigate\n\n## Investigation question\nInspect the complete canonical snapshot.";
  const rendered = "MANIFEST.md File canonical.zip Zip Archive # Pro investigate";
  assert.equal(submissionPromptMatches(rendered, expected), true);
  assert.equal(submissionPromptMatches("Unrelated attachment File # Pro investigate", "# Different task"), false);
});

test("logical evidence can exceed the physical bridge limit before packing", async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-logical-attachments-"));
  try {
    const attachments: string[] = [];
    for (let index = 0; index < 25; index += 1) {
      const path = join(root, `evidence-${index}.md`);
      await writeFile(path, `# Evidence ${index}\n`, { encoding: "utf8" });
      attachments.push(path);
    }
    const validated = await validateExtensionTaskAttachments({
      provider: "chatgpt",
      intent: "investigate",
      prompt: "Synthesize all evidence.",
      attachments,
    });
    assert.equal(validated.length, 25);
    await assert.rejects(
      validateExtensionTaskAttachments({
        provider: "chatgpt",
        intent: "investigate",
        prompt: "Too many logical files.",
        attachments: Array.from({ length: 201 }, () => attachments[0]),
      }),
      /at most 200 logical attachments/,
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("extension bridge round-trips a correlated answer into runner artifacts", async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-extension-runner-"));
  const bridge = join(root, "bridge");
  const outDir = join(root, "task-extension-test");
  const previous = process.env.WEBAI_EXTENSION_BRIDGE_DIR;
  process.env.WEBAI_EXTENSION_BRIDGE_DIR = bridge;
  try {
    await enrollTestWorker(bridge);
    const submitMarker = join(root, "last-chatgpt-submit.json");
    const task: ChatGptTask = {
      provider: "chatgpt",
      intent: "ask",
      prompt: "Solve a bounded test problem.",
      model: "chatgpt-pro",
      attachments: [],
      timeout_minutes: 1,
      global_submit_marker: submitMarker,
    };
    const running = runChatGptExtensionTask(task, outDir);
    const pending = join(bridge, "pending", "task-extension-test.json");
    let request: Record<string, unknown> | undefined;
    for (let attempt = 0; attempt < 50; attempt += 1) {
      try {
        request = JSON.parse(await readFile(pending, { encoding: "utf8" })) as Record<string, unknown>;
        break;
      } catch {
        await delay(20);
      }
    }
    assert.ok(request, "runner should publish a pending bridge request");
    assert.equal(request.modelProfile, "chatgpt-pro");
    assert.equal(request.resultRole, "final");
    assert.equal(request.submissionTimeoutSeconds, 60);
    assert.equal(request.resumeSubmitted, false);
    assert.equal(request.activityRequirement, "pro-thinking");
    assert.equal(typeof request.tabNonce, "string");
    await claimTestTask(bridge, pending, "task-extension-test", request);
    await mkdir(join(bridge, "completed"), { recursive: true });
    await writeFile(
      join(bridge, "completed", "task-extension-test.json"),
      `${JSON.stringify({
        schemaVersion: 1,
        taskId: request.taskId,
        nonce: request.nonce,
        ok: true,
        submitted: true,
        answer: "A rigorous answer.",
        modelText: "Extra High",
        conversationUrl: "https://chatgpt.com/c/test",
        conversationTitle: "Example App",
        tabId: 42,
        tabNonce: request.tabNonce,
        activityVerified: true,
        activityLabel: "Thinking evidence; Worked for 61s",
        activityDurationSeconds: 61,
        conversationVerified: true,
        conversationVerificationLabel: "conversation-reloaded-with-matching-user-and-assistant-turns",
        requestedModelProfile: "chatgpt-pro",
        effectiveModelProfile: "chatgpt-thinking-max",
        modelFallback: true,
        modelFallbackReason: "model-route-mismatch",
        routeRetryCount: 2,
        routeDiagnosticLabel: "attempt-1:self-reported-mini:GPT-5.5-mini",
        workerId: TEST_WORKER_ID,
        profileDirectory: TEST_PROFILE_DIRECTORY,
        extensionVersion: "0.11.0",
      })}\n`,
      { encoding: "utf8" },
    );

    await running;
    assert.equal(await readFile(join(outDir, "reply.md"), { encoding: "utf8" }), "A rigorous answer.\n");
    const status = JSON.parse(await readFile(join(outDir, "status.json"), { encoding: "utf8" })) as Record<string, unknown>;
    assert.equal(status.status, "done");
    assert.equal(status.cleanup_complete, true);
    const marker = JSON.parse(await readFile(submitMarker, { encoding: "utf8" })) as Record<string, unknown>;
    assert.equal(marker.submitted_at, "2026-07-15T00:00:02Z");
    assert.equal(marker.task_id, "task-extension-test");
    assert.equal(marker.phase, "submitted-verified");
    assert.equal(marker.transport, "extension");
    assert.equal(status.model, "Extra High");
    assert.equal(status.requested_model, "chatgpt-pro");
    assert.equal(status.activity_duration_seconds, 61);
    assert.equal(status.activity_verified, true);
    assert.equal(status.conversation_verified, true);
    assert.equal(status.requested_model_profile, "chatgpt-pro");
    assert.equal(status.effective_model_profile, "chatgpt-thinking-max");
    assert.equal(status.model_fallback, true);
    assert.equal(status.model_fallback_reason, "model-route-mismatch");
    assert.equal(status.provenance, "mismatch");
    assert.equal(status.route_retry_count, 2);
    assert.equal(status.route_diagnostic_label, "attempt-1:self-reported-mini:GPT-5.5-mini");
    assert.equal(status.conversation_url, "https://chatgpt.com/c/test");
    const opened = JSON.parse(await readFile(join(outDir, "opened-tab.json"), { encoding: "utf8" })) as Record<string, unknown>;
    assert.equal(opened.transport, "extension");
    assert.equal(opened.chrome_tab_id, 42);
    assert.equal(opened.ckpt_nonce, request.tabNonce);
    const identity = JSON.parse(await readFile(join(outDir, "conversation-session.json"), { encoding: "utf8" })) as Record<string, unknown>;
    assert.equal(identity.url, "https://chatgpt.com/c/test");
    assert.equal(identity.title, "Example App");
    assert.equal(identity.requested_model_profile, "chatgpt-pro");
    assert.equal(identity.effective_model_profile, "chatgpt-thinking-max");
    assert.equal(identity.route_retry_count, 2);
    assert.equal(identity.route_diagnostic_label, "attempt-1:self-reported-mini:GPT-5.5-mini");
    assert.equal(identity.model_fallback, true);
  } finally {
    if (previous === undefined) delete process.env.WEBAI_EXTENSION_BRIDGE_DIR;
    else process.env.WEBAI_EXTENSION_BRIDGE_DIR = previous;
    await rm(root, { recursive: true, force: true });
  }
});

test("extension bridge preserves a task-bound answer after bounded canonical URL reopens are exhausted", async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-extension-reopen-recovery-"));
  const bridge = join(root, "bridge");
  const outDir = join(root, "task-extension-reopen-recovery");
  const previous = process.env.WEBAI_EXTENSION_BRIDGE_DIR;
  process.env.WEBAI_EXTENSION_BRIDGE_DIR = bridge;
  try {
    await enrollTestWorker(bridge);
    const task: ChatGptTask = {
      provider: "chatgpt",
      intent: "ask",
      prompt: "Preserve this already-completed task-bound answer.",
      model: "chatgpt-pro",
      attachments: [],
      timeout_minutes: 1,
    };
    const running = runChatGptExtensionTask(task, outDir);
    const pending = join(bridge, "pending", "task-extension-reopen-recovery.json");
    let request: Record<string, unknown> | undefined;
    // The full browser/runner suite is filesystem-heavy and runs tests concurrently.
    // Match the other synthetic extension admission fixtures: allow up to six seconds
    // for the pending request to become visible without changing production timeouts.
    for (let attempt = 0; attempt < 300; attempt += 1) {
      try {
        request = JSON.parse(await readFile(pending, { encoding: "utf8" })) as Record<string, unknown>;
        break;
      } catch {
        await delay(20);
      }
    }
    assert.ok(request);
    await claimTestTask(bridge, pending, "task-extension-reopen-recovery", request);
    await mkdir(join(bridge, "completed"), { recursive: true });
    await writeFile(
      join(bridge, "completed", "task-extension-reopen-recovery.json"),
      `${JSON.stringify({
        schemaVersion: 1,
        taskId: request.taskId,
        nonce: request.nonce,
        ok: true,
        submitted: true,
        answer: "The answer survived the final navigation failure.",
        modelText: "Pro",
        conversationUrl: "https://chatgpt.com/c/reopen-recovery",
        conversationTitle: "Reopen recovery",
        tabId: 46,
        tabNonce: request.tabNonce,
        activityVerified: true,
        activityLabel: "Pro thinking; Worked for 20s",
        activityDurationSeconds: 20,
        conversationVerified: false,
        conversationVerificationLabel: "conversation-reopen-exhausted-after-task-bound-completion",
        workerId: TEST_WORKER_ID,
        profileDirectory: TEST_PROFILE_DIRECTORY,
        extensionVersion: "0.11.121",
      })}\n`,
      { encoding: "utf8" },
    );

    await running;
    assert.equal(
      await readFile(join(outDir, "reply.md"), { encoding: "utf8" }),
      "The answer survived the final navigation failure.\n",
    );
    const status = JSON.parse(await readFile(join(outDir, "status.json"), { encoding: "utf8" })) as Record<string, unknown>;
    assert.equal(status.status, "done");
    assert.equal(status.research_result, "complete");
    assert.equal(status.conversation_verified, false);
    assert.equal(status.provenance, "unverified");
    const identity = JSON.parse(
      await readFile(join(outDir, "conversation-session.json"), { encoding: "utf8" }),
    ) as Record<string, unknown>;
    assert.equal(identity.identity_binding, "extension-task-bound-unverified-persistence");
    assert.equal(identity.conversation_verified, false);
  } finally {
    if (previous === undefined) delete process.env.WEBAI_EXTENSION_BRIDGE_DIR;
    else process.env.WEBAI_EXTENSION_BRIDGE_DIR = previous;
    await rm(root, { recursive: true, force: true });
  }
});

test("extension submit-timeout recovery reuses the original nonce and resumes read-only", async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-extension-resume-"));
  const bridge = join(root, "bridge");
  const outDir = join(root, "task-extension-resume");
  const previous = process.env.WEBAI_EXTENSION_BRIDGE_DIR;
  process.env.WEBAI_EXTENSION_BRIDGE_DIR = bridge;
  try {
    await enrollTestWorker(bridge);
    await mkdir(outDir, { recursive: true });
    await writeFile(join(outDir, "status.json"), JSON.stringify({
      status: "error",
      error_kind: "extension-submit-timeout",
    }));
    await writeFile(join(outDir, "extension-claim.json"), JSON.stringify({
      schemaVersion: 1,
      taskId: "task-extension-resume",
      nonce: "original-submission-nonce",
      workerId: TEST_WORKER_ID,
      profileDirectory: TEST_PROFILE_DIRECTORY,
      claimedAt: "2026-07-15T00:00:01Z",
    }));
    const recovery = await captureExtensionSubmissionRecovery(outDir);
    await writeFile(join(outDir, "status.json"), JSON.stringify({
      status: "starting",
    }));
    const running = runChatGptExtensionTask({
      provider: "chatgpt",
      intent: "ask",
      prompt: "Resume this exact task without resending it.",
      model: "chatgpt-pro",
      attachments: [],
      recovery_conversation_url: "https://chatgpt.com/c/recovered",
      recovery_user_turn_id: "conversation-turn-1",
      timeout_minutes: 1,
    }, outDir, recovery);
    const pending = join(bridge, "pending", "task-extension-resume.json");
    let request: Record<string, unknown> | undefined;
    for (let attempt = 0; attempt < 50; attempt += 1) {
      try {
        request = JSON.parse(await readFile(pending, { encoding: "utf8" })) as Record<string, unknown>;
        break;
      } catch {
        await delay(20);
      }
    }
    assert.ok(request, "runner should republish the recoverable task");
    assert.equal(request.nonce, "original-submission-nonce");
    assert.equal(request.resumeSubmitted, true);
    assert.equal(request.recoveryConversationUrl, "https://chatgpt.com/c/recovered");
    assert.equal(request.recoveryUserTurnId, "conversation-turn-1");
    assert.equal(request.parentConversationUrl, "https://chatgpt.com/c/recovered");
    await claimTestTask(bridge, pending, "task-extension-resume", request, "recovered-completed");
    await mkdir(join(bridge, "completed"), { recursive: true });
    await writeFile(join(bridge, "completed", "task-extension-resume.json"), JSON.stringify({
      schemaVersion: 1,
      taskId: request.taskId,
      nonce: request.nonce,
      ok: true,
      submitted: true,
      answer: "Recovered without a duplicate prompt.",
      modelText: "Pro",
      conversationUrl: "https://chatgpt.com/c/recovered",
      conversationTitle: "Recovered task",
      tabId: 43,
      tabNonce: request.tabNonce,
      activityVerified: true,
      activityLabel: "Pro thinking; Worked for 61s",
      activityDurationSeconds: 61,
      conversationVerified: true,
      conversationVerificationLabel: "resumed-after-service-worker-suspension",
      workerId: TEST_WORKER_ID,
      profileDirectory: TEST_PROFILE_DIRECTORY,
      extensionVersion: "0.11.0",
    }));
    await running;
    assert.equal(
      await readFile(join(outDir, "reply.md"), { encoding: "utf8" }),
      "Recovered without a duplicate prompt.\n",
    );
  } finally {
    if (previous === undefined) delete process.env.WEBAI_EXTENSION_BRIDGE_DIR;
    else process.env.WEBAI_EXTENSION_BRIDGE_DIR = previous;
    await rm(root, { recursive: true, force: true });
  }
});

test("investigate tasks publish a task-bound report directory but fail closed when its required artifact is absent", async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-extension-report-dir-"));
  const bridge = join(root, "bridge");
  const outDir = join(root, "task-extension-report-dir");
  const previous = process.env.WEBAI_EXTENSION_BRIDGE_DIR;
  process.env.WEBAI_EXTENSION_BRIDGE_DIR = bridge;
  try {
    await enrollTestWorker(bridge);
    const task: ChatGptTask = {
      provider: "chatgpt",
      intent: "investigate",
      prompt: "Investigate the evidence.\nWEBAI-REQUIRED-ARTIFACT: REPORT.md\n",
      model: "chatgpt-pro",
      attachments: [],
      timeout_minutes: 1,
    };
    const running = runChatGptExtensionTask(task, outDir);
    const pending = join(bridge, "pending", "task-extension-report-dir.json");
    let request: Record<string, unknown> | undefined;
    for (let attempt = 0; attempt < 50; attempt += 1) {
      try {
        request = JSON.parse(await readFile(pending, { encoding: "utf8" })) as Record<string, unknown>;
        break;
      } catch {
        await delay(20);
      }
    }
    assert.ok(request);
    const expectedDir = join(bridge, "download-staging", "task-extension-report-dir");
    assert.equal(request.reportDownloadDir, expectedDir);
    assert.equal(existsSync(expectedDir), true);

    await claimTestTask(bridge, pending, "task-extension-report-dir", request);
    await mkdir(join(bridge, "completed"), { recursive: true });
    await writeFile(
      join(bridge, "completed", "task-extension-report-dir.json"),
      `${JSON.stringify({
        schemaVersion: 1,
        taskId: request.taskId,
        nonce: request.nonce,
        ok: true,
        submitted: true,
        answer: "A bounded investigation answer.",
        modelText: "Pro",
        conversationUrl: "https://chatgpt.com/c/report-dir",
        conversationTitle: "Report dir",
        tabId: 43,
        tabNonce: request.tabNonce,
        activityVerified: true,
        activityLabel: "Pro thinking; Worked for 20s",
        activityDurationSeconds: 20,
        conversationVerified: true,
        conversationVerificationLabel: "conversation-reloaded-with-matching-user-and-assistant-turns",
        requestedModelProfile: "chatgpt-pro",
        effectiveModelProfile: "chatgpt-pro",
        modelFallback: false,
        routeRetryCount: 0,
        artifactStatus: "unavailable",
        artifactWarning: "Synthetic test has no artifact.",
        workerId: TEST_WORKER_ID,
        profileDirectory: TEST_PROFILE_DIRECTORY,
        extensionVersion: "0.11.0",
      })}\n`,
      { encoding: "utf8" },
    );
    await assert.rejects(running, (error: unknown) =>
      error instanceof RunnerError && error.kind === "required-artifact-unavailable");
  } finally {
    if (previous === undefined) delete process.env.WEBAI_EXTENSION_BRIDGE_DIR;
    else process.env.WEBAI_EXTENSION_BRIDGE_DIR = previous;
    await rm(root, { recursive: true, force: true });
  }
});

test("extension bridge accepts a Pro answer with visible sub-minute activity", async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-extension-short-pro-"));
  const bridge = join(root, "bridge");
  const outDir = join(root, "task-extension-short-pro");
  const previous = process.env.WEBAI_EXTENSION_BRIDGE_DIR;
  process.env.WEBAI_EXTENSION_BRIDGE_DIR = bridge;
  try {
    await enrollTestWorker(bridge);
    const task: ChatGptTask = {
      provider: "chatgpt",
      intent: "ask",
      prompt: "Perform a strict Pro analysis.",
      model: "chatgpt-pro",
      attachments: [],
      timeout_minutes: 1,
    };
    const running = runChatGptExtensionTask(task, outDir);
    const pending = join(bridge, "pending", "task-extension-short-pro.json");
    let request: Record<string, unknown> | undefined;
    for (let attempt = 0; attempt < 50; attempt += 1) {
      try {
        request = JSON.parse(await readFile(pending, { encoding: "utf8" })) as Record<string, unknown>;
        break;
      } catch {
        await delay(20);
      }
    }
    assert.ok(request);
    await claimTestTask(bridge, pending, "task-extension-short-pro", request);
    await mkdir(join(bridge, "completed"), { recursive: true });
    await writeFile(
      join(bridge, "completed", "task-extension-short-pro.json"),
      JSON.stringify({
        schemaVersion: 1,
        taskId: request.taskId,
        nonce: request.nonce,
        ok: true,
        submitted: true,
        answer: "A short but genuine Pro answer.",
        modelText: "Pro",
        conversationUrl: "https://chatgpt.com/c/short-pro",
        conversationTitle: "Short Pro",
        tabId: 44,
        tabNonce: request.tabNonce,
        activityVerified: true,
        conversationVerified: true,
        activityLabel: "Worked for 11s",
        activityDurationSeconds: 11,
        workerId: TEST_WORKER_ID,
        profileDirectory: TEST_PROFILE_DIRECTORY,
        extensionVersion: "0.11.0",
      }) + "\n",
      { encoding: "utf8" },
    );
    await running;
    assert.equal(
      await readFile(join(outDir, "reply.md"), { encoding: "utf8" }),
      "A short but genuine Pro answer.\n",
    );
    const status = JSON.parse(
      await readFile(join(outDir, "status.json"), { encoding: "utf8" }),
    ) as Record<string, unknown>;
    assert.equal(status.status, "done");
    assert.equal(status.activity_verified, true);
    assert.equal(status.activity_duration_seconds, 11);
  } finally {
    if (previous === undefined) delete process.env.WEBAI_EXTENSION_BRIDGE_DIR;
    else process.env.WEBAI_EXTENSION_BRIDGE_DIR = previous;
    await rm(root, { recursive: true, force: true });
  }
});

test("extension bridge accepts ordinary Chat without Pro Activity provenance", async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-extension-chat-"));
  const bridge = join(root, "bridge");
  const outDir = join(root, "task-extension-chat");
  const previous = process.env.WEBAI_EXTENSION_BRIDGE_DIR;
  process.env.WEBAI_EXTENSION_BRIDGE_DIR = bridge;
  try {
    await enrollTestWorker(bridge);
    const task: ChatGptTask = {
      provider: "chatgpt",
      intent: "ask",
      prompt: "Answer in ordinary Chat.",
      model: "chatgpt-chat",
      model_profile: "chatgpt-chat",
      result_role: "final",
      activity_requirement: "not-required",
      attachments: [],
      timeout_minutes: 1,
    };
    const running = runChatGptExtensionTask(task, outDir);
    const pending = join(bridge, "pending", "task-extension-chat.json");
    let request: Record<string, unknown> | undefined;
    for (let attempt = 0; attempt < 50; attempt += 1) {
      try {
        request = JSON.parse(await readFile(pending, { encoding: "utf8" })) as Record<string, unknown>;
        break;
      } catch {
        await delay(20);
      }
    }
    assert.ok(request);
    assert.equal(request.modelProfile, "chatgpt-chat");
    assert.equal(request.resultRole, "final");
    assert.equal(request.activityRequirement, "not-required");
    await claimTestTask(bridge, pending, "task-extension-chat", request);
    await mkdir(join(bridge, "completed"), { recursive: true });
    await writeFile(
      join(bridge, "completed", "task-extension-chat.json"),
      JSON.stringify({
        schemaVersion: 1,
        taskId: request.taskId,
        nonce: request.nonce,
        ok: true,
        submitted: true,
        answer: "Ordinary Chat answer.",
        modelText: "Chat",
        conversationUrl: "https://chatgpt.com/c/chat-test",
        conversationTitle: "Chat Test",
        tabId: 43,
        tabNonce: request.tabNonce,
        activityVerified: false,
        conversationVerified: true,
        activityLabel: "not-required",
        workerId: TEST_WORKER_ID,
        profileDirectory: TEST_PROFILE_DIRECTORY,
        extensionVersion: "0.11.0",
      }) + "\n",
      { encoding: "utf8" },
    );
    await running;
    assert.equal(await readFile(join(outDir, "reply.md"), { encoding: "utf8" }), "Ordinary Chat answer.\n");
    const status = JSON.parse(await readFile(join(outDir, "status.json"), { encoding: "utf8" })) as Record<string, unknown>;
    assert.equal(status.cleanup_complete, true);
  } finally {
    if (previous === undefined) delete process.env.WEBAI_EXTENSION_BRIDGE_DIR;
    else process.env.WEBAI_EXTENSION_BRIDGE_DIR = previous;
    await rm(root, { recursive: true, force: true });
  }
});

test("extension bridge preserves a verified conversation identity when strict Pro routing fails", async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-extension-route-mismatch-"));
  const bridge = join(root, "bridge");
  const outDir = join(root, "task-extension-route-mismatch");
  const previous = process.env.WEBAI_EXTENSION_BRIDGE_DIR;
  process.env.WEBAI_EXTENSION_BRIDGE_DIR = bridge;
  try {
    await enrollTestWorker(bridge);
    const task: ChatGptTask = {
      provider: "chatgpt",
      intent: "ask",
      prompt: "Create a saved conversation, then reject a non-Pro route.",
      model: "chatgpt-pro",
      model_profile: "chatgpt-pro",
      result_role: "final",
      activity_requirement: "pro-thinking",
      attachments: [],
      timeout_minutes: 1,
    };
    const running = runChatGptExtensionTask(task, outDir);
    const pending = join(bridge, "pending", "task-extension-route-mismatch.json");
    let request: Record<string, unknown> | undefined;
    for (let attempt = 0; attempt < 50; attempt += 1) {
      try {
        request = JSON.parse(await readFile(pending, { encoding: "utf8" })) as Record<string, unknown>;
        break;
      } catch {
        await delay(20);
      }
    }
    assert.ok(request);
    await claimTestTask(bridge, pending, "task-extension-route-mismatch", request);
    await mkdir(join(bridge, "completed"), { recursive: true });
    await writeFile(
      join(bridge, "completed", "task-extension-route-mismatch.json"),
      JSON.stringify({
        schemaVersion: 1,
        taskId: request.taskId,
        nonce: request.nonce,
        ok: false,
        submitted: true,
        errorKind: "model-route-mismatch",
        error: "No trusted Pro Activity UI.",
        conversationUrl: "https://chatgpt.com/c/route-mismatch",
        conversationTitle: "Saved Route Mismatch",
        conversationVerified: true,
        conversationVerificationLabel: "conversation-reloaded-with-matching-user-and-assistant-turns",
        workerId: TEST_WORKER_ID,
        profileDirectory: TEST_PROFILE_DIRECTORY,
        extensionVersion: "0.11.5",
      }) + "\n",
      { encoding: "utf8" },
    );
    await assert.rejects(
      running,
      (error: unknown) => error instanceof Error && "kind" in error && error.kind === "model-route-mismatch",
    );
    assert.equal(
      await readFile(join(outDir, "conversation-url.txt"), { encoding: "utf8" }),
      "https://chatgpt.com/c/route-mismatch\n",
    );
    const identity = JSON.parse(await readFile(join(outDir, "conversation-session.json"), { encoding: "utf8" })) as Record<string, unknown>;
    assert.equal(identity.identity_binding, "extension-failed-verified");
    assert.equal(identity.conversation_verified, true);
  } finally {
    if (previous === undefined) delete process.env.WEBAI_EXTENSION_BRIDGE_DIR;
    else process.env.WEBAI_EXTENSION_BRIDGE_DIR = previous;
    await rm(root, { recursive: true, force: true });
  }
});

test("extension bridge fails within the bounded claim window when the enrolled worker is absent", async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-extension-claim-timeout-"));
  const bridge = join(root, "bridge");
  const outDir = join(root, "task-extension-claim-timeout");
  const previous = process.env.WEBAI_EXTENSION_BRIDGE_DIR;
  process.env.WEBAI_EXTENSION_BRIDGE_DIR = bridge;
  try {
    await enrollTestWorker(bridge);
    const task: ChatGptTask = {
      provider: "chatgpt",
      prompt: "This task must not be claimed.",
      model: "chatgpt-chat",
      activity_requirement: "not-required",
      attachments: [],
      timeout_minutes: 1,
      extension_claim_timeout_seconds: 1,
    };
    await assert.rejects(
      runChatGptExtensionTask(task, outDir),
      (error: unknown) => error instanceof Error && "kind" in error && error.kind === "extension-unavailable",
    );
    const status = JSON.parse(await readFile(join(outDir, "status.json"), { encoding: "utf8" })) as Record<string, unknown>;
    assert.equal(status.status, "waiting_for_extension");
    assert.equal(status.chrome_profile_directory, TEST_PROFILE_DIRECTORY);
    await assert.rejects(readFile(join(bridge, "pending", "task-extension-claim-timeout.json")));
  } finally {
    if (previous === undefined) delete process.env.WEBAI_EXTENSION_BRIDGE_DIR;
    else process.env.WEBAI_EXTENSION_BRIDGE_DIR = previous;
    await rm(root, { recursive: true, force: true });
  }
});
