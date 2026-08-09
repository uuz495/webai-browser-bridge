import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

test("automatic bridge and task-data operations require versioned privacy consent", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  assert.match(source, /const PRIVACY_CONSENT_VERSION = 1/);
  assert.match(source, /if \(enabled === true\) await requirePrivacyConsent\(\)/);
  assert.match(source, /consentGranted[\s\S]*PRIVACY_CONSENT_VERSION/);
  assert.match(source, /inspect-chatgpt-read-only[\s\S]*requirePrivacyConsent/);
  assert.match(source, /submit-authorized-pro-math-test[\s\S]*requirePrivacyConsent/);
  assert.match(source, /enroll-bridge-worker[\s\S]*requirePrivacyConsent/);
});

test("popup provides prominent consent and a reversible disable path", async () => {
  const html = await readFile(new URL("./popup.html", import.meta.url), "utf8");
  const js = await readFile(new URL("./popup.js", import.meta.url), "utf8");
  assert.match(html, /Local data consent/);
  assert.match(html, /I understand and consent to this local task data handling/);
  assert.match(html, /Revoke consent &amp; disable bridge/);
  assert.match(html, /PRIVACY\.md/);
  assert.match(js, /set-privacy-consent/);
  assert.match(js, /privacy-consent-status/);
  assert.match(js, /privacyGatedButtons/);
});
