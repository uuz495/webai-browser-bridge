# WebAI Browser Bridge

WebAI Browser Bridge is the public, sanitized core of the production WebAI CLI: a durable local runtime that lets CLI agents use an authenticated AI web session as a tool while preserving task identity, browser recovery, model provenance, attachments, generated artifacts, and at-most-once submission semantics.

The public codebase intentionally keeps the production browser/debug paths. It is not a minimal browser macro. Provider DOM details remain replaceable, while task lifecycle and recovery are durable.

## What is included

The public CLI surface is built around the same production components:

```text
Codex / Claude / shell
        |
        v
webai / webai-ask / webai-research / webai-inspect / webai-implement
        |
        v
credentialed local WebAI Core
        |
        +--> durable registry / retries / conversation identity / artifacts
        |
        v
TypeScript runner
        |
        v
Chrome Native Messaging host <--> Manifest V3 browser worker
        |
        v
ChatGPT surface
```

The extraction retains, among other things:

- strict Chat / Pro / Extra High routing and visible model-picker fallbacks;
- Pro Activity provenance and explicit mismatch/unverified outcomes;
- the mini-route circuit breaker and bounded Pro-to-XHigh fallback;
- durable task IDs, nonces, prompt digests, worker claims, and submission ledgers;
- commit-before-Send and no blind resend after an ambiguous submission;
- MV3 suspension, tab loss, canonical conversation reopen, and submitted-task recovery;
- root/follow-up tab affinity and task-bound user/assistant turn pairing;
- attachments, carrier packing, upload safety checks, Projects, and connector activation;
- generated Markdown/ZIP capture, authenticated download recovery, hashing, and artifact verification;
- worker enrollment, profile affinity, project routing, account cooldown evidence, and bounded multi-tab concurrency;
- read-only conversation inspection and the production browser regression suite.

Private MCP adapters, private deployment state, private account defaults, production supervisor configuration, credentials, browser profiles, and operator-specific data are not part of this repository.

## CLI

Typical calls are:

```powershell
webai ask "Explain this repository"
webai ask "Review this design" --model pro
webai ask "Think deeply about this" --model xhigh
webai ask "Inspect these inputs" --attach evidence.json --attach notes.md
webai ask "Work inside this ChatGPT Project" --project "My Project"
webai ask "Use the selected Developer Mode App" --app "Example App"
webai research "Synthesize the evidence" --github owner/repository
webai inspect --url "https://chatgpt.com/c/<conversation-id>"
webai implement --mode review --worktree . --task "Review this repository" --no-apply
```

`--app NAME` is a generic typed Developer Mode App binding. It is not tied to a bundled private App. Required-App turns remain XHigh-only and require exact assistant-turn-bound selection evidence.

## Security and API credentials

The local HTTP API is credentialed even when bound to localhost. CLI helpers normally manage these credentials for the user; direct API clients must follow the same contract.

- task submission uses the daemon **service bearer**;
- task-specific status/result operations use `X-WebAI-Task-Capability` returned for that task;
- operator-only routes use the **operator bearer**;
- relay/gateway code must strip client-supplied forwarding identity and use its own service credential. It never forwards the client `Authorization`, `X-Forwarded-*`, or equivalent identity headers as Core authority.

A direct submission therefore looks like this shape, with locally generated values rather than hard-coded secrets:

```bash
curl -X POST http://127.0.0.1:8765/v1/tasks \
  -H "Authorization: Bearer $WEBAI_SERVICE_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"provider":"chatgpt","model":"chatgpt-thinking-max","prompt":"Explain this design","intent":"ask","one_shot":true}'
```

Subsequent task-bound reads use the returned capability, for example:

```bash
curl http://127.0.0.1:8765/v1/tasks/$TASK_ID/result \
  -H "X-WebAI-Task-Capability: $TASK_CAPABILITY"
```

See `docs/ARCHITECTURE.md` and `SECURITY.md` for the trust boundaries.

## Browser reliability model

The browser Send boundary is durable. Before an automatic trusted click, the extension commits a record bound to the logical task, nonce, and prompt SHA-256. Recovery distinguishes a claim from evidence of submission; a committed or submitted task is inspected/reopened rather than blindly sent again.

The final result is bound to the original submitted user turn and its assistant response. Later manual or diagnostic turns may contribute provenance diagnostics but do not replace the already completed task answer.

## Setup status

The current parity branch is being prepared from production source. Windows remains the primary extension/Native Messaging target; the TypeScript runner also contains the production macOS browser backend and guarded Hammerspoon paste path used by regression tests.

Use `config.example.toml` as the configuration reference. Public defaults enable upload secret detection and define no pre-authorized browser profile.

## Development verification

Core and browser tests are intentionally extensive:

```bash
cargo test --workspace --all-targets
cd runner
npm install --ignore-scripts
npm run typecheck
npm test
```

The browser suite exercises real failure history: model-menu drift, stale composer state, delayed upload readiness, MV3 detaches, tab loss, ambiguous sends, persistence drift, Activity UI changes, connector rendering changes, generated-file download variants, worker routing, and retry/idempotency boundaries.

## Chrome Web Store

The extension includes a Chrome Web Store packaging and review track under `chrome-store/`. Store releases use the same production browser code as the GitHub build, with unused permissions removed, versioned local-data consent, a public privacy policy, reviewer test instructions, and a minimal runtime-only Store ZIP. Until the first Store review is published, GitHub releases continue to support **Load unpacked** installation.

Run `python scripts/validate-chrome-store.py` and `python scripts/package-chrome-store-bootstrap.py` before the first Dashboard upload. The GitHub/unpacked extension keeps its existing development ID; after the Dashboard allocates the Store public key, `scripts/set-chrome-store-key.py` records a separate Store ID and the Windows Native Messaging installer allows both origins. Only then does `python scripts/package-chrome-store.py` produce a submission-ready Store ZIP.

## Privacy boundary

Before publication, source and release artifacts must be checked for personal paths, account/profile defaults, credentials, browser state, private deployment identifiers, and private MCP/control-plane material. Security-test fixtures containing deliberately fake token/key/cookie shapes are retained because they verify the scanners themselves.

See `docs/PRIVACY_BOUNDARY.md`.

## License

WebAI Browser Bridge is licensed under the MIT License. See `LICENSE`.
