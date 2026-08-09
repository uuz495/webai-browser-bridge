import assert from "node:assert/strict";
import { createRequire } from "node:module";
import test from "node:test";

const require = createRequire(import.meta.url);
const interruptions = require("./chatgpt-ui-interruptions.js");

function element({ text = "", role = "", visible = true, rect = { left: 10, top: 20, width: 80, height: 32 } } = {}) {
  return {
    innerText: text,
    textContent: text,
    parentElement: null,
    childrenForProbe: [],
    closestResult: null,
    getAttribute(name) {
      if (name === "role") return role || null;
      return null;
    },
    getBoundingClientRect() {
      return visible ? rect : { left: 0, top: 0, width: 0, height: 0 };
    },
    querySelectorAll() {
      return this.childrenForProbe;
    },
    closest() {
      return this.closestResult;
    }
  };
}

function withFixture({ title = "Too many requests", action = "Got it", actionVisible = true }, run) {
  const titleNode = element({ text: title });
  const notice = element({ text: `${title}\nPlease try again later.\n${action}`, role: "dialog" });
  notice.childrenForProbe = [titleNode];
  const button = element({ text: action, visible: actionVisible });
  button.closestResult = notice;
  button.parentElement = notice;
  const previousDocument = globalThis.document;
  const previousStyle = globalThis.getComputedStyle;
  globalThis.document = {
    body: element({ text: "body" }),
    querySelectorAll(selector) {
      return selector === 'button, [role="button"]' ? [button] : [];
    }
  };
  globalThis.getComputedStyle = () => ({ display: "block", visibility: "visible" });
  try {
    return run({ notice, button });
  } finally {
    globalThis.document = previousDocument;
    globalThis.getComputedStyle = previousStyle;
  }
}

test("exact Too many requests notice with visible Got it is dismissible", () => {
  withFixture({}, () => {
    const result = interruptions.probeTooManyRequestsInterruption();
    assert.equal(result?.kind, "too-many-requests");
    assert.equal(result?.dismissible, true);
    assert.equal(result?.actionLabel, "Got it");
    assert.deepEqual(result?.point, { x: 50, y: 36 });
  });
});

test("generated page probe preserves the same exact classification", () => {
  withFixture({}, () => {
    const result = Function(`return ${interruptions.PROBE_EXPRESSION};`)();
    assert.equal(result?.kind, "too-many-requests");
    assert.match(result?.message ?? "", /^Too many requests/);
  });
});

test("similar throttling text without exact title is not the dismissible UI", () => {
  withFixture({ title: "Temporarily limited" }, () => {
    assert.equal(interruptions.probeTooManyRequestsInterruption(), null);
  });
});

test("Too many requests without Got it is not the dismissible UI", () => {
  withFixture({ action: "Retry" }, () => {
    assert.equal(interruptions.probeTooManyRequestsInterruption(), null);
  });
});

test("hidden Got it does not satisfy the dismissible UI boundary", () => {
  withFixture({ actionVisible: false }, () => {
    assert.equal(interruptions.probeTooManyRequestsInterruption(), null);
  });
});
