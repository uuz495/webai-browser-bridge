import { createHash, randomUUID } from "node:crypto";
import { existsSync } from "node:fs";
import { copyFile, mkdir, readFile, readdir, realpath, rm, stat, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { basename, join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import {
  appendWarning,
  advanceWorkflow,
  beginWorkflowAttempt,
  isoNow,
  WORKFLOW_SCHEMA_VERSION,
  writeJsonAtomic,
  writeReply,
  writeStatus,
} from "./contract.ts";
import {
  RunnerError,
  asPositiveInteger,
  type ChatGptTask,
  type RunnerAppBindingEvidence,
} from "./types.ts";
import { prepareUploadBundle } from "./upload.ts";
import { describeResultObjects } from "./result-objects.ts";

const SCHEMA_VERSION = 1;
const MAX_PROMPT_CHARS = 512 * 1024;
const MAX_LOGICAL_ATTACHMENTS = 200;
const MAX_BRIDGE_UPLOADS = 20;
const POLL_MILLISECONDS = 500;
const MIN_STRICT_PRO_ACTIVITY_SECONDS = 10;
const CONVERSATION_BIND_TIMEOUT_SECONDS = 180;
const CONVERSATION_REOPEN_EXHAUSTED_LABEL = "conversation-reopen-exhausted-after-task-bound-completion";
// An account-level ChatGPT rate-limit dialog is stronger evidence than the
// short native-host retry cooldown.  Do not rotate fresh root tasks back into
// that account merely because the old 2-hour file has elapsed; wait for either
// a verified recovery (which clears the extension circuit) or this bounded
// quarantine to expire.
const ACCOUNT_RATE_LIMIT_WORKER_QUARANTINE_MS = 24 * 60 * 60 * 1_000;

export function defaultExtensionSubmissionTimeoutSeconds(
  attachmentBytes: number,
  attachmentCount: number,
): number {
  // This deadline protects the pre-submit bridge phase, not the model's answer
  // time.  A suspended MV3 worker cannot make progress regardless of attachment
  // size; allowing upload bytes to inflate this deadline turned a dead claim into
  // a 5-15 minute silent stall.  Extension snapshots provide the durable
  // post-submit boundary, so fail/release an unproven claim promptly.  A
  // full-snapshot investigate task can still spend several minutes selecting a
  // model and uploading its bounded bundle before that boundary appears; 120s
  // caused false failures while Chrome was demonstrably making progress.
  void attachmentBytes;
  return attachmentCount === 0 ? 180 : 300;
}

export function defaultExtensionClaimTimeoutSeconds(
  timeoutMinutes: number,
  queuedAhead: number,
  configured?: unknown,
): number {
  const taskTimeoutSeconds = Math.max(1, Math.floor(timeoutMinutes * 60));
  const parsed = Number(configured);
  if (configured !== undefined && Number.isInteger(parsed) && parsed > 0) {
    return Math.min(parsed, taskTimeoutSeconds);
  }
  // Admission is intentionally asynchronous: several runners can all inspect an
  // empty queue while packaging uploads, then enqueue for a one-slot extension
  // pool together.  A 60-second "empty queue" deadline races that admission and
  // deletes later tasks before the worker can claim them, especially after the
  // first task receives an account-rate-limit response.  Keep a bounded grace
  // window even when the pre-enqueue snapshot was empty; an observed queue still
  // receives the full task budget.
  return queuedAhead > 0 ? taskTimeoutSeconds : Math.min(300, taskTimeoutSeconds);
}

export function hasStrictProActivityEvidence(
  activityVerified: boolean | undefined,
  activityDurationSeconds: number | undefined,
): boolean {
  return activityVerified === true
    && Number.isFinite(activityDurationSeconds)
    && Number(activityDurationSeconds) >= MIN_STRICT_PRO_ACTIVITY_SECONDS;
}

export function extensionAllowsSecretLikeUpload(
  task: Pick<ChatGptTask, "allow_secret_like_upload" | "secret_detection_enabled">,
): boolean {
  return task.allow_secret_like_upload === true || task.secret_detection_enabled === false;
}

export interface ExtensionAppBindingEvidence {
  schemaVersion: number;
  requiredApp: string;
  requestedApps: string[];
  selectedApps: string[];
  selectionVerified: boolean;
  selectionEvidenceSha256: string;
  assistantTurnId: string;
}

export interface ExtensionBridgeResponse {
  schemaVersion: number;
  taskId: string;
  nonce: string;
  ok: boolean;
  submitted: boolean;
  answer?: string;
  modelText?: string;
  conversationUrl?: string;
  conversationTitle?: string;
  assistantTurnId?: string;
  appBinding?: ExtensionAppBindingEvidence;
  tabId?: number;
  tabNonce?: string;
  activityVerified?: boolean;
  activityLabel?: string;
  activityDurationSeconds?: number;
  conversationVerified?: boolean;
  conversationVerificationLabel?: string;
  requestedModelProfile?: string;
  effectiveModelProfile?: string;
  modelFallback?: boolean;
  modelFallbackReason?: string;
  routeRetryCount?: number;
  routeDiagnosticLabel?: string;
  reportPath?: string;
  reportName?: string;
  reportSha256?: string;
  generatedArtifacts?: Array<{
    reportName?: string;
    reportPath?: string;
    reportSha256?: string;
    size?: number;
  }>;
  artifactStatus?: "downloaded" | "unavailable" | "hash_failed";
  artifactWarning?: string;
  errorKind?: string;
  error?: string;
  workerId?: string;
  profileDirectory?: string;
  extensionVersion?: string;
  surfaceVersion?: string;
}

interface DeclaredArtifact { name: string; type: "markdown" | "zip"; }
interface PublishedArtifact extends DeclaredArtifact { path: string; sha256: string; size: number; }

function declaredArtifacts(answer: string): DeclaredArtifact[] {
  const blocks = [...answer.matchAll(/<webai-artifacts>\s*([\s\S]*?)\s*<\/webai-artifacts>/giu)];
  if (blocks.length === 0) return [];
  if (blocks.length !== 1) throw new RunnerError("artifact-manifest-invalid", "answer contained multiple webai-artifacts manifests", "error", { phase: "accept", submitted: true });
  let parsed: unknown;
  try { parsed = JSON.parse(blocks[0]?.[1] ?? ""); }
  catch { throw new RunnerError("artifact-manifest-invalid", "webai-artifacts manifest was not valid JSON", "error", { phase: "accept", submitted: true }); }
  const files = (parsed as { files?: unknown })?.files;
  if (!Array.isArray(files) || files.length > 8) throw new RunnerError("artifact-manifest-invalid", "webai-artifacts files must be an array of at most 8 entries", "error", { phase: "accept", submitted: true });
  const seen = new Set<string>();
  return files.map((entry) => {
    const record = entry as { name?: unknown; type?: unknown };
    const name = String(record?.name ?? "").trim();
    const type = String(record?.type ?? "").trim().toLowerCase();
    const expected = name.toLowerCase().endsWith(".md") ? "markdown" : name.toLowerCase().endsWith(".zip") ? "zip" : "";
    const key = name.toLowerCase();
    if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,239}\.(?:md|zip)$/iu.test(name) || name.includes("..") || type !== expected || seen.has(key)) {
      throw new RunnerError("artifact-manifest-invalid", `invalid artifact declaration ${name || "unnamed"}`, "error", { phase: "accept", submitted: true });
    }
    seen.add(key);
    return { name, type: type as "markdown" | "zip" };
  });
}

function answerWithoutArtifactManifest(answer: string): string {
  return answer.replace(/\s*<webai-artifacts>[\s\S]*?<\/webai-artifacts>\s*/giu, "\n").trim();
}

export function requiredInvestigateReportName(task: Pick<ChatGptTask, "intent" | "prompt">): string | undefined {
  if (task.intent !== "investigate") return undefined;
  const matches = [...task.prompt.matchAll(/^WEBAI-REQUIRED-(?:ARTIFACT|REPORT):\s*([^\r\n]+)\s*$/gmu)];
  if (matches.length !== 1) {
    throw new RunnerError("bad-task", "investigate prompt must contain exactly one WEBAI-REQUIRED-ARTIFACT marker");
  }
  const name = matches[0]?.[1]?.trim() ?? "";
  if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,239}\.(?:md|zip)$/iu.test(name) || name.includes("..")) {
    throw new RunnerError("bad-task", "investigate artifact marker is not a safe Markdown or ZIP basename");
  }
  return name;
}

export function hasTaskBoundConversationRecoveryEvidence(
  task: Pick<ChatGptTask, "intent" | "prompt">,
  response: ExtensionBridgeResponse,
): boolean {
  if (
    response.submitted !== true
    || response.conversationVerified !== false
    || response.conversationVerificationLabel !== CONVERSATION_REOPEN_EXHAUSTED_LABEL
    || !response.answer?.trim()
    || !response.conversationUrl?.trim()
    || !response.conversationTitle?.trim()
  ) {
    return false;
  }
  const requiredReportName = requiredInvestigateReportName(task);
  if (!requiredReportName) return true;
  return response.artifactStatus === "downloaded"
    && response.reportName === requiredReportName
    && Boolean(response.reportPath?.trim());
}

interface InvestigateArtifactResult {
  downloads: string[];
  artifact: "downloaded" | "reconstructed_from_answer" | "unavailable" | "hash_failed";
  warning?: string;
  sha256?: string;
}

async function persistInvestigateReport(
  task: ChatGptTask,
  response: ExtensionBridgeResponse,
  outDir: string,
): Promise<InvestigateArtifactResult> {
  const requiredName = requiredInvestigateReportName(task);
  if (!requiredName) return { downloads: [], artifact: "unavailable" };
  if (response.artifactStatus !== "downloaded" || response.reportName !== requiredName || !response.reportPath) {
    const recoveredAnswer = task.recovery_conversation_url && response.answer?.trim();
    if (recoveredAnswer) {
      const downloadsDir = join(resolve(outDir), "downloads");
      await mkdir(downloadsDir, { recursive: true });
      const destination = join(downloadsDir, requiredName);
      const body = `${recoveredAnswer}\n`;
      await writeFile(destination, body, { encoding: "utf8" });
      return {
        downloads: [destination],
        artifact: "reconstructed_from_answer",
        warning: response.artifactWarning
          ?? `ChatGPT no longer exposed the historical ${requiredName} download control; reconstructed the report from the verified persisted answer.`,
        sha256: createHash("sha256").update(body).digest("hex"),
      };
    }
    return {
      downloads: [],
      artifact: response.artifactStatus ?? "unavailable",
      warning: response.artifactWarning ?? `ChatGPT did not expose a downloadable ${requiredName}; the research answer remains usable.`,
    };
  }
  try {
    const source = await realpath(resolve(response.reportPath));
    const metadata = await stat(source);
    if (!metadata.isFile()) throw new Error("staged report is not a regular file");
    const body = await readFile(source);
    const actual = createHash("sha256").update(body).digest("hex");
    if (response.reportSha256 && actual !== response.reportSha256.toLowerCase()) {
      return { downloads: [], artifact: "hash_failed", warning: "the staged report changed after local hashing" };
    }
    const downloadsDir = join(resolve(outDir), "downloads");
    await mkdir(downloadsDir, { recursive: true });
    const destination = join(downloadsDir, requiredName);
    await copyFile(source, destination);
    return { downloads: [destination], artifact: "downloaded", sha256: actual };
  } catch (error) {
    return { downloads: [], artifact: "hash_failed", warning: String(error) };
  }
}

async function persistGeneratedArtifacts(
  response: ExtensionBridgeResponse,
  outDir: string,
  declared: DeclaredArtifact[],
): Promise<PublishedArtifact[]> {
  const records = response.generatedArtifacts?.slice(0, 8) ?? [];
  if (records.length !== declared.length) throw new RunnerError("artifact-manifest-mismatch", "declared and downloaded artifact counts differ", "error", { phase: "accept", submitted: true });
  const downloadsDir = join(resolve(outDir), "downloads");
  const downloads: PublishedArtifact[] = [];
  const seen = new Set<string>();
  for (const record of records) {
    const name = record.reportName?.trim() ?? "";
    if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,239}\.(?:md|zip)$/i.test(name)
      || name.includes("..")
      || seen.has(name.toLowerCase())
      || !record.reportPath) {
      throw new Error("extension returned an invalid generated artifact record");
    }
    const declaration = declared.find((entry) => entry.name.toLowerCase() === name.toLowerCase());
    if (!declaration) throw new RunnerError("artifact-manifest-mismatch", `downloaded artifact ${name} was not declared`, "error", { phase: "accept", submitted: true });
    try {
      const source = await realpath(resolve(record.reportPath));
      const metadata = await stat(source);
      if (!metadata.isFile()) throw new Error("staged generated artifact is not a regular file");
      const body = await readFile(source);
      if (declaration.type === "zip" && !(body[0] === 0x50 && body[1] === 0x4b)) throw new Error("generated ZIP did not contain ZIP bytes");
      if (declaration.type === "markdown") new TextDecoder("utf-8", { fatal: true }).decode(body);
      const actual = createHash("sha256").update(body).digest("hex");
      if (record.reportSha256 && actual !== record.reportSha256.toLowerCase()) {
        throw new Error("staged generated artifact hash mismatch");
      }
      await mkdir(downloadsDir, { recursive: true });
      const destination = join(downloadsDir, name);
      let copied = false;
      let lastError: unknown;
      for (let attempt = 1; attempt <= 3; attempt += 1) {
        try {
          await copyFile(source, destination);
          copied = true;
          break;
        } catch (error) {
          lastError = error;
          if (attempt < 3) await new Promise((resolveDelay) => setTimeout(resolveDelay, attempt * 250));
        }
      }
      if (!copied) throw lastError ?? new Error("generated artifact copy failed");
      downloads.push({ ...declaration, path: destination, sha256: actual, size: body.length });
      seen.add(name.toLowerCase());
    } catch (error) {
      throw new RunnerError("generated-artifact-invalid", `could not persist generated artifact ${name}: ${String(error)}`, "error", { phase: "accept", submitted: true });
    }
  }
  return downloads;
}

export function hasControlledExtraHighFallbackEvidence(
  response: Pick<ExtensionBridgeResponse,
    | "modelFallback"
    | "requestedModelProfile"
    | "effectiveModelProfile"
    | "modelText">,
): boolean {
  return response.modelFallback === true
    && response.requestedModelProfile === "chatgpt-pro"
    && response.effectiveModelProfile === "chatgpt-thinking-max"
    // ChatGPT's compact picker can concatenate the family and effort labels
    // (for example "5.6 SolExtra High"). This is still explicit Extra High
    // evidence; requiring a word boundary before "Extra" rejects that UI form.
    && /(?:Extra\s+High|xhigh|x-high)/i.test(response.modelText?.trim() || "");
}

export function hasTrustedExtraHighFallbackEvidence(
  response: Pick<ExtensionBridgeResponse,
    | "modelFallback"
    | "requestedModelProfile"
    | "effectiveModelProfile"
    | "modelText"
    | "activityVerified"
    | "activityDurationSeconds">,
): boolean {
  return hasControlledExtraHighFallbackEvidence(response)
    && hasStrictProActivityEvidence(response.activityVerified, response.activityDurationSeconds);
}

export function hasVerifiedDirectExtraHighEvidence(
  response: Pick<ExtensionBridgeResponse,
    | "modelFallback"
    | "requestedModelProfile"
    | "effectiveModelProfile"
    | "modelText"
    | "activityVerified"
    | "activityDurationSeconds">,
): boolean {
  return response.modelFallback !== true
    && response.requestedModelProfile === "chatgpt-thinking-max"
    && response.effectiveModelProfile === "chatgpt-thinking-max"
    && /(?:Extra\s+High|xhigh|x-high)/i.test(response.modelText?.trim() || "")
    && hasStrictProActivityEvidence(response.activityVerified, response.activityDurationSeconds);
}

interface ExtensionWorkerContract {
  schemaVersion: number;
  workerId: string;
  profileDirectory: string;
  enrolledAt: string;
}

/**
 * Optional operator-owned routing boundary.  Keeping an enrolled worker's
 * registry on disk is useful for recovery and audit, but must not implicitly
 * make that Chrome account eligible for new root tasks.  When this file is
 * present, only its explicit worker ids may receive unpinned work.
 */
interface ExtensionWorkerRoutingPolicy {
  schemaVersion: number;
  allowedWorkerIds?: string[];
  // Set whenever a route-safety change requires a live extension reload.
  // A worker with an older MV3 service worker is deliberately ineligible.
  requiredExtensionVersion?: string;
  requiredSurfaceVersion?: string;
}

interface ExtensionProfileProjectRoute {
  projectName?: string | null;
  projectUrl?: string | null;
}

interface ExtensionProjectRouting {
  schemaVersion: number;
  profiles?: Record<string, ExtensionProfileProjectRoute | null>;
}

export interface ExtensionWorkerProjectRoute {
  projectName?: string;
  projectUrl?: string;
}

interface ExtensionWorkerHeartbeat {
  schemaVersion: number;
  workerId: string;
  profileDirectory: string;
  extensionVersion?: string;
  surfaceVersion?: string;
  observedAt: string;
}

interface ExtensionWorkerCapabilities {
  schemaVersion: number;
  workerId: string;
  profileDirectory: string;
  strictPro: "available" | "unavailable";
  observedAtMs: number;
  evidence?: string;
}

const STRICT_PRO_NEGATIVE_CAPABILITY_TTL_MS = 6 * 60 * 60 * 1_000;

function isFreshStrictProUnavailability(
  capabilities: ExtensionWorkerCapabilities | undefined,
  contract: ExtensionWorkerContract,
  nowMs = Date.now(),
): boolean {
  return capabilities?.schemaVersion === SCHEMA_VERSION
    && capabilities.workerId === contract.workerId
    && capabilities.profileDirectory === contract.profileDirectory
    && capabilities.strictPro === "unavailable"
    && Number.isFinite(capabilities.observedAtMs)
    && nowMs - capabilities.observedAtMs <= STRICT_PRO_NEGATIVE_CAPABILITY_TTL_MS;
}

export interface ExtensionClaimReceipt {
  schemaVersion: number;
  taskId: string;
  nonce: string;
  workerId: string;
  profileDirectory: string;
  extensionVersion?: string;
  surfaceVersion?: string;
  claimedAt: string;
}

export interface ExtensionSubmissionRecovery {
  previousStatus?: {
    status?: string;
    error_kind?: string;
  };
  previousClaim?: ExtensionClaimReceipt;
}

export async function captureExtensionSubmissionRecovery(
  outDir: string,
): Promise<ExtensionSubmissionRecovery> {
  return {
    previousStatus: await readJson<ExtensionSubmissionRecovery["previousStatus"]>(
      join(resolve(outDir), "status.json"),
    ),
    previousClaim: await readJson<ExtensionClaimReceipt>(
      join(resolve(outDir), "extension-claim.json"),
    ),
  };
}

interface ExtensionTaskSnapshot {
  schemaVersion: number;
  taskId: string;
  nonce?: string;
  phase: string;
  capturedAt?: string;
  pageUrl?: string;
  pageTitle?: string;
  pageState?: {
    userCount?: number;
    userAnswer?: string;
    userAnswerTail?: string;
    userAnswerLength?: number;
    generating?: boolean;
  };
  imagePath?: string;
}

export interface ExtensionTaskProgress {
  schemaVersion: number;
  taskId: string;
  nonce: string;
  phase: "submitted" | "conversation_bound";
  promptSha256: string;
  userTurnId: string;
  conversationUrl: string;
  capturedAt?: string;
  workerId: string;
  profileDirectory: string;
}

function canonicalProgressConversationUrl(value: unknown): string {
  const text = String(value ?? "").trim();
  return /^https:\/\/chatgpt\.com\/(?:g\/g-p-[A-Za-z0-9_-]+\/)?c\/[A-Za-z0-9-]+\/?$/.test(text)
    ? text.replace(/\/$/, "")
    : "";
}

export function extensionRequiresConversationProgress(value: unknown): boolean {
  const match = /^(\d+)\.(\d+)\.(\d+)$/.exec(String(value ?? "").trim());
  if (!match) return false;
  const [major, minor, patch] = match.slice(1).map(Number);
  if (major !== 0) return major > 0;
  if (minor !== 11) return minor > 11;
  return patch >= 183;
}

export function verifiedExtensionTaskProgress(
  value: unknown,
  expected: { taskId: string; nonce: string; promptSha256: string; workerId: string; profileDirectory: string },
): ExtensionTaskProgress | undefined {
  if (!value || typeof value !== "object") return undefined;
  const progress = value as Partial<ExtensionTaskProgress>;
  if (
    progress.schemaVersion !== SCHEMA_VERSION
    || progress.taskId !== expected.taskId
    || progress.nonce !== expected.nonce
    || progress.promptSha256 !== expected.promptSha256
    || progress.workerId !== expected.workerId
    || progress.profileDirectory !== expected.profileDirectory
    || !["submitted", "conversation_bound"].includes(String(progress.phase ?? ""))
    || typeof progress.userTurnId !== "string"
    || progress.userTurnId.length === 0
  ) return undefined;
  const conversationUrl = String(progress.conversationUrl ?? "");
  if (progress.phase === "conversation_bound" && !canonicalProgressConversationUrl(conversationUrl)) return undefined;
  return {
    ...progress,
    schemaVersion: SCHEMA_VERSION,
    taskId: expected.taskId,
    nonce: expected.nonce,
    promptSha256: expected.promptSha256,
    workerId: expected.workerId,
    profileDirectory: expected.profileDirectory,
    phase: progress.phase as "submitted" | "conversation_bound",
    userTurnId: progress.userTurnId,
    conversationUrl,
  };
}

async function readVerifiedExtensionTaskProgress(
  root: string,
  expected: { taskId: string; nonce: string; promptSha256: string; workerId: string; profileDirectory: string },
): Promise<ExtensionTaskProgress | undefined> {
  const value = await readJson<unknown>(join(root, "progress", `${expected.taskId}.json`));
  return verifiedExtensionTaskProgress(value, expected);
}

function normalizeConversationText(value: unknown): string {
  return String(value ?? "")
    .replace(/[\u200b\u2060\ufeff]/g, "")
    // ChatGPT renders Markdown syntax instead of preserving the source characters in the
    // visible user turn.  Connector mentions also render as a plain pill label, and collapsed
    // long turns append a UI-only `Show more` suffix.  Normalize those presentation changes
    // before comparing the task-bound snapshot with the exact prompt kept in the ledger.
    .replace(/[`*_~]/g, "")
    .replace(/(^|\s)@(?=[\p{L}\p{N}_-])/gu, "$1")
    .replace(/\s+Show more\s*$/i, "")
    .replace(/\s+/g, " ")
    .trim();
}

export function submissionPromptMatches(actualValue: unknown, expectedValue: unknown): boolean {
  const actual = normalizeConversationText(actualValue);
  const expected = normalizeConversationText(expectedValue);
  if (!actual || !expected) return false;
  if (actual === expected || actual.includes(expected) || expected.includes(actual)) return true;
  // Attached full-snapshot turns can remain collapsed while generation is in progress.  In that
  // rendering ChatGPT shows attachment chrome followed by only the stable `# Pro investigate`
  // prompt prefix.  The caller still requires the task id and nonce on the post-submit snapshot,
  // so accepting this specific prefix avoids misclassifying a durably submitted task as a safe
  // pre-submit retry without weakening cross-task correlation.
  const investigateMarker = "# Pro investigate";
  const markerIndex = actual.toLowerCase().indexOf(investigateMarker.toLowerCase());
  if (markerIndex > 0 && expected.toLowerCase().startsWith(investigateMarker.toLowerCase())) {
    const visiblePrompt = actual.slice(markerIndex);
    if (expected.toLowerCase().startsWith(visiblePrompt.toLowerCase())) return true;
  }
  if (expected.length < 80 || actual.length < Math.min(80, expected.length)) return false;
  const markerLength = Math.min(240, Math.max(80, Math.floor(expected.length / 4)));
  return actual.includes(expected.slice(0, markerLength))
    && actual.includes(expected.slice(-markerLength))
    && actual.length >= expected.length * 0.75;
}

function taskBoundSubmissionPrompt(promptValue: unknown, taskId: string, nonce: string): string {
  const lines = String(promptValue ?? "").split(/\r?\n/);
  if (["@GitHub @Google Drive", "@GitHub", "@Google Drive"].includes(lines[0]?.trim())) {
    lines.shift();
    while (lines[0]?.trim() === "") lines.shift();
  }
  const prompt = lines.join("\n");
  return `${prompt}\n\n[WebAI transport binding: task=${taskId}; nonce=${nonce}. Do not discuss this marker.]`;
}

export function submissionSnapshotPromptMatches(
  pageState: {
    userAnswer?: unknown;
    userAnswerTail?: unknown;
    userAnswerLength?: unknown;
  } | undefined,
  expectedPrompt: unknown,
  taskId: string,
  nonce: string,
): boolean {
  const headSource = String(pageState?.userAnswer ?? "");
  const observedLength = Number(pageState?.userAnswerLength);
  const rangeSnapshot = Number.isInteger(observedLength) && observedLength > headSource.length;
  if (!rangeSnapshot) return submissionPromptMatches(headSource, expectedPrompt);

  const head = normalizeConversationText(headSource);
  const tail = normalizeConversationText(pageState?.userAnswerTail);
  const expected = normalizeConversationText(taskBoundSubmissionPrompt(expectedPrompt, taskId, nonce));
  if (!head || !tail || !expected) return false;
  const markerLength = Math.min(240, Math.max(80, Math.floor(expected.length / 4)));
  return head.includes(expected.slice(0, markerLength))
    && tail.includes(expected.slice(-markerLength))
    && observedLength >= expected.length * 0.75;
}

async function findVerifiedPostSubmitSnapshot(
  root: string,
  taskId: string,
  nonce: string,
  prompt: string,
): Promise<{ snapshot: ExtensionTaskSnapshot; metadataPath: string } | undefined> {
  const diagnostics = join(root, "diagnostics");
  let names: string[];
  try {
    names = await readdir(diagnostics);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined;
    throw error;
  }
  const candidates = names
    .filter((name) =>
      (
        name.startsWith(`${taskId}-post-submit-`)
        || name.startsWith(`${taskId}-recovered-completed-`)
      )
      && name.endsWith(".json"))
    .sort()
    .reverse();
  for (const name of candidates) {
    const metadataPath = join(diagnostics, name);
    const snapshot = await readJson<ExtensionTaskSnapshot>(metadataPath);
    if (
      snapshot?.schemaVersion === SCHEMA_VERSION
      && snapshot.taskId === taskId
      && snapshot.nonce === nonce
      && ["post-submit", "recovered-completed"].includes(snapshot.phase)
      && submissionSnapshotPromptMatches(snapshot.pageState, prompt, taskId, nonce)
    ) {
      return { snapshot, metadataPath };
    }
  }
  return undefined;
}

function bridgeRoot(): string {
  const configured = process.env.WEBAI_EXTENSION_BRIDGE_DIR?.trim();
  return resolve(configured || join(homedir(), ".webai-dispatch", "extension-bridge"));
}

export function validatedAppBinding(
  task: ChatGptTask,
  response: ExtensionBridgeResponse,
): RunnerAppBindingEvidence | undefined {
  const requiredApp = task.required_app?.trim();
  if (!requiredApp) return undefined;
  const binding = response.appBinding;
  const assistantTurnId = response.assistantTurnId?.trim();
  const validDigest = typeof binding?.selectionEvidenceSha256 === "string"
    && /^[0-9a-f]{64}$/u.test(binding.selectionEvidenceSha256);
  const exactBinding = binding?.schemaVersion === 1
    && binding.requiredApp === requiredApp
    && binding.selectionVerified === true
    && Array.isArray(binding.requestedApps)
    && binding.requestedApps.length === 1
    && binding.requestedApps[0] === requiredApp
    && Array.isArray(binding.selectedApps)
    && binding.selectedApps.length === 1
    && binding.selectedApps[0] === requiredApp
    && typeof assistantTurnId === "string"
    && assistantTurnId.length > 0
    && binding.assistantTurnId === assistantTurnId
    && validDigest;
  if (!exactBinding) {
    throw new RunnerError(
      "required-app-binding-reject",
      "the extension did not return an exact assistant-turn-bound App selection record",
      "error",
      { phase: "accept", submitted: true },
    );
  }
  return {
    schema_version: 1,
    required_app: requiredApp,
    requested_apps: [requiredApp],
    selected_apps: [requiredApp],
    selection_verified: true,
    selection_evidence_sha256: binding.selectionEvidenceSha256,
    assistant_turn_id: assistantTurnId,
  };
}

function safeTaskId(outDir: string): string {
  const taskId = basename(resolve(outDir));
  if (!/^[A-Za-z0-9_-]{1,128}$/.test(taskId)) {
    throw new RunnerError("bad-task", "extension bridge task id is not filesystem-safe");
  }
  return taskId;
}

export async function validateExtensionTaskAttachments(task: ChatGptTask): Promise<string[]> {
  if (task.provider !== "chatgpt") {
    throw new RunnerError("bad-task", "extension bridge supports only ChatGPT tasks");
  }
  if (typeof task.prompt !== "string" || task.prompt.length === 0 || task.prompt.length > MAX_PROMPT_CHARS) {
    throw new RunnerError("bad-task", `prompt must contain 1..${MAX_PROMPT_CHARS} characters`);
  }
  if (task.attachments !== undefined && !Array.isArray(task.attachments)) {
    throw new RunnerError("bad-task", "attachments must be an array");
  }
  if ((task.attachments?.length ?? 0) > MAX_LOGICAL_ATTACHMENTS) {
    throw new RunnerError(
      "bad-task",
      `extension bridge accepts at most ${MAX_LOGICAL_ATTACHMENTS} logical attachments`,
    );
  }
  const attachments: string[] = [];
  for (const value of task.attachments ?? []) {
    if (typeof value !== "string" || !value.trim()) {
      throw new RunnerError("bad-task", "every extension bridge attachment must be a path string");
    }
    const path = await realpath(resolve(value));
    const metadata = await stat(path);
    if (!metadata.isFile()) throw new RunnerError("bad-task", `attachment is not a regular file: ${path}`);
    attachments.push(path);
  }
  if (task.reuse_tab_nonce && (!task.parent_conversation_url || !task.parent_conversation_title)) {
    throw new RunnerError("bad-task", "follow-up reuse requires parent conversation identity");
  }
  return attachments;
}

async function readResponse(path: string): Promise<ExtensionBridgeResponse | undefined> {
  try {
    return parseJsonFileText<ExtensionBridgeResponse>(await readFile(path, { encoding: "utf8" }));
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined;
    throw error;
  }
}

async function readJson<T>(path: string): Promise<T | undefined> {
  try {
    return parseJsonFileText<T>(await readFile(path, { encoding: "utf8" }));
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined;
    throw error;
  }
}

function parseJsonFileText<T>(text: string): T {
  // Windows PowerShell 5.1 writes `-Encoding UTF8` with a BOM. Routing policy
  // and bridge control files are operator-owned JSON, so accept that standard
  // UTF-8 form while preserving strict JSON parsing for the remaining bytes.
  return JSON.parse(text.replace(/^\uFEFF/, "")) as T;
}

export function canonicalChatGptProjectUrl(value: unknown): string | undefined {
  try {
    const url = new URL(String(value ?? ""));
    if (
      url.protocol !== "https:"
      || url.hostname !== "chatgpt.com"
      || url.port
      || url.username
      || url.password
      || !/^\/g\/g-p-[A-Za-z0-9_-]+\/project\/?$/.test(url.pathname)
    ) {
      return undefined;
    }
    return `${url.origin}${url.pathname.replace(/\/$/, "")}`;
  } catch {
    return undefined;
  }
}

export function requestedProjectRoute(value: unknown): ExtensionWorkerProjectRoute | undefined {
  if (value === undefined || value === null) return undefined;
  const selector = String(value).trim();
  if (!selector) return undefined;
  const projectUrl = canonicalChatGptProjectUrl(selector);
  if (projectUrl) return { projectUrl };
  if (selector.includes("://")) {
    throw new RunnerError(
      "extension-project-route-invalid",
      "the requested ChatGPT project URL is not canonical",
    );
  }
  if (selector.length > 256 || /[\u0000-\u001f\u007f]/.test(selector)) {
    throw new RunnerError(
      "extension-project-route-invalid",
      "the requested ChatGPT project name is invalid",
    );
  }
  return { projectName: selector };
}

export async function workerProjectRoute(
  root: string,
  worker: Pick<ExtensionWorkerContract, "profileDirectory">,
): Promise<ExtensionWorkerProjectRoute | undefined> {
  const routing = await readJson<ExtensionProjectRouting>(join(root, "project-routing.json"));
  if (!routing) return undefined;
  if (routing.schemaVersion !== SCHEMA_VERSION || !routing.profiles || typeof routing.profiles !== "object") {
    throw new RunnerError("extension-project-routing-invalid", "extension project-routing.json has an invalid schema");
  }
  const route = routing.profiles[worker.profileDirectory];
  if (!route?.projectUrl) return undefined;
  const projectUrl = canonicalChatGptProjectUrl(route.projectUrl);
  if (!projectUrl) {
    throw new RunnerError(
      "extension-project-route-invalid",
      `the project route for Chrome profile ${worker.profileDirectory} is not a canonical ChatGPT project URL`,
    );
  }
  const projectName = typeof route.projectName === "string" && route.projectName.trim()
    ? route.projectName.trim().slice(0, 256)
    : undefined;
  return { projectName, projectUrl };
}

function validWorkerContract(contract: ExtensionWorkerContract | undefined): contract is ExtensionWorkerContract {
  return Boolean(
    contract
    && contract.schemaVersion === SCHEMA_VERSION
    && /^[A-Za-z0-9-]{1,128}$/.test(contract.workerId)
    && /^[A-Za-z0-9 _.-]{1,128}$/.test(contract.profileDirectory),
  );
}

async function enrolledWorkerContracts(root: string): Promise<ExtensionWorkerContract[]> {
  const contracts = new Map<string, ExtensionWorkerContract>();
  const legacy = await readJson<ExtensionWorkerContract>(join(root, "worker-contract.json"));
  if (validWorkerContract(legacy)) contracts.set(legacy.workerId, legacy);
  try {
    const entries = await readdir(join(root, "workers"), { withFileTypes: true });
    for (const entry of entries) {
      if (!entry.isDirectory() || !/^[A-Za-z0-9-]{1,128}$/.test(entry.name)) continue;
      const contract = await readJson<ExtensionWorkerContract>(join(root, "workers", entry.name, "contract.json"));
      if (validWorkerContract(contract) && contract.workerId === entry.name) contracts.set(contract.workerId, contract);
    }
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
  }
  const enrolled = [...contracts.values()];
  const routing = await readJson<ExtensionWorkerRoutingPolicy>(join(root, "worker-routing-policy.json"));
  const allowed = Array.isArray(routing?.allowedWorkerIds)
    ? new Set(routing.allowedWorkerIds.filter((workerId) => /^[A-Za-z0-9-]{1,128}$/.test(workerId)))
    : undefined;
  // Automation is opt-in twice: Default is never eligible, and every other
  // profile must be present in a non-empty routing allowlist. This prevents a
  // stale enrollment from opening ChatGPT in an account the operator did not
  // select for automation.
  const eligible = enrolled.filter(
    (contract) => contract.profileDirectory.trim().toLowerCase() !== "default",
  );
  return allowed && allowed.size > 0
    ? eligible.filter((contract) => allowed.has(contract.workerId))
    : [];
}

async function workerHeartbeat(root: string, contract: ExtensionWorkerContract): Promise<ExtensionWorkerHeartbeat | undefined> {
  const registered = await readJson<ExtensionWorkerHeartbeat>(
    join(root, "workers", contract.workerId, "heartbeat.json"),
  );
  if (registered?.workerId === contract.workerId && registered.profileDirectory === contract.profileDirectory) {
    return registered;
  }
  const legacy = await readJson<ExtensionWorkerHeartbeat>(join(root, "worker-heartbeat.json"));
  return legacy?.workerId === contract.workerId && legacy.profileDirectory === contract.profileDirectory
    ? legacy
    : undefined;
}

function heartbeatIsFresh(heartbeat: ExtensionWorkerHeartbeat | undefined, nowMs = Date.now()): boolean {
  const observed = Number(heartbeat?.observedAt);
  // MV3 service workers may sleep between 30-second chrome.alarms wakeups. Allow one delayed
  // alarm without treating an enrolled idle account as offline.
  return Number.isFinite(observed) && observed > 0 && nowMs - observed <= 90_000;
}

async function requiredExtensionVersion(root: string): Promise<string | undefined> {
  const routing = await readJson<ExtensionWorkerRoutingPolicy>(join(root, "worker-routing-policy.json"));
  const version = String(routing?.requiredExtensionVersion ?? "").trim();
  return /^\d+\.\d+\.\d+$/.test(version) ? version : undefined;
}

async function requiredSurfaceVersion(root: string): Promise<string | undefined> {
  const routing = await readJson<ExtensionWorkerRoutingPolicy>(join(root, "worker-routing-policy.json"));
  const version = String(routing?.requiredSurfaceVersion ?? "").trim();
  return /^[A-Za-z0-9._-]{1,128}$/.test(version) ? version : undefined;
}

function heartbeatHasRequiredVersion(
  heartbeat: ExtensionWorkerHeartbeat | undefined,
  expectedVersion: string | undefined,
): boolean {
  return expectedVersion === undefined || heartbeat?.extensionVersion === expectedVersion;
}

function heartbeatHasRequiredSurface(
  heartbeat: ExtensionWorkerHeartbeat | undefined,
  expectedVersion: string | undefined,
): boolean {
  return expectedVersion === undefined || heartbeat?.surfaceVersion === expectedVersion;
}

async function workerAssignedTaskCount(root: string, workerId: string): Promise<number> {
  let count = 0;
  const now = Date.now();
  for (const directory of ["pending", "claimed"]) {
    let names: string[] = [];
    try {
      names = await readdir(join(root, directory));
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
    }
    for (const name of names) {
      if (!name.endsWith(".json")) continue;
      if (existsSync(join(root, "completed", name))) continue;
      const task = await readJson<{
        requiredWorkerId?: string;
        createdAt?: string;
        timeoutSeconds?: number;
      }>(join(root, directory, name));
      const createdAtValue = String(task?.createdAt ?? "").trim();
      const numericCreatedAt = Number(createdAtValue);
      const createdAtMs = Number.isFinite(numericCreatedAt) && numericCreatedAt >= 1_000_000_000_000
        ? numericCreatedAt
        : Date.parse(createdAtValue);
      const timeoutSeconds = Number(task?.timeoutSeconds);
      if (
        Number.isFinite(createdAtMs)
        && Number.isFinite(timeoutSeconds)
        && timeoutSeconds > 0
        && now >= createdAtMs + timeoutSeconds * 1_000
      ) {
        continue;
      }
      if (task?.requiredWorkerId === workerId) count += 1;
    }
  }
  return count;
}

function isDismissibleTooManyRequestsEvidence(value: unknown): boolean {
  const evidence = String(value ?? "").slice(0, 240);
  return /account-rate-limited/i.test(evidence)
    && /too many requests/i.test(evidence)
    && /(?:^|\s)got it(?:\s|$)/i.test(evidence);
}

async function workerCooldownUntil(root: string, workerId: string): Promise<number> {
  const cooldownPath = join(root, "workers", workerId, "cooldown.json");
  const cooldown = await readJson<{ avoidUntilMs?: number; lastRateLimitAtMs?: number; reason?: string }>(
    cooldownPath,
  );
  const bridgeStatus = await readJson<{
    state?: {
      miniRouteCircuit?: {
        streak?: number;
        lastMiniAtMs?: number;
        lastMiniEvidence?: string;
      };
    };
  }>(join(root, "workers", workerId, "bridge-status.json"));
  const circuit = bridgeStatus?.state?.miniRouteCircuit;
  const lastRateLimitAt = Number(circuit?.lastMiniAtMs);
  const dismissibleUiEvidence = isDismissibleTooManyRequestsEvidence(circuit?.lastMiniEvidence);
  const nativeRateLimitAt = Number(cooldown?.lastRateLimitAtMs);
  const matchingLegacyNativeCooldown = dismissibleUiEvidence
    && cooldown?.reason === "account-rate-limited"
    && Number.isFinite(lastRateLimitAt)
    && Number.isFinite(nativeRateLimitAt)
    && Math.abs(lastRateLimitAt - nativeRateLimitAt) <= 5_000;
  if (matchingLegacyNativeCooldown) {
    // Best-effort migration cleanup: this file was written by the same legacy
    // page-notice misclassification, so retaining it would keep surfacing stale
    // account throttle state even though the worker is now eligible.
    await rm(cooldownPath, { force: true }).catch(() => undefined);
  }
  const nativeCooldownUntil = matchingLegacyNativeCooldown
    ? 0
    : Number.isFinite(cooldown?.avoidUntilMs) ? Number(cooldown?.avoidUntilMs) : 0;
  const accountRateLimited = !dismissibleUiEvidence
    && Number(circuit?.streak) > 0
    && /account-rate-limited|too many requests/i.test(String(circuit?.lastMiniEvidence ?? ""));
  const accountQuarantineUntil = accountRateLimited && Number.isFinite(lastRateLimitAt)
    ? lastRateLimitAt + ACCOUNT_RATE_LIMIT_WORKER_QUARANTINE_MS
    : 0;
  return Math.max(nativeCooldownUntil, accountQuarantineUntil);
}

/**
 * A non-zero circuit streak is durable evidence that this account must not be
 * asked to produce another strict-Pro research turn.  The extension changes
 * such a root request into a separately verified Extra High conversation
 * before it submits text.  This is intentionally independent of the native
 * account-rate-limit quarantine: that quarantine must not make the fallback
 * lane unavailable forever.
 */
async function workerHasXHighLock(root: string, workerId: string): Promise<boolean> {
  const bridgeStatus = await readJson<{
    state?: { miniRouteCircuit?: { streak?: number } };
  }>(join(root, "workers", workerId, "bridge-status.json"));
  return Number(bridgeStatus?.state?.miniRouteCircuit?.streak) > 0;
}

function taskRequiresStrictPro(task: Pick<ChatGptTask, "model_profile">): boolean {
  return (task.model_profile?.trim() || "chatgpt-pro") === "chatgpt-pro";
}

async function workerCanServeTask(
  root: string,
  contract: ExtensionWorkerContract,
  task: Pick<ChatGptTask, "model_profile">,
): Promise<boolean> {
  if (!taskRequiresStrictPro(task)) return true;
  // The extension will take an XHigh-locked account through its controlled
  // fallback path.  Do not reject it here merely because the original task
  // envelope was labelled chatgpt-pro.
  if (await workerHasXHighLock(root, contract.workerId)) return true;
  const capabilities = await readJson<ExtensionWorkerCapabilities>(
    join(root, "workers", contract.workerId, "capabilities.json"),
  );
  return !isFreshStrictProUnavailability(capabilities, contract);
}

async function workerIsKnownWithoutStrictPro(
  root: string,
  contract: ExtensionWorkerContract,
): Promise<boolean> {
  const capabilities = await readJson<ExtensionWorkerCapabilities>(
    join(root, "workers", contract.workerId, "capabilities.json"),
  );
  return isFreshStrictProUnavailability(capabilities, contract);
}

async function recordWorkerStrictProCapability(
  root: string,
  contract: ExtensionWorkerContract,
  strictPro: "available" | "unavailable",
  evidence?: string,
): Promise<void> {
  await writeJsonAtomic(join(root, "workers", contract.workerId, "capabilities.json"), {
    schemaVersion: SCHEMA_VERSION,
    workerId: contract.workerId,
    profileDirectory: contract.profileDirectory,
    strictPro,
    observedAtMs: Date.now(),
    observedAt: isoNow(),
    evidence: String(evidence ?? "").replace(/\s+/g, " ").slice(0, 2_000),
  });
}

export function isExactProModelText(value: unknown): boolean {
  return /^(?:(?:GPT[-\s]?)?[\d.]+\s+)?Pro(?:\s+(?:Standard|Extended))?$/i.test(String(value ?? "").trim());
}

async function withWorkerSelectionLock<T>(root: string, operation: () => Promise<T>): Promise<T> {
  const lock = join(root, "worker-selection.lock");
  const deadline = Date.now() + 10_000;
  while (true) {
    try {
      await mkdir(lock);
      break;
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST" || Date.now() >= deadline) {
        throw new RunnerError("extension-worker-selection-busy", "could not acquire the worker-selection lock");
      }
      await delay(100);
    }
  }
  try {
    return await operation();
  } finally {
    await rm(lock, { recursive: true, force: true });
  }
}

export async function requiredWorkerContract(
  root: string,
  task: Pick<ChatGptTask,
    "parent_task_id" | "reuse_tab_nonce" | "required_extension_worker_id" | "required_chrome_profile_directory" | "model_profile">,
  runtimeRunsRoot?: string,
): Promise<ExtensionWorkerContract> {
  const contracts = await enrolledWorkerContracts(root);
  if (contracts.length === 0) {
    throw new RunnerError(
      "extension-worker-not-enrolled",
      "no Chrome extension worker is enrolled; enroll at least one Chrome profile from the WebAI Tab Bridge popup",
      "error",
      { phase: "cdp-probe", submitted: false },
    );
  }

  let requiredWorkerId = task.required_extension_worker_id?.trim();
  let requiredProfile = task.required_chrome_profile_directory?.trim();
  if (task.reuse_tab_nonce) {
    if (!task.parent_task_id) {
      throw new RunnerError("bad-task", "a follow-up task requires parent_task_id for account affinity");
    }
    const parentTaskId = task.parent_task_id.trim();
    if (!/^[A-Za-z0-9_-]{1,128}$/.test(parentTaskId)) {
      throw new RunnerError("bad-task", "the follow-up parent task id is not filesystem-safe");
    }
    const liveParentClaim = await readJson<ExtensionClaimReceipt>(join(root, "claims", `${parentTaskId}.json`));
    const durableParentClaim = runtimeRunsRoot
      ? await readJson<ExtensionClaimReceipt>(join(resolve(runtimeRunsRoot), parentTaskId, "extension-claim.json"))
      : undefined;
    const parentClaim = [liveParentClaim, durableParentClaim].find((claim) =>
      claim?.schemaVersion === SCHEMA_VERSION
      && claim.taskId === parentTaskId
      && typeof claim.workerId === "string"
      && claim.workerId.trim().length > 0
      && typeof claim.profileDirectory === "string"
      && claim.profileDirectory.trim().length > 0);
    if (!parentClaim) {
      throw new RunnerError("extension-parent-worker-missing", "the parent task worker claim is unavailable");
    }
    requiredWorkerId = parentClaim.workerId;
    requiredProfile = parentClaim.profileDirectory;
  }

  const exact = contracts.filter((contract) =>
    (!requiredWorkerId || contract.workerId === requiredWorkerId)
    && (!requiredProfile || contract.profileDirectory === requiredProfile));
  if (requiredWorkerId || requiredProfile) {
    if (exact.length !== 1) {
      throw new RunnerError("extension-worker-affinity-unavailable", "the required Chrome account worker is not enrolled");
    }
    // An affinity is durable routing information, not a liveness lease.  A
    // sleeping MV3 worker can wake and recover a persisted claim, so rejecting
    // here made the runner wait for a heartbeat instead of enqueueing work that
    // the exact enrolled account can safely resume.  Freshness remains a
    // selection signal for unpinned multi-worker routing below.
    const expectedVersion = await requiredExtensionVersion(root);
    const expectedSurface = await requiredSurfaceVersion(root);
    const heartbeat = await workerHeartbeat(root, exact[0]);
    if (!heartbeatHasRequiredVersion(heartbeat, expectedVersion)
      || !heartbeatHasRequiredSurface(heartbeat, expectedSurface)) {
      throw new RunnerError(
        "extension-worker-version-mismatch",
        `the required Chrome worker has not loaded extension ${expectedVersion ?? "current"} with surface ${expectedSurface ?? "current"}`,
        "error",
        { phase: "cdp-probe", submitted: false },
      );
    }
    if (!await workerCanServeTask(root, exact[0], task)) {
      throw new RunnerError(
        "extension-worker-capability-unavailable",
        "the required Chrome account worker recently exposed no strict Pro model route",
        "error",
        { phase: "cdp-probe", submitted: false },
      );
    }
    return exact[0];
  }

  return withWorkerSelectionLock(root, async () => {
    const now = Date.now();
    const expectedVersion = await requiredExtensionVersion(root);
    const expectedSurface = await requiredSurfaceVersion(root);
    const available: Array<{
      contract: ExtensionWorkerContract;
      active: number;
      heartbeatFresh: boolean;
      knownWithoutStrictPro: boolean;
      xhighLocked: boolean;
    }> = [];
    // A fresh worker in cooldown is not a dead worker.  Its extension owns the
    // persistent route circuit and can deliberately execute the root request as
    // XHigh while Pro is cooling.  Retain it as a fallback only when no
    // immediately available account can serve the task; otherwise a stale
    // alternate profile can win and leave its pending task forever unclaimed.
    const coolingFresh: typeof available = [];
    for (const contract of contracts) {
      const heartbeat = await workerHeartbeat(root, contract);
      // A heartbeat is a scheduling preference, never an admission gate. MV3 workers routinely
      // sleep and can still wake up to claim a task. Rejecting a stale worker here left queued
      // work waiting for a future heartbeat instead of letting the existing claim timeout/recovery
      // protocol establish whether the enrolled account is actually unavailable.
      const heartbeatFresh = heartbeatIsFresh(heartbeat, now);
      if (!heartbeatHasRequiredVersion(heartbeat, expectedVersion)
        || !heartbeatHasRequiredSurface(heartbeat, expectedSurface)) continue;
      if (!await workerCanServeTask(root, contract, task)) continue;
      const entry = {
        contract,
        active: await workerAssignedTaskCount(root, contract.workerId),
        heartbeatFresh,
        knownWithoutStrictPro: await workerIsKnownWithoutStrictPro(root, contract),
        xhighLocked: await workerHasXHighLock(root, contract.workerId),
      };
      if (await workerCooldownUntil(root, contract.workerId) > now) {
        // When the extension has a durable mini-route incident, this task is
        // no longer a Pro attempt: it is claimed so the extension can create
        // an explicit Extra High replacement.  Freshness remains mandatory so
        // we never pin new work to a dormant Chrome profile.
        if (heartbeatFresh && entry.xhighLocked) available.push(entry);
        else if (heartbeatFresh) coolingFresh.push(entry);
        continue;
      }
      available.push(entry);
    }
    // A fresh cooling worker is the only live account that can observe the
    // task and deliberately route it to XHigh. It must outrank a merely
    // enrolled, stale non-cooling worker: choosing the latter leaves a pending
    // task pinned to a profile that is not running at all.
    const availableFresh = available.filter((entry) => entry.heartbeatFresh);
    const candidatePool = availableFresh.length > 0
      ? availableFresh
      : coolingFresh.length > 0
        ? coolingFresh
        : available;
    if (candidatePool.length === 0) {
      throw new RunnerError(
        "extension-worker-pool-unavailable",
        taskRequiresStrictPro(task)
          ? "no enrolled Chrome account worker is out of cooldown and eligible for strict Pro"
          : "all enrolled Chrome account workers are cooling down after rate limiting",
        "error",
        { phase: "cdp-probe", submitted: false },
      );
    }
    // Preserve accounts that expose strict Pro for strict-Pro work. A worker known not to
    // expose Pro is still fully useful for Chat/Thinking/Extra High, so prefer that pool for
    // non-strict root tasks instead of round-robining scarce Pro accounts into ordinary work.
    const capabilityPreferred = taskRequiresStrictPro(task)
      ? candidatePool
      : candidatePool.some((entry) => entry.knownWithoutStrictPro)
        ? candidatePool.filter((entry) => entry.knownWithoutStrictPro)
        : candidatePool;
    // A stale heartbeat remains a recovery fallback, not an admission failure.
    // But it must not win a new root-task assignment while an equally capable
    // worker is actively heartbeating: that routes work into a profile whose
    // MV3 worker is unlikely to observe the pending claim at all.
    const preferred = capabilityPreferred.some((entry) => entry.heartbeatFresh)
      ? capabilityPreferred.filter((entry) => entry.heartbeatFresh)
      : capabilityPreferred;
    preferred.sort((left, right) => Number(right.heartbeatFresh) - Number(left.heartbeatFresh)
      || left.active - right.active
      || left.contract.profileDirectory.localeCompare(right.contract.profileDirectory)
      || left.contract.workerId.localeCompare(right.contract.workerId));
    const minimum = preferred[0].active;
    const leastLoaded = preferred.filter((entry) => entry.active === minimum);
    const cursorPath = join(root, "worker-selection.json");
    const cursor = await readJson<{ lastWorkerId?: string }>(cursorPath);
    const previous = leastLoaded.findIndex((entry) => entry.contract.workerId === cursor?.lastWorkerId);
    const selected = leastLoaded[(previous + 1) % leastLoaded.length].contract;
    await writeJsonAtomic(cursorPath, {
      schemaVersion: SCHEMA_VERSION,
      lastWorkerId: selected.workerId,
      selectedAt: isoNow(),
    });
    return selected;
  });
}

export async function runChatGptExtensionTask(
  task: ChatGptTask,
  outDir: string,
  recovery?: ExtensionSubmissionRecovery,
): Promise<void> {
  const attachments = await validateExtensionTaskAttachments(task);
  const attachmentBytes = (
    await Promise.all(attachments.map(async (path) => (await stat(path)).size))
  ).reduce((total, size) => total + size, 0);
  const defaultSubmissionTimeout = defaultExtensionSubmissionTimeoutSeconds(
    attachmentBytes,
    attachments.length,
  );
  const requiredReportName = requiredInvestigateReportName(task);
  const taskId = safeTaskId(outDir);
  const taskPromptSha256 = createHash("sha256").update(task.prompt).digest("hex");
  await beginWorkflowAttempt(outDir, { task_id: taskId, intent: task.intent ?? "ask" });
  const previousStatus = recovery?.previousStatus ?? await readJson<{
    status?: string;
    error_kind?: string;
  }>(join(resolve(outDir), "status.json"));
  const previousClaim = recovery?.previousClaim ?? await readJson<ExtensionClaimReceipt>(
    join(resolve(outDir), "extension-claim.json"),
  );
  const resumeSubmitted = previousStatus?.status === "error"
    && previousStatus.error_kind === "extension-submit-timeout"
    && previousClaim?.schemaVersion === SCHEMA_VERSION
    && previousClaim.taskId === taskId
    && typeof previousClaim.nonce === "string"
    && previousClaim.nonce.length > 0;
  // A claim-timeout retry must preserve the original ledger identity. The
  // extension can then inspect its durable commit and resume the submitted
  // conversation read-only; a genuinely pre-submit attempt may continue with
  // the same identity without ever creating a second prompt.
  const nonce = resumeSubmitted ? previousClaim.nonce : randomUUID();
  const root = bridgeRoot();
  const expectedExtensionVersion = await requiredExtensionVersion(root);
  const expectedSurfaceVersion = await requiredSurfaceVersion(root);
  const workerContract = await requiredWorkerContract(root, task, resolve(outDir, ".."));
  const projectRoute = task.reuse_tab_nonce
    ? undefined
    : requestedProjectRoute(task.chatgpt_project)
      ?? await workerProjectRoute(root, workerContract);
  const queuedAhead = await workerAssignedTaskCount(root, workerContract.workerId);
  const pendingPath = join(root, "pending", `${taskId}.json`);
  const claimedPath = join(root, "claimed", `${taskId}.json`);
  const claimPath = join(root, "claims", `${taskId}.json`);
  const completedPath = join(root, "completed", `${taskId}.json`);
  const preservedCompletion = resumeSubmitted
    ? await readJson<ExtensionBridgeResponse>(completedPath)
    : undefined;
  const reusableCompletion = preservedCompletion?.schemaVersion === SCHEMA_VERSION
    && preservedCompletion.taskId === taskId
    && preservedCompletion.nonce === nonce
    ? preservedCompletion
    : undefined;
  const reportDownloadDir = join(root, "download-staging", taskId);
  const timeoutMinutes = asPositiveInteger(task.timeout_minutes, 30);
  const deadline = Date.now() + timeoutMinutes * 60_000;
  const configuredClaimTimeout = task.extension_claim_timeout_seconds
    ?? process.env.WEBAI_EXTENSION_CLAIM_TIMEOUT_SECONDS;
  const claimTimeoutSeconds = defaultExtensionClaimTimeoutSeconds(
    timeoutMinutes,
    queuedAhead,
    configuredClaimTimeout,
  );
  const claimDeadline = Date.now() + claimTimeoutSeconds * 1_000;
  const configuredSubmissionTimeout = Number(
    task.extension_submission_timeout_seconds
      ?? process.env.WEBAI_EXTENSION_SUBMISSION_TIMEOUT_SECONDS
      ?? defaultSubmissionTimeout,
  );
  const submissionTimeoutSeconds = Number.isInteger(configuredSubmissionTimeout) && configuredSubmissionTimeout > 0
    ? Math.min(configuredSubmissionTimeout, timeoutMinutes * 60)
    : Math.min(defaultSubmissionTimeout, timeoutMinutes * 60);
  const tabNonce = reusableCompletion?.tabNonce
    || task.reuse_tab_nonce?.trim()
    || randomUUID();
  const recoveryConversationUrl = resumeSubmitted
    && /^https:\/\/chatgpt\.com\/(?:g\/g-p-[A-Za-z0-9_-]+\/)?c\/[A-Za-z0-9-]+\/?$/i
      .test(String(task.recovery_conversation_url ?? ""))
    ? String(task.recovery_conversation_url)
    : undefined;
  const recoveryUserTurnId = recoveryConversationUrl
    && typeof task.recovery_user_turn_id === "string"
    && task.recovery_user_turn_id.trim()
    ? task.recovery_user_turn_id.trim()
    : undefined;
  const modelProfile = task.model_profile?.trim() || "chatgpt-pro";
  const resultRole = task.result_role === "connector-intermediate" ? "connector-intermediate" : "final";
  // Preserve the execution contract selected by the caller.  In particular, a
  // controlled Extra High replacement must still show ordinary Thinking, while
  // a Pro root request must show the exact `Pro thinking` Activity label.
  // Collapsing both into `pro-thinking` made the final provenance ambiguous and
  // allowed an XHigh task to be reported as a normal unverified completion.
  const activityRequirement = task.activity_requirement === "not-required"
    ? "not-required"
    : task.activity_requirement === "thinking-evidence"
      ? "thinking-evidence"
      : "pro-thinking";
  let uploadPaths = attachments;
  if (attachments.length > 0) {
    const briefPath = join(resolve(outDir), "brief.md");
    await writeFile(briefPath, `${task.prompt.trimEnd()}\n`, { encoding: "utf8" });
    const provenance = task.attachment_provenance;
    if (provenance !== undefined && (!Array.isArray(provenance) || provenance.length !== attachments.length)) {
      throw new RunnerError("bad-task", "attachment_provenance must match the attachment count");
    }
    const internalBootstrapAttachments = attachments.filter(
      (_path, index) => Array.isArray(provenance) && provenance[index] === "daemon_bootstrap",
    );
    const canonicalSnapshotAttachments = attachments.filter(
      (_path, index) => Array.isArray(provenance) && provenance[index] === "canonical_snapshot",
    );
    const prepared = await prepareUploadBundle({
      checkpoint: briefPath,
      attachments,
      internalBootstrapAttachments,
      canonicalSnapshotAttachments,
      outDir,
      url: "https://chatgpt.com/",
      gateBin: task.gate_bin,
      zipAttachments: task.zip_attachments === true,
      allowLarge: task.allow_large_upload === true,
      allowBinary: task.allow_binary_upload === true,
      allowSecretLike: extensionAllowsSecretLikeUpload(task),
      skipSecretForTempChat: false,
    });
    uploadPaths = prepared.uploadPaths;
    if (uploadPaths.length > MAX_BRIDGE_UPLOADS) {
      throw new RunnerError(
        "bad-task",
        `prepared upload bundle exceeds the ${MAX_BRIDGE_UPLOADS}-file Chrome bridge limit; enable attachment packing`,
      );
    }
  }

  await rm(pendingPath, { force: true });
  await rm(claimedPath, { force: true });
  if (!reusableCompletion) await rm(completedPath, { force: true });
  await rm(claimPath, { force: true });
  await rm(join(resolve(outDir), "submission-receipt.json"), { force: true });
  await rm(reportDownloadDir, { recursive: true, force: true });
  await mkdir(reportDownloadDir, { recursive: true });
  await writeStatus(outDir, "waiting_for_extension", {
    model: task.model ?? "chatgpt-pro",
    result_role: resultRole,
    execution_phase: "waiting_for_extension",
    prompt_sha256: taskPromptSha256,
    prompt_sent: false,
    conversation_created: false,
    conversation_verified: false,
    conversation_gate: "not_created",
    extension_worker_id: workerContract.workerId,
    chrome_profile_directory: workerContract.profileDirectory,
    chatgpt_project_name: projectRoute?.projectName,
    chatgpt_project_url: projectRoute?.projectUrl,
  });
  if (!reusableCompletion) {
    await writeJsonAtomic(pendingPath, {
      schemaVersion: SCHEMA_VERSION,
      taskId,
      nonce,
      prompt: task.prompt,
      model: task.model ?? "chatgpt-pro",
      modelProfile,
      resultRole,
      activityRequirement,
      intent: task.intent,
      requiredReportName,
      reportDownloadDir,
      attachments: uploadPaths,
      tabNonce,
      reuseTabNonce: task.reuse_tab_nonce,
      parentTaskId: task.parent_task_id,
      // Native hosts before the dedicated recovery-coordinate schema already
      // preserve parentConversationUrl. Mirror the operator-recovered canonical
      // URL there so a mixed-version host can still deliver read-only recovery
      // without weakening the resumeSubmitted gate.
      parentConversationUrl: task.parent_conversation_url ?? recoveryConversationUrl,
      parentConversationTitle: task.parent_conversation_title,
      projectName: projectRoute?.projectName,
      projectUrl: projectRoute?.projectUrl,
      requiredApp: task.required_app,
      keepOpen: task.keep_open !== false,
      resumeSubmitted,
      recoveryConversationUrl,
      recoveryUserTurnId,
      createdAt: isoNow(),
      timeoutSeconds: timeoutMinutes * 60,
      // Keep the extension's post-click hydration budget inside the runner's
      // claim-to-submission watchdog. Otherwise the extension can keep a task
      // active for the full model timeout after the runner has already failed
      // and released its correlation files.
      submissionTimeoutSeconds,
      // The extension owns the long-lived browser wait. Carry the runner's separate
      // no-progress budget across that boundary so an attached-but-frozen page cannot
      // consume the entire wall-clock timeout without a terminal, diagnosable outcome.
      thinkStallSeconds: Math.max(60, Math.floor(Number(task.think_stall_seconds ?? 1800))),
      requiredWorkerId: workerContract.workerId,
      requiredProfileDirectory: workerContract.profileDirectory,
    });
  }

  let claimObserved = false;
  let submissionObserved = false;
  let conversationBoundObserved = false;
  let submissionDeadline = Number.POSITIVE_INFINITY;
  let conversationBindDeadline = Number.POSITIVE_INFINITY;
  let submissionEvidence: Awaited<ReturnType<typeof findVerifiedPostSubmitSnapshot>>;
  let taskProgress: ExtensionTaskProgress | undefined;
  const progressExpected = {
    taskId,
    nonce,
    promptSha256: taskPromptSha256,
    workerId: workerContract.workerId,
    profileDirectory: workerContract.profileDirectory,
  };
  const taskProgressPath = join(root, "progress", `${taskId}.json`);
  while (Date.now() < deadline) {
    if (!claimObserved) {
      const claim = await readJson<ExtensionClaimReceipt>(claimPath);
      if (claim) {
        if (
          claim.schemaVersion !== SCHEMA_VERSION
          || claim.taskId !== taskId
          || claim.nonce !== nonce
          || claim.workerId !== workerContract.workerId
          || claim.profileDirectory !== workerContract.profileDirectory
          || (expectedSurfaceVersion !== undefined && claim.surfaceVersion !== expectedSurfaceVersion)
        ) {
          throw new RunnerError(
            "extension-claim-invalid",
            "extension claim receipt did not match the enrolled worker contract",
            "error",
            { phase: "cdp-probe", submitted: false },
          );
        }
        claimObserved = true;
        submissionDeadline = Date.now() + submissionTimeoutSeconds * 1_000;
        await writeJsonAtomic(join(resolve(outDir), "extension-claim.json"), claim);
        await writeStatus(outDir, "running", {
          model: task.model ?? "chatgpt-pro",
          result_role: resultRole,
          execution_phase: "claimed",
          prompt_sha256: taskPromptSha256,
          prompt_sent: false,
          conversation_created: false,
          conversation_verified: false,
          conversation_gate: "claimed_pre_submit",
          extension_worker_id: claim.workerId,
          chrome_profile_directory: claim.profileDirectory,
          claimed_at: claim.claimedAt,
        });
        await advanceWorkflow(outDir, "Ready", { worker_id: claim.workerId, profile: claim.profileDirectory });
      } else if (Date.now() >= claimDeadline) {
        await rm(pendingPath, { force: true });
        throw new RunnerError(
          "extension-unavailable",
          `the enrolled Chrome worker did not claim the task within ${claimTimeoutSeconds} seconds`,
          "error",
          { phase: "cdp-probe", submitted: false },
        );
      }
    }
    if (claimObserved && !submissionObserved) {
      submissionEvidence = await findVerifiedPostSubmitSnapshot(root, taskId, nonce, task.prompt);
      taskProgress = await readVerifiedExtensionTaskProgress(root, progressExpected);
      if (submissionEvidence && taskProgress) {
        submissionObserved = true;
        conversationBindDeadline = Date.now() + CONVERSATION_BIND_TIMEOUT_SECONDS * 1_000;
        const receipt = {
          schema_version: SCHEMA_VERSION,
          task_id: taskId,
          nonce,
          submitted: true,
          prompt_verified: true,
          submitted_at: submissionEvidence.snapshot.capturedAt ?? isoNow(),
          conversation_url: submissionEvidence.snapshot.pageUrl,
          conversation_title: submissionEvidence.snapshot.pageTitle,
          observed_user_count: submissionEvidence.snapshot.pageState?.userCount,
          observed_user_text: submissionEvidence.snapshot.pageState?.userAnswer,
          observed_user_text_tail: submissionEvidence.snapshot.pageState?.userAnswerTail,
          observed_user_text_length: submissionEvidence.snapshot.pageState?.userAnswerLength,
          submitted_user_turn_id: taskProgress.userTurnId,
          generating: submissionEvidence.snapshot.pageState?.generating === true,
          screenshot_path: submissionEvidence.snapshot.imagePath,
          metadata_path: submissionEvidence.metadataPath,
        };
        if (typeof task.global_submit_marker === "string" && task.global_submit_marker.trim()) {
          try {
            await writeJsonAtomic(resolve(task.global_submit_marker.trim()), {
              submitted_at: receipt.submitted_at,
              task_id: taskId,
              phase: "submitted-verified",
              transport: "extension",
            });
          } catch (error) {
            await appendWarning(
              outDir,
              "global-submit-marker",
              `failed to persist the extension submit marker: ${error instanceof Error ? error.message : String(error)}`,
            );
          }
        }
        await writeJsonAtomic(join(resolve(outDir), "submission-receipt.json"), receipt);
        await writeStatus(outDir, "running", {
          model: task.model ?? "chatgpt-pro",
          result_role: resultRole,
          execution_phase: taskProgress.phase === "conversation_bound" ? "conversation_bound" : "submitted_verified",
          submitted: true,
          prompt_verified: true,
          prompt_sha256: taskPromptSha256,
          prompt_sent: true,
          submitted_user_turn_id: taskProgress.userTurnId,
          conversation_created: taskProgress.phase === "conversation_bound",
          conversation_verified: false,
          conversation_gate: taskProgress.phase === "conversation_bound" ? "conversation_bound" : "prompt_sent",
          conversation_bound_at: taskProgress.phase === "conversation_bound" ? taskProgress.capturedAt : undefined,
          conversation_url: taskProgress.phase === "conversation_bound" ? canonicalProgressConversationUrl(taskProgress.conversationUrl) : receipt.conversation_url,
          conversation_gate_evidence: taskProgressPath,
          submitted_at: receipt.submitted_at,
          submission_evidence: receipt.metadata_path,
          extension_worker_id: workerContract.workerId,
          chrome_profile_directory: workerContract.profileDirectory,
        });
        await advanceWorkflow(outDir, "SubmitPlanned", { source: "extension-ledger", nonce });
        await advanceWorkflow(outDir, "Submitted", {
          submitted_at: receipt.submitted_at,
          conversation_url: receipt.conversation_url,
          user_turn_id: taskProgress.userTurnId,
          prompt_sha256: taskPromptSha256,
        });
        if (taskProgress.phase === "conversation_bound") {
          conversationBoundObserved = true;
          await advanceWorkflow(outDir, "ConversationBound", {
            conversation_url: canonicalProgressConversationUrl(taskProgress.conversationUrl),
            user_turn_id: taskProgress.userTurnId,
            progress_receipt: taskProgressPath,
          });
        }
      } else if (Date.now() >= submissionDeadline) {
        await rm(claimedPath, { force: true });
        await rm(claimPath, { force: true });
        throw new RunnerError(
          "extension-submit-timeout",
          `the Chrome extension claimed the task but did not produce task-bound post-submit evidence within ${submissionTimeoutSeconds} seconds`,
          "error",
          { phase: "composer", submitted: false },
        );
      }
    }
    if (submissionObserved && !conversationBoundObserved) {
      taskProgress = await readVerifiedExtensionTaskProgress(root, progressExpected);
      if (taskProgress?.phase === "conversation_bound") {
        const boundUrl = canonicalProgressConversationUrl(taskProgress.conversationUrl);
        conversationBoundObserved = true;
        await writeStatus(outDir, "running", {
          model: task.model ?? "chatgpt-pro",
          result_role: resultRole,
          execution_phase: "conversation_bound",
          submitted: true,
          prompt_verified: true,
          prompt_sha256: taskPromptSha256,
          prompt_sent: true,
          submitted_user_turn_id: taskProgress.userTurnId,
          conversation_created: true,
          conversation_verified: false,
          conversation_gate: "conversation_bound",
          conversation_bound_at: taskProgress.capturedAt,
          conversation_url: boundUrl,
          conversation_gate_evidence: taskProgressPath,
          submission_evidence: submissionEvidence?.metadataPath,
          extension_worker_id: workerContract.workerId,
          chrome_profile_directory: workerContract.profileDirectory,
        });
        await advanceWorkflow(outDir, "ConversationBound", {
          conversation_url: boundUrl,
          user_turn_id: taskProgress.userTurnId,
          progress_receipt: taskProgressPath,
        });
      } else if (Date.now() >= conversationBindDeadline) {
        throw new RunnerError(
          "conversation-bind-timeout",
          `the prompt was sent and verified, but no canonical conversation binding appeared within ${CONVERSATION_BIND_TIMEOUT_SECONDS} seconds`,
          "error",
          { phase: "answer-wait", submitted: true },
        );
      }
    }
    const response = await readResponse(completedPath);
    if (!response) {
      await delay(POLL_MILLISECONDS);
      continue;
    }
    if (response.schemaVersion !== SCHEMA_VERSION || response.taskId !== taskId || response.nonce !== nonce) {
      throw new RunnerError("extension-response-invalid", "extension bridge response correlation failed", "error", {
        phase: "accept",
        submitted: true,
      });
    }
    if (!response.ok) {
      await writeJsonAtomic(join(resolve(outDir), "extension-bridge.json"), response);
      if (
        taskRequiresStrictPro(task)
        && response.submitted !== true
        && response.errorKind === "model-unavailable"
        && /exposed no selectable Pro option|no model menu exposed pro/i.test(response.error ?? "")
      ) {
        await recordWorkerStrictProCapability(root, workerContract, "unavailable", response.error);
      }
      const failedConversationUrl = response.conversationUrl?.trim();
      const failedConversationTitle = response.conversationTitle?.trim();
      if (response.conversationVerified === true && failedConversationUrl && failedConversationTitle) {
        await writeFile(join(resolve(outDir), "conversation-url.txt"), `${failedConversationUrl}\n`, { encoding: "utf8" });
        await writeFile(join(resolve(outDir), "conversation-title.txt"), `${failedConversationTitle}\n`, { encoding: "utf8" });
        await writeJsonAtomic(join(resolve(outDir), "conversation-session.json"), {
          title: failedConversationTitle,
          url: failedConversationUrl,
          captured_at: isoNow(),
          identity_binding: "extension-failed-verified",
          conversation_verified: true,
        });
      }
      throw new RunnerError(
        extensionBridgeErrorKind(response),
        response.error || "the Chrome extension reported a task failure",
        response.errorKind === "auth-required" ? "auth-required" : "error",
        { phase: response.submitted ? "answer-wait" : "composer", submitted: response.submitted },
      );
    }
    const rawAnswer = response.answer?.trim();
    if (!rawAnswer) {
      throw new RunnerError("extension-response-empty", "the Chrome extension returned an empty answer", "error", {
        phase: "accept",
        submitted: true,
      });
    }
    if (!Number.isInteger(response.tabId) || !response.tabNonce || response.tabNonce !== tabNonce) {
      throw new RunnerError("extension-response-invalid", "extension response did not preserve the bound Chrome tab identity", "error", {
        phase: "accept",
        submitted: true,
      });
    }
    const exactProModel = isExactProModelText(response.modelText);
    const controlledExtraHighFallback = hasControlledExtraHighFallbackEvidence(response);
    const strictProActivityVerified = hasStrictProActivityEvidence(
      response.activityVerified,
      response.activityDurationSeconds,
    );
    const verifiedDirectExtraHigh = modelProfile === "chatgpt-thinking-max"
      && hasVerifiedDirectExtraHighEvidence(response);
    const initialProvenance = controlledExtraHighFallback
      ? "mismatch"
      : verifiedDirectExtraHigh
        ? "xhigh_verified"
      : modelProfile === "chatgpt-thinking-max"
        ? "unverified"
      : activityRequirement !== "pro-thinking"
        ? "unverified"
        : exactProModel && strictProActivityVerified
          ? "pro_verified"
          : "unverified";
    if (response.submitted) {
      submissionEvidence ??= await findVerifiedPostSubmitSnapshot(root, taskId, nonce, task.prompt);
      if (!submissionEvidence) {
        throw new RunnerError(
          "post-submit-evidence-missing",
          "the extension reported submission without task-bound post-submit evidence matching the prompt",
          "error",
          { phase: "accept", submitted: true },
        );
      }
      submissionObserved = true;
    }
    if (expectedSurfaceVersion !== undefined && response.surfaceVersion !== expectedSurfaceVersion) {
      throw new RunnerError("extension-surface-version-mismatch", "extension response did not use the required ChatGPT surface adapter", "error", { phase: "accept", submitted: true });
    }
    const taskBoundConversationRecovered = hasTaskBoundConversationRecoveryEvidence(task, response);
    if (response.conversationVerified !== true && !taskBoundConversationRecovered) {
      throw new RunnerError("conversation-persistence-reject", "the extension did not verify the conversation after bounded explicit reopens", "error", {
        phase: "accept",
        submitted: true,
      });
    }
    const provenance = taskBoundConversationRecovered && initialProvenance !== "mismatch"
      ? "unverified"
      : initialProvenance;
    if (response.workerId !== workerContract.workerId || response.profileDirectory !== workerContract.profileDirectory) {
      throw new RunnerError("extension-response-invalid", "extension response worker identity did not match the enrolled worker", "error", {
        phase: "accept",
        submitted: true,
      });
    }
    if (taskRequiresStrictPro(task) && exactProModel) {
      await recordWorkerStrictProCapability(root, workerContract, "available", response.modelText);
    }
    const appBinding = validatedAppBinding(task, response);
    taskProgress = await readVerifiedExtensionTaskProgress(root, progressExpected) ?? taskProgress;
    const terminalConversationUrl = canonicalProgressConversationUrl(response.conversationUrl);
    if (!conversationBoundObserved) {
      if (extensionRequiresConversationProgress(expectedExtensionVersion ?? response.extensionVersion)
        && taskProgress?.phase !== "conversation_bound") {
        throw new RunnerError(
          "conversation-progress-missing",
          "extension 0.11.183+ reached terminal completion without the required durable conversation_bound progress receipt",
          "error",
          { phase: "accept", submitted: true },
        );
      }
      const boundUrl = taskProgress?.phase === "conversation_bound"
        ? canonicalProgressConversationUrl(taskProgress.conversationUrl)
        : terminalConversationUrl;
      if (!boundUrl) {
        throw new RunnerError("conversation-identity-unresolved", "terminal response did not provide a canonical conversation binding", "error", {
          phase: "accept", submitted: true,
        });
      }
      conversationBoundObserved = true;
      await advanceWorkflow(outDir, "ConversationBound", {
        conversation_url: boundUrl,
        tab_id: response.tabId,
        user_turn_id: taskProgress?.userTurnId,
        progress_receipt: taskProgress?.phase === "conversation_bound" ? taskProgressPath : undefined,
        terminal_fallback: taskProgress?.phase !== "conversation_bound",
      });
    } else if (taskProgress?.phase === "conversation_bound"
      && terminalConversationUrl
      && canonicalProgressConversationUrl(taskProgress.conversationUrl) !== terminalConversationUrl) {
      throw new RunnerError("conversation-identity-conflict", "terminal conversation URL conflicts with the durable conversation gate", "error", {
        phase: "accept", submitted: true,
      });
    }
    const declarations = declaredArtifacts(rawAnswer)
      .filter((entry) => entry.name.toLowerCase() !== requiredReportName?.toLowerCase());
    const answer = answerWithoutArtifactManifest(rawAnswer);
    if (!answer) throw new RunnerError("extension-response-empty", "answer only contained an artifact manifest", "error", { phase: "accept", submitted: true });
    const artifactResult = await persistInvestigateReport(task, response, outDir);
    if (requiredReportName && artifactResult.downloads.length === 0) {
      throw new RunnerError("required-artifact-unavailable", `required artifact ${requiredReportName} was not verified`, "error", { phase: "accept", submitted: true });
    }
    const generatedDownloads = await persistGeneratedArtifacts(response, outDir, declarations);
    await writeReply(outDir, `${answer}\n`);
    const answerSha256 = createHash("sha256").update(`${answer}\n`).digest("hex");
    await advanceWorkflow(outDir, "AnswerStable", { answer_sha256: answerSha256 });
    const requiredFiles: PublishedArtifact[] = [];
    for (const path of artifactResult.downloads) {
      const body = await readFile(path);
      const name = basename(path);
      requiredFiles.push({
        name,
        type: name.toLowerCase().endsWith(".zip") ? "zip" : "markdown",
        path,
        sha256: createHash("sha256").update(body).digest("hex"),
        size: body.length,
      });
    }
    const publishedFiles = [...requiredFiles, ...generatedDownloads];
    const resultObjects = await describeResultObjects(
      outDir,
      publishedFiles.map((entry) => entry.path),
      response.assistantTurnId,
    );
    const artifactManifestPath = join(resolve(outDir), "artifact-manifest.json");
    await writeJsonAtomic(artifactManifestPath, {
      schema_version: 1,
      task_id: taskId,
      answer_sha256: answerSha256,
      files: publishedFiles,
    });
    await advanceWorkflow(outDir, "ArtifactsVerified", { manifest: artifactManifestPath, files: publishedFiles.length });
    await writeJsonAtomic(join(resolve(outDir), "extension-bridge.json"), response);
    const conversationUrl = response.conversationUrl?.trim();
    const conversationTitle = response.conversationTitle?.trim();
    if (!conversationUrl || !conversationTitle) {
      throw new RunnerError("conversation-identity-unresolved", "extension response omitted the canonical conversation identity", "error", {
        phase: "accept",
        submitted: true,
      });
    }
    await writeJsonAtomic(join(resolve(outDir), "opened-tab.json"), {
      id: String(response.tabId),
      chrome_tab_id: response.tabId,
      transport: "extension",
      ckpt_nonce: tabNonce,
      owner_session_id: taskId,
      keep_open: task.keep_open !== false,
      close_delay_seconds: 3600,
      run_dir: resolve(outDir),
      target_url: conversationUrl,
      created_at: isoNow(),
      reused_parent_tab: Boolean(task.reuse_tab_nonce),
      ...(task.parent_task_id ? { parent_task_id: task.parent_task_id } : {}),
    });
    await writeFile(join(resolve(outDir), "conversation-url.txt"), `${conversationUrl}\n`, { encoding: "utf8" });
    await writeFile(join(resolve(outDir), "conversation-title.txt"), `${conversationTitle}\n`, { encoding: "utf8" });
    await writeJsonAtomic(join(resolve(outDir), "conversation-session.json"), {
      title: conversationTitle,
      url: conversationUrl,
      captured_at: isoNow(),
      identity_binding: taskBoundConversationRecovered
        ? "extension-task-bound-unverified-persistence"
        : task.reuse_tab_nonce ? "extension-followup" : "extension-root",
      conversation_verified: response.conversationVerified === true,
      conversation_verification_label: response.conversationVerificationLabel,
      requested_model_profile: response.requestedModelProfile ?? modelProfile,
      effective_model_profile: response.effectiveModelProfile ?? modelProfile,
      model_fallback: response.modelFallback === true,
      model_fallback_reason: response.modelFallbackReason,
      route_retry_count: response.routeRetryCount,
      route_diagnostic_label: response.routeDiagnosticLabel,
      app_binding: appBinding,
    });
    await rm(pendingPath, { force: true });
    await rm(claimedPath, { force: true });
    await rm(completedPath, { force: true });
    await rm(claimPath, { force: true });
    await advanceWorkflow(outDir, "Published", { answer_sha256: answerSha256, artifact_manifest: artifactManifestPath });
    // Publish terminal success only after every extension-owned bridge artifact has been
    // cleaned. The daemon deliberately refuses to settle a terminal status until
    // cleanup_complete=true, so omitting this flag strands an otherwise successful task in
    // Running forever.
    await writeStatus(outDir, "done", {
      model: response.modelText?.trim() || response.effectiveModelProfile || task.model || "chatgpt-pro",
      requested_model: task.model ?? "chatgpt-pro",
      result_role: resultRole,
      activity_verified: response.activityVerified === true,
      activity_duration_seconds: response.activityDurationSeconds,
      research_result: "complete",
      provenance,
      artifact: artifactResult.artifact,
      artifact_warning: artifactResult.warning,
      report_sha256: artifactResult.sha256,
      answer_chars: answer.length,
      downloads: publishedFiles.map((entry) => entry.path),
      result_objects: resultObjects,
      assistant_turn_id: response.assistantTurnId,
      app_binding: appBinding,
      prompt_sha256: taskPromptSha256,
      prompt_sent: true,
      submitted: true,
      prompt_verified: true,
      submitted_user_turn_id: taskProgress?.userTurnId,
      conversation_created: true,
      conversation_bound_at: taskProgress?.capturedAt,
      conversation_gate: response.conversationVerified === true ? "terminal_verified" : "conversation_bound",
      conversation_gate_evidence: taskProgress?.phase === "conversation_bound" ? taskProgressPath : undefined,
      conversation_url: conversationUrl,
      conversation_title: conversationTitle,
      conversation_verified: response.conversationVerified === true,
      conversation_verification_label: response.conversationVerificationLabel,
      requested_model_profile: response.requestedModelProfile ?? modelProfile,
      effective_model_profile: response.effectiveModelProfile ?? modelProfile,
      model_fallback: response.modelFallback === true,
      model_fallback_reason: response.modelFallbackReason,
      route_retry_count: response.routeRetryCount,
      route_diagnostic_label: response.routeDiagnosticLabel,
      execution_phase: "published",
      workflow_schema_version: WORKFLOW_SCHEMA_VERSION,
      artifacts_verified: true,
      answer_sha256: answerSha256,
      artifact_manifest: artifactManifestPath,
      cleanup_complete: true,
    });
    return;
  }

  const claimed = claimObserved || existsSync(claimedPath);
  throw new RunnerError(
    claimed ? "timeout" : "extension-unavailable",
    claimed
      ? `Chrome extension did not return an answer within ${timeoutMinutes} minutes`
      : `Chrome extension did not claim the task within ${timeoutMinutes} minutes`,
    "error",
    {
      phase: submissionObserved ? "answer-wait" : claimed ? "composer" : "cdp-probe",
      submitted: submissionObserved,
    },
  );
}

export function extensionBridgeErrorKind(response: {
  submitted?: boolean;
  errorKind?: string;
  error?: string;
}): string {
  const kind = response.errorKind?.trim() || "extension-task-failed";
  const detail = response.error ?? "";
  // Chrome can detach the MV3 command port before any send is observed. The extension's
  // task-bound response proves submitted=false, so this is safe for the daemon's existing
  // held-permit pre-submit retry path. A post-submit detach stays non-retryable here.
  if (response.submitted !== true && /detached while handling command/iu.test(detail)) {
    return "extension-detached";
  }
  // chrome.debugger.attach is exclusive. A stale or overlapping attachment can reject a newly
  // opened task tab before the composer is touched. Task-bound submitted=false evidence makes a
  // fresh owned-tab attempt safe, so reuse the existing browser-busy retry contract.
  if (response.submitted !== true && /another debugger is already attached(?: to the tab)?/iu.test(detail)) {
    return "browser-busy";
  }
  return kind;
}
