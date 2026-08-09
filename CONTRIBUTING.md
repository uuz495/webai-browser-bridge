# Contributing

`plan.md` is the authoritative development line. The project preserves production WebAI browser reliability rather than optimizing for minimum code size.

Changes that weaken task identity, credential boundaries, at-most-once submission, model provenance, worker/profile correlation, attachment/artifact integrity, or recovery semantics require explicit design justification and regression tests.

Before opening a pull request:

```bash
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets

cd runner
npm install --ignore-scripts
npm run typecheck
npm test
cd ..

python scripts/audit_public.py
```

Do not submit real browser/session data, private account/profile mappings, personal paths, production logs, credentials, cookies, screenshots, or private MCP/control-plane material. Use synthetic fixtures.

When fixing a browser regression, add or retain a focused test that captures the failure mode. Avoid "simplifying" a production fallback unless there is evidence the fallback is obsolete and the replacement is live-validated.
