import assert from "node:assert/strict";
import { mkdir, mkdtemp, rename, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { terminalSnapshot, waitForTerminal } from "../src/wait-terminal.ts";

async function writeJsonAtomic(path: string, value: unknown): Promise<void> {
  const temporary = `${path}.${process.pid}.tmp`;
  await writeFile(temporary, `${JSON.stringify(value)}\n`, "utf8");
  await rename(temporary, path);
}

function delay(ms: number): Promise<void> {
  return new Promise((resolveDelay) => setTimeout(resolveDelay, ms));
}

async function withTimeout<T>(promise: Promise<T>, timeoutMs: number): Promise<T> {
  let timer: NodeJS.Timeout | undefined;
  try {
    return await Promise.race([
      promise,
      new Promise<T>((_resolve, reject) => {
        timer = setTimeout(() => reject(new Error("filesystem event did not wake terminal watcher")), timeoutMs);
      }),
    ]);
  } finally {
    if (timer) clearTimeout(timer);
  }
}

test("terminal watcher wakes from a runner status filesystem event without waiting for watchdog", async () => {
  const outDir = await mkdtemp(join(tmpdir(), "webai-terminal-watch-runner-"));
  try {
    const startedAt = Date.now();
    const waiting = waitForTerminal(outDir, { watchdogMs: 60_000 });
    await delay(50);
    await writeFile(join(outDir, "reply.md"), "complete\n", "utf8");
    await writeJsonAtomic(join(outDir, "status.json"), { status: "done" });
    const result = await withTimeout(waiting, 2_000);
    assert.equal(result.source, "runner-status");
    assert.equal(result.status, "done");
    assert.ok(Date.now() - startedAt < 2_000);
  } finally {
    await rm(outDir, { recursive: true, force: true });
  }
});

test("successful helper summary waits for reply and then wakes on the reply event", async () => {
  const outDir = await mkdtemp(join(tmpdir(), "webai-terminal-watch-summary-"));
  try {
    let resolved = false;
    const waiting = waitForTerminal(outDir, { watchdogMs: 60_000 }).then((value) => {
      resolved = true;
      return value;
    });
    await writeJsonAtomic(join(outDir, "final-summary.json"), { status: "done" });
    await delay(100);
    assert.equal(resolved, false);
    await writeFile(join(outDir, "reply.md"), "complete\n", "utf8");
    const result = await waiting;
    assert.equal(result.source, "final-summary");
    assert.equal(result.status, "done");
  } finally {
    await rm(outDir, { recursive: true, force: true });
  }
});


test("Windows terminal watcher canonicalizes a junction before fs.watch", { skip: process.platform !== "win32" }, async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-terminal-watch-junction-"));
  const target = join(root, "target");
  const alias = join(root, "alias");
  try {
    await mkdir(target);
    await symlink(target, alias, "junction");
    const waiting = waitForTerminal(alias, { watchdogMs: 60_000 });
    await delay(50);
    await writeFile(join(target, "reply.md"), "complete\n", "utf8");
    await writeJsonAtomic(join(target, "status.json"), { status: "done" });
    const result = await withTimeout(waiting, 2_000);
    assert.equal(result.source, "runner-status");
    assert.equal(result.status, "done");
    assert.equal(result.out_dir, resolve(alias));
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("failed helper summary is terminal without a reply", async () => {
  const outDir = await mkdtemp(join(tmpdir(), "webai-terminal-watch-error-"));
  try {
    await writeJsonAtomic(join(outDir, "final-summary.json"), { status: "error" });
    assert.deepEqual(await terminalSnapshot(outDir), {
      source: "final-summary",
      status: "error",
      out_dir: outDir,
    });
    const result = await waitForTerminal(outDir, { watchdogMs: 60_000 });
    assert.equal(result.status, "error");
  } finally {
    await rm(outDir, { recursive: true, force: true });
  }
});
