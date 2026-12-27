#!/usr/bin/env python3
"""Reject Cargo path dependencies that resolve outside the Spool checkout."""

from __future__ import annotations

import pathlib
import sys
import tempfile
from collections.abc import Iterator
from typing import Any

import tomllib


def iter_paths(table: dict[str, Any]) -> Iterator[tuple[str, str]]:
    for name, value in table.items():
        if name == "path" and isinstance(value, str):
            yield ("path", value)
        if name == "git" and isinstance(value, str) and value.startswith("file://"):
            yield ("git", value)
        if isinstance(value, dict):
            yield from iter_paths(value)


def check_repo(root: pathlib.Path) -> list[str]:
    failures: list[str] = []
    for manifest in sorted(root.rglob("Cargo.toml")):
        if manifest.relative_to(root).parts[0] in {".git", "target"}:
            continue
        with manifest.open("rb") as file:
            for kind, value in iter_paths(tomllib.load(file)):
                if kind == "git":
                    failures.append(
                        f"{manifest.relative_to(root)}: {value} uses local file:// git source"
                    )
                elif not (manifest.parent / value).resolve().is_relative_to(root.resolve()):
                    failures.append(f"{manifest.relative_to(root)}: {value} leaves the checkout")
    return failures


def self_test() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        repo = pathlib.Path(tmp) / "repo"
        crate_dir = repo / "crates" / "demo"
        sibling_dir = repo / "crates" / "core"
        crate_dir.mkdir(parents=True)
        sibling_dir.mkdir(parents=True)
        (sibling_dir / "Cargo.toml").write_text('[package]\nname = "core"\n', encoding="utf-8")

        # Valid in-repo relative path passes.
        (crate_dir / "Cargo.toml").write_text(
            '[package]\nname = "demo"\n[dependencies]\ncore = { path = "../core" }\n',
            encoding="utf-8",
        )
        assert check_repo(repo) == [], f"unexpected failure: {check_repo(repo)}"

        # Escaping path dependency fails.
        (crate_dir / "Cargo.toml").write_text(
            '[package]\nname = "demo"\n[dependencies]\next = { path = "../../../other" }\n',
            encoding="utf-8",
        )
        errs = check_repo(repo)
        assert any("leaves the checkout" in e for e in errs), errs

        # file:// git source fails.
        (crate_dir / "Cargo.toml").write_text(
            '[package]\nname = "demo"\n[dependencies]\n'
            'ext = { git = "file:///tmp/other" }\n',
            encoding="utf-8",
        )
        errs = check_repo(repo)
        assert any("file://" in e for e in errs), errs

    print("check-path-deps: self-test ok")


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        self_test()
        return 0
    root = pathlib.Path(__file__).resolve().parents[1]
    failures = check_repo(root)
    if failures:
        sys.exit("\n".join(failures))
    print("check-path-deps: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
