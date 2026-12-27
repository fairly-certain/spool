#!/usr/bin/env python3
"""Static public-repository hygiene checks for Spool.

Walks all tracked/working text files in the repository (skipping build artifacts and binary
formats) and enforces generic leak-prevention patterns without embedding private identifiers in
public source:

  1. No real Tailscale tailnet suffixes (`*.tail<hex>.ts.net`; use `*.example.ts.net`).
  2. No Apple signing identities embedding developer emails or 10-char Team IDs.
  3. No real local `/Users/<name>/` or `/home/<name>/` paths outside safe placeholder names.
  4. Optional local-only private denylist loaded from `$SPOOL_PRIVATE_DENYLIST` or
     `~/.config/spool/hygiene-denylist.txt` (never checked into this repository).

Run with `--self-test` to verify planted violations are caught and clean fixtures pass.
"""

from __future__ import annotations

import os
import pathlib
import re
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent

SKIP_DIRS = frozenset(
    {
        ".git",
        "target",
        "__pycache__",
        ".ruff_cache",
        ".claude",
        "node_modules",
    }
)

SKIP_FILES = frozenset(
    {
        "Cargo.lock",
    }
)

BINARY_SUFFIXES = frozenset(
    {
        ".png",
        ".jpg",
        ".jpeg",
        ".webp",
        ".gif",
        ".ico",
        ".icns",
        ".pdf",
        ".so",
        ".a",
        ".dylib",
        ".dll",
        ".exe",
        ".zst",
        ".gz",
        ".zip",
        ".sqlite",
        ".db",
        ".bin",
        ".pyc",
        ".ttf",
        ".otf",
        ".woff",
        ".woff2",
        ".mp4",
        ".mkv",
        ".webm",
        ".mp3",
        ".m4a",
    }
)

SELF_EXCLUDED_FILES = frozenset(
    {
        "scripts/check-public-hygiene.py",
    }
)

TAILNET_HOST_RE = re.compile(r"\.tail[0-9a-f]{4,}\.ts\.net\b", re.IGNORECASE)
APPLE_SIGN_ID_RE = re.compile(
    r"(?:Apple Development|Developer ID Application):[^\"\n]*\([A-Z0-9]{10}\)"
)
HOME_PATH_RE = re.compile(r"(?<![A-Za-z0-9_])/(?:Users|home)/([A-Za-z0-9._-]+)(?=/|\b)")

SAFE_HOME_USERS = frozenset(
    {
        "alex",
        "alice",
        "ana",
        "bob",
        "carol",
        "ci",
        "dev",
        "example",
        "guest",
        "me",
        "name",
        "person",
        "runner",
        "someone",
        "spool",
        "test",
        "ubuntu",
        "user",
        "username",
        "vscode",
        "you",
    }
)


def load_private_denylist(override_path: pathlib.Path | None = None) -> list[str]:
    """Load optional developer-local denylist terms (one literal per line, `#` comments)."""
    path = override_path
    if path is None:
        env = os.environ.get("SPOOL_PRIVATE_DENYLIST", "").strip()
        if env:
            path = pathlib.Path(env).expanduser()
        else:
            default = pathlib.Path.home() / ".config/spool/hygiene-denylist.txt"
            if default.is_file():
                path = default
    if path is None or not path.is_file():
        return []
    terms: list[str] = []
    for raw in path.read_text(encoding="utf-8", errors="ignore").splitlines():
        line = raw.strip()
        if line and not line.startswith("#"):
            terms.append(line)
    return terms


def _is_binary_bytes(raw: bytes) -> bool:
    return b"\x00" in raw[:8192]


def check_text(
    text: str,
    rel_path: str,
    private_terms: list[str] | None = None,
) -> list[str]:
    errors: list[str] = []
    lower_terms = [(t, t.lower()) for t in (private_terms or ())]

    for lineno, line in enumerate(text.splitlines(), start=1):
        host = TAILNET_HOST_RE.search(line)
        if host:
            errors.append(
                f"{rel_path}:{lineno}: private Tailscale tailnet suffix {host.group(0)!r} "
                "(use *.example.ts.net)"
            )

        sign = APPLE_SIGN_ID_RE.search(line)
        if sign:
            errors.append(
                f"{rel_path}:{lineno}: hardcoded Apple signing identity {sign.group(0)[:24]}..."
            )

        for home_match in HOME_PATH_RE.finditer(line):
            user = home_match.group(1)
            if user.lower() not in SAFE_HOME_USERS:
                errors.append(
                    f"{rel_path}:{lineno}: real local home path {home_match.group(0)!r} "
                    "(use a placeholder like /Users/alice or /home/user)"
                )

        if lower_terms:
            lower_line = line.lower()
            for orig, needle in lower_terms:
                if needle in lower_line:
                    errors.append(
                        f"{rel_path}:{lineno}: matched local private denylist term "
                        f"({len(orig)} chars)"
                    )
    return errors


def _iter_repo_files(root: pathlib.Path) -> list[pathlib.Path]:
    files: list[pathlib.Path] = []
    for dirpath, dirnames, filenames in os.walk(root):
        base = pathlib.Path(dirpath)
        dirnames[:] = sorted(d for d in dirnames if d not in SKIP_DIRS)
        for name in sorted(filenames):
            if name in SKIP_FILES:
                continue
            path = base / name
            if path.is_symlink() or path.suffix.lower() in BINARY_SUFFIXES:
                continue
            files.append(path)
    return files


def run_all(
    root: pathlib.Path,
    private_terms: list[str] | None = None,
) -> tuple[list[str], int]:
    errors: list[str] = []
    scanned = 0
    terms = load_private_denylist() if private_terms is None else private_terms

    for path in _iter_repo_files(root):
        rel = path.relative_to(root).as_posix()
        if rel in SELF_EXCLUDED_FILES:
            continue
        raw = path.read_bytes()
        if _is_binary_bytes(raw):
            continue
        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError:
            continue
        errors.extend(check_text(text, rel, terms))
        scanned += 1

    return errors, scanned


def self_test() -> None:
    clean = (
        'url = "https://spool-host.example.ts.net:8445"\n'
        'path = "/Users/alice/Documents/video.mp4"\n'
        'linux = "/home/user/.local/bin/spool"\n'
    )
    assert check_text(clean, "README.md") == [], (
        f"false positive: {check_text(clean, 'README.md')}"
    )

    assert check_text('u = "https://box.tail12ab3.ts.net:8445"', "a.rs") != []
    assert (
        check_text('s = "Apple Development: dev@example.org (AB12CD34EF)"', "a.sh") != []
    )
    assert check_text('p = "/Users/jdoe/Development/spool"', "a.rs") != []
    assert check_text('p = "/home/jdoe-work/spool"', "a.rs") != []

    with tempfile.TemporaryDirectory() as tmp:
        tmp_root = pathlib.Path(tmp)
        (tmp_root / "crates/demo").mkdir(parents=True)
        (tmp_root / "crates/demo/lib.rs").write_text(clean, encoding="utf-8")
        (tmp_root / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
        (tmp_root / "crates/demo/shot.png").write_bytes(
            b"\x89PNG\r\n\x1a\n.tail12ab3.ts.net\x00"
        )
        (tmp_root / "crates/demo/libdemo.a").write_bytes(b"!<arch>\n.tail12ab3.ts.net")

        errs, scanned = run_all(tmp_root, private_terms=[])
        assert errs == [], f"unexpected errors: {errs}"
        assert scanned == 2, f"expected 2 scanned files, got {scanned}"

        (tmp_root / "crates/demo/leak.rs").write_text(
            'let host = "https://box.tail9f01a.ts.net";\n', encoding="utf-8"
        )
        errs, _ = run_all(tmp_root, private_terms=[])
        assert any("leak.rs" in e and "tailnet suffix" in e for e in errs), errs

        denylist = tmp_root / "private-deny.txt"
        denylist.write_text("# local only\nsynthetic-secret-handle\n", encoding="utf-8")
        loaded = load_private_denylist(denylist)
        assert loaded == ["synthetic-secret-handle"]
        assert check_text('val x = "SYNTHETIC-SECRET-HANDLE"', "x.rs", loaded) != []

    print("check-public-hygiene: self-test ok")


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        self_test()
        return 0
    errors, scanned = run_all(ROOT)
    if errors:
        for err in errors:
            print(f"check-public-hygiene: {err}", file=sys.stderr)
        return 1
    print(f"check-public-hygiene: ok ({scanned} files checked)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
