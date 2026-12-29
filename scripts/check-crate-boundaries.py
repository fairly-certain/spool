#!/usr/bin/env python3
"""Enforce the strict Spool workspace crate DAG via `cargo metadata`.

    check-crate-boundaries.py
    check-crate-boundaries.py --self-test
"""

from __future__ import annotations

import json
import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent


def is_rune(name: str) -> bool:
    return name.startswith("rune")


def check_metadata(metadata: dict) -> list[str]:
    """Return boundary violation messages for a `cargo metadata --no-deps --format-version 1` dict."""
    errors: list[str] = []
    packages = metadata.get("packages")
    if not isinstance(packages, list):
        return ["cargo metadata output is missing a 'packages' list"]

    for pkg in sorted(packages, key=lambda p: p.get("name", "")):
        crate = pkg.get("name")
        deps = pkg.get("dependencies", [])
        if not isinstance(crate, str) or not isinstance(deps, list):
            errors.append(f"malformed package entry in cargo metadata: {pkg!r}")
            continue

        for dep in deps:
            dep_name = dep.get("name")
            if not isinstance(dep_name, str):
                errors.append(f"{crate}: malformed dependency entry {dep!r}")
                continue
            kind = dep.get("kind") or "normal"
            label = f"{crate} -> {dep_name} ({kind})"

            if crate == "spool-protocol":
                if (
                    dep_name in {"rusqlite", "clap", "rustix"}
                    or is_rune(dep_name)
                    or dep_name.startswith("spool-")
                ):
                    errors.append(f"{label}: spool-protocol must not depend on {dep_name}")
            elif crate == "spool-core":
                if dep_name.startswith("spool-") and dep_name != "spool-protocol":
                    errors.append(
                        f"{label}: spool-core may only depend on spool-protocol internally"
                    )
                elif dep_name in {"rusqlite", "rustix"} or is_rune(dep_name):
                    errors.append(f"{label}: spool-core must not depend on {dep_name}")
            elif crate == "spool-store":
                if is_rune(dep_name) or dep_name in {
                    "spool-engine",
                    "spool-cli",
                    "spool-desktop-backend",
                    "spool-desktop",
                    "spool-android",
                }:
                    errors.append(f"{label}: spool-store must not depend on {dep_name}")
            elif crate == "spool-engine":
                if is_rune(dep_name) or dep_name in {
                    "rusqlite",
                    "spool-store",
                    "spool-cli",
                    "spool-desktop-backend",
                    "spool-desktop",
                    "spool-android",
                }:
                    errors.append(f"{label}: spool-engine must not depend on {dep_name}")
            elif crate == "spool-cli" and (
                is_rune(dep_name)
                or dep_name in {"spool-desktop-backend", "spool-desktop", "spool-android"}
            ):
                errors.append(f"{label}: spool-cli must not depend on {dep_name}")
            elif crate == "spool-desktop-backend" and (
                is_rune(dep_name) or dep_name in {"spool-cli", "spool-desktop", "spool-android"}
            ):
                errors.append(f"{label}: spool-desktop-backend must not depend on {dep_name}")
            elif crate == "spool-android" and dep_name in {
                "rusqlite",
                "rustix",
                "spool-store",
                "spool-engine",
                "spool-cli",
                "spool-desktop-backend",
                "spool-desktop",
            }:
                errors.append(
                    f"{label}: spool-android is a thin client and must not depend on {dep_name}"
                )

    return errors


def _meta(deps_by_crate: dict[str, list[tuple[str, str | None]]]) -> dict:
    return {
        "packages": [
            {
                "name": crate,
                "dependencies": [{"name": dep, "kind": kind} for dep, kind in deps],
            }
            for crate, deps in deps_by_crate.items()
        ]
    }


def self_test() -> None:
    valid = _meta(
        {
            "spool-protocol": [("serde", None), ("serde_json", "dev"), ("uuid", None)],
            "spool-core": [("spool-protocol", None), ("thiserror", None), ("url", None)],
            "spool-store": [("rusqlite", None), ("spool-protocol", None), ("tempfile", "dev")],
            "spool-engine": [
                ("rustix", None),
                ("spool-core", None),
                ("spool-protocol", None),
            ],
            "spool-cli": [
                ("clap", None),
                ("spool-core", None),
                ("spool-engine", None),
                ("spool-protocol", None),
                ("spool-store", None),
            ],
            "spool-desktop-backend": [
                ("spool-core", None),
                ("spool-engine", None),
                ("spool-protocol", None),
                ("spool-store", None),
            ],
            "spool-desktop": [
                ("rune", None),
                ("rune-kit", None),
                ("spool-core", None),
                ("spool-desktop-backend", None),
                ("spool-engine", None),
                ("spool-protocol", None),
                ("spool-store", None),
            ],
            "spool-android": [
                ("rune", None),
                ("rune-http", None),
                ("rune-kit", None),
                ("rune-theme-opencode", None),
                ("spool-core", None),
                ("spool-protocol", None),
            ],
        }
    )
    assert check_metadata(valid) == [], check_metadata(valid)

    bad_cases = [
        ("spool-protocol", "rusqlite", None),
        ("spool-protocol", "rune", None),
        ("spool-protocol", "rune-kit", "dev"),
        ("spool-protocol", "clap", None),
        ("spool-protocol", "rustix", None),
        ("spool-protocol", "spool-core", None),
        ("spool-core", "spool-store", None),
        ("spool-core", "spool-engine", None),
        ("spool-core", "rusqlite", None),
        ("spool-core", "rune-kit", None),
        ("spool-core", "rustix", None),
        ("spool-store", "rune-theme-opencode", None),
        ("spool-store", "spool-engine", None),
        ("spool-store", "spool-cli", None),
        ("spool-store", "spool-desktop-backend", None),
        ("spool-store", "spool-desktop", None),
        ("spool-engine", "rusqlite", None),
        ("spool-engine", "rune", None),
        ("spool-engine", "spool-store", None),
        ("spool-engine", "spool-cli", None),
        ("spool-engine", "spool-desktop-backend", None),
        ("spool-engine", "spool-desktop", "dev"),
        ("spool-cli", "rune", None),
        ("spool-cli", "rune-kit", "build"),
        ("spool-cli", "spool-desktop-backend", None),
        ("spool-cli", "spool-desktop", None),
        ("spool-cli", "spool-android", None),
        ("spool-desktop-backend", "rune", None),
        ("spool-desktop-backend", "rune-kit", "dev"),
        ("spool-desktop-backend", "spool-cli", None),
        ("spool-desktop-backend", "spool-desktop", None),
        ("spool-desktop-backend", "spool-android", None),
        ("spool-android", "spool-engine", None),
        ("spool-android", "spool-store", None),
        ("spool-android", "spool-cli", None),
        ("spool-android", "spool-desktop-backend", None),
        ("spool-android", "spool-desktop", None),
        ("spool-android", "rusqlite", None),
        ("spool-android", "rustix", None),
    ]
    for crate, dep, kind in bad_cases:
        errors = check_metadata(_meta({crate: [(dep, kind)]}))
        assert len(errors) == 1, (crate, dep, kind, errors)

    print("check-crate-boundaries: self-test ok")


def load_metadata() -> dict:
    proc = subprocess.run(
        [
            "cargo",
            "metadata",
            "--manifest-path",
            str(ROOT / "Cargo.toml"),
            "--no-deps",
            "--format-version",
            "1",
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        sys.stderr.write(proc.stderr)
        sys.exit(proc.returncode or 1)
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        sys.exit(f"check-crate-boundaries: invalid cargo metadata JSON: {exc}")


def main() -> int:
    if sys.argv[1:] == ["--self-test"]:
        self_test()
        return 0
    if sys.argv[1:]:
        sys.exit("Usage: check-crate-boundaries.py [--self-test]")
    errors = check_metadata(load_metadata())
    if errors:
        print("\n".join(errors), file=sys.stderr)
        print(f"check-crate-boundaries: {len(errors)} violation(s)", file=sys.stderr)
        return 1
    print("check-crate-boundaries: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
