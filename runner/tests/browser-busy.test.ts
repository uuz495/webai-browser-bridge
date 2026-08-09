import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import process from "node:process";
import { sanitizeBusyMarkerName, startBusyMarker } from "../src/browser-busy.ts";

function withBusyDir<T>(dir: string, fn: () => T): T {
  const previous = process.env.WEBAI_BROWSER_BUSY_DIR;
  process.env.WEBAI_BROWSER_BUSY_DIR = dir;
  try {
    return fn();
  } finally {
    if (previous === undefined) delete process.env.WEBAI_BROWSER_BUSY_DIR;
    else process.env.WEBAI_BROWSER_BUSY_DIR = previous;
  }
}

test("startBusyMarker creates and removes a marker in WEBAI_BROWSER_BUSY_DIR", () => {
  const dir = mkdtempSync(join(tmpdir(), "browser-busy-"));
  try {
    withBusyDir(dir, () => {
      const marker = startBusyMarker("checkpoint");
      assert.equal(existsSync(marker.path), true);
      marker.stop();
      assert.equal(existsSync(marker.path), false);
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("busy marker names are sanitized with automation fallback", () => {
  assert.equal(sanitizeBusyMarkerName(" ../messy name//!... "), "messy-name");
  assert.equal(sanitizeBusyMarkerName("...---..."), "automation");
  assert.equal(sanitizeBusyMarkerName(""), "automation");

  const dir = mkdtempSync(join(tmpdir(), "browser-busy-"));
  try {
    withBusyDir(dir, () => {
      const marker = startBusyMarker(" ../messy name//!... ");
      assert.match(marker.path, /messy-name-\d+-\d+-[a-f0-9]+$/);
      assert.equal(existsSync(marker.path), true);
      marker.stop();
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("concurrent owners with the same logical name remove only their own marker", () => {
  const dir = mkdtempSync(join(tmpdir(), "browser-busy-"));
  try {
    withBusyDir(dir, () => {
      const first = startBusyMarker("checkpoint");
      const second = startBusyMarker("checkpoint");
      assert.notEqual(first.path, second.path);
      assert.equal(existsSync(first.path), true);
      assert.equal(existsSync(second.path), true);

      first.stop();
      assert.equal(existsSync(first.path), false);
      assert.equal(existsSync(second.path), true);

      second.stop();
      assert.equal(existsSync(second.path), false);
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("busy marker operations are best-effort", () => {
  const dir = mkdtempSync(join(tmpdir(), "browser-busy-"));
  const notADirectory = join(dir, "not-a-directory");
  writeFileSync(notADirectory, "plain file", { encoding: "utf8" });
  try {
    withBusyDir(notADirectory, () => {
      assert.doesNotThrow(() => {
        const marker = startBusyMarker("checkpoint");
        marker.stop();
        marker.stop();
      });
      assert.equal(readFileSync(notADirectory, { encoding: "utf8" }), "plain file");
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
