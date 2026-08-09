import { renameSync } from "node:fs";
import { appendFile, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import process from "node:process";
import type { OpenedTabWriteRecord, RunnerStartReport, RunnerStatus, RunnerStatusName } from "./types.ts";

export const RUN_OWNED_ARTIFACTS = [
  "reply.md",
  "page.html",
  "disclosure.txt",
  "warnings.jsonl",
  "cdp-pages.json",
  "model-picker.txt",
  "failure-model.txt",
  "opened-tab.json",
  "opened-tab-raw-attach-timeout.json",
  "failure-diagnostics.json",
  "failure-page.html",
  "failure-page.png",
  "failure-current-url.txt",
  "conversation-url.txt",
  "conversation-title.txt",
  "conversation-session.json",
  "activity-verification.json",
  "resubmit-not-before.json",
  "downloads-verified-summary.json",
  "downloads-debug.json",
  "download-capture-live.json",
  "artifact-manifest.json",
] as const;

// Attempt evidence survives daemon-managed Deferred retries in the same out_dir. Each real model
// attempt writes to its numbered subdirectory, so preserving these two directories is append-only.
export const RUN_OWNED_DIRS = ["applied", "downloads", "upload-bundle"] as const;

export function isoNow(): string {
  return new Date().toISOString();
}

export const WORKFLOW_SCHEMA_VERSION = 1 as const;
export type DurableWorkflowPhase =
  | "Accepted" | "Preparing" | "Ready" | "SubmitPlanned" | "Submitted"
  | "ConversationBound" | "AnswerStable" | "ArtifactsVerified" | "Published"
  | "Recovering" | "Partial" | "FailedSafe" | "Cancelled";

interface WorkflowState {
  schema_version: number;
  sequence: number;
  phase: DurableWorkflowPhase;
  updated_at: string;
  evidence?: Record<string, unknown>;
}

const WORKFLOW_ORDER: DurableWorkflowPhase[] = [
  "Accepted", "Preparing", "Ready", "SubmitPlanned", "Submitted",
  "ConversationBound", "AnswerStable", "ArtifactsVerified", "Published",
];
const workflowWriteChains = new Map<string, Promise<WorkflowState>>();

function workflowTransitionAllowed(previous: DurableWorkflowPhase, next: DurableWorkflowPhase): boolean {
  if (previous === next) return true;
  // FailedSafe is terminal for the failed attempt, not for the durable task. The daemon may
  // relaunch a task only after the runner emitted a typed, proven-pre-submit retry contract.
  // That relaunch is represented explicitly as FailedSafe -> Recovering so attempt evidence is
  // append-only and a retry never masquerades as a fresh Accepted task.
  if (previous === "FailedSafe" && next === "Recovering") return true;
  if (["FailedSafe", "Cancelled", "Published"].includes(previous)) return false;
  if (["Recovering", "Partial", "FailedSafe", "Cancelled"].includes(next)) return true;
  if (previous === "Recovering" || previous === "Partial") return next !== "Accepted";
  return WORKFLOW_ORDER.indexOf(next) === WORKFLOW_ORDER.indexOf(previous) + 1;
}

export async function beginWorkflowAttempt(
  outDir: string,
  evidence: Record<string, unknown> = {},
): Promise<void> {
  const previous = await readWorkflowState(outDir);
  if (!previous) {
    await advanceWorkflow(outDir, "Accepted", evidence);
  } else if (previous.phase === "Published" || previous.phase === "Cancelled") {
    throw new Error(`cannot relaunch terminal durable workflow in phase ${previous.phase}`);
  } else if (previous.phase !== "Accepted" && previous.phase !== "Preparing") {
    await advanceWorkflow(outDir, "Recovering", {
      ...evidence,
      recovered_from: previous.phase,
      previous_sequence: previous.sequence,
    });
  }
  await advanceWorkflow(outDir, "Preparing", evidence);
}

async function readWorkflowState(outDir: string): Promise<WorkflowState | undefined> {
  try { return JSON.parse(await readFile(join(resolve(outDir), "workflow-state.json"), "utf8")) as WorkflowState; }
  catch { return undefined; }
}

export function advanceWorkflow(outDir: string, phase: DurableWorkflowPhase, evidence: Record<string, unknown> = {}): Promise<WorkflowState> {
  const root = resolve(outDir);
  const prior = workflowWriteChains.get(root) ?? Promise.resolve(undefined as WorkflowState | undefined);
  const operation = prior.catch(() => undefined).then(async () => {
    const previous = await readWorkflowState(root);
    if (phase === "Accepted" && previous) return previous;
    if (previous && !workflowTransitionAllowed(previous.phase, phase)) throw new Error(`invalid durable workflow transition ${previous.phase} -> ${phase}`);
    const state: WorkflowState = {
      schema_version: WORKFLOW_SCHEMA_VERSION,
      sequence: (previous?.sequence ?? 0) + 1,
      phase,
      updated_at: isoNow(),
      evidence,
    };
    await mkdir(root, { recursive: true });
    await appendFile(join(root, "workflow-events.jsonl"), `${JSON.stringify(state)}\n`, "utf8");
    await writeJsonAtomic(join(root, "workflow-state.json"), state);
    return state;
  });
  workflowWriteChains.set(root, operation);
  return operation;
}

export async function writeJsonAtomic(
  path: string,
  data: unknown,
  options: { signal?: AbortSignal } = {},
): Promise<void> {
  await mkdir(dirname(path), { recursive: true });
  const tmp = join(dirname(path), `.${path.split(/[\\/]/).pop() ?? "json"}.${process.pid}.tmp`);
  try {
    await writeFile(tmp, `${JSON.stringify(data, null, 2)}\n`, {
      encoding: "utf8",
      signal: options.signal,
    } as Parameters<typeof writeFile>[2]);
    if (options.signal?.aborted) throw abortError();
    // The final publication is synchronous and occurs only after the abort check, so an expired
    // deadline cannot leave an asynchronous rename running after the caller returns.
    renameSync(tmp, path);
  } catch (err) {
    await rm(tmp, { force: true }).catch(() => undefined);
    throw err;
  }
}

function abortError(): Error {
  const error = new Error("atomic JSON write aborted");
  error.name = "AbortError";
  return error;
}

export async function readJson(path: string): Promise<unknown> {
  return JSON.parse(await readFile(path, { encoding: "utf8" }));
}

export async function cleanPriorRunArtifacts(outDir: string): Promise<void> {
  await mkdir(outDir, { recursive: true });
  await Promise.all(RUN_OWNED_ARTIFACTS.map((name) => rm(join(outDir, name), { force: true })));
  await Promise.all(RUN_OWNED_DIRS.map((name) => rm(join(outDir, name), { recursive: true, force: true })));
}

export function statusPayload(status: RunnerStatusName, outDir: string, extra: Partial<RunnerStatus> = {}): RunnerStatus {
  const absoluteOutDir = resolve(outDir);
  return {
    status,
    updated_at: isoNow(),
    out_dir: absoluteOutDir,
    reply: join(absoluteOutDir, "reply.md"),
    downloads: [],
    runner_pid: process.pid,
    ...dropUndefined(extra),
  };
}

export async function writeStatus(
  outDir: string,
  status: RunnerStatusName,
  extra: Partial<RunnerStatus> = {},
): Promise<RunnerStatus> {
  if (status === "error" || status === "auth-required") {
    await advanceWorkflow(outDir, "FailedSafe", { runner_status: status, error_kind: extra.error_kind });
  }
  const payload = statusPayload(status, outDir, extra);
  await writeJsonAtomic(join(resolve(outDir), "status.json"), payload);
  return payload;
}

export async function writeReply(outDir: string, text: string): Promise<string> {
  const path = join(resolve(outDir), "reply.md");
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, text, { encoding: "utf8" });
  return path;
}

export async function writeDownloadsDebug(outDir: string, data: unknown): Promise<string> {
  const path = join(resolve(outDir), "downloads-debug.json");
  await writeJsonAtomic(path, data);
  return path;
}

export async function appendWarning(outDir: string, kind: string, message: string): Promise<void> {
  try {
    await mkdir(resolve(outDir), { recursive: true });
    const line = JSON.stringify({ kind, message, ts: isoNow() });
    await appendFile(join(resolve(outDir), "warnings.jsonl"), `${line}\n`, { encoding: "utf8" });
  } catch {
    // Warning durability must not mask the primary runner state transition.
  }
}

export async function writeOpenedTab(outDir: string, record: OpenedTabWriteRecord): Promise<void> {
  await writeJsonAtomic(join(resolve(outDir), "opened-tab.json"), record);
}

export function runnerStartReport(pid: number, outDir: string): RunnerStartReport {
  const absoluteOutDir = resolve(outDir);
  return {
    pid,
    out_dir: absoluteOutDir,
    status: join(absoluteOutDir, "status.json"),
  };
}

function dropUndefined<T extends Record<string, unknown>>(value: T): T {
  return Object.fromEntries(Object.entries(value).filter(([, item]) => item !== undefined)) as T;
}
