import { createHash } from "node:crypto";
import { createReadStream } from "node:fs";
import { realpath, stat } from "node:fs/promises";
import { basename, extname, join, relative, resolve } from "node:path";
import { RunnerError, type RunnerResultObject } from "./types.ts";

const SAFE_FILENAME = /^[A-Za-z0-9][A-Za-z0-9._-]{0,239}$/u;
const SAFE_TURN_ID = /^[A-Za-z0-9][A-Za-z0-9._:-]{0,255}$/u;

export function mediaTypeForFilename(filename: string): string {
  switch (extname(filename).toLowerCase()) {
    case ".zip":
      return "application/zip";
    case ".md":
    case ".markdown":
      return "text/markdown";
    case ".json":
      return "application/json";
    case ".txt":
      return "text/plain";
    default:
      return "application/octet-stream";
  }
}

async function sha256File(path: string): Promise<string> {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return hash.digest("hex");
}

export async function describeResultObjects(
  outDir: string,
  paths: string[],
  assistantTurnId: string | undefined,
): Promise<RunnerResultObject[]> {
  if (paths.length === 0) return [];
  const turnId = assistantTurnId?.trim() ?? "";
  if (!SAFE_TURN_ID.test(turnId)) {
    throw new RunnerError(
      "assistant-turn-binding-missing",
      "downloaded result objects require a stable assistant-turn binding",
      "error",
      { phase: "accept", submitted: true },
    );
  }
  const downloadsRoot = await realpath(join(resolve(outDir), "downloads"));
  const seen = new Set<string>();
  const objects: RunnerResultObject[] = [];
  for (const path of paths) {
    const actual = await realpath(resolve(path));
    const inside = relative(downloadsRoot, actual);
    if (!inside || inside.startsWith("..") || resolve(downloadsRoot, inside) !== actual) {
      throw new RunnerError(
        "result-object-outside-task",
        "result object is outside the task downloads directory",
        "error",
        { phase: "accept", submitted: true },
      );
    }
    const filename = basename(actual);
    const key = filename.toLowerCase();
    if (!SAFE_FILENAME.test(filename) || seen.has(key)) {
      throw new RunnerError(
        "result-object-name-invalid",
        "result object filenames must be unique safe basenames",
        "error",
        { phase: "accept", submitted: true },
      );
    }
    const metadata = await stat(actual);
    if (!metadata.isFile()) {
      throw new RunnerError(
        "result-object-unreadable",
        "result object is not a regular file",
        "error",
        { phase: "accept", submitted: true },
      );
    }
    seen.add(key);
    objects.push({
      filename,
      media_type: mediaTypeForFilename(filename),
      size_bytes: metadata.size,
      sha256: await sha256File(actual),
      assistant_turn_id: turnId,
      path: actual,
    });
  }
  return objects;
}
