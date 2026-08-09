# Public Repository Privacy Boundary

This repository is intended to be publishable without exposing operator-specific information.

Never commit:

- credentials, tokens, cookies, passwords, private keys, or authentication headers;
- Chrome profile directories, browser databases, session exports, or login artifacts;
- personal email addresses, private account identifiers, or private contact details;
- user home-directory paths or private workspace paths;
- private hostnames, tunnel URLs, production ports/endpoints, or deployment topology;
- model conversation transcripts from real user sessions;
- production screenshots, logs, crash evidence, or forensic material;
- private MCP configuration, private autonomous workflows, or private project state.

Examples and fixtures must use synthetic identifiers and relative paths.

Before every public push or release:

```powershell
python scripts/audit_public.py
```

A finding must be investigated rather than automatically suppressed. The audit is a guardrail, not proof that a release contains no sensitive information.
