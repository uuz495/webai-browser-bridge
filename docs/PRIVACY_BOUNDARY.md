# Public Repository Privacy Boundary

The public repository is a sanitized extraction of production WebAI browser/CLI code. Sanitization removes private identity and control-plane material; it does **not** remove generic production debugging or recovery logic.

## Never publish

- credentials, bearer tokens, cookies, passwords, private keys, authentication headers, or secret files;
- Chrome profile contents, browser databases, cookie stores, login data, session exports, or local browser state;
- personal email addresses, account identifiers, phone/contact data, or user-specific directory paths;
- private repository names, private GitHub owner defaults, private hostnames, tunnel endpoints, or deployment topology;
- private Developer Mode App identities or prompt prefixes used only by a private MCP workflow;
- private MCP servers, MCP-to-host execution authorization, arbitrary LocalJob execution control planes, or private command-bus runtimes;
- private Goal/Autopilot runtime and supervisor configuration;
- operator-specific Chrome profile/account/project maps;
- real conversation transcripts, screenshots, production logs, crash dumps, or forensic evidence.

## What is intentionally public

Production-derived browser reliability code is not private merely because it came from debugging. The repository intentionally retains selectors, fallbacks, retry/recovery branches, model-routing logic, rate-limit circuits, attachment/download handling, worker/profile affinity mechanisms, submission ledgers, and regression tests.

## Synthetic security fixtures

Security tests intentionally contain fake credential-shaped strings (for example fake bearer tokens, PEM markers, or key-like values). These are required to verify secret scanning and redaction. They must use synthetic values and are exempted only in narrowly named security fixture files.

Generic paths such as `/Users/secret/...` may appear in redaction tests specifically to prove that path content is removed from user-facing error messages. Real personal paths are forbidden.

## Release process

Before every public commit intended for merge/release:

```bash
python scripts/audit_public.py
```

Then manually inspect the staged file list and run a second targeted search for private identifiers. For binary releases, inspect printable strings for personal paths/private identifiers in addition to hashing the assets.

A heuristic audit is a guardrail, not proof that a release is safe.
