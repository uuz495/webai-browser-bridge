import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdir, mkdtemp, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  compareOutcomes,
  meetsParityBar,
  type ChatGptEngineName,
  type DownloadFingerprint,
  type EngineOutcome,
  type GateOutcome,
} from "../src/parity.ts";
import { loadOutcomeFromOutDir } from "../src/parity-loader.ts";
import type { RunnerStatus, RunnerStatusName } from "../src/types.ts";

test("compareOutcomes marks fully matching outcomes identical", () => {
  const downloads = [{ name: "answer.txt", sha256: sha256("answer") }];
  const gate = { verdict: "ok", claimed: "GPT-5.5 Pro" };
  const report = compareOutcomes(
    outcome("python", { replyText: "same reply\n", downloads, gate }),
    outcome("rust_ts", { replyText: "same reply\n", downloads, gate }),
  );

  assert.equal(report.identical, true);
  assert.equal(report.replyDiff.equal, true);
  assert.deepEqual(report.downloadsDiff, { matched: ["answer.txt"], aOnly: [], bOnly: [], shaMismatches: [] });
  assert.equal(report.gateDiff.equal, true);
  assert.equal(report.terminalStatusDiff.equal, true);
  assert.equal(meetsParityBar(report), true);
});

test("compareOutcomes reports reply drift while accepting whitespace-normalized parity", () => {
  const downloads = [{ name: "artifact.md", sha256: sha256("artifact") }];
  const gate = { verdict: "ok", claimed: "GPT-5.5 Pro" };
  const report = compareOutcomes(
    outcome("python", { replyText: "Line one\nLine two\n", downloads, gate }),
    outcome("rust_ts", { replyText: "Line   one\r\nLine two\n", downloads, gate }),
  );

  assert.equal(report.identical, false);
  assert.equal(report.replyDiff.equal, false);
  assert.equal(report.replyDiff.similarity, 1);
  assert.deepEqual(report.downloadsDiff.matched, ["artifact.md"]);
  assert.equal(report.gateDiff.equal, true);
  assert.match(report.notes.join("\n"), /whitespace normalization/);
  assert.equal(meetsParityBar(report), true);
});

test("compareOutcomes flags download sha256 mismatches by filename", () => {
  const report = compareOutcomes(
    outcome("python", { downloads: [{ name: "result.zip", sha256: sha256("left") }] }),
    outcome("rust_ts", { downloads: [{ name: "result.zip", sha256: sha256("right") }] }),
  );

  assert.equal(report.identical, false);
  assert.deepEqual(report.downloadsDiff.shaMismatches, [
    { name: "result.zip", aSha: sha256("left"), bSha: sha256("right") },
  ]);
  assert.equal(meetsParityBar(report), false);
});

test("compareOutcomes flags download presence differences", () => {
  const report = compareOutcomes(
    outcome("python", { downloads: [{ name: "python-only.txt", sha256: sha256("left") }] }),
    outcome("rust_ts", { downloads: [{ name: "rust-only.txt", sha256: sha256("right") }] }),
  );

  assert.deepEqual(report.downloadsDiff.aOnly, ["python-only.txt"]);
  assert.deepEqual(report.downloadsDiff.bOnly, ["rust-only.txt"]);
  assert.equal(meetsParityBar(report), false);
});

test("compareOutcomes flags model-trust gate verdict differences", () => {
  const report = compareOutcomes(
    outcome("python", { gate: { verdict: "ok", claimed: "GPT-5.5 Pro" } }),
    outcome("rust_ts", { gate: { verdict: "reject", claimed: "GPT-5.5 Pro" } }),
  );

  assert.equal(report.gateDiff.equal, false);
  assert.deepEqual(report.gateDiff.a, { verdict: "ok", claimed: "GPT-5.5 Pro" });
  assert.deepEqual(report.gateDiff.b, { verdict: "reject", claimed: "GPT-5.5 Pro" });
  assert.equal(meetsParityBar(report), false);
});

test("compareOutcomes flags terminal status differences", () => {
  const report = compareOutcomes(
    outcome("python", { statusName: "done" }),
    outcome("rust_ts", { statusName: "error" }),
  );

  assert.equal(report.terminalStatusDiff.equal, false);
  assert.deepEqual(report.terminalStatusDiff, { equal: false, a: "done", b: "error" });
  assert.equal(meetsParityBar(report), false);
});

test("similarity threshold controls the default parity bar", () => {
  const report = compareOutcomes(
    outcome("python", { replyText: "alpha beta gamma" }),
    outcome("rust_ts", { replyText: "omega sigma theta" }),
    { similarityThreshold: 0.5 },
  );

  assert.equal(report.replyDiff.equal, false);
  assert.ok((report.replyDiff.similarity ?? 1) < 0.5);
  assert.equal(meetsParityBar(report, { similarityThreshold: 0.5 }), false);
  assert.equal(meetsParityBar(report, { similarityThreshold: 0 }), true);
  assert.equal(meetsParityBar(report, { similarityThreshold: 0, requireExactReply: true }), false);
});

test("loadOutcomeFromOutDir reads status, reply, gate metadata, and hashes downloads", async () => {
  const outDir = await mkdtemp(join(tmpdir(), "parity-outcome-"));
  await mkdir(join(outDir, "downloads", "nested"), { recursive: true });
  await writeFile(join(outDir, "reply.md"), "loaded reply\n", { encoding: "utf8" });
  await writeFile(join(outDir, "downloads", "artifact.txt"), "download bytes", { encoding: "utf8" });
  await writeFile(join(outDir, "downloads", "nested", "extra.txt"), "nested bytes", { encoding: "utf8" });
  const status = statusPayload("done", outDir, {
    model: "GPT-5.5 Pro",
    verdict: "ok",
    claimed: "GPT-5.5 Pro claimed",
  });
  await writeFile(join(outDir, "status.json"), `${JSON.stringify(status, null, 2)}\n`, { encoding: "utf8" });

  const loaded = await loadOutcomeFromOutDir("python", outDir);

  assert.equal(loaded.engine, "python");
  assert.equal(loaded.status.status, "done");
  assert.equal(loaded.replyText, "loaded reply\n");
  assert.deepEqual(loaded.gate, { verdict: "ok", claimed: "GPT-5.5 Pro claimed" });
  assert.deepEqual(loaded.downloads, [
    { name: "artifact.txt", sha256: sha256("download bytes") },
    { name: "nested/extra.txt", sha256: sha256("nested bytes") },
  ]);
});

function outcome(
  engine: ChatGptEngineName,
  overrides: {
    statusName?: RunnerStatusName;
    replyText?: string;
    downloads?: DownloadFingerprint[];
    gate?: GateOutcome;
  } = {},
): EngineOutcome {
  const outDir = `/tmp/${engine}-out`;
  return {
    engine,
    status: statusPayload(overrides.statusName ?? "done", outDir),
    replyText: overrides.replyText ?? "stable reply",
    downloads: overrides.downloads ?? [],
    ...(overrides.gate === undefined ? {} : { gate: overrides.gate }),
  };
}

function statusPayload(
  status: RunnerStatusName,
  outDir: string,
  extra: Partial<RunnerStatus> & Record<string, unknown> = {},
): RunnerStatus {
  return {
    status,
    updated_at: "2026-06-19T03:56:00.000Z",
    out_dir: outDir,
    reply: join(outDir, "reply.md"),
    downloads: [],
    runner_pid: 1234,
    ...extra,
  };
}

function sha256(value: string): string {
  return createHash("sha256").update(value).digest("hex");
}
