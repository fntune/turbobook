"""Generate saved outputs for a desktop scroll test without starting a kernel."""

import argparse
import base64
import io
import json
import logging
import math
from collections.abc import Callable, Iterator
from functools import lru_cache
from pathlib import Path

import numpy as np
from matplotlib.figure import Figure


def encode(value: object) -> str:
    return json.dumps(value, separators=(",", ":"), allow_nan=False)


def display(mime: str, value: object) -> dict:
    return {
        "type": "display_data",
        "data": {mime: value if isinstance(value, str) else encode(value)},
    }


def png(fig: Figure) -> str:
    with io.BytesIO() as buffer:
        fig.savefig(buffer, format="png", dpi=96)
        return base64.b64encode(buffer.getvalue()).decode("ascii")


def render_chart(samples: int, lines: int, phase: int) -> dict:
    """Pair the native chart with the equivalent Matplotlib image."""
    x = np.linspace(0, 1, samples)
    fig = Figure(figsize=(6, 2.6), layout="tight")
    axis = fig.subplots()
    title = f"Validation loss · {lines} runs × {samples:,} steps"
    axis.set(title=title, xlabel="Step", ylabel="Loss")
    series = []
    for i in range(lines):
        y = (
            0.7 * np.exp(-x * (4 + i / 2))
            + 0.09 * i
            + 0.18
            + 0.05 * np.sin(x * (i + 1) * 28 + phase)
            + 0.4 * (x - 0.42) ** 2
        )
        values = y.round(5).tolist()
        axis.plot(values, linewidth=1)
        series.append({"name": f"Run {i + 1}", "values": values})
    spec = {
        "version": 1,
        "title": title,
        "xlabel": "Step",
        "ylabel": "Loss",
        "x": list(range(samples)),
        "series": series,
        "marker": {
            "index": int(np.argmin(series[0]["values"])),
            "series": 0,
            "label": "Minimum",
        },
    }
    item = display("application/vnd.turbobook.chart+json", spec)
    item["data"]["image/png"] = png(fig)
    return item


def render_heatmap(seed: int) -> dict:
    fig = Figure(figsize=(6, 3), layout="tight")
    axis = fig.subplots()
    axis.set_title("Prediction errors")
    image = axis.imshow(
        np.random.default_rng(seed).normal(size=(100, 200)), cmap="magma"
    )
    fig.colorbar(image, ax=axis)
    return display("image/png", png(fig))


def table(index: int) -> dict:
    columns = [{"name": "step", "dtype": "int64"}]
    columns.extend({"name": f"loss_{j}", "dtype": "float64"} for j in range(1, 32))
    rows = [
        [index * 100 + i, *(round((j + 1) / (i + 2), 5) for j in range(31))]
        for i in range(100)
    ]
    return display(
        "application/vnd.turbobook.table+json",
        {
            "total_rows": 100,
            "total_columns": len(columns),
            "columns": columns,
            "rows": rows,
            "truncated_values": 0,
        },
    )


def block(
    index: int, chart: Callable[[int, int, int], dict], heatmap: Callable[[int], dict]
) -> Iterator[dict]:
    """Exercise every desktop output type once per group of 20 cells."""

    def cell(label: str, *outputs: dict, source: str = "", kind: str = "code") -> dict:
        key = f"batch-{index}-{label}"
        return {
            "id": key,
            "type": kind,
            "source": source or f"# Saved sample · {label} · {index + 1}",
            "outputs": outputs,
            "meta": {"turbobook_result_revision": 1} if outputs else {},
        }

    yield cell(
        "title",
        kind="markdown",
        source=(
            f"## Output stress test · {index + 1:03d}\nSynthetic saved results. Scroll without running these cells."
        ),
    )
    for j in range(4):
        # Exercise both the maximum series length and the maximum number of series.
        samples, lines = (
            [(4096, 4), (2048, 8), (512, 3), (256, 2)][j]
            if index % 10 == 0
            else (128, 2)
        )
        yield cell(f"chart-{j}", chart(samples, lines, (index + j) % 4))
    preview = table(index)
    yield cell(
        "table",
        preview,
        kind="sql",
        source="-- Saved preview of 100 rows and 32 columns",
    )
    yield cell("heatmap", heatmap(index % 8))
    bars = "".join(
        f'<rect x="{i * 8}" y="{140 - h}" width="6" height="{h}" rx="2" fill="#5495ea"/>'
        for i in range(80)
        for h in [10 + (index * 11 + i * 37) % 130]
    )
    yield cell(
        "vector",
        display(
            "image/svg+xml",
            f'<svg xmlns="http://www.w3.org/2000/svg" width="640" height="144">{bars}</svg>',
        ),
    )
    yield cell(
        "json",
        display(
            "application/json",
            {
                "batch": index,
                "metrics": [{"run": i, "steps": list(range(100))} for i in range(20)],
                "complete": True,
                "checkpoint": None,
            },
        ),
    )
    yield cell(
        "equation",
        display("text/latex", r"$$L = \frac{1}{n}\sum_{i=1}^{n}(y_i-\hat y_i)^2$$"),
    )
    yield cell(
        "report",
        display(
            "text/markdown",
            "### Validation\n**Run 1** reached its minimum.\n\n- Compare checkpoints\n- Check the sample counts",
        ),
    )
    yield cell(
        "logs",
        {
            "type": "stream",
            "name": "stdout",
            "text": "".join(
                f"Step {i:04d}   loss = {1 / (i + 1):.5f}\n" for i in range(256)
            ),
        },
        {
            "type": "stream",
            "name": "stderr",
            "text": "Warning · small validation set\n",
        },
        {"type": "execute_result", "text": f"Completed batch {index + 1}"},
    )
    yield cell(
        "error",
        {
            "type": "error",
            "ename": "ValueError",
            "evalue": "Invalid sample",
            "traceback": [
                "Traceback (most recent call last):\n",
                '  File "<cell>", line 1\n',
                "ValueError: Invalid sample\n",
            ],
        },
    )
    for name, props in (
        ("input", {"value": "checkpoint-06"}),
        ("select", {"options": ["train", "validation", "test"], "value": "validation"}),
        ("slider", {"min": 0, "max": 100, "step": 1, "value": 34}),
        ("checkbox", {"value": True}),
        ("progress", {"current": 67, "total": 100}),
        ("markdown", {"text": "**Validation** finished."}),
    ):
        yield cell(
            name,
            display(
                "application/vnd.turbobook.widget+json",
                {
                    "widget_id": f"w_{index}_{name}",
                    "kind": name,
                    "label": name.title(),
                    **props,
                },
            ),
        )
    source = "\n".join(
        f"# Step {i:03d} · compare the validation loss with the previous checkpoint"
        for i in range(121)
    )
    yield cell("tall", chart(128, 2, index % 4), preview, source=source)


def keyboard_cells() -> Iterator[dict]:
    """Add four runnable controls for timing, focus, results and errors."""
    sources = [
        """# Live stream · 50 lines per second
import sys, time
for step in range(2400):
    sys.stdout.write(f"Epoch {step:04d}   loss {1/(step+1):.6f}   {'▰' * (1+step%24)}\\n")
    sys.stdout.flush()
    time.sleep(0.02)""",
        """# This editor should stay still
checkpoint = 6
checkpoint""",
        """# Small result
sum(range(11))""",
        """# Expected error
raise ValueError("Check epoch 6")""",
    ]
    for index, code in enumerate(sources, 1):
        yield {
            "id": f"keyboard-{index}",
            "type": "code",
            "source": code,
            "outputs": [],
            "meta": {},
        }


TRAINING_EXAMPLE = """# Validation loss after ten epochs
# Saved synthetic log. No compute is needed to inspect these results.
import math
from statistics import mean

history = {
    "train_loss": [0.79, 0.54, 0.42, 0.32, 0.24, 0.18, 0.14, 0.11, 0.09, 0.07],
    "val_loss": [0.87, 0.69, 0.54, 0.43, 0.38, 0.34, 0.36, 0.41, 0.47, 0.58],
}

def checkpoint_report(metrics, tolerance=0.05):
    train = metrics["train_loss"]
    validation = metrics["val_loss"]
    best = min(validation)
    earliest = next(
        i for i, value in enumerate(validation)
        if value <= best + tolerance
    )
    minimum = validation.index(best)
    gaps = [v - t for t, v in zip(train, validation)]
    return {
        "best_epoch": minimum + 1,
        "early_epoch": earliest + 1,
        "minimum": best,
        "tail_mean": mean(validation[minimum + 1:]),
        "max_gap": max(gaps),
        "tail_gain": round(validation[-1] - best, 4),
    }

report = checkpoint_report(history)
for step in range(2048):
    loss = 0.6 * math.exp(-step / 384) + 0.08
    accuracy = 1 - loss / 2
    print(f"Step {step:04}    loss {loss:.5f}    accuracy {accuracy:.5f}")
report"""


def _log_cells() -> Iterator[tuple[str, list[dict]]]:
    rows = []
    for step in range(2048):
        loss = 0.6 * math.exp(-step / 384) + 0.08
        rows.append(f"Step {step:04}    loss {loss:.5f}    accuracy {1 - loss / 2:.5f}\n")
    outputs = [
        {"type": "stream", "name": "stdout", "text": "".join(rows)},
        {
            "type": "execute_result",
            "text": (
                "{'best_epoch': 6, 'early_epoch': 5, 'minimum': 0.34, "
                "'tail_mean': 0.455, 'max_gap': 0.51, 'tail_gain': 0.24}"
            ),
        },
    ]
    extra = "\n\n# Compare regularization values\n" + "\n".join(
        f'trial_{run:03} = round({run / 256:.6f} * report["minimum"], 5)'
        for run in range(256)
    )
    for _ in range(48):
        yield TRAINING_EXAMPLE, outputs
        yield TRAINING_EXAMPLE + extra, outputs


def _workload(mode: str, chart: Callable[[int, int, int], dict]) -> Iterator[dict]:
    def samples() -> Iterator[tuple[str, list[dict]]]:
        if mode == "code":
            yield from _log_cells()
        elif mode == "tables":
            for start in range(0, 38_400, 100):
                yield f"# Validation metrics · steps {start} through {start + 99}", [table(start // 100)]
        elif mode == "charts":
            sizes = [(4096, 4), (2048, 8), (512, 3), (256, 2)]
            for i in range(96):
                samples, lines = sizes[i % len(sizes)]
                yield f"# Cross-validation trial {i + 1} · saved validation curves", [
                    chart(samples, lines, i % 3)
                ]
        else:
            raise ValueError(f"Unknown workload {mode}")

    results = samples()
    for i in range(10_001):
        item = next(results, None)
        if item is None:
            source = f"# Compare checkpoint candidates · trial {i + 1}\nloss_{i} = {1 / (1 + i):.9f}"
            outputs = []
        else:
            source, outputs = item
        yield {
            "id": f"{mode}-{i}",
            "type": "code",
            "source": source,
            "outputs": outputs,
            "meta": {"turbobook_result_revision": 1} if outputs else {},
        }


def _cells(workload: str | None, blocks: int, live: bool) -> Iterator[dict]:
    chart = lru_cache(maxsize=32)(render_chart)
    if workload:
        yield from _workload(workload, chart)
        return
    if live:
        yield from keyboard_cells()
    heatmap = lru_cache(maxsize=8)(render_heatmap)
    for index in range(blocks):
        yield from block(index, chart, heatmap)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", type=Path)
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--blocks", type=int, default=500, help="Each block contains 20 cells.")
    group.add_argument("--workload", choices=("code", "tables", "charts"),
                       help="Start a 10,001-cell notebook with one type of saved output.")
    parser.add_argument(
        "--live",
        action="store_true",
        help="Prepend four Python cells. The first prints 2,400 lines when you run it.",
    )
    args = parser.parse_args()
    if args.blocks < 1 or args.path.suffix != ".tb":
        parser.error("Use at least one block and a new .tb file.")
    if args.live and args.workload:
        parser.error("Use --live only with the mixed workload.")
    with args.path.open("x", encoding="utf-8") as file:
        file.write('{"version":1,"metadata":{"title":"Output stress test"},"cells":[')
        count = 0
        for item in _cells(args.workload, args.blocks, args.live):
            if count:
                file.write(",\n")
            file.write(encode(item))
            count += 1
        file.write("]}\n")
    logging.info(
        "Wrote %d cells to %s (%.1f MiB)",
        count,
        args.path,
        args.path.stat().st_size / 2**20,
    )


if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO, format="%(message)s")
    main()
