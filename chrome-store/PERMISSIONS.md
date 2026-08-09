# Chrome Web Store permission justifications

The Store package requests only permissions exercised by current user-facing functionality.

- `debugger`: attaches Chrome DevTools Protocol to the specific WebAI-owned ChatGPT task tab. Used for trusted text insertion/clicks, read-only DOM probes, model/surface checks, upload/download coordination, and task-bound recovery. It is not used to inspect unrelated tabs.
- `nativeMessaging`: communicates with the user-installed WebAI companion application on the same computer for task claim/completion, local artifact staging, and worker enrollment.
- `tabs`: opens, selects, reuses, and closes only ChatGPT task tabs and resolves task/tab identity during recovery.
- `storage`: stores local consent, enrollment, task/tab bindings, model cooldown state, and the durable at-most-once submission ledger.
- `alarms`: wakes the Manifest V3 service worker at a bounded cadence while the user has explicitly enabled the automatic bridge.
- `webRequest`: temporarily observes first-party ChatGPT/OAI generated-file request metadata for the active task so authenticated generated artifacts can be recovered and verified without relying on the browser Save As dialog.

Host access is limited to `https://chatgpt.com/*` and `https://*.oaiusercontent.com/*`.

`declarativeNetRequest` and `declarativeNetRequestFeedback` were removed before Store submission because current runtime code does not use them.
