"""Check the numeric representation of a Matplotlib figure."""

import json
import socket
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from runtime.turbobook_runtime import charts, colab_worker

if TYPE_CHECKING:
    from matplotlib.figure import Figure


@pytest.fixture
def figure() -> "Figure":
    return pytest.importorskip("matplotlib.figure").Figure()


def test_shared_checkpoint_marker(figure: "Figure") -> None:
    axes = figure.subplots()
    axes.plot([1, 2, 3], [0.6, 0.4, 0.1], label="Train")
    axes.plot([1, 2, 3], [0.7, 0.5, 0.6], label="Validation")
    axes.scatter([2], [0.5], label="Best")
    axes.set(xlabel="Epoch", ylabel="Loss")
    data = json.loads(charts.chart_bundle(figure)[charts.CHART_MIME])
    assert data["x"] == [1, 2, 3]
    assert data["series"][1] == {"name": "Validation", "values": [0.7, 0.5, 0.6]}
    assert data["marker"] == {"index": 1, "series": 1, "label": "Best"}
    assert data["xlabel"] == "Epoch"
    assert data["ylabel"] == "Loss"


@pytest.mark.parametrize(("linestyle", "style"), [("--", "dashed"), ("-", "solid")])
def test_full_height_checkpoint_line(figure: "Figure", linestyle: str, style: str) -> None:
    axes = figure.subplots()
    epochs = list(range(1, 51))
    # Allow the reference marker before or after the loss curves.
    axes.axvline(43, color="gray", linestyle=linestyle, label="Best epoch (43)")
    axes.plot(epochs, [1 / epoch for epoch in epochs], label="Train")
    axes.plot(epochs, [1 / epoch + 0.1 for epoch in epochs], label="Validation")
    axes.grid(True, alpha=0.3)
    axes.legend()

    data = json.loads(charts.chart_bundle(figure)[charts.CHART_MIME])
    assert data["x"] == epochs
    assert [series["name"] for series in data["series"]] == ["Train", "Validation"]
    assert data["marker"] == {"index": 42, "style": style, "label": "Best epoch (43)"}


@pytest.mark.parametrize("case", [
    "irregular", "categorical", "nonfinite", "extra_axes", "log", "hidden", "zoomed",
    "unaligned", "scatter", "excess_points", "excess_series", "excess_total",
    "horizontal", "partial_vertical", "between_samples", "extra_marker", "mixed_markers",
    "reference_only", "modified_transform", "unsupported_dash_style", "decorated_vertical",
])
def test_unsupported_plot_stays_an_image(figure: "Figure", case: str) -> None:
    axes = figure.subplots()
    if case == "irregular":
        axes.plot([1, 2, 4], [2, 1, 0])
    elif case == "categorical":
        axes.plot(["one", "two"], [2, 1])
    elif case == "nonfinite":
        axes.plot([1, float("nan")])
    elif case == "excess_points":
        axes.plot(range(4097))
    elif case == "excess_total":
        for _ in range(5):
            axes.plot(range(4096))
    elif case == "reference_only":
        axes.axvline(2)
    else:
        line, = axes.plot([1, 2], [2, 1])
        if case == "extra_axes":
            axes.twinx()
        elif case == "log":
            axes.set_yscale("log")
        elif case == "hidden":
            line.set_visible(False)
        elif case == "zoomed":
            axes.set_xlim(1, 1.5)
        elif case == "unaligned":
            axes.plot([2, 3], [2, 1])
        elif case == "scatter":
            axes.scatter([2], [3])
        elif case == "excess_series":
            for _ in range(8):
                axes.plot([1, 2], [2, 1])
        elif case == "horizontal":
            axes.axhline(2)
        elif case == "partial_vertical":
            axes.axvline(2, ymax=0.8)
        elif case == "between_samples":
            axes.axvline(1.5)
        elif case == "extra_marker":
            axes.axvline(1)
            axes.axvline(2)
        elif case == "mixed_markers":
            axes.axvline(2)
            axes.scatter([2], [1])
        elif case == "modified_transform":
            reference = axes.axvline(2)
            reference.set_transform(axes.transAxes)
        elif case == "unsupported_dash_style":
            axes.axvline(2, linestyle=":")
        elif case == "decorated_vertical":
            axes.axvline(2, marker="o")
    assert charts.chart_bundle(figure) == {}


def test_colab_setup_emits_both_formats_and_does_not_bind_user_variables(figure: "Figure") -> None:
    shell = pytest.importorskip("IPython.core.interactiveshell").InteractiveShell()
    pylab = pytest.importorskip("IPython.core.pylabtools")
    pytest.importorskip("matplotlib_inline")
    with socket.socket() as connection:
        bridge = colab_worker._ColabKernelBridge(
            connection, chart_formatter=Path(charts.__file__).read_text(encoding="utf-8"),
        )
        namespace = {"get_ipython": lambda: shell, "__builtins__": __builtins__}
        before = namespace.copy()
        exec(bridge._chart_setup(), namespace)
        assert namespace == before
    # The first user plot may enable the inline backend after the kernel connects.
    pylab.select_figure_formats(shell, {"png"})
    axes = figure.subplots()
    axes.plot([1, 2, 3], [0.6, 0.4, 0.1])
    axes.axvline(2, linestyle="--", label="Best")
    data, _ = shell.display_formatter.format(figure)
    output = colab_worker._jupyter_output_to_turbobook("display_data", {"data": data}, [])
    assert output is not None
    assert output["data"]["image/png"].startswith("iVBOR")
    chart = json.loads(output["data"][charts.CHART_MIME])
    assert chart == json.loads(charts.chart_bundle(figure)[charts.CHART_MIME])
    assert chart["marker"] == {"index": 1, "style": "dashed", "label": "Best"}
