#!/usr/bin/env python3
"""Fail on a colour, size, space or radius written into a view instead of taken from `theme.rs`.

    check-design-tokens.py [FILE ...]      (default: every file in crates/spool-desktop/src)
    check-design-tokens.py --self-test

Adapted from Shelf's desktop check (originally from Somewhere's desktop check).
"""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
SOURCES = (
    ROOT / "crates" / "spool-desktop" / "src",
    ROOT / "crates" / "spool-android" / "src",
)
SKIP_REL_PATHS = {"theme.rs", "fixtures.rs", "tests.rs"}
CFG_TEST = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
INNER_CFG_TEST = re.compile(r"#\s*!\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
COLOUR = re.compile(r"\bColor::(?:s?rgba?(?:_u8)?|hex|from_\w+)\b|\bColor\s*\{\s*r\s*:")
NUMBER = r"(?<![\w.])\d+(?:\.\d*)?(?:_?f32)?"
SPACE = re.compile(
    r"\.(?P<call>p|px|py|pt|pb|pl|pr|padding|m|mx|my|mt|mb|ml|mr|gap|gap_x|gap_y|radius|border|size"
    r"|w|h|min_w|max_w|min_h|max_h|width|height|text_size|font_size|lh|line_height|tracking"
    r"|max_text_width)\((?P<given>[^()]*)\)"
)
TYPE = re.compile(r"\bTextStyle::new\((?P<given>[^()]*)\)")
FREE = {0.0}
"""Nothing is nothing, whatever the theme says."""


def literal(given: str) -> str | None:
    for number in re.findall(NUMBER, given):
        if float(re.sub(r"_?f32", "", number)) not in FREE:
            return number
    return None


def _is_raw_string_start(text: str, i: int) -> tuple[int, int] | None:
    """If a Rust raw string starts at `i`, return `(quote_index, hash_count)`."""
    ch = text[i]
    start = i
    if ch == "b" and i + 1 < len(text) and text[i + 1] == "r":
        if i > 0 and (text[i - 1].isalnum() or text[i - 1] == "_"):
            return None
        start = i + 2
    elif ch == "r":
        if i > 0 and (text[i - 1].isalnum() or text[i - 1] == "_"):
            return None
        start = i + 1
    else:
        return None
    j = start
    while j < len(text) and text[j] == "#":
        j += 1
    if j < len(text) and text[j] == '"':
        return (j, j - start)
    return None


def _consume_char_literal(text: str, i: int) -> int | None:
    """If a Rust char literal starts at `i`, return the index immediately after its closing quote."""
    n = len(text)
    if i + 2 >= n or text[i] != "'":
        return None
    if text[i + 1] == "\\":
        j = i + 2
        if j >= n:
            return None
        if text[j] == "x" and j + 3 < n and text[j + 3] == "'":
            return j + 4
        if text[j] == "u" and j + 1 < n and text[j + 1] == "{":
            close = text.find("}", j + 2)
            if close != -1 and close + 1 < n and text[close + 1] == "'":
                return close + 2
        if j + 1 < n and text[j + 1] == "'":
            return j + 2
        return None
    if text[i + 1] != "'" and text[i + 2] == "'":
        return i + 3
    return None


def strip_comments_and_tests(text: str) -> list[tuple[int, str, str]]:
    """Return `(lineno, original_line, code_line)` with comments and `#[cfg(test)]` items blanked.

    Comments and test-only items are replaced with spaces (preserving newlines) so string literals
    containing `//` or `}` are never corrupted, and production code after a `#[cfg(test)]` block
    or `#[cfg(test)] mod tests;` declaration is still scanned.
    """
    n = len(text)
    out: list[str] = []
    i = 0

    # `in_file_test` is set by `#![cfg(test)]`.
    # `pending_test` is set by `#[cfg(test)]` until we hit `;` or `{ ... }`.
    # `test_brace_depth` counts braces inside a `#[cfg(test)]` item body.
    in_file_test = False
    pending_test = False
    test_brace_depth = 0

    def emit(ch: str) -> None:
        if ch == "\n":
            out.append("\n")
        elif in_file_test or test_brace_depth > 0 or pending_test:
            out.append(" ")
        else:
            out.append(ch)

    while i < n:
        ch = text[i]

        # Line comment: // ... \n
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            i += 2
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue

        # Nested block comment: /* ... */
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if text[i] == "/" and i + 1 < n and text[i + 1] == "*":
                    depth += 1
                    out.append("  ")
                    i += 2
                elif text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    depth -= 1
                    out.append("  ")
                    i += 2
                else:
                    out.append("\n" if text[i] == "\n" else " ")
                    i += 1
            continue

        # Raw string literal: r"..." or r#"..."# or br#"..."#
        raw = _is_raw_string_start(text, i)
        if raw is not None:
            quote_idx, hashes = raw
            closer = '"' + ("#" * hashes)
            end = text.find(closer, quote_idx + 1)
            stop = n if end == -1 else end + len(closer)
            for k in range(i, stop):
                emit(text[k])
            i = stop
            continue

        # Normal string literal: "..."
        if ch == '"':
            emit(ch)
            i += 1
            while i < n:
                emit(text[i])
                if text[i] == "\\" and i + 1 < n:
                    i += 1
                    emit(text[i])
                elif text[i] == '"':
                    i += 1
                    break
                i += 1
            continue

        # Char literal (do not confuse with lifetimes like `'a`)
        char_end = _consume_char_literal(text, i)
        if char_end is not None:
            for k in range(i, char_end):
                emit(text[k])
            i = char_end
            continue

        # Detect inner `#![cfg(test)]` and outer `#[cfg(test)]` attributes.
        if not in_file_test and test_brace_depth == 0 and not pending_test and ch == "#":
            inner = INNER_CFG_TEST.match(text, i)
            if inner is not None:
                in_file_test = True
                for k in range(i, inner.end()):
                    out.append("\n" if text[k] == "\n" else " ")
                i = inner.end()
                continue
            outer = CFG_TEST.match(text, i)
            if outer is not None:
                pending_test = True
                for k in range(i, outer.end()):
                    out.append("\n" if text[k] == "\n" else " ")
                i = outer.end()
                continue

        # Track brace depth for `#[cfg(test)]` items (skipping strings/comments above).
        if test_brace_depth > 0:
            if ch == "{":
                test_brace_depth += 1
            elif ch == "}":
                test_brace_depth -= 1
            emit(ch)
            i += 1
            continue

        if pending_test:
            if ch == "{":
                test_brace_depth = 1
                pending_test = False
                emit(ch)
                i += 1
                continue
            if ch == ";":
                pending_test = False
                emit(ch)
                i += 1
                continue

        emit(ch)
        i += 1

    orig_lines = text.splitlines()
    code_lines = "".join(out).splitlines()
    return [
        (idx + 1, orig_lines[idx], code_lines[idx] if idx < len(code_lines) else "")
        for idx in range(len(orig_lines))
    ]


def findings(name: str, text: str) -> list[str]:
    out = []
    for at, line, code in strip_comments_and_tests(text):
        if COLOUR.search(code):
            out.append(f"{name}:{at}: a colour outside theme.rs: {line.strip()}")
        for call in SPACE.finditer(code):
            if number := literal(call["given"]):
                out.append(f"{name}:{at}: .{call['call']}({number}) is not from theme.rs")
        for call in TYPE.finditer(code):
            if number := literal(call["given"]):
                out.append(f"{name}:{at}: text size {number} is not from theme.rs")
    return out


def default_files(
    source_dirs: tuple[pathlib.Path, ...] = SOURCES,
) -> list[pathlib.Path]:
    out: list[pathlib.Path] = []
    for source_dir in source_dirs:
        if not source_dir.is_dir():
            continue
        out.extend(
            p
            for p in sorted(source_dir.rglob("*.rs"))
            if p.relative_to(source_dir).as_posix() not in SKIP_REL_PATHS
        )
    return out


def self_test() -> None:
    good = """
        row().gap(NEAR).px(INSET).padding(CARD_PAD).min_h(0.0).radius(CARD_RADIUS).size(APP_ICON, APP_ICON)
        text(words).style(look.body()) // was .gap(6.0) and Color::srgb(1)
        let url = "https://example.com/watch?v=1";
        /* .padding(99.0) Color::hex(0) */
        list.len() > 60
        #[cfg(test)]
        el().gap(3.0);
    """
    assert findings("good.rs", good) == [], findings("good.rs", good)
    for bad in (
        "el().gap(6.0)",
        "el().padding(12.0)",
        "el().size(18.0, SIDE)",
        "el().h(CARD_HEIGHT + 4.0)",
        "el().radius(9)",
        "TextStyle::new(13.5, STRONG)",
        "el().fill(Color::srgb(0xFF_00_00))",
        "el().fill(Color::srgba_u8(1, 2, 3, 4))",
        "Color { r: 1.0, g, b, a }",
        'let url = "https://example.com"; el().gap(6.0);',
        'let url = r#"https://example.com"#; el().padding(8.0);',
    ):
        found = findings("bad.rs", bad)
        assert len(found) == 1, (bad, found)

    after_test_mod = """
        #[cfg(test)]
        mod tests {
            fn helper() {
                let s = "}";
                el().gap(3.0);
                el().padding(10.0);
            }
        }
        fn prod() {
            el().padding(12.0);
        }
    """
    found = findings("after_mod.rs", after_test_mod)
    assert len(found) == 1 and ".padding(12.0)" in found[0], found

    after_test_decl = """
        #[cfg(test)]
        mod tests;
        fn main() {
            el().gap(8.0);
        }
    """
    found = findings("after_decl.rs", after_test_decl)
    assert len(found) == 1 and ".gap(8.0)" in found[0], found

    inner_test_file = """
        #![cfg(test)]
        fn helper() {
            el().gap(8.0);
        }
    """
    assert findings("inner_test.rs", inner_test_file) == []

    # Verify skip paths match relative to SOURCE, not basename alone.
    fake_source = pathlib.Path("/virtual/src")
    candidates = [
        fake_source / "theme.rs",
        fake_source / "fixtures.rs",
        fake_source / "tests.rs",
        fake_source / "ui" / "theme.rs",
        fake_source / "ui" / "queue.rs",
    ]
    kept = [
        p.relative_to(fake_source).as_posix()
        for p in candidates
        if p.relative_to(fake_source).as_posix() not in SKIP_REL_PATHS
    ]
    assert kept == ["ui/theme.rs", "ui/queue.rs"], kept

    print("check-design-tokens: self-test ok")


def display_name(path: pathlib.Path) -> str:
    try:
        return path.resolve().relative_to(ROOT).as_posix()
    except ValueError:
        return str(path)


def main() -> int:
    if sys.argv[1:] == ["--self-test"]:
        self_test()
        return 0
    files = [pathlib.Path(a) for a in sys.argv[1:]] or default_files()
    found = [
        f
        for path in files
        for f in findings(display_name(path), path.read_text(encoding="utf-8"))
    ]
    print("\n".join(found) if found else "check-design-tokens: ok")
    if found:
        print(f"check-design-tokens: {len(found)} values belong in theme.rs", file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
