---
name: webai
description: Delegate a question, research task, conversation inspection, or repository review to the local WebAI CLI and return its task-bound result.
---

# WebAI

Call the installed `webai` executable rather than duplicating browser logic.

Examples:

```text
webai ask "<question>"
webai ask "<question>" --model pro
webai ask "<question>" --model xhigh --attach <file>
webai research "<task>" --github <owner/repository>
webai inspect --url <chatgpt-conversation-url>
webai implement --mode review --worktree <path> --task "<review>" --no-apply
```

Preserve explicit model, Project, App, attachment, and no-apply constraints. Surface typed failures instead of retrying with a weaker route unless the user requested a fallback.
