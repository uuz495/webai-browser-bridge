#!/usr/bin/env python3
from __future__ import annotations
import argparse, base64, hashlib, re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
STORE = ROOT / "chrome-store"

def extension_id(der: bytes) -> str:
    digest = hashlib.sha256(der).digest()[:16]
    return ''.join(chr(ord('a') + int(n,16)) for b in digest for n in f'{b:02x}')

def read_public_key(path: Path) -> bytes:
    raw = path.read_text(encoding='utf-8').strip()
    raw = re.sub(r'-----BEGIN PUBLIC KEY-----|-----END PUBLIC KEY-----|\s+', '', raw)
    return base64.b64decode(raw, validate=True)

def main() -> int:
    ap=argparse.ArgumentParser()
    ap.add_argument('--public-key', required=True, type=Path)
    args=ap.parse_args()
    der=read_public_key(args.public_key)
    key_b64=base64.b64encode(der).decode('ascii')
    store_id=extension_id(der)
    dev_id=(STORE/'dev-extension-id.txt').read_text(encoding='utf-8').strip()
    (STORE/'store-public-key.txt').write_text(key_b64+'\n', encoding='utf-8')
    (STORE/'store-extension-id.txt').write_text(store_id+'\n', encoding='utf-8')
    print(f'Store identity saved: {store_id}')
    print(f'Development/unpacked identity remains: {dev_id}')
    print('Rebuild the Windows companion release so Native Messaging allows both origins.')
    return 0

if __name__ == '__main__': raise SystemExit(main())
