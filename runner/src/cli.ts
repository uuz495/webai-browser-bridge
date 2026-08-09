#!/usr/bin/env -S node --experimental-strip-types
import { spawn } from "node:child_process";
import { closeSync, openSync, realpathSync } from "node:fs";
import { mkdir, readFile } from "node:fs/promises";
import { isAbsolute, join, resolve } from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { cleanPriorRunArtifacts, runnerStartReport, writeStatus } from "./contract.ts";
import { RUNNER_RETRY_SCHEMA_VERSION, RunnerError, type ChatGptTask, type RunnerRetryContract } from "./types.ts";

interface RunOptions {
  taskJson: string;
  outDir: string;
  background: boolean;
}

export type SupportedProvider = "chatgpt" | "gemini";

export async function main(): Promise<void> {
  const [command, ...args] = process.argv.slice(2);
  switch (command) {
    case "run":
      await run(parseRunOptions(args));
      break;
    case "help":
    case "--help":
    case "-h":
    case undefined:
      usage();
      break;
    default:
      throw new Error(`unknown command: ${String(command)}`);
  }
}

export async function run(options: RunOptions): Promise<void> {
  const outDir = resolve(options.outDir);
  const taskJson = resolve(options.taskJson);
  await mkdir(outDir, { recursive: true });

  if (options.background) {
    startBackground(taskJson, outDir);
    return;
  }

  const extensionRecovery = process.env.WEBAI_CHATGPT_TRANSPORT === "extension"
    ? await (await import("./extension-bridge.ts")).captureExtensionSubmissionRecovery(outDir)
    : undefined;
  await cleanPriorRunArtifacts(outDir);
  await writeStatus(outDir, "starting");
  try {
    const task = await readTask(taskJson);
    await runProviderTask(task, outDir, extensionRecovery);
  } catch (err) {
    const kind = err instanceof RunnerError ? err.kind : "runner-error";
    const status = err instanceof RunnerError ? err.terminalStatus : "error";
    const message = err instanceof Error ? err.message : String(err);
    // Always emit the typed retry contract on a terminal error. A RunnerError advertises its own
    // (phase, submitted, retryable); any other throw (a non-RunnerError) is fail-closed
    // non-retryable. The daemon decides retryability ONLY from this typed block, never from the
    // human-readable `error`/`message`.
    const retry: RunnerRetryContract =
      err instanceof RunnerError
        ? err.retryContract(process.pid)
        : {
            schema_version: RUNNER_RETRY_SCHEMA_VERSION,
            phase: "unknown",
            submitted: true,
            retryable: false,
            runner_pid: process.pid,
          };
    let lifecycle: Record<string, unknown> = {};
    try {
      const prior = JSON.parse(await readFile(join(outDir, "status.json"), { encoding: "utf8" })) as Record<string, unknown>;
      lifecycle = Object.fromEntries([
        "prompt_sha256",
        "prompt_sent",
        "submitted",
        "prompt_verified",
        "submitted_at",
        "submitted_user_turn_id",
        "conversation_created",
        "conversation_bound_at",
        "conversation_gate",
        "conversation_gate_evidence",
        "conversation_url",
        "conversation_verified",
        "submission_evidence",
      ].filter((key) => prior[key] !== undefined).map((key) => [key, prior[key]]));
    } catch {
      lifecycle = {};
    }
    await writeStatus(outDir, status, {
      ...lifecycle,
      error_kind: kind,
      error: message,
      message,
      retry,
      cleanup_complete: true,
    });
    process.exitCode = status === "auth-required" ? 3 : 2;
  }
}

export function normalizeTaskProvider(task: Pick<ChatGptTask, "provider">): SupportedProvider {
  const provider = typeof task.provider === "string" ? task.provider.trim().toLowerCase() : "";
  if (provider === "chatgpt" || provider === "gemini") return provider;
  throw new RunnerError("bad-task", `unsupported provider: ${String(task.provider)}`);
}

export async function runProviderTask(
  task: ChatGptTask,
  outDir: string,
  extensionRecovery?: import("./extension-bridge.ts").ExtensionSubmissionRecovery,
): Promise<void> {
  switch (normalizeTaskProvider(task)) {
    case "chatgpt": {
      if (process.env.WEBAI_CHATGPT_TRANSPORT === "extension") {
        const { runChatGptExtensionTask } = await import("./extension-bridge.ts");
        await runChatGptExtensionTask(task, outDir, extensionRecovery);
        return;
      }
      const { runChatGptTask } = await import("./providers/chatgpt.ts");
      await runChatGptTask(task, outDir);
      return;
    }
    case "gemini": {
      const { runGeminiTask } = await import("./providers/gemini.ts");
      await runGeminiTask(task, outDir);
      return;
    }
  }
}

function startBackground(taskJson: string, outDir: string): void {
  const scriptPath = fileURLToPath(import.meta.url);
  const logPath = join(outDir, "runner.log");
  const logFd = openSync(logPath, "a");
  let childPid: number | undefined;
  try {
    const childArgs = [...stripTypeExecArgs(), scriptPath, "run", "--task-json", taskJson, "--out-dir", outDir];
    const child = spawn(process.execPath, childArgs, {
      detached: true,
      stdio: ["ignore", logFd, logFd],
    });
    child.unref();
    childPid = child.pid;
  } finally {
    closeSync(logFd);
  }

  if (!childPid) throw new Error("failed to spawn background runner child");
  process.stdout.write(`${JSON.stringify(runnerStartReport(childPid, outDir))}\n`);
}

function stripTypeExecArgs(): string[] {
  const args = process.execArgv.filter((arg) => !arg.startsWith("--inspect"));
  return args.includes("--experimental-strip-types") ? args : ["--experimental-strip-types", ...args];
}

async function readTask(path: string): Promise<ChatGptTask> {
  const raw = JSON.parse(await readFile(path, { encoding: "utf8" }));
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    throw new RunnerError("bad-task", "task JSON must be an object");
  }
  return raw as ChatGptTask;
}

function parseRunOptions(args: string[]): RunOptions {
  const rest = [...args];
  let taskJson: string | undefined;
  let outDir: string | undefined;
  let background = false;

  while (rest.length > 0) {
    const token = rest.shift();
    switch (token) {
      case "--task-json":
        taskJson = requiredValue(rest, "--task-json");
        break;
      case "--out-dir":
        outDir = requiredValue(rest, "--out-dir");
        break;
      case "--background":
        background = true;
        break;
      case "--help":
      case "-h":
        usage();
        process.exit(0);
      default:
        throw new Error(`unknown run option: ${String(token)}`);
    }
  }

  if (!taskJson) throw new Error("run requires --task-json <path>");
  if (!outDir) throw new Error("run requires --out-dir <dir>");
  return {
    taskJson: normalizePath(taskJson),
    outDir: normalizePath(outDir),
    background,
  };
}

function normalizePath(path: string): string {
  return isAbsolute(path) ? path : resolve(path);
}

function requiredValue(args: string[], flag: string): string {
  const value = args.shift();
  if (!value) throw new Error(`${flag} requires a value`);
  return value;
}

function usage(): void {
  process.stdout.write(`webai-dispatch TypeScript web runner

Usage:
  webai-runner run --task-json <path> --out-dir <dir> [--background]

The task JSON provider field selects the channel: "chatgpt" or "gemini".
The --background mode prints one JSON start report: {"pid", "out_dir", "status"}.
`);
}

export function isSameEntrypointFile(argvScript: string | undefined, modulePath: string): boolean {
  if (!argvScript) return false;
  try {
    return realpathSync(argvScript) === realpathSync(modulePath);
  } catch {
    return false;
  }
}

function isEntrypoint(): boolean {
  return isSameEntrypointFile(process.argv[1], fileURLToPath(import.meta.url));
}

if (isEntrypoint()) {
  main().catch((err: unknown) => {
    const message = err instanceof Error ? err.message : String(err);
    process.stderr.write(`${message}\n`);
    process.exitCode = 1;
  });
}
