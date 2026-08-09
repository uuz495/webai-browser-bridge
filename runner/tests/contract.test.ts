import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, readFile, stat } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import {
  appendWarning,
  beginWorkflowAttempt,
  cleanPriorRunArtifacts,
  runnerStartReport,
  writeOpenedTab,
  writeReply,
  writeStatus,
} from "../src/contract.ts";

test("a typed daemon retry resumes FailedSafe through Recovering", async () => {
  const outDir = await mkdtemp(join(tmpdir(), "webai-runner-recovery-"));
  await beginWorkflowAttempt(outDir, { attempt: 1 });
  await writeStatus(outDir, "error", { error_kind: "extension-detached" });
  await beginWorkflowAttempt(outDir, { attempt: 2 });

  const state = JSON.parse(await readFile(join(outDir, "workflow-state.json"), "utf8"));
  assert.equal(state.phase, "Preparing");
  const events = (await readFile(join(outDir, "workflow-events.jsonl"), "utf8"))
    .trim()
    .split(/\r?\n/u)
    .map((line) => JSON.parse(line));
  assert.deepEqual(events.map((event) => event.phase), [
    "Accepted",
    "Preparing",
    "FailedSafe",
    "Recovering",
    "Preparing",
  ]);
});

test("status.json and start report shapes match the Rust polling contract", async () => {
  const outDir = await mkdtemp(join(tmpdir(), "webai-runner-contract-"));
  const status = await writeStatus(outDir, "running", { model: "GPT-5.5 Pro", answer_chars: 12 });
  assert.equal(status.status, "running");
  assert.equal(status.out_dir, outDir);
  assert.equal(status.reply, join(outDir, "reply.md"));
  assert.deepEqual(status.downloads, []);
  assert.equal(typeof status.runner_pid, "number");
  assert.equal(status.model, "GPT-5.5 Pro");
  assert.equal(status.answer_chars, 12);

  const raw = JSON.parse(await readFile(join(outDir, "status.json"), { encoding: "utf8" }));
  assert.deepEqual(raw, status);
  assert.deepEqual(runnerStartReport(1234, outDir), {
    pid: 1234,
    out_dir: outDir,
    status: join(outDir, "status.json"),
  });
});

test("reply, opened-tab, warnings, and fresh-run cleanup use durable files only", async () => {
  const outDir = await mkdtemp(join(tmpdir(), "webai-runner-contract-"));
  await writeReply(outDir, "answer text");
  await writeOpenedTab(outDir, {
    id: "target-1",
    ckpt_nonce: "nonce",
    owner_session_id: "owner",
    cdp_port: 9222,
    keep_open: false,
    close_delay_seconds: 3600,
    run_dir: outDir,
    target_url: "https://chatgpt.com/#ckpt=nonce",
    created_at: "2026-06-19T02:06:00.000Z",
  });
  await appendWarning(outDir, "kind", "message");

  assert.equal((await readFile(join(outDir, "reply.md"), { encoding: "utf8" })), "answer text");
  const opened = JSON.parse(await readFile(join(outDir, "opened-tab.json"), { encoding: "utf8" }));
  assert.equal(opened.ckpt_nonce, "nonce");
  const warning = (await readFile(join(outDir, "warnings.jsonl"), { encoding: "utf8" })).trim();
  assert.match(warning, /"kind":"kind"/);
  assert.match(warning, /"ts":"/);

  await cleanPriorRunArtifacts(outDir);
  await assert.rejects(() => stat(join(outDir, "reply.md")), /ENOENT/);
  await assert.rejects(() => stat(join(outDir, "opened-tab.json")), /ENOENT/);
});
