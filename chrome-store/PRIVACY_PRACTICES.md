# Chrome Web Store Privacy practices worksheet

Use this as a reviewer-facing worksheet when filling the Developer Dashboard. Match the Dashboard's current wording if labels differ.

## Single purpose

Connect the user-installed local WebAI CLI to the user's own signed-in ChatGPT tab so user-authorized tasks can be submitted, correlated with the correct assistant result, recovered after interruption, and returned to the same computer.

## Data types handled

Disclose the categories that cover these behaviors:

- Website content and resources: visible ChatGPT task/composer/assistant content and generated-file metadata required for the task.
- User-generated content / form data: prompts and files the user explicitly asks WebAI to submit.
- Web browsing activity: limited to ChatGPT and first-party generated-file URLs required to operate the active WebAI task. No general browsing history is collected.
- Authentication information: transient first-party session-bound request headers or URLs may be observed only when needed to retrieve a user-requested generated artifact. Passwords are never requested or stored.

## Uses

- Core functionality only.
- No advertising or retargeting.
- No sale of user data.
- No unrelated analytics or profiling.
- No developer-operated telemetry collection of prompt/answer content.
- No human reading of user task content by the developer as part of normal operation.

## Transfers

- To ChatGPT/OpenAI first-party endpoints because the user explicitly requested the task to run there.
- To the WebAI Native Messaging companion on the same computer.
- No transfer to a developer analytics or advertising backend.

## Limited Use certification

The data is used only for the extension's disclosed single purpose and related security/reliability operations. Provider safety controls and usage restrictions are not bypassed.
