#!/usr/bin/env -S node --experimental-strip-types

import { realpathSync, watch, type FSWatcher } from "node:fs";
import { mkdir, readFile, stat } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { join, resolve } from "node:path";
import process from "node:process";

const DEFAULT_WATCHDOG_MS = 30 * 60 * 1_000;
const SUMMARY_SUCCESS = new Set(["done", "success", "completed", "ok"]);
const RUNNER_TERMINAL = new Set(["done", "error", "auth-required", "deferred", "cancelled", "canceled"]);

export interface TerminalSnapshot {
  source: "final-summary" | "runner-status";
  status: string;
  out_dir: string;
  reply?: string;
}

export interface WaitForTerminalOptions {
  watchdogMs?: number;
  signal?: AbortSignal;
}

export async function terminalSnapshot(outDir: string): Promise<TerminalSnapshot | undefined> {
  const absoluteOutDir = resolve(outDir);
  const replyPath = join(absoluteOutDir, "reply.md");
  const summary = await readJsonIfPresent(join(absoluteOutDir, "final-summary.json"));
  if (summary) {
    const status = normalizedStatus(summary.status);
    if (status && (!SUMMARY_SUCCESS.has(status) || await isFile(replyPath))) {
      return {
        source: "final-summary",
        status,
        out_dir: absoluteOutDir,
        ...(await isFile(replyPath) ? { reply: replyPath } : {}),
      };
    }
  }

  const runner = await readJsonIfPresent(join(absoluteOutDir, "status.json"));
  if (runner) {
    const status = normalizedStatus(runner.status);
    if (RUNNER_TERMINAL.has(status) && (status !== "done" || await isFile(replyPath))) {
      return {
        source: "runner-status",
        status,
        out_dir: absoluteOutDir,
        ...(await isFile(replyPath) ? { reply: replyPath } : {}),
      };
    }
  }
  return undefined;
}

export async function waitForTerminal(
  outDir: string,
  options: WaitForTerminalOptions = {},
): Promise<TerminalSnapshot> {
  const absoluteOutDir = resolve(outDir);
  const watchdogMs = positiveFinite(options.watchdogMs, DEFAULT_WATCHDOG_MS);
  await mkdir(absoluteOutDir, { recursive: true });
  // On Windows, libuv expands event paths to their long form before deriving a relative
  // filename. GitHub-hosted and enterprise runners may expose TEMP through an 8.3 path
  // or directory junction; watching that alias can make libuv compare a long event path
  // against the non-canonical directory string and abort in native code. Canonicalize only
  // the watcher target; keep absoluteOutDir as the task-visible identity/result path.
  const watchOutDir = process.platform === "win32"
    ? realpathSync.native(absoluteOutDir)
    : absoluteOutDir;

  return await new Promise<TerminalSnapshot>((resolveWait, rejectWait) => {
    let watcher: FSWatcher | undefined;
    let watchdog: NodeJS.Timeout | undefined;
    let settled = false;
    let scanRunning = false;
    let scanQueued = false;

    const cleanup = () => {
      watcher?.close();
      watcher = undefined;
      if (watchdog) clearInterval(watchdog);
      watchdog = undefined;
      options.signal?.removeEventListener("abort", onAbort);
    };
    const finish = (snapshot: TerminalSnapshot) => {
      if (settled) return;
      settled = true;
      cleanup();
      resolveWait(snapshot);
    };
    const fail = (error: unknown) => {
      if (settled) return;
      settled = true;
      cleanup();
      rejectWait(error);
    };
    const onAbort = () => fail(abortError());
    const requestScan = () => {
      if (settled) return;
      scanQueued = true;
      if (scanRunning) return;
      scanRunning = true;
      void (async () => {
        try {
          while (scanQueued && !settled) {
            scanQueued = false;
            const snapshot = await terminalSnapshot(absoluteOutDir);
            if (snapshot) {
              finish(snapshot);
              return;
            }
          }
        } catch (error) {
          fail(error);
        } finally {
          scanRunning = false;
          if (scanQueued && !settled) requestScan();
        }
      })();
    };

    if (options.signal?.aborted) {
      fail(abortError());
      return;
    }
    options.signal?.addEventListener("abort", onAbort, { once: true });

    try {
      watcher = watch(watchOutDir, { persistent: true }, () => requestScan());
      watcher.on("error", () => {
        watcher?.close();
        watcher = undefined;
        // The 30-minute watchdog remains active if FSEvents/inotify becomes unavailable.
      });
    } catch {
      // A filesystem watcher is preferred, but the watchdog still guarantees eventual detection.
    }
    watchdog = setInterval(requestScan, watchdogMs);

    // Install the watcher first, then scan, so a terminal rename cannot land in a setup race.
    requestScan();
  });
}

async function readJsonIfPresent(path: string): Promise<Record<string, unknown> | undefined> {
  try {
    const parsed: unknown = JSON.parse(await readFile(path, "utf8"));
    return parsed && typeof parsed === "object" && !Array.isArray(parsed)
      ? parsed as Record<string, unknown>
      : undefined;
  } catch (error) {
    const code = error && typeof error === "object" && "code" in error ? String(error.code) : "";
    if (code === "ENOENT" || error instanceof SyntaxError) return undefined;
    throw error;
  }
}

async function isFile(path: string): Promise<boolean> {
  try {
    return (await stat(path)).isFile();
  } catch (error) {
    const code = error && typeof error === "object" && "code" in error ? String(error.code) : "";
    if (code === "ENOENT") return false;
    throw error;
  }
}

function normalizedStatus(value: unknown): string {
  return typeof value === "string" ? value.trim().toLowerCase() : "";
}

function positiveFinite(value: number | undefined, fallback: number): number {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? Math.trunc(value) : fallback;
}

function abortError(): Error {
  const error = new Error("terminal wait aborted");
  error.name = "AbortError";
  return error;
}

interface CliOptions {
  outDir: string;
  watchdogMs: number;
}

function parseCli(args: string[]): CliOptions {
  let outDir = "";
  let watchdogMs = DEFAULT_WATCHDOG_MS;
  for (let index = 0; index < args.length; index += 1) {
    const arg = args[index];
    if (arg === "--out-dir") {
      outDir = args[++index] ?? "";
      continue;
    }
    if (arg === "--watchdog-seconds") {
      const seconds = Number(args[++index]);
      if (!Number.isFinite(seconds) || seconds <= 0) throw new Error("--watchdog-seconds must be positive");
      watchdogMs = Math.trunc(seconds * 1_000);
      continue;
    }
    throw new Error(`unknown argument: ${String(arg)}`);
  }
  if (!outDir) throw new Error("--out-dir is required");
  return { outDir, watchdogMs };
}

async function main(): Promise<void> {
  const options = parseCli(process.argv.slice(2));
  const controller = new AbortController();
  const abort = () => controller.abort();
  process.once("SIGINT", abort);
  process.once("SIGTERM", abort);
  try {
    const snapshot = await waitForTerminal(options.outDir, {
      watchdogMs: options.watchdogMs,
      signal: controller.signal,
    });
    process.stdout.write(`${JSON.stringify(snapshot)}\n`);
  } finally {
    process.removeListener("SIGINT", abort);
    process.removeListener("SIGTERM", abort);
  }
}

function isEntrypoint(): boolean {
  if (!process.argv[1]) return false;
  try {
    return realpathSync(fileURLToPath(import.meta.url)) === realpathSync(process.argv[1]);
  } catch {
    return false;
  }
}

if (isEntrypoint()) {
  main().catch((error: unknown) => {
    if (error instanceof Error && error.name === "AbortError") {
      process.exitCode = 130;
      return;
    }
    process.stderr.write(`${error instanceof Error ? error.message : String(error)}\n`);
    process.exitCode = 2;
  });
}
