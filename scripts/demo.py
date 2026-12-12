#!/usr/bin/env python
"""Record the terminal and agent CLI in an isolated tmux server."""

import argparse
import logging
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep

from PIL import Image, ImageDraw, ImageFont

from ansi2svg import DEFAULT_FG, char_width, parse_line


COLS, ROWS = 58, 20
WIDTH, HEIGHT = 1600, 900
FPS, DURATION = 12, 45
PAPER = "#101717"
TERMINAL = "#121c1d"
TEXT = "#f1f4ed"
MUTED = "#a9bdb8"
ACCENT = "#bde68e"
STEPS = (
    ("One notebook. Two clients.", "Open shared.tb in the notebook terminal."),
    ("Run Python in the notebook.", "Ctrl+J runs the cell and creates samples in the live Python kernel."),
    ("Add and run a cell from the CLI.", "The CLI reads samples and creates peak in the same kernel."),
    ("Read the new cell in the notebook.", "The new cell and its result appear as soon as the CLI run completes."),
    ("Use the CLI's variable in the notebook.", "The notebook reads peak from the same Python kernel and returns 43."),
)


def _render(
    captures: tuple[str, str],
    step: int,
    regular: ImageFont.FreeTypeFont,
    heading: ImageFont.FreeTypeFont,
    label: ImageFont.FreeTypeFont,
    mono: ImageFont.FreeTypeFont,
) -> Image.Image:
    image = Image.new("RGB", (WIDTH, HEIGHT), PAPER)
    draw = ImageDraw.Draw(image)
    draw.text((64, 38), "turbobook", font=label, fill=ACCENT)
    draw.text((64, 81), STEPS[step][0], font=heading, fill=TEXT)
    draw.text((66, 156), "shared.tb   /   Live Python session", font=regular, fill=MUTED)
    accent_panel = 1 if step == 2 else 0

    for index, (name, capture) in enumerate(zip(("Notebook terminal", "Agent CLI"), captures)):
        x = (64, 816)[index]
        active = index == accent_panel
        border = "#6a916c" if active else "#354d4c"
        draw.rounded_rectangle((x, 224, x + 720, 752), radius=16, fill=TERMINAL, outline=border, width=2)
        draw.ellipse((x + 25, 251, x + 33, 259), fill=ACCENT if active else "#718985")
        draw.text((x + 46, 241), name, font=label, fill=TEXT)
        draw.line((x + 1, 278, x + 719, 278), fill="#304644", width=1)

        cell_width = mono.getlength("0")
        for row, line in enumerate(capture.splitlines()[:ROWS]):
            cy = 298 + row * 22
            for col, content, style in parse_line(line):
                fg, bg = style.fg or DEFAULT_FG, style.bg
                if fg == "#585b70":
                    fg = "#82949d"
                if style.reverse:
                    fg, bg = bg or TERMINAL, fg
                cx = x + 24 + col * cell_width
                if bg:
                    span = sum(char_width(char) for char in content) * cell_width
                    draw.rectangle((cx, cy, cx + span, cy + 22), fill=bg)
                draw.text((cx, cy), content, font=mono, fill=fg)

    draw.line((64, 789, 1536, 789), fill="#354d4c", width=2)
    draw.text((64, 817), STEPS[step][1], font=regular, fill=TEXT)
    for index in range(len(STEPS)):
        x = 1430 + index * 22
        draw.rounded_rectangle((x, 826, x + 17, 832), radius=3, fill=ACCENT if index == step else "#526966")
    return image


def _tmux(socket: Path, *args: str, check: bool = True) -> str:
    return subprocess.run(
        ("tmux", "-S", str(socket), "-f", "/dev/null", *args),
        capture_output=True,
        check=check,
        text=True,
    ).stdout


def _capture(socket: Path, pane: str, *, color: bool = True) -> str:
    flags = "-ept" if color else "-pt"
    return _tmux(socket, "capture-pane", flags, pane)


def _record(sandbox: Path, binary: Path, output: Path) -> None:
    socket = sandbox / "t"
    environment = (
        "env",
        "-i",
        f"HOME={sandbox}",
        f"TURBOBOOK_STATE_DIR={sandbox / 'state'}",
        "PATH=" + os.pathsep.join((str(binary.parent), str(Path(sys.executable).parent), os.environ["PATH"])),
        "TERM=xterm-256color",
        "LANG=C.UTF-8",
        "BASH_SILENCE_DEPRECATION_WARNING=1",
    )
    _tmux(socket, "new-session", "-d", "-s", "demo", "-x", str(COLS), "-y", str(ROWS), "-c", str(sandbox),
          *environment, "PS1=$ ", "PS2=> ", "HISTFILE=/dev/null", "bash", "--noprofile", "--norc")
    try:
        _tmux(socket, "new-window", "-d", "-t", "demo:1", "-c", str(sandbox),
              *environment, "PS1=$ ", "PS2=> ", "HISTFILE=/dev/null", "bash", "--noprofile", "--norc")
        _capture_frames(socket, sandbox, output)
    finally:
        _tmux(socket, "kill-server", check=False)


def _capture_frames(socket: Path, sandbox: Path, output: Path) -> None:
    font_name = "HelveticaNeue.ttc" if sys.platform == "darwin" else "DejaVuSans.ttf"
    mono_name = "Menlo.ttc" if sys.platform == "darwin" else "DejaVuSansMono.ttf"
    regular = ImageFont.truetype(font_name, 26)
    heading = ImageFont.truetype(font_name, 58, index=1 if sys.platform == "darwin" else 0)
    label = ImageFont.truetype(font_name, 23)
    mono = ImageFont.truetype(mono_name, 19)
    left, right = "demo:0", "demo:1"
    actions = iter((
        (1.0, left, "turbobook shared.tb", "Enter"),
        (6.5, left, "samples = [12, 18, 42]", ""),
        (10.0, left, "", "C-j"),
        (15.0, right, r"printf 'peak = max(samples)\npeak\n' |", "Enter"),
        (16.0, right, "turbobook --notebook shared.tb --actor agent \\", "Enter"),
        (17.0, right, "  cell add --stdin --run --request-id agent-1 |", "Enter"),
        (18.0, right, "jq '{outcome: .data.run.outcome,", "Enter"),
        (20.0, right, "     result: .data.run.outputs[0].text}'", "Enter"),
        (35.0, left, "peak + 1", ""),
        (37.0, left, "", "C-j"),
    ))
    next_action = next(actions, None)
    starts = (0, 5, 13, 24, 33)
    previous = None
    latest = None
    start = monotonic()
    for index in range(FPS * DURATION):
        second = index / FPS
        sleep(max(0, start + second - monotonic()))
        while next_action is not None and next_action[0] <= second:
            _, pane, source, key = next_action
            if source:
                _tmux(socket, "send-keys", "-lt", pane, source)
            if key:
                _tmux(socket, "send-keys", "-t", pane, key)
            next_action = next(actions, None)

        captures = (_capture(socket, left), _capture(socket, right))
        step = sum(mark <= second for mark in starts) - 1
        current = captures, step
        frame = sandbox / f"{index:04d}.png"
        if current != previous:
            _render(captures, step, regular, heading, label, mono).save(frame)
            latest = frame
            previous = current
        else:
            frame.symlink_to(latest)

    notebook, agent = (_capture(socket, pane, color=False) for pane in (left, right))
    for expected in ("samples = [12, 18, 42]", "Out [2]:\n42", "Out [3]:\n43"):
        if expected not in notebook:
            raise RuntimeError(f"Missing live notebook output {expected!r}:\n{notebook}")
    if '"outcome": "succeeded"' not in agent or '"result": "42"' not in agent:
        raise RuntimeError(f"Missing CLI result:\n{agent}")
    subprocess.run(
        ("ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-framerate", str(FPS),
         "-i", str(sandbox / "%04d.png"), "-c:v", "libx264", "-crf", "20", "-preset", "fast",
         "-vf", "fps=30,format=yuv420p", "-movflags", "+faststart", str(output)),
        check=True,
    )


def main() -> None:
    """Capture a 45-second demo with a locally built Turbobook binary."""
    logging.basicConfig(level=logging.INFO, format="%(message)s")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path, help="Path to a Turbobook binary")
    parser.add_argument("--output", required=True, type=Path, help="Output MP4 path")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    if binary.name != "turbobook" or not os.access(binary, os.X_OK):
        parser.error("--binary must point to an executable named turbobook")
    for command in ("tmux", "ffmpeg", "jq"):
        if not shutil.which(command):
            parser.error(f"{command} is required")
    with TemporaryDirectory(prefix="tb-demo-", dir="/tmp") as sandbox:
        _record(Path(sandbox), binary, args.output.resolve())
    logging.info("Recorded %s", args.output)


if __name__ == "__main__":
    main()
