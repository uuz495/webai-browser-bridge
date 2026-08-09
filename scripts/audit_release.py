#!/usr/bin/env python3
"""Fail closed when a Windows release binary contains private builder identity."""
from __future__ import annotations

import re
import sys
from pathlib import Path

PRIVATE_TERMS = [
    "Yuyu" + "ko",
    "Poly" + "market",
    "Profile " + "19",
    "329" + "56",
    "miku" + "miku0202",
    "webai-browser-bridge-final-" + "20260809",
]
ALLOWED_WINDOWS_USER = "webai-builder"
USER_PATH = re.compile(rb"[A-Za-z]:\\Users\\([^\\\x00\r\n]{1,80})", re.I)


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: audit_release.py <binary-directory>", file=sys.stderr)
        return 2
    root = Path(sys.argv[1])
    if not root.is_dir():
        print(f"release directory not found: {root}", file=sys.stderr)
        return 2
    findings: list[str] = []
    binaries = sorted(root.glob("*.exe"))
    if not binaries:
        print(f"no .exe files found in {root}", file=sys.stderr)
        return 2
    for path in binaries:
        data = path.read_bytes()
        lower = data.lower()
        for term in PRIVATE_TERMS:
            needle = term.encode("utf-8").lower()
            if needle in lower:
                findings.append(f"private-term: {path.name}: {term}")
            wide = term.encode("utf-16le").lower()
            if wide in lower:
                findings.append(f"private-term-utf16: {path.name}: {term}")
        for match in USER_PATH.finditer(data):
            user = match.group(1).decode("utf-8", "replace")
            if user.lower() != ALLOWED_WINDOWS_USER.lower():
                findings.append(f"builder-user-path: {path.name}: {match.group(0).decode('utf-8','replace')}")
    if findings:
        print("RELEASE AUDIT FAILED")
        for finding in findings:
            print(f"- {finding}")
        return 1
    print(f"RELEASE AUDIT PASSED: {len(binaries)} binaries contain no private builder identity")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
