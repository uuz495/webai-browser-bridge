#!/usr/bin/env python3
from __future__ import annotations
import base64, hashlib, json, re, sys
from pathlib import Path
import struct

ROOT = Path(__file__).resolve().parents[1]
EXT = ROOT / "browser-extension"
DEV_ID = (ROOT / "chrome-store" / "dev-extension-id.txt").read_text(encoding="utf-8").strip()
ALLOWED_PERMISSIONS = {"debugger", "alarms", "nativeMessaging", "storage", "tabs", "webRequest"}
ALLOWED_HOSTS = {"https://chatgpt.com/*", "https://*.oaiusercontent.com/*"}
RUNTIME_FILES = {
    "manifest.json", "service-worker.js", "popup.html", "popup.css", "popup.js",
    "bridge-pool.js", "chatgpt-ui-interruptions.js", "mini-route-circuit.js",
    "model-picker-policy.js", "submission-ledger.js", "surface-adapter.js",
}

def chrome_id(key_b64: str) -> str:
    digest = hashlib.sha256(base64.b64decode(key_b64)).digest()[:16]
    return ''.join(chr(ord('a') + int(n, 16)) for b in digest for n in f'{b:02x}')

def fail(msg: str) -> None:
    raise SystemExit(f"STORE VALIDATION FAILED: {msg}")

def main() -> int:
    m = json.loads((EXT / "manifest.json").read_text(encoding="utf-8"))
    if m.get("manifest_version") != 3: fail("Manifest V3 required")
    if set(m.get("permissions", [])) != ALLOWED_PERMISSIONS: fail(f"permission set drifted: {m.get('permissions')}")
    if set(m.get("host_permissions", [])) != ALLOWED_HOSTS: fail(f"host permissions drifted: {m.get('host_permissions')}")
    if "declarativeNetRequest" in m.get("permissions", []) or "declarativeNetRequestFeedback" in m.get("permissions", []): fail("unused declarativeNetRequest permissions returned")
    if chrome_id(m["key"]) != DEV_ID: fail(f"development manifest key ID {chrome_id(m['key'])} != expected {DEV_ID}")
    for size in (16,32,48,128):
        rel = m.get("icons", {}).get(str(size))
        if not rel: fail(f"missing {size}px icon manifest entry")
        data = (EXT / rel).read_bytes()
        if data[:8] != b"\x89PNG\r\n\x1a\n" or len(data) < 24:
            fail(f"icon is not PNG: {rel}")
        width, height = struct.unpack(">II", data[16:24])
        if (width, height) != (size, size): fail(f"bad icon dimensions {rel}: {(width,height)}")
    html = (EXT / "popup.html").read_text(encoding="utf-8")
    for src in re.findall(r'<script[^>]+src=["\']([^"\']+)', html, flags=re.I):
        if re.match(r'(?i)https?://', src): fail(f"remote script is not allowed: {src}")
    runtime_text = '\n'.join((EXT / f).read_text(encoding='utf-8', errors='replace') for f in RUNTIME_FILES if f.endswith(('.js','.html','.css','.json')))
    for pattern in (r'importScripts\s*\(\s*["\']https?://', r'import\s*\(\s*["\']https?://'):
        if re.search(pattern, runtime_text, flags=re.I): fail("remote hosted code reference is not allowed")
    for bad in ("captcha bypass", "cloudflare bypass", "stealth fingerprint", "account farming", "rate-limit bypass", "safety guardrail bypass"):
        if bad in runtime_text.lower(): fail(f"prohibited bypass behavior marker present: {bad}")
    assets = ROOT / "chrome-store" / "assets"
    for rel, expected in (("small-promo-440x280.png", (440,280)), ("popup-640x400.png", (640,400))):
        data = (assets / rel).read_bytes()
        if data[:8] != b"\x89PNG\r\n\x1a\n" or len(data) < 24: fail(f"listing asset is not PNG: {rel}")
        width, height = struct.unpack(">II", data[16:24])
        if (width, height) != expected: fail(f"bad listing asset dimensions {rel}: {(width,height)}")
    if not (ROOT / "PRIVACY.md").is_file(): fail("root PRIVACY.md is required for Store publication")
    if len(m.get("name", "")) > 75: fail("manifest name exceeds Store limit")
    if len(m.get("description", "")) > 132: fail("manifest description exceeds Store limit")
    installer = (ROOT / "scripts" / "install-windows.ps1").read_text(encoding="utf-8")
    doctor = (ROOT / "scripts" / "doctor-windows.ps1").read_text(encoding="utf-8")
    if DEV_ID not in installer or DEV_ID not in doctor: fail("development Native Messaging extension ID binding drifted")
    for required in ('$ExtensionIds = @($DevExtensionId)', 'store-extension-id.txt', 'allowed_origins = @($ExtensionIds'):
        if required not in installer: fail(f"installer lost dual-ID Native Messaging logic: {required}")
    for required in ('$ExtensionIds = @($DevExtensionId)', 'store-extension-id.txt', '$missingOrigins'):
        if required not in doctor: fail(f"doctor lost dual-ID Native Messaging verification: {required}")
    store_key_file = ROOT / "chrome-store" / "store-public-key.txt"
    store_id_file = ROOT / "chrome-store" / "store-extension-id.txt"
    if store_key_file.exists() != store_id_file.exists(): fail("Store public key/ID files must appear together")
    store_id = "unassigned"
    if store_key_file.exists():
        store_key = store_key_file.read_text(encoding="utf-8").strip()
        store_id = store_id_file.read_text(encoding="utf-8").strip()
        if not re.fullmatch(r"[a-p]{32}", store_id): fail("Store extension ID has invalid shape")
        if chrome_id(store_key) != store_id: fail("Store public key does not derive Store extension ID")
        if "store-extension-id.txt" not in installer or "store-extension-id.txt" not in doctor:
            fail("companion scripts do not support Store ID alongside development ID")
    print(f"STORE VALIDATION PASSED: version={m['version']} dev_id={DEV_ID} store_id={store_id} permissions={len(ALLOWED_PERMISSIONS)}")
    return 0

if __name__ == '__main__': raise SystemExit(main())
