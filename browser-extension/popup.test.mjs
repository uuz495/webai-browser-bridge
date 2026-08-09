import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

test("profile-bound reload remains fail-closed but operational steps cannot block runtime reload", async () => {
  const source = await readFile(new URL("./popup.js", import.meta.url), "utf8");
  const reloadStart = source.indexOf('if (popupQuery.get("webai-reload") === "1")');
  const reloadEnd = source.indexOf("const runButton", reloadStart);
  const body = source.slice(reloadStart, reloadEnd);

  assert.match(body, /belongs to a different Chrome profile/);
  assert.match(body, /const boundedReloadStep =/);
  assert.match(body, /reload-step-timeout/);
  assert.match(body, /Promise\.allSettled/);
  assert.match(body, /reloadWarnings\.push/);
  assert.match(body, /popupQuery\.get\("probe-pro"\) === "1"/);
  assert.match(body, /avoidUntilMs: Date\.now\(\)/);
  assert.match(body, /probeTaskId: ""/);
  assert.match(body, /probeLeaseUntilMs: 0/);
  assert.match(body, /chrome\.runtime\.reload\(\)/);
  assert.ok(body.indexOf("belongs to a different Chrome profile") < body.indexOf("chrome.runtime.reload()"));
});
