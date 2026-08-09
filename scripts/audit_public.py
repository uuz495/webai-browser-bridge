#!/usr/bin/env python3
"""Fail-closed publication audit without deleting intentional security fixtures."""
from __future__ import annotations

import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SELF = Path(__file__).resolve()
MAX_TEXT_BYTES = 3 * 1024 * 1024

TEXT_SUFFIXES = {
    ".md", ".txt", ".json", ".jsonl", ".toml", ".yaml", ".yml", ".py", ".ps1",
    ".js", ".mjs", ".cjs", ".ts", ".tsx", ".rs", ".html", ".css", ".sh", ".cmd",
    ".bat", ".xml", ".ini", ".cfg", ".conf", ".lua", ".gitignore", ".gitattributes",
}

# These strings identify the private source/deployment and are forbidden everywhere outside this
# script. Build fragments so the scanner does not match its own source.
PRIVATE_TERMS = [
    "Yuyu" + "ko",
    "Poly" + "market",
    "Profile " + "19",
    "329" + "56",
    "miku" + "miku0202",
    "/Users/" + "suwen",
]

PERSONAL_WINDOWS_USER = re.compile(r"(?i)\b[A-Z]:[\\/]Users[\\/]([^\\/\s\"'`]+)")
PERSONAL_MAC_USER = re.compile(r"/Users/([^/\s\"'`]+)")
PERSONAL_LINUX_USER = re.compile(r"/home/([^/\s\"'`]+)")
GENERIC_USER_NAMES = {"secret", "example", "test", "runner", "user", "ci", "sandbox", "webai-builder"}

# High-confidence credential forms. Security scanners intentionally contain fake key shapes; those
# files are narrowly exempted below, while real provider/token prefixes remain forbidden globally.
CREDENTIAL_PATTERNS = [
    ("github-token", re.compile(r"\b(?:ghp|gho|ghs|ghu|github_pat)_[A-Za-z0-9_]{20,}\b")),
    ("openai-project-key", re.compile(r"\bsk-(?:proj|svcacct)-[A-Za-z0-9_-]{20,}\b")),
    ("aws-access-key", re.compile(r"\bAKIA[0-9A-Z]{16}\b")),
]

EMAIL_RE = re.compile(r"\b[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}\b", re.I)
SAFE_EMAIL_DOMAINS = {"example.com", "example.invalid", "github.com", "gitlab.com"}

# Exact browser/session database names must never be published as files. Source modules named
# cookies.ts/session.rs are code and are intentionally allowed.
FORBIDDEN_EXACT_FILENAMES = {"Cookies", "Login Data", "Local State", "History"}

# These files deliberately contain fake PEM/bearer/key-shaped values to verify redaction/scanning.
SECURITY_FIXTURE_FILES = {
    "gate/src/secret.rs",
    "gate/src/auth.rs",
    "gate/tests/security_logic.rs",
    "core/tests/gate_a_core_auth_enforcement.rs",
}
FAKE_SECRET_PATTERNS = [
    ("private-key", re.compile(r"-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----")),
    ("openai-like-key", re.compile(r"\bsk-[A-Za-z0-9_-]{20,}\b")),
    ("bearer-token", re.compile(r"(?i)\bBearer\s+[A-Za-z0-9._~+/-]{12,}=*")),
]


def files() -> list[Path]:
    out = subprocess.check_output(
        ["git", "-C", str(ROOT), "ls-files", "-co", "--exclude-standard", "-z"],
        stderr=subprocess.DEVNULL,
    )
    return [ROOT / item for item in out.decode("utf-8", "replace").split("\0") if item]


def is_text(path: Path) -> bool:
    if path == SELF or path.stat().st_size > MAX_TEXT_BYTES:
        return False
    return path.suffix.lower() in TEXT_SUFFIXES or path.name.startswith(".") or path.name in {"README", "LICENSE", "NOTICE"}


def line_no(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def main() -> int:
    findings: list[str] = []
    for path in files():
        if not path.exists() or not path.is_file() or ".git" in path.parts:
            continue
        rel = path.relative_to(ROOT).as_posix()
        if path.name in FORBIDDEN_EXACT_FILENAMES:
            findings.append(f"browser-state-file: {rel}")
        if not is_text(path):
            continue
        try:
            text = path.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue

        lower = text.lower()
        for term in PRIVATE_TERMS:
            if term.lower() in lower:
                findings.append(f"private-source-term: {rel}: contains forbidden private-source identifier")

        for label, pattern in CREDENTIAL_PATTERNS:
            for match in pattern.finditer(text):
                findings.append(f"{label}: {rel}:{line_no(text, match.start())}: {match.group(0)[:80]}")

        # Fake security fixture values are permitted only in the named scanner/auth test files.
        if rel not in SECURITY_FIXTURE_FILES:
            for label, pattern in FAKE_SECRET_PATTERNS:
                for match in pattern.finditer(text):
                    value = match.group(0)
                    # Documentation placeholders such as "Bearer $TOKEN" do not match this shape.
                    findings.append(f"{label}: {rel}:{line_no(text, match.start())}: {value[:80]}")

        for pattern, label in [
            (PERSONAL_WINDOWS_USER, "windows-user-path"),
            (PERSONAL_MAC_USER, "mac-user-path"),
            (PERSONAL_LINUX_USER, "linux-user-path"),
        ]:
            for match in pattern.finditer(text):
                username = match.group(1).lower()
                if username in GENERIC_USER_NAMES:
                    continue
                findings.append(f"{label}: {rel}:{line_no(text, match.start())}: {match.group(0)[:100]}")

        for match in EMAIL_RE.finditer(text):
            value = match.group(0)
            domain = value.rsplit("@", 1)[1].lower()
            if domain in SAFE_EMAIL_DOMAINS or domain.endswith(".invalid"):
                continue
            findings.append(f"email: {rel}:{line_no(text, match.start())}: {value}")

    if findings:
        print("PUBLIC AUDIT FAILED")
        for item in findings:
            print(f"- {item}")
        return 1
    print("PUBLIC AUDIT PASSED: private identifiers/credentials/browser state not found")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
