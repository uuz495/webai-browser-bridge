# Chrome Web Store reviewer test instructions

WebAI Browser Bridge is a companion extension. The Chrome extension receives tasks from the open-source WebAI CLI through Chrome Native Messaging; it does not ask for ChatGPT credentials.

## Setup

1. Use Windows 10/11 with Google Chrome and Node.js 24+.
2. Download the matching WebAI Windows release from this repository and run `scripts\install-windows.ps1`.
3. Install this Chrome Web Store item.
4. Open the extension popup. Read the local-data disclosure, check the consent box, and save consent.
5. Enter a non-Default Chrome profile directory name, enroll the profile, and enable the automatic bridge.
6. Open ChatGPT in the same Chrome profile and sign in with any reviewer-controlled account that has access to the model being tested.

No developer-provided ChatGPT credentials are required or available; the extension intentionally operates only in the reviewer's own signed-in browser session.

## Basic checks

- Click **Ping native host**. Expected: `ok: true`.
- Click **Check daemon health**. Expected: a healthy local Core response.
- Click **Run check** while a signed-in ChatGPT tab is open. Expected: read-only composer/model/surface information; no prompt is submitted.

## End-to-end task

From PowerShell:

```powershell
webai ask "Reply with exactly: bridge works" --model chat
```

Expected: one user turn is submitted in the enrolled ChatGPT profile and the matching assistant reply returns to the CLI.

## Privacy/reversibility

Use **Revoke consent & disable bridge** in the popup. The automatic bridge must remain disabled until consent is granted again.
