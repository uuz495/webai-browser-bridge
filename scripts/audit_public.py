#!/usr/bin/env python3
"""Fail-closed heuristic audit for obvious sensitive data in the public tree."""
from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SELF = Path(__file__).resolve()
MAX_TEXT_BYTES = 2 * 1024 * 1024

TEXT_SUFFIXES = {
    ".md", ".txt", ".json", ".jsonl", ".toml", ".yaml", ".yml", ".py", ".ps1",
    ".js", ".mjs", ".cjs", ".ts", ".tsx", ".rs", ".html", ".css", ".sh", ".cmd",
    ".bat", ".xml", ".ini", ".cfg", ".conf", ".gitignore", ".gitattributes",
}

SUSPICIOUS_NAMES = re.compile(
    r"(?i)(cookie|credential|secret|token|password|private[-_ ]?key|login data|history\.sqlite|session)"
)

PATTERNS = [
    ("windows-user-path", re.compile(r"(?i)\b[A-Z]:[\\/]Users[\\/][^\\/\s]+")),
    ("mac-user-path", re.compile(r"/Users/[^/\s]+")),
    ("linux-home-path", re.compile(r"/home/[^/\s]+")),
    ("absolute-windows-path", re.compile(r"(?i)\b[A-Z]:\\(?!\\)[^\r\n`]+")),
    ("email", re.compile(r"\b[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}\b", re.I)),
    ("github-token", re.compile(r"\bgh[opsu]_[A-Za-z0-9_]{20,}\b")),
    ("openai-like-key", re.compile(r"\bsk-[A-Za-z0-9_-]{20,}\b")),
    ("bearer-token", re.compile(r"(?i)\bBearer\s+[A-Za-z0-9._~+/-]{12,}=*")),
    ("private-key", re.compile(r"-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----")),
]

# Private-source terms are intentionally kept out of normal public files. Build the strings here
# so this audit script can still detect accidental copies without matching its own source text.
PRIVATE_TERMS = [
    "Yuyu" + "ko",
    "Poly" + "market",
    "Profile " + "19",
    "329" + "56",
    "miku" + "miku0202",
]

ALLOW_EMAILS = set()


def tracked_files() -> list[Path]:
    try:
        out = subprocess.check_output(
            ["git", "-C", str(ROOT), "ls-files", "-co", "--exclude-standard", "-z"],
            stderr=subprocess.DEVNULL,
        )
        values = [item for item in out.decode("utf-8", "replace").split("\0") if item]
        return [ROOT / item for item in values]
    except Exception:
        return [p for p in ROOT.rglob("*") if p.is_file() and ".git" not in p.parts]


def is_text_candidate(path: Path) -> bool:
    if path == SELF:
        return False
    if path.stat().st_size > MAX_TEXT_BYTES:
        return False
    if path.name in {"README", "LICENSE", "NOTICE"}:
        return True
    return path.suffix.lower() in TEXT_SUFFIXES or path.name.startswith(".")


def main() -> int:
    findings: list[str] = []
    for path in tracked_files():
        if not path.exists() or not path.is_file() or ".git" in path.parts:
            continue
        rel = path.relative_to(ROOT).as_posix()
        if SUSPICIOUS_NAMES.search(path.name) and rel not in {"docs/PRIVACY_BOUNDARY.md"}:
            findings.append(f"suspicious-filename: {rel}")
        if not is_text_candidate(path):
            continue
        try:
            text = path.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        for label, pattern in PATTERNS:
            for match in pattern.finditer(text):
                value = match.group(0)
                if label == "email" and value in ALLOW_EMAILS:
                    continue
                line = text.count("\n", 0, match.start()) + 1
                findings.append(f"{label}: {rel}:{line}: {value[:120]}")
        for term in PRIVATE_TERMS:
            if term.lower() in text.lower():
                findings.append(f"private-source-term: {rel}: contains forbidden private-source term")

    if findings:
        print("PUBLIC AUDIT FAILED")
        for item in findings:
            print(f"- {item}")
        return 1

    print("PUBLIC AUDIT PASSED: no heuristic findings")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
