import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { isSameEntrypointFile } from "../src/cli.ts";

test("runner CLI recognizes an entrypoint reached through the active runtime symlink", () => {
  const root = mkdtempSync(join(tmpdir(), "webai-runner-entrypoint-"));
  try {
    const versioned = join(root, "runner-versioned");
    const source = join(versioned, "src");
    const active = join(root, "runner");
    const realCli = join(source, "cli.ts");
    mkdirSync(source, { recursive: true });
    writeFileSync(realCli, "// fixture\n", "utf8");
    symlinkSync(versioned, active, process.platform === "win32" ? "junction" : "dir");

    assert.equal(isSameEntrypointFile(join(active, "src", "cli.ts"), realCli), true);
    assert.equal(isSameEntrypointFile(realCli, realCli), true);
    assert.equal(isSameEntrypointFile(join(root, "missing.ts"), realCli), false);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
