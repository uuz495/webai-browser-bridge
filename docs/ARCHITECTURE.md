# Architecture

The project separates durable task transport from provider-specific browser behavior.

```text
CLI/integration
    |
    v
local runtime ---- durable state
    ^                   |
    | Native Messaging  |
    v                   v
Chrome extension -> surface adapter -> AI web UI
```

The local runtime owns task identity, queue state, claim correlation, and terminal result acceptance. The extension owns browser interaction. A surface adapter owns provider-specific DOM/CDP behavior.

The protocol boundary is intentionally typed: task payloads describe intent such as prompt text and requested model. They do not carry arbitrary JavaScript, arbitrary CDP commands, or arbitrary host commands.

See [`../plan.md`](../plan.md) for the authoritative implementation sequence.
