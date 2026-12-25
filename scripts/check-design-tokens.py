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
SOURCE = ROOT / "crates" / "spool-desktop" / "src"
TEST = re.compile(r"^\s*#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
COLOUR = re.compile(r"\bColor::(?:s?rgba?(?:_u8)?|hex|from_\w+)\b|\bColor\s*\{\s*r\s*:")
NUMBER = r"(?<![\w.])\d+(?:\.\d*)?(?:_?f32)?"
SPACE = re.compile(
    r"\.(?P<call>p|px|py|pt|pb|pl|pr|m|mx|my|mt|mb|ml|mr|gap|gap_x|gap_y|radius|border|size|w|h"
    r"|min_w|max_w|min_h|max_h|width|height|text_size|font_size|lh|line_height|tracking"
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


def findings(name: str, text: str) -> list[str]:
    out = []
    for at, line in enumerate(text.splitlines(), start=1):
        if TEST.match(line):
            break
        code = line.split("//")[0]
        if COLOUR.search(code):
            out.append(f"{name}:{at}: a colour outside theme.rs: {line.strip()}")
        for call in SPACE.finditer(code):
            if number := literal(call["given"]):
                out.append(f"{name}:{at}: .{call['call']}({number}) is not from theme.rs")
        for call in TYPE.finditer(code):
            if number := literal(call["given"]):
                out.append(f"{name}:{at}: text size {number} is not from theme.rs")
    return out


def self_test() -> None:
    good = """
        row().gap(NEAR).px(INSET).min_h(0.0).radius(CARD_RADIUS).size(APP_ICON, APP_ICON)
        text(words).style(look.body()) // was .gap(6.0) and Color::srgb(1)
        list.len() > 60
        #[cfg(test)]
        el().gap(3.0)
    """
    assert findings("good.rs", good) == [], findings("good.rs", good)
    for bad in (
        "el().gap(6.0)",
        "el().size(18.0, SIDE)",
        "el().h(CARD_HEIGHT + 4.0)",
        "el().radius(9)",
        "TextStyle::new(13.5, STRONG)",
        "el().fill(Color::srgb(0xFF_00_00))",
        "el().fill(Color::srgba_u8(1, 2, 3, 4))",
        "Color { r: 1.0, g, b, a }",
    ):
        assert len(findings("bad.rs", bad)) == 1, bad
    print("check-design-tokens: self-test ok")


def main() -> int:
    if sys.argv[1:] == ["--self-test"]:
        self_test()
        return 0
    skip = {"theme.rs", "fixtures.rs", "tests.rs"}
    files = [pathlib.Path(a) for a in sys.argv[1:]] or [
        p for p in sorted(SOURCE.rglob("*.rs")) if p.name not in skip
    ]
    found = [f for path in files for f in findings(path.name, path.read_text(encoding="utf-8"))]
    print("\n".join(found) if found else "check-design-tokens: ok")
    if found:
        print(f"check-design-tokens: {len(found)} values belong in theme.rs", file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
