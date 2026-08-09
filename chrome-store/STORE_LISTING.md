# Chrome Web Store listing

## Name

WebAI Browser Bridge

## Summary

Connect your local WebAI CLI to your signed-in ChatGPT tab with task-bound recovery and artifact handling.

## Detailed description

WebAI Browser Bridge connects the WebAI command-line companion application on your computer to your own signed-in ChatGPT tab in Chrome.

The extension is designed for developer workflows where a local CLI needs to submit a user-authorized prompt or attachment to ChatGPT and receive the corresponding task-bound answer or generated artifact back on the same computer.

Main capabilities:

- task-bound prompt submission with an at-most-once Send boundary;
- Chat, Pro, and Extra High model routing with explicit provenance and fail-closed mismatch handling;
- attachments and ChatGPT Project routing;
- recovery after extension service-worker suspension, tab loss, or browser interruption;
- follow-up conversation reuse and task/tab affinity;
- generated Markdown/ZIP artifact capture and hash verification;
- bounded parallel tabs in an explicitly enrolled Chrome profile;
- local Native Messaging transport to the WebAI companion application.

The extension accesses ChatGPT page content only while performing an authorized WebAI task. It does not monitor general browsing, run ads, collect analytics for the developer, or send task content to a developer-operated telemetry service.

Provider limits and safety controls are respected. Rate-limit evidence causes cooldown or fail-closed behavior; the extension is not designed to bypass CAPTCHA, safety guardrails, usage restrictions, or other protective measures.

Requires the open-source WebAI companion application and a user-managed signed-in ChatGPT account. WebAI Browser Bridge is an independent project and is not affiliated with or endorsed by OpenAI.

## Category

Developer Tools

## Visibility for initial release

Unlisted

## Privacy policy URL

``https://github.com/uuz495/webai-browser-bridge/blob/main/PRIVACY.md``

## Required listing assets

- Store icon: `browser-extension/icons/icon128.png`
- Small promo: `chrome-store/assets/small-promo-440x280.png`
- Screenshot: `chrome-store/assets/popup-640x400.png` (generated from the real extension popup)
