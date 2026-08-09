import { createHash } from "node:crypto";
import { readdir, readFile, stat } from "node:fs/promises";
import { join, relative, resolve, sep } from "node:path";
import type { RunnerStatus } from "./types.ts";
import type { ChatGptEngineName, DownloadFingerprint, EngineOutcome, GateOutcome } from "./parity.ts";

export async function loadOutcomeFromOutDir(engine: ChatGptEngineName, outDir: string): Promise<EngineOutcome> {
  const absoluteOutDir = resolve(outDir);
  const status = await readRunnerStatus(join(absoluteOutDir, "status.json"));
  const replyText = await readReplyText(absoluteOutDir, status);
  const downloads = await hashDownloads(join(absoluteOutDir, "downloads"));
  const gate = gateFromStatus(status);

  return {
    engine,
    status,
    replyText,
    downloads,
    ...(gate === undefined ? {} : { gate }),
  };
}

async function readRunnerStatus(path: string): Promise<RunnerStatus> {
  const parsed = JSON.parse(await readFile(path, { encoding: "utf8" })) as unknown;
  if (!isRunnerStatus(parsed)) {
    throw new Error(`${path} is not a runner status payload`);
  }
  return parsed;
}

async function readReplyText(outDir: string, status: RunnerStatus): Promise<string> {
  const candidates = uniqueStrings([join(outDir, "reply.md"), status.reply]);
  for (const path of candidates) {
    const text = await readUtf8IfFile(path);
    if (text !== undefined) return text;
  }
  return "";
}

async function hashDownloads(downloadsDir: string): Promise<DownloadFingerprint[]> {
  if (!(await isDirectory(downloadsDir))) return [];
  const files = await listRegularFiles(downloadsDir);
  const downloads = await Promise.all(
    files.map(async (path) => ({
      name: toPosixPath(relative(downloadsDir, path)),
      sha256: await sha256File(path),
    })),
  );
  return downloads.sort((left, right) => left.name.localeCompare(right.name, "en"));
}

async function listRegularFiles(root: string): Promise<string[]> {
  const entries = await readdir(root, { withFileTypes: true });
  const files: string[] = [];
  for (const entry of entries) {
    const path = join(root, entry.name);
    if (entry.isDirectory()) {
      files.push(...(await listRegularFiles(path)));
    } else if (entry.isFile()) {
      files.push(path);
    }
  }
  return files.sort((left, right) => left.localeCompare(right, "en"));
}

async function sha256File(path: string): Promise<string> {
  return createHash("sha256").update(await readFile(path)).digest("hex");
}

function gateFromStatus(status: RunnerStatus): GateOutcome | undefined {
  const raw = status as RunnerStatus & Record<string, unknown>;
  const verdict = typeof raw.verdict === "string" ? raw.verdict : undefined;
  const claimedRaw = raw.claimed ?? raw.claimed_model ?? raw.claimedModel ?? raw.model;
  const claimed =
    typeof claimedRaw === "string" || claimedRaw === null || claimedRaw === undefined ? claimedRaw : String(claimedRaw);

  if (verdict === undefined && claimed === undefined) return undefined;
  return {
    ...(verdict === undefined ? {} : { verdict }),
    ...(claimed === undefined ? {} : { claimed }),
  };
}

function isRunnerStatus(value: unknown): value is RunnerStatus {
  if (typeof value !== "object" || value === null) return false;
  const record = value as Record<string, unknown>;
  return (
    typeof record.status === "string" &&
    typeof record.updated_at === "string" &&
    typeof record.out_dir === "string" &&
    typeof record.reply === "string" &&
    Array.isArray(record.downloads) &&
    typeof record.runner_pid === "number"
  );
}

async function readUtf8IfFile(path: string): Promise<string | undefined> {
  try {
    const fileStat = await stat(path);
    if (!fileStat.isFile()) return undefined;
    return await readFile(path, { encoding: "utf8" });
  } catch (err) {
    if (isNotFoundError(err)) return undefined;
    throw err;
  }
}

async function isDirectory(path: string): Promise<boolean> {
  try {
    return (await stat(path)).isDirectory();
  } catch (err) {
    if (isNotFoundError(err)) return false;
    throw err;
  }
}

function isNotFoundError(err: unknown): boolean {
  return typeof err === "object" && err !== null && "code" in err && (err as { code?: unknown }).code === "ENOENT";
}

function uniqueStrings(values: string[]): string[] {
  return [...new Set(values.map((value) => resolve(value)))];
}

function toPosixPath(path: string): string {
  return sep === "/" ? path : path.split(sep).join("/");
}
