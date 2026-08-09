# Chrome Web Store status

- `bootstrap_ready`: yes
- `store_item_created`: no
- `store_extension_id`: unassigned
- `submission_ready`: no
- `initial_visibility`: Unlisted

The next state transition requires a Chrome Web Store publisher account: upload `dist/webai-browser-bridge-chrome-store-bootstrap-0.0.1.zip` in Developer Dashboard, then copy the Dashboard public key and run `scripts/set-chrome-store-key.py`.

Until `chrome-store/store-public-key.txt` and `chrome-store/store-extension-id.txt` exist and validate, `scripts/package-chrome-store.py` refuses to build a submission-ready package.
