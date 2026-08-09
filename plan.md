# WebAI Browser Bridge — Production Parity Plan

This file is the authoritative development line for the public repository.

The project is not a simplified reimplementation of the private production runtime. The public codebase is a **sanitized extraction of the production WebAI CLI/browser stack**. General reliability code, browser fallbacks, recovery logic, model routing, attachment handling, artifact verification, and regression tests are product functionality and are preserved by default.

Only private control planes, private product identities, operator-specific deployment state, credentials, browser state, and personal data are excluded.

## 1. Product goal

Expose the production WebAI browser workflow as a reusable local tool:

```text
Codex / Claude / shell
        |
        v
webai CLI family
        |
        v
credentialed local WebAI Core
        |
        v
production TypeScript runner
        |
        v
Native Messaging + MV3 browser worker
        |
        v
user-controlled ChatGPT session
        |
        v
verified task-bound answer + artifacts
```

The public project succeeds when an external user can install it on a clean Windows machine, enroll a Chrome profile they control, and use the same browser reliability mechanisms that protect production WebAI tasks.

## 2. Non-negotiable parity rule

A production behavior is included unless it is demonstrably private to an operator/control plane.

Do **not** replace production behavior with a shorter happy-path implementation merely because the shorter code is easier to publish.

In particular, retain the code and tests created from real failures involving:

- ChatGPT DOM and model-menu drift;
- delayed or partially mounted composer/model surfaces;
- pointer events ignored by newly opened/focused tabs;
- keyboard model-picker fallbacks;
- Pro / Extra High power-tier changes;
- strict Pro Activity provenance;
- visible mini/model mismatch evidence;
- account-level rate-limit dialogs and cooldowns;
- stale connector/App drafts;
- transient ChatGPT dialogs and UI interruptions;
- upload readiness and attachment-count/size boundaries;
- generated-file discovery and authenticated downloads;
- MV3 service-worker suspension;
- Native Messaging reconnects;
- tab loss and browser restart;
- ambiguous Send boundaries;
- canonical conversation reopening;
- follow-up affinity and serialization;
- task-bound user/assistant turn persistence;
- manual turns added after task completion;
- retry/idempotency races and claim recovery.

These are not implementation noise. They are the value of the project.

## 3. Public product surface

The public binary family is production-derived:

```text
webai
webai-ask
webai-research
webai-inspect
webai-implement
webai-apply
webai-dispatch-core
webai-native-host
webai-gate
```

Primary examples:

```powershell
webai ask "Explain this repository"
webai ask "Review this design" --model pro
webai ask "Analyze this carefully" --model xhigh
webai ask "Inspect these files" --attach evidence.json --attach notes.md
webai ask "Work in this project" --project "My Project"
webai ask "Use this Developer Mode App" --app "Example App"
webai research "Synthesize the sources" --github owner/repository
webai inspect --url "https://chatgpt.com/c/<conversation-id>"
webai implement --mode review --worktree . --task "Review this repository" --no-apply
```

The production `webai` facade defaults ordinary `ask` calls to Extra High unless the caller explicitly chooses Chat or Pro.

## 4. Public/private boundary

### Public

Keep the following production systems and their regression tests:

- credentialed loopback Core task API;
- durable session registry and lifecycle;
- queue/concurrency and backlog pacing;
- task capabilities and workflow leases used by public CLI operations;
- ChatGPT provider orchestration and retry state machine;
- TypeScript runner;
- extension bridge durable queue/worker registry;
- worker/profile affinity and project routing as generic data-driven mechanisms;
- Native Messaging host;
- Manifest V3 extension;
- model picker policy;
- mini-route circuit breaker;
- UI-interruption handlers;
- submission ledger;
- prompt/conversation/turn binding;
- attachments and canonical archives;
- GitHub/Drive connector workflow used by `webai research`;
- GitHub publication/handoff used by `webai implement`, with generic owner configuration;
- artifact/result-object staging and verification;
- download recovery;
- read-only conversation inspection;
- generic Developer Mode App binding;
- public Codex/Claude thin integrations;
- production browser regression suite.

### Private / excluded

Do not publish:

- any private MCP server or MCP-to-host execution bridge;
- arbitrary LocalJob host execution control plane;
- private GitHub command-bus dispatch runtime;
- private Goal/Autopilot runtime or `webai goal`;
- private Developer Mode App identities or special prompt prefixes;
- operator account mappings or fixed Chrome profile defaults;
- private runtime supervisor / scheduled-task configuration;
- production tunnel configuration;
- credentials, cookies, browser databases, profile directories, session exports;
- private repository names or personal GitHub owner defaults;
- personal filesystem paths, emails, account identifiers, logs, screenshots, or forensic evidence.

## 5. Core trust model

Core binds to loopback by default, but localhost is not treated as authorization.

Three credential classes remain distinct:

1. a daemon **service bearer** admits task submissions;
2. a returned `X-WebAI-Task-Capability` authorizes task-specific reads/operations;
3. an **operator bearer** protects operator-only routes.

A relay may authenticate users separately, but it must strip caller-supplied `Authorization`, `Forwarded`, `X-Forwarded-*`, and equivalent identity headers before authenticating to Core with its own service credential.

Private MCP/host-execution authorization is not part of the public source tree.

## 6. Browser Send invariant

The extension keeps the production at-most-once boundary.

Each logical task is correlated by durable identities including:

```text
task ID
nonce
prompt SHA-256
worker/profile identity
tab/conversation identity
submitted user turn
assistant turn
```

Immediately before trusted Send, the extension commits the durable submission ledger. A claim receipt is not evidence of Send.

Recovery rules:

- no submission ledger entry: bounded pre-submit recovery may proceed;
- committed/submitted entry: never blindly resend;
- reopen/reuse the task-bound tab/conversation and inspect read-only evidence;
- identity conflict: fail closed;
- unresolved post-commit ambiguity: return a typed error, not a replacement submission.

No diagnostic side effect may be inserted between the authoritative commit and the trusted Send action.

## 7. Model routing and provenance

Production model routing is retained.

### Chat

Use the visible fast/Chat/Instant surface when explicitly requested.

### Extra High

Use the production Thinking/Extra High selection policy, including current model-picker and power-tier variants.

### Strict Pro

A strict Pro task is not accepted merely because the account has a Pro subscription or a control contains the word `Pro`.

The production path retains:

- exact model-selection evidence;
- completion-time model evidence;
- Activity-panel provenance requirements;
- minimum visible Activity duration where applicable;
- explicit `verified`, `unverified`, and mismatch/fallback outcomes;
- mini-route circuit state;
- bounded controlled Extra High replacement when policy permits it.

Missing evidence is not silently reclassified as success.

## 8. Developer Mode Apps and connectors

The public extraction keeps typed App routing but removes any private built-in App identity.

`--app NAME`:

- accepts a bounded non-control UTF-8 App name;
- requires Extra High;
- is carried as typed task data, not inferred from prompt text;
- requires exact selected-App evidence bound to the assistant turn;
- cannot be weakened by a literal `@name` in the prompt;
- remains isolated from built-in connector prefixes until explicit multi-App routing is supported.

GitHub and Google Drive connector activation remains supported by the production research path.

## 9. Attachments, Projects, and artifacts

Retain production attachment planning and validation:

- direct-upload size ceilings;
- physical attachment-count budgets;
- carrier packing for multiple small files;
- canonical Git snapshots;
- upload readiness checks;
- binary/UTF-8/structural archive guards;
- configurable secret scanning;
- user-selected ChatGPT Projects;
- task-bound generated Markdown/ZIP capture;
- authenticated download recovery;
- filename/media type/size/SHA-256/assistant-turn binding.

A text answer and an artifact are separate result axes. A missing optional artifact does not rewrite a valid bound answer into a different answer, and an artifact is never trusted without its own integrity evidence.

## 10. Worker/profile/project routing

Profile routing is public as a generic mechanism, not as an operator-specific profile list.

A worker enrolls with:

- worker identity;
- Chrome profile directory name supplied by that installation;
- extension version/capabilities;
- heartbeat state.

Root work may be assigned among eligible workers. Follow-ups inherit the parent worker/profile/tab/conversation binding.

Project routing maps enrolled profiles to validated canonical ChatGPT Project URLs. Public defaults contain no private project or profile mapping.

## 11. Concurrency

Retain the production bounded worker pool.

Independent root tasks may run in parallel up to the configured limit (production code supports 1–10 extension workers). Follow-ups sharing one conversation remain serialized around their parent affinity and Send boundary.

A worker/account with explicit rate-limit evidence can be quarantined without destroying global queue progress.

## 12. GitHub publication boundary

`webai implement` retains production GitHub handoff protections without a private owner default.

When an origin exists:

- it must parse as an exact `github.com/owner/repository` transport;
- authoritative `gh repo view` metadata must match that identity;
- visibility must satisfy the private-publication contract;
- URL rewrite/pushurl/hook tricks are neutralized;
- the exact captured commit is pushed to an explicit branch ref;
- the remote ref is verified at the same SHA before dispatch.

When origin does not exist, repository creation is allowed only when `WEBAI_GITHUB_ORG` is explicitly configured with a valid GitHub owner.

No operator/private owner is built into the public source.

## 13. Installation architecture

Windows is the primary public Native Messaging target.

The public installer deploys:

- the production Rust binary family;
- the production TypeScript extension runner;
- a credentialed local Core configuration on `127.0.0.1:8765`;
- Native Messaging host `com.webai.dispatch`;
- the stable unpacked extension ID derived from the public manifest key;
- command shims that start Core on demand without a private production supervisor.

Node.js 24+ is required for the first-party TypeScript runner. Source builds additionally require Rust/cargo.

The installer does not create or copy a browser profile. The user loads the unpacked extension in a profile they own and enrolls that profile from the extension popup.

## 14. Privacy and release audit

Publication safety is enforced independently from code simplification.

The release audit rejects:

- known private source/deployment identifiers;
- personal user-directory paths;
- high-confidence live credential formats;
- non-example email addresses;
- browser state databases/files;
- private App/profile/account defaults.

Security tests deliberately contain synthetic bearer/key/cookie/PEM shapes. These fixtures stay in the repository because they verify scanners/redaction; the audit exempts only narrowly named test files.

A passing heuristic audit is necessary but not sufficient. Release review also inspects the staged file list and binary strings.

## 15. Verification gates

A parity change is not releasable until these pass:

```bash
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets

cd runner
npm run typecheck
npm test

python scripts/audit_public.py
```

The runner/browser suite is especially important: it contains hundreds of regression tests derived from production failures. Deleting a regression test to simplify publication requires a concrete proof that the behavior is private-only rather than browser reliability.

## 16. Current parity status

The sanitized extraction currently contains production `core`, `gate`, `executor`, `runner`, Native Messaging implementation, and browser extension.

Verified on the Mac parity workspace during extraction:

- Rust workspace check passes;
- Clippy with `-D warnings` passes after private control-plane removal;
- Core all-target tests pass, including credential and docs contracts;
- production runner/browser suite passes 377/377 after generic App/profile fixtures;
- public privacy audit passes;
- private LocalJob, command-bus GitHub dispatch, Goal, MCP host-exec authorization, private App identity, private profile defaults, private GitHub owner defaults, and personal paths are absent from the public source graph.

## 17. Final Windows parity gate

Before replacing the existing public alpha, overlay the **current Windows production browser files**, including any uncommitted production debug fixes, onto the sanitized extraction.

At minimum compare/overlay the current production versions of:

```text
browser-extension/model-picker-policy.js
browser-extension/service-worker.js
browser-extension/service-worker-expression.test.mjs
```

Then reapply only the sanitization deltas required for generic App/profile/private-boundary behavior. Do not overwrite current production fixes with the older remote branch.

After the overlay:

1. rerun all Rust and Node/browser tests on Windows;
2. build release binaries;
3. run source privacy audit;
4. scan release-binary strings for private identifiers/paths;
5. install with the public installer;
6. verify Native Messaging and fixed extension ID;
7. enroll a user-controlled Chrome profile;
8. run live `webai ask` Chat/Pro/XHigh checks;
9. exercise attachment, Project, follow-up, and generated-artifact paths where available;
10. publish only after the remote branch/tag SHA and release asset hashes are verified.

## 18. Release policy

The earlier minimal alpha is a prototype and must not be treated as the parity baseline.

The next release is cut from the sanitized production extraction after the Windows parity gate. Future production browser fixes should be upstreamed to this public core when they are generic, so private WebAI becomes "public core + private extensions" rather than a permanently divergent implementation.
