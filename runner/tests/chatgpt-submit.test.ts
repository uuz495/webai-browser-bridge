import assert from "node:assert/strict";
import { mkdir, mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { performance } from "node:perf_hooks";
import test from "node:test";
import {
  PROMPT_PASTE_TO_SEND_DELAY_MS,
  MAX_INLINE_PROMPT_BYTES,
  activateSavedFileMention,
  activityPanelHasProThinking,
  atlasPageSurfaceFromMetrics,
  browserBundleIdFromProcessCommand,
  browserCommandMatchesSecretExemptProfile,
  clearComposerDraft,
  clickSendIfStillReady,
  composerContainsSavedFileMention,
  composerContainsResidualAt,
  composerEditableTextIsEmpty,
  connectorIntermediateActivity,
  disconnectConnectedBrowser,
  dispatchChatGptSubmitAtomically,
  composerTextRepresentsPrompt,
  freshSessionForCurrentUrl,
  freshRecentSessionMatchesSubmittedTurn,
  knownParentConversationMatchesSubmittedTurn,
  matchComposerAttachmentNames,
  matchExactComposerAttachmentRequirements,
  matchNewlyUploadedComposerAttachments,
  mergeComposerAttachmentRequirements,
  newestSessionNotIn,
  parseHammerspoonPastePreparation,
  parseNativeBrowserSurface,
  planPromptDelivery,
  scaleComposerPointToNativeSurface,
  verifyProActivity,
  waitForSubmitAccepted,
  waitForComposerSendReady,
  classifyComposerWait,
  closeAttemptResources,
  ensureSavedFileSelectionAfterUploads,
  readRunConfig,
  readAttachmentProvenance,
  readSavedFileFallbackAttachment,
  readSavedFileBasename,
  reusedConversationTurnCountsAreExact,
  requestedConnectors,
  resolvePromptDelivery,
  savedFileSelectionIsActive,
  savedFileFallbackMatchesMention,
  selectSecretExemptProfile,
  shouldUseCometFallback,
  shouldUseSavedFileLocalFallback,
  splitSavedRustToolchainMention,
  submittedPromptMatchesUserTurn,
  thoughtActivityButtonTextMatches,
  canonicalConnector,
  shouldCloseOwnedTab,
  submitPrompt,
  SYSTEM_CLIPBOARD_TIMEOUT_MS,
  utf8ClipboardEnvironment,
  visiblePageBeforeNativePaste,
} from "../src/providers/chatgpt.ts";
import { RunnerError } from "../src/types.ts";

test("research connector prefixes route only GitHub and Drive while literal App-like text stays text", () => {
  const prompt = "@GitHub @Google Drive\n\npublish";
  assert.deepEqual(requestedConnectors(prompt, "chatgpt-thinking-max"), ["GitHub", "Google Drive"]);
  assert.deepEqual(requestedConnectors("@GitHub\n\npublish", "chatgpt-thinking-max"), ["GitHub"]);
  assert.deepEqual(requestedConnectors("@Google Drive\n\nprefetch", "chatgpt-thinking-max"), ["Google Drive"]);
  assert.deepEqual(requestedConnectors(prompt, "chatgpt-pro"), []);
  assert.deepEqual(requestedConnectors("@Example App\n\nrun local checks", "chatgpt-pro"), []);
  assert.deepEqual(requestedConnectors("@Example App\n\nrun local checks", "chatgpt-thinking-max"), []);
  assert.equal(canonicalConnector("GitHub"), "github");
  assert.equal(canonicalConnector("Google Drive"), "googledrive");
  assert.equal(canonicalConnector("Example App"), "exampleapp");
});

test("Pro investigate is a distinct read-only research intent with an optional artifact", () => {
  const config = readRunConfig({
    provider: "chatgpt",
    prompt: "# Pro investigate",
    model_profile: "chatgpt-pro",
    intent: "investigate",
  });
  assert.equal(config.intent, "investigate");
});

test("cookie trimming is opt-in and never mutates a browser profile by default", () => {
  const defaults = readRunConfig({ provider: "chatgpt", prompt: "no cookie mutation" });
  const enabled = readRunConfig({
    provider: "chatgpt",
    prompt: "explicit cookie maintenance",
    cookie_trim_enabled: true,
  });
  assert.equal(defaults.cookieTrimEnabled, false);
  assert.equal(enabled.cookieTrimEnabled, true);
});

test("Thinking connector results are intermediate while connector-free XHigh can be a final replacement", () => {
  const activity = connectorIntermediateActivity();
  assert.equal(activity.verified, false);
  assert.equal(activity.label, "connector-intermediate");

  const config = readRunConfig({
    provider: "chatgpt",
    prompt: "@GitHub\n\nprepare",
    model_profile: "chatgpt-thinking-max",
    result_role: "connector-intermediate",
    activity_requirement: "not-required",
  });
  assert.equal(config.resultRole, "connector-intermediate");
  assert.equal(config.activityRequirement, "not-required");
  const xhighFinal = readRunConfig({
    provider: "chatgpt",
    prompt: "prepare",
    model_profile: "chatgpt-thinking-max",
  });
  assert.equal(xhighFinal.resultRole, "final");
  assert.equal(xhighFinal.activityRequirement, "thinking-evidence");
  assert.throws(
    () => readRunConfig({
      provider: "chatgpt",
      prompt: "answer",
      model_profile: "chatgpt-pro",
      result_role: "connector-intermediate",
      activity_requirement: "not-required",
    }),
    /connector-intermediate requires chatgpt-thinking-max/,
  );
  assert.throws(
    () => readRunConfig({
      provider: "chatgpt",
      prompt: "answer",
      model_profile: "chatgpt-pro",
      result_role: "final",
      activity_requirement: "not-required",
    }),
    /result_role=final requires/,
  );
});

test("saved Rust toolchain mention is split from the main prompt and removed from prose", () => {
  const mention = "@rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip";
  const prepared = splitSavedRustToolchainMention(
    `@GitHub @Google Drive ${mention}\n\nUse saved file \`${mention}\`.\nReview the repository.`,
    mention.slice(1),
  );
  assert.equal(prepared.mention, mention);
  assert.equal(prepared.filename, mention.slice(1));
  assert.equal(prepared.prompt.split("\n", 1)[0], "@GitHub @Google Drive");
  assert.equal(prepared.prompt.includes(mention), false);
  assert.equal(prepared.prompt.includes(mention.slice(1)), true);
  assert.deepEqual(splitSavedRustToolchainMention("ordinary prompt", mention.slice(1)), { prompt: "ordinary prompt" });
  assert.deepEqual(
    splitSavedRustToolchainMention(`@${mention.slice(1)}(3)\n\nreview`, mention.slice(1)),
    { prompt: `@${mention.slice(1)}(3)\n\nreview` },
  );
});

test("long prompts are delivered through the authoritative Markdown attachment", () => {
  const short = "Review the repository.";
  assert.deepEqual(planPromptDelivery(short), {
    composerPrompt: short,
    fullPromptBytes: Buffer.byteLength(short, "utf8"),
    mode: "inline",
  });
  assert.equal(planPromptDelivery("x".repeat(MAX_INLINE_PROMPT_BYTES)).mode, "inline");
  assert.equal(planPromptDelivery("x".repeat(MAX_INLINE_PROMPT_BYTES + 1)).mode, "markdown-attachment");

  const long = `@GitHub @Google Drive\n\n${"完整要求".repeat(MAX_INLINE_PROMPT_BYTES)}`;
  const attached = planPromptDelivery(long);
  assert.equal(attached.mode, "markdown-attachment");
  assert.equal(attached.fullPromptBytes, Buffer.byteLength(long, "utf8"));
  assert.equal(attached.composerPrompt.split("\n", 1)[0], "@GitHub @Google Drive");
  assert.match(attached.composerPrompt, /00-implement\.md/);
  assert.equal(attached.composerPrompt.includes("完整要求"), false);

  const menuActivated = planPromptDelivery("Complete the attached request.", long);
  assert.equal(menuActivated.mode, "markdown-attachment");
  assert.equal(menuActivated.composerPrompt.includes("@GitHub"), false);

  const resolved = resolvePromptDelivery(attached, [{
    expectedName: "00-implement.md",
    actualName: "00-implement(26).md",
  }]);
  assert.equal(resolved.authoritativeAttachmentName, "00-implement(26).md");
  assert.match(resolved.composerPrompt, /00-implement\(26\)\.md/);
  assert.equal(resolved.composerPrompt.includes("`00-implement.md`"), false);
  assert.throws(
    () => resolvePromptDelivery(attached, []),
    /was not bound to a committed composer attachment/,
  );
});

test("saved-file local fallback is daemon-shaped and must match the @ mention exactly", () => {
  const filename = "rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip";
  const prompt = `@${filename}\n\nReview the Rust repository.`;
  const fallback = `/opt/webai/${filename}`;
  assert.equal(
    readSavedFileFallbackAttachment({
      provider: "chatgpt",
      prompt,
      saved_file_basename: filename,
      saved_file_fallback_attachment: fallback,
    }),
    fallback,
  );
  assert.equal(readSavedFileBasename({ provider: "chatgpt", prompt, saved_file_basename: filename }), filename);
  assert.equal(savedFileFallbackMatchesMention(prompt, fallback, filename), true);
  assert.equal(savedFileFallbackMatchesMention(prompt, "/opt/webai/other.zip", filename), false);
  assert.equal(savedFileFallbackMatchesMention("ordinary prompt", fallback, filename), false);
  assert.equal(composerContainsSavedFileMention(`cargo vendor "$@"`, `@${filename}`), false);
  assert.equal(
    composerContainsSavedFileMention(`select @${filename} now`, `@${filename}`),
    true,
  );
  assert.equal(composerContainsResidualAt(`@${filename}`), true);
  assert.equal(composerEditableTextIsEmpty("\u200b \n"), true);
  assert.equal(composerEditableTextIsEmpty("leftover"), false);
  assert.equal(
    shouldUseSavedFileLocalFallback(
      new RunnerError("saved-file-activation-failed", "no candidate", "error", {
        phase: "composer",
        submitted: false,
      }),
      fallback,
    ),
    true,
  );
  assert.equal(
    shouldUseSavedFileLocalFallback(
      new RunnerError("saved-file-activation-failed", "late failure", "error", {
        phase: "accept",
        submitted: true,
      }),
      fallback,
    ),
    false,
  );
  assert.equal(shouldUseSavedFileLocalFallback(new Error("wrong kind"), fallback), false);
  assert.equal(
    shouldUseSavedFileLocalFallback(
      new RunnerError("saved-file-activation-failed", "no candidate"),
      undefined,
    ),
    false,
  );
  assert.throws(
    () => readSavedFileFallbackAttachment({
      provider: "chatgpt",
      prompt,
      saved_file_fallback_attachment: [],
    }),
    /must be a non-empty path/,
  );
});

test("saved Rust toolchain activation pastes mention, clicks candidate, and requires no @ text", async () => {
  const mention = "@rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip";
  const filename = mention.slice(1);
  let composerText = "";
  let clipboardText = "previous";
  let candidateClicked = false;
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    click: async () => undefined,
    inputValue: async () => composerText,
    locator: () => ({
      count: async () => candidateClicked ? 1 : 0,
      nth: () => ({
        isVisible: async () => candidateClicked,
        innerText: async () => filename,
        getAttribute: async () => "",
      }),
    }),
  };
  const candidate = {
    isVisible: async () => true,
    innerText: async () => filename,
    evaluate: async () => {
      candidateClicked = true;
      composerText = "";
      return true;
    },
  };
  const page = {
    locator: (selector: string) => {
      if (selector.includes("button,")) {
        return {
          count: async () => 114,
          nth: (index: number) => index === 113
            ? candidate
            : {
                isVisible: async () => false,
                innerText: async () => "",
              },
        };
      }
      return { first: () => composer };
    },
    keyboard: {
      press: async (key: string) => {
        if (key === "ControlOrMeta+V") composerText = clipboardText;
      },
    },
  };

  const outDir = await mkdtemp(join(tmpdir(), "webai-saved-file-test-"));
  try {
    await activateSavedFileMention(page, mention, outDir, {
      readText: () => clipboardText,
      writeText: (value: string) => {
        clipboardText = value;
      },
    });
  } finally {
    await rm(outDir, { recursive: true, force: true });
  }

  assert.equal(candidateClicked, true);
  assert.equal(composerText.includes("@"), false);
});

test("saved Rust toolchain activation accepts an exact inline document-reference pill", async () => {
  const mention = "@rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip";
  const filename = mention.slice(1);
  const wrappedFilename = filename
    .replace("x86_64-linux", "x86_64-\nlinux")
    .replace(".zip", "\n.zip");
  let composerText = "";
  let clipboardText = "";
  let candidateClicked = false;
  const chip = {
    isVisible: async () => candidateClicked,
    innerText: async () => wrappedFilename,
    getAttribute: async (name: string) => name === "data-keyword" ? filename : "",
  };
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    click: async () => undefined,
    inputValue: async () => composerText,
    locator: (selector: string) => selector.includes("data-inline-selection-pill")
      ? {
          count: async () => candidateClicked ? 1 : 0,
          nth: () => chip,
        }
      : {
          count: async () => 0,
          nth: () => chip,
        },
  };
  const candidate = {
    isVisible: async () => true,
    innerText: async () => wrappedFilename,
    evaluate: async () => {
      candidateClicked = true;
      composerText = "\ufeff ";
      return true;
    },
  };
  const page = {
    locator: (selector: string) => {
      if (selector.includes("button,")) {
        return {
          count: async () => 1,
          nth: () => candidate,
        };
      }
      return { first: () => composer };
    },
    keyboard: {
      press: async (key: string) => {
        if (key === "ControlOrMeta+V") composerText = clipboardText;
      },
    },
  };

  const outDir = await mkdtemp(join(tmpdir(), "webai-saved-file-wrapped-test-"));
  try {
    await activateSavedFileMention(page, mention, outDir, {
      readText: () => clipboardText,
      writeText: (value: string) => {
        clipboardText = value;
      },
    });
  } finally {
    await rm(outDir, { recursive: true, force: true });
  }

  assert.equal(candidateClicked, true);
  assert.equal(composerEditableTextIsEmpty(composerText), true);
});

test("saved file candidate and diagnostics obey one absolute wall-clock budget", async () => {
  const mention = "@rust-toolchain.zip";
  let composerText = "";
  let clipboardText = "";
  const slowCandidate = {
    isVisible: () => new Promise<boolean>((resolve) => setTimeout(() => resolve(true), 25)),
    innerText: async () => "not-the-requested-file.zip",
  };
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    click: async () => undefined,
    inputValue: async () => composerText,
    locator: () => ({ count: async () => 0, nth: () => slowCandidate }),
  };
  const page = {
    locator: (selector: string) => selector.includes("button,")
      ? {
          count: async () => 200,
          nth: () => slowCandidate,
        }
      : { first: () => composer },
    keyboard: {
      press: async (key: string) => {
        if (key === "ControlOrMeta+V") composerText = clipboardText;
      },
    },
  };
  const outDir = await mkdtemp(join(tmpdir(), "webai-saved-file-deadline-"));
  const started = performance.now();
  try {
    await assert.rejects(
      activateSavedFileMention(
        page,
        mention,
        outDir,
        {
          readText: () => clipboardText,
          writeText: (value: string) => {
            clipboardText = value;
          },
        },
        undefined,
        {
          candidateTimeoutMs: 40,
          activationTimeoutMs: 40,
          diagnosticTimeoutMs: 40,
        },
      ),
      (error: unknown) => error instanceof RunnerError
        && error.kind === "saved-file-activation-failed"
        && error.submitted === false,
    );
    await new Promise((resolve) => setTimeout(resolve, 100));
    await assert.rejects(
      readFile(join(outDir, "saved-file-candidate-diagnostic.json"), "utf8"),
      (error: unknown) => (error as NodeJS.ErrnoException).code === "ENOENT",
      "no diagnostic write may complete after the deadline-bound function returns",
    );
  } finally {
    await rm(outDir, { recursive: true, force: true });
  }
  assert.ok(performance.now() - started < 1_000, "200 slow nodes must not multiply the deadline");
});

test("saved Rust toolchain is reactivated after local uploads replace its composer chip", async () => {
  const filename = "rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip";
  const mention = `@${filename}`;
  const projectName = "01-git-tracked-project(3).zip";
  let attachmentNames = [projectName];
  let activationCalls = 0;
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    evaluate: async () => ({ kind: "webai-editable-text", value: "" }),
  };
  const scope = {
    count: async () => 1,
    isVisible: async () => true,
    locator: () => ({
      count: async () => attachmentNames.length,
      nth: (index: number) => ({
        isVisible: async () => true,
        innerText: async () => `${attachmentNames[index]}\nRemove file`,
        getAttribute: async () => "",
      }),
    }),
  };
  const page = {
    locator: (selector: string) => ({
      first: () => selector.startsWith("form:") || selector.includes("unified-composer")
        ? scope
        : composer,
    }),
  };
  const outDir = await mkdtemp(join(tmpdir(), "webai-saved-file-post-upload-test-"));
  try {
    const reactivated = await ensureSavedFileSelectionAfterUploads(
      page,
      mention,
      filename,
      outDir,
      [{ name: projectName, minimumCount: 1 }],
      9222,
      async () => {
        activationCalls += 1;
        attachmentNames = [...attachmentNames, filename];
      },
    );

    assert.equal(reactivated, true);
    assert.equal(activationCalls, 1);
    assert.deepEqual(attachmentNames, [projectName, filename]);
    const evidence = JSON.parse(await readFile(join(outDir, "saved-rust-toolchain-file.json"), "utf8"));
    assert.equal(evidence.activation, "chatgpt_files_reactivated_after_local_uploads");
    assert.deepEqual(evidence.uploaded_attachments_preserved, [{ name: projectName, minimumCount: 1 }]);
  } finally {
    await rm(outDir, { recursive: true, force: true });
  }
});

test("saved-file post-upload reactivation fails if it removes a project attachment", async () => {
  const filename = "rust-toolchain.zip";
  const projectName = "project.zip";
  let attachmentNames = [projectName];
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    evaluate: async () => ({ kind: "webai-editable-text", value: "" }),
  };
  const scope = {
    count: async () => 1,
    isVisible: async () => true,
    locator: () => ({
      count: async () => attachmentNames.length,
      nth: (index: number) => ({
        isVisible: async () => true,
        innerText: async () => attachmentNames[index],
        getAttribute: async () => "",
      }),
    }),
  };
  const page = {
    locator: (selector: string) => ({
      first: () => selector.startsWith("form:") || selector.includes("unified-composer")
        ? scope
        : composer,
    }),
  };
  const outDir = await mkdtemp(join(tmpdir(), "webai-saved-file-post-upload-loss-test-"));
  try {
    await assert.rejects(
      ensureSavedFileSelectionAfterUploads(
        page,
        `@${filename}`,
        filename,
        outDir,
        [{ name: projectName, minimumCount: 1 }],
        9222,
        async () => {
          attachmentNames = [filename];
        },
      ),
      (error: unknown) => error instanceof RunnerError
        && error.kind === "composer-attachment-lost"
        && error.submitted === false,
    );
  } finally {
    await rm(outDir, { recursive: true, force: true });
  }
});

test("Activity provenance requires an exact Pro thinking line", () => {
  assert.equal(activityPanelHasProThinking("Activity\n36m 2s\nPro thinking"), true);
  assert.equal(activityPanelHasProThinking("Activity\nThinking"), false);
  assert.equal(activityPanelHasProThinking("Activity\nPro thinking enabled"), false);
  assert.equal(activityPanelHasProThinking(""), false);
});

test("Activity provenance recognizes the current Activity button label", () => {
  assert.equal(thoughtActivityButtonTextMatches("Activity · 49m 8s"), true);
  assert.equal(thoughtActivityButtonTextMatches("Worked for 36m 2s"), true);
  assert.equal(thoughtActivityButtonTextMatches("Thought for 2m"), true);
  assert.equal(thoughtActivityButtonTextMatches("Copy"), false);
  assert.equal(thoughtActivityButtonTextMatches("Project Activity"), false);
});

test("Activity provenance is scoped to the unique new assistant turn", async () => {
  let panelText = "";
  const thoughtCollection = (text: string) => ({
    filter: () => ({
      count: async () => 1,
      nth: () => ({
        isVisible: async () => true,
        click: async () => {
          panelText = text;
        },
      }),
    }),
  });
  const turns = {
    count: async () => 2,
    nth: (index: number) => ({
      locator: (selector: string) => {
        if (selector.startsWith("xpath=ancestor::section")) {
          return {
            count: async () => 1,
            locator: () => thoughtCollection(index === 0 ? "Activity\nPro thinking" : "Activity\nThinking"),
          };
        }
        return thoughtCollection(index === 0 ? "Activity\nPro thinking" : "Activity\nThinking");
      },
    }),
  };
  const flyout = {
    isVisible: async () => true,
    innerText: async () => panelText,
  };
  const page = {
    locator: (selector: string) => {
      if (selector.includes("data-message-author-role")) return turns;
      if (selector.includes("screen-threadFlyOut")) return { first: () => flyout };
      throw new Error(`unexpected selector ${selector}`);
    },
    keyboard: { press: async () => undefined },
  };
  const outDir = await mkdtemp(join(tmpdir(), "webai-activity-turn-test-"));
  try {
    const result = await verifyProActivity(page, outDir, 9222, 1);
    assert.equal(result.verified, false);
    assert.equal(result.label, "Thinking");
    assert.equal(panelText, "Activity\nThinking", "historical Pro turn must not be opened");
  } finally {
    await rm(outDir, { recursive: true, force: true });
  }
});

test("Activity provenance opens the first thought step in the two-stage UI", async () => {
  let summaryOpened = false;
  let panelOpened = false;
  const summary = {
    isVisible: async () => true,
    getAttribute: async () => summaryOpened ? "true" : "false",
    click: async () => {
      summaryOpened = true;
    },
  };
  const step = {
    count: async () => 1,
    isVisible: async () => true,
    click: async () => {
      assert.equal(summaryOpened, true);
      panelOpened = true;
    },
  };
  const turnContainer = {
    count: async () => 1,
    locator: (selector: string) => selector.includes("cot-v5-tool-icon-pile")
      ? { first: () => step }
      : {
          filter: () => ({
            count: async () => 1,
            nth: () => summary,
          }),
        },
  };
  const turns = {
    count: async () => 1,
    nth: () => ({
      locator: (selector: string) => selector.startsWith("xpath=ancestor::section")
        ? turnContainer
        : { filter: () => ({ count: async () => 0 }) },
    }),
  };
  const flyout = {
    isVisible: async () => panelOpened,
    innerText: async () => "Activity\n·\n49m 8s\nPro thinking",
  };
  const page = {
    locator: (selector: string) => selector.includes("data-message-author-role")
      ? turns
      : { first: () => flyout },
    keyboard: { press: async () => undefined },
  };
  const outDir = await mkdtemp(join(tmpdir(), "webai-activity-two-stage-test-"));
  try {
    const result = await verifyProActivity(page, outDir, 9222, 0);
    assert.equal(result.verified, true);
    assert.equal(result.label, "Pro thinking");
    assert.equal(summaryOpened, true);
    assert.equal(panelOpened, true);
  } finally {
    await rm(outDir, { recursive: true, force: true });
  }
});

test("secret-scan exemption binds canonical executable, unique profile, and unique port", async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-profile-match-"));
  const app = join(root, "ChatGPT Atlas.app", "ChatGPT Atlas");
  const userDataDir = join(root, "Application Support", "owner profile");
  await mkdir(join(app, ".."), { recursive: true });
  await mkdir(userDataDir, { recursive: true });
  await writeFile(app, "binary");
  const profile = {
    name: "atlas-owner",
    cdp_port: 9222,
    app_path: app,
    user_data_dir: userDataDir,
  };
  const command = `${profile.app_path} --user-data-dir=${profile.user_data_dir} --remote-debugging-port=9222`;
  try {
    assert.equal(browserCommandMatchesSecretExemptProfile(command, 9222, profile, app), true);
    assert.equal(
      browserCommandMatchesSecretExemptProfile(
        `"${app}" --user-data-dir="${userDataDir}" --remote-debugging-port=9222`,
        9222,
        profile,
        app,
      ),
      true,
    );
    assert.equal(browserCommandMatchesSecretExemptProfile(command, 9223, profile, app), false);
    assert.equal(
      browserCommandMatchesSecretExemptProfile(
        `${app} --user-data-dir=${userDataDir} --remote-debugging-port=92220`,
        9222,
        profile,
        app,
      ),
      false,
    );
    assert.equal(
      browserCommandMatchesSecretExemptProfile(
        `${command} --user-data-dir=${userDataDir}`,
        9222,
        profile,
        app,
      ),
      false,
      "duplicate effective profiles fail closed",
    );
    assert.equal(
      browserCommandMatchesSecretExemptProfile(
        `${command} --remote-debugging-port=9222`,
        9222,
        profile,
        app,
      ),
      false,
      "duplicate ports fail closed",
    );
    const otherProfile = join(root, "Application Support", "owner profile extra");
    await mkdir(otherProfile, { recursive: true });
    assert.equal(
      browserCommandMatchesSecretExemptProfile(
        `${app} --user-data-dir=${otherProfile} --remote-debugging-port=9222`,
        9222,
        profile,
        app,
      ),
      false,
    );
    if (process.platform !== "win32") {
      const appAlias = join(root, "atlas-alias");
      await symlink(app, appAlias);
      assert.equal(
        browserCommandMatchesSecretExemptProfile(
          `${appAlias} --user-data-dir=${userDataDir} --remote-debugging-port=9222`,
          9222,
          profile,
          app,
        ),
        true,
        "a symlink is accepted only when both executable paths resolve to the exact configured app",
      );
    }
    const listener = { command, executablePath: app };
    assert.equal(selectSecretExemptProfile([listener], 9222, [profile])?.name, profile.name);
    assert.equal(
      selectSecretExemptProfile([listener, listener], 9222, [profile]),
      undefined,
      "multiple listeners fail closed",
    );
    assert.equal(
      selectSecretExemptProfile([listener], 9222, [profile, profile]),
      undefined,
      "ambiguous duplicate profile definitions fail closed",
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("native paste targets only a supported browser process bound to the active CDP listener", () => {
  assert.equal(
    browserBundleIdFromProcessCommand(
      "/Applications/ChatGPT Atlas.app/Contents/Support/ChatGPT Atlas.app/Contents/MacOS/ChatGPT Atlas --remote-debugging-port=9222",
    ),
    "com.openai.atlas.web",
  );
  assert.equal(
    browserBundleIdFromProcessCommand(
      "/Applications/Comet.app/Contents/MacOS/Comet --remote-debugging-port=9223",
    ),
    "ai.perplexity.comet",
  );
  assert.equal(
    browserBundleIdFromProcessCommand("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
    "com.google.Chrome",
  );
  assert.equal(browserBundleIdFromProcessCommand("/Applications/Safari.app/Contents/MacOS/Safari"), undefined);
});

test("native paste validates the resident Hammerspoon session and window surface", () => {
  assert.deepEqual(parseHammerspoonPastePreparation("ok:46554:46576"), {
    activationPid: 46554,
    eventPid: 46576,
  });
  assert.throws(() => parseHammerspoonPastePreparation("ok:46554:0"), /invalid Hammerspoon browser pids/);
  assert.deepEqual(
    parseNativeBrowserSurface(`ok:${JSON.stringify({
      eventWindow: { id: 19231, x: 44, y: 77, width: 1200, height: 797 },
      activationWindow: { id: 19226, x: 0, y: 33, width: 1470, height: 849 },
    })}`),
    {
      eventWindowId: 19231,
      eventBounds: { x: 44, y: 77, width: 1200, height: 797 },
      activationWindowId: 19226,
      activationBounds: { x: 0, y: 33, width: 1470, height: 849 },
    },
  );
  assert.throws(
    () => parseNativeBrowserSurface('ok:{"eventWindow":{"id":1,"x":0,"y":0,"width":1,"height":1}}'),
    /invalid surface/,
  );
  assert.deepEqual(
    parseNativeBrowserSurface('ok:{"activationWindow":{"id":19226,"x":0,"y":33,"width":1470,"height":849}}'),
    {
      activationWindowId: 19226,
      activationBounds: { x: 0, y: 33, width: 1470, height: 849 },
    },
  );
});

test("Atlas native paste derives a constrained page surface when the web process has no CGWindow", () => {
  assert.deepEqual(
    atlasPageSurfaceFromMetrics(
      { screenX: 230, screenY: 81, outerWidth: 1240, outerHeight: 801, innerWidth: 1240, innerHeight: 801 },
      { x: 0, y: 33, width: 1470, height: 849 },
    ),
    {
      bounds: { x: 230, y: 81, width: 1240, height: 801 },
      viewport: { width: 1240, height: 801 },
    },
  );
  assert.throws(
    () => atlasPageSurfaceFromMetrics(
      { screenX: 230, screenY: 81, outerWidth: 900, outerHeight: 700, innerWidth: 900, innerHeight: 700 },
      { x: 0, y: 33, width: 1470, height: 849 },
    ),
    /not bound/,
  );
});

test("native paste scales the CDP composer into the Atlas web-content surface", () => {
  assert.deepEqual(
    scaleComposerPointToNativeSurface(
      { x: 481, y: 419, width: 418, height: 42 },
      { width: 1240, height: 801 },
      { x: 44, y: 77, width: 1200, height: 797 },
    ),
    { x: 712, y: 515 },
  );
  assert.throws(
    () => scaleComposerPointToNativeSurface(
      { x: 1300, y: 419, width: 100, height: 42 },
      { width: 1240, height: 801 },
      { x: 44, y: 77, width: 1200, height: 797 },
    ),
    /outside the browser content surface/,
  );
});

test("native paste restores the visible tab from the automation tab's exact native window", async () => {
  const state = (visible: boolean, focused: boolean) => ({ visible, focused });
  const target: any = {
    evaluate: async () => state(false, false),
    context: () => ({ pages: () => [target, otherWindow, sameWindow] }),
  };
  const otherWindow = {
    evaluate: async () => state(true, true),
    isClosed: () => false,
  };
  const sameWindow = {
    evaluate: async () => state(true, false),
    isClosed: () => false,
  };
  const nativeIds = new Map<any, number>([
    [target, 401],
    [otherWindow, 402],
    [sameWindow, 401],
  ]);
  assert.equal(
    await visiblePageBeforeNativePaste(target, async (candidate) => nativeIds.get(candidate)),
    sameWindow,
  );
});

test("attachment provenance defaults to caller and rejects spoofed shapes", () => {
  assert.deepEqual(readAttachmentProvenance({ provider: "chatgpt", prompt: "x" }, 2), ["caller", "caller"]);
  assert.deepEqual(
    readAttachmentProvenance(
      { provider: "chatgpt", prompt: "x", attachment_provenance: ["caller", "daemon_bootstrap"] },
      2,
    ),
    ["caller", "daemon_bootstrap"],
  );
  assert.throws(
    () => readAttachmentProvenance(
      { provider: "chatgpt", prompt: "x", attachment_provenance: ["daemon_bootstrap"] },
      2,
    ),
    /exactly one value per attachment/,
  );
  assert.deepEqual(
    readAttachmentProvenance(
      { provider: "chatgpt", prompt: "x", attachment_provenance: ["canonical_snapshot"] },
      1,
    ),
    ["canonical_snapshot"],
  );
});

test("atlas mini retry forces Pro, port 9222, and the mini entrypoint", () => {
  const config = readRunConfig({
    provider: "chatgpt",
    prompt: "retry",
    retry_mode: "atlas_mini",
    model_profile: "chatgpt-thinking-max",
    cdp_port: 9555,
    browser_fallback_cdp_port: 9223,
    model_attempt: 2,
    model_max_attempts: 3,
    retry_min_resubmit_seconds: 1,
  });
  assert.equal(config.baseUrl, "https://chatgpt.com/?ref=mini");
  assert.equal(config.browser.cdpPort, 9222);
  assert.equal(config.browser.id, "atlas");
  assert.equal(config.browserRouter.ordered.length, 1);
  assert.equal(config.modelProfile, "chatgpt-pro");
  assert.equal(config.modelAttempt, 2);
  assert.equal(config.retryMinResubmitSeconds, 600);
});

test("Comet fallback is limited to pre-submit Atlas automation failures", () => {
  assert.equal(shouldUseCometFallback(new RunnerError("browser-identity-unavailable", "no browser id")), true);
  assert.equal(shouldUseCometFallback(new RunnerError("browser-open-failed", "Atlas failed")), true);
  assert.equal(shouldUseCometFallback(new RunnerError("connector-activation-failed", "menu changed")), true);
  assert.equal(shouldUseCometFallback(new RunnerError("auth-required", "login", "auth-required")), false);
  assert.equal(shouldUseCometFallback(new RunnerError("bad-task", "bad config")), false);
  assert.equal(
    shouldUseCometFallback(
      new RunnerError("timeout", "already sent", "error", { phase: "answer-wait", submitted: true }),
    ),
    false,
  );
  assert.equal(shouldUseCometFallback(new RunnerError("browser-open-failed", "follow-up"), true), false);
});

test("Stage M: readRunConfig surfaces strong parent tab identity for a follow-up", () => {
  // New follow-ups bind the target id to one browser instance because canonical navigation can
  // remove the original #ckpt nonce.
  const followup = readRunConfig({
    provider: "chatgpt",
    prompt: "refine the previous answer",
    reuse_tab_nonce: "  parent-nonce-XYZ  ",
    reuse_tab_id: " target-parent-XYZ ",
    reuse_browser_instance_id: " browser-parent-XYZ ",
    parent_task_id: " task-parent-123 ",
    parent_conversation_url: "https://chatgpt.com/c/root-123#ckpt=parent-nonce-XYZ",
    parent_conversation_title: " Root title ",
  });
  assert.equal(followup.reuseTabNonce, "parent-nonce-XYZ", "nonce is read + trimmed");
  assert.equal(followup.reuseTabId, "target-parent-XYZ");
  assert.equal(followup.reuseBrowserInstanceId, "browser-parent-XYZ");
  assert.equal(followup.parentTaskId, "task-parent-123", "parent id is read + trimmed");
  assert.equal(followup.parentConversationUrl, "https://chatgpt.com/c/root-123");
  assert.equal(followup.parentConversationTitle, "Root title");
  assert.throws(
    () => readRunConfig({
      provider: "chatgpt",
      prompt: "missing identity",
      reuse_tab_nonce: "parent-nonce",
      parent_task_id: "task-parent",
    }),
    /require a canonical parent_conversation_url/,
  );
  assert.throws(
    () => readRunConfig({
      provider: "chatgpt",
      prompt: "partial strong identity",
      reuse_tab_nonce: "parent-nonce",
      reuse_tab_id: "target-parent",
      parent_conversation_url: "https://chatgpt.com/c/root-123",
      parent_conversation_title: "Root title",
    }),
    /reuse_tab_id and reuse_browser_instance_id together/,
  );

  // A root task has neither (it opens a fresh temp-chat).
  const root = readRunConfig({ provider: "chatgpt", prompt: "first turn" });
  assert.equal(root.reuseTabNonce, undefined);
  assert.equal(root.reuseTabId, undefined);
  assert.equal(root.reuseBrowserInstanceId, undefined);
  assert.equal(root.parentTaskId, undefined);
  assert.equal(root.browser.openMode, "auto");

  const atlas = readRunConfig({ provider: "chatgpt", prompt: "visible", browser_open_mode: "atlas-native" });
  assert.equal(atlas.browser.openMode, "atlas_native");

  // Blank strings collapse to undefined (treated as a root run, not a broken reuse).
  const blank = readRunConfig({ provider: "chatgpt", prompt: "x", reuse_tab_nonce: "   ", parent_task_id: "" });
  assert.equal(blank.reuseTabNonce, undefined);
  assert.equal(blank.parentTaskId, undefined);
});

test("Stage M: a reused parent tab is never closed by the follow-up (shouldCloseOwnedTab)", () => {
  // A root tab the runner opened may be closed when the caller asks.
  assert.equal(shouldCloseOwnedTab(true, { reused_parent_tab: false }), true);
  assert.equal(shouldCloseOwnedTab(true, {}), true);
  assert.equal(shouldCloseOwnedTab(true, undefined), true);
  // A REUSED parent tab is hard-protected: even when the caller requests a close, it is NOT closed.
  assert.equal(shouldCloseOwnedTab(true, { reused_parent_tab: true }), false);
  // When the caller does not request a close, nothing closes regardless.
  assert.equal(shouldCloseOwnedTab(false, { reused_parent_tab: false }), false);
  assert.equal(shouldCloseOwnedTab(false, { reused_parent_tab: true }), false);
});

test("persistent tasks disconnect Playwright without using tab retention as a process hold", async () => {
  const reasons: unknown[] = [];
  assert.equal(await disconnectConnectedBrowser({
    close: async (options: unknown) => {
      reasons.push(options);
    },
  }), true);
  assert.deepEqual(reasons, [{ reason: "webai task reached a local terminal state" }]);
  assert.equal(shouldCloseOwnedTab(false, { keep_open: true }), false);
});

test("a hung Playwright disconnect is bounded and force-closes the local client connection", async () => {
  let forced = 0;
  const started = performance.now();
  const disconnected = await disconnectConnectedBrowser({
    close: () => new Promise<void>(() => undefined),
    _connection: {
      close: () => {
        forced += 1;
      },
    },
  }, 20);
  assert.equal(disconnected, true);
  assert.equal(forced, 1);
  assert.ok(performance.now() - started < 500);
});

test("terminal status is published only after ChatGPT attempt cleanup", async () => {
  const source = await readFile(new URL("../src/providers/chatgpt.ts", import.meta.url), "utf8");
  const acceptBody = source
    .split("async function acceptAttempt", 2)[1]!
    .split("async function terminalReject", 1)[0]!;
  const cleanupIndex = acceptBody.lastIndexOf("await closeAttemptResources");
  const doneIndex = acceptBody.lastIndexOf('await writeStatus(outDir, "done"');
  assert.ok(cleanupIndex >= 0);
  assert.ok(doneIndex > cleanupIndex);
  assert.equal(acceptBody.includes('writeStatus(outDir, "error"'), false);
});

test("ChatGPT cleanup joins a delayed owned-tab close before clearing the busy lease", async () => {
  const originalFetch = globalThis.fetch;
  const outDir = await mkdtemp(join(tmpdir(), "webai-cleanup-barrier-"));
  let closeCompleted = false;
  let markerStopped = false;
  let transportClosed = false;
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input);
    if (url.endsWith("/json")) {
      await new Promise((resolve) => setTimeout(resolve, 30));
      return new Response(JSON.stringify(closeCompleted ? [] : [{
        id: "owned-target",
        type: "page",
        url: "https://chatgpt.com/#ckpt=cleanup-nonce",
      }]), { status: 200, headers: { "content-type": "application/json" } });
    }
    if (url.includes("/json/close/owned-target") && init?.method === "PUT") {
      await new Promise((resolve) => setTimeout(resolve, 30));
      closeCompleted = true;
      return new Response("", { status: 200 });
    }
    return new Response("", { status: 404 });
  }) as typeof fetch;
  const resources: any = {
    openedRecord: {
      id: "owned-target",
      ckpt_nonce: "cleanup-nonce",
      browser_instance_id: "browser-current",
    },
    attached: {
      browser: {
        _connection: { close: () => { transportClosed = true; } },
      },
    },
    busyMarker: { stop: () => { markerStopped = true; } },
  };
  try {
    const started = performance.now();
    await closeAttemptResources(outDir, 9222, resources, true);
    assert.ok(performance.now() - started >= 55, "cleanup must join both delayed CDP requests");
    assert.equal(closeCompleted, true);
    assert.equal(transportClosed, true);
    assert.equal(markerStopped, true);
    assert.equal(resources.cleanupComplete, true);
  } finally {
    globalThis.fetch = originalFetch;
    await rm(outDir, { recursive: true, force: true });
  }
});

test("ChatGPT joins the Recent identity worker before propagating a post-submit failure", async () => {
  const source = await readFile(new URL("../src/providers/chatgpt.ts", import.meta.url), "utf8");
  const attemptBody = source
    .split("async function runSingleModelAttempt", 2)[1]!
    .split("async function acceptAttempt", 1)[0]!;
  const abortIndex = attemptBody.indexOf("postSubmitAbort.abort()", attemptBody.indexOf("identityPromise"));
  const joinIndex = attemptBody.indexOf("await Promise.allSettled([answerPromise, identityPromise])", abortIndex);
  const throwIndex = attemptBody.indexOf("throw err", joinIndex);
  assert.ok(abortIndex >= 0);
  assert.ok(joinIndex > abortIndex);
  assert.ok(throwIndex > joinIndex);

  const resolverBody = source
    .split("async function resolveMiniIdentityFromStandardTab", 2)[1]!
    .split("async function readSubmittedUserTurnEvidence", 1)[0]!;
  assert.ok(resolverBody.includes("throwIfAborted(signal)"));
  assert.ok(resolverBody.includes("await resolver.close().catch(() => undefined)"));
});

test("Hammerspoon native paste focuses the exact requested window and verifies restoration", async () => {
  const source = await readFile(new URL("../../scripts/hammerspoon-webai-browser-guard.lua", import.meta.url), "utf8");
  assert.ok(source.includes("function webaiPasteSurface(token, targetTitle, activationWindowID)"));
  assert.ok(source.includes("candidate.id == activationWindowID"));
  assert.ok(source.includes("activationWindow:focus()"));
  assert.ok(source.includes("focused:id() ~= activationWindowID"));
  assert.ok(source.includes("restore-error:"));
  assert.ok(source.includes("expectedActivationWindowID"));
  assert.ok(source.includes("hs.mouse.absolutePosition()"));
});

test("every ChatGPT attempt clears inherited composer state before task-specific preparation", async () => {
  const source = await readFile(new URL("../src/providers/chatgpt.ts", import.meta.url), "utf8");
  const attemptBody = source
    .split("async function runSingleModelAttempt", 2)[1]!
    .split("async function acceptAttempt", 1)[0]!;
  const modelSelected = attemptBody.indexOf('logPhase("model-select", { attempt, model: modelText })');
  const cleared = attemptBody.indexOf("await clearComposerDraft(page)", modelSelected);
  const taskPreparation = attemptBody.indexOf("splitSavedRustToolchainMention", modelSelected);
  assert.ok(modelSelected >= 0);
  assert.ok(cleared > modelSelected);
  assert.ok(taskPreparation > cleared);
});

test("submitPrompt pastes prompt, waits, and dispatches exactly one Send click", async () => {
  assert.equal(PROMPT_PASTE_TO_SEND_DELAY_MS, 5_000);

  const prompt = "@GitHub @Google Drive @rust-toolchain-rustc-cargo.zip\n\nverify upload settling delay";
  let clipboardWriteAt = 0;
  let sendAt = 0;
  let submitted = false;
  let composerValue = "";
  const keyPresses: string[] = [];
  let clipboardText = "previous clipboard";
  const page = {
    locator: (selector: string) => ({
      first: () => selector.includes("send-button") || selector.includes("Send")
        ? {
            count: async () => 1,
            evaluate: async () => {
              sendAt = performance.now();
              submitted = true;
              return true;
            },
          }
        : ({
        count: async () => 1,
        isVisible: async () => true,
        click: async () => undefined,
        evaluate: async () => "textarea",
        inputValue: async () => composerValue,
        fill: async (value: string) => {
          throw new Error(`clipboard paste path should not use fill(${value})`);
        },
      }),
    }),
    keyboard: {
      press: async (key: string) => {
        keyPresses.push(key);
        if (key === "ControlOrMeta+V") {
          composerValue = prompt;
          return;
        }
        throw new Error(`unexpected key ${key}`);
      },
      insertText: async () => {
        throw new Error("clipboard paste path should not use insertText");
      },
    },
    evaluate: async () => ({
      assistant_after_count: submitted ? 1 : 0,
      has_stop: false,
      generating_signal: submitted,
      send_ready: !submitted,
      composer_text: submitted ? "" : prompt,
    }),
  };

  await submitPrompt(page, prompt, 0, {
    atomicSubmit: async () => {
      sendAt = performance.now();
      submitted = true;
      return { status: "clicked" };
    },
    clipboard: {
      readText: () => clipboardText,
      writeText: (value: string) => {
        if (value === prompt) clipboardWriteAt = performance.now();
        clipboardText = value;
      },
    },
    pasteToSendDelayMs: 25,
    timeoutMs: 50,
    pollIntervalMs: 1,
  });

  assert.deepEqual(keyPresses, ["ControlOrMeta+V"]);
  assert.equal(clipboardText, "previous clipboard", "clipboard should be restored after paste");
  assert.ok(clipboardWriteAt > 0, "prompt should be written to clipboard");
  assert.ok(sendAt - clipboardWriteAt >= 20, `expected a paste-to-send delay, got ${sendAt - clipboardWriteAt}ms`);
});

test("submitPrompt uses the injected native paste channel instead of a CDP Meta+V", async () => {
  const prompt = "native clipboard event";
  let clipboardText = "previous";
  let composerValue = "";
  let nativePasteCalls = 0;
  let entered = false;
  const page = {
    locator: (selector: string) => ({
      first: () => selector.includes("send-button") || selector.includes("Send")
        ? {
            count: async () => 1,
            evaluate: async () => {
              entered = true;
              return true;
            },
          }
        : ({
        count: async () => 1,
        isVisible: async () => true,
        click: async () => undefined,
        evaluate: async () => "textarea",
        inputValue: async () => composerValue,
      }),
    }),
    keyboard: {
      press: async (key: string) => {
        if (key === "ControlOrMeta+V") throw new Error("CDP Meta+V must not be used");
      },
      insertText: async () => {
        throw new Error("native paste should populate the composer");
      },
    },
    evaluate: async () => ({
      assistant_after_count: entered ? 1 : 0,
      has_stop: entered,
      generating_signal: entered,
      send_ready: !entered,
      composer_text: entered ? "" : composerValue,
    }),
  };

  await submitPrompt(page, prompt, 0, {
    atomicSubmit: async () => {
      entered = true;
      return { status: "clicked" };
    },
    clipboard: {
      readText: () => clipboardText,
      writeText: (value: string) => {
        clipboardText = value;
      },
    },
    nativePaste: async () => {
      nativePasteCalls += 1;
      composerValue = clipboardText;
    },
    pasteToSendDelayMs: 0,
    timeoutMs: 30,
    pollIntervalMs: 1,
  });

  assert.equal(nativePasteCalls, 1);
  assert.equal(entered, true);
  assert.equal(clipboardText, "previous");
});

test("submitPrompt focuses the composer when an upload popover intercepts pointer clicks", async () => {
  const prompt = "review the uploaded repository";
  let focused = false;
  let entered = false;
  let composerValue = "";
  const page = {
    locator: (selector: string) => ({
      first: () => selector.includes("send-button") || selector.includes("Send")
        ? {
            count: async () => 1,
            evaluate: async () => {
              entered = true;
              return true;
            },
          }
        : ({
        count: async () => 1,
        isVisible: async () => true,
        click: async () => {
          throw new Error("popover intercepts pointer events");
        },
        evaluate: async () => {
          focused = true;
          return true;
        },
        inputValue: async () => composerValue,
      }),
    }),
    keyboard: {
      press: async (key: string) => {
        if (key === "ControlOrMeta+V") composerValue = prompt;
      },
      insertText: async () => {
        throw new Error("clipboard path should be used");
      },
    },
    evaluate: async () => ({
      assistant_after_count: entered ? 1 : 0,
      has_stop: false,
      generating_signal: entered,
      send_ready: !entered,
      composer_text: entered ? "" : prompt,
    }),
  };

  await submitPrompt(page, prompt, 0, {
    atomicSubmit: async () => {
      entered = true;
      return { status: "clicked" };
    },
    clipboard: {
      readText: () => "previous",
      writeText: () => undefined,
    },
    pasteToSendDelayMs: 0,
    timeoutMs: 50,
    pollIntervalMs: 1,
  });

  assert.equal(focused, true);
  assert.equal(entered, true);
});

test("submitPrompt falls back to insertText when Cmd+V leaves the composer empty", async () => {
  const prompt = "review the complete repository snapshot";
  let composerValue = "";
  let entered = false;
  let directWrites = 0;
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    click: async () => undefined,
    evaluate: async () => "div",
    inputValue: async () => {
      throw new Error("not a textarea");
    },
    innerText: async () => composerValue,
  };
  const page = {
    locator: (selector: string) => ({
      first: () => selector.includes("send-button") || selector.includes("Send")
        ? {
            count: async () => 1,
            evaluate: async () => {
              entered = true;
              return true;
            },
          }
        : composer,
    }),
    keyboard: {
      press: async (key: string) => {
        if (key === "Backspace") composerValue = "";
        // Deliberately leave composerValue empty for ControlOrMeta+V.
      },
      insertText: async (value: string) => {
        directWrites += 1;
        composerValue = value;
      },
    },
    evaluate: async () => ({
      assistant_after_count: entered ? 1 : 0,
      has_stop: false,
      generating_signal: entered,
      send_ready: !entered,
      composer_text: entered ? "" : composerValue,
    }),
  };

  await submitPrompt(page, prompt, 0, {
    atomicSubmit: async () => {
      entered = true;
      return { status: "clicked" };
    },
    clipboard: { readText: () => "previous", writeText: () => undefined },
    pasteToSendDelayMs: 0,
    timeoutMs: 50,
    pollIntervalMs: 1,
  });

  assert.equal(directWrites, 1);
  assert.equal(entered, true);
});

test("submitPrompt waits for delayed acknowledgement without dispatching a second Send click", async () => {
  const prompt = "review the current turn exactly once";
  let composerValue = "";
  let sent = false;
  let snapshotsAfterSend = 0;
  let sendClicks = 0;
  const page = {
    locator: (selector: string) => ({
      first: () => selector.includes("send-button") || selector.includes("Send")
        ? {
            count: async () => 1,
            evaluate: async () => {
              sendClicks += 1;
              sent = true;
              return true;
            },
          }
        : ({
        count: async () => 1,
        isVisible: async () => true,
        click: async () => undefined,
        evaluate: async () => "textarea",
        inputValue: async () => composerValue,
      }),
    }),
    keyboard: {
      press: async (key: string) => {
        if (key === "ControlOrMeta+V") composerValue = prompt;
      },
      insertText: async () => undefined,
    },
    evaluate: async () => {
      if (sent) snapshotsAfterSend += 1;
      const accepted = snapshotsAfterSend >= 2;
      return {
        assistant_after_count: accepted ? 1 : 0,
        has_stop: accepted,
        generating_signal: accepted,
        send_ready: true,
        composer_text: accepted ? "" : prompt,
      };
    },
  };

  await submitPrompt(page, prompt, 0, {
    atomicSubmit: async () => {
      sendClicks += 1;
      sent = true;
      return { status: "clicked" };
    },
    clipboard: { readText: () => "previous", writeText: () => undefined },
    pasteToSendDelayMs: 0,
    timeoutMs: 30,
    pollIntervalMs: 1,
  });

  assert.equal(sendClicks, 1, "a delayed positive signal must never trigger a second click");
  assert.ok(snapshotsAfterSend >= 2);
});

test("submitPrompt marks missing acknowledgement as submitted and never clicks twice", async () => {
  const prompt = "send this turn once";
  let composerValue = "";
  let sendClicks = 0;
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    click: async () => undefined,
    evaluate: async () => "textarea",
    inputValue: async () => composerValue,
  };
  const page = {
    locator: (selector: string) => ({
      first: () => selector.includes("send-button") || selector.includes("Send")
        ? {
            count: async () => 1,
            evaluate: async () => {
              sendClicks += 1;
              return true;
            },
          }
        : composer,
    }),
    keyboard: {
      press: async (key: string) => {
        if (key === "ControlOrMeta+V") composerValue = prompt;
      },
      insertText: async () => undefined,
    },
    evaluate: async () => ({
      assistant_after_count: 0,
      has_stop: false,
      generating_signal: false,
      send_ready: true,
      composer_text: prompt,
    }),
  };

  await assert.rejects(
    submitPrompt(page, prompt, 0, {
      atomicSubmit: async () => {
        sendClicks += 1;
        return { status: "clicked" };
      },
      clipboard: { readText: () => "previous", writeText: () => undefined },
      pasteToSendDelayMs: 0,
      timeoutMs: 20,
      pollIntervalMs: 1,
    }),
    (error: unknown) => error instanceof RunnerError
      && error.kind === "submit-ambiguous"
      && error.submitted === true,
  );
  assert.equal(sendClicks, 1);
});

test("text-only submit rejects a stale composer attachment before Send", async () => {
  const prompt = "plain question";
  let composerValue = "";
  let sendClicks = 0;
  const chip = {
    isVisible: async () => true,
    innerText: async () => "stale.zip",
    getAttribute: async () => "",
    evaluate: async () => "stale.zip\nRemove file",
  };
  const empty = { count: async () => 0, nth: () => chip };
  const scope = {
    count: async () => 1,
    isVisible: async () => true,
    locator: (selector: string) => selector.includes("documentReference")
      ? empty
      : { count: async () => 1, nth: () => chip },
  };
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    click: async () => undefined,
    evaluate: async (_callback: unknown, argument?: unknown) =>
      typeof argument === "string"
        ? { kind: "webai-editable-text", value: composerValue }
        : "textarea",
    inputValue: async () => composerValue,
  };
  const page = {
    locator: (selector: string) => ({
      first: () => selector.includes("send-button") || selector.includes("Send")
        ? {
            count: async () => 1,
            evaluate: async () => {
              sendClicks += 1;
              return true;
            },
          }
        : selector.startsWith("form:") || selector.includes("unified-composer")
          ? scope
          : composer,
    }),
    keyboard: {
      press: async (key: string) => {
        if (key === "ControlOrMeta+V") composerValue = prompt;
      },
      insertText: async () => undefined,
    },
  };

  await assert.rejects(
    submitPrompt(page, prompt, 0, {
      atomicSubmit: async () => ({ status: "attachment-mismatch", detail: "stale.zip" }),
      clipboard: { readText: () => "previous", writeText: () => undefined },
      pasteToSendDelayMs: 0,
    }),
    (error: unknown) => error instanceof RunnerError
      && error.kind === "composer-attachment-lost"
      && error.submitted === false,
  );
  assert.equal(sendClicks, 0);
});

test("attachment mutation at the final atomic boundary dispatches no Send action", async () => {
  const filename = "project.zip";
  const prompt = "review the exact attached project";
  let composerValue = "";
  let chipPresent = true;
  let sendClicks = 0;
  let atomicCalls = 0;
  const chip = {
    isVisible: async () => chipPresent,
    innerText: async () => filename,
    getAttribute: async () => "",
    evaluate: async () => filename,
  };
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    click: async () => undefined,
    evaluate: async (_callback: unknown, argument?: unknown) =>
      typeof argument === "string"
        ? { kind: "webai-editable-text", value: composerValue }
        : "textarea",
    inputValue: async () => composerValue,
  };
  const scope = {
    count: async () => 1,
    isVisible: async () => true,
    locator: () => ({ count: async () => chipPresent ? 1 : 0, nth: () => chip }),
  };
  const page = {
    locator: (selector: string) => ({
      first: () => selector.startsWith("form:") || selector.includes("unified-composer")
        ? scope
        : composer,
    }),
    keyboard: {
      press: async (key: string) => {
        if (key === "ControlOrMeta+V") composerValue = prompt;
      },
      insertText: async (value: string) => {
        composerValue = value;
      },
    },
    evaluate: async () => ({
      assistant_after_count: 0,
      has_stop: false,
      generating_signal: false,
      send_ready: true,
      composer_text: prompt,
    }),
  };

  await assert.rejects(
    submitPrompt(page, prompt, 0, {
      requiredAttachments: [{ name: filename, minimumCount: 1 }],
      clipboard: { readText: () => "previous", writeText: () => undefined },
      pasteToSendDelayMs: 0,
      atomicSubmit: async () => {
        atomicCalls += 1;
        // Reproduce the original race: the chip vanishes after all asynchronous prechecks but
        // immediately before the renderer-side validation-and-click operation.
        chipPresent = false;
        if (!chipPresent) return { status: "attachment-mismatch", detail: `${filename} (0/1)` };
        sendClicks += 1;
        return { status: "clicked" };
      },
    }),
    (error: unknown) => error instanceof RunnerError
      && error.kind === "composer-attachment-lost"
      && error.submitted === false,
  );
  assert.equal(atomicCalls, 1);
  assert.equal(sendClicks, 0);
});

test("atomic submit recognizes a background upload whose filename is exposed only by its Remove control", async () => {
  const prompt = "review the exact attached project";
  const filename = "01-git-tracked-project(33).zip";
  let sendClicks = 0;

  class FakeElement {
    hidden = false;
    isConnected = true;
    parentElement: FakeElement | null = null;
    innerText = "";
    textContent = "";
    private readonly attributes = new Map<string, string>();

    constructor(attributes: Record<string, string> = {}) {
      for (const [name, value] of Object.entries(attributes)) this.attributes.set(name, value);
    }

    getBoundingClientRect() {
      return { width: 100, height: 40 };
    }

    getAttribute(name: string) {
      return this.attributes.get(name) ?? null;
    }

    closest(_selector: string): FakeElement | null {
      return this.parentElement;
    }

    contains(element: unknown) {
      return element === this;
    }

    matches(_selector: string) {
      return false;
    }

    querySelector(_selector: string) {
      return null;
    }

    querySelectorAll(_selector: string): FakeElement[] {
      return [];
    }
  }

  class FakeTextarea extends FakeElement {
    disabled = false;
    readOnly = false;
    value = prompt;
  }

  class FakeInput extends FakeElement {
    disabled = false;
    readOnly = false;
    value = "";
  }

  class FakeButton extends FakeElement {
    disabled = false;

    click() {
      sendClicks += 1;
    }
  }

  const composer = new FakeTextarea();
  const scope = new FakeElement();
  const emptyAttachmentRoot = new FakeElement();
  const removeControl = new FakeButton({ "aria-label": `Remove file ${filename}` });
  removeControl.parentElement = emptyAttachmentRoot;
  const sendButton = new FakeButton({ "aria-label": "Send prompt" });
  composer.parentElement = scope;

  const originalGlobals = {
    document: globalThis.document,
    window: globalThis.window,
    HTMLElement: globalThis.HTMLElement,
    HTMLTextAreaElement: globalThis.HTMLTextAreaElement,
    HTMLInputElement: globalThis.HTMLInputElement,
    HTMLButtonElement: globalThis.HTMLButtonElement,
  };

  try {
    Object.assign(globalThis, {
      HTMLElement: FakeElement,
      HTMLTextAreaElement: FakeTextarea,
      HTMLInputElement: FakeInput,
      HTMLButtonElement: FakeButton,
      window: {
        getComputedStyle: () => ({
          display: "block",
          visibility: "visible",
          pointerEvents: "auto",
        }),
      },
    });

    const page = {
      evaluate: async (callback: (argument: any) => unknown, argument: any) => {
        scope.querySelectorAll = (selector: string) => {
          if (selector === argument.attachmentRemoveSelector) return [removeControl];
          if (selector === argument.attachmentRootSelector) return [emptyAttachmentRoot];
          if (selector === argument.savedFilePillSelector) return [];
          if (selector === argument.connectorPillSelector) return [];
          if (argument.sendButtonSelectors.includes(selector)) return [sendButton];
          return [];
        };
        scope.closest = () => scope;
        composer.closest = () => scope;
        Object.assign(globalThis, {
          document: {
            activeElement: composer,
            querySelectorAll: (selector: string) =>
              argument.composerSelectors.includes(selector) ? [composer] : [],
          },
        });
        return callback(argument);
      },
    };

    const result = await dispatchChatGptSubmitAtomically(
      page,
      prompt,
      [],
      [{ name: filename, minimumCount: 1 }],
    );
    assert.deepEqual(result, { status: "clicked" });
    assert.equal(sendClicks, 1);
  } finally {
    Object.assign(globalThis, originalGlobals);
  }
});

test("submitPrompt preserves a required saved-file chip while inserting and sending text", async () => {
  const filename = "rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip";
  const prompt = "review the complete Rust repository";
  let composerText = "";
  let clipboardText = "";
  let entered = false;
  let chipPresent = true;
  const keys: string[] = [];
  const chip = {
    isVisible: async () => chipPresent,
    innerText: async () => "",
    getAttribute: async (name: string) => name === "aria-label" ? "Remove file" : "",
    evaluate: async () => `${filename}\nRemove file`,
  };
  const chips = {
    count: async () => chipPresent ? 1 : 0,
    nth: () => chip,
  };
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    inputValue: async () => composerText,
    evaluate: async (_callback: unknown, argument?: unknown) =>
      typeof argument === "string"
        ? { kind: "webai-editable-text", value: composerText }
        : true,
  };
  const scope = {
    count: async () => 1,
    isVisible: async () => true,
    locator: (selector: string) => selector.includes("documentReference")
      ? { count: async () => 0, nth: () => chip }
      : chips,
  };
  const page = {
    locator: (selector: string) => ({
      first: () => selector.includes("send-button") || selector.includes("Send")
        ? {
            count: async () => 1,
            evaluate: async () => {
              entered = true;
              return true;
            },
          }
        : selector.startsWith("form:") || selector.includes("unified-composer")
          ? scope
          : composer,
    }),
    keyboard: {
      press: async (key: string) => {
        keys.push(key);
        if (key === "ControlOrMeta+V") composerText = clipboardText;
      },
      insertText: async (value: string) => {
        composerText = value;
      },
    },
    evaluate: async () => ({
      assistant_after_count: entered ? 1 : 0,
      has_stop: entered,
      generating_signal: entered,
      send_ready: !entered,
      composer_text: entered ? "" : composerText,
    }),
  };

  await submitPrompt(page, prompt, 0, {
    atomicSubmit: async () => {
      entered = true;
      return { status: "clicked" };
    },
    requiredAttachmentNames: [filename],
    clipboard: {
      readText: () => "previous",
      writeText: (value: string) => {
        clipboardText = value;
      },
    },
    pasteToSendDelayMs: 0,
    timeoutMs: 30,
    pollIntervalMs: 1,
  });

  assert.equal(entered, true);
  assert.equal(chipPresent, true);
  assert.equal(composerText, prompt);
  assert.equal(keys.includes("ControlOrMeta+V"), false);
  assert.equal(keys.includes("ControlOrMeta+A"), false);
  assert.equal(keys.includes("Backspace"), false);
});

test("submitPrompt never invokes native paste once an attachment chip is active", async () => {
  const filename = "project(25).zip";
  const prompt = "review the complete attached project";
  let composerText = "";
  let entered = false;
  let chipPresent = true;
  let nativePasteCalls = 0;
  const keys: string[] = [];
  const chip = {
    isVisible: async () => chipPresent,
    innerText: async () => `Remove file 1: ${filename}`,
    getAttribute: async () => "",
  };
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    inputValue: async () => composerText,
    evaluate: async (_callback: unknown, argument?: unknown) =>
      typeof argument === "string"
        ? { kind: "webai-editable-text", value: composerText }
        : true,
  };
  const scope = {
    count: async () => 1,
    isVisible: async () => true,
    locator: (selector: string) => selector.includes("documentReference")
      ? { count: async () => 0, nth: () => chip }
      : { count: async () => chipPresent ? 1 : 0, nth: () => chip },
  };
  const page = {
    locator: (selector: string) => ({
      first: () => selector.includes("send-button") || selector.includes("Send")
        ? {
            count: async () => 1,
            evaluate: async () => {
              entered = true;
              return true;
            },
          }
        : selector.startsWith("form:") || selector.includes("unified-composer")
          ? scope
          : composer,
    }),
    keyboard: {
      press: async (key: string) => {
        keys.push(key);
      },
      insertText: async (value: string) => {
        composerText = value;
      },
    },
    evaluate: async () => ({
      assistant_after_count: entered ? 1 : 0,
      has_stop: entered,
      generating_signal: entered,
      send_ready: !entered,
      composer_text: entered ? "" : composerText,
    }),
  };

  await submitPrompt(page, prompt, 0, {
    atomicSubmit: async () => {
      entered = true;
      return { status: "clicked" };
    },
    requiredAttachments: [{ name: filename, minimumCount: 1 }],
    clipboard: { readText: () => "previous", writeText: () => undefined },
    nativePaste: async () => {
      nativePasteCalls += 1;
      throw new Error("native paste must not run with an attachment chip");
    },
    pasteToSendDelayMs: 0,
    timeoutMs: 30,
    pollIntervalMs: 1,
  });

  assert.equal(entered, true);
  assert.equal(chipPresent, true);
  assert.equal(composerText, prompt);
  assert.equal(nativePasteCalls, 0);
  assert.equal(keys.includes("ControlOrMeta+A"), false);
  assert.equal(keys.includes("Backspace"), false);
});

test("submitPrompt fails before send when a required saved-file chip disappears during safe text insertion", async () => {
  const filename = "rust-toolchain.zip";
  const prompt = "review Rust";
  let composerText = "";
  let chipPresent = true;
  let entered = false;
  const chip = {
    isVisible: async () => chipPresent,
    innerText: async () => filename,
    getAttribute: async () => "",
  };
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    inputValue: async () => composerText,
    evaluate: async (_callback: unknown, argument?: unknown) =>
      typeof argument === "string"
        ? { kind: "webai-editable-text", value: composerText }
        : true,
  };
  const scope = {
    count: async () => 1,
    isVisible: async () => true,
    locator: () => ({ count: async () => chipPresent ? 1 : 0, nth: () => chip }),
  };
  const page = {
    locator: (selector: string) => ({
      first: () => selector.startsWith("form:") || selector.includes("unified-composer")
        ? scope
        : composer,
    }),
    keyboard: {
      press: async (key: string) => {
        if (key === "Enter") entered = true;
      },
      insertText: async (value: string) => {
        composerText = value;
        chipPresent = false;
      },
    },
  };

  await assert.rejects(
    submitPrompt(page, prompt, 0, {
      requiredAttachmentNames: [filename],
      pasteToSendDelayMs: 0,
    }),
    (error: unknown) => error instanceof RunnerError
      && error.kind === "composer-attachment-lost"
      && error.submitted === false,
  );
  assert.equal(entered, false);
});

test("submitPrompt does not mistake a saved-file menu candidate for an attached composer chip", async () => {
  const filename = "rust-toolchain.zip";
  const menuCandidate = {
    isVisible: async () => true,
    innerText: async () => filename,
    getAttribute: async () => "",
  };
  const empty = { count: async () => 0, nth: () => menuCandidate };
  const candidate = { count: async () => 1, nth: () => menuCandidate };
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    inputValue: async () => "",
    evaluate: async (_callback: unknown, argument?: unknown) =>
      typeof argument === "string"
        ? { kind: "webai-editable-text", value: "" }
        : true,
  };
  const scope = {
    count: async () => 1,
    isVisible: async () => true,
    locator: (selector: string) => selector.includes("file-upload") ? candidate : empty,
  };
  const page = {
    locator: (selector: string) => ({
      first: () => selector.startsWith("form:") || selector.includes("unified-composer")
        ? scope
        : composer,
    }),
  };

  await assert.rejects(
    submitPrompt(page, "review Rust", 0, { requiredAttachmentNames: [filename] }),
    (error: unknown) => error instanceof RunnerError
      && error.kind === "composer-attachment-lost"
      && error.submitted === false,
  );
});

test("submitPrompt observes attachment stability after text insertion before sending", async () => {
  const filename = "rust-toolchain.zip";
  const prompt = "review Rust";
  let composerText = "";
  let chipPresent = true;
  let entered = false;
  const chip = {
    isVisible: async () => chipPresent,
    innerText: async () => `Remove file: ${filename}`,
    getAttribute: async () => "",
  };
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    inputValue: async () => composerText,
    evaluate: async (_callback: unknown, argument?: unknown) =>
      typeof argument === "string"
        ? { kind: "webai-editable-text", value: composerText }
        : true,
  };
  const scope = {
    count: async () => 1,
    isVisible: async () => true,
    locator: () => ({ count: async () => chipPresent ? 1 : 0, nth: () => chip }),
  };
  const page = {
    locator: (selector: string) => ({
      first: () => selector.startsWith("form:") || selector.includes("unified-composer")
        ? scope
        : composer,
    }),
    keyboard: {
      press: async (key: string) => {
        if (key === "Enter") entered = true;
      },
      insertText: async (value: string) => {
        composerText = value;
        setTimeout(() => {
          chipPresent = false;
        }, 500);
      },
    },
  };

  await assert.rejects(
    submitPrompt(page, prompt, 0, {
      requiredAttachmentNames: [filename],
      pasteToSendDelayMs: 0,
    }),
    (error: unknown) => error instanceof RunnerError
      && error.kind === "composer-attachment-lost"
      && error.submitted === false,
  );
  assert.equal(entered, false);
});

test("clickSendIfStillReady dispatches one atomic DOM click", async () => {
  let pointerClicks = 0;
  let domClicks = 0;
  let selected = "";
  const button = {
    count: async () => 1,
    isEnabled: async () => true,
    click: async () => {
      pointerClicks += 1;
      throw new Error("popover intercepts pointer events");
    },
    evaluate: async () => {
      domClicks += 1;
      return true;
    },
  };
  const page = {
    locator: (selector: string) => {
      selected = selector;
      return { first: () => button };
    },
  };

  const result = await clickSendIfStillReady(page);

  assert.equal(selected, "button[data-testid='send-button']:visible");
  assert.deepEqual(result, {
    status: "clicked",
    selector: "button[data-testid='send-button']",
    method: "dom",
  });
  assert.equal(pointerClicks, 0);
  assert.equal(domClicks, 1);
});

test("composerTextRepresentsPrompt rejects empty and partial paste but permits mention rendering drift", () => {
  const expected = `@GitHub @Google Drive\n\n${"review repository contracts ".repeat(30)}final instruction tail`;
  assert.equal(composerTextRepresentsPrompt("", expected), false);
  assert.equal(composerTextRepresentsPrompt("review repository contracts", expected), false);
  assert.equal(
    composerTextRepresentsPrompt(expected.replace("@GitHub @Google Drive", "GitHub Google Drive"), expected),
    true,
  );
  assert.equal(composerTextRepresentsPrompt(expected.slice(700), expected), false);
  assert.equal(
    composerTextRepresentsPrompt(`${expected.slice(0, 350)}${expected.slice(700)}`, expected),
    false,
  );
  assert.equal(composerTextRepresentsPrompt(`${expected} duplicated tail`, expected), false);
});

test("attachment matching uses exact composer-chip filenames and a basename multiset", () => {
  assert.deepEqual(
    matchComposerAttachmentNames(
      ["project.zip", "notes.txt"],
      ["project.zip\nRemove file", "Remove attachment notes.txt"],
    ),
    { visible: ["project.zip", "notes.txt"], missing: [] },
  );
  assert.deepEqual(
    matchComposerAttachmentNames(["project.zip"], ["project mentioned in old answer"]),
    { visible: [], missing: ["project.zip"] },
  );
  assert.deepEqual(
    matchComposerAttachmentNames(["same.zip", "same.zip"], ["same.zip"]),
    { visible: ["same.zip"], missing: ["same.zip"] },
  );
});

test("final composer attachment matching rejects missing, duplicate, and unexpected chips", () => {
  const expected = [{ name: "project.zip", minimumCount: 1 }];
  assert.deepEqual(
    matchExactComposerAttachmentRequirements(expected, ["project.zip\nRemove file"]),
    { missing: [], unexpected: [] },
  );
  assert.deepEqual(
    matchExactComposerAttachmentRequirements(expected, []),
    { missing: ["project.zip (0/1)"], unexpected: [] },
  );
  assert.deepEqual(
    matchExactComposerAttachmentRequirements(expected, ["project.zip", "project.zip"]),
    { missing: [], unexpected: ["project.zip (2/1)"] },
  );
  assert.deepEqual(
    matchExactComposerAttachmentRequirements(expected, ["project.zip", "stale.zip"]),
    { missing: [], unexpected: ["stale.zip"] },
  );
  assert.deepEqual(
    matchExactComposerAttachmentRequirements([], ["stale.zip"]),
    { missing: [], unexpected: ["stale.zip"] },
  );
});

test("local upload matching binds ChatGPT duplicate suffixes to this upload delta", () => {
  const expected = [
    "MANIFEST.md",
    "00-implement.md",
    "01-git-tracked-project.zip",
    "rust-toolchain-x86_64-linux-1.96.0.zip",
  ];
  const matched = matchNewlyUploadedComposerAttachments(expected, [], [
    "Remove file 1: MANIFEST(40).md",
    "Remove file 2: 00-implement(21).md",
    "Remove file 3: 01-git-tracked-project(17).zip",
    "Remove file 4: rust-toolchain-x86_64-linux-1.96.0(9).zip",
  ]);
  assert.deepEqual(matched, {
    bindings: [
      { expectedName: "MANIFEST.md", actualName: "MANIFEST(40).md" },
      { expectedName: "00-implement.md", actualName: "00-implement(21).md" },
      { expectedName: "01-git-tracked-project.zip", actualName: "01-git-tracked-project(17).zip" },
      {
        expectedName: "rust-toolchain-x86_64-linux-1.96.0.zip",
        actualName: "rust-toolchain-x86_64-linux-1.96.0(9).zip",
      },
    ],
    requirements: [
      { name: "MANIFEST(40).md", minimumCount: 1 },
      { name: "00-implement(21).md", minimumCount: 1 },
      { name: "01-git-tracked-project(17).zip", minimumCount: 1 },
      { name: "rust-toolchain-x86_64-linux-1.96.0(9).zip", minimumCount: 1 },
    ],
    visible: expected,
    missing: [],
  });
});

test("local upload matching rejects stale and malformed duplicate suffix chips", () => {
  const prior = ["Remove file 1: project(7).zip"];
  assert.deepEqual(
    matchNewlyUploadedComposerAttachments(
      ["project.zip"],
      prior,
      [...prior, "Remove file 2: project(8).zip"],
    ),
    {
      bindings: [{ expectedName: "project.zip", actualName: "project(8).zip" }],
      requirements: [{ name: "project(8).zip", minimumCount: 1 }],
      visible: ["project.zip"],
      missing: [],
    },
  );
  assert.deepEqual(
    matchNewlyUploadedComposerAttachments(["project.zip"], prior, prior).missing,
    ["project.zip"],
  );
  for (const malformed of [
    "project(0).zip",
    "project(final).zip",
    "prefix-project(2).zip",
    "project(2).zip.bak",
  ]) {
    assert.deepEqual(
      matchNewlyUploadedComposerAttachments(["project.zip"], [], [`Remove file: ${malformed}`]).missing,
      ["project.zip"],
    );
  }
});

test("local upload matching preserves a basename multiset and absolute count requirements", () => {
  const prior = ["Remove file 1: same.zip"];
  const current = [...prior, "Remove file 2: same.zip"];
  assert.deepEqual(
    matchNewlyUploadedComposerAttachments(["same.zip"], prior, current).requirements,
    [{ name: "same.zip", minimumCount: 2 }],
  );
  assert.deepEqual(
    mergeComposerAttachmentRequirements([
      { name: "same.zip", minimumCount: 1 },
      { name: "same.zip", minimumCount: 2 },
    ]),
    [{ name: "same.zip", minimumCount: 2 }],
  );
});

test("saved-file chip matching ignores layout lines without accepting near filenames", () => {
  const filename = "rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip";
  const mention = `@${filename}`;
  const wrapped = filename
    .replace("x86_64-linux", "x86_64-\nlinux")
    .replace(".zip", "\n.zip");
  const exact = matchComposerAttachmentNames([filename], [`${wrapped}\nRemove file`]);
  assert.deepEqual(exact, { visible: [filename], missing: [] });
  assert.equal(savedFileSelectionIsActive("", filename, exact), true);
  assert.equal(savedFileSelectionIsActive(mention, filename, exact), false);
  assert.equal(savedFileSelectionIsActive("leftover", filename, exact), false);

  assert.deepEqual(
    matchComposerAttachmentNames([filename], [`prefix${wrapped}\nRemove file`]),
    { visible: [], missing: [filename] },
  );
  assert.deepEqual(
    matchComposerAttachmentNames([filename], [`${wrapped}.bak\nRemove file`]),
    { visible: [], missing: [filename] },
  );
  assert.deepEqual(
    matchComposerAttachmentNames([filename], [wrapped.replace("cargo-nextest", "cargo-nextext")]),
    { visible: [], missing: [filename] },
  );
  assert.deepEqual(
    matchComposerAttachmentNames(["report final.pdf"], ["report\nfinal.pdf\nRemove file"]),
    { visible: [], missing: ["report final.pdf"] },
  );
});

test("Recent identity accepts only the fresh current URL", () => {
  const oldUrl = "https://chatgpt.com/c/old";
  const newUrl = "https://chatgpt.com/c/new";
  const sessions = [
    { title: "duplicate title", href: oldUrl },
    { title: "duplicate title", href: newUrl },
  ];
  const before = new Set([oldUrl]);
  assert.deepEqual(newestSessionNotIn(sessions, before), sessions[1]);
  assert.equal(freshSessionForCurrentUrl(sessions, before, oldUrl), undefined);
  assert.deepEqual(freshSessionForCurrentUrl(sessions, before, newUrl), sessions[1]);
  assert.equal(freshSessionForCurrentUrl(sessions, before, undefined), undefined);
});

test("reused follow-up identity accepts the unchanged known parent URL and exact new turn", () => {
  const parent = "https://chatgpt.com/c/root";
  const prompt = "Continue from the previous review and inspect the race.";
  assert.equal(
    knownParentConversationMatchesSubmittedTurn(parent, parent, prompt, prompt),
    true,
  );
  assert.equal(
    knownParentConversationMatchesSubmittedTurn(
      "https://chatgpt.com/c/other",
      parent,
      prompt,
      prompt,
    ),
    false,
  );
  assert.equal(
    knownParentConversationMatchesSubmittedTurn(parent, parent, prompt, "different follow-up"),
    false,
  );
  assert.equal(reusedConversationTurnCountsAreExact(3, 4, 3, 4), true);
  assert.equal(reusedConversationTurnCountsAreExact(3, 5, 3, 4), false);
  assert.equal(reusedConversationTurnCountsAreExact(3, 4, 3, 5), false);
});

test("Atlas mini identity binds a fresh Recent candidate to the exact submitted user turn", () => {
  const submitted = "# Review\n\nInspect commit abc123 and report findings.";
  assert.equal(
    submittedPromptMatchesUserTurn(
      submitted,
      "# Review\nInspect commit abc123 and report findings.",
    ),
    true,
  );
  assert.equal(
    submittedPromptMatchesUserTurn(
      submitted,
      `project.zip\n${submitted}`,
    ),
    true,
    "attachment labels may be separate visible lines around the prompt",
  );
  assert.equal(
    submittedPromptMatchesUserTurn(
      submitted,
      "# Review\nInspect a different concurrent repository.",
    ),
    false,
  );
  assert.equal(
    submittedPromptMatchesUserTurn(
      submitted,
      `unrelated prefix ${submitted} unrelated suffix`,
    ),
    false,
    "a prompt-shaped substring inside another message is not a turn identity",
  );

  const before = new Set(["https://chatgpt.com/c/old"]);
  const concurrent = [
    { title: "other session", href: "https://chatgpt.com/c/concurrent" },
    { title: "our session", href: "https://chatgpt.com/c/submitted" },
  ];
  const userTurns = new Map([
    [concurrent[0].href, "a different concurrent prompt"],
    [concurrent[1].href, submitted],
  ]);
  const bound = concurrent.find((candidate) =>
    freshRecentSessionMatchesSubmittedTurn(
      candidate,
      before,
      submitted,
      userTurns.get(candidate.href) ?? "",
    )
  );
  assert.deepEqual(bound, concurrent[1], "Recent ordering alone cannot select another session");
  assert.equal(
    freshRecentSessionMatchesSubmittedTurn(
      concurrent[0],
      before,
      submitted,
      submitted,
      "message-ours",
      "message-concurrent",
    ),
    false,
    "matching rendered text cannot override a mismatched submitted message id",
  );
  assert.equal(
    freshRecentSessionMatchesSubmittedTurn(
      concurrent[1],
      before,
      submitted,
      "rendering may differ",
      "message-ours",
      "message-ours",
    ),
    true,
  );
});

test("macOS clipboard commands force UTF-8 even under a launchd-style environment", () => {
  const env = utf8ClipboardEnvironment({ PATH: "/usr/bin:/bin", LANG: "C", LC_ALL: "C" });
  assert.equal(env.PATH, "/usr/bin:/bin");
  assert.equal(env.LANG, "en_US.UTF-8");
  assert.equal(env.LC_CTYPE, "en_US.UTF-8");
  assert.equal(env.LC_ALL, "en_US.UTF-8");
  assert.equal(SYSTEM_CLIPBOARD_TIMEOUT_MS, 5_000);
});

test("clearComposerDraft removes persisted connector pills and stale text", async () => {
  let pills = 3;
  let caretAfterPill = false;
  let text = "stale draft";
  let textSelected = false;
  const keyPresses: string[] = [];
  const pillLocator = {
    count: async () => pills,
    first: () => ({
      evaluate: async () => {
        caretAfterPill = true;
      },
    }),
  };
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    locator: (selector: string) => selector.includes("data-inline-selection-pill")
      ? pillLocator
      : { count: async () => 0 },
    evaluate: async () => undefined,
    innerText: async () => text,
    fill: async () => {
      text = "";
    },
  };
  const page = {
    locator: () => ({ first: () => composer }),
    keyboard: {
      press: async (key: string) => {
        keyPresses.push(key);
        if (key === "Backspace" && caretAfterPill && pills > 0) {
          pills -= 1;
          caretAfterPill = false;
        } else if (key === "ControlOrMeta+A") {
          textSelected = true;
        } else if (key === "Backspace" && textSelected) {
          text = "";
          textSelected = false;
        }
      },
    },
  };

  await clearComposerDraft(page);

  assert.equal(pills, 0);
  assert.equal(text, "");
  assert.equal(keyPresses.filter((key) => key === "Backspace").length, 3);
  assert.equal(keyPresses.filter((key) => key === "ControlOrMeta+A").length, 0);
});

test("clearComposerDraft falls back to an editor-scoped selection", async () => {
  let text = "stale draft";
  let evaluateCalls = 0;
  let editorRangeSelected = false;
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    locator: () => ({ count: async () => 0 }),
    innerText: async () => text,
    evaluate: async () => {
      evaluateCalls += 1;
      if (evaluateCalls >= 2) editorRangeSelected = true;
    },
  };
  const page = {
    locator: () => ({ first: () => composer }),
    keyboard: {
      press: async (key: string) => {
        if (key === "Backspace" && editorRangeSelected) text = "";
      },
    },
  };

  await clearComposerDraft(page);

  assert.equal(text, "");
  assert.ok(evaluateCalls >= 2);
});

test("clearComposerDraft accepts the Atlas native editor transaction fallback", async () => {
  let text = "stale draft";
  let evaluateCalls = 0;
  let keyPresses = 0;
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    locator: () => ({ count: async () => 0 }),
    innerText: async () => text,
    evaluate: async () => {
      evaluateCalls += 1;
      text = "";
    },
  };
  const page = {
    locator: () => ({ first: () => composer }),
    keyboard: {
      press: async () => {
        keyPresses += 1;
      },
    },
  };

  await clearComposerDraft(page);

  assert.equal(text, "");
  assert.equal(evaluateCalls, 1);
  assert.equal(keyPresses, 0);
});

test("clearComposerDraft removes local attachments persisted from a prior root tab", async () => {
  let attachmentCount = 2;
  const empty = { count: async () => 0, nth: () => undefined };
  const attachmentControls = {
    count: async () => attachmentCount,
    nth: () => ({
      isVisible: async () => attachmentCount > 0,
      click: async () => {
        attachmentCount -= 1;
      },
    }),
  };
  const composer = {
    count: async () => 1,
    isVisible: async () => true,
    locator: () => empty,
    innerText: async () => "",
    fill: async () => undefined,
  };
  const scope = {
    count: async () => 1,
    isVisible: async () => true,
    locator: (selector: string) => selector.includes("Remove file")
      ? attachmentControls
      : empty,
  };
  const page = {
    locator: (selector: string) => ({
      first: () => selector.startsWith("form:") || selector.includes("unified-composer")
        ? scope
        : composer,
    }),
    keyboard: { press: async () => undefined },
  };

  await clearComposerDraft(page);

  assert.equal(attachmentCount, 0);
});

test("clearComposerDraft fails typed and pre-submit when no visible composer exists", async () => {
  const page = {
    locator: () => ({
      first: () => ({
        count: async () => 0,
        isVisible: async () => false,
      }),
    }),
  };

  await assert.rejects(
    clearComposerDraft(page),
    (error: unknown) => error instanceof RunnerError
      && error.kind === "composer-input-failed"
      && error.phase === "composer"
      && error.submitted === false,
  );
});

const CEILING = 600_000;

test("classifyComposerWait: Send re-enabled -> ready (stop waiting, submit can fire)", () => {
  assert.equal(
    classifyComposerWait({ sendReady: true, uploadError: "", elapsedMs: 1_000, ceilingMs: CEILING }),
    "ready",
  );
  // ready wins even if the ceiling has elapsed
  assert.equal(
    classifyComposerWait({ sendReady: true, uploadError: "", elapsedMs: CEILING + 1, ceilingMs: CEILING }),
    "ready",
  );
});

test("classifyComposerWait: upload error -> failed (fail fast, don't burn the ceiling)", () => {
  assert.equal(
    classifyComposerWait({ sendReady: false, uploadError: "Upload failed: too large", elapsedMs: 5_000, ceilingMs: CEILING }),
    "failed",
  );
});

test("classifyComposerWait: still processing, no error, under ceiling -> wait (the key fix)", () => {
  // This is exactly the case that used to fail at the fixed 180s window: a slow/contended
  // upload still in flight. We must keep waiting, not abandon it.
  assert.equal(
    classifyComposerWait({ sendReady: false, uploadError: "", elapsedMs: 182_000, ceilingMs: CEILING }),
    "wait",
  );
  assert.equal(
    classifyComposerWait({ sendReady: false, uploadError: null, elapsedMs: 1_000, ceilingMs: CEILING }),
    "wait",
  );
});

test("classifyComposerWait: ceiling reached without ready/error -> timed-out (fail-closed backstop)", () => {
  assert.equal(
    classifyComposerWait({ sendReady: false, uploadError: "", elapsedMs: CEILING, ceilingMs: CEILING }),
    "timed-out",
  );
});

test("classifyComposerWait: error takes priority over a reached ceiling", () => {
  assert.equal(
    classifyComposerWait({ sendReady: false, uploadError: "Upload failed", elapsedMs: CEILING + 5_000, ceilingMs: CEILING }),
    "failed",
  );
});

test("post-upload readiness timeout fails before any submit action", async () => {
  const empty = {
    count: async () => 0,
    first: function () {
      return this;
    },
    nth: function () {
      return this;
    },
    isVisible: async () => false,
  };
  const page = {
    evaluate: async () => false,
    locator: () => empty,
  };
  const outDir = await mkdtemp(join(tmpdir(), "webai-upload-ready-timeout-"));
  try {
    await assert.rejects(
      waitForComposerSendReady(page, outDir, 9222, new Set(), 20),
      (error: unknown) => error instanceof RunnerError
        && error.kind === "upload-timeout"
        && error.submitted === false,
    );
  } finally {
    await rm(outDir, { recursive: true, force: true });
  }
});

type SubmitSnapshot = {
  assistant_after_count?: number;
  has_stop?: boolean;
  generating_signal?: boolean;
  send_ready?: boolean;
  composer_text?: string;
};

function fakeSnapshotPage(snapshot: SubmitSnapshot): any {
  return {
    evaluate: async () => ({
      assistant_after_count: 0,
      has_stop: false,
      generating_signal: false,
      send_ready: false,
      composer_text: "",
      ...snapshot,
    }),
  };
}

test("waitForSubmitAccepted rejects disabled-send hung snapshot with prompt still in composer", async () => {
  const prompt = "fix the runner";
  const accepted = await waitForSubmitAccepted(
    fakeSnapshotPage({ send_ready: false, composer_text: prompt }),
    0,
    prompt,
    { timeoutMs: 20, pollIntervalMs: 1 },
  );

  assert.equal(accepted, false);
});

test("waitForSubmitAccepted rejects empty-composer rerender without positive in-flight signal", async () => {
  const accepted = await waitForSubmitAccepted(
    fakeSnapshotPage({ send_ready: false, composer_text: "" }),
    0,
    "fix the runner",
    { timeoutMs: 20, pollIntervalMs: 1 },
  );

  assert.equal(accepted, false);
});

test("waitForSubmitAccepted accepts genuine in-flight stop signal", async () => {
  const accepted = await waitForSubmitAccepted(
    fakeSnapshotPage({ has_stop: true, generating_signal: true, send_ready: false, composer_text: "" }),
    0,
    "fix the runner",
    { timeoutMs: 20, pollIntervalMs: 1 },
  );

  assert.equal(accepted, true);
});
