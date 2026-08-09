# Contributing

Implementation follows [`plan.md`](plan.md). Changes that weaken task identity, at-most-once submission, result correlation, privacy boundaries, or typed browser/native interfaces require explicit design justification and tests.

Before opening a pull request:

```powershell
python scripts/audit_public.py
```

Do not submit real session data, personal paths, production logs, credentials, cookies, or screenshots from private accounts. Use synthetic fixtures.
