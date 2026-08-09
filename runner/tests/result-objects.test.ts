import assert from "node:assert/strict";
import { mkdtemp, mkdir, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { createHash } from "node:crypto";
import { describeResultObjects } from "../src/result-objects.ts";

test("result objects are task-local, hashed, typed, and assistant-turn bound", async () => {
  const root = await mkdtemp(join(tmpdir(), "webai-result-object-"));
  try {
    const downloads = join(root, "downloads");
    await mkdir(downloads);
    const path = join(downloads, "autopilot-response.zip");
    const body = Buffer.from("PK\u0003\u0004typed bundle", "utf8");
    await writeFile(path, body);
    const objects = await describeResultObjects(root, [path], "conversation-turn-42");
    const canonicalPath = await realpath(path);
    assert.deepEqual(objects, [{
      filename: "autopilot-response.zip",
      media_type: "application/zip",
      size_bytes: body.length,
      sha256: createHash("sha256").update(body).digest("hex"),
      assistant_turn_id: "conversation-turn-42",
      path: canonicalPath,
    }]);

    const outside = join(root, "outside.zip");
    await writeFile(outside, body);
    await assert.rejects(
      describeResultObjects(root, [outside], "conversation-turn-42"),
      /outside the task downloads directory/,
    );
    await assert.rejects(
      describeResultObjects(root, [path], undefined),
      /assistant-turn binding/,
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
