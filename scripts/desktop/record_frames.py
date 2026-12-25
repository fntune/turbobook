"""Buffer Turbobook frame diagnostics from a private FIFO until the app exits."""

import argparse
from contextlib import nullcontext
import os
from pathlib import Path
import stat
from typing import BinaryIO


MAX_RECORDING_BYTES = 16 * 1024 * 1024


def _create(path: Path) -> BinaryIO:
    return os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb")


def _collect(source: BinaryIO, marker: BinaryIO | None) -> bytearray:
    recording = bytearray()
    while line := source.readline(MAX_RECORDING_BYTES + 1):
        if len(line) > MAX_RECORDING_BYTES:
            raise ValueError("Diagnostic line exceeds the recording limit.")
        if not line.startswith(b"tb-"):
            continue
        if not line.endswith(b"\n"):
            raise ValueError("Incomplete frame diagnostic at end of stream.")
        if len(recording) + len(line) > MAX_RECORDING_BYTES:
            raise ValueError("Frame diagnostics exceed the recording limit.")
        recording.extend(line)
        if marker is not None and line.startswith(b"tb-stream "):
            marker.write(line)
            marker.flush()
            marker = None
    if marker is not None:
        raise ValueError("Missing tb-stream marker.")
    if not recording:
        raise ValueError("No frame diagnostics received.")
    return recording


def record(fifo: Path, output: Path, marker: Path | None = None) -> None:
    """Publish the first stream marker immediately and save the complete trace at EOF."""
    info = fifo.lstat()
    if (
        not stat.S_ISFIFO(info.st_mode)
        or info.st_uid != os.getuid()
        or info.st_mode & 0o077
    ):
        raise ValueError("Expected a private FIFO. Create it with mkfifo -m 600.")
    if marker == output:
        raise ValueError("Use separate marker and recording paths.")
    # Report collisions before waiting for a writer. O_EXCL also protects the final write.
    if os.path.lexists(output):
        raise FileExistsError(output)
    # Create the empty marker before the FIFO blocks so frame_load.py can open it.
    with _create(marker) if marker is not None else nullcontext() as signal:
        with fifo.open("rb") as source:
            recording = _collect(source, signal)
    with _create(output) as destination:
        destination.write(recording)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fifo", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--marker", type=Path)
    args = parser.parse_args()
    try:
        record(args.fifo, args.output, args.marker)
    except (OSError, ValueError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
