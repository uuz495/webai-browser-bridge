# WebAI Browser Bridge

WebAI Browser Bridge is a local tool for letting CLI agents call an AI web interface through a user-controlled Chrome profile and receive the task-bound result back through a durable local protocol.

The project is intentionally provider-adapter based. The first target surface is ChatGPT in Chrome, while the core task, claim, recovery, and result protocols are designed to remain independent of any particular page DOM.

## Status

This repository is a clean public scaffold. Implementation follows [`plan.md`](plan.md), which is the authoritative development plan.

Initial target:

```text
Codex / Claude / shell
        |
        v
     webai CLI
        |
        v
 local task runtime
        |
        v
 Native Messaging host
        |
        v
 Chrome extension
        |
        v
 AI web surface adapter
        |
        v
 task-bound answer
```

The first usable milestone is deliberately narrow:

```powershell
webai ask "Explain this design"
webai ask --model pro "Review this architecture for race conditions"
```

## Design priorities

- durable task identities and atomic worker claims;
- at-most-once browser submission across extension or browser-worker restarts;
- strict correlation between task, prompt, conversation, and returned answer;
- no credential, cookie, or browser-profile export;
- localhost/native-messaging boundaries by default;
- provider-specific DOM logic isolated behind surface adapters;
- thin integrations for Codex, Claude, and ordinary shell use.

## Repository boundary

This public project contains only generic tooling and documentation. It must not contain operator-specific MCP systems, production deployment records, browser profiles, credentials, personal paths, account routing, private research state, or machine-specific evidence.

See [`docs/PRIVACY_BOUNDARY.md`](docs/PRIVACY_BOUNDARY.md) and run:

```powershell
python scripts/audit_public.py
```

before every public release.

## Planned layout

```text
core/                 task lifecycle and durable protocol
cli/                  user-facing command line
runner/               task construction and result correlation
native-host/          Chrome Native Messaging host
browser-extension/    browser worker and surface adapters
protocol/             versioned task/claim/result contracts
integrations/codex/   thin Codex integration
integrations/claude/  thin Claude integration
scripts/              setup, diagnostics, and release audit
```

## Security model

The default public design assumes the browser session belongs to the user running the local tool. The bridge should never need to read or export cookies, passwords, API keys, or unrelated browser data. Native and browser capabilities must be narrowly typed rather than accepting arbitrary JavaScript, arbitrary CDP commands, or arbitrary host commands from remote task payloads.

See [`SECURITY.md`](SECURITY.md).

## License

A source license has not been selected yet. Public visibility does not grant additional reuse rights until a license is added.
