import { spawn as nodeSpawn } from "node:child_process";
import process from "node:process";
import { RunnerError } from "./types.ts";

export interface SecretHit {
  pattern: string;
  start: number;
  end: number;
  [key: string]: unknown;
}

export interface ScanUploadResult {
  ok: boolean;
  size?: number;
  reason?: string;
  message?: string;
  hits: SecretHit[];
}

export interface RedactResult {
  redacted: string;
  hits: SecretHit[];
}

export interface DisclosureResult {
  text: string;
}

export interface GateCommandOptions {
  gateBin?: string;
  timeoutMs?: number;
  spawn?: GateSpawn;
}

export interface ScanUploadOptions extends GateCommandOptions {
  allowLarge?: boolean;
  allowBinary?: boolean;
  allowSecretLike?: boolean;
  // Set ONLY after the runner has verified the live destination tab is a temporary chat.
  // Skips the secret-content/name/path checks (a temp chat is not persisted/trained on) while
  // binary/size/symlink/excluded-dir still apply. Distinct from allowSecretLike (owner override).
  skipSecretForTempChat?: boolean;
}

export type RedactOptions = GateCommandOptions;
export type DiscloseOptions = GateCommandOptions;
export type VerifyDownloadOptions = GateCommandOptions;
export type ClassifyDownloadOptions = GateCommandOptions;

export type DownloadVerification = "keep" | "mismatch" | "missing";

export interface DownloadManifestEntry {
  sha256: string;
  path: string;
  name: string;
}

export interface VerifyDownloadResult {
  entries: DownloadManifestEntry[];
  verdict?: DownloadVerification;
}


export interface GateSpawnedProcess {
  stdin?: {
    write(chunk: string): unknown;
    end(): unknown;
    once?(event: string, listener: (...args: unknown[]) => void): unknown;
    on?(event: string, listener: (...args: unknown[]) => void): unknown;
  };
  stdout?: {
    on(event: "data", listener: (chunk: unknown) => void): unknown;
  };
  stderr?: {
    on(event: "data", listener: (chunk: unknown) => void): unknown;
  };
  once(event: "error", listener: (err: Error) => void): unknown;
  once(event: "close", listener: (code: number | null, signal: string | null) => void): unknown;
  kill?(signal?: string): unknown;
}

export type GateSpawn = (command: string, args: readonly string[], options: Record<string, unknown>) => GateSpawnedProcess;

const DEFAULT_GATE_BIN = "webai-gate";
const DEFAULT_GATE_TIMEOUT_MS = 30_000;

export async function scanUpload(path: string, opts: ScanUploadOptions = {}): Promise<ScanUploadResult> {
  const gateBin = normalizeGateBin(opts.gateBin ?? process.env.WEBAI_GATE_BIN);
  const input = {
    path,
    allow_large: Boolean(opts.allowLarge),
    allow_binary: Boolean(opts.allowBinary),
    allow_secret_like: Boolean(opts.allowSecretLike),
    skip_secret_for_temp_chat: Boolean(opts.skipSecretForTempChat),
  };

  try {
    const stdout = await runGateJson(gateBin, ["scan-upload"], JSON.stringify(input), opts, "scan-upload");
    return parseScanUploadOutput(stdout);
  } catch (err) {
    return {
      ok: false,
      reason: "gate-error",
      message: errorMessage(err),
      hits: [],
    };
  }
}

export interface PackArchiveResult {
  path: string;
  sha256: string;
  bytes: number;
}

/**
 * Build an upload bundle via the gate-OWNED packer (S2 typed path). The gate scans every
 * member and produces an allowed internal archive; unlike a self-made zip, the result
 * must NOT be re-run through `scan-upload` (which rejects archives by design). Throws
 * RunnerError("upload-exfil-blocked", ...) if the gate rejects a member or the pack.
 */
export async function packArchive(
  root: string,
  members: readonly string[],
  out: string,
  opts: ScanUploadOptions = {},
): Promise<PackArchiveResult> {
  const gateBin = normalizeGateBin(opts.gateBin ?? process.env.WEBAI_GATE_BIN);
  const stdout = await runGateJson(
    gateBin,
    ["pack-archive"],
    JSON.stringify({ root, members, out }),
    opts,
    "pack-archive",
  );
  const record = parseGateObject(stdout, "pack-archive");
  if (record.ok !== true) {
    const reason = typeof record.reason === "string" ? record.reason : "pack-failed";
    const member = typeof record.member === "string" ? ` member=${record.member}` : "";
    const message = typeof record.message === "string" ? `: ${record.message}` : "";
    throw new RunnerError(
      "upload-exfil-blocked",
      `gate pack-archive rejected the upload bundle (${reason})${member}${message}`,
    );
  }
  const archive = (record.archive ?? {}) as Record<string, unknown>;
  if (typeof archive.path !== "string" || !archive.path) {
    throw gateError("webai-gate pack-archive emitted no archive.path on success");
  }
  return {
    path: archive.path,
    sha256: typeof archive.sha256 === "string" ? archive.sha256 : "",
    bytes: typeof archive.bytes === "number" ? archive.bytes : 0,
  };
}

export interface VerifyArchiveResult {
  ok: boolean;
  member_count?: number;
  total_uncompressed?: number;
  archive_sha256?: string;
  reason?: string;
  message?: string;
  hits: SecretHit[];
}

/**
 * Independently verify an EXISTING gate-built archive at the upload boundary. `scan-upload`
 * rejects all archives by design; a gate-built bundle (the overview archive) is legitimate
 * but must instead pass this check, which re-scans every member's content (the guarantee —
 * not the embedded manifest). An arbitrary or forged zip fails it. Fail-closed on any gate
 * spawn/parse error (reason "gate-error").
 */
export async function verifyArchive(path: string, opts: ScanUploadOptions = {}): Promise<VerifyArchiveResult> {
  const gateBin = normalizeGateBin(opts.gateBin ?? process.env.WEBAI_GATE_BIN);
  try {
    const stdout = await runGateJson(
      gateBin,
      ["verify-archive"],
      JSON.stringify({ path, allow_secret_like: Boolean(opts.allowSecretLike) }),
      opts,
      "verify-archive",
    );
    const record = parseGateObject(stdout, "verify-archive");
    if (typeof record.ok !== "boolean") {
      throw gateError("webai-gate verify-archive emitted invalid ok; expected boolean");
    }
    const hits = parseHits(record.hits, "verify-archive");
    if (record.ok) {
      const result: VerifyArchiveResult = { ok: true, hits };
      if (typeof record.member_count === "number") result.member_count = record.member_count;
      if (typeof record.total_uncompressed === "number") result.total_uncompressed = record.total_uncompressed;
      if (typeof record.archive_sha256 === "string") result.archive_sha256 = record.archive_sha256;
      return result;
    }
    const reason = typeof record.reason === "string" && record.reason.trim() ? record.reason : "archive-verify-failed";
    const result: VerifyArchiveResult = { ok: false, reason, hits };
    if (typeof record.message === "string") result.message = record.message;
    return result;
  } catch (err) {
    return { ok: false, reason: "gate-error", message: errorMessage(err), hits: [] };
  }
}

export async function redact(text: string, opts: RedactOptions = {}): Promise<RedactResult> {
  const gateBin = normalizeGateBin(opts.gateBin ?? process.env.WEBAI_GATE_BIN);
  const stdout = await runGateJson(gateBin, ["redact"], JSON.stringify({ text }), opts, "redact");
  return parseRedactOutput(stdout);
}

export async function disclose(manifest: unknown, url: string, zipped: boolean, opts: DiscloseOptions = {}): Promise<DisclosureResult> {
  const gateBin = normalizeGateBin(opts.gateBin ?? process.env.WEBAI_GATE_BIN);
  const stdout = await runGateJson(gateBin, ["disclose"], JSON.stringify({ manifest, url, zipped }), opts, "disclose");
  return parseDisclosureOutput(stdout);
}

export async function verifyDownload(replyText: string, opts: VerifyDownloadOptions = {}): Promise<DownloadManifestEntry[]> {
  const gateBin = normalizeGateBin(opts.gateBin ?? process.env.WEBAI_GATE_BIN);
  const stdout = await runGateJson(gateBin, ["verify-download"], JSON.stringify({ reply_text: replyText }), opts, "verify-download");
  return parseVerifyDownloadOutput(stdout).entries;
}

export async function classifyDownload(
  expected: string,
  actual: string | null | undefined,
  opts: ClassifyDownloadOptions = {},
): Promise<DownloadVerification> {
  const gateBin = normalizeGateBin(opts.gateBin ?? process.env.WEBAI_GATE_BIN);
  const stdout = await runGateJson(
    gateBin,
    ["verify-download"],
    JSON.stringify({ expected, actual: actual ?? null }),
    opts,
    "verify-download",
  );
  const parsed = parseVerifyDownloadOutput(stdout);
  if (!parsed.verdict) {
    throw gateError("webai-gate verify-download emitted no verdict for expected/actual classification");
  }
  return parsed.verdict;
}

function normalizeGateBin(value: unknown): string {
  return typeof value === "string" && value.trim() ? value.trim() : DEFAULT_GATE_BIN;
}

async function runGateJson(
  command: string,
  args: readonly string[],
  stdinJson: string,
  opts: GateCommandOptions,
  action: string,
): Promise<string> {
  const spawn = opts.spawn ?? (nodeSpawn as unknown as GateSpawn);
  const timeoutMs = positiveNumber(opts.timeoutMs, DEFAULT_GATE_TIMEOUT_MS);

  return await new Promise<string>((resolve, reject) => {
    let child: GateSpawnedProcess;
    try {
      const runWithNode = opts.spawn === undefined
        && process.platform === "win32"
        && /\.[cm]?js$/i.test(command);
      const spawnCommand = runWithNode ? process.execPath : command;
      const spawnArgs = runWithNode ? [command, ...args] : args;
      // Native console helpers otherwise create a transient console window when the runner itself
      // has no attached console on Windows. `windowsHide` also gives the gate a stable hidden
      // process context while preserving the explicit stdin/stdout/stderr pipes below.
      child = spawn(spawnCommand, spawnArgs, {
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: process.platform === "win32",
      });
    } catch (err) {
      reject(gateError(`failed to spawn ${command}: ${errorMessage(err)}`));
      return;
    }

    const stdoutChunks: string[] = [];
    const stderrChunks: string[] = [];
    let settled = false;
    const timeout = setTimeout(() => {
      finish(gateError(`${command} ${action} timed out after ${timeoutMs}ms`));
      try {
        child.kill?.("SIGKILL");
      } catch {
        // Preserve the timeout error.
      }
    }, timeoutMs);

    const finish = (err?: Error, value?: string): void => {
      if (settled) return;
      settled = true;
      clearTimeout(timeout);
      if (err) reject(err);
      else resolve(value ?? "");
    };

    child.stdout?.on("data", (chunk: unknown) => stdoutChunks.push(bufferToString(chunk)));
    child.stderr?.on("data", (chunk: unknown) => stderrChunks.push(bufferToString(chunk)));
    child.once("error", (err: Error) => {
      finish(gateError(`failed to execute ${command}: ${err.message}`));
    });
    child.once("close", (code: number | null, signal: string | null) => {
      const stdout = stdoutChunks.join("");
      const stderr = stderrChunks.join("").trim();
      if (code !== 0) {
        const suffix = stderr ? ` stderr: ${truncate(stderr, 800)}` : "";
        finish(gateError(`${command} ${action} exited with code ${String(code)} signal ${String(signal)}.${suffix}`));
        return;
      }
      finish(undefined, stdout);
    });

    try {
      if (!child.stdin) throw new Error("spawned process did not expose stdin");
      child.stdin.write(`${stdinJson}\n`);
      child.stdin.end();
    } catch (err) {
      finish(gateError(`failed to write ${action} JSON to ${command}: ${errorMessage(err)}`));
    }
  });
}

export function parseScanUploadOutput(raw: string): ScanUploadResult {
  const record = parseGateObject(raw, "scan-upload");
  if (typeof record.ok !== "boolean") {
    throw gateError("webai-gate scan-upload emitted invalid ok; expected boolean");
  }
  const hits = parseHits(record.hits, "scan-upload");
  if (record.ok) {
    if (typeof record.size !== "number" || !Number.isFinite(record.size) || record.size < 0) {
      throw gateError("webai-gate scan-upload emitted invalid size for ok result; expected non-negative number");
    }
    return { ok: true, size: record.size, hits };
  }
  if (typeof record.reason !== "string" || record.reason.trim() === "") {
    throw gateError("webai-gate scan-upload emitted invalid reason for rejection; expected non-empty string");
  }
  const result: ScanUploadResult = { ok: false, reason: record.reason, hits };
  if (typeof record.message === "string") result.message = record.message;
  return result;
}

export function parseRedactOutput(raw: string): RedactResult {
  const record = parseGateObject(raw, "redact");
  if (typeof record.redacted !== "string") {
    throw gateError("webai-gate redact emitted invalid redacted; expected string");
  }
  return {
    redacted: record.redacted,
    hits: parseHits(record.hits, "redact"),
  };
}

export function parseDisclosureOutput(raw: string): DisclosureResult {
  const record = parseGateObject(raw, "disclose");
  if (typeof record.text !== "string") {
    throw gateError("webai-gate disclose emitted invalid text; expected string");
  }
  return { text: record.text };
}

export function parseVerifyDownloadOutput(raw: string): VerifyDownloadResult {
  const record = parseGateObject(raw, "verify-download");
  const entries = parseDownloadManifestEntries(record.entries);
  const verdict = record.verdict;
  if (verdict !== undefined && verdict !== "keep" && verdict !== "mismatch" && verdict !== "missing") {
    throw gateError(`webai-gate verify-download emitted invalid verdict: ${JSON.stringify(verdict)}`);
  }
  return { entries, verdict: verdict as DownloadVerification | undefined };
}

function parseDownloadManifestEntries(value: unknown): DownloadManifestEntry[] {
  if (value === undefined) return [];
  if (!Array.isArray(value)) {
    throw gateError("webai-gate verify-download emitted invalid entries; expected array");
  }
  return value.map((item, index) => {
    if (!item || typeof item !== "object" || Array.isArray(item)) {
      throw gateError(`webai-gate verify-download emitted invalid entry at index ${index}; expected object`);
    }
    const record = item as Record<string, unknown>;
    if (typeof record.sha256 !== "string" || !/^[a-fA-F0-9]{64}$/.test(record.sha256)) {
      throw gateError(`webai-gate verify-download emitted invalid sha256 at entry ${index}`);
    }
    if (typeof record.path !== "string" || record.path.trim() === "") {
      throw gateError(`webai-gate verify-download emitted invalid path at entry ${index}`);
    }
    if (typeof record.name !== "string" || record.name.trim() === "") {
      throw gateError(`webai-gate verify-download emitted invalid name at entry ${index}`);
    }
    return {
      sha256: record.sha256.toLowerCase(),
      path: record.path,
      name: record.name,
    };
  });
}

function parseGateObject(raw: string, action: string): Record<string, unknown> {
  let data: unknown;
  try {
    data = JSON.parse(raw);
  } catch (err) {
    throw gateError(`webai-gate ${action} emitted unparseable JSON: ${errorMessage(err)}; stdout=${JSON.stringify(truncate(raw, 800))}`);
  }
  if (!data || typeof data !== "object" || Array.isArray(data)) {
    throw gateError(`webai-gate ${action} emitted a non-object JSON value: ${JSON.stringify(data)}`);
  }
  return data as Record<string, unknown>;
}

function parseHits(value: unknown, action: string): SecretHit[] {
  if (value === undefined) return [];
  if (!Array.isArray(value)) {
    throw gateError(`webai-gate ${action} emitted invalid hits; expected array`);
  }
  return value.map((item, index) => {
    if (!item || typeof item !== "object" || Array.isArray(item)) {
      throw gateError(`webai-gate ${action} emitted invalid hit at index ${index}; expected object`);
    }
    const record = item as Record<string, unknown>;
    if (typeof record.pattern !== "string") {
      throw gateError(`webai-gate ${action} emitted invalid hit pattern at index ${index}; expected string`);
    }
    if (typeof record.start !== "number" || !Number.isFinite(record.start)) {
      throw gateError(`webai-gate ${action} emitted invalid hit start at index ${index}; expected number`);
    }
    if (typeof record.end !== "number" || !Number.isFinite(record.end)) {
      throw gateError(`webai-gate ${action} emitted invalid hit end at index ${index}; expected number`);
    }
    return record as unknown as SecretHit;
  });
}

function positiveNumber(value: unknown, fallback: number): number {
  const parsed = typeof value === "number" ? value : Number(value);
  return Number.isFinite(parsed) && parsed > 0 ? parsed : fallback;
}

function bufferToString(chunk: unknown): string {
  return Buffer.isBuffer(chunk) ? chunk.toString("utf8") : String(chunk);
}

function gateError(message: string): RunnerError {
  return new RunnerError("gate-error", message);
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function truncate(value: string, max: number): string {
  return value.length <= max ? value : `${value.slice(0, max)}…`;
}
