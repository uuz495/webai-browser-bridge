#!/usr/bin/env python3
from __future__ import annotations
import hashlib, json, shutil, zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EXT = ROOT / "browser-extension"
DIST = ROOT / "dist"

def main() -> int:
    stage = DIST / "chrome-store-bootstrap"
    if stage.exists(): shutil.rmtree(stage)
    stage.mkdir(parents=True)
    manifest = {
        "manifest_version": 3,
        "name": "WebAI Browser Bridge",
        "version": "0.0.1",
        "description": "Bootstrap package used only to allocate the Chrome Web Store item key before the first reviewed release.",
        "icons": {"16":"icons/icon16.png","32":"icons/icon32.png","48":"icons/icon48.png","128":"icons/icon128.png"},
    }
    (stage / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    shutil.copytree(EXT / "icons", stage / "icons")
    DIST.mkdir(exist_ok=True)
    out = DIST / "webai-browser-bridge-chrome-store-bootstrap-0.0.1.zip"
    if out.exists(): out.unlink()
    with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for path in sorted(stage.rglob("*")):
            if path.is_file(): zf.write(path, path.relative_to(stage).as_posix())
    sha = hashlib.sha256(out.read_bytes()).hexdigest()
    out.with_suffix(out.suffix + ".sha256").write_text(f"{sha}  {out.name}\n", encoding="utf-8")
    print(out)
    print(sha)
    return 0

if __name__ == "__main__": raise SystemExit(main())
