# Security

## Scope

WebAI Browser Bridge controls a user-owned authenticated browser session and exposes a credentialed local task runtime. Security issues involving task identity, duplicate submission, task-capability bypass, worker/profile confusion, Native Messaging framing, unexpected browser access, attachment/archive validation, generated-artifact integrity, or credential exposure are in scope.

## Reporting

Use GitHub's private security-advisory mechanism for this repository when available. Do not include real credentials, cookies, browser profiles, private conversation content, or unrelated personal information in a report.

## Trust boundaries

- Localhost is not authorization. Task submission requires a service bearer; per-task operations require the task capability; operator routes require an operator bearer.
- Relays must strip caller-supplied authorization/forwarded-identity headers before authenticating to Core with their own service credential.
- Browser task payloads are typed. They cannot supply arbitrary JavaScript, arbitrary CDP commands, or arbitrary native host commands.
- The Native Messaging host accepts a versioned allowlisted request protocol and validates worker/task/nonce correlation.
- The browser Send boundary is committed durably before the trusted Send action. A post-commit ambiguity is never resolved by blindly resending the prompt.
- Browser sessions remain in the user's Chrome profile. The public workflow does not export cookies/passwords/browser databases.
- Private MCP/host-execution and command-bus control planes are deliberately absent from the public source graph.

## High-privilege functionality

`webai implement` can prepare/publish repository snapshots and apply validated changes when explicitly requested. GitHub publication uses exact repository identity, private visibility checks, isolated Git transport, and explicit ref/SHA verification. Review/no-apply modes should be used when writes are not intended.
