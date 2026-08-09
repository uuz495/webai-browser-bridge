# Chrome Web Store submission runbook

1. Run `python scripts/validate-chrome-store.py`.
2. Run `python scripts/package-chrome-store-bootstrap.py`.
3. In Chrome Developer Dashboard choose **Add new item** and upload the generated `0.0.1` bootstrap ZIP. **Do not publish or submit this bootstrap item for review.** Its only purpose is to allocate the permanent Store Item ID/public key.
4. In **Package**, note the Item ID and choose **View public key**. Save that public key as a PEM file.
5. Run `python scripts/set-chrome-store-key.py --public-key <file>`. This records the Store public key and Store ID under `chrome-store/` while leaving the existing GitHub/unpacked development ID unchanged.
6. Confirm `chrome-store/store-extension-id.txt` equals the Dashboard Item ID. Run the full tests and rebuild the Windows companion release. The installer will allow both the old development origin and the new Store origin in the Native Messaging manifest, so existing unpacked users are not forced to migrate.
7. Run `python scripts/package-chrome-store.py`. Without a synchronized Store key this command fails closed; after synchronization it produces the real Store package with the Store key overlaid only in the staged ZIP.
8. Upload that real package to the **same** Dashboard item, replacing the bootstrap package.
9. Fill **Store listing** from `STORE_LISTING.md`, upload the icon, small promo, and actual popup screenshot.
10. Fill **Privacy practices** from `PRIVACY_PRACTICES.md` and link the public `PRIVACY.md`.
11. Fill **Test instructions** from `TEST_INSTRUCTIONS.md`.
12. Set **Distribution → Visibility → Unlisted** for the initial reviewed release.
13. Submit the real package for review.

Do not submit for review until the Dashboard Item ID equals `chrome-store/store-extension-id.txt`, the real Store ZIP was built without `--allow-dev-key`, and the Windows Native Messaging manifest has been verified to allow both IDs.
