#!/usr/bin/env python3
from __future__ import annotations
import argparse, base64, hashlib, json, shutil, zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EXT = ROOT / "browser-extension"
STORE = ROOT / "chrome-store"
DIST = ROOT / "dist"
RUNTIME_FILES = [
    "manifest.json", "service-worker.js", "popup.html", "popup.css", "popup.js",
    "bridge-pool.js", "chatgpt-ui-interruptions.js", "mini-route-circuit.js",
    "model-picker-policy.js", "submission-ledger.js", "surface-adapter.js",
]

def extension_id(key_b64: str) -> str:
    digest = hashlib.sha256(base64.b64decode(key_b64)).digest()[:16]
    return ''.join(chr(ord('a') + int(n, 16)) for b in digest for n in f'{b:02x}')

def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--allow-dev-key", action="store_true", help="build a non-submission candidate before the Store public key is allocated")
    args = ap.parse_args()
    base_manifest = json.loads((EXT / "manifest.json").read_text(encoding="utf-8"))
    version = base_manifest["version"]
    public_key_file = STORE / "store-public-key.txt"
    store_id_file = STORE / "store-extension-id.txt"
    submission_ready = public_key_file.is_file() and store_id_file.is_file()
    if submission_ready:
        store_key = public_key_file.read_text(encoding="utf-8").strip()
        store_id = store_id_file.read_text(encoding="utf-8").strip()
        if extension_id(store_key) != store_id:
            raise SystemExit("Store public key does not derive the checked-in Store extension ID")
        base_manifest["key"] = store_key
        suffix = f"chrome-store-{version}"
    else:
        if not args.allow_dev_key:
            raise SystemExit("Store Item ID is not allocated yet. Upload the bootstrap ZIP, save the Dashboard public key with set-chrome-store-key.py, then rebuild the real Store package.")
        suffix = f"chrome-store-candidate-dev-id-{version}"
    stage = DIST / suffix
    if stage.exists(): shutil.rmtree(stage)
    stage.mkdir(parents=True)
    for rel in RUNTIME_FILES:
        if rel == "manifest.json":
            (stage / rel).write_text(json.dumps(base_manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        else:
            shutil.copy2(EXT / rel, stage / rel)
    shutil.copytree(EXT / "icons", stage / "icons")
    DIST.mkdir(exist_ok=True)
    out = DIST / f"webai-browser-bridge-{suffix}.zip"
    if out.exists(): out.unlink()
    with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for path in sorted(stage.rglob("*")):
            if path.is_file(): zf.write(path, path.relative_to(stage).as_posix())
    sha = hashlib.sha256(out.read_bytes()).hexdigest()
    out.with_suffix(out.suffix + ".sha256").write_text(f"{sha}  {out.name}\n", encoding="utf-8")
    print(out)
    print(sha)
    print("submission_ready=" + str(submission_ready).lower())
    return 0

if __name__ == "__main__": raise SystemExit(main())
