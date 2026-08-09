import assert from "node:assert/strict";
import test from "node:test";
import {
  _any_candidate_matches,
  _picker_presence,
  compileModelRegex,
  ensurePrimaryModel,
  loadModelPolicy,
  normalizeModelCandidate,
  pillTextMatches,
  preferredEffortName,
  selectedPrimaryModelCandidates,
} from "../src/model.ts";

const policy = loadModelPolicy();
const modelRe = compileModelRegex();

test("model policy is version-agnostic and falls back from Extended to Standard", () => {
  assert.equal(policy.policy_name, "chatgpt-pro");
  assert.deepEqual(policy.effort_preference.map((effort) => effort.name), ["extended", "standard"]);
  assert.equal(preferredEffortName(["Standard"], policy), "standard");
  assert.equal(preferredEffortName(["Standard", "Extended"], policy), "extended");
  assert.equal(preferredEffortName(["Max"], policy), undefined);
  assert.equal(modelRe.test("GPT-5.6 Pro"), true);
  assert.equal(modelRe.test("GPT-6.2 Pro Standard"), true);
  assert.equal(modelRe.test("Pro Standard"), true);
  assert.equal(modelRe.test("Extended Pro"), true);
  assert.equal(modelRe.test("GPT-5.6"), false);
});

test("Thinking max profile prefers the highest available effort", () => {
  const thinking = loadModelPolicy(undefined, "chatgpt-thinking-max");
  const thinkingRe = compileModelRegex(undefined, thinking);
  assert.deepEqual(
    thinking.effort_preference.map((effort) => effort.name),
    ["xhigh", "heavy", "extended", "standard"],
  );
  assert.equal(preferredEffortName(["Standard", "Heavy"], thinking), "heavy");
  assert.equal(preferredEffortName(["Heavy", "Extra High"], thinking), "xhigh");
  assert.equal(thinkingRe.test("GPT-5.6 Thinking"), true);
  assert.equal(thinkingRe.test("Thinking 5.6 Heavy"), true);
  assert.equal(thinkingRe.test("GPT-5.6 Pro"), false);
});

test("_picker_presence returns match when one picker line contains the full target label", () => {
  assert.equal(_picker_presence("GPT-5.6 Pro Extended\nGPT-5 mini", modelRe), "match");
  assert.equal(_picker_presence("GPT-5.5 Pro Extended\nGPT-5 mini", modelRe), "match");
  assert.equal(_picker_presence("Extended Pro\nGPT-5 mini", modelRe), "match");
});

test("_picker_presence accepts a standalone Pro tier row", () => {
  assert.equal(_picker_presence("GPT-5.6\nPro\nStandard", modelRe), "match");
  assert.equal(_picker_presence("GPT-5.5\nPro\nInstant\nThinking\nExtended", modelRe), "match");
  assert.equal(_picker_presence("GPT-5.5 Pro\nInstant\nExtended", modelRe), "match");
});

test("_picker_presence returns absent when neither a full match nor exact Pro row is present", () => {
  assert.equal(_picker_presence("GPT-5 mini\nExtended\nThinking", modelRe), "absent");
});

test("_any_candidate_matches accepts a standalone Pro label without combining non-Pro lines", () => {
  assert.equal(_any_candidate_matches(["GPT-5.6 Pro Extended"], modelRe), true);
  assert.equal(_any_candidate_matches(["GPT-5.5 Pro Extended"], modelRe), true);
  assert.equal(_any_candidate_matches(["Extended Pro"], modelRe), true);
  assert.equal(_any_candidate_matches(["GPT-5.6\nPro"], modelRe), true);
  assert.equal(_any_candidate_matches(["GPT-5.6", "Pro"], modelRe), true);
  assert.equal(_any_candidate_matches(["GPT-5.6\nStandard"], modelRe), false);
});

test("pillTextMatches applies the same single-line rule as candidate matching", () => {
  assert.equal(pillTextMatches("GPT-5.6 Pro Extended", modelRe), true);
  assert.equal(pillTextMatches("GPT-5.5 Pro Extended", modelRe), true);
  assert.equal(pillTextMatches("GPT-5.6\nPro", modelRe), true);
  assert.equal(pillTextMatches("GPT-5.6\nStandard", modelRe), false);
});

test("normalizeModelCandidate preserves line boundaries while normalizing layout whitespace", () => {
  assert.equal(normalizeModelCandidate("  GPT-5.5\u00a0Pro   Extended  "), "GPT-5.5 Pro Extended");
  assert.equal(normalizeModelCandidate("  Pro  \n   Extended  "), "Pro\nExtended");
});

test("Atlas mini verifies the page-level Pro selector instead of the composer effort pill", async () => {
  const item = {
    isVisible: async () => true,
    innerText: async () => "ChatGPT 5.6 Pro",
    getAttribute: async (name: string) => name === "aria-label"
      ? "Model selector, current model is 5.6 Pro"
      : null,
  };
  const page = {
    locator: (selector: string) => {
      assert.equal(selector, "button[data-testid='model-switcher-dropdown-button']");
      return {
        count: async () => 1,
        nth: () => item,
      };
    },
  };

  assert.deepEqual(await selectedPrimaryModelCandidates(page), [
    "ChatGPT 5.6 Pro",
    "Model selector, current model is 5.6 Pro",
  ]);
});

test("Atlas mini switches a non-Pro page model through the primary picker", async () => {
  let selectedPro = false;
  let menuOpen = false;
  const primaryItem = {
    isVisible: async () => true,
    innerText: async () => selectedPro ? "ChatGPT 5.6 Pro" : "ChatGPT 5.6 Thinking",
    getAttribute: async (name: string) => name === "aria-label"
      ? `Model selector, current model is 5.6 ${selectedPro ? "Pro" : "Thinking"}`
      : null,
  };
  const primaryButton = {
    ...primaryItem,
    count: async () => 1,
    click: async () => {
      menuOpen = true;
    },
    evaluate: async () => {
      menuOpen = true;
    },
    dispatchEvent: async () => undefined,
  };
  const proItem = {
    isVisible: async () => menuOpen,
    click: async () => {
      selectedPro = true;
      menuOpen = false;
    },
    evaluate: async () => undefined,
    dispatchEvent: async () => undefined,
  };
  const emptyItems = { count: async () => 0, nth: () => proItem };
  const menu = {
    isVisible: async () => menuOpen,
    innerText: async () => "Latest\nPro\n5.6\nThinking\n5.6",
    locator: (selector: string) => selector.includes("menuitemradio")
      ? { count: async () => 1, nth: () => proItem }
      : emptyItems,
  };
  const page = {
    locator: (selector: string) => {
      if (selector === "button[data-testid='model-switcher-dropdown-button']") {
        return {
          count: async () => 1,
          nth: () => primaryItem,
          first: () => primaryButton,
        };
      }
      if (selector === "[role='menu']") {
        return { count: async () => menuOpen ? 1 : 0, nth: () => menu };
      }
      return { count: async () => 0, nth: () => menu };
    },
    keyboard: { press: async () => undefined },
    waitForTimeout: async () => undefined,
  };

  const selected = await ensurePrimaryModel(page, undefined, { profile: "chatgpt-pro" });

  assert.equal(selectedPro, true);
  assert.match(selected, /ChatGPT 5\.6 Pro/);
});
