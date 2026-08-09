import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { classifyDownload, verifyDownload, type GateSpawn } from "../src/gate.ts";

test("native gate subprocesses stay hidden on Windows while retaining pipe stdio", async () => {
  const source = await readFile(new URL("../src/gate.ts", import.meta.url), "utf8");
  assert.match(source, /stdio:\s*\["pipe", "pipe", "pipe"\]/);
  assert.match(source, /windowsHide:\s*process\.platform === "win32"/);
});

interface GateCall {
  command: string;
  args: readonly string[];
  input: string;
}

interface GateReply {
  stdout?: string;
  stderr?: string;
  code?: number;
  error?: Error;
}

function fakeSpawn(handler: (call: GateCall) => GateReply): { spawn: GateSpawn; calls: GateCall[] } {
  const calls: GateCall[] = [];
  const spawn: GateSpawn = (command, args) => {
    const child = new EventEmitter() as any;
    child.stdout = new EventEmitter();
    child.stderr = new EventEmitter();
    let input = "";
    child.stdin = {
      write(chunk: string): void {
        input += chunk;
      },
      end(): void {
        queueMicrotask(() => {
          const call = { command, args, input };
          calls.push(call);
          let reply: GateReply;
          try {
            reply = handler(call);
          } catch (err) {
            child.stderr.emit("data", err instanceof Error ? err.message : String(err));
            child.emit("close", 1, null);
            return;
          }
          if (reply.stderr) child.stderr.emit("data", reply.stderr);
          if (reply.error) {
            child.emit("error", reply.error);
            return;
          }
          if (reply.stdout) child.stdout.emit("data", reply.stdout);
          child.emit("close", reply.code ?? 0, null);
        });
      },
    };
    child.kill = () => undefined;
    return child;
  };
  return { spawn, calls };
}

test("verifyDownload shells to webai-gate verify-download with reply_text and parses entries", async () => {
  const sha = "a".repeat(64);
  const replyText = "```text\nDOWNLOAD-MANIFEST\n" + sha + "  artifact.zip\nEND-DOWNLOAD-MANIFEST\n```";
  const { spawn, calls } = fakeSpawn((call) => {
    assert.equal(call.command, "/bin/webai-gate");
    assert.deepEqual(call.args, ["verify-download"]);
    assert.deepEqual(JSON.parse(call.input), { reply_text: replyText });
    return { stdout: JSON.stringify({ entries: [{ sha256: sha.toUpperCase(), path: "artifact.zip", name: "artifact.zip" }] }) };
  });

  const entries = await verifyDownload(replyText, { gateBin: "/bin/webai-gate", spawn });

  assert.equal(calls.length, 1);
  assert.deepEqual(entries, [{ sha256: sha, path: "artifact.zip", name: "artifact.zip" }]);
});

test("classifyDownload shells to verify-download with expected/actual and parses keep/mismatch/missing", async () => {
  const expected = "b".repeat(64);
  const actual = "c".repeat(64);
  const { spawn, calls } = fakeSpawn((call) => {
    assert.deepEqual(call.args, ["verify-download"]);
    assert.deepEqual(JSON.parse(call.input), { expected, actual });
    return { stdout: JSON.stringify({ verdict: "mismatch" }) };
  });

  assert.equal(await classifyDownload(expected, actual, { gateBin: "gate", spawn }), "mismatch");
  assert.equal(calls.length, 1);
});

test("classifyDownload passes null actual through for missing verdict", async () => {
  const expected = "d".repeat(64);
  const { spawn } = fakeSpawn((call) => {
    assert.deepEqual(JSON.parse(call.input), { expected, actual: null });
    return { stdout: JSON.stringify({ verdict: "missing" }) };
  });

  assert.equal(await classifyDownload(expected, null, { spawn }), "missing");
});

test("verifyDownload and classifyDownload fail closed on gate errors or garbage JSON", async () => {
  const nonzero = fakeSpawn(() => ({ code: 2, stderr: "bad input" })).spawn;
  await assert.rejects(() => verifyDownload("reply", { spawn: nonzero }), /webai-gate|gate-error/);

  const garbage = fakeSpawn(() => ({ stdout: "not-json" })).spawn;
  await assert.rejects(() => classifyDownload("e".repeat(64), "e".repeat(64), { spawn: garbage }), /webai-gate|gate-error/);

  const invalidVerdict = fakeSpawn(() => ({ stdout: JSON.stringify({ verdict: "accept" }) })).spawn;
  await assert.rejects(() => classifyDownload("f".repeat(64), "f".repeat(64), { spawn: invalidVerdict }), /invalid verdict/);
});
