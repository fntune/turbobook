from pathlib import Path
from threading import Barrier
import time

import pytest

from scripts.desktop.frame_load import await_stream, compress


def test_wait_for_first_scroll_reply(tmp_path: Path) -> None:
    log = tmp_path / "scroll.log"
    log.write_text(
        "tb-begin 3.1\ntb-stream 4.1 100 scroll true Unknown Nominal\n"
        "tb-stream 5.1 101 scroll true Unknown Nominal\n",
        encoding="utf-8",
    )
    assert await_stream(log, 1) == 4.1


@pytest.mark.parametrize("condition", ["scroll false", "still true"])
def test_load_requires_active_scrolling(tmp_path: Path, condition: str) -> None:
    log = tmp_path / "scroll.log"
    log.write_text(f"tb-stream 4.1 100 {condition} Unknown Nominal\n", encoding="utf-8")
    with pytest.raises(ValueError, match="foreground scroll"):
        await_stream(log, 1)


def test_missing_reply_times_out(tmp_path: Path) -> None:
    log = tmp_path / "scroll.log"
    log.touch()
    with pytest.raises(TimeoutError):
        await_stream(log, 0)


def test_worker_stops_at_deadline() -> None:
    blocks, _ = compress(Barrier(1), b"test", time.monotonic())
    assert blocks == 0
