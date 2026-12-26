from io import BytesIO
import os
from pathlib import Path
import stat
import subprocess
import sys

import pytest

from scripts.desktop import record_frames
from scripts.desktop.frame_load import await_stream


@pytest.fixture
def fifo(tmp_path: Path) -> Path:
    path = tmp_path / "stderr"
    os.mkfifo(path, 0o600)
    return path


def test_load_can_start_before_the_recording_is_published(fifo: Path) -> None:
    output = fifo.with_name("frames")
    marker = fifo.with_name("marker")
    first = b"tb-stream 4.1 100 scroll true Unknown Nominal\n"
    later = b"tb-stream 5.1 101 scroll true Unknown Nominal\ntb-present 5.2 5.3\n"
    command = [sys.executable, record_frames.__file__, fifo, output, "--marker", marker]
    with subprocess.Popen(command) as recorder:
        with fifo.open("wb", buffering=0) as writer:
            writer.write(b"noise \xff tb-begin 3.1\ntb-begin 4.0\n" + first[:15])
            writer.write(first[15:])
            assert await_stream(marker, 2) == 4.1
            assert not output.exists()
            writer.write(b"ignore this\n" + later)
        assert recorder.wait(timeout=2) == 0
    assert marker.read_bytes() == first
    assert output.read_bytes() == b"tb-begin 4.0\n" + first + later
    for path in (output, marker):
        assert stat.S_IMODE(path.stat().st_mode) == 0o600


def test_no_marker_is_required_for_an_ordinary_trace(fifo: Path) -> None:
    output = fifo.with_name("frames")
    trace = b"tb-begin 1.0\ntb-draw 1.01 1.02 1.03 true\n"
    command = [sys.executable, record_frames.__file__, fifo, output]
    with subprocess.Popen(command) as recorder:
        with fifo.open("wb") as writer:
            writer.write(trace)
        assert recorder.wait(timeout=2) == 0
    assert output.read_bytes() == trace


def test_only_frame_bytes_count_towards_the_cap(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    line = b"tb-begin 1\n"
    monkeypatch.setattr(record_frames, "MAX_RECORDING_BYTES", len(line))
    assert record_frames._collect(BytesIO(b"noise\n" + line), None) == line
    with pytest.raises(ValueError, match="recording limit"):
        record_frames._collect(BytesIO(line * 2), None)
    with pytest.raises(ValueError, match="recording limit"):
        record_frames._collect(BytesIO(b"tb-begin 123456"), None)


@pytest.mark.parametrize(
    ("data", "error"),
    [(b"tb-stream 4.1", "Incomplete"), (b"tb-begin 4.0\n", "Missing tb-stream")],
)
def test_missing_or_interrupted_marker_is_never_published(
    data: bytes, error: str
) -> None:
    marker = BytesIO()
    with pytest.raises(ValueError, match=error):
        record_frames._collect(BytesIO(data), marker)
    assert marker.getvalue() == b""


def test_refuses_nonprivate_or_regular_input_before_recording(fifo: Path) -> None:
    fifo.chmod(0o644)
    output = fifo.with_name("frames")
    with pytest.raises(ValueError, match="private FIFO"):
        record_frames.record(fifo, output)
    regular = fifo.with_name("file")
    regular.touch(mode=0o600)
    with pytest.raises(ValueError, match="private FIFO"):
        record_frames.record(regular, output)
    assert not output.exists()


def test_refuses_to_overwrite_a_prior_recording_or_marker(fifo: Path) -> None:
    existing = fifo.with_name("prior")
    existing.write_bytes(b"prior")
    with pytest.raises(FileExistsError):
        record_frames.record(fifo, existing)
    with pytest.raises(FileExistsError):
        record_frames.record(fifo, fifo.with_name("frames"), existing)
    assert existing.read_bytes() == b"prior"
