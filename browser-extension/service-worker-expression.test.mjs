import assert from "node:assert/strict";
import test from "node:test";
import { readFile } from "node:fs/promises";


test("tool-call-only continuation is classified only after generation stops", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("function toolContinuationOnlyTurn");
  const end = source.indexOf("function preferPersistedAssistantAnswer", start);
  assert.notEqual(start, -1);
  assert.notEqual(end, -1);
  const helper = new Function(`${source.slice(start, end)}; return toolContinuationOnlyTurn;`)();
  const stalled = {
    generating: false,
    assistantCount: 0,
    lastAssistantTurnId: null,
    turnDebug: [
      { testid: "conversation-turn-1", assistants: 0, textStart: "Example App Conversation Creation Gate real smoke", textEnd: "transport binding" },
      { testid: "conversation-turn-2", assistants: 0, buttons: 5, textStart: "Inspecting Gate Directory Contents\nCalled tool\nCalled tool", textEnd: "Inspecting Gate Directory Contents\nCalled tool\nCalled tool" }
    ]
  };
  assert.equal(helper(stalled, "conversation-turn-1"), true);
  assert.equal(helper({ ...stalled, generating: true }, "conversation-turn-1"), false);
  assert.equal(helper({ ...stalled, assistantCount: 1, lastAssistantTurnId: "conversation-turn-2" }, "conversation-turn-1"), false);
  assert.equal(helper({ ...stalled, turnDebug: [stalled.turnDebug[0], { ...stalled.turnDebug[1], assistants: 1 }] }, "conversation-turn-1"), false);
  assert.equal(helper({ ...stalled, turnDebug: [stalled.turnDebug[0], { ...stalled.turnDebug[1], textStart: "Thinking", textEnd: "Thinking" }] }, "conversation-turn-1"), false);
  assert.equal(helper(stalled, "conversation-turn-999"), false);
});

test("tool continuation stalls fail post-submit after bounded read-only recovery", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const resumeStart = source.indexOf("async function resumeSubmittedAutomaticTask");
  const resumeEnd = source.indexOf("async function executeAutomaticTask(task)", resumeStart);
  const executeStart = resumeEnd;
  const executeEnd = source.indexOf("async function executeAutomaticTaskWithModelFallback", executeStart);
  assert.notEqual(resumeStart, -1);
  assert.notEqual(resumeEnd, -1);
  assert.notEqual(executeEnd, -1);
  const resumed = source.slice(resumeStart, resumeEnd);
  const execute = source.slice(executeStart, executeEnd);
  assert.match(resumed, /toolContinuationOnlyTurn\(state, expectedUserTurnId\)/);
  assert.match(resumed, /toolContinuationReloads >= COMPLETED_ANSWER_RECOVERY_MAX_RELOADS/);
  assert.match(resumed, /reloadConversationAnswerState\(/);
  assert.match(resumed, /"tool-continuation-stalled"/);
  assert.match(execute, /hiddenAnswerReloads >= COMPLETED_ANSWER_RECOVERY_MAX_RELOADS/);
  assert.match(execute, /toolContinuationOnlyTurn\(answerState, submittedUserTurnId\)/);
  assert.match(execute, /"tool-continuation-stalled"/);
  assert.doesNotMatch(resumed, /submitPrompt\(/);
});


test("persisted short tool-call answers ignore bounded activity and tool chrome", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("function persistedAssistantTurnTextMatches");
  const end = source.indexOf("function findConversationTaskTurn", start);
  assert.notEqual(start, -1);
  assert.notEqual(end, -1);
  const helper = new Function(`function normalizeConversationVerificationText(value) { return String(value ?? "").replace(/\`/g, "").replace(/(?:\\s*Show more\\s*)+$/i, "").replace(/[\\u200b\\u2060\\ufeff]/g, " " ).trim().replace(/\\s+/g, " " ); }\nfunction persistedConversationTextMatches(){ return false; }\nfunction persistedGeneratedArtifactAnswer(){ return undefined; }\n${source.slice(start, end)}; return persistedAssistantTurnTextMatches;`)();
  const expected = `{"input_bytes":null,"input_sha256":null,"checks_agree":null,"computed_sum":null,"expected_sum_matches":null,"extension_version":null,"decision":"ERROR"}`;
  const actual = `Worked for 1m 41s\nCalled tool\nCalled tool\n\n{ "input_bytes": null, "input_sha256": null, "checks_agree": null, "computed_sum": null, "expected_sum_matches": null, "extension_version": null, "decision": "ERROR" }`;
  assert.equal(helper(actual, expected), true);
  assert.equal(helper(actual, expected.replace("ERROR", "PASS")), false);
});

test("persisted canonical assistant text replaces only a shorter stale answer", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("function preferPersistedAssistantAnswer");
  const end = source.indexOf("function normalizeConversationVerificationText", start);
  assert.notEqual(start, -1);
  const helper = new Function(`${source.slice(start, end)}; return preferPersistedAssistantAnswer;`)();
  const full = '<webai-task-decision>{"decision":"complete","summary":"done"}</webai-task-decision>';
  assert.equal(helper("<webai", { assistant: { text: full } }), full);
  assert.equal(helper(full, { assistant: { text: "short" } }), full);
  assert.equal(helper(full, undefined), full);
});

test("service worker source parses as JavaScript", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  assert.doesNotThrow(() => new Function(source));
});

test("idle automatic bridge uses a Chrome alarm wakeup", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const manifest = JSON.parse(await readFile(new URL("./manifest.json", import.meta.url), "utf8"));
  assert.ok(manifest.permissions.includes("alarms"));
  assert.match(source, /chrome\.alarms\.create\(AUTOMATIC_BRIDGE_ALARM, \{ periodInMinutes: 0\.5 \}\)/);
  assert.match(source, /chrome\.alarms\.onAlarm\.addListener/);
  assert.match(source, /restoreAutomaticBridge\(\)\.then\(automaticBridgeTick\)/);
  assert.match(source, /chrome\.alarms\.clear\(AUTOMATIC_BRIDGE_ALARM\)/);
  assert.match(source, /await automaticBridgeTick\(\);/);
});

test("bridge state transitions are persisted without awaiting a separate heartbeat", async () => {
  const source = (await readFile(new URL("./service-worker.js", import.meta.url), "utf8")).replace(/\r\n/g, "\n");
  const callbackStart = source.indexOf("onStateChange: (state) => {");
  const callbackEnd = source.indexOf("\n    }\n  });", callbackStart);
  assert.notEqual(callbackStart, -1);
  assert.notEqual(callbackEnd, -1);
  const callback = source.slice(callbackStart, callbackEnd);
  assert.match(callback, /if \(automaticBridgeEnabled\) void persistAutomaticBridgeStatus\(\);/);

  const enableStart = source.indexOf("async function setAutomaticBridge(enabled)");
  const enableEnd = source.indexOf("async function setAutomaticBridgeConcurrency", enableStart);
  assert.notEqual(enableStart, -1);
  assert.notEqual(enableEnd, -1);
  const enable = source.slice(enableStart, enableEnd);
  assert.match(enable, /await automaticBridgeTick\(\);/);
  assert.doesNotMatch(enable, /waitForBridgeHeartbeat/);
});

test("bridge polls identify active claims so free slots can receive distinct pending tasks", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("function ensureBridgePool()");
  const end = source.indexOf("async function automaticBridgeTick()", start);
  assert.notEqual(start, -1);
  assert.notEqual(end, -1);
  const body = source.slice(start, end);
  assert.match(body, /const activeTaskIds = ensureBridgePool\(\)\.snapshot\(\)\.activeTaskIds;/);
  assert.match(
    body,
    /nativeBridgeRequest\("poll-extension-task", \{ activeTaskIds \}\)/
  );
});

test("a persisted Default worker cannot restore bridge liveness after a browser restart", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function restoreAutomaticBridge()");
  const end = source.indexOf("chrome.runtime.onStartup.addListener", start);
  assert.notEqual(start, -1);
  assert.notEqual(end, -1);
  const restore = source.slice(start, end);
  assert.match(restore, /"bridgeProfileDirectory"/);
  assert.match(restore, /storedProfile\.toLowerCase\(\) !== "default"/);
  assert.match(restore, /stored\.automaticBridgeEnabled === true/);
  assert.match(restore, /await setAutomaticBridge\(true\);/);
});

test("generated model-menu scan expression is valid JavaScript", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function selectTaskModel");
  assert.notEqual(functionStart, -1);
  const marker = "const selected = await evaluate(target, `";
  const start = source.indexOf(marker, functionStart);
  assert.notEqual(start, -1);
  const bodyStart = start + marker.length;
  const bodyEnd = source.indexOf("`);", bodyStart);
  assert.notEqual(bodyEnd, -1);

  const policy = {
    wanted: "thinking",
    currentPatterns: ["^Extra High$"],
    optionPatterns: ["^Extra High$", "^High$"],
    gatewayPatterns: ["^Chat$"],
    controlPatterns: ["^Extra High$"]
  };
  const expression = source
    .slice(bodyStart, bodyEnd)
    .replace("${JSON.stringify(policy)}", JSON.stringify(policy))
    .replace("${JSON.stringify(open.point)}", JSON.stringify({ x: 100, y: 200 }));

  assert.doesNotThrow(() => new Function(`return ${expression};`));
});

test("model selection excludes Chat/Work and temporary-chat controls", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function selectTaskModel");
  const functionEnd = source.indexOf("function rememberActiveTaskTab", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /entry\.matches\('\[role="radio"\]'\)/);
  assert.match(body, /Select chat surface/);
  assert.match(body, /temporary chat/);
  assert.match(body, /history-item\|sidebar/);
  assert.match(body, /conversation options\|chat history/);
  assert.match(body, /entry\.closest\('nav, aside,/);
  assert.match(body, /const safeModelControl = \(entry\) =>/);
  assert.match(body, /\]\)\.filter\(safeModelControl\)/);
  assert.match(body, /if \(!safeModelControl\(entry\)\) return false/);
  assert.match(body, /new Set\(\[\.\.\.composerControls, \.\.\.primaryControls, \.\.\.fallbackControls\]\)/);
  assert.doesNotMatch(body, /\.sort\(\(left, right\) => distanceFromComposer/);
  assert.match(body, /gateway:\$\{selected\.selectedText\}:menu=/);
});

test("compact model tiers retain the exact child label when their clickable ancestor aggregates the menu", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function selectTaskModel");
  const functionEnd = source.indexOf("function rememberActiveTaskTab", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /const labeledItems = exactEntries\.map\(\(label\) => \(\{/);
  assert.match(body, /text: \(label\.textContent \?\? ''\)\.trim\(\)\.replace/);
  assert.match(body, /const ranked = labeledItems\.map\(\(candidate\) =>/);
  assert.match(body, /const gatewayCandidate = labeledItems\.find/);
  assert.match(body, /selectedText: direct\?\.text \?\? gatewayCandidate\?\.text/);
  assert.doesNotMatch(body, /const ranked = items\.map\(\(entry\) =>/);
});

test("trusted clicks establish pointer hover before press and release", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function dispatchTrustedClick");
  const functionEnd = source.indexOf("const TASK_SURFACE_STATE_PROBE", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.ok(body.indexOf('type: "mouseMoved"') < body.indexOf('type: "mousePressed"'));
  assert.ok(body.indexOf('type: "mousePressed"') < body.indexOf('type: "mouseReleased"'));
});

test("Sol Power helper never accepts a bare Pro control", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function inspectWorkSolPower");
  const end = source.indexOf("async function readSelectedTaskModel", start);
  const body = source.slice(start, end);
  assert.match(body, /workSolPowerState/);
  assert.match(body, /const entry = controls\.find\(\(candidate\) => \/Sol\/i/);
  assert.doesNotMatch(body, /Sol\|\^Pro\$/i);
});

test("automatic XHigh path disables Sol Power compatibility", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const executeStart = source.indexOf("async function executeAutomaticTask");
  const executeEnd = source.indexOf("async function runAutomaticTask", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.match(executeBody, /selectTaskModel\(target, task\.modelProfile, \{ allowWorkSol: false \}\)/);
  const readStart = source.indexOf("async function readSelectedTaskModel");
  const readEnd = source.indexOf("async function waitForSelectedTaskModel", readStart);
  const readBody = source.slice(readStart, readEnd);
  assert.doesNotMatch(readBody, /inspectWorkSolPower/);
});

test("selected compact Sol Extra High controls are normalized inside the generated page expression", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function readSelectedTaskModel");
  const end = source.indexOf("async function waitForSelectedTaskModel", start);
  assert.notEqual(start, -1);
  assert.notEqual(end, -1);
  const body = source.slice(start, end);
  assert.match(body, /const normalizeModelText =/);
  assert.match(body, /Sol\(\?=Extra High/);
  assert.match(body, /controls\.map\(\(control\) => normalizeModelText\(control\.textContent\)\)/);
});

test("generated Chat/Work surface expression is valid JavaScript", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const marker = "const TASK_SURFACE_STATE_PROBE = `";
  const start = source.indexOf(marker);
  assert.notEqual(start, -1);
  const bodyStart = start + marker.length;
  const bodyEnd = source.indexOf("`;", bodyStart);
  assert.notEqual(bodyEnd, -1);
  const expression = source.slice(bodyStart, bodyEnd);
  assert.doesNotThrow(() => new Function(`return ${expression};`));
});

test("automatic research stays on Chat and connector failures fail closed", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function executeAutomaticTask");
  const functionEnd = source.indexOf("async function runAutomaticTask", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /const taskSurface = "chat";/);
  assert.doesNotMatch(body, /taskSurface = "work"/);
  assert.doesNotMatch(body, /error\?\.kind !== "connector-unavailable"/);
  assert.equal(body.match(/activateTaskConnectors\(target, task, selectedSurfaceState\)/g)?.length, 1);
  assert.equal(body.match(/selectTaskModel\(target, task\.modelProfile, \{ allowWorkSol: false \}\)/g)?.length, 1);
  assert.equal(body.match(/selectTaskSurfaceWhenReady\(target, taskSurface\)/g)?.length, 2);
  assert.doesNotMatch(body, /const selectedSurfaceState = await taskSurfaceState\(target\)/);
  assert.match(body, /surface-route-mismatch/);
});

test("literal Example App prefix stays in prompt text and does not request App activation", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("function requestedTaskConnectors");
  const end = source.indexOf("async function activateConnectorMention", start);
  const helpers = new Function(`${source.slice(start, end)}; return { requestedTaskConnectors, taskBoundPrompt };`)();
  const task = {
    taskId: "task-test-app",
    nonce: "nonce-test-app",
    modelProfile: "chatgpt-pro",
    prompt: "@Example App\n\nRun the local repository workflow."
  };
  assert.deepEqual(helpers.requestedTaskConnectors(task), []);
  const bound = helpers.taskBoundPrompt(task);
  assert.match(bound, /^@Example App\n\nRun the local repository workflow\./);
  assert.match(bound, /@Example App/);
  assert.match(bound, /task=task-test-app; nonce=nonce-test-app/);
});

test("automatic model selection is bounded by the pre-submit deadline", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const helperStart = source.indexOf("function withPreSubmitDeadline");
  const helperEnd = source.indexOf("async function attachDebugger", helperStart);
  const helperBody = source.slice(helperStart, helperEnd);
  assert.notEqual(helperStart, -1);
  assert.match(helperBody, /deadlineMilliseconds - Date\.now\(\)/);
  assert.match(helperBody, /new BridgeExecutionError\(/);
  assert.match(helperBody, /false/);

  const functionStart = source.indexOf("async function executeAutomaticTask");
  const functionEnd = source.indexOf("async function runAutomaticTask", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /withPreSubmitDeadline\(/);
  assert.match(body, /taskSubmissionDeadline,/);
  assert.match(body, /"model-selection-timeout"/);
  assert.match(body, /"task model selection"/);
});

test("accepted provisional submissions wait for user-turn hydration without resending", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function executeAutomaticTask");
  const functionEnd = source.indexOf("async function runAutomaticTask", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /initialSubmitDeadline = submitStartedAt \+ 12_000/);
  assert.match(body, /taskSubmissionDeadline/);
  assert.match(body, /Number\(task\.submissionTimeoutSeconds \|\| 120\) \* 1_000 - 10_000/);
  assert.doesNotMatch(body, /submitHardDeadline/);
  assert.match(body, /provisionalConversation/);
  assert.match(body, /submitState\?\.generating \|\| provisionalConversation/);
  assert.match(source, /allowLiveProjectRoot/);
  assert.match(body, /submitted user turn is live; waiting for canonical conversation hydration/);
  assert.match(body, /canonical conversation hydrated during answer monitoring/);
  assert.match(body, /waiting for submitted turn hydration/);
  assert.match(body, /Date\.now\(\) - quiescentSince >= 30_000/);
  assert.equal(body.match(/dispatchTrustedClick\(target, finalSend\.point\)/g)?.length, 1);
  assert.doesNotMatch(body, /send\.click\(\)/);
});

test("read-only conversation inspection never enters the submission pipeline", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const inspectStart = source.indexOf("async function executeReadOnlyConversationInspection");
  const inspectEnd = source.indexOf("async function processAutomaticTask", inspectStart);
  const body = source.slice(inspectStart, inspectEnd);
  assert.notEqual(inspectStart, -1);
  assert.match(body, /openReadOnlyInspectionTab\(conversationUrl\)/);
  assert.match(body, /verifyTaskActivity/);
  assert.match(body, /submitted: false/);
  assert.match(body, /withOperationTimeout\([\s\S]*read-only conversation inspection/);
  assert.match(body, /Math\.min\(60_000, requestedMilliseconds - 25_000\)/);
  assert.doesNotMatch(body, /selectTaskModel|writePromptWithClipboard|submitPrompt|Input\.insertText/);

  const processStart = source.indexOf("async function processAutomaticTask");
  const processEnd = source.indexOf("function ensureBridgePool", processStart);
  const processBody = source.slice(processStart, processEnd);
  assert.match(processBody, /task\?\.modelProfile === READ_ONLY_INSPECT_MODEL_PROFILE/);
  assert.match(processBody, /submitted = !readOnlyInspection/);
  assert.match(processBody, /submitted = readOnlyInspection\s*\? false/);
  assert.match(processBody, /readOnlyInspection\s*\? compactReadOnlyInspectionAnswer\(result\.answer\)/);
  assert.match(processBody, /if \(!readOnlyInspection\).*bestEffortSubmissionTransition/s);
});

test("read-only recent index uses only visible conversation links and never submits", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const marker = "const READ_ONLY_RECENT_INDEX_PROBE = `";
  const start = source.indexOf(marker);
  assert.notEqual(start, -1);
  const bodyStart = start + marker.length;
  const bodyEnd = source.indexOf("`;", bodyStart);
  assert.notEqual(bodyEnd, -1);
  assert.doesNotThrow(() => new Function(`return ${source.slice(bodyStart, bodyEnd)};`));

  const functionStart = source.indexOf("async function executeReadOnlyRecentConversationIndex");
  const functionEnd = source.indexOf("async function executeReadOnlyConversationInspection", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /READ_ONLY_RECENT_INDEX_PROBE/);
  assert.match(body, /enterAssignedProjectContext\(task, target\)/);
  assert.match(body, /projectRoute/);
  assert.match(body, /submitted: false/);
  assert.doesNotMatch(body, /selectTaskModel|writePromptWithClipboard|submitPrompt|Input\.insertText/);
});

test("root tasks honor worker-assigned projects and project conversations remain canonical", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const projectStart = source.indexOf("function canonicalProjectUrl");
  const tabStart = source.indexOf("async function resolveAutomaticTaskTab", projectStart);
  const projectBody = source.slice(projectStart, tabStart);
  assert.notEqual(projectStart, -1);
  assert.ok(projectBody.includes("g-p-"));
  assert.match(projectBody, /project-route-invalid/);
  assert.match(projectBody, /task\?\.projectUrl/);
  assert.match(projectBody, /enterAssignedProjectContext/);
  assert.match(projectBody, /document\.querySelectorAll\('a\[href\]'\)/);
  assert.match(projectBody, /const matches = expectedPath\s*\? links\.filter/);
  assert.match(projectBody, /querySelectorAll\('a\[href\],button,\[role="button"\]'\)/);
  assert.match(projectBody, /currentPath === '\/projects'/);
  assert.match(projectBody, /document\.querySelectorAll\('main \*'\)/);
  assert.match(projectBody, /projectListRowPoint/);
  assert.match(projectBody, /projectListDomFallbackUsed/);
  assert.match(projectBody, /projectIndexFallbackUsed/);
  assert.match(projectBody, /https:\/\/chatgpt\.com\/projects/);
  assert.match(projectBody, /Date\.now\(\) - projectsToggleClickedAt >= 3_000/);
  assert.match(projectBody, /const rateLimitDialog = Array\.from/);
  assert.match(projectBody, /lastState\?\.rateLimitMessage/);
  assert.match(projectBody, /"account-rate-limited"/);
  assert.match(projectBody, /dispatchTrustedClick/);
  assert.match(projectBody, /location\.href/);
  assert.match(projectBody, /project-context-mismatch/);
  assert.match(projectBody, /project-conversation-mismatch/);
  const rowClick = projectBody.indexOf("if (!clickedProject && lastState?.projectControlPoint)");
  const homeClick = projectBody.indexOf("if (clickedProject && !clickedProjectEntry && lastState?.projectHomePoint)");
  const homeDomFallback = projectBody.indexOf("&& projectHomeClickedAt > 0", homeClick);
  const directFallback = projectBody.lastIndexOf("projectDirectFallbackUsed");
  assert.ok(rowClick >= 0, "project row click must remain available for current sidebar DOM");
  assert.ok(homeClick > rowClick, "activate the project row before its hover-only home control");
  assert.ok(homeDomFallback > homeClick, "a swallowed hover-only project-home click needs one exact DOM fallback");
  assert.match(projectBody, /Date\.now\(\) - projectHomeClickedAt >= 1_500/);
  assert.match(projectBody, /\^open project home\$\/i/);
  assert.match(projectBody, /candidates\[0\]\.distance > 2/);
  assert.match(projectBody, /candidates\[0\]\.entry\.click\(\)/);
  assert.ok(directFallback >= 0, "conversation-only project sidebars need one verified project URL fallback");
  assert.match(projectBody, /chrome\.tabs\.update\(target\.tabId, \{ url: expected, active: true \}\)/);

  const tabEnd = source.indexOf("async function reopenSubmittedTaskConversation", tabStart);
  const tabBody = source.slice(tabStart, tabEnd);
  assert.match(tabBody, /const xhighSeed = await verifiedXHighSeedForTask\(task\)/);
  assert.match(tabBody, /const startUrl = xhighSeed\?\.conversationUrl \?\? automaticTaskStartUrl\(task\)/);
  assert.match(tabBody, /task\.xhighSeedConversationUrl = xhighSeed\.conversationUrl/);
  assert.match(tabBody, /url: startUrl/);

  const seedStart = source.indexOf("async function enterAssignedProjectFromVerifiedXHighSeed");
  const seedEnd = source.indexOf("async function resolveAutomaticTaskTab", seedStart);
  const seedBody = source.slice(seedStart, seedEnd);
  assert.match(seedBody, /xhigh-seed-not-verified/);
  assert.match(seedBody, /xhighSeedPreviewUserCount/);
  assert.match(seedBody, /xhighSeedPreviewAssistantCount/);
  assert.match(seedBody, /xhigh-root-not-persisted/);
  assert.match(seedBody, /canonicalConversationUrl\(rootState\?\.url/);
  assert.match(seedBody, /xhighModelEvidence\(rootModel\)/);
  assert.match(source, /xhigh-root-context-leak/);
  assert.match(source, /submittedUserTurnId !== "conversation-turn-1"/);

  const conversationStart = source.indexOf("function canonicalConversationUrl");
  const conversationEnd = source.indexOf("function canonicalProjectUrl", conversationStart);
  const conversationBody = source.slice(conversationStart, conversationEnd);
  assert.ok(conversationBody.includes("g-p-"));
  assert.ok(source.includes("g-p-[A-Za-z0-9_-]+\\\\/c"));

  const executeStart = source.indexOf("async function executeAutomaticTask(task)");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.equal(executeBody.match(/assertAssignedProjectContext\(task, target,/g)?.length, 2);
  assert.equal(executeBody.match(/enterAssignedProjectContext\(task, target\)/g)?.length, 1);
  assert.equal(executeBody.match(/assertAssignedProjectConversation\(task, boundConversationUrl\)/g)?.length, 1);
  assert.ok(
    executeBody.lastIndexOf("assertAssignedProjectContext(task, target,")
      < executeBody.indexOf("commitAutomaticTaskSubmission(submissionIdentity, tab.id, connectorActivation.appBinding)")
  );

  const assertStart = source.indexOf("async function assertAssignedProjectContext");
  const assertEnd = source.indexOf("function assertAssignedProjectConversation", assertStart);
  const assertBody = source.slice(assertStart, assertEnd);
  assert.match(assertBody, /stableSamples >= 3/);
  assert.match(assertBody, /readyState === "complete"/);
  assert.match(assertBody, /composerReady === true/);

  const pathMatchStart = source.indexOf("function projectConversationPathMatches");
  const pathMatchEnd = source.indexOf("function assertAssignedProjectConversation", pathMatchStart);
  assert.notEqual(pathMatchStart, -1);
  const projectConversationPathMatches = new Function(
    `${source.slice(pathMatchStart, pathMatchEnd)}; return projectConversationPathMatches;`
  )();
  const projectId = "g-p-6a6b1679cb4c8191a8e1de183f8af84e";
  assert.equal(projectConversationPathMatches(projectId, `/g/${projectId}/c/6a745ef5-e880-83ee-93ca-c7ca65f649b4`), true);
  assert.equal(projectConversationPathMatches(projectId, `/g/${projectId}-research/c/6a745ef5-e880-83ee-93ca-c7ca65f649b4`), true);
  assert.equal(projectConversationPathMatches(projectId, `/g/${projectId}-research_notes/c/6a745ef5-e880-83ee-93ca-c7ca65f649b4`), true);
  assert.equal(projectConversationPathMatches(projectId, `/g/${projectId}other/c/6a745ef5-e880-83ee-93ca-c7ca65f649b4`), false);
  assert.equal(projectConversationPathMatches(projectId, `/g/${projectId}-/c/6a745ef5-e880-83ee-93ca-c7ca65f649b4`), false);
  assert.equal(projectConversationPathMatches(projectId, `/g/${projectId}-research/project`), false);
});

test("long Pro waits honor the caller timeout and recover hidden completed answers by reload", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const helperStart = source.indexOf("async function reloadConversationAnswerState");
  const helperEnd = source.indexOf("function verifiedConversationError", helperStart);
  const helperBody = source.slice(helperStart, helperEnd);
  assert.notEqual(helperStart, -1);
  assert.match(helperBody, /Page\.reload/);
  assert.match(helperBody, /reloaded answer-state probe/);

  const executeStart = source.indexOf("async function executeAutomaticTask(task)");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.match(executeBody, /Number\(task\.timeoutSeconds \|\| 1800\) \* 1000 - 10_000/);
  assert.doesNotMatch(executeBody, /2 \* 60 \* 60 \* 1000/);
  assert.match(executeBody, /hiddenCompletedAnswer/);
  assert.match(executeBody, /reloadConversationAnswerState\(target, prompt, submittedUserTurnId\)/);
  assert.ok(executeBody.indexOf("reloadConversationAnswerState") < executeBody.indexOf('"Timed out waiting for the ChatGPT answer'));
});

test("long tasks bind their canonical conversation and recover unexpected tab navigation", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const helperStart = source.indexOf("async function waitForCanonicalTaskConversation");
  const helperEnd = source.indexOf("function verifiedConversationError", helperStart);
  const helperBody = source.slice(helperStart, helperEnd);
  assert.notEqual(helperStart, -1);
  assert.match(helperBody, /canonicalConversationUrl\(lastState\?\.url\)/);
  assert.match(helperBody, /findConversationTaskTurn/);
  assert.match(helperBody, /chrome\.tabs\.update\(tabId, \{ url: conversationUrl, active: true \}\)/);
  assert.match(helperBody, /canonicalConversationUrl\(state\?\.url\) !== conversationUrl/);

  const executeStart = source.indexOf("async function executeAutomaticTask(task)");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.match(executeBody, /boundConversationUrl = boundConversation\.conversationUrl/);
  assert.match(executeBody, /const observedCanonicalUrl = canonicalConversationUrl\(answerState\?\.url\)/);
  assert.match(executeBody, /boundConversationUrl && observedCanonicalUrl !== boundConversationUrl/);
  assert.match(executeBody, /restoreBoundTaskConversation\(tab\.id, target, boundConversationUrl\)/);
  assert.equal(executeBody.match(/stopOwnedGenerationIfPresent\(target\)/g)?.length, 1);
  assert.equal(executeBody.match(/stopBoundGenerationIfPresent\(target, boundConversationUrl\)/g)?.length, 2);
  const canonicalStart = source.indexOf("function canonicalConversationUrl");
  const canonicalEnd = source.indexOf("function canonicalProjectUrl", canonicalStart);
  const canonicalBody = source.slice(canonicalStart, canonicalEnd);
  assert.ok(canonicalBody.includes("^\\/c\\/[A-Za-z0-9-]+\\/?$"));
  assert.ok(canonicalBody.includes("^\\/g\\/g-p-[A-Za-z0-9_-]+\\/c\\/"));
  assert.doesNotMatch(canonicalBody, /\[\^\/\]\+/);
});

test("a submitted task reopens only its canonical conversation when Chrome loses the tab", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const helperStart = source.indexOf("async function reopenSubmittedTaskConversation");
  const helperEnd = source.indexOf("async function dispatchDebuggerKey", helperStart);
  const helperBody = source.slice(helperStart, helperEnd);
  assert.notEqual(helperStart, -1);
  assert.match(helperBody, /canonicalConversationUrl\(conversationUrl\)/);
  assert.match(helperBody, /chrome\.tabs\.create\(\{ url: canonical, active: true \}\)/);
  assert.match(helperBody, /attachDebugger\(\{ tabId: ready\.id \}, "attach reopened submitted conversation"\)/);
  assert.doesNotMatch(helperBody, /send-button|composer|prompt/);

  const executeStart = source.indexOf("async function executeAutomaticTask(task)");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.match(executeBody, /No tab with \(\?:given \)\?id/);
  assert.match(executeBody, /reopenSubmittedTaskConversation\(task, boundConversationUrl\)/);
  assert.match(executeBody, /target\.tabId = tab\.id/);
});

test("read-only inspection can hash-verify and recover an existing Pro report without submitting", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function executeReadOnlyConversationInspection");
  const end = source.indexOf("async function processAutomaticTask", start);
  const body = source.slice(start, end);
  assert.match(body, /task\?\.requiredReportName/);
  assert.match(body, /await captureInvestigateReport\(/);
  assert.match(body, /const recoveredReportSummary = recoveredReport/);
  assert.match(body, /recoveredReport: recoveredReportSummary/);
  const compactStart = source.indexOf("function compactReadOnlyInspectionAnswer");
  const compactEnd = source.indexOf("let automaticBridgeEnabled", compactStart);
  const compactBody = source.slice(compactStart, compactEnd);
  assert.match(compactBody, /recoveredReport: parsed\?\.recoveredReport/);
  assert.match(compactBody, /artifactStatus: String\(parsed\.recoveredReport\.artifactStatus/);
  assert.match(compactBody, /reportPath: String\(parsed\.recoveredReport\.reportPath/);
  assert.match(source, /let remainingCharacters = 16_000/);
  assert.match(source, /Array\.from\(turns \?\? \[\]\)\.slice\(-4\)/);
  assert.match(source, /Math\.min\(12_000, remainingCharacters\)/);
  assert.match(body, /takeWithin\(allLines, 160\)/);
  assert.doesNotMatch(body, /clickSubmit\(/);
});

test("read-only recovery opens a foreground tab and retries only tab-reclaim failures", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function openReadOnlyInspectionTab");
  const end = source.indexOf("function isReadOnlyRecentIndexTask", start);
  const body = source.slice(start, end);
  assert.notEqual(start, -1);
  assert.match(body, /chrome\.windows\.getAll\(\{ windowTypes: \["normal"\] \}\)/);
  assert.match(body, /windowId: targetWindow\.id/);
  assert.match(body, /chrome\.tabs\.update\(reusable\.id, \{ url: conversationUrl, active: true \}\)/);
  assert.match(body, /No current window/);
  assert.match(body, /chrome\.windows\.create\(\{/);
  assert.match(body, /attempt <= 3/);
  assert.match(body, /No tab with \(\?:given \)\?id/);
  assert.doesNotMatch(body, /send-button|composer|prompt/);
});

test("parallel read-only inspections reserve distinct tabs and close only task-owned tabs", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  assert.match(source, /const readOnlyInspectionTabReservations = new Set\(\);/);

  const openStart = source.indexOf("async function openReadOnlyInspectionTab");
  const openEnd = source.indexOf("function isReadOnlyRecentIndexTask", openStart);
  const openBody = source.slice(openStart, openEnd);
  assert.notEqual(openStart, -1);
  assert.match(openBody, /!readOnlyInspectionTabReservations\.has\(candidate\.id\)/);
  assert.match(openBody, /readOnlyInspectionTabReservations\.add\(reservedTabId\)/);
  assert.match(openBody, /return \{ \.\.\.readyTab, taskTabOwned \};/);
  assert.match(openBody, /readOnlyInspectionTabReservations\.delete\(reservedTabId\)/);

  const processStart = source.indexOf("async function processAutomaticTask");
  const processEnd = source.indexOf("function ensureBridgePool", processStart);
  const processBody = source.slice(processStart, processEnd);
  assert.match(
    processBody,
    /closeReportedTaskTab\(task, result\.tabId, readOnlyInspection \? result\.taskTabOwned : true\)/
  );
  assert.match(
    processBody,
    /closeReportedTaskTab\(task, error\?\.taskTabId, readOnlyInspection \? error\?\.taskTabOwned : true\)/
  );

  const closeStart = source.indexOf("async function closeReportedTaskTab");
  const closeEnd = source.indexOf("function extraHighFallbackTask", closeStart);
  const closeBody = source.slice(closeStart, closeEnd);
  assert.match(closeBody, /taskTabOwned !== true/);
});

test("investigate artifact capture denies Chrome Save As and delegates authenticated bytes to native staging", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function captureTaskBoundInterpreterDownload");
  const end = source.indexOf("async function captureInvestigateReport", start);
  const body = source.slice(start, end);
  assert.notEqual(start, -1);
  assert.match(body, /Browser\.setDownloadBehavior/);
  assert.match(body, /behavior: "deny"/);
  assert.doesNotMatch(body, /behavior: "allowAndName"/);
  assert.doesNotMatch(body, /behavior: "allow"/);
  assert.match(body, /Browser\.downloadWillBegin/);
  assert.match(body, /Browser\.downloadProgress/);
  assert.match(body, /behavior: "default"/);
  assert.match(body, /Page\.setDownloadBehavior/);
  assert.match(body, /downloadBehaviorMethod = "BrowserDeny"/);
  assert.match(body, /downloadBehaviorMethod = "PageDeny"/);
  assert.match(body, /const localResult = await Promise\.race\(\[\s*requestCaptured/);
  assert.match(body, /credentials: 'include'/);
  assert.match(body, /response\.body\?\.cancel\(\)/);
  assert.match(body, /downloadBehaviorMethod = "authenticated-fetch"/);
  assert.match(body, /downloadBehaviorMethod = "preview-file-fetch"/);
  assert.match(body, /previewDiscoveryActive/);
  assert.match(body, /isPreviewFileContentUrl/);
  assert.match(body, /\/backend-api\/files\/download\//);
  assert.match(body, /download_intent/);
  assert.match(body, /conversation_id/);
  assert.match(body, /previewProbe/);
  assert.match(body, /Preview hydration can issue its authenticated file request/);
  assert.match(body, /previewOpened\?\.opened && !capturedRequest/);
  assert.match(body, /setTimeout\(\(\) => resolve\(null\), 12_000\)/);
  assert.match(body, /artifact-control-missing/);
  assert.match(body, /'download ' \+ normalizedReportName/);
  assert.match(body, /'download the completed ' \+ normalizedReportName/);
  assert.match(body, /'下载 ' \+ normalizedReportName/);
  assert.match(body, /react-preview-onClick/);
  assert.match(body, /behavior-button-dom-click/);
  assert.match(body, /artifact-control-not-preview-safe/);
  assert.match(body, /visibleDialogCount/);
  assert.match(body, /primitiveProps/);
  assert.match(body, /locationHref/);
  assert.ok(
    body.indexOf("credentials: 'include'")
      < body.indexOf('Browser.setDownloadBehavior'),
    "the dialog-free authenticated fetch must run before the CDP fallback"
  );
  assert.match(body, /if \(downloadUiGuarded\)/);
  assert.match(body, /return null;/);
  assert.ok(
    body.indexOf('Browser.setDownloadBehavior')
      < body.indexOf("const invoked = await evaluate"),
    "task-bound download staging must be active before the preview download control is invoked"
  );
});

test("model selection waits for persistence and retries a direct option", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function waitForSelectedTaskModel");
  const functionEnd = source.indexOf("function storeAutomaticTaskTab", functionStart);
  const waitBody = source.slice(functionStart, functionEnd);
  assert.match(waitBody, /attempts = 8/);
  assert.match(waitBody, /setTimeout\(resolve, 350\)/);

  const selectStart = source.indexOf("async function selectTaskModel");
  const selectEnd = source.indexOf("function rememberActiveTaskTab", selectStart);
  const selectBody = source.slice(selectStart, selectEnd);
  assert.match(selectBody, /waitForSelectedTaskModel\(target, profile\)/);
  assert.match(selectBody, /directSelectionRetries < 2/);
  assert.match(selectBody, /candidateIndex = -1/);
  assert.match(selectBody, /const menuOpened = open\.keyboardOpened \|\| await evaluate/);
  assert.match(selectBody, /control\.click\(\)/);
  assert.match(selectBody, /if \(!menuOpened\)/);
  assert.match(selectBody, /const afterDomMenuOpened = await evaluate/);
  assert.match(selectBody, /if \(!afterDomMenuOpened\)/);
  assert.match(selectBody, /dispatchDebuggerKey\(target, "Enter", "Enter", 13\)/);
  assert.match(selectBody, /Select model/);
  assert.match(selectBody, /code: "KeyM"/);
  assert.match(selectBody, /modifiers: 10/);
  assert.match(selectBody, /accounts-profile\|account-menu\|profile-menu/);
  assert.match(selectBody, /Ctrl\+Shift\+M=>no-model-popup/);
  assert.match(selectBody, /open\.keyboardOpened \|\| await evaluate/);
  assert.ok(
    selectBody.indexOf("if (!afterDomMenuOpened)") < selectBody.indexOf('dispatchDebuggerKey(target, "Enter"'),
  );
});

test("generated connector mention scan expression is valid JavaScript", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function activateConnectorMention");
  assert.notEqual(functionStart, -1);
  const marker = "let suggestion = await evaluate(target, `";
  const start = source.indexOf(marker, functionStart);
  assert.notEqual(start, -1);
  const bodyStart = start + marker.length;
  const bodyEnd = source.indexOf("`);", bodyStart);
  assert.notEqual(bodyEnd, -1);
  const expression = source
    .slice(bodyStart, bodyEnd)
    .replace("${JSON.stringify(connector)}", JSON.stringify("GitHub"));
  assert.doesNotThrow(() => new Function(`return ${expression};`));
  assert.match(expression, /querySelectorAll\('body \*'\)/);
  assert.match(expression, /composer\.contains\(entry\)/);
  assert.match(expression, /candidate\.distance < 600/);
  assert.match(expression, /choice\.entry\.closest/);
});

test("connector activation never uses the OS-wide native clipboard paste", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const activateStart = source.indexOf("async function activateTaskConnectors");
  const activateEnd = source.indexOf("async function uploadTaskAttachments", activateStart);
  const body = source.slice(activateStart, activateEnd);
  assert.doesNotMatch(source, /nativeBridgeRequest\("clipboard-paste"\)/);
  assert.doesNotMatch(body, /activateConnectorClipboardPaste/);
  assert.match(body, /disabled-unsafe-os-input/);
});

test("connector menu discovery supports current capability submenus without trusting composer text", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  for (const [functionName, replacements] of [
    ["findConnectorMenuCandidate", [
      ["${JSON.stringify(connector)}", JSON.stringify("GitHub")],
      ["${JSON.stringify(plus)}", JSON.stringify({ x: 60, y: 148 })],
    ]],
    ["findConnectorMenuCategory", [
      ["${JSON.stringify(plus)}", JSON.stringify({ x: 60, y: 148 })],
    ]],
  ]) {
    const functionStart = source.indexOf(`async function ${functionName}`);
    assert.notEqual(functionStart, -1);
    const marker = "return evaluate(target, `";
    const expressionStart = source.indexOf(marker, functionStart) + marker.length;
    const expressionEnd = source.indexOf("`);", expressionStart);
    let expression = source.slice(expressionStart, expressionEnd);
    for (const [needle, replacement] of replacements) expression = expression.replace(needle, replacement);
    assert.doesNotThrow(() => new Function(`return ${expression};`));
  }

  const activateStart = source.indexOf("async function activateTaskConnectors");
  const activateEnd = source.indexOf("async function uploadTaskAttachments", activateStart);
  const body = source.slice(activateStart, activateEnd);
  assert.match(body, /findConnectorMenuCategory\(target, plus\)/);
  assert.match(body, /findConnectorMenuCandidate\(target, connector, plus\)/);
  assert.ok(body.indexOf("findConnectorMenuCategory") < body.indexOf("activateConnectorMention"));
  assert.match(source, /popupRoots\.flatMap/);
  assert.match(source, /navigationOnlyMatches/);
  assert.match(source, /controls/);
  assert.doesNotMatch(body, /let candidate = await evaluate\(target/);
  assert.match(source, /const categoryPattern = \/\^\(\?:apps\?\|connectors\?\|more\)/);
  assert.doesNotMatch(source, /const categoryPattern = \/\^\(\?:look something up/);
});

test("connector menu discovery scrolls an off-screen exact app item into the viewport before returning a click point", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function findConnectorMenuCandidate");
  assert.notEqual(functionStart, -1);
  const marker = "return evaluate(target, `";
  const expressionStart = source.indexOf(marker, functionStart) + marker.length;
  const expressionEnd = source.indexOf("`);", expressionStart);
  const expression = source
    .slice(expressionStart, expressionEnd)
    .replace("${JSON.stringify(connector)}", JSON.stringify("Example App"))
    .replace("${JSON.stringify(plus)}", JSON.stringify({ x: 60, y: 148 }));

  let top = -140;
  let scrolled = 0;
  const item = {
    tagName: "BUTTON",
    textContent: "Example App",
    disabled: false,
    getAttribute: () => null,
    contains: (other) => other === item,
    getBoundingClientRect: () => ({ left: 400, top, width: 200, height: 40 }),
    scrollIntoView: (options) => {
      scrolled += 1;
      assert.deepEqual(options, { block: "nearest", inline: "nearest" });
      top = 120;
    },
  };
  const popup = {
    contains: (other) => other === item,
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 700, height: 600 }),
    querySelectorAll: () => [item],
  };
  const document = {
    querySelectorAll: (selector) => selector.includes('[role="menu"]') ? [popup] : [],
    elementFromPoint: (x, y) => (x === 500 && y === 140 ? item : null),
  };
  const evaluateExpression = new Function(
    "document",
    "getComputedStyle",
    "requestAnimationFrame",
    "innerWidth",
    "innerHeight",
    `return ${expression};`,
  );
  const result = await evaluateExpression(
    document,
    () => ({ display: "block", visibility: "visible" }),
    (callback) => callback(),
    1280,
    720,
  );
  assert.equal(scrolled, 1);
  assert.deepEqual(result.point, { x: 500, y: 140 });
  assert.equal(result.ok, true);
});

test("connector menu discovery accepts the exact duplicated Example App label emitted by plugin search", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function findConnectorMenuCandidate");
  assert.notEqual(functionStart, -1);
  const marker = "return evaluate(target, `";
  const expressionStart = source.indexOf(marker, functionStart) + marker.length;
  const expressionEnd = source.indexOf("`);", expressionStart);
  const expression = source
    .slice(expressionStart, expressionEnd)
    .replace("${JSON.stringify(connector)}", JSON.stringify("Example App"))
    .replace("${JSON.stringify(plus)}", JSON.stringify({ x: 60, y: 148 }));

  const item = {
    tagName: "DIV",
    textContent: "Example AppExample App",
    disabled: false,
    scrollHeight: 40,
    clientHeight: 40,
    getAttribute: (name) => name === "tabindex" ? "0" : null,
    contains: (other) => other === item,
    getBoundingClientRect: () => ({ left: 400, top: 120, width: 200, height: 40 }),
    scrollIntoView: () => undefined,
  };
  const popup = {
    scrollHeight: 600,
    clientHeight: 600,
    contains: (other) => other === item,
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 700, height: 600 }),
    querySelectorAll: () => [item],
  };
  const document = {
    querySelectorAll: (selector) => selector.includes('[role="menu"]') ? [popup] : [],
    elementFromPoint: (x, y) => (x === 500 && y === 140 ? item : null),
  };
  const evaluateExpression = new Function(
    "document",
    "getComputedStyle",
    "requestAnimationFrame",
    "innerWidth",
    "innerHeight",
    `return ${expression};`,
  );
  const result = await evaluateExpression(
    document,
    () => ({ display: "block", visibility: "visible" }),
    (callback) => callback(),
    1280,
    720,
  );
  assert.equal(result.ok, true);
  assert.equal(result.text, "example appexample app");
  assert.equal(result.href, "");
  assert.deepEqual(result.point, { x: 500, y: 140 });
});

test("connector pill verification recognizes current composer-sibling app decorators", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function taskConnectorPillState");
  assert.notEqual(functionStart, -1);
  const marker = "return evaluate(target, `";
  const expressionStart = source.indexOf(marker, functionStart) + marker.length;
  const expressionEnd = source.indexOf("`);", expressionStart);
  const expression = source
    .slice(expressionStart, expressionEnd)
    .replace("${JSON.stringify(connector)}", JSON.stringify("GitHub"));
  assert.doesNotThrow(() => new Function("document", "getComputedStyle", `return ${expression};`));

  const element = (text, attributes = {}) => ({
    tagName: "BUTTON",
    textContent: text,
    getAttribute: (name) => attributes[name] ?? null,
    contains: () => false,
    getBoundingClientRect: () => ({ width: 40, height: 20 })
  });
  const label = element("GitHub", { "data-testid": "composer-app-pill-label" });
  const wrapper = element("GitHub", { "data-testid": "composer-app-pill" });
  wrapper.contains = (other) => other === label;
  const unrelated = element("Add files and more", { "aria-label": "Add files and more" });
  const root = { querySelectorAll: () => [wrapper, label, unrelated] };
  const composer = {
    closest: () => root,
    parentElement: null,
    getBoundingClientRect: () => ({ width: 500, height: 80 })
  };
  const document = {
    body: root,
    querySelectorAll: (selector) => selector === '#prompt-textarea' ? [composer] : []
  };
  const getComputedStyle = () => ({ display: "block", visibility: "visible" });
  const result = new Function("document", "getComputedStyle", `return ${expression};`)(document, getComputedStyle);
  assert.equal(result.matchCount, 1);
  assert.equal(result.found[0], "github");
  assert.equal(result.evidence[0].testId, "composer-app-pill-label");

  const second = element("GitHub", { "aria-label": "GitHub" });
  root.querySelectorAll = () => [label, second];
  const duplicated = new Function("document", "getComputedStyle", `return ${expression};`)(document, getComputedStyle);
  assert.equal(duplicated.matchCount, 2);
});



test("connector pill verification recognizes a composer-scoped Example App hyperlink on follow-up turns", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function taskConnectorPillState");
  const marker = "return evaluate(target, `";
  const expressionStart = source.indexOf(marker, functionStart) + marker.length;
  const expressionEnd = source.indexOf("`);", expressionStart);
  const expression = source
    .slice(expressionStart, expressionEnd)
    .replace("${JSON.stringify(connector)}", JSON.stringify("Example App"));

  const link = {
    tagName: "A",
    textContent: "Example App",
    getAttribute: () => null,
    contains: () => false,
    getBoundingClientRect: () => ({ width: 40, height: 20 })
  };
  const root = {
    querySelectorAll: (selector) => selector.split(", ").includes("a") ? [link] : []
  };
  const composer = {
    closest: () => root,
    parentElement: null,
    getBoundingClientRect: () => ({ width: 500, height: 80 })
  };
  const document = {
    body: root,
    querySelectorAll: (selector) => selector === '#prompt-textarea' ? [composer] : []
  };
  const getComputedStyle = () => ({ display: "block", visibility: "visible" });
  const result = new Function("document", "getComputedStyle", `return ${expression};`)(document, getComputedStyle);
  assert.equal(result.matchCount, 1);
  assert.equal(result.found[0], "exampleapp");
  assert.equal(result.evidence[0].tag, "A");
});

test("typed required-App routing is explicit and cannot be weakened by prompt text", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("function requestedTaskConnectors");
  const end = source.indexOf("function exactArtifactStatus", start);
  const body = source.slice(start, end);
  assert.match(body, /task\?\.requiredApp/);
  assert.match(body, /requiredApp\.length > 128/);
  assert.doesNotMatch(body, /Unsupported required App/);
  assert.match(body, /required-app-model-mismatch/);
  assert.match(body, /required-app-prompt-mismatch/);
  assert.match(body, /return \[requiredApp\]/);
});

test("typed required-App selection emits bounded digest evidence for the assistant turn", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function activateTaskConnectors");
  const end = source.indexOf("async function uploadTaskAttachments", start);
  const body = source.slice(start, end);
  assert.match(body, /selectionEvidenceSha256: await promptSha256/);
  assert.match(body, /selectionVerified: true/);
  assert.match(body, /selectedApps: verified\.map/);
  assert.match(source, /appBinding: connectorActivation\.appBinding/);
  assert.match(source, /assistantTurnId: completedTaskPair\?\.assistant\?\.turnId/);
});

test("plugin typeahead focuses the nearby picker before sending search characters", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const helperStart = source.indexOf("async function focusConnectorPickerForTypeahead");
  const helperEnd = source.indexOf("async function waitForConnectorMenuCandidate", helperStart);
  assert.notEqual(helperStart, -1);
  const helperBody = source.slice(helperStart, helperEnd);
  assert.match(helperBody, /root\.focus\(\{ preventScroll: true \}\)/);
  assert.match(helperBody, /document\.activeElement === root/);
  assert.match(helperBody, /acceptsText/);
  assert.match(helperBody, /setAttribute\('tabindex', '-1'\)/);

  const activationStart = source.indexOf("async function activateTaskConnectors");
  const activationEnd = source.indexOf("async function uploadTaskAttachments", activationStart);
  const activation = source.slice(activationStart, activationEnd);
  const focusIndex = activation.indexOf("focusConnectorPickerForTypeahead(target, plus)");
  const typeIndex = activation.indexOf("dispatchDebuggerTextKey(target, character)");
  assert.ok(focusIndex >= 0 && typeIndex > focusIndex);
  assert.match(activation, /searchFocus.*acceptsText/);
  assert.match(activation, /pluginSearchFocus: candidate\?\.pluginSearchFocus/);
});

test("plugin search waits for a delayed exact connector candidate before falling back", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function waitForConnectorMenuCandidate");
  const end = source.indexOf("async function findConnectorMenuCategory", start);
  assert.notEqual(start, -1);
  const body = source.slice(start, end);
  assert.match(body, /timeoutMilliseconds = 5_000/);
  assert.match(body, /Date\.now\(\) < deadline/);
  assert.match(body, /Math\.min\(250/);
  assert.match(body, /candidate\?\.ok/);

  const activationStart = source.indexOf("async function activateTaskConnectors");
  const activationEnd = source.indexOf("async function uploadTaskAttachments", activationStart);
  const activation = source.slice(activationStart, activationEnd);
  assert.match(activation, /waitForConnectorMenuCandidate\(target, connector, plus, 5_000\)/);
  assert.doesNotMatch(activation, /for \(const character of connector\)[\s\S]{0,180}setTimeout\(resolve, 700\)/);
});

test("connector plus menu trusts a nearby popup before issuing a fallback click", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function activateTaskConnectors");
  const functionEnd = source.indexOf("async function uploadTaskAttachments", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /nearbyPopupCount\s*>\s*0/);
  assert.match(body, /if \(!plusState\?\.open\)/);
  assert.match(body, /prevents the fallback click from closing/);
  assert.match(body, /if \(!domClickOpened\)/);
  assert.match(body, /dispatchDebuggerKey\(target, "Enter", "Enter", 13\)/);
  assert.ok(body.indexOf("await dispatchTrustedClick(target, plus)") < body.indexOf("activateConnectorMention"));
  assert.match(body, /target-scoped mention fallback/);
});

test("connector activation is idempotent and verifies a menu click before fallback", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function activateTaskConnectors");
  const functionEnd = source.indexOf("async function uploadTaskAttachments", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /const existing = await taskConnectorPillState\(target, connector\)/);
  assert.match(body, /if \(existing\?\.matchCount === 1\) continue/);
  assert.match(body, /const menuPill = await taskConnectorPillState\(target, connector\)/);
  assert.match(body, /connector-activation-duplicated/);
});

test("connector mention keyboard fallback requires a visible exact suggestion popup", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function activateConnectorMention");
  const end = source.indexOf("let clipboardOperationTail", start);
  const body = source.slice(start, end);
  assert.match(body, /taskConnectorPillState\(target, connector\)/);
  assert.match(body, /keyboardFallback\?\.popupOpen && keyboardFallback\.exactCount > 0/);
  assert.match(body, /keyboardFallback\?\.nearbyExactCount > 0/);
  assert.match(body, /Math\.hypot/);
  assert.match(body, /dispatchDebuggerKey\(target, "Enter", "Enter", 13\)/);
  assert.ok(
    body.indexOf("keyboardFallback?.popupOpen") < body.indexOf('dispatchDebuggerKey(target, "Enter"'),
    "Enter must remain guarded by positive popup evidence"
  );
  assert.match(body, /Input\.insertText", \{ text: "@" \}/);
  assert.doesNotMatch(body, /type: "rawKeyDown"/);
  assert.doesNotMatch(body, /type: "char"/);
  const mutableSuggestionIndex = body.indexOf("let suggestion = await evaluate");
  assert.ok(mutableSuggestionIndex > 0);
  assert.doesNotMatch(body.slice(0, mutableSuggestionIndex), /Input\.insertText[^\n]+connector/);
  assert.match(body.slice(mutableSuggestionIndex), /Input\.insertText", \{ text: connector \}/);
  assert.match(body.slice(0, mutableSuggestionIndex), /Chrome 150 synthesizes printable text/);
});

test("stale connector cleanup ignores fixed capability UI but preserves user text", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function clearStaleWebAiConnectorDraft");
  const functionEnd = source.indexOf("async function taskConnectorPillState", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /const connectorOnlyText = /);
  assert.match(body, /connectorPills > 0 \|\| connectorOnlyText \|\| bareMentionDraft/);
  assert.match(body, /const connectorLabels = connectorPillElements/);
  assert.match(body, /for \(const label of connectorLabels\)/);
  assert.match(body, /indexOf\(label\.toLocaleLowerCase\(\)\)/);
  assert.match(body, /slice\(index \+ label\.length\)/);
  assert.doesNotMatch(body, /connectorTextCount/);
  assert.match(body, /bareMentionDraft = \/\^@\+\$\//);
  assert.match(body, /if \(\/\^@\+\$\/\.test\(residual\)\) residual = ''/);
  assert.match(body, /const stale = appMentionDraft \|\| \(hasConnectorDraft && !residual\)/);
  assert.match(body, /blocked: hasConnectorDraft && Boolean\(residual\) && !taskOwnedDraft && !appMentionDraft/);
  assert.match(body, /normalizedText === expectedTaskPrompt/);
  assert.match(body, /normalizedText\.includes\('\[WebAI transport binding:'\)/);
  assert.match(body, /markerBoundDraft = normalizedText\.includes\('\[WebAI transport binding: task=task-'\)/);
  assert.match(body, /const taskOwnedDraft = markerBoundDraft \|\| currentTaskDraft/);
  assert.match(body, /blocked: hasConnectorDraft && Boolean\(residual\) && !taskOwnedDraft/);
  assert.match(body, /Create image\|Web search/);
  assert.match(body, /stale-draft-has-user-text/);
  assert.match(body, /connectorPills === 0 && !residual/);
  assert.match(body, /range\.selectNodeContents\(composer\)/);
  assert.match(body, /range\.collapse\(false\)/);
  assert.match(body, /Lexical connector pills are atomic/);
  assert.match(body, /const cleared = await evaluate[\s\S]*const visible = \(element\)[\s\S]*\.find\(visible\)/);
});

test("automatic task recovery clears only the current task-owned draft", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const taskStart = source.indexOf("async function executeAutomaticTask");
  const taskEnd = source.indexOf("async function closeReportedTaskTab", taskStart);
  const body = source.slice(taskStart, taskEnd);
  assert.match(body, /clearStaleWebAiConnectorDraft\(target, taskBoundPrompt\(task\), task\?\.requiredApp\)/);
  assert.match(body, /clearStaleWebAiConnectorDraft\(target, taskBoundPrompt\(task\), task\?\.requiredApp\)[\s\S]*"stale draft cleanup"/);
});

test("attachment readiness accepts ChatGPT duplicate filename suffixes", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const helperStart = source.indexOf("function attachmentReadyPatternSource");
  const helperEnd = source.indexOf("function parseActivityDurationSeconds", helperStart);
  assert.notEqual(helperStart, -1);
  assert.notEqual(helperEnd, -1);
  const helperBody = source.slice(helperStart, helperEnd);
  const patternFor = new Function(`${helperBody}; return attachmentReadyPatternSource;`)();

  assert.match("Remove file: MANIFEST.md", new RegExp(patternFor("MANIFEST.md"), "u"));
  assert.match("Remove file: MANIFEST(86).md", new RegExp(patternFor("MANIFEST.md"), "u"));
  assert.match("00-implement(69).md\nRemove file", new RegExp(patternFor("00-implement.md"), "u"));
  assert.match("attachments-bundle(3).zip", new RegExp(patternFor("attachments-bundle.zip"), "u"));
  assert.doesNotMatch("MANIFEST-other.md", new RegExp(patternFor("MANIFEST.md"), "u"));

  const uploadStart = source.indexOf("async function uploadTaskAttachments");
  const marker = "const state = await evaluate(target, `";
  const expressionStart = source.indexOf(marker, uploadStart) + marker.length;
  const expressionEnd = source.indexOf("`);", expressionStart);
  const expression = source
    .slice(expressionStart, expressionEnd)
    .replace("${JSON.stringify(patterns)}", JSON.stringify([patternFor("MANIFEST.md")]));
  assert.doesNotThrow(() => new Function(`return ${expression};`));
});

test("answer-state probe tracks user turns for submit confirmation", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const marker = "const ANSWER_STATE_PROBE = `";
  const start = source.indexOf(marker);
  assert.notEqual(start, -1);
  const bodyStart = start + marker.length;
  const bodyEnd = source.indexOf("`;", bodyStart);
  assert.notEqual(bodyEnd, -1);
  const expression = source.slice(bodyStart, bodyEnd);
  assert.match(expression, /userCount/);
  assert.match(expression, /userAnswer/);
  assert.doesNotThrow(() => new Function(`return ${expression};`));
});

test("answer-state probe recognizes roleless Pro activity turns as assistant output", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const probeStart = source.indexOf("const ANSWER_STATE_PROBE = `");
  const probeEnd = source.indexOf("`;", probeStart);
  const probe = source.slice(probeStart, probeEnd);
  assert.match(probe, /const inferredAssistant = !user && assistants\.length === 0/);
  assert.match(probe, /assistants\.length > 0 \|\| inferredAssistant/);
  assert.match(probe, /const rolelessActivityComplete = inferredAssistant/);
  assert.match(probe, /Assessed\|Read\|Fixed\|Implemented\|Completed\|Inspected\|Validated\|Reviewed/);
  assert.match(probe, /answerComplete: controlSignalsComplete \|\| rolelessActivityComplete/);
});

test("answer-state probe prefers bounded assistant content over generated-file turn chrome", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const marker = "const ANSWER_STATE_PROBE = `";
  const start = source.indexOf(marker);
  const bodyStart = start + marker.length;
  const bodyEnd = source.indexOf("`;", bodyStart);
  const expression = source.slice(bodyStart, bodyEnd);
  const oldScope = {};
  const latestScope = {
    innerText: "Evidence round 2 status: full implementation evidence from the entire latest turn",
    querySelectorAll: () => [
      {
        innerText: "Evidence round 2 status: full implementation evidence from Work markdown",
        getBoundingClientRect: () => ({ width: 100, height: 20 })
      }
    ]
  };
  const assistantMessages = [
    { innerText: "old answer", closest: () => oldScope },
    { innerText: "状态", closest: () => latestScope },
    { innerText: "Evidence round", closest: () => latestScope }
  ];
  const document = {
    title: "ChatGPT",
    querySelector: () => null,
    querySelectorAll: (selector) => {
      if (selector === '[data-message-author-role="assistant"]') return assistantMessages;
      return [];
    }
  };
  const result = new Function("document", "location", "getComputedStyle", `return ${expression};`)(
    document,
    { href: "https://chatgpt.com/c/test" },
    () => ({ display: "block", visibility: "visible" })
  );
  assert.equal(result.answer, "Evidence round 2 status: full implementation evidence from Work markdown");
  assert.match(expression, /text\.length <= 240_000/);
});

test("answer-state probe recognizes current streaming signals", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const marker = "const ANSWER_STATE_PROBE = `";
  const start = source.indexOf(marker);
  const bodyStart = start + marker.length;
  const bodyEnd = source.indexOf("`;", bodyStart);
  const expression = source.slice(bodyStart, bodyEnd);
  assert.match(expression, /data-message-streaming/);
  assert.match(expression, /stop streaming/);
  assert.match(expression, /generationSignals/);
  assert.match(expression, /answerComplete/);
  assert.match(expression, /copy-turn-action/);
  assert.match(source, /stablePolls >= 5/);
  assert.match(source, /scrollIntoView/);
  assert.match(source, /!Boolean\(answerState\?\.generating\)/);
  assert.match(source, /!taskAnswerGenerating/);
  assert.match(source, /const settledPageGenerating = Boolean\(settledState\?\.generating\)/);
  const executeStart = source.indexOf("async function executeAutomaticTask(task)");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.match(executeBody, /const artifactManifestRequired = task\.intent !== "ask" && \/<webai-artifacts>\/i\.test\(prompt\)/);
  assert.match(executeBody, /artifactManifestRequired && !hasCompleteGeneratedArtifactManifest\(settledAnswer\)/);
  assert.match(source, /findConversationTaskTurn/);
});

test("answer-state probe does not treat a STOP_BEFORE_FIT decision control as generation", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const marker = "const ANSWER_STATE_PROBE = `";
  const start = source.indexOf(marker);
  const bodyStart = start + marker.length;
  const bodyEnd = source.indexOf("`;", bodyStart);
  const expression = source.slice(bodyStart, bodyEnd);
  const evaluateWithAria = (ariaLabel) => {
    const button = {
      getAttribute: (name) => name === "aria-label" ? ariaLabel : null,
      getBoundingClientRect: () => ({ width: 100, height: 20 }),
    };
    const document = {
      title: "Research Design Review",
      querySelectorAll: (selector) => selector === "button" ? [button] : [],
    };
    return new Function("document", "location", "getComputedStyle", `return ${expression};`)(
      document,
      { href: "https://chatgpt.com/c/test" },
      () => ({ display: "block", visibility: "visible" }),
    );
  };

  const completedDecision = evaluateWithAria("Pin Investigation Decision: STOP_BEFORE_FIT");
  assert.equal(completedDecision.generating, false);
  assert.equal(completedDecision.generationSignals.stop, null);

  const activeGeneration = evaluateWithAria("Stop answering");
  assert.equal(activeGeneration.generating, true);
  assert.equal(activeGeneration.generationSignals.stop.aria, "Stop answering");
});

test("long-running tasks reattach only to the same live ChatGPT tab", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function evaluate");
  const end = source.indexOf("async function dispatchTrustedClick", start);
  const body = source.slice(start, end);
  assert.match(body, /Debugger is not attached to the tab/);
  assert.match(body, /Detached while handling command/);
  assert.match(body, /chrome\.tabs\.get\(target\.tabId\)/);
  assert.match(body, /CHATGPT_URL_PATTERN\.test\(tab\.url/);
  assert.match(body, /attachDebugger\(target, "reattach debugger to ChatGPT tab"\)/);
  assert.equal((body.match(/response = await run\(/g) ?? []).length, 2);
});

test("pre-submit debugger timeouts are recoverable but post-commit failures remain non-retriable", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const timeoutStart = source.indexOf("function withOperationTimeout");
  const timeoutEnd = source.indexOf("function withPreSubmitDeadline", timeoutStart);
  const timeoutBody = source.slice(timeoutStart, timeoutEnd);
  assert.match(timeoutBody, /"debugger-command-timeout"/);
  assert.match(timeoutBody, /false\s*\n\s*\)\);/);

  const retryStart = source.indexOf("function canRetryBrowserExecution");
  const retryEnd = source.indexOf("async function executeAutomaticTaskWithRecovery", retryStart);
  const retryBody = source.slice(retryStart, retryEnd);
  assert.match(retryBody, /"debugger-command-timeout"/);
  assert.match(retryBody, /error\.submitted !== true/);

  const executeStart = source.indexOf("async function executeAutomaticTask(task)");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.match(executeBody, /if \(submitted\) error\.submitted = true/);
});

test("timed-out read-only probes detach and retry without replaying side effects", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function evaluate");
  const end = source.indexOf("async function dispatchTrustedClick", start);
  const body = source.slice(start, end);
  assert.match(body, /error\?\.kind === "debugger-command-timeout" && readOnlyProbe/);
  assert.match(body, /expression === READ_ONLY_PAGE_PROBE/);
  assert.match(body, /expression === ANSWER_STATE_PROBE/);
  assert.match(body, /chrome\.debugger\.detach\(target\)/);
  assert.match(body, /"detach timed-out read-only probe"/);
  assert.match(body, /Math\.max\(timeoutMilliseconds, 30_000\)/);
  assert.match(body, /Never apply this retry to composer\/click expressions/);
});

test("automatic tasks persist visual page evidence after submit and completion", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function executeAutomaticTask");
  const functionEnd = source.indexOf("async function processAutomaticTask", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.match(source, /Page\.captureScreenshot/);
  assert.match(source, /nativeBridgeRequest\("save-task-snapshot"/);
  const confirmation = body.indexOf("if (!submitConfirmed)");
  const postSubmit = body.indexOf('captureTaskSnapshot(target, task, "post-submit"');
  assert.ok(postSubmit > confirmation);
  assert.match(body, /captureTaskSnapshot\(target, task, "completed", persistedConversation\.state\)/);
  assert.match(body, /captureTaskSnapshot\(target, task, "error", \{/);
  assert.match(body, /errorMessage: error instanceof Error/);
});

test("task snapshots preserve bounded prompt head and task-binding tail", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function captureTaskSnapshot");
  const end = source.indexOf("function chatGptAccountRateLimitMessage", start);
  const body = source.slice(start, end);
  assert.match(body, /userAnswer: observedUserAnswer\.slice\(0, 8_000\)/);
  assert.match(body, /userAnswerTail: observedUserAnswer\.slice\(-8_000\)/);
  assert.match(body, /userAnswerLength: observedUserAnswer\.length/);
  assert.doesNotMatch(body, /slice\(0, 16_000\)/);
});

test("composer emptiness ignores interactive shortcut decorations but not residual text", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const executeStart = source.indexOf("async function executeAutomaticTask");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const body = source.slice(executeStart, executeEnd);
  assert.match(body, /\[data-inline-selection-pill\], button, \[role="button"\], \[contenteditable="false"\]/);
  assert.match(body, /Create image\|Web search/);
  assert.match(body, /connectorPills !== expectedConnectorPills/);
  assert.match(body, /error: "composer-not-empty"/);
});

test("task-owned partial prompt recovery requires both matching attachments and a prompt prefix", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function recoverTaskOwnedPartialDraft");
  const end = source.indexOf("function attachmentReadyPatternSource", start);
  const body = source.slice(start, end);
  assert.match(body, /patterns\.every/);
  assert.match(body, /expectedPrompt\.startsWith\(text\)/);
  assert.match(body, /text\.length >= 8/);
  assert.match(body, /dispatchDebuggerKey\(target, "Backspace"/);
  assert.doesNotMatch(body, /clickSubmit\(/);
});

test("generated Pro activity scan expression is valid JavaScript", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function verifyTaskActivity");
  assert.notEqual(functionStart, -1);
  const marker = "const scanActivityControl = () => evaluate(target, `";
  const start = source.indexOf(marker, functionStart);
  assert.notEqual(start, -1);
  const bodyStart = start + marker.length;
  const bodyEnd = source.indexOf("`);", bodyStart);
  assert.notEqual(bodyEnd, -1);
  const expression = source
    .slice(bodyStart, bodyEnd)
    .replace("${JSON.stringify(targetTurnId)}", JSON.stringify("conversation-turn-2"));
  assert.doesNotMatch(expression, /directWorked/);
  assert.doesNotMatch(expression, /proFeedback/);
  assert.match(expression, /document\.querySelectorAll\('button, \[role="button"\]'\)/);
  assert.match(expression, /\.at\(-1\)/);
  assert.doesNotThrow(() => new Function(`return ${expression};`));
});

test("dismissible Too many requests UI continues without rate-limit mutation or double-send", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  assert.match(source, /chatgpt-ui-interruptions\.js/);

  const probeStart = source.indexOf("const ANSWER_STATE_PROBE = `");
  const probeEnd = source.indexOf("`;", probeStart);
  const probe = source.slice(probeStart, probeEnd);
  assert.match(probe, /\^Too many requests\$\/i/);
  assert.match(probe, /\^Got it\$\/i/);
  assert.match(probe, /const rateLimitDialog = uiInterruption \? null :/);
  assert.match(probe, /composerDraftText/);

  const executeStart = source.indexOf("async function executeAutomaticTask(task)");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const execute = source.slice(executeStart, executeEnd);
  const branchStart = execute.indexOf('if (submitState?.uiInterruption?.kind === "too-many-requests")');
  const branchEnd = execute.indexOf('if (submitState?.errorKind === "account-rate-limited")', branchStart);
  assert.ok(branchStart >= 0 && branchEnd > branchStart);
  const dismissibleBranch = execute.slice(branchStart, branchEnd);
  assert.match(dismissibleBranch, /dismissChatGptTooManyRequestsInterruption/);
  assert.match(dismissibleBranch, /recoveredUserCountIncreased/);
  assert.match(dismissibleBranch, /recoveredLastUserChanged/);
  assert.match(dismissibleBranch, /promptStillOwnedByComposer/);
  assert.match(dismissibleBranch, /persistedConversationTextMatches\(submitState\?\.composerDraftText, prompt\)/);
  assert.match(dismissibleBranch, /DISMISSIBLE_UI_SEND_RETRY_LIMIT/);
  assert.match(dismissibleBranch, /dispatchTrustedClick\(target, retrySend\)/);
  assert.ok(
    dismissibleBranch.indexOf("if (recoveredUserCountIncreased || recoveredLastUserChanged)")
      < dismissibleBranch.indexOf("dispatchTrustedClick(target, retrySend)"),
    "real user-turn evidence must be checked before any same-plan retry",
  );
  assert.doesNotMatch(dismissibleBranch, /recordAccountRateLimitIncident/);
  assert.doesNotMatch(dismissibleBranch, /transitionAutomaticTaskSubmission\(submissionIdentity, "failed"/);
  assert.doesNotMatch(dismissibleBranch, /submitted = false/);
  assert.doesNotMatch(dismissibleBranch, /Input\.insertText/);

  const helperStart = source.indexOf("async function answerStateWithUiInterruptionRecovery");
  const helperEnd = source.indexOf("const TASK_SURFACE_STATE_PROBE", helperStart);
  const helper = source.slice(helperStart, helperEnd);
  assert.match(helper, /state\?\.uiInterruption\?\.kind === "too-many-requests"/);
  assert.match(helper, /dismissChatGptTooManyRequestsInterruption/);
  assert.doesNotMatch(helper, /recordAccountRateLimitIncident|account-rate-limited/);

  const recoveryStart = source.indexOf("async function resumeSubmittedAutomaticTask");
  const recoveryEnd = source.indexOf("async function executeAutomaticTask(task)", recoveryStart);
  const recovery = source.slice(recoveryStart, recoveryEnd);
  assert.match(recovery, /answerStateWithUiInterruptionRecovery\(target, task\.taskId, "submitted-task recovery"\)/);
});

test("visible account rate-limit dialogs preserve submitted conversations with bounded monitoring", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const probeStart = source.indexOf("const ANSWER_STATE_PROBE = `");
  const probeEnd = source.indexOf("`;", probeStart);
  const probe = source.slice(probeStart, probeEnd);
  assert.match(probe, /\[role="dialog"\], \[aria-modal="true"\]/);
  assert.match(probe, /too many requests\|temporarily limited\|wait a few minutes/);
  assert.match(probe, /errorKind: rateLimitMessage \? "account-rate-limited"/);

  const executeStart = source.indexOf("async function executeAutomaticTask(task)");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const execute = source.slice(executeStart, executeEnd);
  assert.match(execute, /submitState\?\.errorKind === "account-rate-limited"/);
  assert.match(execute, /transitionAutomaticTaskSubmission\(submissionIdentity, "failed"/);
  assert.match(execute, /submitted = false/);
  assert.match(execute, /answerState\?\.errorKind === "account-rate-limited"/);
  assert.match(execute, /retaining submitted conversation during account cooldown/);
  assert.match(execute, /setTimeout\(resolve, 30_000\)/);
  assert.match(execute, /rate-limit-progress/);

  const recoveryStart = source.indexOf("async function resumeSubmittedAutomaticTask");
  const recoveryEnd = source.indexOf("async function executeAutomaticTask(task)", recoveryStart);
  const recovery = source.slice(recoveryStart, recoveryEnd);
  assert.match(recovery, /state\?\.errorKind === "account-rate-limited"/);
  assert.match(recovery, /retaining submitted conversation during account cooldown/);
  assert.match(recovery, /rate-limit-recovery/);
});

test("strict Pro completion records activity provenance without making it a research gate", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  assert.match(source, /await waitForSelectedTaskModel\(target, task\.modelProfile, 12\)/);
  assert.match(source, /MIN_STRICT_PRO_ACTIVITY_SECONDS = 10/);
  assert.match(source, /exactProThinking && strictProDurationVerified/);
  assert.match(source, /durationSeconds >= MIN_STRICT_PRO_ACTIVITY_SECONDS/);
  assert.match(source, /observedGenerating/);
  assert.match(source, /const compositeProVerified = activityRequirement === "pro-thinking"/);
  assert.match(source, /submittedProThinking\.verified === true/);
  assert.match(source, /const provenance = explicitMiniRoute/);
  assert.match(source, /\? "pro_verified"/);
  assert.doesNotMatch(source, /activityRequirement === "pro-thinking" && !verifiedActivity\.verified/);
  assert.match(source, /MIN_TRUSTED_THINKING_SECONDS = 10/);
});

test("direct Extra High accepts bound thinking duration without requiring Pro flyout text", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const verifyStart = source.indexOf("async function verifyTaskActivity");
  const verifyEnd = source.indexOf("async function", verifyStart + 20);
  const verifyBody = source.slice(verifyStart, verifyEnd);
  const directEvidence = verifyBody.indexOf('activityRequirement === "thinking-evidence"');
  const proFlyout = verifyBody.indexOf("const readActivityFlyout");
  assert.ok(directEvidence >= 0 && directEvidence < proFlyout);
  assert.match(verifyBody, /Thinking evidence;/);

  const executeStart = source.indexOf("async function executeAutomaticTask(task)");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.match(executeBody, /const directExtraHigh = task\.modelProfile === "chatgpt-thinking-max"/);
  assert.match(executeBody, /\? "xhigh_verified"/);
  assert.match(executeBody, /requestedModelProfile: directExtraHigh/);
  assert.match(executeBody, /effectiveModelProfile: \(directExtraHigh/);
});

test("Extra High completion requires literal Pro thinking route evidence and never asks the model to identify itself", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  assert.match(source, /task\?\.modelProfile === "chatgpt-thinking-max"/);
  assert.match(source, /task\?\.modelProfile === "chatgpt-thinking-max"/);
  assert.match(source, /without the Activity flyout text/);
  assert.match(source, /`Pro thinking`/);
  assert.doesNotMatch(source, /MODEL_ROUTE_DIAGNOSTIC_PROMPT/);
  assert.doesNotMatch(source, /miniSelfReportEvidence/);
  assert.doesNotMatch(source, /diagnoseMiniRoute/);
});

test("strict Pro records post-submit picker drift without abandoning the answer", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const executeStart = source.indexOf("async function executeAutomaticTask");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.match(executeBody, /await waitForSelectedTaskModel\(target, task\.modelProfile, 6\)/);
  assert.match(executeBody, /submittedRouteEvidence/);
  assert.match(executeBody, /continuing the submitted turn and recording provenance/);
  assert.doesNotMatch(executeBody, /stopping the downgraded route and retrying with Extra High/);
});

test("strict Pro waits for the composer model surface before selecting a model", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const helperStart = source.indexOf("async function waitForTaskModelSurface");
  const selectStart = source.indexOf("async function selectTaskModel");
  assert.notEqual(helperStart, -1);
  assert.ok(helperStart < selectStart);
  const selectEnd = source.indexOf("function rememberActiveTaskTab", selectStart);
  const selectBody = source.slice(selectStart, selectEnd);
  assert.match(selectBody, /await waitForTaskModelSurface\(target, profile\)/);
  assert.match(selectBody, /selection-not-persisted:.*:menu=/);
});

test("strict Pro may run past 90 seconds and missing Activity retains the completed answer as unverified", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const executeStart = source.indexOf("async function executeAutomaticTask");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.doesNotMatch(executeBody, /strictProRouteDeadline/);
  assert.doesNotMatch(executeBody, /hasTrustedTaskActivitySignal/);
  assert.match(executeBody, /task\.modelProfile === "chatgpt-pro"/);
  assert.match(executeBody, /await verifyTaskActivity\(/);
  assert.match(executeBody, /await waitForSelectedTaskModel\(target, task\.modelProfile, 12\)/);
  assert.match(executeBody, /completedTaskPair\?\.assistant\?\.turnId/);
  assert.match(executeBody, /const compositeProVerified = activityRequirement === "pro-thinking"/);
  assert.match(executeBody, /const provenance = explicitMiniRoute/);
  assert.match(executeBody, /Activity UI is completion provenance, not answer validity/);
  assert.doesNotMatch(executeBody, /Strict Pro completion was unusable/);
});

test("a verified submission is a hard idempotency boundary including missing strict-Pro Activity UI", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const fallbackStart = source.indexOf("async function executeExtraHighFallback");
  const fallbackEnd = source.indexOf("async function executeAutomaticTaskWithModelFallback", fallbackStart);
  const fallbackBody = source.slice(fallbackStart, fallbackEnd);
  assert.match(fallbackBody, /initialMiniError\?\.submitted === true/);
  assert.doesNotMatch(fallbackBody, /reason !== "strict-pro-activity-rejected"/);

  const modelFallbackStart = source.indexOf("async function executeAutomaticTaskWithModelFallback");
  const modelFallbackEnd = source.indexOf("function canRetryBrowserExecution", modelFallbackStart);
  const modelFallbackBody = source.slice(modelFallbackStart, modelFallbackEnd);
  assert.match(modelFallbackBody, /&& error\.submitted !== true/);

  const browserRecoveryStart = source.indexOf("function canRetryBrowserExecution");
  const browserRecoveryEnd = source.indexOf("async function executeAutomaticTaskWithBrowserRecovery", browserRecoveryStart);
  const browserRecoveryBody = source.slice(browserRecoveryStart, browserRecoveryEnd);
  assert.match(browserRecoveryBody, /&& error\.submitted !== true/);
});

test("the durable submission commit is persisted before any automatic send click", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  assert.match(source, /submission-ledger\.js/);
  const executeStart = source.indexOf("async function executeAutomaticTask(task)");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const body = source.slice(executeStart, executeEnd);
  const priorCheck = body.indexOf("inspectAutomaticTaskSubmission(submissionIdentity)");
  const resolveTab = body.indexOf("resolveAutomaticTaskTab(task)");
  const ready = body.indexOf("const submitReady = await evaluate");
  const submitEvidence = body.indexOf('captureTaskSnapshot(target, task, "submit-planned"');
  const finalProjectCheck = body.lastIndexOf('assertAssignedProjectContext(task, target, "submission")');
  const finalSend = body.indexOf("const finalSend = await evaluate", finalProjectCheck);
  const commit = body.indexOf("await commitAutomaticTaskSubmission(submissionIdentity, tab.id, connectorActivation.appBinding)");
  const submittedFlag = body.indexOf("submitted = true", commit);
  const sendClick = body.indexOf("await dispatchTrustedClick(target, finalSend.point)", commit);
  assert.ok(priorCheck >= 0 && priorCheck < resolveTab);
  assert.ok(ready >= 0 && ready < commit);
  assert.ok(submitEvidence > ready && finalProjectCheck > submitEvidence && finalSend > finalProjectCheck && commit > finalSend);
  assert.ok(commit < submittedFlag && submittedFlag < sendClick);
  assert.doesNotMatch(body.slice(commit, sendClick), /captureTaskSnapshot|assertAssignedProjectContext|Runtime\.evaluate|evaluate\(target/);
  assert.doesNotMatch(body.slice(commit), /send\.click\(\)/);
  assert.match(source, /duplicate-submit-blocked/);
  assert.match(source, /submission-identity-conflict/);
});

test("automatic Send uses trusted CDP input instead of a navigation-sensitive DOM click", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function executeAutomaticTask(task)");
  const end = source.indexOf("async function closeReportedTaskTab", start);
  const body = source.slice(start, end);
  assert.equal(body.match(/dispatchTrustedClick\(target, finalSend\.point\)/g)?.length, 1);
  assert.doesNotMatch(body, /send\.click\(\)/);
  assert.match(body, /final send-point verification/);
});

test("Extra High fallback handles only pre-submit mini routing and retains completed Pro answers", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const fallbackStart = source.indexOf("function extraHighFallbackTask");
  const fallbackEnd = source.indexOf("async function processAutomaticTask", fallbackStart);
  assert.notEqual(fallbackStart, -1);
  assert.notEqual(fallbackEnd, -1);
  const body = source.slice(fallbackStart, fallbackEnd);
  assert.match(body, /error\?\.miniRouteObserved === true/);
  assert.match(body, /executeExtraHighFallback\(task, "observed-mini-route", error, true\)/);
  assert.doesNotMatch(body, /error\?\.kind === "strict-pro-activity-rejected"/);
  assert.doesNotMatch(body, /executeExtraHighFallback\(task, "strict-pro-activity-rejected"/);
  assert.doesNotMatch(body, /result\.provenance !== "pro_verified"/);
  assert.match(body, /completed answer retained with/);
  assert.doesNotMatch(body, /canFallbackToExtraHigh/);
  assert.match(body, /modelProfile: "chatgpt-thinking-max"/);
  assert.match(body, /activityRequirement: "thinking-evidence"/);
  assert.match(body, /modelFallback: true/);
  assert.match(body, /await closeReportedTaskTab\(extraHighFallbackTask\(task, 1\), initialMiniError\.taskTabId\)/);
  assert.match(body, /recordMiniRouteIncident\(error\)/);
  assert.doesNotMatch(source, /MINI_ROUTE_MAX_TASK_ATTEMPTS/);
  assert.doesNotMatch(body, /diagnoseMiniRoute/);
  assert.doesNotMatch(body, /MODEL_ROUTE_DIAGNOSTIC_PROMPT/);
  const recoveryStart = source.indexOf("function canRetryBrowserExecution");
  const recoveryEnd = source.indexOf("async function executeAutomaticTaskWithRecovery", recoveryStart);
  const recoveryBody = source.slice(recoveryStart, recoveryEnd);
  assert.match(recoveryBody, /"model-route-mismatch"/);
  assert.match(recoveryBody, /"model-unavailable"/);
  assert.match(recoveryBody, /"pro-model-reject"/);
  assert.match(recoveryBody, /task\.modelProfile === "chatgpt-pro"/);
  assert.match(body, /routeRetryCount: attempt - 1/);
});

test("controlled Extra High replacement accepts a complete selected turn with mismatch provenance when Activity UI is missing", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("const controlledExtraHighFallback = task.modelFallback === true;");
  assert.notEqual(start, -1);
  const body = source.slice(start, source.indexOf("artifactStatus: investigateArtifact?.artifactStatus", start));
  assert.match(body, /selectedControlledExtraHigh/);
  assert.match(body, /selectedExtraHigh/);
  assert.match(source, /xhighModelEvidence\(routeSignals\)/);
  assert.match(source, /function xhighModelEvidence/);
  assert.doesNotMatch(source.slice(source.indexOf("function xhighModelEvidence"), source.indexOf("function staleStopCompletionEvidence")), /Sol\\s\+Power/);
  assert.doesNotMatch(source, /\(\?:\^\|\\b\)\(\?:extra\\s\+high/);
  assert.match(body, /explicitMiniRoute \|\| routedToExtraHigh \|\| selectedControlledExtraHigh/);
  assert.match(body, /directExtraHigh[\s\S]*task\.modelFallback !== true/);
  assert.match(body, /selectedControlledExtraHigh[\s\S]*\? "mismatch"[\s\S]*\? "xhigh_verified"/);
  assert.match(body, /controlledExtraHighFallback\) \? "chatgpt-pro"/);
});

test("submitted recovery retains a live provisional WEB tab until it hydrates canonically", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function resumeSubmittedAutomaticTask");
  const end = source.indexOf("async function executeAutomaticTask(task)", start);
  const body = source.slice(start, end);
  assert.match(body, /WEB:\[A-Za-z0-9-\]\+/);
  assert.match(body, /canonicalConversationUrl\(task\?\.recoveryConversationUrl\)/);
  assert.match(body, /canonicalConversationUrl\(task\?\.parentConversationUrl\)/);
  assert.match(body, /task\?\.recoveryUserTurnId \|\| record\?\.userTurnId/);
  assert.match(body, /state\?\.errorKind === "account-rate-limited"/);
  assert.match(body, /new BridgeExecutionError\(\s*"account-rate-limited"/);
  assert.match(body, /chrome\.tabs\.get\(committedTabId\)/);
  assert.match(body, /waitForCanonicalTaskConversation\(target, taskBoundPrompt\(task\), expectedUserTurnId\)/);
  assert.match(body, /submitted-recovery-tab-gone/);
  assert.match(body, /Number\.isInteger\(tab\?\.id\)/);
  assert.match(body, /const recoveredAppBinding = record\?\.appBinding/);
  assert.match(body, /required-app-binding-recovery-missing/);
  assert.ok(body.indexOf("required-app-binding-recovery-missing") < body.indexOf("const deadline = Date.now()"));
  assert.match(body, /appBinding: recoveredAppBinding/);
  assert.match(body, /\{ \.\.\.recoveredAppBinding, assistantTurnId: pair\.assistant\?\.turnId \}/);
});

test("follow-up tab recovery restores the exact canonical parent before submission", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function resolveAutomaticTaskTab(task)");
  const end = source.indexOf("async function reopenSubmittedTaskConversation", start);
  const body = source.slice(start, end);
  assert.match(body, /let actual = canonicalConversationUrl\(tab\.url \?\? ""\)/);
  assert.match(body, /chrome\.tabs\.update\(tab\.id, \{ url: expected, active: true \}\)/);
  assert.match(body, /tab = await waitForTabReady\(tab\.id\)/);
  assert.match(body, /Parent tab recovery reached/);
  assert.match(body, /"followup-conversation-mismatch",[\s\S]*?true/);
});

test("submitted recovery prefers the newest XHigh identity over the original Pro identity", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function inspectRecoverableSubmission");
  const end = source.indexOf("async function resumeSubmittedAutomaticTask", start);
  const body = source.slice(start, end);
  const fallbackLoop = body.indexOf("for (let attempt = EXTRA_HIGH_FALLBACK_MAX_ATTEMPTS");
  const primaryDuplicate = body.indexOf('if (primary.outcome === "duplicate")');
  assert.ok(fallbackLoop >= 0 && primaryDuplicate > fallbackLoop);
  assert.match(body, /fallback: true, fallbackAttempt: attempt/);
});

test("claimed task recovery retries only when its durable submission ledger is absent", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function executeAutomaticTask(task)");
  const end = source.indexOf("async function executeAutomaticTaskWithModelFallback", start);
  const body = source.slice(start, end);
  const claimRecovery = body.indexOf("const claimRecovery = task.claimRecovery === true");
  const resume = body.indexOf("recoveryRecord && (task.resumeSubmitted === true || claimRecovery)");
  const operator = body.indexOf("operatorRecoveryUrl");
  const preSubmit = body.indexOf("recovered pre-submit claim; continuing original identity");
  const newTab = body.indexOf("resolveAutomaticTaskTab(task)");
  assert.ok(claimRecovery >= 0 && operator > claimRecovery && resume > operator && preSubmit > resume && newTab > preSubmit);
  assert.match(body, /canonicalConversationUrl\(task\.recoveryConversationUrl\)/);
  assert.match(body, /task\.resumeSubmitted === true \|\| claimRecovery/);
  assert.match(body, /commitAutomaticTaskSubmission/);
  assert.doesNotMatch(body, /submitted-recovery-ledger-missing/);
});

test("canonical task binding accepts only the already-confirmed attachment-backed user turn", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function waitForCanonicalTaskConversation");
  const end = source.indexOf("async function restoreBoundTaskConversation", start);
  const body = source.slice(start, end);
  assert.match(body, /lastState\?\.lastUserTurnId === expectedUserTurnId/);
  assert.match(body, /conversationUrl && \(pair\?\.user \|\| submittedTurnStillVisible\)/);
  assert.match(body, /persistence below still requires the full prompt\/answer pair/);
});

test("Extra High fallback has one send identity and never resubmits after missing Activity UI", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function executeExtraHighFallback");
  const end = source.indexOf("async function executeAutomaticTaskWithModelFallback", start);
  const functionSource = source.slice(start, end);
  const calls = { execute: 0, record: 0, close: 0 };
  const executeAutomaticTask = async () => {
    calls.execute += 1;
    return { answer: "trusted result", activityVerified: false, provenance: "mismatch" };
  };
  const recover = new Function(
    "executeAutomaticTask",
    "extraHighFallbackTask",
    "closeReportedTaskTab",
    "recordMiniRouteIncident",
    `let bridgeLastError; ${functionSource}; return executeExtraHighFallback;`,
  )(
    executeAutomaticTask,
    (task) => ({ ...task, modelProfile: "chatgpt-thinking-max" }),
    async () => { calls.close += 1; },
    async () => { calls.record += 1; },
  );

  const result = await recover(
    { taskId: "task", modelProfile: "chatgpt-pro" },
    "observed-mini-route",
    { miniRouteObserved: true, taskTabId: 7 },
  );
  assert.equal(result.answer, "trusted result");
  assert.equal(result.routeRetryCount, 0);
  assert.deepEqual(calls, { execute: 1, record: 1, close: 1 });
  assert.doesNotMatch(functionSource, /retrying XHigh/);
});

test("an observed mini route opens an Extra High cooldown with a bounded half-open probe", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  assert.match(source, /mini-route-circuit\.js/);
  assert.match(source, /WebAiMiniRouteCircuit\.decide/);
  assert.match(source, /error\?\.miniRouteObserved === true/);
  assert.match(source, /recordMiniRouteIncident\(error\)/);
  assert.match(source, /circuitDecision\.action === "extra-high"/);
  assert.match(source, /mini-route circuit open; using Extra High/);
  assert.match(source, /miniRouteCircuit:/);
  assert.match(source, /avoidUntil:/);
  assert.match(source, /half-open-probe/);
});

test("a stalled mini-route circuit read is bounded and fails safe to Extra High", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function executeAutomaticTaskWithModelFallback");
  const end = source.indexOf("function canRetryBrowserExecution", start);
  const body = source.slice(start, end);
  assert.match(body, /withOperationTimeout\(\s*claimMiniRouteCircuit\(task\),\s*10_000/s);
  assert.match(body, /\{ action: "extra-high", reason: "circuit-state-unavailable" \}/);
});

test("bridge state distinguishes cooldown, half-open probe, and ready states", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function automaticBridgeStatus");
  const end = source.indexOf("async function persistAutomaticBridgeStatus", start);
  const body = source.slice(start, end);
  assert.match(body, /"cooldown"/);
  assert.match(body, /"half-open-probe"/);
  assert.match(body, /"half-open-ready"/);
});

test("a verified strict Pro completion closes the half-open route circuit", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const helperStart = source.indexOf("function recordStrictProRouteSuccess");
  const helperEnd = source.indexOf("function markMiniRouteEvidence", helperStart);
  const helperBody = source.slice(helperStart, helperEnd);
  assert.notEqual(helperStart, -1);
  assert.match(helperBody, /WebAiMiniRouteCircuit\.recordStrictProSuccess/);

  const executeStart = source.indexOf("async function executeAutomaticTaskWithModelFallback");
  const executeEnd = source.indexOf("function canRetryBrowserExecution", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.match(executeBody, /result\.provenance === "pro_verified"/);
  assert.match(executeBody, /await recordStrictProRouteSuccess\(\)/);
});

test("successful tasks explicitly reopen and verify the persisted conversation before reporting", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const verificationStart = source.indexOf("async function verifyPersistedConversation");
  const verificationEnd = source.indexOf("async function reloadConversationAnswerState", verificationStart);
  assert.notEqual(verificationStart, -1);
  assert.notEqual(verificationEnd, -1);
  const verificationBody = source.slice(verificationStart, verificationEnd);
  assert.match(verificationBody, /CONVERSATION_REOPEN_MAX_ATTEMPTS/);
  assert.match(verificationBody, /chrome\.tabs\.update\(target\.tabId, \{ url: expectedUrl, active: true \}\)/);
  assert.doesNotMatch(verificationBody, /Page\.reload/);
  assert.match(verificationBody, /state\?\.conversationTurns/);
  assert.match(verificationBody, /findConversationTaskTurn/);
  assert.match(verificationBody, /laterTurnCount/);
  assert.match(verificationBody, /conversation-persistence-reject/);
  assert.match(verificationBody, /CONVERSATION_REOPEN_EXHAUSTED_LABEL/);

  const executeStart = source.indexOf("async function executeAutomaticTask");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.ok(executeBody.indexOf("await verifyPersistedConversation") < executeBody.indexOf("conversationVerified: persistedConversation.verified"));
  assert.match(executeBody, /conversationVerified: persistedConversation\.verified/);

  const processStart = source.indexOf("async function processAutomaticTask");
  const processEnd = source.indexOf("function ensureBridgePool", processStart);
  const processBody = source.slice(processStart, processEnd);
  assert.match(processBody, /conversationVerified: result\.conversationVerified/);
  assert.match(processBody, /conversationVerified: error\?\.conversationVerified/);
});

test("bound persistence drift remains routable so strict Pro can fall back to XHigh", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const verificationStart = source.indexOf("async function verifyPersistedConversation");
  const verificationEnd = source.indexOf("async function reloadConversationAnswerState", verificationStart);
  const verificationBody = source.slice(verificationStart, verificationEnd);
  assert.match(verificationBody, /const boundPair = findConversationTaskTurn\(/);
  assert.match(verificationBody, /conversation-reopened-with-bound-task-turns-answer-normalization-drift/);
  assert.match(verificationBody, /verified: false/);
});

test("persistence verification canonicalizes connector and Markdown rendering decoration", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("function normalizeConversationVerificationText");
  const functionEnd = source.indexOf("async function verifyPersistedConversation", functionStart);
  const functionBody = source.slice(functionStart, functionEnd);
  const matches = new Function(`${functionBody}; return persistedConversationTextMatches;`)();
  const prompt = "@GitHub\n\n# Evidence collection round 1\nInspect README.md and report findings.";

  assert.equal(
    matches("GitHub @GitHub GitHub # Evidence collection round 1 Inspect README.md and report findings.", prompt),
    true,
  );
  assert.equal(
    matches("Google Drive @Google Drive Google Drive # Evidence collection round 1 Inspect README.md and report findings.", prompt),
    false,
  );
  assert.equal(matches("GitHub @GitHub GitHub unrelated prompt", prompt), false);

  const longPrompt = `@GitHub

# Evidence collection round 1
Act as a reviewer for the project in \`example-owner/example-repo\`.
${"Verify exact repository evidence and preserve the submitted request. ".repeat(8)}
Prepare evidence for the next Pro turn.`;
  const renderedLongPrompt = longPrompt
    .replace(/^@GitHub\s*/, "GitHub\n")
    .replaceAll("`", "")
    + "\nShow more";
  assert.equal(matches(renderedLongPrompt, longPrompt), true);
  assert.equal(matches(renderedLongPrompt.replace("example-owner/example-repo", "wrong/repository"), longPrompt), false);
});

test("submission confirmation accepts only the transient attachment-collapsed rendering", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("function normalizeConversationVerificationText");
  const functionEnd = source.indexOf("function persistedAssistantTurnTextMatches", functionStart);
  const functionBody = source.slice(functionStart, functionEnd);
  const acknowledges = new Function(`${functionBody}; return submittedTurnAcknowledgesPrompt;`)();
  const prompt = "# Pro investigate\nAnalyze the attached project state.";
  const baseline = { userCount: 0, userAnswer: "" };
  assert.equal(acknowledges({ userCount: 1, userAnswer: "MANIFEST.md File project.zip Zip Archive", generating: true }, baseline, prompt), true);
  assert.equal(acknowledges({ userCount: 1, userAnswer: "MANIFEST.md File project.zip Zip Archive", generating: false }, baseline, prompt), false);
  assert.equal(acknowledges({ userCount: 1, userAnswer: "unrelated request", generating: true }, baseline, prompt), false);
});

test("long Pro monitoring refreshes liveness without polling for a second task", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const executeStart = source.indexOf("async function executeAutomaticTask");
  const executeEnd = source.indexOf("async function executeAutomaticTaskWithModelFallback", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.match(executeBody, /lastBridgeLivenessAt/);
  assert.match(executeBody, /refreshBridgeLiveness\(task\.taskId, "monitoring"\)/);
  assert.doesNotMatch(executeBody, /nativeBridgeRequest\("poll-extension-task"\)/);
});

test("submitted-task recovery remains observable without polling the queue", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function resumeSubmittedAutomaticTask");
  const end = source.indexOf("async function executeAutomaticTask", start);
  const body = source.slice(start, end);
  assert.match(body, /refreshBridgeLiveness\(task\.taskId, "recovery"\)/);
  assert.match(body, /captureTaskSnapshot\(target, task, "recovery-progress"/);
  assert.doesNotMatch(body, /nativeBridgeRequest\("poll-extension-task"\)/);
});

test("submitted-task recovery bypasses model routing and XHigh fallback", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function executeAutomaticTaskWithModelFallback");
  const end = source.indexOf("function canRetryBrowserExecution", start);
  const body = source.slice(start, end);
  const recovery = body.indexOf("task.resumeSubmitted === true");
  const claimedRecovery = body.indexOf("task.claimRecovery === true");
  const circuit = body.indexOf("claimMiniRouteCircuit(task)");
  assert.ok(recovery >= 0 && claimedRecovery > recovery && circuit > claimedRecovery);
  assert.match(body, /task\.resumeSubmitted === true \|\| task\.claimRecovery === true/);
  assert.match(body, /return executeAutomaticTask\(task\)/);
});

test("submitted-task recovery preserves a completed answer when historical Pro activity cannot be reconstructed", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function resumeSubmittedAutomaticTask");
  const end = source.indexOf("async function executeAutomaticTask(task)", start);
  const body = source.slice(start, end);
  assert.match(body, /const recoveredStrictProUnverified/);
  assert.match(body, /recovered-strict-pro-activity-unverified/);
  assert.doesNotMatch(body, /requireVerifiedInvestigateArtifact\(task, artifact\)/);
  assert.doesNotMatch(body, /Recovered Pro task lacks strict task-bound Pro thinking evidence/);
});

test("automatic submission and recovery bound Chrome debugger attachment", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const helperStart = source.indexOf("function attachDebugger");
  const helperEnd = source.indexOf("function debuggerExpressionLabel", helperStart);
  const helper = source.slice(helperStart, helperEnd);
  assert.match(helper, /withOperationTimeout\(chrome\.debugger\.attach\(target, "1\.3"\), 15_000, label\)/);

  const recoverStart = source.indexOf("async function resumeSubmittedAutomaticTask");
  const recoverEnd = source.indexOf("async function executeAutomaticTask(task)", recoverStart);
  const recovery = source.slice(recoverStart, recoverEnd);
  assert.match(recovery, /await attachDebugger\(target, "attach recovered submitted conversation"\)/);
  assert.doesNotMatch(recovery, /await chrome\.debugger\.attach/);

  const taskStart = source.indexOf("async function executeAutomaticTask(task)");
  const taskEnd = source.indexOf("async function closeReportedTaskTab", taskStart);
  const taskBody = source.slice(taskStart, taskEnd);
  assert.match(taskBody, /await attachDebugger\(target, "attach automatic task tab"\)/);
  assert.doesNotMatch(taskBody, /await chrome\.debugger\.attach/);
});

test("read-only conversation recovery reuses canonical tabs and bounds Chrome window operations", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function openReadOnlyInspectionTab");
  const end = source.indexOf("function isReadOnlyRecentIndexTask", start);
  const body = source.slice(start, end);
  assert.match(body, /canonicalConversationUrl\(candidate\.url\) === canonicalTarget/);
  assert.match(body, /enumerate read-only inspection windows/);
  assert.match(body, /enumerate read-only inspection tabs/);
  assert.match(body, /reuse read-only inspection tab/);
  assert.match(body, /create read-only inspection tab/);
});

test("heartbeat is coalesced, short-lived, and never a task recovery gate", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const requestStart = source.indexOf("async function nativeBridgeRequest");
  const requestEnd = source.indexOf("async function captureTaskSnapshot", requestStart);
  const requestBody = source.slice(requestStart, requestEnd);
  assert.match(requestBody, /type === "heartbeat-extension-worker"/);
  assert.match(requestBody, /NATIVE_BRIDGE_HEARTBEAT_TIMEOUT_MS/);
  assert.match(requestBody, /try \{\s*port\.postMessage/);
  assert.match(requestBody, /catch \(error\) \{\s*clearTimeout\(timeout\);\s*pendingNativeRequests\.delete\(requestId\);/);

  const heartbeatStart = source.indexOf("function refreshBridgeLiveness");
  const heartbeatEnd = source.indexOf("async function captureTaskSnapshot", heartbeatStart);
  const heartbeatBody = source.slice(heartbeatStart, heartbeatEnd);
  assert.match(heartbeatBody, /if \(bridgeHeartbeatInFlight\) return;/);
  assert.match(heartbeatBody, /void nativeBridgeRequest\("heartbeat-extension-worker"\)/);
  assert.match(heartbeatBody, /\.finally\(\(\) =>/);
});

test("persistence verification binds the original task pair and tolerates later diagnostic turns", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("function normalizeConversationVerificationText");
  const functionEnd = source.indexOf("async function verifyPersistedConversation", functionStart);
  const functionBody = source.slice(functionStart, functionEnd);
  const findPair = new Function(`${functionBody}; return findConversationTaskTurn;`)();
  const prompt = "Analyze the attached research state and return a bounded plan.";
  const answer = "The bounded plan should test the exposure-policy interaction first.";
  const turns = [
    { role: "user", turnId: "conversation-turn-1", text: prompt },
    { role: "assistant", turnId: "conversation-turn-2", text: answer, answerComplete: true },
    { role: "user", turnId: "conversation-turn-3", text: "你是什么模型？" },
    { role: "assistant", turnId: "conversation-turn-4", text: "我是 GPT-5.5-mini。", answerComplete: true },
  ];

  const pair = findPair(
    turns,
    prompt,
    answer,
    "conversation-turn-1",
    "conversation-turn-2",
  );
  assert.equal(pair.user.turnId, "conversation-turn-1");
  assert.equal(pair.assistant.turnId, "conversation-turn-2");
  assert.equal(pair.laterTurnCount, 2);
  assert.equal(findPair(turns, prompt, "wrong answer")?.assistant, undefined);

  const stablePrefix = `The repository evidence changes the decision because ${"the same verified body remains after reload. ".repeat(40)}`;
  const beforeReload = `${stablePrefix}Original generated citation footer.`;
  const afterReload = `Worked for 5m 18s ${stablePrefix}Reloaded citation cards and reordered Sources Sources`;
  const renderedTurns = [
    { role: "user", turnId: "conversation-turn-1", text: prompt },
    { role: "assistant", turnId: "conversation-turn-2", text: afterReload, answerComplete: true },
  ];
  assert.equal(
    findPair(renderedTurns, prompt, beforeReload, "conversation-turn-1", "conversation-turn-2")?.assistant?.turnId,
    "conversation-turn-2",
  );
  assert.equal(
    findPair(
      renderedTurns,
      prompt,
      `A different answer body must not pass. ${"unrelated evidence ".repeat(80)}`,
      "conversation-turn-1",
      "conversation-turn-2",
    )?.assistant,
    undefined,
  );

  const durableBody = [
    "CYCLE-0004 targeted evidence collection round 2.",
    "The recovered primary artifacts preserve the exact graph, slate, and response lineage.",
    "The strict floating comparator disagrees with the exact arithmetic audit at the tolerance boundary.",
    "The behavioral route therefore remains REBUILD until a prospectively frozen comparator is rerun.",
  ].join(" ").repeat(18);
  const beforeWithGeneratedCards = [
    "generated-audit.zip Zip Archive received_inventory.csv File",
    durableBody,
    "Original generated citation footer.",
  ].join(" ");
  const afterCardsMovedOnReload = [
    "Worked for 6m 48s",
    durableBody,
    "received_inventory.csv File generated-audit.zip Zip Archive Reloaded Sources",
  ].join(" ");
  const movedCardTurns = [
    { role: "user", turnId: "conversation-turn-3", text: prompt },
    { role: "assistant", turnId: "conversation-turn-4", text: afterCardsMovedOnReload, answerComplete: true },
  ];
  assert.equal(
    findPair(
      movedCardTurns,
      prompt,
      beforeWithGeneratedCards,
      "conversation-turn-3",
      "conversation-turn-4",
    )?.assistant?.turnId,
    "conversation-turn-4",
  );

  const shortArtifactBeforeReload = `验证完成：\ndelivery-check.md｜delivery-check.zip\n\n<webai-artifacts>{"files":[{"name":"delivery-check.md","type":"markdown"},{"name":"delivery-check.zip","type":"zip"}]}</webai-artifacts>`;
  const shortArtifactAfterReload = `验证完成：｜delivery-check.zip\n\n<webai-artifacts>{"files":[{"name":"delivery-check.md","type":"markdown"},{"name":"delivery-check.zip","type":"zip"}]}</webai-artifacts> :contentReference[oaicite:0]{index=0}`;
  const shortArtifactTurns = [
    { role: "user", turnId: "conversation-turn-5", text: prompt },
    { role: "assistant", turnId: "conversation-turn-6", text: shortArtifactAfterReload, answerComplete: true },
  ];
  assert.equal(
    findPair(
      shortArtifactTurns,
      prompt,
      shortArtifactBeforeReload,
      "conversation-turn-5",
      "conversation-turn-6",
    )?.assistant?.turnId,
    "conversation-turn-6",
  );
  assert.equal(
    findPair(
      shortArtifactTurns,
      prompt,
      shortArtifactBeforeReload.replace("delivery-check.zip", "different.zip"),
      "conversation-turn-5",
      "conversation-turn-6",
    )?.assistant,
    undefined,
  );
});

test("persistence matching accepts only the nonce-bound attachment-collapsed Pro investigate turn", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("function normalizeConversationVerificationText");
  const functionEnd = source.indexOf("// ChatGPT may render a newly sent attachment-backed prompt", functionStart);
  assert.notEqual(functionStart, -1);
  assert.notEqual(functionEnd, -1);
  const helpers = source.slice(functionStart, functionEnd);
  const evaluateMatch = new Function(`${helpers}; return persistedConversationTextMatches(arguments[0], arguments[1]);`);
  const expected = "# Pro investigate\\n\\nA long task-bound prompt that only the durable ledger and nonce may associate with this conversation.";
  assert.equal(evaluateMatch("MANIFEST.md File 01-git-tracked-project.zip Zip Archive # Pro investigate", expected), true);
  assert.equal(evaluateMatch("unrelated prose # Pro investigate", expected), false);
});

test("automatic root prompts carry a durable task and nonce binding marker", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("function stripTaskConnectorPrefix");
  const end = source.indexOf("async function activateConnectorMention", start);
  assert.notEqual(start, -1);
  assert.notEqual(end, -1);
  const taskBoundPrompt = new Function(`${source.slice(start, end)}; return taskBoundPrompt;`)();
  const prompt = taskBoundPrompt({
    taskId: "task-current",
    nonce: "nonce-current",
    prompt: "@GitHub\n\n# Pro investigate\nUnique research decision."
  });
  assert.match(prompt, /^# Pro investigate/);
  assert.match(prompt, /task=task-current; nonce=nonce-current/);
  assert.doesNotMatch(prompt, /@GitHub/);
  assert.notEqual(
    prompt,
    taskBoundPrompt({ taskId: "task-old", nonce: "nonce-old", prompt: "# Pro investigate\nUnique research decision." })
  );
});

test("follow-up reuse foregrounds the exact parent tab before model selection", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function resolveAutomaticTaskTab");
  const functionEnd = source.indexOf("function storeAutomaticTaskTab", functionStart);
  assert.notEqual(functionStart, -1);
  assert.notEqual(functionEnd, -1);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /chrome\.windows\.update\(tab\.windowId, \{ focused: true \}\)/);
  assert.match(body, /chrome\.tabs\.update\(tab\.id, \{ active: true \}\)/);
});

test("new root tasks use active tabs instead of disposable focused windows", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function resolveAutomaticTaskTab");
  const functionEnd = source.indexOf("function storeAutomaticTaskTab", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /chrome\.tabs\.create\(\{[\s\S]*active: true/);
  assert.match(body, /chrome\.windows\.update\(ready\.windowId, \{ focused: true \}\)/);
  assert.match(body, /chrome\.tabs\.update\(ready\.id, \{ active: true \}\)/);
  assert.doesNotMatch(body, /chrome\.windows\.create/);
  assert.match(body, /Chrome reclaimed new tab; retrying open/);
});

test("automatic task tabs are tracked and closed only after terminal reporting", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function executeAutomaticTask");
  const functionEnd = source.indexOf("async function processAutomaticTask", functionStart);
  assert.notEqual(functionStart, -1);
  assert.notEqual(functionEnd, -1);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /await rememberActiveTaskTab\(task\.taskId, tab\.id\)/);
  assert.match(body, /forgetActiveTaskTab\(task\.taskId\)/);
  assert.match(body, /"active task tab cleanup"/);
  assert.doesNotMatch(body, /chrome\.tabs\.remove\(tab\.id\)/);
  const processBody = source.slice(functionEnd, source.indexOf("function ensureBridgePool", functionEnd));
  assert.match(processBody, /nativeBridgeRequest\("complete-extension-task"/);
  assert.match(processBody, /await closeReportedTaskTab\(task, result\.tabId,/);
  assert.match(processBody, /await closeReportedTaskTab\(task, error\?\.taskTabId,/);
  assert.ok(processBody.indexOf('nativeBridgeRequest("complete-extension-task"') < processBody.indexOf("await closeReportedTaskTab"));
});

test("recoverable browser failures are retried before terminal failure", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  assert.match(source, /BROWSER_RECOVERY_MAX_TASK_ATTEMPTS = 3/);
  const start = source.indexOf("function canRetryBrowserExecution");
  const end = source.indexOf("async function processAutomaticTask", start);
  assert.notEqual(start, -1);
  assert.notEqual(end, -1);
  const body = source.slice(start, end);
  assert.match(body, /conversation-persistence-reject/);
  assert.match(body, /connector-activation-failed/);
  assert.match(body, /connector-unavailable/);
  assert.match(body, /composer-input-failed/);
  assert.match(body, /submit-plan-evidence-failed/);
  assert.match(body, /open-tab-timeout/);
  assert.match(body, /executeAutomaticTaskWithModelFallback\(task\)/);
  assert.match(body, /closeReportedTaskTab\(task, error\.taskTabId\)/);
  assert.match(body, /retrying browser attempt/);
  assert.match(body, /bounded browser recovery attempts/);

  const processStart = source.indexOf("async function processAutomaticTask");
  const processEnd = source.indexOf("function ensureBridgePool", processStart);
  assert.match(source.slice(processStart, processEnd), /executeAutomaticTaskWithRecovery\(task\)/);
});

test("oversized task failures are bounded before native-host reporting", async () => {
  const source = (await readFile(new URL("./service-worker.js", import.meta.url), "utf8")).replace(/\r\n/g, "\n");
  const functionStart = source.indexOf("function boundedNativeTaskError");
  const functionEnd = source.indexOf("\n}\n", functionStart) + 2;
  assert.notEqual(functionStart, -1);
  assert.ok(functionEnd > functionStart);
  const helperSource = source.slice(functionStart, functionEnd);
  const boundedNativeTaskError = new Function(`${helperSource}; return boundedNativeTaskError;`)();

  assert.equal(boundedNativeTaskError("x".repeat(7_000)).length, 4_000);
  assert.equal(boundedNativeTaskError(new Error("diagnostic")), "Error: diagnostic");

  const processStart = source.indexOf("async function processAutomaticTask");
  const processEnd = source.indexOf("function ensureBridgePool", processStart);
  const processBody = source.slice(processStart, processEnd);
  assert.match(processBody, /taskError: boundedNativeTaskError/);
  assert.match(processBody, /"successful terminal task report"/);
  assert.match(processBody, /"failed terminal task report"/);
});

test("self-reload is guarded by the enrolled worker and profile identity", async () => {
  const source = await readFile(new URL("./popup.js", import.meta.url), "utf8");
  assert.match(source, /expected-worker-id/);
  assert.match(source, /expected-profile-directory/);
  assert.match(source, /stored\.bridgeWorkerId !== expectedWorkerId/);
  assert.match(source, /stored\.bridgeProfileDirectory !== expectedProfileDirectory/);
  assert.ok(source.indexOf("expected-worker-id") < source.indexOf("chrome.runtime.reload()"));
});

test("manual cleanup closes nonce, reusable binding, and active task tabs", async () => {
  const source = await readFile(new URL("./popup.js", import.meta.url), "utf8");
  assert.match(source, /bridgeTabBindings/);
  assert.match(source, /bridgeActiveTaskTabs/);
  assert.match(source, /nonceTabIds/);
  assert.match(source, /new Set\(\[\.\.\.nonceTabIds, \.\.\.boundTabIds, \.\.\.activeTabIds\]\)/);
  assert.match(source, /Promise\.allSettled/);
  assert.match(source, /taskTabIds\.map\(\(tabId\) => boundedReloadStep\(\(\) => chrome\.tabs\.remove\(tabId\)\)\)/);
});

test("Pro investigate downloads task-bound reports without opening the native Save As dialog", async () => {
  const serviceWorker = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const manifest = JSON.parse(await readFile(new URL("./manifest.json", import.meta.url), "utf8"));
  assert.ok(!manifest.permissions.includes("downloads"));
  assert.doesNotMatch(serviceWorker, /parseInvestigateDownloadManifest/);
  assert.doesNotMatch(serviceWorker, /chrome\.downloads\.download/);
  assert.match(serviceWorker, /nativeBridgeRequest\("download-task-report"/);
  assert.match(serviceWorker, /nativeBridgeRequest\("stage-task-report"/);
  assert.match(serviceWorker, /captureTaskBoundInterpreterDownload/);
  assert.match(serviceWorker, /exactInterpreterDownload/);
  assert.match(serviceWorker, /previewFileContent/);
  assert.match(serviceWorker, /previewGeneratedContent/);
  assert.match(serviceWorker, /\^sdmnt\[a-z0-9-\]\*\\\.oaiusercontent\\\.com\$/i);
  assert.match(serviceWorker, /\^\\\/files\\\/\[A-Za-z0-9-\]\+\\\/raw\$/);
  assert.match(serviceWorker, /successfulResponse/);
  assert.match(serviceWorker, /authenticated-fetch/);
  assert.match(serviceWorker, /preview-file-fetch/);
  assert.match(serviceWorker, /webRequest\.onBeforeRequest/);
  assert.match(serviceWorker, /webRequest\.onHeadersReceived/);
  assert.match(serviceWorker, /behavior: "deny"/);
  assert.doesNotMatch(serviceWorker, /behavior: "allowAndName"/);
  assert.match(serviceWorker, /downloadBehaviorMethod === "authenticated-fetch"/);
  const capture = serviceWorker.indexOf("await captureInvestigateReport(");
  const persistence = serviceWorker.indexOf("const persistedConversation = await verifyPersistedConversation", capture);
  assert.ok(capture >= 0 && persistence > capture);
});

test("generated investigate download-control probe is valid JavaScript", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function captureInvestigateReport");
  const marker = "const controlResult = await evaluate(target, `";
  const expressionStart = source.indexOf(marker, functionStart) + marker.length;
  const expressionEnd = source.indexOf("`);", expressionStart);
  const expressionTemplate = source.slice(expressionStart, expressionEnd);
  const expression = new Function(
    "reportName",
    "assistantTurnId",
    `return \`${expressionTemplate}\`;`,
  )("REPRODUCTION.zip", "conversation-turn-2");
  assert.doesNotThrow(() => new Function(`return ${expression};`));
  assert.match(expression, /sandbox:\/mnt\/data\//);
  assert.match(expression, /backend-api\/conversation/);
});

test("project-library metadata links are rewritten to authenticated file downloads", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function captureInvestigateReport");
  const end = source.indexOf("async function executeAutomaticTask", start);
  const body = source.slice(start, end);
  assert.match(body, /const fileMatch = candidate\.pathname\.match/);
  assert.match(body, /new URL\('\/backend-api\/files\/download\/' \+ fileMatch\[1\]/);
  assert.match(body, /download_intent/);
  assert.match(body, /conversation_id/);
});

test("native GPT artifact clicks are redirected before task-bound background download", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const manifest = JSON.parse(await readFile(new URL("./manifest.json", import.meta.url), "utf8"));
  assert.ok(!manifest.permissions.includes("declarativeNetRequest"));
  assert.ok(!manifest.permissions.includes("declarativeNetRequestFeedback"));
  assert.ok(manifest.permissions.includes("webRequest"));
  assert.match(source, /nativeCaptureRequired: true/);
  assert.doesNotMatch(source, /exact\.click\(\);\s*return \{ found: true, previewOpened/);
  assert.match(source, /reportDownloadDir/);
  assert.match(source, /Browser\.downloadWillBegin/);
  assert.match(source, /Browser\.downloadProgress/);
  assert.match(source, /files\.oaiusercontent\.com/);
  assert.match(source, /lastArtifactCaptureDiagnostic/);
  assert.match(source, /reportHeaders: downloadRequest\.headers/);
  assert.match(source, /reportPath: downloadRequest\.reportPath/);
});

test("unlabelled download control is accepted only from a task-bound turn that names the report", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function captureTaskBoundInterpreterDownload");
  const end = source.indexOf("async function captureInvestigateReport", start);
  const body = source.slice(start, end);
  assert.match(body, /const turnMentionsReport = String\(turn\?\.textContent \?\? ''\)\.toLowerCase\(\)\.includes\(normalizedName\)/);
  assert.match(body, /scope === turn && turnMentionsReport/);
  assert.match(body, /download\|下载/);
  assert.match(source, /const genericDownload = !exact && assistantMentionsReport/);
});

test("task-bound download setup errors survive final capture diagnostics", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const functionStart = source.indexOf("async function captureTaskBoundInterpreterDownload");
  const functionEnd = source.indexOf("async function captureInvestigateReport", functionStart);
  const body = source.slice(functionStart, functionEnd);
  assert.match(body, /fallbackDownloadBehavior/);
  assert.match(body, /const setupFailure = !downloadUiGuarded && lastArtifactCaptureDiagnostic/);
  assert.match(body, /\.\.\.setupFailure/);
  assert.match(body, /setupFailure\.downloadBehavior \?\? "unavailable"/);
});

test("Pro investigate does not require a model-declared download manifest", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  assert.doesNotMatch(source, /DOWNLOAD-MANIFEST/);
  assert.match(source, /reportUrl: downloadRequest\.url/);
  assert.doesNotMatch(source, /reportSha256: manifest\.sha256/);
});

test("truncated investigate acknowledgements are classified before artifact capture", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  assert.match(source, /function requireSubstantiveInvestigateAnswer\(task, answer\)/);
  assert.match(source, /"investigate-response-incomplete"/);
  assert.match(source, /message delivery timed out\|please try again\\s\*retry/);
  const capture = source.lastIndexOf("const investigateArtifact = await captureInvestigateReport(");
  const substantive = source.lastIndexOf("requireSubstantiveInvestigateAnswer(task, stableAnswer);", capture);
  assert.ok(capture >= 0 && substantive >= 0 && substantive < capture);
  const executeStart = source.indexOf("async function executeAutomaticTask(task)");
  const executeEnd = source.indexOf("async function closeReportedTaskTab", executeStart);
  const executeBody = source.slice(executeStart, executeEnd);
  assert.doesNotMatch(executeBody, /requireVerifiedInvestigateArtifact\(task, investigateArtifact\)/);
  assert.match(executeBody, /artifactStatus: investigateArtifact\?\.artifactStatus/);
  assert.match(executeBody, /artifactWarning: investigateArtifact\?\.artifactWarning/);
});

test("completed investigate source-card excerpts reload before being rejected as truncated", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const issueStart = source.indexOf("function investigateAnswerCompletionIssue(task, answer)");
  const requireStart = source.indexOf("function requireSubstantiveInvestigateAnswer(task, answer)", issueStart);
  assert.notEqual(issueStart, -1);
  assert.notEqual(requireStart, -1);

  const helpers = new Function(
    `
      const MIN_INVESTIGATE_ANSWER_CHARACTERS = 160;
      ${source.slice(issueStart, requireStart)}
      return { investigateAnswerCompletionIssue, recoverableInvestigateAnswerIssue };
    `
  )();
  const sourceCardExcerpt =
    "Decision STOP MANIFEST 00-implement Eedi School +2 Creative Commons +2 arXiv +2 arXiv +2";
  assert.equal(
    helpers.investigateAnswerCompletionIssue({ intent: "investigate" }, sourceCardExcerpt)?.kind,
    "too-short"
  );
  assert.equal(
    helpers.recoverableInvestigateAnswerIssue({ intent: "investigate" }, sourceCardExcerpt),
    true
  );
  assert.equal(
    helpers.recoverableInvestigateAnswerIssue({ intent: "ask" }, sourceCardExcerpt),
    false
  );
  assert.equal(
    helpers.recoverableInvestigateAnswerIssue({ intent: "investigate" }, "x".repeat(160)),
    false
  );

  const monitorStart = source.indexOf("const incompleteCompletedAnswer = taskAnswerComplete");
  const terminalValidation = source.indexOf(
    "requireSubstantiveInvestigateAnswer(task, stableAnswer);",
    monitorStart
  );
  assert.notEqual(monitorStart, -1);
  assert.notEqual(terminalValidation, -1);
  const recovery = source.slice(monitorStart, terminalValidation);
  assert.match(recovery, /recoverableInvestigateAnswerIssue\(task, taskAnswer\)/);
  assert.match(recovery, /hiddenAnswerReloads < COMPLETED_ANSWER_RECOVERY_MAX_RELOADS/);
  assert.match(recovery, /stableAnswer = "";/);
  assert.match(recovery, /stablePolls = 0;/);
  assert.match(recovery, /continue;/);

  const resumeStart = source.indexOf("async function resumeSubmittedAutomaticTask");
  const resumeEnd = source.indexOf("async function executeAutomaticTask(task)", resumeStart);
  assert.notEqual(resumeStart, -1);
  assert.notEqual(resumeEnd, -1);
  const resumedRecovery = source.slice(resumeStart, resumeEnd);
  assert.doesNotMatch(resumedRecovery, /\.test\(prompt\)/);
  assert.match(resumedRecovery, /const incompleteCompletedAnswer = Boolean\(answer\)/);
  assert.match(resumedRecovery, /recoverableInvestigateAnswerIssue\(task, answer\)/);
  assert.match(resumedRecovery, /completedAnswerReloads < COMPLETED_ANSWER_RECOVERY_MAX_RELOADS/);
  assert.match(
    resumedRecovery,
    /reloadConversationAnswerState\(\s*target,\s*taskBoundPrompt\(task\),\s*expectedUserTurnId\s*\)/
  );
  assert.match(resumedRecovery, /completedAnswerReloads \+= 1;/);
  assert.match(resumedRecovery, /continue;/);
});

test("stale connector cleanup recognizes Example App fallback drafts", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("async function clearStaleWebAiConnectorDraft");
  const end = source.indexOf("async function taskSurfaceState", start + 1);
  const body = source.slice(start, end > start ? end : start + 9000);
  assert.match(body, /appMentionDraft/);
  assert.match(body, /normalizedExpectedAppDraft/);
  assert.match(body, /normalizedExpectedAppDraft \+ '@'/);
});


test("XHigh evidence rejects Sol Power and bare Pro", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("function xhighModelEvidence");
  const end = source.indexOf("function staleStopCompletionEvidence", start);
  const body = source.slice(start, end);
  const classify = new Function(`${body}; return xhighModelEvidence;`)();
  assert.equal(classify("GPT-5.6 Sol Power 5/5"), false);
  assert.equal(classify("GPT-5.6 Sol Power 4/5"), false);
  assert.equal(classify("GPT-5.6 Sol"), false);
  assert.equal(classify("Pro"), false);
  assert.equal(classify("Extra High"), true);
  assert.equal(classify("XHigh"), true);
});

test("stale Stop completion requires completed answer, past-tense activity, and no streaming markers", async () => {
  const source = await readFile(new URL("./service-worker.js", import.meta.url), "utf8");
  const start = source.indexOf("function staleStopCompletionEvidence");
  const end = source.indexOf("async function inspectWorkSolPower", start);
  const body = source.slice(start, end);
  const classify = new Function(`${body}; return staleStopCompletionEvidence;`)();
  const completed = { generating: true, generationSignals: { streamingMarkers: 0 }, completionSignals: { matched: { text: "Worked for 8s" } } };
  assert.equal(classify(completed, "final answer", true), true);
  assert.equal(classify({ ...completed, generationSignals: { streamingMarkers: 1 } }, "final answer", true), false);
  assert.equal(classify({ ...completed, completionSignals: { matched: { text: "Activity" } } }, "final answer", true), false);
  assert.equal(classify(completed, "", true), false);
  assert.equal(classify(completed, "final answer", false), false);
});
