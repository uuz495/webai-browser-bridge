# WebAI Tab Bridge

This is the production-derived Manifest V3 browser worker used by the public WebAI extension transport. It deliberately contains the accumulated recovery/fallback paths from production rather than a minimal selector demo.

## Capabilities

The extension and Native Messaging bridge support:

- atomic worker claims and enrolled worker/profile contracts;
- 1–10 bounded root-task workers;
- serialized same-conversation follow-ups;
- Chat / Pro / Extra High model selection with current UI fallbacks;
- strict Pro Activity/provenance checks;
- mini-route/account-rate-limit circuit behavior;
- generic Developer Mode App selection and GitHub/Drive connector activation;
- ChatGPT Project routing;
- attachments and upload readiness;
- durable commit-before-Send submission ledger;
- MV3/tab/browser recovery without blind resend;
- canonical conversation reopen;
- task-bound user/assistant answer persistence;
- generated artifact discovery/download correlation.

The extension does not read/export browser cookies or passwords.

## Install on Windows

From the repository root:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\install-windows.ps1 -BuildRelease
```

Then:

1. Open `chrome://extensions` in the Chrome profile you want WebAI to use.
2. Enable **Developer mode**.
3. Select **Load unpacked** and choose the repository's `browser-extension` directory.
4. Open `https://chatgpt.com/` and sign in normally.
5. Open the WebAI Tab Bridge popup.
6. Enter/confirm this Chrome profile directory name, enroll the worker, and enable the automatic task bridge.
7. Choose the desired parallel worker count (1–10).
8. Run `scripts\doctor-windows.ps1`.

The public manifest carries a stable key; the unpacked extension ID is:

```text
oglpfnmmebpfejpldjfjnkhhiebjcdfi (GitHub/unpacked development ID)
```

The registered Native Messaging host is `com.webai.dispatch` and allows only that extension origin.

## Project routing

The production extension bridge supports per-profile ChatGPT Project routing. Routes are validated canonical ChatGPT Project URLs and are data/configuration, not hard-coded account defaults. A task with no Project route uses the normal ChatGPT root.

## Submission recovery

A claim does not prove that Send occurred. The extension's durable submission ledger is authoritative around the browser Send boundary. If a task was committed/submitted before a service-worker restart, recovery reopens/reuses the bound tab/conversation and observes the existing turn; it does not resend the prompt.

## Debugger permission

Chrome shows a debugger notification while `chrome.debugger` is attached. The worker attaches only for bounded task operations and detaches in cleanup paths. Task payloads cannot provide arbitrary CDP commands.
