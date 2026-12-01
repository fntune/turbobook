#!/usr/bin/env python3
"""Convert an ANSI terminal capture (for example `tmux capture-pane -e -p`)
into a standalone SVG image. Standard library only.

Usage:
    python3 scripts/ansi2svg.py capture.ansi docs/hero.svg --cols 100 --rows 22
    tmux capture-pane -e -p -t demo | python3 scripts/ansi2svg.py - docs/hero.svg
"""

from __future__ import annotations

import argparse
import html
import re
import sys
import unicodedata
from dataclasses import dataclass, replace

# Dark theme palette for the 16 basic colors (normal, then bright).
PALETTE_16 = [
    "#1e1e2e", "#f38ba8", "#a6e3a1", "#f9e2af",
    "#89b4fa", "#f5c2e7", "#94e2d5", "#bac2de",
    "#585b70", "#f38ba8", "#a6e3a1", "#f9e2af",
    "#89b4fa", "#f5c2e7", "#94e2d5", "#f2f2f7",
]
DEFAULT_FG = "#cdd6f4"
DEFAULT_BG = "#11111b"

CELL_W = 8.4   # width of one character cell, in px, for a 14px monospace font
CELL_H = 18.0  # height of one row, in px
PAD = 16.0
TITLE_H = 28.0

SGR_RE = re.compile(r"\x1b\[([0-9;:]*)m")
OTHER_ESC_RE = re.compile(r"\x1b(\[[0-9;?]*[A-Za-ln-z]|\][^\x07]*\x07|[()][A-Z0-9])")


def xterm_256(n: int) -> str:
    if n < 16:
        return PALETTE_16[n]
    if n < 232:
        n -= 16
        steps = [0, 95, 135, 175, 215, 255]
        r, g, b = steps[n // 36], steps[(n // 6) % 6], steps[n % 6]
        return f"#{r:02x}{g:02x}{b:02x}"
    level = 8 + (n - 232) * 10
    return f"#{level:02x}{level:02x}{level:02x}"


@dataclass(frozen=True)
class Style:
    fg: str | None = None
    bg: str | None = None
    bold: bool = False
    dim: bool = False
    italic: bool = False
    underline: bool = False
    reverse: bool = False


def apply_sgr(style: Style, params: str) -> Style:
    codes = [int(p) if p else 0 for p in re.split(r"[;:]", params)] if params else [0]
    i = 0
    while i < len(codes):
        c = codes[i]
        if c == 0:
            style = Style()
        elif c == 1:
            style = replace(style, bold=True)
        elif c == 2:
            style = replace(style, dim=True)
        elif c == 3:
            style = replace(style, italic=True)
        elif c == 4:
            style = replace(style, underline=True)
        elif c == 7:
            style = replace(style, reverse=True)
        elif c == 22:
            style = replace(style, bold=False, dim=False)
        elif c == 23:
            style = replace(style, italic=False)
        elif c == 24:
            style = replace(style, underline=False)
        elif c == 27:
            style = replace(style, reverse=False)
        elif 30 <= c <= 37:
            style = replace(style, fg=PALETTE_16[c - 30])
        elif 90 <= c <= 97:
            style = replace(style, fg=PALETTE_16[c - 90 + 8])
        elif c == 39:
            style = replace(style, fg=None)
        elif 40 <= c <= 47:
            style = replace(style, bg=PALETTE_16[c - 40])
        elif 100 <= c <= 107:
            style = replace(style, bg=PALETTE_16[c - 100 + 8])
        elif c == 49:
            style = replace(style, bg=None)
        elif c in (38, 48) and i + 1 < len(codes):
            color = None
            if codes[i + 1] == 5 and i + 2 < len(codes):
                color = xterm_256(codes[i + 2])
                i += 2
            elif codes[i + 1] == 2 and i + 4 < len(codes):
                r, g, b = codes[i + 2 : i + 5]
                color = f"#{r:02x}{g:02x}{b:02x}"
                i += 4
            if color is not None:
                style = replace(style, fg=color) if c == 38 else replace(style, bg=color)
        i += 1
    return style


def char_width(ch: str) -> int:
    if unicodedata.combining(ch):
        return 0
    return 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1


def parse_line(line: str) -> list[tuple[int, str, Style]]:
    """Return runs of (start column, text, style) for one captured line."""
    line = OTHER_ESC_RE.sub("", line)
    runs: list[tuple[int, str, Style]] = []
    style = Style()
    col = 0
    pos = 0
    for m in SGR_RE.finditer(line):
        text = line[pos : m.start()]
        if text:
            runs.append((col, text, style))
            col += sum(char_width(ch) for ch in text)
        style = apply_sgr(style, m.group(1))
        pos = m.end()
    text = line[pos:]
    if text:
        runs.append((col, text, style))
    return runs


def render(lines: list[str], cols: int, rows: int, title: str) -> str:
    width = PAD * 2 + cols * CELL_W
    height = TITLE_H + PAD * 2 + rows * CELL_H
    out: list[str] = []
    out.append(
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width:.0f}" height="{height:.0f}" '
        f'viewBox="0 0 {width:.0f} {height:.0f}" role="img" aria-label="{html.escape(title)}">'
    )
    out.append(f"<title>{html.escape(title)}</title>")
    out.append(
        "<style>text{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,"
        "'DejaVu Sans Mono','Liberation Mono',monospace;font-size:14px;white-space:pre}</style>"
    )
    out.append(f'<rect width="100%" height="100%" rx="8" fill="{DEFAULT_BG}"/>')
    for i, color in enumerate(("#f38ba8", "#f9e2af", "#a6e3a1")):
        out.append(f'<circle cx="{PAD + 6 + i * 20}" cy="{TITLE_H / 2 + 2}" r="6" fill="{color}"/>')

    top = TITLE_H + PAD
    texts: list[str] = []
    for row, line in enumerate(lines[:rows]):
        y = top + row * CELL_H
        for col, text, st in parse_line(line):
            fg, bg = st.fg or DEFAULT_FG, st.bg
            if st.reverse:
                fg, bg = (st.bg or DEFAULT_BG), (st.fg or DEFAULT_FG)
            ncols = sum(char_width(ch) for ch in text)
            x = PAD + col * CELL_W
            if bg:
                out.append(
                    f'<rect x="{x:.1f}" y="{y:.1f}" width="{ncols * CELL_W:.1f}" '
                    f'height="{CELL_H:.1f}" fill="{bg}"/>'
                )
            if not text.strip():
                continue
            attrs = [f'x="{x:.1f}"', f'y="{y + CELL_H * 0.75:.1f}"', f'fill="{fg}"']
            if st.bold:
                attrs.append('font-weight="bold"')
            if st.italic:
                attrs.append('font-style="italic"')
            if st.underline:
                attrs.append('text-decoration="underline"')
            if st.dim:
                attrs.append('opacity="0.6"')
            # Pin each run to its cell grid so fonts with other widths still line up.
            attrs.append(f'textLength="{ncols * CELL_W:.1f}" lengthAdjust="spacingAndGlyphs"')
            texts.append(f"<text {' '.join(attrs)}>{html.escape(text)}</text>")
    out.extend(texts)
    out.append("</svg>")
    return "\n".join(out) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("input", help="ANSI capture file, or - for stdin")
    ap.add_argument("output", help="SVG file to write")
    ap.add_argument("--cols", type=int, default=100)
    ap.add_argument("--rows", type=int, default=0, help="rows to draw (default: lines in the capture)")
    ap.add_argument("--title", default="turbobook running in a terminal")
    args = ap.parse_args()

    if args.input == "-":
        data = sys.stdin.read()
    else:
        with open(args.input, encoding="utf-8") as f:
            data = f.read()
    lines = data.rstrip("\n").split("\n")
    rows = args.rows or len(lines)
    lines += [""] * (rows - len(lines))

    with open(args.output, "w", encoding="utf-8") as f:
        f.write(render(lines, args.cols, rows, args.title))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
