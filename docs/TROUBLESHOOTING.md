# Troubleshooting

## `webai` cannot reach Core

Run `scripts\doctor-windows.ps1`. The command shim normally starts `webai-dispatch-core` on demand at `127.0.0.1:8765`. If Core fails readiness, run the binary from a terminal to inspect stderr and confirm Node 24+ plus the configured runner path exist.

## Native host unavailable

Re-run `scripts\install-windows.ps1`, reload the unpacked extension, and verify the unpacked development extension ID is `oglpfnmmebpfejpldjfjnkhhiebjcdfi`. Store installs use the Store Item ID recorded in `chrome-store/store-extension-id.txt`; `doctor-windows.ps1` verifies that the Native Messaging manifest allows every configured ID.

## No enrolled workers

Open the extension popup in the Chrome profile you want to automate, enroll the current profile directory, enable the automatic bridge, and keep Chrome running.

## Authentication required

Sign in normally at `https://chatgpt.com/` in the enrolled profile. WebAI has no cookie-import path.

## Requested Pro / Extra High is unavailable

The runner uses visible UI and explicit provenance. Account entitlements/UI differ. An unavailable selection, visible mini route, or provenance mismatch is reported rather than silently accepted as the requested model.

## Submission ambiguity

Do not immediately resubmit the same logical prompt. A committed Send boundary may mean ChatGPT accepted the turn even if WebAI lost confirmation. The production recovery path reopens the task-bound tab/conversation and refuses a blind duplicate Send.

## Stale composer / UI interruption

The production extension refuses to overwrite unrelated drafts and contains bounded cleanup for known stale connector/App drafts and dismissible ChatGPT dialogs. If it still refuses, clear unrelated composer content manually and retry as a new task.

## Attachment failures

Check physical file size/count and archive structure. WebAI keeps provider upload ceilings, carrier packing, canonical archive validation, and upload-readiness checks. The error should identify whether the failure occurred before submission.
