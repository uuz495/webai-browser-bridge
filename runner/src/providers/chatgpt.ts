import { mkdir, readFile, rm, stat, writeFile } from "node:fs/promises";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { basename, join, resolve } from "node:path";
import { performance } from "node:perf_hooks";
import process from "node:process";
import { domIndicatesAnswerComplete, effectiveGenerationState, decideThinkingStallAction, looksLikePureError } from "../answer.ts";
import { startBusyMarker, type BusyMarker } from "../browser-busy.ts";
import { appendWarning, writeJsonAtomic, writeOpenedTab, writeReply, writeStatus } from "../contract.ts";
import {
  activateTabById,
  buildCkptUrl,
  cdpTabs,
  closeOwnedTabByNonce,
  isTemporaryChatUrl,
  makeCookieTrimCdp,
  newCkptNonce,
  ownerSessionId,
  pageTargetId,
  type AttachedPage,
  type CdpTab,
} from "../cdp.ts";
import {
  BrowserBackendRouter,
  buildBrowserBackendOrder,
  browserBundleIdForCdpPort,
  type BrowserBackend,
  type BrowserBackendEvents,
} from "../browser-backends.ts";
export {
  browserBundleIdFromProcessCommand,
  browserCommandMatchesSecretExemptProfile,
  selectSecretExemptProfile,
} from "../browser-backends.ts";
import { trimChatgptCookies, DEFAULT_COOKIE_TRIM_THRESHOLD_BYTES } from "../cookies.ts";
import { DownloadCaptureSession, saveDownloads } from "../download.ts";
import { verifyDownload, type DownloadManifestEntry } from "../gate.ts";
import { runHammerspoonLua } from "../hammerspoon.ts";
import { compileModelRegex, ensureModel, ensurePrimaryModel, loadModelPolicy } from "../model.ts";
import { prepareUploadBundle, type PrepareUploadBundleResult } from "../upload.ts";
import { describeResultObjects } from "../result-objects.ts";
import {
  ASSISTANT_MESSAGE_SELECTOR,
  ATTACH_BUTTON_SELECTORS as ATTACH_BUTTON_SELECTORS_REGISTRY,
  COMPOSER_SELECTORS as COMPOSER_SELECTORS_REGISTRY,
  FILE_INPUT_SELECTOR,
  SEND_BUTTON_SELECTORS as SEND_BUTTON_SELECTORS_REGISTRY,
} from "../selectors.ts";
// NOTE: PASSWORD_INPUT_SELECTOR is intentionally NOT imported — the password selector lives inline
// inside a page.evaluate() browser closure (see `// MIRROR: selectors.ts#PASSWORD_INPUT_SELECTOR`),
// which cannot import module bindings. Importing it here would be an unused import.
import {
  asBoolean,
  asPositiveInteger,
  RunnerError,
  type ChatGptResultRole,
  type ChatGptActivityRequirement,
  type ChatGptTask,
  type ChatGptTaskIntent,
  type BrowserSecretScanProfile,
  type OpenedTabRecord,
  type OpenedTabWriteRecord,
} from "../types.ts";

const DEFAULT_CHATGPT_URL = "https://chatgpt.com/";
const DEFAULT_CDP_PORT = 9222;
const DEFAULT_CLOSE_DELAY_SECONDS = 3600;
const DEFAULT_TIMEOUT_MINUTES = 120;
const DEFAULT_THINK_STALL_SECONDS = 1800;
const DEFAULT_MAX_MODEL_RETRIES = 5;
const DEFAULT_RETRY_MIN_RESUBMIT_SECONDS = 600;
const NATIVE_PASTE_LOCK_DIR = "/tmp/webai-native-paste.lock";
const NATIVE_PASTE_LOCK_TIMEOUT_MS = 20_000;
const NATIVE_PASTE_LOCK_STALE_MS = 120_000;
const STABLE_POLLS_REQUIRED = 3;
const PAGE_EVALUATE_TIMEOUT_MS = 2500;
const DOWNLOAD_POLL_TIMEOUT_MS = 3000;
const SUBMIT_SIGNAL_TIMEOUT_MS = 5000;
const RESOURCE_CLEANUP_TIMEOUT_MS = 5_000;
export const SYSTEM_CLIPBOARD_TIMEOUT_MS = 5_000;
export const PROMPT_PASTE_TO_SEND_DELAY_MS = 5_000;
export const MAX_INLINE_PROMPT_BYTES = 4 * 1024;
const ATTACHMENT_POST_EDIT_SETTLE_MS = 1_000;
const FULL_PROMPT_ATTACHMENT_NAME = "00-implement.md";
const SAVED_FILE_CANDIDATE_TIMEOUT_MS = 10_000;
const SAVED_FILE_ACTIVATION_TIMEOUT_MS = 5_000;
const SAVED_FILE_DIAGNOSTIC_TIMEOUT_MS = 1_000;
const EVALUATE_RETRY_ATTEMPTS = 2;
const EVALUATE_RETRY_DELAY_MS = 400;
// Absolute hard ceiling for waiting on the Send button to re-enable after an upload's
// filename chip appears (attachment still processing server-side). The wait is now
// PROGRESS-AWARE (see waitForComposerSendReady + classifyComposerWait): it keeps waiting
// as long as no upload error is shown, and returns the instant Send re-enables — this
// ceiling is only the worst-case backstop against a permanently-stuck composer.
// History: 60s -> 180s (2026-06-22) covered ~61s multi-file uploads but a fixed window is
// always wrong for some attachment size, and under concurrent-run browser contention even
// small uploads kept the Send button disabled >180s -> "proceeded anyway" -> doomed submit
// -> submit-failed retries (BUG-1 family). 180s -> 600s + progress-aware logic (2026-06-22):
// wait while the upload is still progressing / no error, bounded only by this generous cap.
const UPLOAD_SEND_READY_TIMEOUT_MS = 600_000;
const TRANSIENT_BROWSER_ERROR_RE = /execution context was destroyed|because of a navigation|target closed|target page, context or browser has been closed|frame was detached/i;
const CLOSED_BROWSER_TARGET_ERROR_RE = /target closed|target page, context or browser has been closed/i;

// Selector strings live in ../selectors.ts (single drift point). Aliased here so
// the rest of this module keeps using its original local names. NOTE: selectors
// used inside page.evaluate() closures below cannot reference these (the closure
// runs in the browser); those keep INLINE literals marked `// MIRROR: selectors.ts#...`.
const COMPOSER_SELECTORS = COMPOSER_SELECTORS_REGISTRY;
const SEND_BUTTON_SELECTORS = SEND_BUTTON_SELECTORS_REGISTRY;
const ATTACH_BUTTON_SELECTORS = ATTACH_BUTTON_SELECTORS_REGISTRY;

interface RunConfig {
  browserRouter: BrowserBackendRouter;
  browser: BrowserBackend;
  timeoutMinutes: number;
  thinkStallSeconds: number;
  closeDelaySeconds: number;
  keepOpen: boolean;
  baseUrl: string;
  maxModelRetries: number;
  retryMinResubmitSeconds: number;
  modelAttempt: number;
  modelMaxAttempts: number;
  retryMode?: string;
  miniRetryReconstructable: boolean;
  globalSubmitMarker?: string;
  modelRegex?: string;
  modelProfile: string;
  resultRole: ChatGptResultRole;
  activityRequirement: ChatGptActivityRequirement;
  gateBin?: string;
  zipAttachments: boolean;
  allowLargeUpload: boolean;
  allowBinaryUpload: boolean;
  allowSecretLikeUpload: boolean;
  secretDetectionEnabled: boolean;
  secretScanExemptProfiles: BrowserSecretScanProfile[];
  secretScanExempt: boolean;
  allowBrowserScopeDownloads: boolean;
  downloadsDir?: string;
  ownerSessionId: string;
  intent: ChatGptTaskIntent;
  cookieTrimEnabled: boolean;
  cookieTrimThresholdBytes: number;
  // Stage M (multi-turn follow-up). New parents carry a browser-instance + target-id binding because
  // ChatGPT may remove the discovery nonce while navigating to the canonical conversation URL.
  // Legacy parents can still fall back to nonce lookup when the URL retains it.
  reuseTabNonce?: string;
  reuseTabId?: string;
  reuseBrowserInstanceId?: string;
  parentTaskId?: string;
  parentConversationUrl?: string;
  parentConversationTitle?: string;
}

interface ModelAttemptOutcome {
  attempt: number;
  openedRecord: OpenedTabRecord;
  attached: AttachedPage;
  busyMarker?: BusyMarker;
  modelText: string;
  answer: string;
  elapsedS: number;
  activity: ProActivityVerification;
  captureSession?: DownloadCaptureSession;
  conversationUrl?: string;
  conversationTitle?: string;
  submittedAtEpochMs: number;
  beforeAssistantCount: number;
  assistantTurnId?: string;
  cleanupComplete?: boolean;
}

export interface ProActivityVerification {
  verified: boolean;
  label?: string;
  panelText?: string;
  reason: string;
}

export function connectorIntermediateActivity(): ProActivityVerification {
  return {
    verified: false,
    label: "connector-intermediate",
    reason: "Connector intermediate results are not eligible for Pro Activity verification.",
  };
}

interface ConversationIdentity {
  title: string;
  url: string;
  binding:
    | "current_url_and_fresh_recent"
    | "fresh_recent_and_message_id"
    | "fresh_recent_and_exact_user_turn"
    | "known_parent_url_and_exact_user_turn";
}

interface SubmittedUserTurnEvidence {
  messageId?: string;
  text: string;
}

interface KnownParentConversation {
  url: string;
  title: string;
}

export interface SavedFileMentionPreparation {
  prompt: string;
  mention?: string;
  filename?: string;
}

export interface PromptDeliveryPlan {
  composerPrompt: string;
  fullPromptBytes: number;
  mode: "inline" | "markdown-attachment";
}

export interface ResolvedPromptDelivery extends PromptDeliveryPlan {
  authoritativeAttachmentName?: string;
}

export interface RecentSession {
  title: string;
  href: string;
}

const RECENT_NAV_SELECTOR = 'nav[aria-label="Chat history"]';
const COMPOSER_SCOPE_SELECTORS = [
  "form:has(#prompt-textarea)",
  "form:has(textarea[data-testid='prompt-textarea'])",
  "[data-type='unified-composer']",
  "[data-testid='composer']",
];
const COMPOSER_ATTACHMENT_REMOVE_SELECTOR = [
  "button[aria-label*='Remove file']",
  "button[aria-label*='Remove attachment']",
].join(", ");
const COMPOSER_ATTACHMENT_ROOT_SELECTOR = [
  "[data-testid='file-thumbnail']",
  "[data-testid*='attachment']:has(button[aria-label*='Remove file'])",
  "[data-testid*='attachment']:has(button[aria-label*='Remove attachment'])",
].join(", ");
const SAVED_FILE_INLINE_PILL_SELECTOR =
  "[data-inline-selection-pill][data-symbol='documentReference'][data-keyword]";
const COMPOSER_ATTACHMENT_SELECTOR = [
  COMPOSER_ATTACHMENT_REMOVE_SELECTOR,
  COMPOSER_ATTACHMENT_ROOT_SELECTOR,
].join(", ");
const UPLOAD_ERROR_SURFACE_SELECTOR = [
  "[role='alert']",
  "[data-testid*='toast']",
  "[data-sonner-toast]",
].join(", ");

interface PartialAttemptResources {
  openedRecord?: OpenedTabWriteRecord;
  attached?: AttachedPage;
  busyMarker?: BusyMarker;
  captureSession?: DownloadCaptureSession;
  cleanupComplete?: boolean;
}

interface EvaluateResilientOptions<T> {
  fallback: T;
  timeoutMs?: number;
  retries?: number;
  retryDelayMs?: number;
  outDir?: string;
  cdpPort?: number;
  phase?: string;
}

interface EvaluateDiagnosticsOptions {
  outDir?: string;
  cdpPort?: number;
  phase?: string;
}

interface SubmitAcceptanceOptions extends EvaluateDiagnosticsOptions {
  timeoutMs?: number;
  pollIntervalMs?: number;
}

interface ClipboardAdapter {
  readText?: () => string | undefined | Promise<string | undefined>;
  writeText: (text: string) => void | Promise<void>;
}

interface SubmitPromptOptions extends SubmitAcceptanceOptions {
  pasteToSendDelayMs?: number;
  clipboard?: ClipboardAdapter;
  requiredConnectors?: readonly string[];
  requiredAttachmentNames?: readonly string[];
  requiredAttachments?: readonly ComposerAttachmentRequirement[];
  nativePaste?: (page: any, cdpPort?: number) => void | Promise<void>;
  deferNativePasteFinish?: boolean;
  atomicSubmit?: (
    page: any,
    prompt: string,
    requiredConnectors: readonly string[],
    requiredAttachments: readonly ComposerAttachmentRequirement[],
  ) => Promise<AtomicChatGptSubmitResult>;
}

interface ClipboardPasteResult {
  pasted: boolean;
  finish?: () => Promise<void>;
}

export interface SavedFileActivationTiming {
  candidateTimeoutMs?: number;
  activationTimeoutMs?: number;
  diagnosticTimeoutMs?: number;
}

export interface ComposerAttachmentRequirement {
  name: string;
  minimumCount: number;
}

export interface UploadedAttachmentBinding {
  expectedName: string;
  actualName: string;
}

export interface UploadedAttachmentMatch {
  bindings: UploadedAttachmentBinding[];
  requirements: ComposerAttachmentRequirement[];
  visible: string[];
  missing: string[];
}

export interface ExactComposerAttachmentMatch {
  missing: string[];
  unexpected: string[];
}

interface ConnectorPreparation {
  prompt: string;
  required: string[];
  activatedByMenu: boolean;
}

export type SendClickStatus = "clicked" | "disabled" | "absent";

export interface SendClickResult {
  status: SendClickStatus;
  selector?: string;
  method?: "pointer" | "dom";
}

export type AtomicChatGptSubmitStatus =
  | "clicked"
  | "composer-absent"
  | "composer-ambiguous"
  | "prompt-mismatch"
  | "connector-mismatch"
  | "attachment-mismatch"
  | "generation-active"
  | "send-disabled"
  | "send-absent"
  | "send-ambiguous";

export interface AtomicChatGptSubmitResult {
  status: AtomicChatGptSubmitStatus;
  detail?: string;
}

export async function runChatGptTask(task: ChatGptTask, outDir: string): Promise<void> {
  if (task.provider !== "chatgpt") {
    throw new RunnerError("bad-task", `unsupported provider for ChatGPT runner: ${String(task.provider)}`);
  }
  if (typeof task.prompt !== "string" || task.prompt.trim() === "") {
    throw new RunnerError("bad-task", "task prompt must be a non-empty string");
  }

  const config = readRunConfig(task);
  validateModelRegex(config.modelRegex, config.modelProfile);
  const attachmentPaths = readAttachmentPaths(task);
  const attachmentProvenance = readAttachmentProvenance(task, attachmentPaths.length);
  const savedFileBasename = readSavedFileBasename(task);
  const savedFileFallbackAttachment = readSavedFileFallbackAttachment(task);
  if (savedFileFallbackAttachment) {
    if (
      !savedFileBasename
      || !savedFileFallbackMatchesMention(task.prompt, savedFileFallbackAttachment, savedFileBasename)
    ) {
      throw new RunnerError(
        "bad-task",
        "saved_file_fallback_attachment must exactly match the daemon-issued saved_file_basename and prompt mention",
      );
    }
  }
  if (savedFileBasename && !splitSavedRustToolchainMention(task.prompt, savedFileBasename).mention) {
    throw new RunnerError(
      "bad-task",
      "saved_file_basename must have one exact matching @ mention on the prompt's first line",
    );
  }

  await writeStatus(outDir, "starting", {
    keep_open: config.keepOpen,
    attempt: config.modelAttempt,
    max_attempts: config.modelMaxAttempts,
  });
  const selectedBrowser = await config.browserRouter.selectInitial(browserBackendEvents(outDir));
  if (!selectedBrowser) {
    const attempted = config.browserRouter.ordered
      .map((backend) => `${backend.id}@127.0.0.1:${backend.cdpPort}`)
      .join(", ");
    throw new RunnerError("cdp-unavailable", `No configured browser backend became ready: ${attempted}`);
  }
  config.browser = selectedBrowser;
  await configureBrowserSecretPolicy(config, outDir);

  let outcome: ModelAttemptOutcome | undefined;
  for (let preSubmitAttempt = 1; preSubmitAttempt <= config.maxModelRetries; preSubmitAttempt += 1) {
    try {
      outcome = await runSingleModelAttempt(
        task,
        outDir,
        config,
        config.modelAttempt,
        attachmentPaths,
        attachmentProvenance,
        savedFileBasename,
        savedFileFallbackAttachment,
      );
      break;
    } catch (err) {
      logPhase("error", {
        phase: "attempt",
        attempt: config.modelAttempt,
        pre_submit_attempt: preSubmitAttempt,
        error: errorMessage(err),
      });
      if (isClosedBrowserTargetError(err)) {
        throw new RunnerError(
          "tab-closed",
          "The owned ChatGPT tab was closed while the runner was using it; stopping without opening another attempt.",
        );
      }
      if (await switchToFallbackBrowser(err, config, outDir)) {
        await writeStatus(outDir, "attempt-error-retry", {
          attempt: config.modelAttempt,
          max_attempts: config.modelMaxAttempts,
          error: errorMessage(err),
          message: `Browser pre-submit automation failed; retrying on ${config.browser.id} CDP ${config.browser.cdpPort}`,
          keep_open: config.keepOpen,
        });
        continue;
      }
      if (
        !(err instanceof RunnerError)
        || err.submitted
        || !isRetryableAttemptError(err)
      ) {
        throw err;
      }
      if (preSubmitAttempt < config.maxModelRetries) {
        const message = errorMessage(err);
        await appendWarning(outDir, "attempt-error-retry", message);
        await writeStatus(outDir, "attempt-error-retry", {
          attempt: config.modelAttempt,
          max_attempts: config.modelMaxAttempts,
          error: message,
          message,
          keep_open: config.keepOpen,
        });
        continue;
      }
      throw err;
    }
  }

  if (!outcome) {
    throw new RunnerError("attempt-failed", "ChatGPT attempt ended without an outcome");
  }

  try {
    if (config.activityRequirement === "not-required") {
      const activity = connectorIntermediateActivity();
      outcome.activity = activity;
      await writeJsonAtomic(join(resolve(outDir), "activity-verification.json"), {
        ...activity,
        result_role: config.resultRole,
        cdp_port: config.browser.cdpPort,
        assistant_turn_index: outcome.beforeAssistantCount,
        checked_at: new Date().toISOString(),
      });
      await writeAttemptEvidence(outDir, outcome);
      await acceptAttempt(
        outDir,
        outcome,
        config,
        "accepted as an authorized connector intermediate result without Pro provenance",
      );
      return;
    }

    const activity = await verifyProActivity(
      outcome.attached.page,
      outDir,
      config.browser.cdpPort,
      outcome.beforeAssistantCount,
    );
    outcome.activity = activity;
    await writeAttemptEvidence(outDir, outcome);

    if (activity.verified) {
      await acceptAttempt(outDir, outcome, config, "accepted by Activity Pro thinking verification");
      return;
    }

    await appendWarning(outDir, "pro-activity-reject", activity.reason);
    await closeAttemptResources(outDir, outcome.openedRecord.cdp_port, outcome, true);

    // Research outputs are evidence-bearing final answers.  They must never be
    // reconstructed through the generic Atlas-mini retry, because that loses
    // the originally selected Chrome-account affinity and would turn a known
    // non-Pro response into an apparently fresh research result.
    if (config.intent === "investigate") {
      await terminalReject(outDir, activity.reason, false);
    }

    if (config.modelAttempt < config.modelMaxAttempts && config.miniRetryReconstructable) {
      const notBefore = new Date(
        Date.now() + config.retryMinResubmitSeconds * 1000 + 10_000,
      ).toISOString();
      await writeJsonAtomic(join(resolve(outDir), "resubmit-not-before.json"), {
        submitted_at: new Date(outcome.submittedAtEpochMs).toISOString(),
        not_before: notBefore,
        minimum_seconds: config.retryMinResubmitSeconds,
        retry_mode: "atlas_mini",
        next_model_attempt: config.modelAttempt + 1,
        cleanup_complete: true,
      });
      await writeStatus(outDir, "deferred", {
        attempt: config.modelAttempt,
        max_attempts: config.modelMaxAttempts,
        model: outcome.modelText,
        verdict: "reject",
        reason: activity.reason,
        error: activity.reason,
        message: activity.reason,
        elapsed_s: outcome.elapsedS,
        opened_tab_id: outcome.openedRecord.id,
        keep_open: false,
        conversation_url: outcome.conversationUrl,
        conversation_title: outcome.conversationTitle,
        not_before: notBefore,
        retry_mode: "atlas_mini",
        next_model_attempt: config.modelAttempt + 1,
        cleanup_complete: true,
      });
      return;
    }

    const reason = config.miniRetryReconstructable
      ? `${activity.reason} Model provenance failed after ${config.modelMaxAttempts} actual submissions.`
      : `${activity.reason} The turn history depends on prior attachments or shared sandbox state and cannot be reconstructed in Atlas mini.`;
    await terminalReject(outDir, reason, false);
  } catch (err) {
    await closeAttemptResources(outDir, outcome.openedRecord.cdp_port, outcome, !config.keepOpen);
    throw err;
  }
}

export function readRunConfig(task: ChatGptTask): RunConfig {
  const retryMode = typeof task.retry_mode === "string" && task.retry_mode.trim()
    ? task.retry_mode.trim()
    : undefined;
  const atlasMiniRetry = retryMode === "atlas_mini";
  const modelAttempt = asPositiveInteger(task.model_attempt, 1);
  const modelMaxAttempts = Math.min(3, asPositiveInteger(task.model_max_attempts, 3));
  const resultRole = readResultRole(task.result_role);
  const requestedModelProfile = atlasMiniRetry
    ? "chatgpt-pro"
    : typeof task.model_profile === "string" && task.model_profile.trim()
      ? task.model_profile.trim()
      : "chatgpt-pro";
  const activityRequirement = readActivityRequirement(task.activity_requirement, resultRole, requestedModelProfile);
  const primaryCdpPort = atlasMiniRetry ? DEFAULT_CDP_PORT : asPositiveInteger(task.cdp_port, DEFAULT_CDP_PORT);
  const fallbackCdpPort = atlasMiniRetry
    ? undefined
    : typeof task.browser_fallback_cdp_port === "number" && task.browser_fallback_cdp_port > 0
      ? Math.trunc(task.browser_fallback_cdp_port)
      : undefined;
  const fallbackStartCommand = atlasMiniRetry
    ? undefined
    : typeof task.browser_fallback_start_command === "string" && task.browser_fallback_start_command.trim()
      ? task.browser_fallback_start_command.trim()
      : undefined;
  const browserRouter = new BrowserBackendRouter(buildBrowserBackendOrder({
    primaryCdpPort,
    primaryOpenMode: task.browser_open_mode ?? process.env.WEBAI_BROWSER_OPEN_MODE,
    fallbackCdpPort,
    fallbackStartCommand,
    forceAtlasPrimary: atlasMiniRetry,
  }));
  const config: RunConfig = {
    browserRouter,
    browser: browserRouter.current,
    timeoutMinutes: asPositiveInteger(task.timeout_minutes, DEFAULT_TIMEOUT_MINUTES),
    thinkStallSeconds: asPositiveInteger(task.think_stall_seconds, DEFAULT_THINK_STALL_SECONDS),
    closeDelaySeconds: asPositiveInteger(task.close_delay_seconds, DEFAULT_CLOSE_DELAY_SECONDS),
    keepOpen: asBoolean(task.keep_open, false),
    baseUrl: atlasMiniRetry
      ? "https://chatgpt.com/?ref=mini"
      : typeof task.url === "string" && task.url.trim() ? task.url : DEFAULT_CHATGPT_URL,
    maxModelRetries: asPositiveInteger(task.max_model_retries, DEFAULT_MAX_MODEL_RETRIES),
    retryMinResubmitSeconds: Math.max(
      DEFAULT_RETRY_MIN_RESUBMIT_SECONDS,
      asPositiveInteger(task.retry_min_resubmit_seconds, DEFAULT_RETRY_MIN_RESUBMIT_SECONDS),
    ),
    modelAttempt: Math.min(modelAttempt, modelMaxAttempts),
    modelMaxAttempts,
    retryMode,
    miniRetryReconstructable: asBoolean(task.mini_retry_reconstructable, true),
    globalSubmitMarker:
      typeof task.global_submit_marker === "string" && task.global_submit_marker.trim()
        ? resolve(task.global_submit_marker.trim())
        : undefined,
    modelRegex: typeof task.model_regex === "string" && task.model_regex.trim() ? task.model_regex.trim() : undefined,
    modelProfile: requestedModelProfile,
    resultRole,
    activityRequirement,
    gateBin: typeof task.gate_bin === "string" && task.gate_bin.trim() ? task.gate_bin.trim() : undefined,
    zipAttachments: asBoolean(task.zip_attachments, false),
    allowLargeUpload: asBoolean(task.allow_large_upload, false),
    allowBinaryUpload: asBoolean(task.allow_binary_upload, false),
    allowSecretLikeUpload: asBoolean(task.allow_secret_like_upload, false),
    secretDetectionEnabled: asBoolean(task.secret_detection_enabled, false),
    secretScanExemptProfiles: readSecretScanExemptProfiles(task),
    secretScanExempt: false,
    allowBrowserScopeDownloads: asBoolean(task.allow_browser_scope_downloads, false),
    downloadsDir: typeof task.downloads_dir === "string" && task.downloads_dir.trim() ? task.downloads_dir.trim() : undefined,
    ownerSessionId: ownerSessionId(),
    intent: readTaskIntent(task),
    cookieTrimEnabled: asBoolean(task.cookie_trim_enabled, false),
    cookieTrimThresholdBytes: asPositiveInteger(task.cookie_trim_threshold_bytes, DEFAULT_COOKIE_TRIM_THRESHOLD_BYTES),
    reuseTabNonce:
      typeof task.reuse_tab_nonce === "string" && task.reuse_tab_nonce.trim() ? task.reuse_tab_nonce.trim() : undefined,
    reuseTabId:
      typeof task.reuse_tab_id === "string" && task.reuse_tab_id.trim() ? task.reuse_tab_id.trim() : undefined,
    reuseBrowserInstanceId:
      typeof task.reuse_browser_instance_id === "string" && task.reuse_browser_instance_id.trim()
        ? task.reuse_browser_instance_id.trim()
        : undefined,
    parentTaskId: typeof task.parent_task_id === "string" && task.parent_task_id.trim() ? task.parent_task_id.trim() : undefined,
    parentConversationUrl:
      typeof task.parent_conversation_url === "string" && task.parent_conversation_url.trim()
        ? canonicalConversationUrl(task.parent_conversation_url.trim())
        : undefined,
    parentConversationTitle:
      typeof task.parent_conversation_title === "string" && task.parent_conversation_title.trim()
        ? task.parent_conversation_title.trim()
        : undefined,
  };
  if (config.reuseTabNonce && (!config.parentConversationUrl || !config.parentConversationTitle)) {
    throw new RunnerError(
      "bad-task",
      "reused follow-up tasks require a canonical parent_conversation_url and parent_conversation_title",
    );
  }
  if (Boolean(config.reuseTabId) !== Boolean(config.reuseBrowserInstanceId)) {
    throw new RunnerError(
      "bad-task",
      "reused follow-up tasks must provide reuse_tab_id and reuse_browser_instance_id together",
    );
  }
  if ((config.reuseTabId || config.reuseBrowserInstanceId) && !config.reuseTabNonce) {
    throw new RunnerError(
      "bad-task",
      "reused follow-up target identity requires reuse_tab_nonce",
    );
  }
  // Extra High has two legitimate uses: an internal connector-intermediate turn and a
  // root replacement after strict-Pro routing evidence fails.  Only the former needs
  // connector pills; a root investigate carries its own snapshot and must remain
  // connector-free.
  const connectorIntermediate = config.resultRole === "connector-intermediate";
  if (connectorIntermediate && config.modelProfile !== "chatgpt-thinking-max") {
    throw new RunnerError(
      "bad-task",
      "result_role=connector-intermediate requires chatgpt-thinking-max",
    );
  }
  const ordinaryChat = config.modelProfile === "chatgpt-chat";
  const xhighFinal = config.modelProfile === "chatgpt-thinking-max" && !connectorIntermediate;
  const validActivityContract = connectorIntermediate
    ? config.activityRequirement === "not-required"
    : ordinaryChat
      ? config.activityRequirement === "not-required"
      : xhighFinal
        ? config.activityRequirement === "thinking-evidence"
        : config.activityRequirement === "pro-thinking";
  if (!validActivityContract) {
    throw new RunnerError(
      "bad-task",
      "result_role=final requires not-required for ordinary Chat, pro-thinking for Pro, or thinking-evidence for XHigh; connector-intermediate requires not-required",
    );
  }
  return config;
}

function readResultRole(value: ChatGptTask["result_role"]): ChatGptResultRole {
  if (value === undefined) return "final";
  if (value === "final" || value === "connector-intermediate") return value;
  throw new RunnerError("bad-task", `unsupported result_role: ${String(value)}`);
}

function readActivityRequirement(
  value: ChatGptTask["activity_requirement"],
  resultRole: ChatGptResultRole,
  modelProfile: string,
): ChatGptActivityRequirement {
  if (value === undefined) {
    return resultRole === "final"
      ? modelProfile === "chatgpt-thinking-max" ? "thinking-evidence" : "pro-thinking"
      : "not-required";
  }
  if (value === "pro-thinking" || value === "thinking-evidence" || value === "not-required") return value;
  throw new RunnerError("bad-task", `unsupported activity_requirement: ${String(value)}`);
}

function readSecretScanExemptProfiles(task: ChatGptTask): BrowserSecretScanProfile[] {
  const raw = task.secret_scan_exempt_browser_profiles;
  if (raw === undefined) return [];
  if (!Array.isArray(raw)) {
    throw new RunnerError("bad-task", "secret_scan_exempt_browser_profiles must be an array");
  }
  return raw.map((profile, index) => {
    if (
      !profile
      || typeof profile.name !== "string"
      || typeof profile.cdp_port !== "number"
      || typeof profile.app_path !== "string"
      || typeof profile.user_data_dir !== "string"
    ) {
      throw new RunnerError(
        "bad-task",
        `secret_scan_exempt_browser_profiles[${index}] is malformed`,
      );
    }
    return {
      name: profile.name,
      cdp_port: Math.trunc(profile.cdp_port),
      app_path: profile.app_path,
      user_data_dir: profile.user_data_dir,
    };
  });
}

async function configureBrowserSecretPolicy(config: RunConfig, outDir: string): Promise<void> {
  const processes = config.browser.listenerProcesses();
  const matched = config.browser.selectSecretExemptProfile(config.secretScanExemptProfiles, processes);
  config.secretScanExempt = !config.secretDetectionEnabled || Boolean(matched);
  if (config.secretScanExempt) config.allowSecretLikeUpload = true;
  await writeJsonAtomic(join(resolve(outDir), "browser-secret-policy.json"), {
    secret_detection_enabled: config.secretDetectionEnabled,
    selected_backend: config.browser.id,
    selected_cdp_port: config.browser.cdpPort,
    exempt: config.secretScanExempt,
    matched_profile: matched?.name,
    verified_listener_count: processes.length,
    checked_at: new Date().toISOString(),
  });
}

function browserBackendEvents(outDir: string): BrowserBackendEvents {
  return {
    phase: (name, details) => logPhase(name, details),
    warning: (kind, message) => appendWarning(outDir, kind, message),
  };
}

async function switchToFallbackBrowser(err: unknown, config: RunConfig, outDir: string): Promise<boolean> {
  if (!shouldUseBrowserFallback(err, Boolean(config.reuseTabNonce))) return false;
  const fallback = await config.browserRouter.selectNext(browserBackendEvents(outDir));
  if (!fallback) return false;
  const previouslyExempt = config.secretScanExempt;
  config.browser = fallback;
  await configureBrowserSecretPolicy(config, outDir);
  if (previouslyExempt && !config.secretScanExempt) {
    throw new RunnerError(
      "browser-profile-policy-changed",
      `${config.browser.id} fallback is not an exact secret-scan-exempt owner profile; refusing to reuse an exempt upload bundle.`,
    );
  }
  return true;
}

const BROWSER_FALLBACK_ERROR_KINDS: ReadonlySet<string> = new Set([
  "browser-identity-changed",
  "browser-identity-unavailable",
  "browser-open-failed",
  "browser-busy",
  "composer-timeout",
  "connector-activation-failed",
  "model-picker-failed",
  "model-selection-failed",
  "model-unavailable",
  "tab-binding-failed",
]);

export function shouldUseBrowserFallback(err: unknown, reusingParentTab = false): boolean {
  return err instanceof RunnerError
    && !err.submitted
    && !reusingParentTab
    && BROWSER_FALLBACK_ERROR_KINDS.has(err.kind);
}

export const shouldUseCometFallback = shouldUseBrowserFallback;

function readTaskIntent(task: ChatGptTask): ChatGptTaskIntent {
  const raw = typeof task.intent === "string" ? task.intent : typeof task.mode === "string" ? task.mode : "";
  const normalized = raw.trim().toLowerCase();
  // Explicit allow-list; anything unrecognized collapses to "implement" (the strict default), so
  // a typo never silently relaxes the trust floors.
  if (normalized === "review") return "review";
  if (normalized === "ask") return "ask";
  if (normalized === "investigate") return "investigate";
  return "implement";
}

// Intents that do not require a model-declared download manifest. Investigate may still capture an
// optional report, but its text answer is primary and any report identity is computed locally.
function isTextOnlyIntent(intent: ChatGptTaskIntent): boolean {
  return intent === "review" || intent === "ask" || intent === "investigate";
}

function validateModelRegex(pattern: string | undefined, profile: string): void {
  try {
    compileModelRegex(pattern, loadModelPolicy(undefined, profile));
  } catch (err) {
    throw new RunnerError("bad-task", `invalid model_regex: ${errorMessage(err)}`);
  }
}

function readAttachmentPaths(task: ChatGptTask): string[] {
  if (task.attachments === undefined) return [];
  if (!Array.isArray(task.attachments)) {
    throw new RunnerError("bad-task", "task attachments must be an array of file paths");
  }
  return task.attachments.map((value, index) => {
    if (typeof value !== "string" || value.trim() === "") {
      throw new RunnerError("bad-task", `task attachment at index ${index} must be a non-empty string path`);
    }
    return value;
  });
}

export function readSavedFileFallbackAttachment(task: ChatGptTask): string | undefined {
  if (task.saved_file_fallback_attachment === undefined) return undefined;
  if (
    typeof task.saved_file_fallback_attachment !== "string"
    || task.saved_file_fallback_attachment.trim() === ""
  ) {
    throw new RunnerError("bad-task", "saved_file_fallback_attachment must be a non-empty path");
  }
  return task.saved_file_fallback_attachment;
}

export function readSavedFileBasename(task: ChatGptTask): string | undefined {
  if (task.saved_file_basename === undefined) return undefined;
  if (
    typeof task.saved_file_basename !== "string"
    || task.saved_file_basename.trim() === ""
    || task.saved_file_basename !== basename(task.saved_file_basename)
    || task.saved_file_basename.includes("@")
    || /[\u0000-\u001f\u007f]/u.test(task.saved_file_basename)
  ) {
    throw new RunnerError("bad-task", "saved_file_basename must be one non-empty plain basename");
  }
  return task.saved_file_basename;
}

export function savedFileFallbackMatchesMention(
  prompt: string,
  fallbackPath: string,
  trustedBasename: string,
): boolean {
  const savedFile = splitSavedRustToolchainMention(prompt, trustedBasename);
  return savedFile.filename === trustedBasename && basename(fallbackPath) === trustedBasename;
}

export function composerContainsSavedFileMention(text: string, mention: string): boolean {
  return mention.trim() !== "" && text.includes(mention);
}

export function shouldUseSavedFileLocalFallback(
  err: unknown,
  fallbackPath: string | undefined,
): fallbackPath is string {
  return Boolean(
    fallbackPath
    && err instanceof RunnerError
    && err.kind === "saved-file-activation-failed"
    && !err.submitted,
  );
}

export type AttachmentProvenance = "caller" | "daemon_bootstrap" | "canonical_snapshot";

export function readAttachmentProvenance(
  task: ChatGptTask,
  attachmentCount: number,
): AttachmentProvenance[] {
  if (task.attachment_provenance === undefined) {
    return Array.from({ length: attachmentCount }, () => "caller" as const);
  }
  if (!Array.isArray(task.attachment_provenance) || task.attachment_provenance.length !== attachmentCount) {
    throw new RunnerError("bad-task", "attachment_provenance must contain exactly one value per attachment");
  }
  return task.attachment_provenance.map((value, index) => {
    if (value !== "caller" && value !== "daemon_bootstrap" && value !== "canonical_snapshot") {
      throw new RunnerError("bad-task", `attachment_provenance[${index}] is invalid`);
    }
    return value;
  });
}

async function prepareTaskUploads(
  task: ChatGptTask,
  outDir: string,
  config: RunConfig,
  attachments: string[],
): Promise<PrepareUploadBundleResult> {
  const briefPath = join(resolve(outDir), "brief.md");
  await writeFile(briefPath, ensureTrailingNewline(task.prompt), { encoding: "utf8" });
  // Temp-chat secret-content skip: a CONFIRMED temporary chat is not persisted or used for
  // training, so credential-shaped CONTENT is acceptable there (binary/size/symlink/filename
  // are still enforced). Decide at staging time from the configured destination; the live
  // tab URL is RE-VERIFIED before upload (see the skippedSecretScan guard in the attempt loop).
  const skipSecretForTempChat = !config.allowSecretLikeUpload && isTemporaryChatUrl(config.baseUrl);
  const provenance = readAttachmentProvenance(task, attachments.length);
  const internalBootstrapAttachments = attachments.filter(
    (_path, index) => provenance[index] === "daemon_bootstrap",
  );
  const canonicalSnapshotAttachments = attachments.filter(
    (_path, index) => provenance[index] === "canonical_snapshot",
  );
  return await prepareUploadBundle({
    checkpoint: briefPath,
    attachments,
    internalBootstrapAttachments,
    canonicalSnapshotAttachments,
    outDir,
    url: config.baseUrl,
    gateBin: config.gateBin,
    zipAttachments: config.zipAttachments,
    allowLarge: config.allowLargeUpload,
    allowBinary: config.allowBinaryUpload,
    // Exact owner profiles relax content classification, not archive provenance. Every caller or
    // canonical snapshot ZIP still passes the gate manifest/hash/layout verifier.
    allowSecretLike: config.allowSecretLikeUpload || config.secretScanExempt,
    skipSecretForTempChat,
  });
}

async function runSingleModelAttempt(
  task: ChatGptTask,
  outDir: string,
  config: RunConfig,
  attempt: number,
  attachmentPaths: string[],
  attachmentProvenance: AttachmentProvenance[],
  savedFileBasename: string | undefined,
  savedFileFallbackAttachment: string | undefined,
): Promise<ModelAttemptOutcome> {
  const resources: PartialAttemptResources = {};
  try {
    // Stage M: a FOLLOW-UP reuses the parent's kept-open tab. New evidence binds the target id to one
    // CDP browser instance; legacy evidence falls back to the nonce while it remains in the URL.
    const reuse = typeof config.reuseTabNonce === "string" && config.reuseTabNonce.trim() !== "";
    const nonce = reuse ? config.reuseTabNonce!.trim() : newCkptNonce();
    const createdAt = new Date().toISOString();
    let browserInstanceId = await config.browser.instanceId();
    if (!browserInstanceId) {
      throw new RunnerError(
        "browser-identity-unavailable",
        `CDP ${config.browser.id}@127.0.0.1:${config.browser.cdpPort} did not expose a stable browser instance id`,
        "error",
        { phase: "cdp-probe", submitted: false },
      );
    }
    let openedTab: CdpTab & { id: string };
    if (reuse) {
      logPhase("reuse-tab", { attempt, port: config.browser.cdpPort, backend: config.browser.id, parent_task_id: config.parentTaskId });
      if (
        config.reuseBrowserInstanceId
        && browserInstanceId !== config.reuseBrowserInstanceId
      ) {
        throw new RunnerError(
          "followup-browser-instance-mismatch",
          "the parent tab belongs to a different CDP browser instance; refusing target-id reuse",
          "error",
          { phase: "open-tab", submitted: false },
        );
      }
      const live = config.reuseTabId
        ? await config.browser.findTabById(config.reuseTabId)
        : await config.browser.findTabByNonce(nonce);
      if (!live) {
        // Parent tab is gone (closed/reclaimed/navigated away). This is terminal & NON-retryable:
        // re-driving could land in the wrong conversation. The caller surfaces it as a hard error.
        throw new RunnerError(
          "followup-tab-gone",
          `parent tab is no longer live under its recorded identity; cannot reuse it for a follow-up (parent_task_id=${String(config.parentTaskId)})`,
        );
      }
      const confirmedBrowserInstanceId = await config.browser.instanceId();
      if (!confirmedBrowserInstanceId || confirmedBrowserInstanceId !== browserInstanceId) {
        throw new RunnerError(
          "browser-identity-changed",
          "the CDP browser instance changed while binding the parent target; refusing follow-up reuse",
          "error",
          { phase: "open-tab", submitted: false },
        );
      }
      openedTab = live;
      const liveConversation = canonicalConversationUrl(String(openedTab.url || ""));
      if (liveConversation !== config.parentConversationUrl) {
        throw new RunnerError(
          "followup-conversation-mismatch",
          `parent tab is on ${String(liveConversation || "a non-conversation URL")}, expected ${String(config.parentConversationUrl)}`,
          "error",
          { phase: "open-tab", submitted: false },
        );
      }
    } else {
      openedTab = undefined as unknown as CdpTab & { id: string };
    }
    const targetUrl =
      reuse && typeof openedTab.url === "string" && openedTab.url
        ? openedTab.url
        : buildCkptUrl(config.baseUrl, nonce);
    const pendingOpenedRecord: OpenedTabWriteRecord = {
      ckpt_nonce: nonce,
      browser_instance_id: browserInstanceId,
      owner_session_id: config.ownerSessionId,
      cdp_port: config.browser.cdpPort,
      // A reused parent tab is ALWAYS kept open by this follow-up (its lifecycle is owned by the
      // parent + the Rust reaper); we must never close it out from under future follow-ups.
      keep_open: reuse ? true : config.keepOpen,
      close_delay_seconds: config.closeDelaySeconds,
      run_dir: outDir,
      target_url: targetUrl,
      created_at: createdAt,
      attempt,
      attach_pending: true,
      reused_parent_tab: reuse,
      ...(config.parentTaskId ? { parent_task_id: config.parentTaskId } : {}),
    };
    resources.openedRecord = pendingOpenedRecord;
    await writeOpenedTab(outDir, pendingOpenedRecord);

    const busyMarker = startBusyMarker(`checkpoint-${basename(resolve(outDir))}-${attempt}`);
    resources.busyMarker = busyMarker;
    logPhase("busy-marker-start", { attempt, name: "checkpoint" });

    if (!reuse) {
      logPhase("open-tab", {
        attempt,
        port: config.browser.cdpPort,
        backend: config.browser.id,
        requested_mode: config.browser.openMode,
      });
      let opened: Awaited<ReturnType<BrowserBackend["openTab"]>>;
      try {
        opened = await config.browser.openTab(targetUrl);
      } catch (err) {
        throw new RunnerError(
          "browser-open-failed",
          `Could not open the owned ChatGPT tab on ${config.browser.id} CDP ${config.browser.cdpPort}: ${errorMessage(err)}`,
          "error",
          { phase: "open-tab", submitted: false },
        );
      }
      openedTab = opened.tab;
      pendingOpenedRecord.browser_open_mode = opened.mode;
      const observedBrowserInstanceId = await config.browser.instanceId();
      const reboundTab = observedBrowserInstanceId
        ? await config.browser.findTabById(openedTab.id)
        : undefined;
      const confirmedBrowserInstanceId = await config.browser.instanceId();
      if (
        !observedBrowserInstanceId
        || confirmedBrowserInstanceId !== observedBrowserInstanceId
        || !reboundTab
      ) {
        throw new RunnerError(
          "browser-identity-changed",
          "the CDP browser instance or target changed while opening the owned tab",
          "error",
          { phase: "open-tab", submitted: false, ownedTabNonce: nonce },
        );
      }
      browserInstanceId = observedBrowserInstanceId;
      openedTab = reboundTab;
    }
    const openedRecord: OpenedTabRecord = {
      ...pendingOpenedRecord,
      ...openedTab,
      id: openedTab.id,
      ckpt_nonce: nonce,
      browser_instance_id: browserInstanceId,
      owner_session_id: config.ownerSessionId,
      cdp_port: config.browser.cdpPort,
      close_delay_seconds: config.closeDelaySeconds,
      run_dir: outDir,
      target_url: targetUrl,
      created_at: createdAt,
      attach_pending: false,
      opened_at: new Date().toISOString(),
      // Re-assert reuse/keep-open after the spread of `openedTab` (which carries the live tab's own
      // fields) so a reused follow-up never inherits a stale keep_open=false.
      keep_open: reuse ? true : config.keepOpen,
      reused_parent_tab: reuse,
      ...(config.parentTaskId ? { parent_task_id: config.parentTaskId } : {}),
    };
    resources.openedRecord = openedRecord;
    logPhase(reuse ? "reuse-tab" : "open-tab", { attempt, opened_tab_id: openedRecord.id, reused: reuse });
    await writeOpenedTab(outDir, openedRecord);
    await writeStatus(outDir, "waiting", {
      attempt,
      max_attempts: config.modelMaxAttempts,
      opened_tab_id: openedRecord.id,
      keep_open: openedRecord.keep_open === true,
    });

    let attached: AttachedPage;
    try {
      attached = await config.browser.attach(openedTab, targetUrl, outDir);
    } catch (err) {
      logPhase("error", { phase: "attach", attempt, error: errorMessage(err) });
      if (isTransientBrowserError(err)) {
        throw new RunnerError(
          "browser-busy",
          "The shared browser appears to be navigating or in use; retry when it is idle and not changing tabs/pages.",
        );
      }
      throw err;
    }
    resources.attached = attached;
    logPhase("attach", { attempt, opened_tab_id: openedRecord.id });
    const page = attached.page;
    // Atlas opens a native tab in the background so it remains visible without stealing focus;
    // CDP-native browsers keep their historical REST-created tab behavior.
    await waitForPageUsable(page);
    await assertNotAuthRequired(page, { outDir, cdpPort: config.browser.cdpPort, phase: "auth-snapshot" });
    await waitForComposer(page, config.timeoutMinutes, { outDir, cdpPort: config.browser.cdpPort });
    // HTTP 431 mitigation: the shared browser profile accumulates per-conversation
    // `conv_key_*` cookies across runs until the chatgpt.com Cookie header exceeds the
    // server's header-size limit -> "Request Header Fields Too Large". Trim the cruft
    // (auth/session/CF cookies are never touched; a full backup is written first).
    // Non-fatal by contract: any failure logs a warning and proceeds.
    if (config.cookieTrimEnabled) {
      try {
        const trimCdp = await makeCookieTrimCdp(attached.context, page);
        try {
          const result = await trimChatgptCookies(trimCdp, outDir, config.cookieTrimThresholdBytes);
          if (result.trimmed || result.reason !== "under-threshold") {
            logPhase("cookie-trim", {
              attempt,
              trimmed: result.trimmed,
              reason: result.reason,
              before_bytes: result.beforeBytes,
              after_bytes: result.afterBytes,
              deleted: result.deletedCount,
            });
          }
        } finally {
          await trimCdp.dispose();
        }
      } catch (err) {
        await appendWarning(outDir, "cookie-trim", `cookie trim pass failed (non-fatal): ${errorMessage(err)}`);
      }
    }
    logPhase("model-select", { attempt });
    const modelText = config.retryMode === "atlas_mini"
      ? await ensurePrimaryModel(page, config.modelRegex, {
          outDir,
          profile: config.modelProfile,
        })
      : await ensureModel(page, config.modelRegex, {
          outDir,
          profile: config.modelProfile,
        });
    logPhase("model-select", { attempt, model: modelText });
    // New Atlas tabs can inherit the last unfinished draft from the profile. Every task starts
    // from a verified empty composer, including plain asks with no connectors or attachments.
    await clearComposerDraft(page);
    const savedRustFile = splitSavedRustToolchainMention(task.prompt, savedFileBasename);
    let connectorPreparation = await prepareConnectors(
      page,
      savedRustFile.prompt,
      config.modelProfile,
      outDir,
    );
    logPhase("connectors", {
      attempt,
      required: connectorPreparation.required,
      activated_by_menu: connectorPreparation.activatedByMenu,
    });
    let effectiveAttachmentPaths = [...attachmentPaths];
    let effectiveAttachmentProvenance = [...attachmentProvenance];
    let localSavedFileFallback: { path: string; activationError: string } | undefined;
    let savedFileActivatedFromChatGpt = false;
    if (savedRustFile.mention) {
      try {
        await activateSavedFileMention(page, savedRustFile.mention, outDir, undefined, config.browser.cdpPort);
        savedFileActivatedFromChatGpt = true;
        logPhase("saved-file-activated", {
          attempt,
          filename: savedRustFile.filename,
          source: "chatgpt-files",
        });
      } catch (err) {
        if (!shouldUseSavedFileLocalFallback(err, savedFileFallbackAttachment)) {
          throw err;
        }

        const activationError = errorMessage(err);
        // A candidate click can succeed before the activation observer recognizes the resulting
        // chip. Inspect the untouched composer first: clearing it can delete the already-selected
        // ChatGPT Files attachment and manufacture a false need for local upload.
        const untouchedComposer = await firstVisibleLocator(page, COMPOSER_SELECTORS);
        const untouchedText = untouchedComposer
          ? await readEditableComposerInput(untouchedComposer)
          : savedRustFile.mention;
        const untouchedSavedAsset = matchComposerAttachmentNames(
          [savedRustFile.filename!],
          await composerAttachmentSurfaces(page),
        );
        const recoveredBeforeCleanup = savedFileSelectionIsActive(
          untouchedText,
          savedRustFile.filename!,
          untouchedSavedAsset,
        );
        if (recoveredBeforeCleanup) {
          savedFileActivatedFromChatGpt = true;
          await writeJsonAtomic(join(resolve(outDir), "saved-rust-toolchain-file.json"), {
            filename: savedRustFile.filename,
            activated_at: new Date().toISOString(),
            activation: "chatgpt_files_recovered_before_cleanup",
            composer_contains_at: false,
            attachment_chip_verified: true,
            initial_error: activationError,
          });
          logPhase("saved-file-activated", {
            attempt,
            filename: savedRustFile.filename,
            source: "chatgpt-files-recovered-before-cleanup",
          });
        } else {
          await appendWarning(
            outDir,
            "saved-file-local-fallback",
            `Saved ChatGPT Files activation failed before submit; uploading the daemon-issued local asset instead: ${activationError}`,
          );
          // Remove the failed @ draft. Connector pills may be editor nodes, so rebuild connector
          // preparation after clearing instead of assuming they survived the transaction.
          await clearComposerDraft(page);
          if (connectorPreparation.required.length > 0) {
            connectorPreparation = await prepareConnectors(
              page,
              savedRustFile.prompt,
              config.modelProfile,
              outDir,
            );
          }
          const composer = await firstVisibleLocator(page, COMPOSER_SELECTORS);
          if (!composer) {
            throw new RunnerError(
              "composer-input-failed",
              "The ChatGPT composer disappeared while verifying saved-file fallback cleanup.",
              "error",
              { phase: "composer", submitted: false },
            );
          }
          const remainingText = await readEditableComposerInput(composer);
          if (!composerEditableTextIsEmpty(remainingText) || composerContainsResidualAt(remainingText)) {
            throw new RunnerError(
              "saved-file-activation-failed",
              `Refusing local fallback because editable saved-file activation text remains in the composer: ${JSON.stringify(remainingText.slice(0, 200))}`,
              "error",
              { phase: "composer", submitted: false },
            );
          }

          const existingSavedAsset = matchComposerAttachmentNames(
            [savedRustFile.filename!],
            await composerAttachmentSurfaces(page),
          );
          if (existingSavedAsset.missing.length === 0) {
            savedFileActivatedFromChatGpt = true;
            await writeJsonAtomic(join(resolve(outDir), "saved-rust-toolchain-file.json"), {
              filename: savedRustFile.filename,
              activated_at: new Date().toISOString(),
              activation: "chatgpt_files_recovered",
              composer_contains_at: false,
              attachment_chip_verified: true,
              initial_error: activationError,
            });
            logPhase("saved-file-activated", {
              attempt,
              filename: savedRustFile.filename,
              source: "chatgpt-files-recovered",
            });
          } else {
            const fallbackResolved = resolve(savedFileFallbackAttachment);
            const existingIndex = effectiveAttachmentPaths.findIndex(
              (path) => resolve(path) === fallbackResolved,
            );
            if (existingIndex >= 0) {
              effectiveAttachmentProvenance[existingIndex] = "daemon_bootstrap";
            } else {
              effectiveAttachmentPaths.push(savedFileFallbackAttachment);
              effectiveAttachmentProvenance.push("daemon_bootstrap");
            }
            localSavedFileFallback = {
              path: savedFileFallbackAttachment,
              activationError,
            };
            logPhase("saved-file-local-fallback", {
              attempt,
              filename: savedRustFile.filename,
            });
          }
        }
      }
    }
    await writeStatus(outDir, "running", {
      attempt,
      max_attempts: config.modelMaxAttempts,
      model: modelText,
      opened_tab_id: openedRecord.id,
      keep_open: config.keepOpen,
    });

    const promptDelivery = planPromptDelivery(connectorPreparation.prompt, task.prompt);
    logPhase("prompt-delivery", {
      attempt,
      mode: promptDelivery.mode,
      full_prompt_bytes: promptDelivery.fullPromptBytes,
      inline_prompt_bytes: Buffer.byteLength(promptDelivery.composerPrompt, "utf8"),
    });

    const uploadPlan = (
      effectiveAttachmentPaths.length > 0
      || promptDelivery.mode === "markdown-attachment"
    )
      ? await prepareTaskUploads(
          {
            ...task,
            attachments: effectiveAttachmentPaths,
            attachment_provenance: effectiveAttachmentProvenance,
          },
          outDir,
          config,
          effectiveAttachmentPaths,
        )
      : undefined;
    let uploadedAttachmentMatch: UploadedAttachmentMatch | undefined;
    if (uploadPlan) {
      // Fail-closed re-verification: if the bundle skipped the secret-content scan because the
      // configured destination was a temporary chat, the LIVE tab must actually still be a
      // temporary chat before anything leaves the machine. If we fell out of temp-chat (e.g.
      // deep-research mode, or the chat was reset to a persistent one), secret-bearing content
      // was staged without a content scan — refuse to upload it to a persistent destination.
      const skippedSecretScan = Boolean(
        uploadPlan.manifest?.overrides?.skip_secret_scan_for_temporary_chat,
      );
      if (skippedSecretScan) {
        const liveUrl = safePageUrl(page);
        if (!isTemporaryChatUrl(liveUrl)) {
          throw new RunnerError(
            "temp-chat-skip-invalid",
            `Refusing to upload: secret-content scan was skipped for a temporary chat, but the live destination is not a temporary chat (${liveUrl || "unknown URL"}). Re-run so the upload lands in a temporary chat, or remove credentials from the prompt.`,
          );
        }
        logPhase("temp-chat-secret-skip", { attempt, verified: true });
      }
      logPhase("upload-start", { attempt, files: uploadPlan.uploadPaths.length });
      uploadedAttachmentMatch = await uploadFiles(page, uploadPlan.uploadPaths, outDir, config.browser.cdpPort);
      logPhase("upload-done", {
        attempt,
        files: uploadPlan.uploadPaths.length,
        composer_names: uploadedAttachmentMatch.bindings.map((binding) => binding.actualName),
      });
      if (localSavedFileFallback) {
        const fallbackBasename = basename(localSavedFileFallback.path);
        const fallbackBinding = uploadedAttachmentMatch.bindings.find(
          (binding) => binding.expectedName === fallbackBasename,
        );
        await writeJsonAtomic(join(resolve(outDir), "saved-rust-toolchain-file.json"), {
          filename: fallbackBasename,
          composer_filename: fallbackBinding?.actualName,
          activated_at: new Date().toISOString(),
          activation: "local_upload_fallback",
          composer_contains_at: false,
          attachment_chip_verified: true,
          initial_error: localSavedFileFallback.activationError,
        });
      }
      await writeStatus(outDir, "running", {
        attempt,
        max_attempts: config.modelMaxAttempts,
        model: modelText,
        opened_tab_id: openedRecord.id,
        keep_open: config.keepOpen,
        upload_manifest: uploadPlan.jsonManifestPath,
        disclosure: uploadPlan.disclosurePath,
        uploaded_files: uploadPlan.uploadPaths,
      });
    }

    if (
      savedFileActivatedFromChatGpt
      && savedRustFile.mention
      && savedRustFile.filename
    ) {
      const reactivated = await ensureSavedFileSelectionAfterUploads(
        page,
        savedRustFile.mention,
        savedRustFile.filename,
        outDir,
        uploadedAttachmentMatch?.requirements ?? [],
        config.browser.cdpPort,
      );
      if (reactivated) {
        logPhase("saved-file-reactivated", {
          attempt,
          filename: savedRustFile.filename,
          reason: "local-upload-replaced-selection",
        });
      }
    }

    const resolvedPromptDelivery = resolvePromptDelivery(
      promptDelivery,
      uploadedAttachmentMatch?.bindings ?? [],
    );
    await writeJsonAtomic(join(resolve(outDir), "prompt-delivery.json"), {
      mode: resolvedPromptDelivery.mode,
      full_prompt_bytes: resolvedPromptDelivery.fullPromptBytes,
      inline_prompt_bytes: Buffer.byteLength(resolvedPromptDelivery.composerPrompt, "utf8"),
      authoritative_attachment: resolvedPromptDelivery.authoritativeAttachmentName ?? null,
    });

    const beforeAssistantCount = await assistantMessageCount(page, { outDir, cdpPort: config.browser.cdpPort, phase: "assistant-count" });
    const beforeUserCount = await page.locator('[data-message-author-role="user"]').count().catch(() => 0);
    const recentBefore = await recentSessionSnapshot(page);
    const attemptDownloadsDir = join(resolve(outDir), "attempt-downloads", String(attempt).padStart(2, "0"));
    const captureSession = new DownloadCaptureSession(page, outDir, attemptDownloadsDir, { beforeAssistantCount });
    resources.captureSession = captureSession;
    await captureSession.start();
    const submitStartedAt = performance.now();
    if (config.globalSubmitMarker) {
      // Reserve the real send window before touching the composer. If the process dies between
      // paste and acceptance, the next queued question waits conservatively instead of sending too
      // soon. A successful submit overwrites this with the observed acceptance time below.
      await writeJsonAtomic(config.globalSubmitMarker, {
        submitted_at: new Date(Date.now() + PROMPT_PASTE_TO_SEND_DELAY_MS).toISOString(),
        attempt,
        phase: "submit-reserved",
      });
    }
    logPhase("submit", { attempt, before_assistant_count: beforeAssistantCount });
    const requiredAttachments = mergeComposerAttachmentRequirements([
      ...(uploadedAttachmentMatch?.requirements ?? []),
      ...(savedFileActivatedFromChatGpt && savedRustFile.filename
        ? [{ name: savedRustFile.filename, minimumCount: 1 }]
        : []),
    ]);
    await submitPrompt(page, resolvedPromptDelivery.composerPrompt, beforeAssistantCount, {
      outDir,
      cdpPort: config.browser.cdpPort,
      requiredConnectors: connectorPreparation.required,
      requiredAttachments,
    });
    const submittedAtEpochMs = Date.now();
    const submitRecord = {
      submitted_at: new Date(submittedAtEpochMs).toISOString(),
      attempt,
      phase: "submitted",
    };
    await writeJsonAtomic(join(resolve(outDir), "last-submit.json"), submitRecord);
    if (config.globalSubmitMarker) {
      await writeJsonAtomic(config.globalSubmitMarker, submitRecord);
    }
    const postSubmitAbort = new AbortController();
    const identityPromise = resolveConversationIdentity(
      page,
      recentBefore,
      submittedAtEpochMs,
      config.retryMode === "atlas_mini",
      outDir,
      resolvedPromptDelivery.composerPrompt,
      beforeUserCount,
      reuse
        ? {
            url: config.parentConversationUrl!,
            title: config.parentConversationTitle!,
          }
        : undefined,
      postSubmitAbort.signal,
    );
    logPhase("answer-wait", { attempt, timeout_minutes: config.timeoutMinutes });
    const answerPromise = waitForAnswer(page, {
      beforeAssistantCount,
      timeoutMinutes: config.timeoutMinutes,
      thinkStallSeconds: config.thinkStallSeconds,
      captureSession,
      outDir,
      cdpPort: config.browser.cdpPort,
      signal: postSubmitAbort.signal,
    });
    let answer: string;
    let identity: ConversationIdentity | undefined;
    try {
      [answer, identity] = await Promise.all([answerPromise, identityPromise]);
    } catch (err) {
      postSubmitAbort.abort();
      await Promise.allSettled([answerPromise, identityPromise]);
      throw err;
    }
    if (reuse) {
      const afterUserCount = await page.locator('[data-message-author-role="user"]').count().catch(() => 0);
      const afterAssistantCount = await assistantMessageCount(page, {
        outDir,
        cdpPort: config.browser.cdpPort,
        phase: "followup-assistant-count",
      });
      const finalConversationUrl = canonicalConversationUrl(safePageUrl(page));
      if (
        !reusedConversationTurnCountsAreExact(
          beforeUserCount,
          afterUserCount,
          beforeAssistantCount,
          afterAssistantCount,
        )
        || finalConversationUrl !== config.parentConversationUrl
      ) {
        throw new RunnerError(
          "followup-turn-ambiguous",
          `reused conversation did not finish as exactly one user/assistant turn on ${String(config.parentConversationUrl)}`,
          "error",
          { phase: "accept", submitted: true },
        );
      }
    }
    logPhase("answer-captured", { attempt, answer_chars: answer.length });
    await captureSession.writeDiagnosticSnapshot("answer-settled");
    const elapsedS = (performance.now() - submitStartedAt) / 1000;
    const assistantTurnId = await assistantTurnBinding(page, beforeAssistantCount);
    if (!identity) {
      throw new RunnerError(
        "conversation-identity-unresolved",
        "Could not resolve the submitted conversation title and canonical /c/ URL from Recent within five minutes.",
        "error",
        { phase: "accept", submitted: true },
      );
    }
    const activity: ProActivityVerification = {
      verified: false,
      reason: "Activity verification has not run yet.",
    };
    const conversationUrl = identity.url;
    const conversationTitle = identity.title;
    await writeFile(join(resolve(outDir), "conversation-url.txt"), `${conversationUrl}\n`, { encoding: "utf8" });
    await writeFile(join(resolve(outDir), "conversation-title.txt"), `${conversationTitle}\n`, { encoding: "utf8" });
    await writeJsonAtomic(join(resolve(outDir), "conversation-session.json"), {
      title: conversationTitle,
      url: conversationUrl,
      captured_at: new Date().toISOString(),
      retry_mode: config.retryMode,
      identity_binding: identity.binding,
    });

    return {
      attempt,
      openedRecord,
      attached,
      busyMarker,
      modelText,
      answer,
      elapsedS,
      activity,
      captureSession,
      conversationUrl,
      conversationTitle,
      submittedAtEpochMs,
      beforeAssistantCount,
      assistantTurnId,
    };
  } catch (err) {
    logPhase("error", { phase: "single-attempt", attempt, error: errorMessage(err) });
    await closeAttemptResources(outDir, config.browser.cdpPort, resources, true);
    throw err;
  }
}

async function acceptAttempt(outDir: string, outcome: ModelAttemptOutcome, config: RunConfig, message: string): Promise<void> {
  await writeReply(outDir, outcome.answer);
  let manifestEntries: DownloadManifestEntry[] = [];
  let manifestGateError: string | undefined;
  if (!isTextOnlyIntent(config.intent)) {
    try {
      manifestEntries = await verifyDownload(outcome.answer, { gateBin: config.gateBin });
    } catch (err) {
      manifestGateError = errorMessage(err);
      await appendWarning(outDir, "download-manifest-gate-error", manifestGateError);
    }
  }
  const manifestRequired = !isTextOnlyIntent(config.intent) && manifestEntries.length > 0;
  let downloads: string[];
  try {
    downloads = await saveDownloads(outcome.attached.page, outDir, {
      captureSession: outcome.captureSession,
      allowBrowserScope: config.allowBrowserScopeDownloads,
      downloadsDir: config.downloadsDir,
      manifestEntries,
      gateBin: config.gateBin,
      requireManifestVerification: manifestRequired,
      manifestGateError,
      skipManifestVerification: isTextOnlyIntent(config.intent),
    });
  } catch (err) {
    if (config.intent === "investigate") {
      const warning = `optional investigate report capture failed: ${errorMessage(err)}`;
      await appendWarning(outDir, "investigate-artifact-unavailable", warning);
      downloads = [];
    } else {
      await closeAttemptResources(outDir, outcome.openedRecord.cdp_port, outcome, !config.keepOpen);
      throw err;
    }
  }

  let artifact: "downloaded" | "unavailable" | "hash_failed" | undefined;
  let artifactWarning: string | undefined;
  let reportSha256: string | undefined;
  if (config.intent === "investigate") {
    if (downloads.length === 0) {
      artifact = "unavailable";
      artifactWarning = "No optional investigate report was captured; the research answer remains complete.";
    } else {
      const reportPath = downloads.find((path) => /\.(?:md|markdown)$/i.test(path)) ?? downloads[0];
      try {
        reportSha256 = createHash("sha256").update(await readFile(reportPath)).digest("hex");
        artifact = "downloaded";
      } catch (err) {
        artifact = "hash_failed";
        artifactWarning = `Downloaded investigate report could not be hashed locally: ${errorMessage(err)}`;
        await appendWarning(outDir, "investigate-artifact-hash-failed", artifactWarning);
      }
    }
  }

  const provenance = config.intent === "investigate"
    ? outcome.activity.verified
      ? "pro_verified"
      : /\bmini\b/i.test(outcome.modelText)
        ? "mismatch"
        : "unverified"
    : undefined;
  const resultObjects = await describeResultObjects(outDir, downloads, outcome.assistantTurnId);
  try {
    await closeAttemptResources(outDir, outcome.openedRecord.cdp_port, outcome, !config.keepOpen);
  } catch (err) {
    if (config.intent !== "investigate") {
      throw err;
    }
    await appendWarning(outDir, "investigate-cleanup-warning", errorMessage(err));
  }
  await writeStatus(outDir, "done", {
    model: outcome.modelText,
    answer_chars: outcome.answer.length,
    attempt: outcome.attempt,
    verdict: config.resultRole === "connector-intermediate"
      ? "intermediate"
      : config.intent === "investigate" || outcome.activity.verified ? "ok" : "reject",
    result_role: config.resultRole,
    activity_verified: outcome.activity.verified,
    research_result: config.intent === "investigate" ? "complete" : undefined,
    provenance,
    artifact,
    artifact_warning: artifactWarning,
    report_sha256: reportSha256,
    elapsed_s: outcome.elapsedS,
    message,
    keep_open: config.keepOpen,
    downloads,
    result_objects: resultObjects,
    assistant_turn_id: outcome.assistantTurnId,
    conversation_url: outcome.conversationUrl,
    conversation_title: outcome.conversationTitle,
    cleanup_complete: true,
  });
}

async function assistantTurnBinding(page: any, index: number): Promise<string | undefined> {
  const assistant = page.locator(ASSISTANT_MESSAGE_SELECTOR).nth(index);
  const section = assistant.locator(
    "xpath=ancestor::section[starts-with(@data-testid, 'conversation-turn-')][1]",
  );
  const turnId = String(
    (await section.getAttribute("data-testid").catch(() => ""))
      || (await assistant.getAttribute("data-message-id").catch(() => ""))
      || "",
  ).trim();
  return /^[A-Za-z0-9][A-Za-z0-9._:-]{0,255}$/u.test(turnId) ? turnId : undefined;
}

async function terminalReject(outDir: string, reason: string, keepOpen: boolean): Promise<never> {
  const message = reason || "Pro thinking provenance could not be verified";
  await writeStatus(outDir, "error", {
    error_kind: "pro-activity-reject",
    error: message,
    message,
    keep_open: keepOpen,
    cleanup_complete: true,
  });
  throw new RunnerError("pro-activity-reject", message);
}

async function writeAttemptEvidence(outDir: string, outcome: ModelAttemptOutcome): Promise<void> {
  const attemptDir = join(resolve(outDir), "model-attempts", String(outcome.attempt).padStart(2, "0"));
  await mkdir(attemptDir, { recursive: true });
  await writeFile(join(attemptDir, "reply.md"), ensureTrailingNewline(outcome.answer), { encoding: "utf8" });
  await writeFile(
    join(attemptDir, "activity.json"),
    `${JSON.stringify(
      {
        attempt: outcome.attempt,
        model: outcome.modelText,
        elapsed_s: outcome.elapsedS,
        verified: outcome.activity.verified,
        label: outcome.activity.label,
        reason: outcome.activity.reason,
        opened_tab_id: outcome.openedRecord.id,
        ckpt_nonce: outcome.openedRecord.ckpt_nonce,
        conversation_url: outcome.conversationUrl,
        conversation_title: outcome.conversationTitle,
      },
      null,
      2,
    )}\n`,
    { encoding: "utf8" },
  );
}

export function activityPanelHasProThinking(panelText: string): boolean {
  return panelText
    .split(/\r?\n/)
    .map((line) => line.trim())
    .some((line) => line === "Pro thinking");
}

const THOUGHT_ACTIVITY_BUTTON_RE = /^\s*(?:Activity\b|Worked for\b|Thought for\b|Thinking for\b|思考了|思考)/i;

export function thoughtActivityButtonTextMatches(text: string): boolean {
  return THOUGHT_ACTIVITY_BUTTON_RE.test(text);
}

/// Verify provenance only inside the single assistant turn created by this submission. Historical
/// thought blocks must never satisfy the current turn's Activity gate.
export async function verifyProActivity(
  page: any,
  outDir: string,
  cdpPort: number,
  beforeAssistantCount: number,
): Promise<ProActivityVerification> {
  let result: ProActivityVerification;
  try {
    const assistantTurns = page.locator(ASSISTANT_MESSAGE_SELECTOR);
    const assistantCount = await assistantTurns.count().catch(() => 0);
    if (assistantCount !== beforeAssistantCount + 1) {
      result = {
        verified: false,
        reason: `Expected exactly one new assistant turn after index ${beforeAssistantCount}, observed ${Math.max(0, assistantCount - beforeAssistantCount)}.`,
      };
      await writeJsonAtomic(join(resolve(outDir), "activity-verification.json"), {
        ...result,
        cdp_port: cdpPort,
        assistant_turn_index: beforeAssistantCount,
        assistant_count: assistantCount,
        checked_at: new Date().toISOString(),
      });
      return result;
    }
    const currentTurn = assistantTurns.nth(beforeAssistantCount);
    // Current ChatGPT places the `Worked for …` / `Activity` button as a sibling immediately
    // before the assistant message, inside the same conversation-turn section. Scope to that
    // unique section so the current turn remains authoritative without assuming the button is a
    // descendant of `[data-message-author-role="assistant"]`.
    const turnContainer = currentTurn.locator(
      "xpath=ancestor::section[starts-with(@data-testid, 'conversation-turn-')][1]",
    );
    const thoughtScope = (await turnContainer.count().catch(() => 0)) > 0
      ? turnContainer
      : currentTurn;
    const thoughtButtons = thoughtScope.locator("button").filter({
      hasText: THOUGHT_ACTIVITY_BUTTON_RE,
    });
    const count = Math.min(await thoughtButtons.count().catch(() => 0), 10);
    let thoughtButton: any | undefined;
    for (let index = 0; index < count; index += 1) {
      const candidate = thoughtButtons.nth(index);
      if (await candidate.isVisible({ timeout: 500 }).catch(() => false)) {
        thoughtButton = candidate;
        break;
      }
    }
    if (!thoughtButton) {
      result = {
        verified: false,
        reason: "The completed answer has no readable thought block; Pro thinking cannot be verified.",
      };
    } else {
      const flyout = page.locator('section[data-testid="screen-threadFlyOut"]').first();
      await clickActivityControl(thoughtButton);
      await sleep(250);
      let visible = await flyout.isVisible({ timeout: 1_000 }).catch(() => false);
      if (!visible) {
        const expanded = await thoughtButton.getAttribute("aria-expanded").catch(() => null);
        if (expanded !== "true") {
          await thoughtButton
            .evaluate((element: HTMLButtonElement) => element.click())
            .catch(() => undefined);
          await sleep(250);
          visible = await flyout.isVisible({ timeout: 1_000 }).catch(() => false);
        }
      }
      if (!visible) {
        // Current ChatGPT uses a two-stage Activity UI: `Worked for …` expands the inline
        // reasoning list, then its first thought/tool step opens the right-side Activity flyout.
        // Older builds opened the flyout directly, which the branch above still accepts.
        const firstThoughtStep = thoughtScope
          .locator('button:has([data-testid="cot-v5-tool-icon-pile"])')
          .first();
        if (
          (await firstThoughtStep.count().catch(() => 0)) > 0
          && (await firstThoughtStep.isVisible({ timeout: 2_000 }).catch(() => false))
        ) {
          await clickActivityControl(firstThoughtStep);
          await sleep(500);
          visible = await flyout.isVisible({ timeout: 8_000 }).catch(() => false);
          if (!visible) {
            await firstThoughtStep
              .evaluate((element: HTMLButtonElement) => element.click())
              .catch(() => undefined);
            await sleep(500);
            visible = await flyout.isVisible({ timeout: 8_000 }).catch(() => false);
          }
        }
      }
      const rawPanelText = visible
        ? normalizeVisibleText(await flyout.innerText({ timeout: 5_000 }).catch(() => ""))
        : "";
      const panelText = rawPanelText.slice(0, 20_000);
      const verified = visible && activityPanelHasProThinking(rawPanelText);
      const label = rawPanelText
        .split(/\r?\n/)
        .map((line) => line.trim())
        .find((line) => /thinking$/i.test(line));
      result = {
        verified,
        label,
        panelText,
        reason: verified
          ? "Activity reports exact Pro thinking provenance."
          : visible
            ? `Activity did not report exact Pro thinking (observed ${JSON.stringify(label ?? "no thinking label")}).`
            : "The Activity flyout could not be read after opening the thought block.",
      };
      await page.keyboard.press("Escape").catch(() => undefined);
    }
  } catch (err) {
    result = {
      verified: false,
      reason: `Activity verification failed: ${errorMessage(err)}`,
    };
  }
  await writeJsonAtomic(join(resolve(outDir), "activity-verification.json"), {
    ...result,
    cdp_port: cdpPort,
    assistant_turn_index: beforeAssistantCount,
    checked_at: new Date().toISOString(),
  });
  return result;
}

async function clickActivityControl(control: any): Promise<void> {
  try {
    await control.click({ timeout: 5_000 });
    return;
  } catch {
    // Atlas native background tabs can keep a valid Activity control outside the viewport.
  }
  try {
    await control.click({ timeout: 3_000, force: true });
    return;
  } catch {
    // A direct DOM dispatch is safe here: this only expands read-only reasoning UI.
  }
  const dispatched = await control
    .evaluate((element: HTMLButtonElement) => {
      if (!element.isConnected || element.disabled) return false;
      element.click();
      return true;
    })
    .catch(() => false);
  if (!dispatched) throw new Error("could not open the current turn Activity control");
}

async function recentSessionSnapshot(page: any): Promise<RecentSession[]> {
  const sessions: RecentSession[] = [];
  const seen = new Set<string>();
  const navs = page.locator(RECENT_NAV_SELECTOR);
  const navCount = Math.min(await navs.count().catch(() => 0), 5);
  let recentNav: any | undefined;
  for (let index = 0; index < navCount; index += 1) {
    const candidate = navs.nth(index);
    if (await candidate.isVisible({ timeout: 250 }).catch(() => false)) {
      recentNav = candidate;
      break;
    }
  }
  if (!recentNav) return sessions;
  const anchors = recentNav.locator('a[href^="/c/"], a[href*="chatgpt.com/c/"]');
  const count = Math.min(await anchors.count().catch(() => 0), 100);
  for (let index = 0; index < count; index += 1) {
    const anchor = anchors.nth(index);
    if (!(await anchor.isVisible({ timeout: 250 }).catch(() => false))) continue;
    const hrefRaw = String(await anchor.getAttribute("href").catch(() => "") || "");
    const href = canonicalConversationUrl(hrefRaw);
    if (!href || seen.has(href)) continue;
    const title = normalizeVisibleText(
      String(await anchor.innerText({ timeout: 500 }).catch(() => "")),
    ).split(/\r?\n/, 1)[0]?.trim() ?? "";
    if (!title) continue;
    seen.add(href);
    sessions.push({ title, href });
  }
  return sessions;
}

function canonicalConversationUrl(raw: string): string | undefined {
  try {
    const url = new URL(raw, DEFAULT_CHATGPT_URL);
    return /^\/c\/[^/?#]+/.test(url.pathname)
      ? `${url.origin}${url.pathname}`
      : undefined;
  } catch {
    return undefined;
  }
}

export function newestSessionNotIn(
  sessions: readonly RecentSession[],
  before: ReadonlySet<string>,
): RecentSession | undefined {
  return sessions.find((session) => !before.has(session.href));
}

export function freshSessionForCurrentUrl(
  sessions: readonly RecentSession[],
  before: ReadonlySet<string>,
  currentUrl: string | undefined,
): RecentSession | undefined {
  if (!currentUrl || before.has(currentUrl)) return undefined;
  return sessions.find((session) => session.href === currentUrl && !before.has(session.href));
}

export function knownParentConversationMatchesSubmittedTurn(
  currentUrl: string | undefined,
  expectedUrl: string,
  submittedPrompt: string,
  observedUserTurn: string,
): boolean {
  return currentUrl === expectedUrl
    && submittedPromptMatchesUserTurn(submittedPrompt, observedUserTurn);
}

export function reusedConversationTurnCountsAreExact(
  beforeUserCount: number,
  afterUserCount: number,
  beforeAssistantCount: number,
  afterAssistantCount: number,
): boolean {
  return afterUserCount === beforeUserCount + 1
    && afterAssistantCount === beforeAssistantCount + 1;
}

async function resolveConversationIdentity(
  page: any,
  recentBefore: readonly RecentSession[],
  submittedAtEpochMs: number,
  atlasMini: boolean,
  outDir: string,
  submittedPrompt: string,
  beforeUserCount: number,
  knownParent?: KnownParentConversation,
  signal?: AbortSignal,
): Promise<ConversationIdentity | undefined> {
  const recordAt = submittedAtEpochMs + 60_000;
  const deadline = submittedAtEpochMs + 5 * 60_000;
  const beforeUrls = new Set(recentBefore.map((session) => session.href));
  do {
    throwIfAborted(signal);
    const current = canonicalConversationUrl(safePageUrl(page));
    const currentSessions = await recentSessionSnapshot(page);
    if (Date.now() >= recordAt) {
      if (knownParent) {
        const submittedTurn = await readSubmittedUserTurnEvidence(page, beforeUserCount);
        if (submittedTurn && knownParentConversationMatchesSubmittedTurn(
          current,
          knownParent.url,
          submittedPrompt,
          submittedTurn.text,
        )) {
          const recent = currentSessions.find((session) => session.href === knownParent.url);
          return {
            title: recent?.title || knownParent.title,
            url: knownParent.url,
            binding: "known_parent_url_and_exact_user_turn",
          };
        }
      } else if (!atlasMini) {
        const resolved = freshSessionForCurrentUrl(currentSessions, beforeUrls, current);
        if (resolved) {
          return {
            title: resolved.title,
            url: resolved.href,
            binding: "current_url_and_fresh_recent",
          };
        }
      } else {
        const fresh = currentSessions.filter((session) => !beforeUrls.has(session.href));
        const submittedTurn = await readSubmittedUserTurnEvidence(page, beforeUserCount);
        if (!submittedTurn) {
          await sleepAbortable(1_000, signal);
          continue;
        }
        if (
          !submittedTurn.messageId
          && !submittedPromptMatchesUserTurn(submittedPrompt, submittedTurn.text)
        ) {
          await sleepAbortable(1_000, signal);
          continue;
        }
        const resolved = await resolveMiniIdentityFromStandardTab(
          page,
          fresh,
          beforeUrls,
          submittedPrompt,
          submittedTurn,
          signal,
        );
        if (resolved) return resolved;
      }
    }
    await sleepAbortable(Date.now() < recordAt ? 1_000 : 5_000, signal);
  } while (Date.now() <= deadline);
  await appendWarning(
    outDir,
    "conversation-identity-unresolved",
    knownParent
      ? "The reused tab did not remain on the canonical parent URL with exactly one matching new user turn."
      : "Recent did not expose a canonical title + /c/ URL within five minutes of submission.",
  );
  return undefined;
}

async function resolveMiniIdentityFromStandardTab(
  page: any,
  candidates: readonly RecentSession[],
  beforeUrls: ReadonlySet<string>,
  submittedPrompt: string,
  submittedTurn: SubmittedUserTurnEvidence,
  signal?: AbortSignal,
): Promise<ConversationIdentity | undefined> {
  if (candidates.length === 0) return undefined;
  let resolver: any;
  try {
    throwIfAborted(signal);
    resolver = await page.context().newPage();
    throwIfAborted(signal);
    await resolver.goto(DEFAULT_CHATGPT_URL, { waitUntil: "domcontentloaded", timeout: 30_000 });
    await sleepAbortable(1_500, signal);
    const sessions = await recentSessionSnapshot(resolver);
    const freshUrls = new Set(
      candidates
        .filter((candidate) => !beforeUrls.has(candidate.href))
        .map((candidate) => candidate.href),
    );
    const available = sessions.filter((session) => freshUrls.has(session.href));
    for (const candidate of available) {
      throwIfAborted(signal);
      await resolver.goto(candidate.href, { waitUntil: "domcontentloaded", timeout: 30_000 });
      const opened = canonicalConversationUrl(safePageUrl(resolver));
      if (opened !== candidate.href) continue;
      const userTurns = resolver.locator('[data-message-author-role="user"]');
      const deadline = Date.now() + 10_000;
      let latestUserTurn = "";
      let latestUserMessageId: string | undefined;
      do {
        const count = await userTurns.count().catch(() => 0);
        if (count > 0) {
          const latest = userTurns.nth(count - 1);
          latestUserTurn = String(await latest.innerText({ timeout: 2_000 }).catch(() => ""));
          latestUserMessageId = await messageIdForUserTurn(latest);
          if (latestUserTurn) break;
        }
        await sleepAbortable(250, signal);
      } while (Date.now() < deadline);
      if (!freshRecentSessionMatchesSubmittedTurn(
        candidate,
        beforeUrls,
        submittedPrompt,
        latestUserTurn,
        submittedTurn.messageId,
        latestUserMessageId,
      )) continue;
      return {
        title: candidate.title,
        url: candidate.href,
        binding: submittedTurn.messageId
          ? "fresh_recent_and_message_id"
          : "fresh_recent_and_exact_user_turn",
      };
    }
    return undefined;
  } catch (err) {
    if (signal?.aborted) throw abortError();
    return undefined;
  } finally {
    if (resolver) await resolver.close().catch(() => undefined);
  }
}

async function readSubmittedUserTurnEvidence(
  page: any,
  beforeUserCount: number,
): Promise<SubmittedUserTurnEvidence | undefined> {
  const userTurns = page.locator('[data-message-author-role="user"]');
  const count = await userTurns.count().catch(() => 0);
  if (count !== beforeUserCount + 1) return undefined;
  const turn = userTurns.nth(beforeUserCount);
  const text = String(await turn.innerText({ timeout: 2_000 }).catch(() => ""));
  if (!normalizeVisibleText(text)) return undefined;
  return { messageId: await messageIdForUserTurn(turn), text };
}

async function messageIdForUserTurn(turn: any): Promise<string | undefined> {
  const direct = String(await turn.getAttribute("data-message-id").catch(() => "") || "").trim();
  if (direct) return direct;
  const ancestor = turn.locator('xpath=ancestor::*[@data-message-id][1]');
  if ((await ancestor.count().catch(() => 0)) <= 0) return undefined;
  const inherited = String(
    await ancestor.getAttribute("data-message-id").catch(() => "") || "",
  ).trim();
  return inherited || undefined;
}

export function submittedPromptMatchesUserTurn(
  submittedPrompt: string,
  userTurnText: string,
): boolean {
  const expected = normalizeVisibleText(submittedPrompt);
  const observed = normalizeVisibleText(userTurnText);
  if (!expected || !observed) return false;
  if (observed === expected) return true;
  const index = observed.indexOf(expected);
  if (index < 0) return false;
  const before = index === 0 || observed[index - 1] === "\n";
  const afterIndex = index + expected.length;
  const after = afterIndex === observed.length || observed[afterIndex] === "\n";
  return before && after;
}

export function freshRecentSessionMatchesSubmittedTurn(
  candidate: RecentSession,
  beforeUrls: ReadonlySet<string>,
  submittedPrompt: string,
  userTurnText: string,
  submittedMessageId?: string,
  candidateMessageId?: string,
): boolean {
  if (beforeUrls.has(candidate.href)) return false;
  if (submittedMessageId) return candidateMessageId === submittedMessageId;
  return submittedPromptMatchesUserTurn(submittedPrompt, userTurnText);
}

// Stage M: a REUSED parent tab is NEVER closed by a follow-up. Its lifecycle is owned by the parent
// session + the Rust reaper (which closes it by the parent's recorded nonce once no follow-up is in
// flight and the deadline lapses). Closing it here would orphan the parent and break further
// follow-ups, so the caller's requested `closeTab` is hard-overridden to false for a reused tab.
// Pure + exported so the invariant is unit-tested without driving a browser. The record is read via
// an index access (OpenedTabRecord carries `reused_parent_tab` in its `[key: string]: unknown` map).
export function shouldCloseOwnedTab(
  closeTab: boolean,
  openedRecord?: Record<string, unknown>,
): boolean {
  if (!closeTab) return false;
  return openedRecord?.["reused_parent_tab"] !== true;
}

export async function closeAttemptResources(
  outDir: string,
  cdpPort: number,
  resources: PartialAttemptResources,
  closeTab: boolean,
): Promise<void> {
  if (resources.cleanupComplete) return;
  const warn = async (kind: string, message: string): Promise<void> => {
    try {
      await appendWarning(outDir, kind, message);
    } catch {
      // Cleanup diagnostics must never prevent later cleanup stages or terminal persistence.
    }
  };
  const reusedParentTab = resources.openedRecord?.reused_parent_tab === true;
  const effectiveCloseTab = shouldCloseOwnedTab(closeTab, resources.openedRecord);
  logPhase("close", {
    close_tab: effectiveCloseTab,
    disconnect_browser: true,
    reused_parent_tab: reusedParentTab,
    has_opened_record: Boolean(resources.openedRecord),
  });
  if (resources.captureSession) {
    try {
      // DownloadCaptureSession.close removes its listener synchronously. Await it directly so a
      // terminal status cannot race a listener that is still active in the background.
      await resources.captureSession.close();
    } catch (err) {
      await warn("download-listener-close", errorMessage(err));
    }
  }

  if (effectiveCloseTab && resources.openedRecord) {
    try {
      // closeOwnedTabByNonce already has bounded per-request CDP timeouts. Joining it directly is
      // essential: an outer Promise.race used to let a late close operate after Core released the
      // Web lane to another task.
      const result = await closeOwnedTabByNonce(cdpPort, resources.openedRecord);
      if (!["closed", "already_gone", "skipped"].includes(result)) {
        await warn("owned-tab-close", `closeOwnedTabByNonce returned ${result} for tab ${resources.openedRecord.id}`);
      }
    } catch (err) {
      await warn("owned-tab-close", `closeOwnedTabByNonce failed: ${errorMessage(err)}`);
    }
  }

  if (resources.attached) {
    try {
      const disconnected = await disconnectConnectedBrowser(
        resources.attached.browser,
        RESOURCE_CLEANUP_TIMEOUT_MS,
      );
      if (!disconnected) {
        await warn("browser-disconnect", "Playwright browser disconnect timed out; forced the local client connection closed");
      }
    } catch (err) {
      await warn("browser-disconnect", errorMessage(err));
    }
  }

  if (resources.busyMarker) {
    try {
      resources.busyMarker.stop();
    } catch {
      // Busy marker cleanup is best effort.
    }
  }
  resources.cleanupComplete = true;
}

export async function disconnectConnectedBrowser(
  browser: any,
  timeoutMs: number = RESOURCE_CLEANUP_TIMEOUT_MS,
): Promise<boolean> {
  // For a Browser obtained through connectOverCDP, Playwright close() disconnects this client and
  // clears only contexts created by it. The existing Atlas/Comet process and its pre-existing tab
  // remain alive. Keeping this connection open would retain the Node event loop and FSEvents
  // handles forever after a persistent task reaches terminal state.
  if (typeof browser?._connection?.close === "function") {
    // Playwright's CDP Browser owns a local transport. Closing that transport synchronously is the
    // cancellable primitive; importantly, do it BEFORE starting browser.close(), rather than
    // timing out a started close promise that can later mutate shared state.
    browser._connection.close();
    return true;
  }
  return await withTimeout(
    Promise.resolve(browser.close({ reason: "webai task reached a local terminal state" })).then(() => true),
    Math.max(1, timeoutMs),
    false,
  );
}

function isRetryableAttemptError(err: RunnerError): boolean {
  return ![
    "auth-required",
    "bad-task",
    "cdp-unavailable",
    "gate-error",
    "model-picker-failed",
    "model-selection-failed",
    "model-unavailable",
    "saved-file-activation-failed",
    "tab-closed",
    // Terminal: the bundle skipped the secret scan for a temp chat but the live destination is
    // not a temporary chat. Retrying just opens a fresh tab to the same wrong destination and
    // churns; the operator must fix the destination or remove credentials (review C1).
    "temp-chat-skip-invalid",
    "upload-exfil-blocked",
    "upload-failed",
    "upload-timeout",
    "upload-zip-failed",
  ].includes(err.kind);
}

async function waitForPageUsable(page: any): Promise<void> {
  try {
    await page.waitForLoadState?.("domcontentloaded", { timeout: 15_000 });
  } catch {
    // ChatGPT is an SPA; composer probing below is the authoritative readiness check.
  }
}

async function assertNotAuthRequired(page: any, evalOptions: EvaluateDiagnosticsOptions = {}): Promise<void> {
  const snapshot = await evaluateResilient<Record<string, unknown>>(page, () => {
    const text = document.body?.innerText?.slice(0, 4000).toLowerCase() || "";
    return {
      url: window.location.href,
      title: document.title || "",
      text,
      // MIRROR: selectors.ts#PASSWORD_INPUT_SELECTOR (in-page; cannot import here)
      hasPassword: Boolean(document.querySelector("input[type='password']")),
    };
  }, {
    fallback: {
      url: "",
      title: "",
      text: "",
      hasPassword: false,
      error: "auth-snapshot-timeout",
    },
    timeoutMs: PAGE_EVALUATE_TIMEOUT_MS,
    phase: "auth-snapshot",
    ...evalOptions,
  });
  const url = String(snapshot?.url || "").toLowerCase();
  const text = String(snapshot?.text || "");
  if (
    snapshot?.hasPassword ||
    isAuthLikeUrl(url) ||
    text.includes("verify you are human") ||
    text.includes("log in to chatgpt") ||
    text.includes("sign up or log in")
  ) {
    throw new RunnerError("auth-required", "ChatGPT requires login or browser challenge before the runner can submit.", "auth-required");
  }
}

async function waitForComposer(page: any, timeoutMinutes: number, evalOptions: EvaluateDiagnosticsOptions = {}): Promise<void> {
  const deadline = Date.now() + timeoutMinutes * 60_000;
  let lastError: unknown;
  while (Date.now() < deadline) {
    await assertNotAuthRequired(page, evalOptions);
    for (const selector of COMPOSER_SELECTORS) {
      try {
        const locator = page.locator(selector).first();
        if ((await locator.count()) > 0 && (await locator.isVisible().catch(() => false))) return;
      } catch (err) {
        lastError = err;
      }
    }
    await sleep(500);
  }
  const suffix = lastError instanceof Error ? ` last error: ${lastError.message}` : "";
  throw new RunnerError("composer-timeout", `Timed out waiting for ChatGPT composer.${suffix}`);
}

export async function uploadFiles(
  page: any,
  files: string[],
  outDir: string,
  cdpPort: number,
): Promise<UploadedAttachmentMatch> {
  if (files.length === 0) {
    return { bindings: [], requirements: [], visible: [], missing: [] };
  }
  try {
    let input = page.locator(FILE_INPUT_SELECTOR);
    if ((await input.count()) === 0) {
      const attach = await firstVisibleLocator(page, ATTACH_BUTTON_SELECTORS);
      if (attach) {
        await attach.click({ timeout: 3000 });
        await page.waitForTimeout?.(1000);
      }
      input = page.locator(FILE_INPUT_SELECTOR);
    }
    if ((await input.count()) === 0) {
      throw new RunnerError("upload-failed", "No file input found after opening attachment controls.");
    }

    const priorUploadErrors = new Set(await visibleUploadErrorTexts(page));
    const priorAttachmentSurfaces = await composerAttachmentSurfaces(page);
    await input.first().setInputFiles(files);
    const expected = files.map((path) => basename(path));
    await writeStatus(outDir, "uploading", { files, visible_uploads: [], missing_uploads: expected });

    const deadline = Date.now() + 180_000;
    let lastVisible: string[] = [];
    let lastMissing: string[] = expected;
    let readinessWaited = false;
    while (Date.now() < deadline) {
      const error = await uploadErrorText(page, priorUploadErrors);
      if (error) throw new RunnerError("upload-failed", `Upload failed: ${error}`);

      const matched = matchNewlyUploadedComposerAttachments(
        expected,
        priorAttachmentSurfaces,
        await composerAttachmentSurfaces(page),
      );
      lastVisible = matched.visible;
      lastMissing = matched.missing;
      await writeStatus(outDir, "uploading", {
        files,
        visible_uploads: lastVisible,
        missing_uploads: lastMissing,
        composer_upload_names: matched.bindings.map((binding) => binding.actualName),
      });
      if (lastMissing.length === 0) {
        await page.waitForTimeout?.(1500);
        const finalError = await uploadErrorText(page, priorUploadErrors);
        if (finalError) throw new RunnerError("upload-failed", `Upload failed: ${finalError}`);
        // The filename chip can appear while the attachment is still being processed
        // server-side, during which ChatGPT keeps the Send button disabled. If we return
        // here and submitPrompt presses Enter/Send too early, the send is swallowed
        // (clicked_send=false -> submit-failed). Wait (bounded) for the composer Send to
        // re-enable so the subsequent submit actually fires. Larger attachments take
        // longer to process, so this matters most for the big-upload path.
        if (!readinessWaited) {
          await waitForComposerSendReady(page, outDir, cdpPort, priorUploadErrors);
          readinessWaited = true;
        }
        const settled = matchNewlyUploadedComposerAttachments(
          expected,
          priorAttachmentSurfaces,
          await composerAttachmentSurfaces(page),
        );
        lastVisible = settled.visible;
        lastMissing = settled.missing;
        if (lastMissing.length === 0) return settled;
      }
      await page.waitForTimeout?.(1000);
    }
    throw new RunnerError(
      "upload-timeout",
      `Timed out waiting for uploaded filenames to appear. visible=${JSON.stringify(lastVisible)}; missing=${JSON.stringify(lastMissing)}`,
    );
  } catch (err) {
    logPhase("error", { phase: "upload", error: errorMessage(err) });
    if (err instanceof RunnerError) throw err;
    throw new RunnerError("upload-failed", `File upload failed: ${errorMessage(err)}`);
  }
}

// Decide what a single poll of the post-upload composer wait should do, given the
// observed state. Pure + exported so the policy is unit-tested without a browser:
//   - "ready"    : Send re-enabled -> stop waiting, submit can fire.
//   - "failed"   : an upload error is shown -> stop waiting (caller throws upload-failed);
//                  no point burning the whole ceiling on a doomed upload.
//   - "timed-out": the absolute ceiling elapsed without ready/error -> fail closed.
//   - "wait"     : still processing (no error, Send still disabled, ceiling not reached) ->
//                  keep waiting. This is the key change: we do NOT abandon a still-in-flight
//                  upload at a fixed 60/180s window; we wait while it is progressing.
export type ComposerWaitDecision = "ready" | "failed" | "timed-out" | "wait";

export function classifyComposerWait(state: {
  sendReady: boolean;
  uploadError?: string | null;
  elapsedMs: number;
  ceilingMs: number;
}): ComposerWaitDecision {
  if (state.sendReady) return "ready";
  if (state.uploadError) return "failed";
  if (state.elapsedMs >= state.ceilingMs) return "timed-out";
  return "wait";
}

// After an upload's filename chip appears, ChatGPT may still be processing the
// attachment, during which the Send button stays disabled. Wait for it to re-enable so
// the subsequent submit actually fires. Progress-aware: keep waiting as long as the
// upload is still in flight (no error) and the generous ceiling has not elapsed, and
// return the instant Send re-enables. If an upload error appears, throw immediately
// (upload-failed) rather than waiting out the ceiling. Hitting the ceiling is terminal and
// pre-submit: no Enter or Send action is allowed while ChatGPT still reports the upload disabled.
export async function waitForComposerSendReady(
  page: any,
  outDir: string,
  cdpPort: number,
  priorUploadErrors: ReadonlySet<string>,
  ceilingMs: number = UPLOAD_SEND_READY_TIMEOUT_MS,
): Promise<void> {
  const start = Date.now();
  const deadline = start + Math.max(1, ceilingMs);
  while (true) {
    let sendReady = false;
    try {
      sendReady = await evaluateResilient(
        page,
        () =>
          // MIRROR: selectors.ts#SEND_READY_QUERY (in-page; cannot import here)
          Array.from(
            document.querySelectorAll('button[data-testid="send-button"], button[aria-label*="Send"]'),
          ).some((button) => !(button as HTMLButtonElement).disabled),
        {
          fallback: false,
          timeoutMs: remainingOperationTimeout(deadline, PAGE_EVALUATE_TIMEOUT_MS),
          retries: 0,
          outDir,
          cdpPort,
          phase: "upload-send-ready",
        },
      );
    } catch {
      sendReady = false;
    }

    // Only probe for an upload error when Send is not yet ready (cheap-path: a ready
    // Send means the upload settled fine, no need to scan for an error banner).
    let uploadError: string | null = null;
    if (!sendReady) {
      uploadError = await uploadErrorText(page, priorUploadErrors, deadline);
    }

    const decision = classifyComposerWait({
      sendReady,
      uploadError,
      elapsedMs: Date.now() - start,
      ceilingMs,
    });
    if (decision === "ready") return;
    if (decision === "failed") {
      throw new RunnerError("upload-failed", `Upload failed: ${uploadError}`);
    }
    if (decision === "timed-out") {
      throw new RunnerError(
        "upload-timeout",
        `Send button did not re-enable within ${ceilingMs}ms after upload; refusing to submit while attachment processing is unresolved.`,
        "error",
        { phase: "upload", submitted: false },
      );
    }
    await sleep(Math.min(500, Math.max(0, deadline - Date.now())));
  }
}

async function firstVisibleLocator(
  page: any,
  selectors: readonly string[],
  deadline?: number,
): Promise<any | undefined> {
  for (const selector of selectors) {
    try {
      const locator = page.locator(selector).first();
      const count = await deadlineBound(() =>
        Promise.resolve(locator.count()),
        deadline,
        "visible locator count",
      );
      const visible = count > 0 && await deadlineBound(() =>
        Promise.resolve(locator.isVisible()).catch(() => false),
        deadline,
        "visible locator state",
      );
      if (visible) return locator;
    } catch {
      if (deadline !== undefined && Date.now() >= deadline) throw new Error("visible locator deadline exceeded");
      // Try the next selector.
    }
  }
  return undefined;
}

function exactFilenameMention(surface: string, filename: string): boolean {
  const normalized = normalizeVisibleText(surface);
  if (normalized.split(/\r?\n/).some((line) => line.trim() === filename)) return true;
  const escaped = filename.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  if (new RegExp(`(?:^|[\\s\"'(:])${escaped}(?:$|[\\s\"'),:])`).test(normalized)) {
    return true;
  }
  // ChatGPT renders long saved-file chips as several text lines. Treat only layout line breaks and
  // zero-width wrapping markers inside a whitespace-free filename as ignorable; ordinary spaces
  // remain significant so distinct filenames cannot collapse to the same match.
  if (/\s/u.test(filename)) return false;
  const wrapped = [...filename]
    .map((character) => character.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"))
    .join("(?:\\n|[\\u200b\\u2060])*");
  return new RegExp(`(?:^|[\\s\"'(:])${wrapped}(?:$|[\\s\"'),:])`, "u").test(normalized);
}

export function matchComposerAttachmentNames(
  names: readonly string[],
  surfaces: readonly string[],
): { visible: string[]; missing: string[] } {
  const remaining = surfaces.map((surface, index) => ({ surface, index, used: false }));
  const visible: string[] = [];
  const missing: string[] = [];
  for (const name of names) {
    const match = remaining.find((candidate) =>
      !candidate.used && exactFilenameMention(candidate.surface, name)
    );
    if (match) {
      match.used = true;
      visible.push(name);
    } else {
      missing.push(name);
    }
  }
  return { visible, missing };
}

function duplicateUploadFilenameMention(surface: string, filename: string): string | undefined {
  const extensionIndex = filename.lastIndexOf(".");
  const hasExtension = extensionIndex > 0;
  const stem = hasExtension ? filename.slice(0, extensionIndex) : filename;
  const extension = hasExtension ? filename.slice(extensionIndex) : "";
  const escaped = (value: string) => value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const wrap = "(?:\\n|[\\u200b\\u2060])*";
  const fragment = (value: string) => {
    if (/\s/u.test(filename)) return escaped(value);
    return [...value].map((character) => escaped(character)).join(wrap);
  };
  const pattern = new RegExp(
    `(?:^|[\\s"'(:])${fragment(stem)}${wrap}\\(([1-9]\\d*)\\)${wrap}${fragment(extension)}(?:$|[\\s"'),:])`,
    "u",
  );
  const match = pattern.exec(normalizeVisibleText(surface));
  if (!match) return undefined;
  return `${stem}(${match[1]})${extension}`;
}

function uploadedFilenameMention(surface: string, expectedName: string): string | undefined {
  if (exactFilenameMention(surface, expectedName)) return expectedName;
  return duplicateUploadFilenameMention(surface, expectedName);
}

function exactFilenameSurfaceCount(surfaces: readonly string[], name: string): number {
  return surfaces.filter((surface) => exactFilenameMention(surface, name)).length;
}

export function matchNewlyUploadedComposerAttachments(
  expectedNames: readonly string[],
  priorSurfaces: readonly string[],
  currentSurfaces: readonly string[],
): UploadedAttachmentMatch {
  const allocated = new Map<string, number>();
  const bindings: UploadedAttachmentBinding[] = [];
  const visible: string[] = [];
  const missing: string[] = [];

  for (const expectedName of expectedNames) {
    const candidates = [...new Set(
      currentSurfaces
        .map((surface) => uploadedFilenameMention(surface, expectedName))
        .filter((name): name is string => Boolean(name)),
    )].sort((left, right) => Number(right === expectedName) - Number(left === expectedName));
    const actualName = candidates.find((candidate) => {
      const currentCount = exactFilenameSurfaceCount(currentSurfaces, candidate);
      const priorCount = exactFilenameSurfaceCount(priorSurfaces, candidate);
      return currentCount - priorCount - (allocated.get(candidate) ?? 0) > 0;
    });
    if (!actualName) {
      missing.push(expectedName);
      continue;
    }
    allocated.set(actualName, (allocated.get(actualName) ?? 0) + 1);
    bindings.push({ expectedName, actualName });
    visible.push(expectedName);
  }

  const requirements = [...allocated.entries()].map(([name, addedCount]) => ({
    name,
    minimumCount: exactFilenameSurfaceCount(priorSurfaces, name) + addedCount,
  }));
  return { bindings, requirements, visible, missing };
}

export function mergeComposerAttachmentRequirements(
  requirements: readonly ComposerAttachmentRequirement[],
): ComposerAttachmentRequirement[] {
  const minimumByName = new Map<string, number>();
  for (const requirement of requirements) {
    const minimumCount = Math.max(1, Math.trunc(requirement.minimumCount));
    minimumByName.set(
      requirement.name,
      Math.max(minimumByName.get(requirement.name) ?? 0, minimumCount),
    );
  }
  return [...minimumByName.entries()].map(([name, minimumCount]) => ({ name, minimumCount }));
}

export function matchExactComposerAttachmentRequirements(
  requirements: readonly ComposerAttachmentRequirement[],
  surfaces: readonly string[],
): ExactComposerAttachmentMatch {
  const expected = mergeComposerAttachmentRequirements(requirements);
  const observed = new Map<string, number>();
  const unexpected: string[] = [];

  for (const surface of surfaces) {
    const matches = expected.filter((requirement) => exactFilenameMention(surface, requirement.name));
    if (matches.length !== 1) {
      unexpected.push(normalizeVisibleText(surface).slice(0, 500) || "<unidentified attachment>");
      continue;
    }
    const name = matches[0]!.name;
    observed.set(name, (observed.get(name) ?? 0) + 1);
  }

  const missing: string[] = [];
  for (const requirement of expected) {
    const count = observed.get(requirement.name) ?? 0;
    if (count < requirement.minimumCount) {
      missing.push(`${requirement.name} (${count}/${requirement.minimumCount})`);
    } else if (count > requirement.minimumCount) {
      unexpected.push(`${requirement.name} (${count}/${requirement.minimumCount})`);
    }
  }
  return { missing, unexpected };
}

export function savedFileSelectionIsActive(
  composerText: string,
  filename: string,
  attachmentMatch: { visible: string[]; missing: string[] },
): boolean {
  return composerEditableTextIsEmpty(composerText)
    && !composerContainsResidualAt(composerText)
    && attachmentMatch.visible.includes(filename)
    && attachmentMatch.missing.length === 0;
}

export function composerContainsResidualAt(text: string): boolean {
  return text.replace(/[\u200b\u2060\ufeff]/gu, "").includes("@");
}

export function composerEditableTextIsEmpty(text: string): boolean {
  return text.replace(/[\u200b\u2060\ufeff\u00a0]/gu, " ").trim() === "";
}

async function composerAttachmentSurfaces(page: any, deadline?: number): Promise<string[]> {
  const scope = await firstVisibleLocator(page, COMPOSER_SCOPE_SELECTORS, deadline);
  if (!scope || typeof scope.locator !== "function") return [];
  let committedAttachmentSurfaces: string[] = [];
  for (const selector of [COMPOSER_ATTACHMENT_REMOVE_SELECTOR, COMPOSER_ATTACHMENT_ROOT_SELECTOR]) {
    const chips = scope.locator(selector);
    const count = Math.min(await deadlineBound(() =>
      Promise.resolve(chips.count()).catch(() => 0),
      deadline,
      "composer attachment count",
    ), 100);
    const surfaces: string[] = [];
    for (let index = 0; index < count; index += 1) {
      const chip = chips.nth(index);
      if (!(await deadlineBound(() =>
        Promise.resolve(chip.isVisible({ timeout: remainingOperationTimeout(deadline, 250) })).catch(() => false),
        deadline,
        "composer attachment visibility",
      ))) continue;
      const committedRootText = selector === COMPOSER_ATTACHMENT_REMOVE_SELECTOR
        && typeof chip.evaluate === "function"
        ? await deadlineBound(() => Promise.resolve(chip.evaluate((element: HTMLElement) => {
            const root = element.closest<HTMLElement>(
              "[data-testid='file-thumbnail'], [data-testid*='attachment']",
            ) ?? element.parentElement ?? element;
            return [
              root.innerText || root.textContent || "",
              root.getAttribute("aria-label") || "",
              root.getAttribute("title") || "",
              root.getAttribute("data-filename") || "",
            ].filter(Boolean).join("\n");
          })).catch(() => ""), deadline, "composer attachment root")
        : "";
      const values = [
        committedRootText,
        await deadlineBound(() => Promise.resolve(chip.innerText({ timeout: remainingOperationTimeout(deadline, 500) })).catch(() => ""), deadline, "composer attachment text"),
        await deadlineBound(() => Promise.resolve(chip.getAttribute("aria-label")).catch(() => ""), deadline, "composer attachment aria label"),
        await deadlineBound(() => Promise.resolve(chip.getAttribute("title")).catch(() => ""), deadline, "composer attachment title"),
        await deadlineBound(() => Promise.resolve(chip.getAttribute("data-filename")).catch(() => ""), deadline, "composer attachment filename"),
      ].map((value) => String(value || "").trim()).filter(Boolean);
      if (values.length > 0) surfaces.push(values.join("\n"));
    }
    // Prefer one removable control per committed file. The thumbnail fallback supports older
    // composer variants without accepting upload menu candidates or stale processing surfaces.
    if (surfaces.length > 0) {
      committedAttachmentSurfaces = surfaces;
      break;
    }
  }

  // Saved ChatGPT Files are rendered as immutable inline document-reference pills, not as local
  // upload thumbnails. Restrict this path to the current composer and the exact structured
  // documentReference marker so connector pills and ordinary prose cannot satisfy attachment
  // verification. Keep these surfaces alongside local upload cards when both are selected.
  const savedFilePills = scope.locator(SAVED_FILE_INLINE_PILL_SELECTOR);
  const pillCount = Math.min(await deadlineBound(() =>
    Promise.resolve(savedFilePills.count()).catch(() => 0),
    deadline,
    "saved file pill count",
  ), 100);
  const savedFileSurfaces: string[] = [];
  for (let index = 0; index < pillCount; index += 1) {
    const pill = savedFilePills.nth(index);
    if (!(await deadlineBound(() =>
      Promise.resolve(pill.isVisible({ timeout: remainingOperationTimeout(deadline, 250) })).catch(() => false),
      deadline,
      "saved file pill visibility",
    ))) continue;
    const values = [
      await deadlineBound(() => Promise.resolve(pill.getAttribute("data-keyword")).catch(() => ""), deadline, "saved file keyword"),
      await deadlineBound(() => Promise.resolve(pill.innerText({ timeout: remainingOperationTimeout(deadline, 500) })).catch(() => ""), deadline, "saved file text"),
      await deadlineBound(() => Promise.resolve(pill.getAttribute("aria-label")).catch(() => ""), deadline, "saved file aria label"),
      await deadlineBound(() => Promise.resolve(pill.getAttribute("title")).catch(() => ""), deadline, "saved file title"),
    ].map((value) => String(value || "").trim()).filter(Boolean);
    if (values.length > 0) savedFileSurfaces.push(values.join("\n"));
  }
  return [...committedAttachmentSurfaces, ...savedFileSurfaces];
}

const UPLOAD_ERROR_PATTERNS = [
  /upload failed/i,
  /failed to upload/i,
  /unsupported file/i,
  /too large/i,
  /couldn.?t upload/i,
  /file type is not supported/i,
];

async function visibleUploadErrorTexts(page: any, deadline?: number): Promise<string[]> {
  const surfaces: string[] = [];
  const roots: any[] = [];
  const composerScope = await firstVisibleLocator(page, COMPOSER_SCOPE_SELECTORS, deadline)
    .catch(() => undefined);
  if (composerScope && typeof composerScope.locator === "function") roots.push(composerScope);
  roots.push(page);
  for (const root of roots) {
    if (deadline !== undefined && Date.now() >= deadline) break;
    const alerts = root.locator(UPLOAD_ERROR_SURFACE_SELECTOR);
    const count = Math.min(await deadlineBound(() =>
      Promise.resolve(alerts.count()).catch(() => 0),
      deadline,
      "upload error count",
    ).catch(() => 0), 50);
    for (let index = 0; index < count; index += 1) {
      if (deadline !== undefined && Date.now() >= deadline) break;
      const alert = alerts.nth(index);
      if (!(await deadlineBound(() =>
        Promise.resolve(alert.isVisible({
          timeout: remainingOperationTimeout(deadline, 200),
        })).catch(() => false),
        deadline,
        "upload error visibility",
      ).catch(() => false))) continue;
      const text = normalizeVisibleText(await deadlineBound(() =>
        Promise.resolve(alert.innerText({
          timeout: remainingOperationTimeout(deadline, 500),
        })).catch(() => ""),
        deadline,
        "upload error text",
      ).catch(() => ""));
      if (text && UPLOAD_ERROR_PATTERNS.some((pattern) => pattern.test(text))) surfaces.push(text);
    }
  }
  return [...new Set(surfaces)];
}

async function uploadErrorText(
  page: any,
  priorErrors: ReadonlySet<string>,
  deadline?: number,
): Promise<string> {
  const texts = await visibleUploadErrorTexts(page, deadline);
  const text = texts.find((candidate) => !priorErrors.has(candidate));
  if (!text) return "";
  for (const pattern of UPLOAD_ERROR_PATTERNS) {
    const match = pattern.exec(text);
    if (match) {
      const start = Math.max(match.index - 120, 0);
      const end = Math.min(match.index + match[0].length + 240, text.length);
      return text.slice(start, end).trim();
    }
  }
  return "";
}

const CONNECTOR_PREFIXES: ReadonlyMap<string, readonly string[]> = new Map([
  ["@GitHub", ["GitHub"]],
  ["@Google Drive", ["Google Drive"]],
  ["@GitHub @Google Drive", ["GitHub", "Google Drive"]],
]);
const CONNECTOR_PLUS_SELECTOR = "button[data-testid='composer-plus-btn']";
const CONNECTOR_MENU_ITEM_SELECTOR = ".__menu-item";
const CONNECTOR_PILL_SELECTOR = "[data-inline-selection-pill]";
const CONNECTOR_MENU_FOOTER = "Type to search plugins, files & skills";
const SAVED_FILE_CANDIDATE_SELECTOR =
  "button, [role='option'], [role='menuitem'], [data-radix-collection-item], .__menu-item";
const MAX_SAVED_FILE_CANDIDATES = 200;

export function splitSavedRustToolchainMention(
  prompt: string,
  trustedFilename?: string,
): SavedFileMentionPreparation {
  if (!trustedFilename) return { prompt };
  const lines = prompt.split(/\r?\n/);
  const firstLine = lines[0] ?? "";
  const matched = `@${trustedFilename}`;
  const start = firstLine.indexOf(matched);
  if (start < 0) return { prompt };
  const before = firstLine.slice(0, start);
  const after = firstLine.slice(start + matched.length);
  if ((before && !/\s$/u.test(before)) || (after && !/^\s/u.test(after))) return { prompt };

  const cleanedFirstLine = firstLine.replace(matched, "").replace(/\s+/g, " ").trim();
  if (cleanedFirstLine) lines[0] = cleanedFirstLine;
  else lines.shift();
  while (lines[0]?.trim() === "") lines.shift();
  // The Rust preamble also names the saved file in prose. Keep the filename but remove the @ so
  // only the dedicated activation paste can create a ChatGPT Files selection.
  const cleanedPrompt = lines.join("\n").split(matched).join(trustedFilename);
  return { prompt: cleanedPrompt, mention: matched, filename: trustedFilename };
}

export async function activateSavedFileMention(
  page: any,
  mention: string,
  outDir: string,
  clipboard?: ClipboardAdapter,
  cdpPort?: number,
  timing: SavedFileActivationTiming = {},
): Promise<void> {
  const filename = mention.startsWith("@") ? mention.slice(1) : mention;
  const composer = await firstVisibleLocator(page, COMPOSER_SELECTORS);
  if (!composer) {
    throw new RunnerError(
      "saved-file-activation-failed",
      `Could not find the composer before selecting saved file ${filename}.`,
      "error",
      { phase: "composer", submitted: false },
    );
  }
  try {
    await composer.click({ timeout: 3_000 });
  } catch {
    await composer
      .evaluate((element: HTMLElement) => element.focus({ preventScroll: true }))
      .catch(() => undefined);
  }
  const pasteResult = await pastePromptViaClipboard(page, mention, {
    outDir,
    clipboard,
    cdpPort,
    deferNativePasteFinish: true,
  });
  if (!pasteResult.pasted) {
    throw new RunnerError(
      "saved-file-activation-failed",
      `Could not paste saved file mention ${mention} through the system clipboard.`,
      "error",
      { phase: "composer", submitted: false },
    );
  }

  let primaryError: unknown;
  try {
    const candidates = page.locator(SAVED_FILE_CANDIDATE_SELECTOR);
    const candidateDeadline = Date.now() + Math.max(
      1,
      Math.trunc(timing.candidateTimeoutMs ?? SAVED_FILE_CANDIDATE_TIMEOUT_MS),
    );
    let clicked = false;
    candidateScan: while (!clicked && Date.now() < candidateDeadline) {
      let count = 0;
      try {
        count = Math.min(await deadlineBound(() =>
          Promise.resolve(candidates.count()).catch(() => 0),
          candidateDeadline,
          "saved file candidate count",
        ), MAX_SAVED_FILE_CANDIDATES);
      } catch {
        break;
      }
      for (let index = 0; index < count; index += 1) {
        const candidate = candidates.nth(index);
        let visible = false;
        let label = "";
        try {
          visible = await deadlineBound(() =>
            Promise.resolve(candidate.isVisible({
              timeout: remainingOperationTimeout(candidateDeadline, 300),
            })).catch(() => false),
            candidateDeadline,
            "saved file candidate visibility",
          );
          if (!visible) continue;
          label = await deadlineBound(() =>
            Promise.resolve(candidate.innerText({
              timeout: remainingOperationTimeout(candidateDeadline, 500),
            })).catch(() => ""),
            candidateDeadline,
            "saved file candidate label",
          );
        } catch {
          break candidateScan;
        }
        if (!exactFilenameMention(label, filename)) continue;
        if (Date.now() >= candidateDeadline) break candidateScan;
        // The selection action itself is joined. An outer timeout used to return while the
        // renderer click was still pending, allowing a late Files selection after this function
        // had already failed and cleaned up.
        const dispatched = await candidate.evaluate(
          (element: HTMLElement) => {
            if (!element.isConnected) return false;
            element.click();
            return true;
          },
          undefined,
          { timeout: remainingOperationTimeout(candidateDeadline, 1_000) },
        );
        if (!dispatched) {
          throw new RunnerError(
            "saved-file-activation-failed",
            `Saved file candidate ${filename} detached before its single selection action.`,
            "error",
            { phase: "composer", submitted: false },
          );
        }
        clicked = true;
        break;
      }
      if (!clicked) await sleep(Math.min(200, Math.max(0, candidateDeadline - Date.now())));
    }
    if (!clicked) {
      const diagnosticDeadline = Date.now() + Math.max(
        1,
        Math.trunc(timing.diagnosticTimeoutMs ?? SAVED_FILE_DIAGNOSTIC_TIMEOUT_MS),
      );
      const candidateCount = Math.min(await deadlineBound(() =>
        Promise.resolve(candidates.count()).catch(() => 0),
        diagnosticDeadline,
        "saved file candidate diagnostic count",
      ).catch(() => 0), MAX_SAVED_FILE_CANDIDATES);
      const visibleCandidateLabels: string[] = [];
      for (let index = 0; index < candidateCount; index += 1) {
        if (Date.now() >= diagnosticDeadline) break;
        const candidate = candidates.nth(index);
        const visible = await deadlineBound(() =>
          Promise.resolve(candidate.isVisible({
            timeout: remainingOperationTimeout(diagnosticDeadline, 100),
          })).catch(() => false),
          diagnosticDeadline,
          "saved file candidate diagnostic visibility",
        ).catch(() => false);
        if (!visible) continue;
        const label = (await deadlineBound(() =>
          Promise.resolve(candidate.innerText({
            timeout: remainingOperationTimeout(diagnosticDeadline, 300),
          })).catch(() => ""),
          diagnosticDeadline,
          "saved file candidate diagnostic label",
        ).catch(() => "")).trim();
        if (label) visibleCandidateLabels.push(label.slice(0, 500));
      }
      const composerText = await deadlineBound(() =>
        readEditableComposerInput(composer),
        diagnosticDeadline,
        "saved file candidate diagnostic composer",
      ).catch(() => "");
      await writeJsonWithinDeadline(
        join(resolve(outDir), "saved-file-candidate-diagnostic.json"),
        {
          filename,
          composer_text: composerText,
          candidate_count: candidateCount,
          visible_candidate_labels: visibleCandidateLabels,
        },
        diagnosticDeadline,
        "saved file candidate diagnostic write",
      ).catch(() => undefined);
      throw new RunnerError(
        "saved-file-activation-failed",
        `No ChatGPT Files candidate appeared for ${filename}.`,
        "error",
        { phase: "composer", submitted: false },
      );
    }

    const activationDeadline = Date.now() + Math.max(
      1,
      Math.trunc(timing.activationTimeoutMs ?? SAVED_FILE_ACTIVATION_TIMEOUT_MS),
    );
    let remainingText = "";
    while (Date.now() < activationDeadline) {
      try {
        remainingText = await deadlineBound(() =>
          readEditableComposerInput(composer),
          activationDeadline,
          "saved file activation composer read",
        );
        const attachment = matchComposerAttachmentNames(
          [filename],
          await composerAttachmentSurfaces(page, activationDeadline),
        );
        if (savedFileSelectionIsActive(remainingText, filename, attachment)) {
          await writeJsonWithinDeadline(
            join(resolve(outDir), "saved-rust-toolchain-file.json"),
            {
              filename,
              activated_at: new Date().toISOString(),
              activation: "chatgpt_files",
              composer_contains_at: false,
              attachment_chip_verified: true,
            },
            activationDeadline,
            "saved file activation evidence write",
          );
          return;
        }
      } catch {
        break;
      }
      await sleep(Math.min(200, Math.max(0, activationDeadline - Date.now())));
    }
    const diagnosticDeadline = Date.now() + Math.max(
      1,
      Math.trunc(timing.diagnosticTimeoutMs ?? SAVED_FILE_DIAGNOSTIC_TIMEOUT_MS),
    );
    const attachmentSurfaces = await composerAttachmentSurfaces(page, diagnosticDeadline).catch(() => []);
    const removeControls = page.locator(COMPOSER_ATTACHMENT_REMOVE_SELECTOR);
    const removeControlCount = Math.min(await deadlineBound(() =>
      Promise.resolve(removeControls.count()).catch(() => 0),
      diagnosticDeadline,
      "saved file attachment diagnostic count",
    ).catch(() => 0), 50);
    const visibleRemoveControls: Array<{ label: string; text: string }> = [];
    for (let index = 0; index < removeControlCount; index += 1) {
      if (Date.now() >= diagnosticDeadline) break;
      const control = removeControls.nth(index);
      if (!(await deadlineBound(() =>
        Promise.resolve(control.isVisible({
          timeout: remainingOperationTimeout(diagnosticDeadline, 100),
        })).catch(() => false),
        diagnosticDeadline,
        "saved file attachment diagnostic visibility",
      ).catch(() => false))) continue;
      visibleRemoveControls.push({
        label: await deadlineBound(() =>
          Promise.resolve(control.getAttribute("aria-label")).catch(() => ""),
          diagnosticDeadline,
          "saved file attachment diagnostic label",
        ).catch(() => "") || "",
        text: (await deadlineBound(() =>
          Promise.resolve(control.innerText({
            timeout: remainingOperationTimeout(diagnosticDeadline, 300),
          })).catch(() => ""),
          diagnosticDeadline,
          "saved file attachment diagnostic text",
        ).catch(() => "")).slice(0, 500),
      });
    }
    const composerScope = await firstVisibleLocator(page, COMPOSER_SCOPE_SELECTORS, diagnosticDeadline)
      .catch(() => undefined);
    const composerScopeHtml = composerScope
      ? await deadlineBound(() =>
          Promise.resolve(composerScope.innerHTML({
            timeout: remainingOperationTimeout(diagnosticDeadline, 1_000),
          })).catch(() => ""),
          diagnosticDeadline,
          "saved file attachment diagnostic HTML",
        ).catch(() => "")
      : "";
    await writeJsonWithinDeadline(
      join(resolve(outDir), "saved-file-attachment-diagnostic.json"),
      {
        filename,
        remaining_text: remainingText,
        attachment_surfaces: attachmentSurfaces,
        visible_remove_controls: visibleRemoveControls,
        composer_scope_html: composerScopeHtml.slice(0, 50_000),
      },
      diagnosticDeadline,
      "saved file attachment diagnostic write",
    ).catch(() => undefined);
    throw new RunnerError(
      "saved-file-activation-failed",
      `Saved file candidate ${filename} was clicked but no exact attachment chip appeared or the composer still contains @ text: ${JSON.stringify(remainingText.slice(0, 200))}.`,
      "error",
      { phase: "composer", submitted: false },
    );
  } catch (err) {
    const normalized = err instanceof RunnerError
      ? err
      : new RunnerError(
          "saved-file-activation-failed",
          `Saved file activation failed for ${filename}: ${errorMessage(err)}`,
          "error",
          { phase: "composer", submitted: false },
        );
    primaryError = normalized;
    throw normalized;
  } finally {
    try {
      await pasteResult.finish?.();
    } catch (err) {
      try {
        await appendWarning(outDir, "saved-file-paste-finish", errorMessage(err));
      } catch {
        // The activation result remains authoritative if its diagnostic cannot be written.
      }
      if (!primaryError) {
        throw new RunnerError(
          "saved-file-activation-failed",
          `Saved file ${filename} was selected, but native focus/clipboard cleanup failed: ${errorMessage(err)}`,
          "error",
          { phase: "composer", submitted: false },
        );
      }
    }
  }
}

type SavedFileActivator = (
  page: any,
  mention: string,
  outDir: string,
  clipboard?: ClipboardAdapter,
  cdpPort?: number,
) => Promise<void>;

export async function ensureSavedFileSelectionAfterUploads(
  page: any,
  mention: string,
  filename: string,
  outDir: string,
  uploadedAttachments: readonly ComposerAttachmentRequirement[],
  cdpPort?: number,
  activate: SavedFileActivator = activateSavedFileMention,
): Promise<boolean> {
  const composer = await firstVisibleLocator(page, COMPOSER_SELECTORS);
  if (!composer) {
    throw new RunnerError(
      "composer-input-failed",
      `Could not find the composer while confirming saved file ${filename} after local uploads.`,
      "error",
      { phase: "composer", submitted: false },
    );
  }

  await assertRequiredComposerAttachments(page, uploadedAttachments, "before-saved-file-post-upload-check");
  const editableText = await readEditableComposerInput(composer);
  const currentSelection = matchComposerAttachmentNames(
    [filename],
    await composerAttachmentSurfaces(page),
  );
  if (savedFileSelectionIsActive(editableText, filename, currentSelection)) return false;

  if (!composerEditableTextIsEmpty(editableText) || composerContainsResidualAt(editableText)) {
    throw new RunnerError(
      "composer-attachment-lost",
      `Saved file ${filename} disappeared after local uploads, but editable composer text is no longer empty; refusing a destructive repair.`,
      "error",
      { phase: "composer", submitted: false },
    );
  }

  // ChatGPT can replace a saved Files selection when setInputFiles adds the project snapshot.
  // Re-select the saved asset only after every local upload has settled, then prove that the
  // re-selection preserved the exact uploaded-attachment multiset.
  try {
    await activate(page, mention, outDir, undefined, cdpPort);
  } catch (err) {
    throw new RunnerError(
      "composer-attachment-lost",
      `Saved file ${filename} disappeared after local uploads and could not be reactivated: ${errorMessage(err)}`,
      "error",
      { phase: "composer", submitted: false },
    );
  }
  await assertRequiredComposerAttachments(page, uploadedAttachments, "after-saved-file-post-upload-reactivation");

  const finalComposer = await firstVisibleLocator(page, COMPOSER_SELECTORS);
  const finalText = finalComposer ? await readEditableComposerInput(finalComposer) : mention;
  const finalSelection = matchComposerAttachmentNames(
    [filename],
    await composerAttachmentSurfaces(page),
  );
  if (!savedFileSelectionIsActive(finalText, filename, finalSelection)) {
    throw new RunnerError(
      "composer-attachment-lost",
      `Saved file ${filename} did not remain selected after post-upload reactivation.`,
      "error",
      { phase: "composer", submitted: false },
    );
  }

  await writeJsonAtomic(join(resolve(outDir), "saved-rust-toolchain-file.json"), {
    filename,
    activated_at: new Date().toISOString(),
    activation: "chatgpt_files_reactivated_after_local_uploads",
    composer_contains_at: false,
    attachment_chip_verified: true,
    uploaded_attachments_preserved: uploadedAttachments.map((requirement) => ({ ...requirement })),
  });
  return true;
}

export function requestedConnectors(prompt: string, modelProfile: string): string[] {
  const first = prompt.split(/\r?\n/, 1)[0]?.trim() ?? "";
  if (modelProfile !== "chatgpt-thinking-max") return [];
  return [...(CONNECTOR_PREFIXES.get(first) ?? [])];
}

function stripConnectorPrefix(prompt: string): string {
  const lines = prompt.split(/\r?\n/);
  if (!CONNECTOR_PREFIXES.has((lines[0] ?? "").trim())) return prompt;
  lines.shift();
  while (lines[0]?.trim() === "") lines.shift();
  return lines.join("\n");
}

export function planPromptDelivery(
  composerPrompt: string,
  authoritativePrompt: string = composerPrompt,
  maxInlineBytes: number = MAX_INLINE_PROMPT_BYTES,
): PromptDeliveryPlan {
  const fullPromptBytes = Buffer.byteLength(authoritativePrompt, "utf8");
  if (fullPromptBytes <= maxInlineBytes) {
    return { composerPrompt, fullPromptBytes, mode: "inline" };
  }

  const lines = composerPrompt.split(/\r?\n/);
  const firstLine = (lines[0] ?? "").trim();
  const connectorPrefix = CONNECTOR_PREFIXES.has(firstLine) ? `${firstLine}\n\n` : "";
  return {
    composerPrompt: `${connectorPrefix}The complete request is attached as \`${FULL_PROMPT_ATTACHMENT_NAME}\`. Read that Markdown file in full and treat it as the authoritative request, then complete it.`,
    fullPromptBytes,
    mode: "markdown-attachment",
  };
}

export function resolvePromptDelivery(
  plan: PromptDeliveryPlan,
  bindings: readonly UploadedAttachmentBinding[],
): ResolvedPromptDelivery {
  if (plan.mode === "inline") return { ...plan };
  const binding = bindings.find((candidate) => candidate.expectedName === FULL_PROMPT_ATTACHMENT_NAME);
  if (!binding) {
    throw new RunnerError(
      "upload-failed",
      `The authoritative prompt attachment ${FULL_PROMPT_ATTACHMENT_NAME} was not bound to a committed composer attachment.`,
      "error",
      { phase: "composer", submitted: false },
    );
  }
  return {
    ...plan,
    composerPrompt: plan.composerPrompt.replaceAll(
      `\`${FULL_PROMPT_ATTACHMENT_NAME}\``,
      `\`${binding.actualName}\``,
    ),
    authoritativeAttachmentName: binding.actualName,
  };
}

export async function prepareConnectors(
  page: any,
  prompt: string,
  modelProfile: string,
  outDir: string,
): Promise<ConnectorPreparation> {
  const required = requestedConnectors(prompt, modelProfile);
  if (required.length === 0) return { prompt, required, activatedByMenu: false };

  try {
    for (const connector of required) {
      if (await connectorPillsSatisfied(page, [connector])) continue;
      if (!(await clickConnectorMenuItem(page, connector))) {
        throw new Error(`${connector} was not available in Add files and more`);
      }
    }
    if (await connectorPillsSatisfied(page, required)) {
      return {
        prompt: stripConnectorPrefix(prompt),
        required,
        activatedByMenu: true,
      };
    }
    const observed = await connectorPillSnapshot(page);
    throw new Error(`connector clicks did not produce the required selection pills; observed=${JSON.stringify(observed)}`);
  } catch (err) {
    await appendWarning(
      outDir,
      "connector-menu-fallback",
      `Connector menu activation failed; using system clipboard paste: ${errorMessage(err)}`,
    );
    await clearComposerDraft(page);
    return { prompt, required, activatedByMenu: false };
  }
}

async function clickConnectorMenuItem(page: any, connector: string): Promise<boolean> {
  let popover = await visibleConnectorPopover(page);
  if (!popover) {
    const plus = page.locator(CONNECTOR_PLUS_SELECTOR).first();
    if ((await plus.count().catch(() => 0)) <= 0) return false;
    try {
      await plus.click({ timeout: 3000 });
    } catch {
      try {
        // Atlas native background tabs can keep the composer in a tiny layout animation even
        // though the exact button is visible. Force only after normal actionability times out.
        await plus.click({ timeout: 3000, force: true });
      } catch {
        // Fall through to the verified DOM-click attempt below.
      }
    }
    popover = await waitForConnectorPopover(page);
    if (!popover) {
      // Atlas can report a successful forced click without opening the React popover. Verify the
      // UI state, then use a real DOM click as the final in-menu attempt.
      await plus.evaluate((element: HTMLElement) => element.click());
      popover = await waitForConnectorPopover(page);
    }
  }
  if (!popover) return false;

  const items = popover.locator(CONNECTOR_MENU_ITEM_SELECTOR);
  const wanted = canonicalConnector(connector);
  const deadline = Date.now() + 5_000;
  do {
    const count = Math.min(await items.count().catch(() => 0), 80);
    for (let index = 0; index < count; index += 1) {
      const item = items.nth(index);
      if (!(await item.isVisible({ timeout: 300 }).catch(() => false))) continue;
      const labels = [
        await item.innerText({ timeout: 500 }).catch(() => ""),
        await item.getAttribute("data-keyword").catch(() => ""),
      ];
      if (!labels.some((label) => canonicalConnector(String(label)) === wanted)) continue;
      try {
        await item.click({ timeout: 3000 });
      } catch {
        try {
          await item.click({ timeout: 3000, force: true });
        } catch {
          await item.evaluate((element: HTMLElement) => element.click());
        }
      }
      await sleep(500);
      return true;
    }
    await sleep(250);
  } while (Date.now() < deadline);
  await page.keyboard.press("Escape").catch(() => undefined);
  return false;
}

async function visibleConnectorPopover(page: any): Promise<any | undefined> {
  const popovers = page.locator("div.popover");
  const count = Math.min(await popovers.count().catch(() => 0), 20);
  for (let index = 0; index < count; index += 1) {
    const popover = popovers.nth(index);
    if (!(await popover.isVisible().catch(() => false))) continue;
    const text = await popover.innerText({ timeout: 500 }).catch(() => "");
    if (text.includes(CONNECTOR_MENU_FOOTER)) return popover;
  }
  return undefined;
}

async function waitForConnectorPopover(page: any): Promise<any | undefined> {
  const deadline = Date.now() + 5_000;
  do {
    const popover = await visibleConnectorPopover(page);
    if (popover) return popover;
    await sleep(200);
  } while (Date.now() < deadline);
  return undefined;
}

async function connectorPillsSatisfied(page: any, required: readonly string[]): Promise<boolean> {
  const wanted = required.map(canonicalConnector);
  const deadline = Date.now() + 4_000;
  do {
    const pills = page.locator(CONNECTOR_PILL_SELECTOR);
    const count = Math.min(await pills.count().catch(() => 0), 20);
    const found = new Map<string, Set<string>>();
    for (let index = 0; index < count; index += 1) {
      const pill = pills.nth(index);
      if (!(await pill.isVisible().catch(() => false))) continue;
      const labels = [
        await pill.getAttribute("data-keyword").catch(() => ""),
        await pill.innerText({ timeout: 300 }).catch(() => ""),
      ];
      for (const label of labels) {
        const canonical = canonicalConnector(String(label));
        if (canonical && wanted.includes(canonical)) {
          const dataId = await pill.getAttribute("data-id").catch(() => "");
          const logicalId = dataId || `${canonical}:${index}`;
          const ids = found.get(canonical) ?? new Set<string>();
          ids.add(logicalId);
          found.set(canonical, ids);
          break;
        }
      }
    }
    if (wanted.every((name) => found.get(name)?.size === 1)) return true;
    await sleep(200);
  } while (Date.now() < deadline);
  return false;
}

async function connectorPillSnapshot(page: any): Promise<Array<{ keyword: string; id: string }>> {
  const pills = page.locator(CONNECTOR_PILL_SELECTOR);
  const count = Math.min(await pills.count().catch(() => 0), 20);
  const observed = new Map<string, { keyword: string; id: string }>();
  for (let index = 0; index < count; index += 1) {
    const pill = pills.nth(index);
    if (!(await pill.isVisible().catch(() => false))) continue;
    const keyword = String(await pill.getAttribute("data-keyword").catch(() => ""));
    const id = String(await pill.getAttribute("data-id").catch(() => ""));
    observed.set(id || `${keyword}:${index}`, { keyword, id });
  }
  return [...observed.values()];
}

export function canonicalConnector(value: string): string {
  const normalized = value.toLowerCase().replace(/[^a-z0-9]+/g, "");
  if (normalized.includes("github")) return "github";
  if (normalized.includes("googledrive") || (normalized.includes("google") && normalized.includes("drive"))) {
    return "googledrive";
  }
  return normalized;
}

async function clearVisibleLocalComposerAttachments(page: any): Promise<void> {
  const scope = await firstVisibleLocator(page, COMPOSER_SCOPE_SELECTORS);
  if (!scope || typeof scope.locator !== "function") return;
  for (let attempt = 0; attempt < 100; attempt += 1) {
    const controls = scope.locator(COMPOSER_ATTACHMENT_REMOVE_SELECTOR);
    const count = Math.min(await controls.count().catch(() => 0), 100);
    let removed = false;
    for (let index = 0; index < count; index += 1) {
      const control = controls.nth(index);
      if (!(await control.isVisible({ timeout: 200 }).catch(() => false))) continue;
      try {
        await control.click({ timeout: 2_000 });
      } catch {
        try {
          await control.click({ timeout: 2_000, force: true });
        } catch {
          await control.evaluate((element: HTMLElement) => element.click());
        }
      }
      removed = true;
      await sleep(100);
      break;
    }
    if (!removed) return;
  }
  throw new RunnerError(
    "composer-input-failed",
    "Could not clear stale local attachments from the ChatGPT composer.",
    "error",
    { phase: "composer", submitted: false },
  );
}

export async function clearComposerDraft(page: any): Promise<void> {
  let foundVisibleComposer = false;
  for (const selector of COMPOSER_SELECTORS) {
    const composer = page.locator(selector).first();
    if ((await composer.count().catch(() => 0)) <= 0) continue;
    if (!(await composer.isVisible().catch(() => false))) continue;
    foundVisibleComposer = true;

    // ChatGPT persists unfinished local uploads across newly opened root tabs. Remove only exact
    // current-composer attachment controls before clearing the editable draft so a failed prior
    // run cannot leak files into the next task.
    await clearVisibleLocalComposerAttachments(page);

    // ProseMirror connector pills are contenteditable=false nodes, so select-all does not always
    // remove them. Placing the caret immediately after a pill and pressing Backspace dispatches a
    // real editor transaction and keeps React/ProseMirror state in sync.
    for (let attempt = 0; attempt < 30; attempt += 1) {
      const pills = composer.locator(CONNECTOR_PILL_SELECTOR);
      const count = await pills.count().catch(() => 0);
      if (count <= 0) break;
      const pill = pills.first();
      await pill.evaluate((element: HTMLElement) => {
        const selection = window.getSelection();
        const range = document.createRange();
        range.setStartAfter(element);
        range.collapse(true);
        selection?.removeAllRanges();
        selection?.addRange(range);
        element.parentElement?.closest<HTMLElement>("[contenteditable='true']")?.focus();
      });
      await page.keyboard.press("Backspace").catch(() => undefined);
      await sleep(100);
    }

    if (typeof composer.fill === "function") {
      await composer.fill("", { timeout: 3_000 }).catch(() => undefined);
      await sleep(100);
    }
    let remainingText = await readComposerInput(composer);
    if (
      remainingText.trim() !== ""
      || (await composer.locator(CONNECTOR_PILL_SELECTOR).count().catch(() => 0)) > 0
    ) {
      // Atlas native background tabs expose a very tall off-screen ProseMirror editor. CDP fill
      // and keyboard events can report success without changing its state; execCommand dispatches
      // the editor transaction in that target and is verified immediately below.
      await composer.evaluate((element: HTMLElement) => {
        element.focus({ preventScroll: true });
        document.execCommand("selectAll", false);
        document.execCommand("delete", false);
      }).catch(() => undefined);
      await sleep(100);
      remainingText = await readComposerInput(composer);
    }
    for (let attempt = 0; attempt < 6 && remainingText.trim() !== ""; attempt += 1) {
      await composer.evaluate((element: HTMLElement) => element.focus()).catch(() => undefined);
      await page.keyboard.press("ControlOrMeta+A").catch(() => undefined);
      await page.keyboard.press("Backspace").catch(() => undefined);
      await sleep(100);
      remainingText = await readComposerInput(composer);
      if (remainingText.trim() === "") break;

      // Browser-level select-all can target the page instead of ProseMirror. Select this editor's
      // contents explicitly, then dispatch another real Backspace transaction.
      await composer.evaluate((element: HTMLElement) => {
        const selection = window.getSelection();
        const range = document.createRange();
        range.selectNodeContents(element);
        selection?.removeAllRanges();
        selection?.addRange(range);
        element.focus({ preventScroll: true });
      }).catch(() => undefined);
      await page.keyboard.press("Backspace").catch(() => undefined);
      await sleep(100);
      remainingText = await readComposerInput(composer);
    }
    if ((await composer.locator(CONNECTOR_PILL_SELECTOR).count().catch(() => 0)) > 0) {
      throw new RunnerError(
        "composer-input-failed",
        "Could not clear stale connector pills from the ChatGPT composer.",
        "error",
        { phase: "composer", submitted: false },
      );
    }
    if (remainingText.trim() !== "") {
      throw new RunnerError(
        "composer-input-failed",
        "Could not clear stale text from the ChatGPT composer.",
        "error",
        { phase: "composer", submitted: false },
      );
    }
    const remainingAttachments = await composerAttachmentSurfaces(page);
    if (remainingAttachments.length > 0) {
      throw new RunnerError(
        "composer-input-failed",
        "Could not clear stale attachments from the ChatGPT composer.",
        "error",
        { phase: "composer", submitted: false },
      );
    }
    break;
  }
  if (!foundVisibleComposer) {
    throw new RunnerError(
      "composer-input-failed",
      "Could not find a visible ChatGPT composer to clear.",
      "error",
      { phase: "composer", submitted: false },
    );
  }
}

export async function submitPrompt(
  page: any,
  prompt: string,
  beforeAssistantCount: number,
  evalOptions: SubmitPromptOptions = {},
): Promise<void> {
  let lastComposerError: unknown;
  const requiredAttachments = mergeComposerAttachmentRequirements([
    ...(evalOptions.requiredAttachments ?? []),
    ...(evalOptions.requiredAttachmentNames ?? []).map((name) => ({ name, minimumCount: 1 })),
  ]);
  for (const selector of COMPOSER_SELECTORS) {
    let locator: any;
    try {
      locator = page.locator(selector).first();
      if ((await locator.count()) <= 0) continue;
      if (!(await locator.isVisible().catch(() => false))) continue;
      if (requiredAttachments.length > 0) {
        await assertRequiredComposerAttachments(page, requiredAttachments, "before-prompt-insertion");
        const existingEditableText = await readEditableComposerInput(locator);
        if (!composerEditableTextIsEmpty(existingEditableText)) {
          throw new RunnerError(
            "composer-input-failed",
            `Refusing to overwrite non-empty editable composer text while required attachments are active: ${JSON.stringify(existingEditableText.slice(0, 200))}`,
            "error",
            { phase: "composer", submitted: false },
          );
        }
        if (!(await focusComposerTextEnd(locator))) {
          throw new RunnerError(
            "composer-input-failed",
            "Could not place the composer caret without selecting required attachment nodes.",
            "error",
            { phase: "composer", submitted: false },
          );
        }
      } else try {
        await locator.click({ timeout: 5000 });
      } catch (clickError) {
        // Atlas can leave the upload popover over the composer after file processing completes.
        // A real pointer click then times out even though the editor is visible and accepts
        // keyboard input. Programmatic focus is sufficient for the clipboard paste event and
        // avoids opening another tab or discarding an already-uploaded bundle.
        const focused = await locator
          .evaluate((element: HTMLElement) => {
            element.focus({ preventScroll: true });
            const active = document.activeElement;
            return active === element || (active !== null && element.contains(active));
          })
          .catch(() => false);
        if (!focused) throw clickError;
      }
      const connectorSelectionsReady = !evalOptions.requiredConnectors?.length
        || await connectorPillsSatisfied(page, evalOptions.requiredConnectors);
      if (requiredAttachments.length > 0 && !connectorSelectionsReady) {
        throw new RunnerError(
          "connector-activation-failed",
          "Required connector pills were not active before attachment-preserving prompt insertion.",
          "error",
          { phase: "composer", submitted: false },
        );
      }
      const protectedComposerNodesActive = requiredAttachments.length > 0
        || Boolean(evalOptions.requiredConnectors?.length && connectorSelectionsReady);
      let composerText = "";
      if (protectedComposerNodesActive) {
        // System paste is required to activate an @ mention, but it is not required for ordinary
        // prompt text. Once a file/connector pill exists, a native click can reset the editor
        // selection and replace that pill. Insert only at the verified editable-text caret instead.
        if (!(await focusComposerTextEnd(locator))) {
          throw new RunnerError(
            "composer-input-failed",
            "Could not place the composer caret for attachment-preserving prompt insertion.",
            "error",
            { phase: "composer", submitted: false },
          );
        }
        await page.keyboard.insertText(prompt);
        await sleep(ATTACHMENT_POST_EDIT_SETTLE_MS);
        await assertRequiredComposerAttachments(page, requiredAttachments, "after-safe-prompt-insert");
        composerText = await readEditableComposerInput(locator);
      } else {
        const pasteResult = await pastePromptViaClipboard(page, prompt, evalOptions);
        await pasteResult.finish?.();
        composerText = pasteResult.pasted ? await readEditableComposerInput(locator) : "";
        if (!pasteResult.pasted || !editableComposerTextRepresentsPrompt(composerText, prompt, evalOptions.requiredConnectors)) {
          await locator.evaluate((element: HTMLElement) => element.focus({ preventScroll: true })).catch(() => undefined);
          const tagName = await locator.evaluate((el: Element) => el.tagName.toLowerCase()).catch(() => "");
          if (tagName === "textarea") {
            await locator.fill(prompt);
          } else {
            await page.keyboard.press("ControlOrMeta+A").catch(() => undefined);
            await page.keyboard.press("Backspace").catch(() => undefined);
            await page.keyboard.insertText(prompt);
          }
          await sleep(250);
          composerText = await readEditableComposerInput(locator);
        }
      }
      if (!editableComposerTextRepresentsPrompt(composerText, prompt, evalOptions.requiredConnectors)) {
        throw new RunnerError(
          "composer-input-failed",
          "ChatGPT composer did not contain the prompt after clipboard and direct-write attempts.",
          "error",
          { phase: "composer", submitted: false },
        );
      }
      if (
        evalOptions.requiredConnectors?.length
        && !(await connectorPillsSatisfied(page, evalOptions.requiredConnectors))
      ) {
        throw new RunnerError(
          "connector-activation-failed",
          `Required connector pills were not activated: ${evalOptions.requiredConnectors.join(", ")}`,
        );
      }
      await assertRequiredComposerAttachments(page, requiredAttachments, "after-prompt-validation");
    } catch (err) {
      if (err instanceof RunnerError) throw err;
      lastComposerError = err;
      // Try the next composer shape before any submit action has been attempted.
      continue;
    }

    const pasteToSendDelayMs = Math.max(
      0,
      Math.trunc(evalOptions.pasteToSendDelayMs ?? PROMPT_PASTE_TO_SEND_DELAY_MS),
    );
    if (pasteToSendDelayMs > 0) {
      await sleep(pasteToSendDelayMs);
    }

    const beforeSend = await submitSnapshot(page, beforeAssistantCount, evalOptions);
    if (submitSnapshotHasPositiveSignal(beforeSend)) {
      throw new RunnerError(
        "submit-state-ambiguous",
        "A generation signal appeared before this task dispatched Send; refusing to interact with an unowned turn.",
        "error",
        { phase: "submit", submitted: false },
      );
    }

    let atomicSubmit: AtomicChatGptSubmitResult;
    try {
      atomicSubmit = await (evalOptions.atomicSubmit ?? dispatchChatGptSubmitAtomically)(
        page,
        prompt,
        evalOptions.requiredConnectors ?? [],
        requiredAttachments,
      );
    } catch (err) {
      throw new RunnerError(
        "submit-ambiguous",
        `The atomic Send operation may have dispatched, but its browser acknowledgement failed: ${errorMessage(err)}`,
        "error",
        { phase: "submit", submitted: true },
      );
    }
    if (atomicSubmit.status !== "clicked") {
      const kind = atomicSubmit.status === "connector-mismatch"
        ? "connector-activation-failed"
        : atomicSubmit.status === "attachment-mismatch"
          ? "composer-attachment-lost"
          : atomicSubmit.status === "generation-active"
            ? "submit-state-ambiguous"
            : "submit-failed";
      throw new RunnerError(
        kind,
        `Atomic ChatGPT submit refused to dispatch: ${atomicSubmit.status}${atomicSubmit.detail ? ` (${atomicSubmit.detail})` : ""}.`,
        "error",
        { phase: "submit", submitted: false },
      );
    }

    const accepted = await waitForSubmitAccepted(page, beforeAssistantCount, prompt, evalOptions);
    if (accepted) return;

    throw new RunnerError(
      "submit-ambiguous",
      "The single Send action was dispatched, but no positive in-flight signal appeared before the acknowledgement deadline; refusing any second action or automatic retry.",
      "error",
      { phase: "submit", submitted: true },
    );
  }
  const detail = lastComposerError ? ` Last error: ${errorMessage(lastComposerError)}` : "";
  throw new RunnerError(
    "composer-input-failed",
    `Could not focus or type into the ChatGPT composer.${detail}`,
    "error",
    { phase: "composer", submitted: false },
  );
}

async function readComposerInput(locator: any): Promise<string> {
  if (typeof locator.inputValue === "function") {
    const value = await locator.inputValue({ timeout: 1_000 }).catch(() => undefined);
    if (typeof value === "string") return value;
  }
  if (typeof locator.innerText === "function") {
    const value = await locator.innerText({ timeout: 1_000 }).catch(() => undefined);
    if (typeof value === "string") return value;
  }
  if (typeof locator.textContent === "function") {
    const value = await locator.textContent({ timeout: 1_000 }).catch(() => undefined);
    if (typeof value === "string") return value;
  }
  return "";
}

async function readEditableComposerInput(locator: any): Promise<string> {
  if (typeof locator.evaluate !== "function") return readComposerInput(locator);
  const evaluated = await locator.evaluate(
    (element: HTMLElement, excludedSelector: string) => {
      if (element instanceof HTMLTextAreaElement || element instanceof HTMLInputElement) {
        return { kind: "webai-editable-text", value: element.value };
      }
      const clone = element.cloneNode(true) as HTMLElement;
      for (const excluded of Array.from(clone.querySelectorAll(excludedSelector))) excluded.remove();
      return {
        kind: "webai-editable-text",
        value: clone.innerText || clone.textContent || "",
      };
    },
    `${COMPOSER_ATTACHMENT_SELECTOR}, ${CONNECTOR_PILL_SELECTOR}`,
  ).catch(() => undefined);
  if (
    evaluated
    && typeof evaluated === "object"
    && evaluated.kind === "webai-editable-text"
    && typeof evaluated.value === "string"
  ) {
    return evaluated.value;
  }
  return readComposerInput(locator);
}

async function focusComposerTextEnd(locator: any): Promise<boolean> {
  return Boolean(await locator.evaluate((element: HTMLElement) => {
    element.focus({ preventScroll: true });
    if (element instanceof HTMLTextAreaElement || element instanceof HTMLInputElement) {
      const end = element.value.length;
      element.setSelectionRange(end, end);
      return document.activeElement === element;
    }
    const editable = element.matches("[contenteditable='true']")
      ? element
      : element.querySelector<HTMLElement>("[contenteditable='true']");
    if (!editable) return false;
    editable.focus({ preventScroll: true });
    const selection = window.getSelection();
    const range = document.createRange();
    range.selectNodeContents(editable);
    range.collapse(false);
    selection?.removeAllRanges();
    selection?.addRange(range);
    return document.activeElement === editable || editable.contains(document.activeElement);
  }).catch(() => false));
}

async function assertRequiredComposerAttachments(
  page: any,
  requirements: readonly ComposerAttachmentRequirement[],
  stage: string,
): Promise<void> {
  if (requirements.length === 0) return;
  const surfaces = await composerAttachmentSurfaces(page);
  const missing = requirements.flatMap((requirement) => {
    const observed = exactFilenameSurfaceCount(surfaces, requirement.name);
    return observed >= requirement.minimumCount
      ? []
      : [`${requirement.name} (${observed}/${requirement.minimumCount})`];
  });
  if (missing.length === 0) return;
  throw new RunnerError(
    "composer-attachment-lost",
    `Required composer attachment disappeared ${stage}: ${missing.join(", ")}`,
    "error",
    { phase: "composer", submitted: false },
  );
}

async function assertExactComposerAttachments(
  page: any,
  requirements: readonly ComposerAttachmentRequirement[],
  stage: string,
): Promise<void> {
  const surfaces = await composerAttachmentSurfaces(page);
  const matched = matchExactComposerAttachmentRequirements(requirements, surfaces);
  if (matched.missing.length === 0 && matched.unexpected.length === 0) return;
  const details = [
    matched.missing.length > 0 ? `missing=${matched.missing.join(", ")}` : "",
    matched.unexpected.length > 0 ? `unexpected=${matched.unexpected.join(" | ")}` : "",
  ].filter(Boolean).join("; ");
  throw new RunnerError(
    "composer-attachment-lost",
    `Composer attachment set was not exact ${stage}: ${details}`,
    "error",
    { phase: "composer", submitted: false },
  );
}

function editableComposerTextRepresentsPrompt(
  actual: string,
  expected: string,
  requiredConnectors: readonly string[] | undefined,
): boolean {
  if (composerTextRepresentsPrompt(actual, expected)) return true;
  if (!requiredConnectors?.length) return false;
  return composerTextRepresentsPrompt(actual, stripConnectorPrefix(expected));
}

export function composerTextRepresentsPrompt(actual: string, expected: string): boolean {
  const normalize = (value: string) => value.replace(/\u00a0/g, " ").replace(/\s+/g, " ").trim();
  const actualText = normalize(actual);
  const expectedText = normalize(expected);
  if (!expectedText) return false;
  if (actualText === expectedText) return true;

  // ChatGPT can render a pasted connector mention as a non-editable pill whose accessible text
  // omits only the leading @. Permit those exact full-text variants, never a prefix/middle/tail
  // substring match.
  const connectorPrefixes = ["@GitHub @Google Drive", "@Google Drive", "@GitHub"];
  for (const prefix of connectorPrefixes) {
    if (!expectedText.startsWith(prefix)) continue;
    const rendered = `${prefix.replaceAll("@", "")}${expectedText.slice(prefix.length)}`;
    if (actualText === rendered) return true;
  }
  return false;
}

async function acquireNativePasteLock(): Promise<() => Promise<void>> {
  const deadline = Date.now() + NATIVE_PASTE_LOCK_TIMEOUT_MS;
  const token = `${process.pid}:${Date.now()}:${Math.random().toString(16).slice(2)}`;
  while (Date.now() < deadline) {
    try {
      await mkdir(NATIVE_PASTE_LOCK_DIR, { mode: 0o700 });
      try {
        await writeFile(
          join(NATIVE_PASTE_LOCK_DIR, "owner.json"),
          JSON.stringify({ pid: process.pid, token, created_at: new Date().toISOString() }),
          { encoding: "utf8", mode: 0o600 },
        );
      } catch (err) {
        await rm(NATIVE_PASTE_LOCK_DIR, { recursive: true, force: true }).catch(() => undefined);
        throw err;
      }
      return async () => {
        try {
          const owner = JSON.parse(await readFile(join(NATIVE_PASTE_LOCK_DIR, "owner.json"), "utf8"));
          if (owner?.token !== token) return;
          await rm(NATIVE_PASTE_LOCK_DIR, { recursive: true, force: true });
        } catch {
          // A missing/replaced lock is not ours to remove.
        }
      };
    } catch (err) {
      const code = err && typeof err === "object" && "code" in err ? String(err.code) : "";
      if (code !== "EEXIST") throw err;
      try {
        const lockStat = await stat(NATIVE_PASTE_LOCK_DIR);
        if (Date.now() - lockStat.mtimeMs > NATIVE_PASTE_LOCK_STALE_MS) {
          let ownerPid: number | undefined;
          try {
            const owner = JSON.parse(await readFile(join(NATIVE_PASTE_LOCK_DIR, "owner.json"), "utf8"));
            if (Number.isInteger(owner?.pid) && owner.pid > 0) ownerPid = owner.pid;
          } catch {
            // Invalid stale ownership evidence is removable.
          }
          let ownerAlive = false;
          if (ownerPid !== undefined) {
            try {
              process.kill(ownerPid, 0);
              ownerAlive = true;
            } catch (probeError) {
              const probeCode = probeError && typeof probeError === "object" && "code" in probeError
                ? String(probeError.code)
                : "";
              ownerAlive = probeCode !== "ESRCH";
            }
          }
          if (!ownerAlive) {
            await rm(NATIVE_PASTE_LOCK_DIR, { recursive: true, force: true });
            continue;
          }
        }
      } catch {
        // The lock may have been released between EEXIST and inspection.
      }
      await sleep(100);
    }
  }
  throw new Error(`timed out acquiring native paste lock ${NATIVE_PASTE_LOCK_DIR}`);
}

interface NativeWindowBounds {
  x: number;
  y: number;
  width: number;
  height: number;
}

interface NativeBrowserSurface {
  eventWindowId?: number;
  eventBounds?: NativeWindowBounds;
  activationWindowId: number;
  activationBounds: NativeWindowBounds;
}

interface NativePageWindowMetrics {
  screenX: number;
  screenY: number;
  outerWidth: number;
  outerHeight: number;
  innerWidth: number;
  innerHeight: number;
}

interface NativePageSurface {
  bounds: NativeWindowBounds;
  viewport: { width: number; height: number };
}

export function parseHammerspoonPastePreparation(output: string): { activationPid: number; eventPid: number } {
  const match = /^ok:(\d+):(\d+)$/.exec(output.trim());
  if (!match) throw new Error(`invalid Hammerspoon paste preparation: ${output}`);
  const activationPid = Number(match[1]);
  const eventPid = Number(match[2]);
  if (!Number.isSafeInteger(activationPid) || activationPid <= 0 || !Number.isSafeInteger(eventPid) || eventPid <= 0) {
    throw new Error(`invalid Hammerspoon browser pids: ${output}`);
  }
  return { activationPid, eventPid };
}

function parseNativeWindowBounds(value: unknown): NativeWindowBounds | undefined {
  if (!value || typeof value !== "object") return undefined;
  const object = value as Record<string, unknown>;
  const x = Number(object.x);
  const y = Number(object.y);
  const width = Number(object.width);
  const height = Number(object.height);
  if (![x, y, width, height].every(Number.isFinite) || width < 100 || height < 100) return undefined;
  return { x, y, width, height };
}

export function parseNativeBrowserSurface(output: string): NativeBrowserSurface {
  if (!output.startsWith("ok:")) {
    throw new Error("native browser window query did not return Hammerspoon evidence");
  }
  const parsed = JSON.parse(output.slice(3)) as Record<string, unknown>;
  const eventWindow = parsed.eventWindow as Record<string, unknown> | undefined;
  const activationWindow = parsed.activationWindow as Record<string, unknown> | undefined;
  const eventBounds = parseNativeWindowBounds(eventWindow);
  const activationBounds = parseNativeWindowBounds(activationWindow);
  const eventWindowId = Number(eventWindow?.id);
  const activationWindowId = Number(activationWindow?.id);
  if (
    !activationBounds
    || !Number.isSafeInteger(eventWindowId)
    || !Number.isSafeInteger(activationWindowId)
    || activationWindowId <= 0
  ) {
    if (eventWindow !== undefined) {
      throw new Error("native browser window query returned an invalid surface");
    }
  }
  if (!activationBounds || !Number.isSafeInteger(activationWindowId) || activationWindowId <= 0) {
    throw new Error("native browser window query returned an invalid surface");
  }
  if (eventWindow === undefined) return { activationWindowId, activationBounds };
  if (!eventBounds || !Number.isSafeInteger(eventWindowId) || eventWindowId <= 0) {
    throw new Error("native browser window query returned an invalid surface");
  }
  return { eventWindowId, eventBounds, activationWindowId, activationBounds };
}

export function atlasPageSurfaceFromMetrics(
  metrics: NativePageWindowMetrics,
  activationBounds: NativeWindowBounds,
): NativePageSurface {
  const bounds = parseNativeWindowBounds({
    x: metrics.screenX,
    y: metrics.screenY,
    width: metrics.outerWidth,
    height: metrics.outerHeight,
  });
  const viewport = {
    width: Number(metrics.innerWidth),
    height: Number(metrics.innerHeight),
  };
  if (!bounds || !Number.isFinite(viewport.width) || !Number.isFinite(viewport.height)
    || viewport.width < 100 || viewport.height < 100) {
    throw new Error("Atlas page reported invalid native window metrics");
  }
  const tolerance = 4;
  const activationRight = activationBounds.x + activationBounds.width;
  const activationBottom = activationBounds.y + activationBounds.height;
  const pageRight = bounds.x + bounds.width;
  const pageBottom = bounds.y + bounds.height;
  if (
    bounds.x < activationBounds.x - tolerance
    || bounds.y < activationBounds.y - tolerance
    || pageRight > activationRight + tolerance
    || pageBottom > activationBottom + tolerance
    || Math.abs(pageRight - activationRight) > tolerance
    || Math.abs(pageBottom - activationBottom) > tolerance
    || bounds.x - activationBounds.x > 500
    || bounds.y - activationBounds.y > 500
  ) {
    throw new Error("Atlas page surface is not bound to the activation window");
  }
  return { bounds, viewport };
}

function nativeBrowserSurfaceForPasteSession(
  token: string,
  pageTitle: string,
  activationWindowId: number,
): NativeBrowserSurface {
  const output = runHammerspoonLua(
    `return webaiPasteSurface(${JSON.stringify(token)}, ${JSON.stringify(pageTitle)}, ${activationWindowId})`,
  );
  return parseNativeBrowserSurface(output);
}

export function scaleComposerPointToNativeSurface(
  box: NativeWindowBounds,
  viewport: { width: number; height: number },
  surface: NativeWindowBounds,
): { x: number; y: number } {
  if (
    ![box.x, box.y, box.width, box.height, viewport.width, viewport.height].every(Number.isFinite)
    || box.width <= 0
    || box.height <= 0
    || viewport.width <= 0
    || viewport.height <= 0
  ) {
    throw new Error("native paste received invalid composer geometry");
  }
  const x = surface.x + ((box.x + box.width / 2) * surface.width / viewport.width);
  const y = surface.y + ((box.y + box.height / 2) * surface.height / viewport.height);
  if (x < surface.x || x > surface.x + surface.width || y < surface.y || y > surface.y + surface.height) {
    throw new Error("native paste composer point falls outside the browser content surface");
  }
  return { x: Math.round(x), y: Math.round(y) };
}

async function composerScreenPoint(
  page: any,
  composer: any,
  surface: NativeBrowserSurface,
  bundleId: string,
): Promise<{ x: number; y: number }> {
  const box = await composer.boundingBox();
  if (!box || box.width <= 0 || box.height <= 0) {
    throw new Error("native paste could not resolve the composer bounding box");
  }
  const metrics = await page.evaluate(() => ({
    screenX: window.screenX,
    screenY: window.screenY,
    outerWidth: window.outerWidth,
    outerHeight: window.outerHeight,
    innerWidth: window.innerWidth,
    innerHeight: window.innerHeight,
  }));
  if (!surface.eventBounds) {
    if (bundleId !== "com.openai.atlas.web") {
      throw new Error("native paste requires an event window for this browser backend");
    }
    const pageSurface = atlasPageSurfaceFromMetrics(metrics, surface.activationBounds);
    return scaleComposerPointToNativeSurface(box, pageSurface.viewport, pageSurface.bounds);
  }
  return scaleComposerPointToNativeSurface(
    { x: Number(box.x), y: Number(box.y), width: Number(box.width), height: Number(box.height) },
    { width: Number(metrics?.innerWidth), height: Number(metrics?.innerHeight) },
    surface.eventBounds,
  );
}

interface NativePageVisibility {
  visible: boolean;
  focused: boolean;
}

export function parseHammerspoonFocusedWindowId(output: string): number {
  const match = /^ok:(\d+)$/.exec(output.trim());
  if (!match) throw new Error(`invalid Hammerspoon focused-window evidence: ${output}`);
  const id = Number(match[1]);
  if (!Number.isSafeInteger(id) || id <= 0) {
    throw new Error(`invalid Hammerspoon focused-window id: ${output}`);
  }
  return id;
}

export async function visiblePageBeforeNativePaste(
  page: any,
  nativeWindowIdForPage?: (candidate: any) => Promise<number | undefined>,
): Promise<any | undefined> {
  const context = typeof page.context === "function" ? page.context() : undefined;
  const pages = typeof context?.pages === "function" ? context.pages() : [];
  const deadline = Date.now() + 2_000;
  const snapshot = (candidate: any) => deadlineBound(
    () => withTimeout<NativePageVisibility | undefined>(
      Promise.resolve(candidate.evaluate(() => ({
        visible: document.visibilityState === "visible",
        focused: document.hasFocus(),
      }))),
      remainingOperationTimeout(deadline, 500),
      undefined,
    ),
    deadline,
    "native tab visibility snapshot",
  ).catch(() => undefined);

  // Snapshot all browser-visible tabs before bringing the automation tab forward. A browser can
  // have one visible tab per native window, so this preserves the exact set of restoration
  // candidates before any mapping action changes it.
  const observed: Array<{ page: any; state: NativePageVisibility }> = [];
  for (const candidate of pages) {
    if (Date.now() >= deadline) break;
    if (candidate === page || candidate?.isClosed?.()) continue;
    const state = await snapshot(candidate);
    if (state?.visible) observed.push({ page: candidate, state });
  }

  if (!nativeWindowIdForPage) {
    // Fail closed on multi-window ambiguity. This fallback exists only for non-macOS unit callers;
    // production native paste always supplies the Hammerspoon native-window resolver below.
    const focused = observed.filter((candidate) => candidate.state.focused);
    if (focused.length === 1) return focused[0]!.page;
    return observed.length === 1 ? observed[0]!.page : undefined;
  }

  const targetWindowId = await nativeWindowIdForPage(page);
  if (!targetWindowId) throw new Error("could not bind the automation page to a native window id");
  const matches: any[] = [];
  for (const candidate of observed) {
    const candidateWindowId = await nativeWindowIdForPage(candidate.page);
    if (candidateWindowId === targetWindowId) matches.push(candidate.page);
  }
  if (matches.length > 1) {
    throw new Error(`multiple previously visible tabs mapped to native window ${targetWindowId}`);
  }
  return matches[0];
}

async function hammerspoonNativePaste(
  page: any,
  cdpPort?: number,
  deferFinish = false,
): Promise<(() => Promise<void>) | undefined> {
  if (!cdpPort) throw new Error("native paste requires the active CDP port");
  const bundleId = browserBundleIdForCdpPort(cdpPort);
  if (!bundleId) throw new Error(`could not bind CDP port ${cdpPort} to a supported browser backend`);
  if (typeof page.bringToFront !== "function") throw new Error("native paste requires page.bringToFront");
  const token = `${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`;
  let prepared = false;
  let transferred = false;
  let previousVisiblePage: any | undefined;
  let activationWindowId: number | undefined;
  const finish = async () => {
    if (!prepared) return;
    let tabRestoreError: unknown;
    let nativeRestoreError: unknown;
    try {
      if (previousVisiblePage && !previousVisiblePage.isClosed?.()) {
        const context = typeof previousVisiblePage.context === "function" ? previousVisiblePage.context() : undefined;
        const targetId = context ? await pageTargetId(context, previousVisiblePage) : undefined;
        if (!targetId || !(await activateTabById(cdpPort, targetId, 2_000))) {
          tabRestoreError = new Error("could not restore the previously visible tab through bounded CDP activation");
        }
      }
    } catch (err) {
      tabRestoreError = err;
    } finally {
      try {
        const output = runHammerspoonLua(
          activationWindowId
            ? `return webaiPasteFinishWindow(${JSON.stringify(token)}, ${activationWindowId})`
            : `return webaiPasteFinish(${JSON.stringify(token)})`,
        );
        if (output !== "ok" && output !== "ok:already-finished") {
          nativeRestoreError = new Error(`native paste restoration failed: ${output}`);
        }
      } catch (err) {
        nativeRestoreError = err;
      }
      prepared = false;
    }
    if (tabRestoreError) throw tabRestoreError;
    if (nativeRestoreError) throw nativeRestoreError;
  };
  try {
    parseHammerspoonPastePreparation(runHammerspoonLua(
      `return webaiPastePrepare(${JSON.stringify(bundleId)}, ${JSON.stringify(token)})`,
    ));
    prepared = true;
    const nativeWindowIdForPage = async (candidate: any): Promise<number | undefined> => {
      await candidate.bringToFront();
      await sleep(100);
      return parseHammerspoonFocusedWindowId(
        runHammerspoonLua(`return webaiPasteFocusedWindow(${JSON.stringify(token)})`),
      );
    };
    previousVisiblePage = await visiblePageBeforeNativePaste(page, nativeWindowIdForPage);
    await page.bringToFront();
    await sleep(100);
    activationWindowId = await nativeWindowIdForPage(page);
    if (!activationWindowId) throw new Error("could not bind the active automation tab to a native window id");
    const composer = await firstVisibleLocator(page, COMPOSER_SELECTORS);
    if (!composer) throw new Error("native paste could not find the active composer after browser activation");
    const surface = nativeBrowserSurfaceForPasteSession(
      token,
      String(await page.title().catch(() => "")),
      activationWindowId,
    );
    if (surface.activationWindowId !== activationWindowId) {
      throw new Error("native surface evidence did not match the active automation window id");
    }
    const point = await composerScreenPoint(page, composer, surface, bundleId);

    // Targeted events preserve the user's current application and Space. Atlas has a native outer
    // process and a web-content process; the latter owns the CoreGraphics content surface.
    const targetedResult = runHammerspoonLua(
      `return webaiPasteTargeted(${JSON.stringify(token)}, ${point.x}, ${point.y})`,
    );
    if (targetedResult !== "ok:targeted") {
      throw new Error(`targeted native paste failed: ${targetedResult}`);
    }
    await sleep(300);
    const targetedText = await readEditableComposerInput(composer);
    if (!composerEditableTextIsEmpty(targetedText)) {
      if (deferFinish) {
        transferred = true;
        return finish;
      }
      await finish();
      return undefined;
    }

    // Some Atlas builds do not establish a web first-responder from an app-targeted event. The
    // persistent Hammerspoon host performs the only foreground fallback, then restores the prior
    // Space, app, and mouse before returning to this short-lived runner.
    const foregroundResult = runHammerspoonLua(
      `return webaiPasteForeground(${JSON.stringify(token)}, ${point.x}, ${point.y}, ${surface.activationWindowId})`,
    );
    if (foregroundResult !== "ok:foreground-pending") {
      throw new Error(`foreground native paste failed: ${foregroundResult}`);
    }
    if (deferFinish) {
      transferred = true;
      return finish;
    }
    await finish();
    return undefined;
  } finally {
    if (prepared && !transferred) {
      try {
        runHammerspoonLua(`return webaiPasteAbort(${JSON.stringify(token)})`);
      } catch {
        // Preserve the primary paste failure; the global lock still prevents a concurrent paste.
      }
    }
  }
}

async function pastePromptViaClipboard(
  page: any,
  prompt: string,
  options: SubmitPromptOptions,
): Promise<ClipboardPasteResult> {
  const clipboard = options.clipboard ?? systemClipboardAdapter();
  if (!clipboard) return { pasted: false };

  const usesInjectedNativePaste = options.nativePaste !== undefined;
  const usesSystemNativePaste = !options.clipboard && process.platform === "darwin";
  let releasePasteLock: (() => Promise<void>) | undefined;
  let finishNativePaste: (() => Promise<void>) | undefined;
  let cleanupTransferred = false;

  let previous: string | undefined;
  let shouldRestore = false;
  try {
    if (usesSystemNativePaste) releasePasteLock = await acquireNativePasteLock();
    previous = await clipboard.readText?.();
    shouldRestore = previous !== undefined;
    await clipboard.writeText(prompt);
    // Connector/file @ mentions only become active ChatGPT pills when they arrive through a paste
    // event. Direct DOM fill / insertText leaves them as inert text.
    if (usesInjectedNativePaste) {
      await options.nativePaste!(page, options.cdpPort);
    } else if (usesSystemNativePaste) {
      finishNativePaste = await hammerspoonNativePaste(
        page,
        options.cdpPort,
        options.deferNativePasteFinish === true,
      );
    } else {
      await page.keyboard.press("ControlOrMeta+V");
    }
    await sleep(250);
    if (finishNativePaste && options.deferNativePasteFinish) {
      const heldPasteLock = releasePasteLock;
      releasePasteLock = undefined;
      cleanupTransferred = true;
      let finished = false;
      return {
        pasted: true,
        finish: async () => {
          if (finished) return;
          finished = true;
          try {
            await finishNativePaste?.();
          } finally {
            await heldPasteLock?.();
          }
        },
      };
    }
    await finishNativePaste?.();
    finishNativePaste = undefined;
    return { pasted: true };
  } catch (err) {
    if (options.outDir) {
      await appendWarning(
        options.outDir,
        "clipboard-paste-fallback",
        `Prompt clipboard paste failed; falling back to direct composer write: ${errorMessage(err)}`,
      );
    }
    return { pasted: false };
  } finally {
    if (shouldRestore && previous !== undefined) {
      try {
        await clipboard.writeText(previous);
      } catch {
        // Best-effort clipboard restoration only.
      }
    }
    if (!cleanupTransferred) {
      try {
        await finishNativePaste?.();
      } catch {
        // Preserve the primary paste error; Hammerspoon also owns a 30-second session timeout.
      }
      await releasePasteLock?.();
    }
  }
}

export function utf8ClipboardEnvironment(base: NodeJS.ProcessEnv = process.env): NodeJS.ProcessEnv {
  return {
    ...base,
    LANG: "en_US.UTF-8",
    LC_CTYPE: "en_US.UTF-8",
    LC_ALL: "en_US.UTF-8",
  };
}

function systemClipboardAdapter(): ClipboardAdapter | undefined {
  if (process.platform === "darwin") {
    const env = utf8ClipboardEnvironment();
    return {
      readText: () => {
        const result = spawnSync("/usr/bin/pbpaste", {
          encoding: "utf8",
          env,
          maxBuffer: 32 * 1024 * 1024,
          timeout: SYSTEM_CLIPBOARD_TIMEOUT_MS,
          killSignal: "SIGKILL",
        });
        return result.status === 0 ? result.stdout : undefined;
      },
      writeText: (text: string) => {
        const result = spawnSync("/usr/bin/pbcopy", {
          input: text,
          encoding: "utf8",
          env,
          maxBuffer: 32 * 1024 * 1024,
          timeout: SYSTEM_CLIPBOARD_TIMEOUT_MS,
          killSignal: "SIGKILL",
        });
        if (result.status !== 0) {
          throw new Error(result.error?.message || result.stderr || `pbcopy exited ${result.status}`);
        }
      },
    };
  }
  return undefined;
}

export async function dispatchChatGptSubmitAtomically(
  page: any,
  prompt: string,
  requiredConnectors: readonly string[],
  requiredAttachments: readonly ComposerAttachmentRequirement[],
): Promise<AtomicChatGptSubmitResult> {
  const promptVariants = [prompt];
  const strippedPrompt = stripConnectorPrefix(prompt);
  if (strippedPrompt !== prompt) promptVariants.push(strippedPrompt);
  return await page.evaluate(
    ({
      composerSelectors,
      composerScopeSelectors,
      sendButtonSelectors,
      attachmentRemoveSelector,
      attachmentRootSelector,
      savedFilePillSelector,
      connectorPillSelector,
      promptVariants: expectedPromptVariants,
      requiredConnectors: expectedConnectors,
      requiredAttachments: expectedAttachments,
    }: {
      composerSelectors: string[];
      composerScopeSelectors: string[];
      sendButtonSelectors: string[];
      attachmentRemoveSelector: string;
      attachmentRootSelector: string;
      savedFilePillSelector: string;
      connectorPillSelector: string;
      promptVariants: string[];
      requiredConnectors: string[];
      requiredAttachments: ComposerAttachmentRequirement[];
    }): AtomicChatGptSubmitResult => {
      const visible = (element: Element): element is HTMLElement => {
        if (!(element instanceof HTMLElement) || !element.isConnected || element.hidden) return false;
        const rect = element.getBoundingClientRect();
        const style = window.getComputedStyle(element);
        return rect.width > 0
          && rect.height > 0
          && style.display !== "none"
          && style.visibility !== "hidden"
          && style.visibility !== "collapse";
      };
      const usableComposer = (element: Element): element is HTMLElement => {
        if (!visible(element)) return false;
        if (element instanceof HTMLTextAreaElement || element instanceof HTMLInputElement) {
          return !element.disabled && !element.readOnly;
        }
        return element.getAttribute("contenteditable") === "true"
          || element.querySelector("[contenteditable='true']") !== null;
      };
      const normalizePrompt = (value: string): string => value
        .replace(/\u00a0/g, " ")
        .replace(/\s+/g, " ")
        .trim();
      const normalizeSurface = (value: string): string => value
        .replace(/\u00a0/g, " ")
        .split(/\r?\n/)
        .map((line) => line.trim().replace(/\s+/g, " "))
        .filter(Boolean)
        .join("\n");
      const canonicalConnectorName = (value: string): string => {
        const normalized = value.toLowerCase().replace(/[^a-z0-9]+/g, "");
        if (normalized.includes("github")) return "github";
        if (normalized.includes("googledrive") || (normalized.includes("google") && normalized.includes("drive"))) {
          return "googledrive";
        }
        return normalized;
      };
      const exactFilenameMentionInPage = (surface: string, filename: string): boolean => {
        const normalized = normalizeSurface(surface);
        if (normalized.split(/\r?\n/).some((line) => line.trim() === filename)) return true;
        const escape = (value: string) => value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
        const escaped = escape(filename);
        if (new RegExp(`(?:^|[\\s"'(:])${escaped}(?:$|[\\s"'),:])`).test(normalized)) return true;
        if (/\s/u.test(filename)) return false;
        const wrapped = [...filename].map((character) => escape(character)).join("(?:\\n|[\\u200b\\u2060])*");
        return new RegExp(`(?:^|[\\s"'(:])${wrapped}(?:$|[\\s"'),:])`, "u").test(normalized);
      };
      const uniqueElements = (selectors: readonly string[], root: ParentNode = document): HTMLElement[] => {
        const seen = new Set<Element>();
        const elements: HTMLElement[] = [];
        for (const selector of selectors) {
          for (const element of Array.from(root.querySelectorAll(selector))) {
            if (seen.has(element) || !(element instanceof HTMLElement)) continue;
            seen.add(element);
            elements.push(element);
          }
        }
        return elements;
      };

      const composers = uniqueElements(composerSelectors).filter(usableComposer);
      const active = document.activeElement;
      const activeComposers = composers.filter((composer) => active === composer || (active !== null && composer.contains(active)));
      const composer = activeComposers.length === 1
        ? activeComposers[0]!
        : composers.length === 1 ? composers[0]! : undefined;
      if (!composer) return { status: composers.length === 0 ? "composer-absent" : "composer-ambiguous" };

      let scope: HTMLElement | undefined;
      for (const selector of composerScopeSelectors) {
        const candidate = composer.closest(selector);
        if (candidate instanceof HTMLElement && visible(candidate)) {
          scope = candidate;
          break;
        }
      }
      scope ??= composer.closest("form") as HTMLElement | undefined;
      scope ??= composer.parentElement ?? composer;

      let editableText = "";
      if (composer instanceof HTMLTextAreaElement || composer instanceof HTMLInputElement) {
        editableText = composer.value;
      } else {
        const clone = composer.cloneNode(true) as HTMLElement;
        for (const excluded of Array.from(clone.querySelectorAll(
          `${attachmentRemoveSelector}, ${attachmentRootSelector}, ${connectorPillSelector}`,
        ))) excluded.remove();
        editableText = clone.innerText || clone.textContent || "";
      }
      const observedPrompt = normalizePrompt(editableText);
      const promptMatches = expectedPromptVariants.some((candidate) => normalizePrompt(candidate) === observedPrompt);
      if (!promptMatches) return { status: "prompt-mismatch", detail: observedPrompt.slice(0, 200) };

      const wantedConnectors = expectedConnectors.map(canonicalConnectorName).filter(Boolean).sort();
      const observedConnectorCounts = new Map<string, number>();
      for (const pill of Array.from(scope.querySelectorAll(connectorPillSelector))) {
        if (!visible(pill) || pill.matches(savedFilePillSelector) || pill.getAttribute("data-symbol") === "documentReference") continue;
        const canonical = [
          pill.getAttribute("data-keyword") || "",
          pill.getAttribute("aria-label") || "",
          pill.textContent || "",
        ].map(canonicalConnectorName).find((name) => wantedConnectors.includes(name)) ?? "";
        if (!canonical) continue;
        observedConnectorCounts.set(canonical, (observedConnectorCounts.get(canonical) ?? 0) + 1);
      }
      const observedConnectors = [...observedConnectorCounts.entries()]
        .flatMap(([name, count]) => Array.from({ length: count }, () => name))
        .sort();
      if (JSON.stringify(observedConnectors) !== JSON.stringify(wantedConnectors)) {
        return {
          status: "connector-mismatch",
          detail: `expected=${wantedConnectors.join(",")} observed=${observedConnectors.join(",")}`,
        };
      }

      const attachmentSurfaces: string[] = [];
      const removeControls = Array.from(scope.querySelectorAll(attachmentRemoveSelector)).filter(visible);
      if (removeControls.length > 0) {
        for (const control of removeControls) {
          const root = control.closest<HTMLElement>("[data-testid='file-thumbnail'], [data-testid*='attachment']")
            ?? control.parentElement
            ?? control;
          attachmentSurfaces.push([
            root.innerText || root.textContent || "",
            root.getAttribute("aria-label") || "",
            root.getAttribute("title") || "",
            root.getAttribute("data-filename") || "",
            // Current ChatGPT upload cards can keep the filename only on the Remove control while
            // their nearest attachment root is visually empty. The asynchronous upload verifier
            // already reads these control attributes; the final renderer-side gate must consume
            // the same evidence or it will refuse a valid, fully settled background upload as
            // "unidentified" immediately before Send.
            control.innerText || control.textContent || "",
            control.getAttribute("aria-label") || "",
            control.getAttribute("title") || "",
            control.getAttribute("data-filename") || "",
          ].filter(Boolean).join("\n"));
        }
      } else {
        for (const root of Array.from(scope.querySelectorAll(attachmentRootSelector))) {
          if (!visible(root)) continue;
          attachmentSurfaces.push([
            root.textContent || "",
            root.getAttribute("aria-label") || "",
            root.getAttribute("title") || "",
            root.getAttribute("data-filename") || "",
          ].filter(Boolean).join("\n"));
        }
      }
      for (const pill of Array.from(scope.querySelectorAll(savedFilePillSelector))) {
        if (!visible(pill)) continue;
        attachmentSurfaces.push([
          pill.getAttribute("data-keyword") || "",
          pill.textContent || "",
          pill.getAttribute("aria-label") || "",
          pill.getAttribute("title") || "",
        ].filter(Boolean).join("\n"));
      }
      const mergedRequirements = new Map<string, number>();
      for (const requirement of expectedAttachments) {
        mergedRequirements.set(
          requirement.name,
          Math.max(mergedRequirements.get(requirement.name) ?? 0, Math.max(1, Math.trunc(requirement.minimumCount))),
        );
      }
      const observedAttachments = new Map<string, number>();
      for (const surface of attachmentSurfaces) {
        const matches = [...mergedRequirements.keys()].filter((name) => exactFilenameMentionInPage(surface, name));
        if (matches.length !== 1) {
          return { status: "attachment-mismatch", detail: normalizeSurface(surface).slice(0, 200) || "unidentified" };
        }
        const name = matches[0]!;
        observedAttachments.set(name, (observedAttachments.get(name) ?? 0) + 1);
      }
      for (const [name, expectedCount] of mergedRequirements) {
        const observedCount = observedAttachments.get(name) ?? 0;
        if (observedCount !== expectedCount) {
          return { status: "attachment-mismatch", detail: `${name} (${observedCount}/${expectedCount})` };
        }
      }
      if (attachmentSurfaces.length !== [...mergedRequirements.values()].reduce((sum, count) => sum + count, 0)) {
        return { status: "attachment-mismatch", detail: "unexpected attachment count" };
      }

      const activeGeneration = Array.from(document.querySelectorAll(
        'button[aria-label*="Stop"], button[data-testid="stop-button"], [data-testid="stop-button"]',
      )).some(visible);
      if (activeGeneration) return { status: "generation-active" };

      const buttons = uniqueElements(sendButtonSelectors, scope).filter(visible);
      if (buttons.length === 0) return { status: "send-absent" };
      const usableButtons = buttons.filter((element): element is HTMLButtonElement => element instanceof HTMLButtonElement
        && !element.disabled
        && element.getAttribute("aria-disabled") !== "true"
        && element.closest("[inert]") === null
        && window.getComputedStyle(element).pointerEvents !== "none");
      if (usableButtons.length === 0) return { status: "send-disabled" };
      if (usableButtons.length !== 1) return { status: "send-ambiguous" };
      usableButtons[0]!.click();
      return { status: "clicked" };
    },
    {
      composerSelectors: [...COMPOSER_SELECTORS],
      composerScopeSelectors: [...COMPOSER_SCOPE_SELECTORS],
      sendButtonSelectors: [...SEND_BUTTON_SELECTORS],
      attachmentRemoveSelector: COMPOSER_ATTACHMENT_REMOVE_SELECTOR,
      attachmentRootSelector: COMPOSER_ATTACHMENT_ROOT_SELECTOR,
      savedFilePillSelector: SAVED_FILE_INLINE_PILL_SELECTOR,
      connectorPillSelector: CONNECTOR_PILL_SELECTOR,
      promptVariants,
      requiredConnectors: [...requiredConnectors],
      requiredAttachments: mergeComposerAttachmentRequirements(requiredAttachments),
    },
  );
}

export async function clickSendIfStillReady(page: any): Promise<SendClickResult> {
  let sawDisabledButton = false;
  for (const selector of SEND_BUTTON_SELECTORS) {
    // The upload menu can leave a hidden duplicate before the live composer button. The callback
    // checks readiness and dispatches one DOM click in the same renderer turn, so there is no
    // pointer-then-DOM or Enter-then-click ambiguity window.
    const button = page.locator(`${selector}:visible`).first();
    if ((await button.count().catch(() => 0)) <= 0) continue;
    const dispatched = await button.evaluate((element: HTMLButtonElement) => {
      const rect = element.getBoundingClientRect();
      const style = window.getComputedStyle(element);
      if (
        !element.isConnected
        || element.disabled
        || element.hidden
        || element.getAttribute("aria-disabled") === "true"
        || element.closest("[inert]") !== null
        || rect.width <= 0
        || rect.height <= 0
        || style.display === "none"
        || style.visibility === "hidden"
        || style.visibility === "collapse"
        || style.pointerEvents === "none"
      ) return false;
      element.click();
      return true;
    });
    if (dispatched) return { status: "clicked", selector, method: "dom" };
    sawDisabledButton = true;
  }
  return { status: sawDisabledButton ? "disabled" : "absent" };
}

export async function waitForSubmitAccepted(
  page: any,
  beforeAssistantCount: number,
  submittedPrompt: string,
  evalOptions: SubmitAcceptanceOptions = {},
): Promise<boolean> {
  const timeoutMs = Math.max(1, Math.trunc(evalOptions.timeoutMs ?? SUBMIT_SIGNAL_TIMEOUT_MS));
  const pollIntervalMs = Math.max(1, Math.trunc(evalOptions.pollIntervalMs ?? 250));
  const deadline = Date.now() + timeoutMs;
  const normalizedPrompt = submittedPrompt.trim();
  while (Date.now() < deadline) {
    const snapshot = await submitSnapshot(page, beforeAssistantCount, evalOptions);
    if (submitSnapshotHasPositiveSignal(snapshot) && !promptStillAwaitingClickableSend(snapshot, normalizedPrompt)) return true;
    await sleep(pollIntervalMs);
  }
  return false;
}

function submitSnapshotHasPositiveSignal(snapshot: { assistant_after_count: number; has_stop: boolean; generating_signal: boolean }): boolean {
  return Boolean(snapshot.has_stop || snapshot.generating_signal || snapshot.assistant_after_count > 0);
}

function promptStillAwaitingClickableSend(snapshot: { send_ready: boolean; composer_text: string }, normalizedPrompt: string): boolean {
  return normalizedPrompt !== ""
    && snapshot.send_ready === true
    && composerTextRepresentsPrompt(snapshot.composer_text, normalizedPrompt);
}

async function submitSnapshot(page: any, beforeAssistantCount: number, evalOptions: EvaluateDiagnosticsOptions = {}): Promise<{
  assistant_after_count: number;
  has_stop: boolean;
  generating_signal: boolean;
  send_ready: boolean;
  composer_text: string;
}> {
  const snapshot = await answerSnapshot(page, beforeAssistantCount, evalOptions);
  return {
    assistant_after_count: Number(snapshot.assistant_after_count || 0),
    has_stop: Boolean(snapshot.has_stop),
    generating_signal: Boolean(snapshot.generating_signal),
    send_ready: Boolean(snapshot.send_ready),
    composer_text: String(snapshot.composer_text || ""),
  };
}

interface WaitForAnswerOptions {
  beforeAssistantCount: number;
  timeoutMinutes: number;
  thinkStallSeconds: number;
  captureSession?: DownloadCaptureSession;
  outDir?: string;
  cdpPort?: number;
  signal?: AbortSignal;
}

async function waitForAnswer(page: any, options: WaitForAnswerOptions): Promise<string> {
  const deadline = Date.now() + options.timeoutMinutes * 60_000;
  const stallMs = options.thinkStallSeconds * 1000;
  let lastText = "";
  let lastChangeAt = Date.now();
  let stablePollsSeen = 0;
  let mismatchStartedAt: number | undefined;

  while (Date.now() < deadline) {
    throwIfAborted(options.signal);
    await assertNotAuthRequired(page, { outDir: options.outDir, cdpPort: options.cdpPort, phase: "auth-snapshot" });
    if (options.captureSession) {
      await withTimeout(options.captureSession.poll(), DOWNLOAD_POLL_TIMEOUT_MS, 0);
    }
    const snapshot = await answerSnapshot(page, options.beforeAssistantCount, {
      outDir: options.outDir,
      cdpPort: options.cdpPort,
      phase: "answer-snapshot",
    });
    const answerText = String(snapshot.newest_assistant_text || "").trim();
    if (answerText !== lastText) {
      lastText = answerText;
      lastChangeAt = Date.now();
      stablePollsSeen = answerText ? 1 : 0;
      mismatchStartedAt = undefined;
    } else if (answerText) {
      stablePollsSeen += 1;
    }

    const domComplete = domIndicatesAnswerComplete(snapshot, options.beforeAssistantCount);
    const generatingSignal = Boolean(snapshot.generating_signal || snapshot.has_stop);
    if (generatingSignal && domComplete) {
      mismatchStartedAt ??= Date.now();
    } else {
      mismatchStartedAt = undefined;
    }
    const generation = effectiveGenerationState({
      generating_signal: generatingSignal,
      dom_complete: domComplete,
      answer_chars: answerText.length,
      stable_polls_seen: stablePollsSeen,
      stable_polls_required: STABLE_POLLS_REQUIRED,
      mismatch_seconds: mismatchStartedAt ? (Date.now() - mismatchStartedAt) / 1000 : 0,
    });

    if (answerText && !generation.generating && domComplete && stablePollsSeen >= STABLE_POLLS_REQUIRED) {
      if (looksLikePureError(answerText)) {
        throw new RunnerError("chatgpt-response-error", answerText);
      }
      return answerText;
    }

    const stallAction = decideThinkingStallAction({
      generating: generation.generating,
      composer_enabled: Boolean(snapshot.composer_enabled),
      stall_elapsed: Date.now() - lastChangeAt >= stallMs,
      reasks_used: 0,
      max_reasks: 0,
      deadline_remaining: (deadline - Date.now()) / 1000,
    });
    if (stallAction === "timeout") break;
    if (stallAction === "exhausted") {
      throw new RunnerError(
        "thinking-stalled",
        `No assistant text change for ${options.thinkStallSeconds} seconds and C1 re-ask is disabled.`,
      );
    }

    await sleepAbortable(1000, options.signal);
  }
  throwIfAborted(options.signal);
  throw new RunnerError("timeout", `Timed out waiting ${options.timeoutMinutes} minute(s) for ChatGPT answer.`);
}

async function answerSnapshot(
  page: any,
  beforeAssistantCount: number,
  evalOptions: EvaluateDiagnosticsOptions = {},
): Promise<Record<string, unknown>> {
  try {
    return await evaluateResilient<Record<string, unknown>, number>(page, (before: number) => {
      // MIRROR: selectors.ts#ASSISTANT_MESSAGE_SELECTOR (in-page; cannot import here)
      const assistantEls = Array.from(document.querySelectorAll('[data-message-author-role="assistant"]')) as HTMLElement[];
      const assistantTexts = assistantEls.map((el) => (el.innerText || "").trim()).filter(Boolean);
      const composer = findComposerElement();
      // MIRROR: selectors.ts#SEND_READY_QUERY (in-page; cannot import here)
      const sendReady = Array.from(
        document.querySelectorAll('button[data-testid="send-button"], button[aria-label*="Send"]'),
      ).some((button) => sendButtonIsUsable(button));
      // MIRROR: selectors.ts#STOP_BUTTON_QUERY (in-page; cannot import here)
      const hasStop = Boolean(
        document.querySelector('button[aria-label*="Stop"], button[data-testid="stop-button"], [data-testid="stop-button"]'),
      );
      return {
        assistant_count: assistantTexts.length,
        assistant_after_count: Math.max(0, assistantTexts.length - before),
        newest_assistant_text: assistantTexts.length > before ? assistantTexts[assistantTexts.length - 1] : "",
        has_stop: hasStop,
        generating_signal: hasStop,
        composer_enabled: composerIsUsable(composer),
        composer_text: composerText(composer),
        send_ready: sendReady,
        // MIRROR: selectors.ts#DOWNLOAD_CONTROL_QUERY (in-page; cannot import here)
        download_control_count: document.querySelectorAll('a[download], button.behavior-btn, button[aria-label*="Download"], [data-testid*="download"]').length,
      };

      function findComposerElement(): Element | null {
        // MIRROR: selectors.ts#COMPOSER_SELECTORS (in-page; cannot import here). Keep ORDER in sync.
        const selectors = [
          "#prompt-textarea",
          "div#prompt-textarea[contenteditable='true']",
          "textarea[data-testid='prompt-textarea']",
          "div[contenteditable='true']",
        ];
        for (const selector of selectors) {
          for (const element of Array.from(document.querySelectorAll(selector))) {
            if (composerIsUsable(element)) return element;
          }
        }
        return null;
      }

      function sendButtonIsUsable(element: Element): boolean {
        if (!(element instanceof HTMLButtonElement)) return false;
        const rect = element.getBoundingClientRect();
        const style = window.getComputedStyle(element);
        return element.isConnected
          && !element.disabled
          && !element.hidden
          && element.getAttribute("aria-disabled") !== "true"
          && element.closest("[inert]") === null
          && rect.width > 0
          && rect.height > 0
          && style.display !== "none"
          && style.visibility !== "hidden"
          && style.visibility !== "collapse"
          && style.pointerEvents !== "none";
      }

      function composerIsUsable(element: Element | null): boolean {
        if (!element) return false;
        const rect = element.getBoundingClientRect();
        const style = window.getComputedStyle(element);
        if (rect.width <= 0 || rect.height <= 0 || style.visibility === "hidden" || style.display === "none") return false;
        if (element instanceof HTMLTextAreaElement) return !element.disabled && !element.readOnly;
        return element.getAttribute("contenteditable") === "true" || element.getAttribute("role") === "textbox";
      }

      function composerText(element: Element | null): string {
        if (!element) return "";
        if (element instanceof HTMLTextAreaElement) return element.value || "";
        // Hidden attachment metadata can appear in textContent. innerText matches the visible
        // composer text used by the pre-submit locator verification. An empty innerText is a real
        // empty visible draft and must not fall back to hidden textContent.
        return (element as HTMLElement).innerText.trim();
      }
    }, beforeAssistantCount, {
      fallback: { error: "answer-snapshot-timeout" },
      timeoutMs: PAGE_EVALUATE_TIMEOUT_MS,
      phase: "answer-snapshot",
      ...evalOptions,
    });
  } catch (err) {
    logPhase("error", { phase: "answer-snapshot", error: errorMessage(err) });
    return { error: err instanceof Error ? err.message : String(err) };
  }
}

async function assistantMessageCount(page: any, evalOptions: EvaluateDiagnosticsOptions = {}): Promise<number> {
  try {
    const value = await evaluateResilient(
      page,
      // MIRROR: selectors.ts#ASSISTANT_MESSAGE_SELECTOR (in-page; cannot import here)
      () => document.querySelectorAll('[data-message-author-role="assistant"]').length,
      {
        fallback: 0,
        timeoutMs: PAGE_EVALUATE_TIMEOUT_MS,
        phase: "assistant-count",
        ...evalOptions,
      },
    );
    return typeof value === "number" ? value : 0;
  } catch (err) {
    logPhase("error", { phase: "assistant-count", error: errorMessage(err) });
    return 0;
  }
}

export async function evaluateResilient<T>(
  page: any,
  fn: () => T | Promise<T>,
  options: EvaluateResilientOptions<T>,
): Promise<T>;
export async function evaluateResilient<T, A>(
  page: any,
  fn: (arg: A) => T | Promise<T>,
  arg: A,
  options: EvaluateResilientOptions<T>,
): Promise<T>;
export async function evaluateResilient<T>(
  page: any,
  fn: (arg?: unknown) => T | Promise<T>,
  argOrOptions: unknown | EvaluateResilientOptions<T>,
  maybeOptions?: EvaluateResilientOptions<T>,
): Promise<T> {
  const hasArg = maybeOptions !== undefined;
  const options = (hasArg ? maybeOptions : argOrOptions) as EvaluateResilientOptions<T>;
  const fallback = options.fallback;
  const timeoutMs = Math.max(1, Math.trunc(options.timeoutMs ?? PAGE_EVALUATE_TIMEOUT_MS));
  const retries = Math.max(0, Math.trunc(options.retries ?? EVALUATE_RETRY_ATTEMPTS));
  const retryDelayMs = Math.max(0, Math.trunc(options.retryDelayMs ?? EVALUATE_RETRY_DELAY_MS));
  const phase = options.phase || "page-evaluate";
  let lastError: unknown;

  for (let attempt = 0; attempt <= retries; attempt += 1) {
    try {
      const operation = hasArg ? page.evaluate(fn, argOrOptions) : page.evaluate(fn);
      return await withTimeout(Promise.resolve(operation), timeoutMs, fallback);
    } catch (err) {
      lastError = err;
      logPhase("error", {
        phase,
        attempt: attempt + 1,
        max_attempts: retries + 1,
        error: errorMessage(err),
      });
      if (isClosedBrowserTargetError(err)) {
        throw new RunnerError(
          "tab-closed",
          "The owned ChatGPT tab was closed while the runner was using it; stopping without opening another attempt.",
        );
      }
      if (!isTransientBrowserError(err)) throw err;
      const url = safePageUrl(page);
      if (isAuthLikeUrl(url)) {
        throw new RunnerError(
          "auth-required",
          `page navigated to an auth/login/challenge URL during evaluate (${url}); not retrying`,
          "auth-required",
        );
      }
      if (attempt < retries) {
        await sleep(retryDelayMs);
        continue;
      }
    }
  }

  await writeEvaluateFailureDump(page, options, lastError);
  return fallback;
}

async function writeEvaluateFailureDump<T>(page: any, options: EvaluateResilientOptions<T>, err: unknown): Promise<void> {
  try {
    if (!options.outDir || typeof options.cdpPort !== "number") return;
    await writeJsonAtomic(join(resolve(options.outDir), "evaluate-failure.json"), {
      ts: new Date().toISOString(),
      phase: options.phase || "page-evaluate",
      error: errorMessage(err),
      page_url: safePageUrl(page),
      cdp_tabs: await cdpTabs(options.cdpPort),
    });
  } catch {
    // Diagnostic dumps must not mask the original evaluate fallback path.
  }
}

export function isAuthLikeUrl(url: string): boolean {
  if (!url) return false;
  const normalized = url.toLowerCase();
  return normalized.includes("/auth/") || normalized.includes("/login") || normalized.includes("/challenge");
}

function safePageUrl(page: any): string {
  try {
    return typeof page?.url === "function" ? String(page.url() || "") : "";
  } catch {
    return "";
  }
}

function ensureTrailingNewline(text: string): string {
  return text.endsWith("\n") ? text : `${text}\n`;
}

function normalizeVisibleText(text: string): string {
  return text
    .replace(/\u00a0/g, " ")
    .split(/\r?\n/)
    .map((line) => line.trim().replace(/\s+/g, " "))
    .filter(Boolean)
    .join("\n");
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function isTransientBrowserError(err: unknown): boolean {
  return TRANSIENT_BROWSER_ERROR_RE.test(errorMessage(err));
}

export function isClosedBrowserTargetError(err: unknown): boolean {
  return CLOSED_BROWSER_TARGET_ERROR_RE.test(errorMessage(err));
}

function logPhase(phase: string, extra?: Record<string, unknown>): void {
  try {
    const payload = extra && Object.keys(extra).length > 0 ? ` ${JSON.stringify(extra)}` : "";
    process.stdout.write(`${new Date().toISOString()} ${phase}${payload}\n`);
  } catch {
    // Logging must never affect browser automation.
  }
}

function withTimeout<T>(operation: Promise<T>, timeoutMs: number, fallback: T): Promise<T> {
  let timedOut = false;
  const guarded = operation.catch((err) => {
    if (timedOut) return fallback;
    throw err;
  });
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => {
      timedOut = true;
      resolve(fallback);
    }, timeoutMs);
    guarded.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (err) => {
        clearTimeout(timer);
        reject(err);
      },
    );
  });
}

function remainingOperationTimeout(deadline: number | undefined, maximumMs: number): number {
  if (deadline === undefined) return maximumMs;
  return Math.max(1, Math.min(maximumMs, deadline - Date.now()));
}

function deadlineBound<T>(
  startOperation: () => Promise<T>,
  deadline: number | undefined,
  label: string,
): Promise<T> {
  if (deadline === undefined) return startOperation();
  const remainingMs = deadline - Date.now();
  if (remainingMs <= 0) {
    return Promise.reject(new Error(`${label} exceeded its absolute deadline`));
  }
  const operation = startOperation();
  let timedOut = false;
  const guarded = operation.catch((err) => {
    if (timedOut) return undefined as T;
    throw err;
  });
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => {
      timedOut = true;
      reject(new Error(`${label} exceeded its absolute deadline`));
    }, remainingMs);
    guarded.then(
      (value) => {
        clearTimeout(timer);
        if (!timedOut) resolve(value);
      },
      (err) => {
        clearTimeout(timer);
        if (!timedOut) reject(err);
      },
    );
  });
}

async function writeJsonWithinDeadline(
  path: string,
  data: unknown,
  deadline: number,
  label: string,
): Promise<void> {
  const remainingMs = deadline - Date.now();
  if (remainingMs <= 0) throw new Error(`${label} exceeded its absolute deadline`);
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), remainingMs);
  try {
    await writeJsonAtomic(path, data, { signal: controller.signal });
    if (controller.signal.aborted) throw new Error(`${label} exceeded its absolute deadline`);
  } catch (err) {
    if (controller.signal.aborted) throw new Error(`${label} exceeded its absolute deadline`);
    throw err;
  } finally {
    clearTimeout(timer);
  }
}

function abortError(): Error {
  const error = new Error("operation aborted");
  error.name = "AbortError";
  return error;
}

function throwIfAborted(signal?: AbortSignal): void {
  if (signal?.aborted) throw abortError();
}

function sleepAbortable(ms: number, signal?: AbortSignal): Promise<void> {
  if (!signal) return sleep(ms);
  throwIfAborted(signal);
  return new Promise<void>((resolveSleep, reject) => {
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", onAbort);
      resolveSleep();
    }, ms);
    const onAbort = () => {
      clearTimeout(timer);
      signal.removeEventListener("abort", onAbort);
      reject(abortError());
    };
    signal.addEventListener("abort", onAbort, { once: true });
  });
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolveSleep) => setTimeout(resolveSleep, ms));
}
