"""Apply a bounded CPU load during one diagnostic Agent scroll recording."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import sys
from threading import Barrier
import time
import zlib


def await_stream(path: Path, timeout: float) -> float:
    """Wait for the app's first reply marker and return its monotonic timestamp."""
    deadline = time.monotonic() + timeout
    with path.open(encoding="utf-8") as log:
        pending = ""
        while time.monotonic() < deadline:
            line = log.readline()
            if not line:
                time.sleep(0.005)
                continue
            pending += line
            if not pending.endswith("\n"):
                continue
            if pending.startswith("tb-stream "):
                _, stamp, _, mode, active, _, _ = pending.split()
                if mode != "scroll" or active != "true":
                    raise ValueError("Expected a foreground scroll recording.")
                return float(stamp)
            pending = ""
    raise TimeoutError("No reply marker in the diagnostic log.")


def compress(start: Barrier, payload: bytes, stop: float) -> tuple[int, float]:
    start.wait(timeout=5)
    first = time.monotonic()
    blocks = 0
    while time.monotonic() < stop:
        # zlib releases Python's interpreter lock during compression.
        zlib.compress(payload)
        blocks += 1
    return blocks, first


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("--workers", required=True, type=int)
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("The diagnostic log and monotonic clock must use macOS time.")
    cpus = os.cpu_count()
    if not cpus or not 1 <= args.workers <= cpus:
        parser.error("Choose between one worker and the logical CPU count.")
    payload = bytes(range(256)) * 2048
    start = Barrier(args.workers + 1)
    with ThreadPoolExecutor(max_workers=args.workers) as pool:
        stamp = await_stream(args.log, 120)
        stop = stamp + 10
        if not 0 <= time.monotonic() - stamp < 0.25:
            parser.error("Use a fresh log and start the load tool before sending.")
        tasks = [
            pool.submit(compress, start, payload, stop) for _ in range(args.workers)
        ]
        cpu = time.process_time()
        start.wait(timeout=5)
        results = [task.result() for task in tasks]
        cpu_seconds = time.process_time() - cpu
    json.dump(
        {
            "workers": args.workers,
            "blocks": sum(count for count, _ in results),
            "all_started_ms": round((max(t for _, t in results) - stamp) * 1000, 2),
            "cpu_seconds": round(cpu_seconds, 3),
            "seconds": round(time.monotonic() - stamp, 3),
        },
        sys.stdout,
    )
    sys.stdout.write("\n")


if __name__ == "__main__":
    main()
