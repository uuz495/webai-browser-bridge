# WebAI Browser Bridge Plan

## 1. Goal

Build a local, durable bridge that lets a CLI agent submit a task to a user-controlled AI web session in Chrome and receive the correct task-bound answer back as if the web model were an ordinary local tool.

The bridge should make this possible:

```text
caller -> local task runtime -> Chrome worker -> AI web UI -> verified result -> caller
```

The core product is not a browser macro. It is a reliable task transport with explicit identities, an at-most-once browser submission boundary, crash recovery, and provider-specific surface adapters.

The initial public implementation targets one text-only root task at a time. More complex features are added only after the basic reliability contract is proven.

## 2. Product boundary

The public project owns:

- a `webai` CLI;
- a loopback local task service;
- durable task, claim, progress, and result records;
- a Chrome Native Messaging host;
- a Manifest V3 Chrome extension;
- a generic browser-worker pool;
- a versioned surface-adapter interface;
- an initial ChatGPT surface adapter;
- task/prompt/conversation/result correlation;
- optional thin integrations for Codex and Claude;
- local diagnostics and release-safety checks.

The public project does not contain:

- private MCP servers or private local-control systems;
- credentials, cookies, browser-profile data, or authentication exports;
- production deployment topology or private tunnels;
- operator-specific account/profile routing;
- private research workflows or personal project state;
- machine-specific paths, identifiers, logs, screenshots, or incident evidence.

## 3. Governing principles

### 3.1 Core protocol is stable; surfaces are replaceable

Provider page DOM, model pickers, composer markup, and result rendering will change. Provider-specific code must live behind a narrow adapter boundary so that a page redesign does not require rewriting task lifecycle, claims, recovery, or CLI behavior.

### 3.2 The browser session remains user-owned

The bridge operates the browser profile selected by the user. It does not export the session. It must not require cookie extraction, password access, browser database access, or credential copying.

### 3.3 At-most-once submission is a first-class invariant

A browser task must never be blindly resent because the extension service worker, Native Messaging connection, local daemon, or browser process restarted around the Send boundary.

Every root task has at least:

```text
task_id
submission_nonce
prompt_sha256
```

The durable submission ledger is authoritative. A task claim is not proof that Send occurred.

### 3.4 Mechanical facts and model content remain separate

The runtime records mechanical facts such as task identity, claim identity, prompt hash, tab identity, conversation URL, turn identifiers, submission state, timestamps, and returned text.

It should not silently reinterpret an unrelated page response as the requested answer.

### 3.5 Local by default

The initial service binds to loopback. Browser/native communication uses Chrome Native Messaging. No public control port is required for the default local workflow.

## 4. Architecture

```text
Codex / Claude / shell
          |
          | CLI or thin integration
          v
       webai CLI
          |
          v
  Local Task Runtime
          |
          | creates durable pending task
          v
   Extension Bridge State
          ^
          | Native Messaging claim/progress/result
          |
    Chrome Extension
          |
          | chrome.debugger / typed surface operations
          v
      AI Web Surface
          |
          v
 verified conversation + answer
```

The local runtime never needs access to page cookies. The extension never needs a generic host command executor.

## 5. Repository architecture

```text
core/
  task lifecycle
  storage interfaces
  result contract

cli/
  webai ask
  webai doctor

runner/
  prompt preparation
  task creation
  worker selection
  result correlation

native-host/
  Native Messaging framing
  worker enrollment
  atomic claim
  progress/result acceptance

browser-extension/
  bridge/
    native transport
    worker pool
    submission ledger
  surfaces/
    chatgpt/
      detect
      composer
      model selection
      submit
      conversation/result
  service-worker

protocol/
  task schema
  claim schema
  progress schema
  result schema

integrations/
  codex/
  claude/

scripts/
  install
  uninstall
  doctor
  audit_public
```

## 6. Task protocol

A pending browser task is a strictly typed record. V1 fields should include:

```text
schema_version
task_id
submission_nonce
prompt
prompt_sha256
requested_model
created_at
timeout_seconds
required_worker_id (optional)
```

Later versions may add attachments, project routing, follow-up conversation identity, requested Apps/connectors, and generated artifacts.

Unknown protocol versions and malformed identities fail closed.

## 7. Atomic worker claim

Workers poll for eligible work through Native Messaging. A task moves atomically from pending to claimed. A separate claim receipt binds the task to the worker that won the claim.

Conceptually:

```text
pending/<task>.json
    |
    | atomic rename
    v
claimed/<task>.json

claims/<task>.json
  task_id
  submission_nonce
  worker_id
  extension_version
  claimed_at
```

Multiple workers must not execute the same root task.

A restarted Manifest V3 service worker may recover a still-live claim only when the durable claim belongs to the same enrolled worker. Claim recovery must still consult the submission ledger before deciding whether execution resumes pre-submit or read-only post-submit.

## 8. Browser worker

The extension processes a task in bounded phases:

```text
claim
-> open/reuse owned tab
-> verify supported surface
-> verify logged-in composer state
-> select requested model
-> prepare composer
-> insert prompt
-> verify Send is available
-> commit durable submission identity
-> send
-> verify a new matching user turn
-> bind canonical conversation
-> wait for matching assistant answer
-> report typed completion
```

Each provider adapter exposes typed operations. The local task payload must not contain arbitrary JavaScript or arbitrary CDP commands.

## 9. Durable submission ledger

The extension persists a ledger keyed by task identity. A minimum entry contains:

```text
task_id
submission_nonce
prompt_sha256
state
owned_tab_id
conversation_url (when known)
user_turn_id (when known)
```

Required states should distinguish at least:

```text
planned
submitted
conversation_bound
completed
failed_pre_submit
```

The critical ordering is:

```text
resolve final Send target
-> persist planned/commit state
-> immediately perform trusted Send action
-> inspect read-only page evidence
```

There must be no unrelated diagnostic side effect between the durable commit and the trusted Send action.

## 10. Recovery rules

### 10.1 Claimed but no submission record

The task may continue along the original pre-submit path with the same identity.

### 10.2 Durable submission record exists

The task must not resend the prompt. It reopens or reuses the owned conversation and continues in read-only monitoring mode.

### 10.3 Identity conflict

If the same task/nonce is associated with a different prompt hash, fail closed.

### 10.4 Ambiguous page state

If the runtime cannot prove whether a committed prompt was accepted, it must report an ambiguous state rather than creating a replacement submission automatically.

## 11. Prompt and result binding

A successful result is accepted only when the runtime can correlate it with the submitted task.

The system should verify, where available:

```text
task_id
submission_nonce
prompt hash
owned tab identity
canonical conversation identity
submitted user turn
assistant turn
```

A provider adapter may normalize UI decorations that do not change the user's submitted text, but normalization must be bounded and covered by tests.

## 12. Surface adapter interface

The browser core should depend on an interface similar to:

```text
detectSurface(tab) -> capabilities
prepare(tab, task) -> prepared state
selectModel(tab, requestedModel) -> observed model
insertPrompt(tab, prompt) -> composer evidence
resolveSendTarget(tab) -> trusted target
observeSubmission(tab, baseline, prompt) -> submission evidence
bindConversation(tab, submission) -> conversation identity
observeAnswer(tab, conversation, turn) -> answer state
```

Provider adapters may use CDP internally, but raw CDP access does not cross the task protocol boundary.

## 13. Initial ChatGPT adapter

V0.1 supports:

- an already authenticated Chrome session;
- a new root conversation;
- plain text prompts;
- requested XHigh or Pro route when visibly selectable;
- task-bound answer collection;
- recovery after extension service-worker restart.

V0.1 does not require:

- attachment upload;
- Projects;
- Apps/connectors;
- artifact downloads;
- multi-profile routing;
- parallel tabs;
- follow-up conversations.

These are staged after the base invariant passes.

## 14. CLI contract

Minimum commands:

```text
webai ask "<prompt>"
webai ask --model pro "<prompt>"
webai doctor
```

`webai ask` waits for the terminal task state and prints only the requested answer by default. A machine-readable mode may expose task identity and structured diagnostics.

The CLI should start a missing local service automatically when safe to do so, without requiring the user to know internal ports or executable paths.

## 15. Codex and Claude integrations

Integrations are thin adapters, not alternate implementations.

```text
Codex skill  ----\
                  -> webai CLI -> same core protocol
Claude skill ----/
```

They translate user intent into CLI arguments and return the result. They do not contain browser selectors, task lifecycle logic, or credentials.

## 16. Privacy and public-source boundary

Every public release is generated from or audited as a clean source tree.

Forbidden repository content includes:

- real credentials or credential-shaped secrets;
- cookies or browser databases;
- real browser profile data;
- personal names, personal email addresses, or private account identifiers not intentionally used as public project identity;
- operator home-directory paths or private workspace paths;
- private hostnames, tunnel URLs, private IPs, or deployment endpoints;
- production logs, screenshots, conversation transcripts, or incident evidence;
- private MCP configuration or private autonomous-workflow state.

Tests and examples use synthetic identities and relative paths.

The release audit must run before push/release and fail closed on suspicious findings.

## 17. Security boundaries

The public bridge should explicitly refuse architecture that turns it into an unrestricted remote execution channel.

V1 must not accept from a browser task:

- arbitrary JavaScript source to evaluate;
- arbitrary CDP method names and parameters;
- arbitrary host commands;
- arbitrary filesystem paths outside bridge-owned state;
- credential export instructions.

Native Host requests are versioned, correlated, bounded in size, and limited to known request types.

## 18. Storage

Use a configurable local state directory rather than hard-coded machine paths.

Conceptual layout:

```text
state/
  pending/
  claimed/
  claims/
  progress/
  completed/
  workers/
  diagnostics/
```

State files contain protocol records, not cookies or browser login data.

V0.1 may use filesystem-backed durable state. A database may be introduced later only when it solves a demonstrated scaling or consistency problem.

## 19. Testing strategy

Tests must cover protocol behavior independently from the live provider surface.

Required groups:

1. task schema and identity validation;
2. atomic claim under concurrent workers;
3. duplicate task rejection;
4. task/nonce/prompt-hash conflict rejection;
5. service-worker restart before Send;
6. service-worker restart after durable commit;
7. recovery never resends a committed prompt;
8. result correlation rejects unrelated conversations;
9. bounded text normalization;
10. Native Messaging request framing and size limits;
11. provider adapter contract tests against static fixtures;
12. release privacy audit.

Live end-to-end tests are a separate opt-in suite and must never require committed credentials.

## 20. Implementation phases

### Phase 0 — Clean protocol spike

- define task, claim, progress, result, and ledger contracts;
- implement filesystem-backed task state;
- implement a mock browser worker;
- prove concurrent atomic claim;
- prove pre-submit and post-submit recovery behavior;
- add privacy audit to CI.

Exit criterion: mock workers cannot duplicate a task or resend a committed submission.

### Phase 1 — Native Messaging and extension skeleton

- implement Native Messaging host framing;
- implement worker enrollment and polling;
- implement extension worker pool with concurrency fixed to one;
- implement durable submission ledger;
- expose `webai doctor` diagnostics.

Exit criterion: a synthetic task completes end-to-end through Chrome extension/native transport without touching a real provider.

### Phase 2 — Minimal ChatGPT surface

- detect a supported authenticated ChatGPT tab/session;
- open a root conversation;
- locate and prepare the visible composer;
- select XHigh/Pro where requested and verifiable;
- insert text and execute the durable Send boundary;
- correlate submitted user turn and assistant answer;
- recover after service-worker restart without duplicate submission.

Exit criterion: `webai ask` reliably returns one real task-bound text answer.

### Phase 3 — CLI and agent integrations

- stabilize `webai ask` output and error contract;
- add installer/uninstaller/doctor;
- add Codex integration;
- add Claude integration;
- add packaging for Windows first, then macOS/Linux where Native Messaging behavior is supported.

Exit criterion: a fresh developer machine can install the tool, enroll the extension, and invoke it from shell or an agent integration without editing source.

### Phase 4 — Advanced browser features

Add only after the root-task invariant is stable:

- attachments;
- Projects;
- same-conversation follow-ups;
- bounded parallel root tabs;
- generated artifact downloads;
- optional Apps/connectors;
- additional provider surface adapters.

Each feature must preserve the same task identity, submission, and recovery rules.

## 21. V0.1 acceptance demonstration

The first public usable release must demonstrate all of the following:

1. install the local runtime and Native Host on a clean machine;
2. load/enroll the Chrome extension without embedding a user-specific extension ID in source;
3. pass `webai doctor`;
4. submit a text root task from CLI;
5. visibly select the requested supported model;
6. receive the matching answer back at CLI;
7. kill/restart the extension service worker before Send and complete once;
8. kill/restart it immediately after the durable Send boundary and prove no duplicate prompt is sent;
9. reject a mismatched task/nonce/prompt identity;
10. run the public privacy audit with zero findings;
11. contain no credentials, cookies, browser profile exports, private paths, or production evidence in the release tree or Git history.

## 22. Explicit V0.1 non-goals

Do not include in the first public implementation:

- private MCP systems;
- autonomous project execution;
- arbitrary local command execution from browser tasks;
- browser credential extraction;
- anti-bot or CAPTCHA bypass;
- rate-limit bypass or account farming;
- production deployment automation;
- remote multi-machine scheduling;
- a second autonomous planning agent;
- provider-independent generic browser scripting supplied by task payloads.

The initial project succeeds when the simple browser-backed model invocation is reliable, auditable, private by default, and easy for another CLI agent to call.
