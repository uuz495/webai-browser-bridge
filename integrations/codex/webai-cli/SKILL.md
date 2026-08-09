---
name: webai-cli
description: Use the local WebAI CLI to ask, research, inspect, or review work through the user's authenticated browser AI session.
---

# WebAI CLI

Use the installed `webai` command as the single public entry point.

- Plain question or second-opinion analysis: `webai ask`.
- Explicit model: `webai ask --model chat|pro|xhigh`.
- Files: repeat `--attach <path>`.
- ChatGPT Project: `--project <name-or-url>`.
- Developer Mode App: `--model xhigh --app <name>`.
- GitHub/Drive evidence loop: `webai research`.
- Existing conversation read-only inspection: `webai inspect`.
- Repository review/change workflow: `webai implement`.

Treat the selected model/Project/App as a contract. On failure, return the typed WebAI error instead of silently substituting a different route. Do not pass credentials or secret material unless the user explicitly intends to send it to the web model.
