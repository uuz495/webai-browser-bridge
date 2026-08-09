# Architecture

WebAI separates a credentialed durable task runtime from volatile browser-surface automation. The production-parity public extraction keeps that separation so a ChatGPT UI change does not redefine task identity, recovery, or artifact integrity.

```text
CLI / integration
       |
       | service bearer
       v
WebAI Core (loopback HTTP + durable registry)
       |
       | runner task + task capability
       v
TypeScript runner
       |
       | durable extension bridge
       v
Native Messaging host <--> Chrome MV3 extension
                              |
                              | typed CDP/UI operations
                              v
                           ChatGPT
```

## Credential boundaries

Core does not grant authority merely because a request originated on localhost.

Task submission requires the daemon service-token / **service bearer**. After admission, Core mints a task-scoped capability; reads and task-specific operations use `X-WebAI-Task-Capability`. Operator routes use the separate operator bearer.

Any relay in front of Core authenticates the caller independently, strips client-provided authorization and forwarded-identity headers, and authenticates to Core with its own service credential. The relay never forwards the client `Authorization`, `X-Forwarded-For`, `Forwarded`, or related identity header as authority to Core.

The Native Messaging host is a separate browser boundary. The extension can issue only the host's versioned typed protocol messages. Page-provided task data cannot supply arbitrary host commands.

## Task and Send identity

Each logical browser task carries durable identities including task ID, nonce, model profile, and prompt digest. Extension worker claims are atomic and bound to an enrolled worker/profile contract.

A claim is not evidence that Send occurred. Immediately before the trusted browser Send action, the extension durably commits its submission ledger entry. Recovery then follows these rules:

1. no ledger entry: a claimed task may be eligible for bounded pre-submit recovery;
2. committed/submitted ledger entry: never blindly resend;
3. reopen or reuse the task-bound tab/conversation and recover the original user/assistant turn pair;
4. if the outcome remains ambiguous, surface a typed error rather than create a duplicate user turn.

## Browser worker

Provider-specific browser logic owns only browser behavior. It contains the accumulated production fallbacks for:

- composer detection/cleanup;
- Chat, Pro, and Extra High model selection;
- current model-menu and power-tier UI variants;
- strict Pro Activity evidence;
- mini-route circuit state and controlled XHigh replacement;
- Developer Mode App and connector selection;
- attachments and upload readiness;
- canonical conversation identity and follow-up reuse;
- artifact/download discovery and authenticated byte capture;
- transient ChatGPT dialogs, account cooldown evidence, MV3 detach, tab loss, and surface drift.

These paths are deliberately tested rather than replaced by a simplified selector set.

## Runner and artifacts

The TypeScript runner stages attachments, enforces upload/archive gates, invokes the extension bridge, waits for terminal browser evidence, and normalizes the result into task-local files. Generated objects are typed, SHA-256 hashed, and assistant-turn bound.

The text answer and downloadable artifacts are separate result axes: a valid task-bound answer is not discarded merely because an optional report is unavailable, and an artifact is not accepted without its own integrity and turn binding.

## Profiles, Projects, and concurrency

Profile affinity is a generic mechanism, not a built-in private profile. Workers enroll with their actual Chrome profile directory and capability/version evidence. Root tasks can be balanced across eligible workers; follow-ups inherit the parent worker/profile and canonical conversation.

Project routing is likewise data-driven. A worker/profile may have a validated canonical ChatGPT Project route. The public defaults do not pre-authorize any private account or profile.

Independent root tasks may use bounded parallel browser workers. Tasks belonging to one conversation remain serialized around their parent affinity and Send boundary.

## Public/private boundary

The public extraction includes the WebAI CLI, Core task runtime, gate library, runner, Native Messaging implementation, browser extension, and regression tests needed for the browser workflow.

It does not include a private MCP server, private App identity, private Goal/Autopilot runtime, operator account mappings, production command-bus configuration, production supervisors, credentials, browser profile contents, or deployment evidence.
