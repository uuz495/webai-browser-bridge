import assert from "node:assert/strict";
import { mkdtemp, readFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { saveDownloads } from "../src/download.ts";
import { RunnerError } from "../src/types.ts";

async function readSummary(outDir: string): Promise<Record<string, number>> {
  return JSON.parse(await readFile(join(outDir, "downloads-verified-summary.json"), "utf8"));
}

test("saveDownloads treats required verification with zero manifest entries and zero downloads as non-fatal", async () => {
  const outDir = await mkdtemp(join(tmpdir(), "webai-download-empty-"));

  const saved = await saveDownloads(undefined, outDir, {
    requireManifestVerification: true,
    manifestEntries: [],
  });

  assert.deepEqual(saved, []);
  const summary = await readSummary(outDir);
  assert.equal(summary.total, 0);
  assert.equal(summary.missing, 0);
  assert.equal(summary.warnings, 1);
});

test("saveDownloads still throws when a real manifest entry cannot be verified", async () => {
  const outDir = await mkdtemp(join(tmpdir(), "webai-download-missing-"));

  await assert.rejects(
    () =>
      saveDownloads(undefined, outDir, {
        requireManifestVerification: true,
        manifestEntries: [{ name: "answer.txt", path: "answer.txt", sha256: "a".repeat(64) }],
      }),
    (err) => err instanceof RunnerError && err.kind === "downloads-incomplete",
  );

  const summary = await readSummary(outDir);
  assert.equal(summary.total, 1);
  assert.equal(summary.missing, 1);
});
