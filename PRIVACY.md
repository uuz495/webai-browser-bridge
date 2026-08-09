# Privacy Policy — WebAI Browser Bridge

Effective date: August 10, 2026

WebAI Browser Bridge is a local Chrome extension that connects the user-installed WebAI CLI companion application to the user's own signed-in ChatGPT browser session. Its single purpose is to carry user-authorized WebAI tasks to ChatGPT in Chrome and return task-bound results and generated artifacts to the local companion application.

## Data the extension handles

When the user explicitly consents and enables the bridge, the extension may handle only data needed for that purpose:

- prompts, instructions, and files that the user asks WebAI to submit;
- visible ChatGPT page content needed to confirm the submitted user turn, model state, generation state, and corresponding assistant result;
- ChatGPT conversation URLs and tab identifiers needed to resume or verify the same task;
- generated-file names, download URLs, response metadata, and hashes needed to recover and verify artifacts requested by the user;
- first-party ChatGPT or OAI request metadata and session-bound request headers transiently needed to retrieve a generated artifact in the user's existing authenticated session;
- local bridge settings such as consent state, worker enrollment, concurrency, task/tab bindings, recovery state, and submission ledger records.

The extension is scoped to ChatGPT and its first-party generated-file hosts. It does not monitor general browsing activity.

## How data is used

Data is used only to provide the user-facing WebAI bridge functions: submit an authorized task, verify that it was submitted at most once, monitor the corresponding ChatGPT response, recover the same task after browser or extension interruption, download requested generated artifacts, and return those results to the local WebAI companion application.

The extension does not use user data for advertising, profiling, credit decisions, sale, or unrelated analytics.

## Where data goes

Task data is sent to ChatGPT through the user's own signed-in browser session because that is the service the user asked the extension to operate. Task results are sent through Chrome Native Messaging to the WebAI companion application running on the same computer.

The project does not operate a developer analytics server, advertising service, or remote telemetry collector. The extension does not send task content to the developer.

## Authentication information

The extension does not ask for, store, or transmit the user's ChatGPT password. For generated-file recovery, it may transiently observe first-party request headers or session-bound URLs that Chrome already uses for the signed-in ChatGPT session. Those values are used only in memory for the requested artifact operation and are not sent to the developer or written into public logs.

## Local storage and retention

Chrome extension storage contains only operational bridge state. The local companion application may persist task receipts, recovery evidence, result files, and downloaded artifacts on the user's computer. Users control those local files and can remove them by uninstalling WebAI or deleting its local state directory.

Revoking consent in the extension disables the automatic bridge. Uninstalling the extension removes Chrome-managed extension storage according to Chrome behavior.

## Human access and sharing

The developer does not receive or routinely have human access to user task content. User data is not sold or shared for advertising. Data is transferred to ChatGPT only as necessary to perform the task requested by the user, and to the local WebAI companion application on the same computer.

## Limited Use

The extension's use of information received from Chrome APIs is limited to providing and improving the single user-facing WebAI browser-bridge purpose described above. The project does not use or transfer that information for personalized advertising, unrelated profiling, or other unrelated purposes.

## Security

The extension limits host access to ChatGPT and first-party generated-file hosts, uses task-bound identifiers and an at-most-once submission ledger, and communicates with the local companion application through Chrome Native Messaging. Public release builds are audited to exclude credentials, browser profiles, cookies, private logs, and machine-specific private data.

## Changes

If the extension's data practices materially change, the disclosure, consent version, Store privacy declarations, and this policy must be updated before the new behavior is enabled.

## Contact

Non-sensitive privacy questions may be opened as a GitHub issue in the public repository. Security issues or reports containing sensitive data should use the repository's GitHub Security Advisories instead of a public issue.
