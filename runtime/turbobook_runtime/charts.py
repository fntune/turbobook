"""Capture supported Matplotlib series alongside the original figure."""

import json
import math
import sys
from itertools import pairwise
from typing import TYPE_CHECKING, Any, Literal, TypedDict

if TYPE_CHECKING:
    from matplotlib.figure import Figure
    from matplotlib.lines import Line2D


CHART_MIME = "application/vnd.turbobook.chart+json"


class _Series(TypedDict):
    name: str
    values: list[float]


class _PointMarker(TypedDict):
    index: int
    series: int
    label: str


class _ReferenceMarker(TypedDict):
    index: int
    style: Literal["solid", "dashed"]
    label: str


class _LineChart(TypedDict):
    version: int
    title: str
    xlabel: str
    ylabel: str
    x: list[float]
    series: list[_Series]
    marker: _PointMarker | _ReferenceMarker | None


def _reference_marker(line: "Line2D", xs: list[float]) -> _ReferenceMarker | None:
    linestyle = line.get_linestyle()
    if linestyle not in ("-", "--") or line.get_marker() not in (None, "None", "none", "", " "):
        return None
    coords = line.get_xydata()
    if len(coords) != 2:
        return None
    (x0, y0), (x1, y1) = coords
    if x0 != x1 or (y0, y1) != (0, 1):
        return None
    label = line.get_label()
    return {
        "index": xs.index(x0),
        "style": "dashed" if linestyle == "--" else "solid",
        "label": "" if label.startswith("_") else label,
    }


def _line_chart(figure: "Figure") -> _LineChart | None:
    if len(figure.axes) != 1 or figure.texts or figure.artists or figure.images:
        return None
    axis = figure.axes[0]
    if (
        axis.name != "rectilinear" or not axis.get_visible() or not axis.axison
        or axis.xaxis.have_units() or axis.yaxis.have_units()
        or not axis.xaxis.get_visible() or not axis.yaxis.get_visible()
        or axis.get_xscale() != "linear" or axis.get_yscale() != "linear"
        or not axis.get_autoscalex_on() or not axis.get_autoscaley_on()
        or axis.xaxis_inverted() or axis.yaxis_inverted()
        or axis.images or axis.patches or axis.texts or axis.artists or axis.containers
        or not 1 <= len(axis.lines) <= 9 or len(axis.collections) > 1
    ):
        return None

    xs: list[float] = []
    series: list[_Series] = []
    reference = None
    reference_transform = axis.get_xaxis_transform()
    for line in axis.lines:
        if (
            not line.get_visible() or line.get_alpha() == 0 or line.get_linewidth() <= 0
            or line.get_drawstyle() != "default"
        ):
            return None
        transform = line.get_transform()
        # axvline uses the data scale for x and the full height of the axes for y.
        if transform is reference_transform:
            if reference is not None or axis.collections:
                return None
            reference = line
            continue
        if transform != axis.transData or line.get_linestyle() != "-" or len(series) == 8:
            return None
        coords = line.get_xydata()
        if not 2 <= len(coords) <= 4096 or len(coords) * (len(series) + 1) > 16384:
            return None
        x, y = coords.T.tolist()
        if not xs:
            xs = x
            step = xs[1] - xs[0]
            # GPUI's point scale places samples at equal intervals.
            if step <= 0 or not all(
                math.isclose(b - a, step, rel_tol=1e-8) for a, b in pairwise(xs)
            ):
                return None
        elif xs != x:
            return None
        name = line.get_label()
        if not name or name.startswith("_"):
            name = f"Series {len(series) + 1}"
        series.append({"name": name, "values": y})
    if not series:
        return None

    marker: _PointMarker | _ReferenceMarker | None = None
    if reference is not None:
        marker = _reference_marker(reference, xs)
        if marker is None:
            return None
    elif axis.collections:
        point = axis.collections[0]
        if (
            not point.get_visible() or point.get_alpha() == 0
            or point.get_offset_transform() != axis.transData
            or type(point).__name__ != "PathCollection" or len(point.get_offsets()) != 1
        ):
            return None
        mx, my = point.get_offsets()[0]
        if not math.isfinite(mx) or not math.isfinite(my) or mx not in xs:
            return None
        index = xs.index(mx)
        matching = next((i for i, s in enumerate(series) if s["values"][index] == my), None)
        if matching is None:
            return None
        label = point.get_label()
        marker = {
            "index": index, "series": matching, "label": "" if label.startswith("_") else label,
        }

    return {
        "version": 1, "title": axis.get_title(), "xlabel": axis.get_xlabel(),
        "ylabel": axis.get_ylabel(), "x": xs, "series": series, "marker": marker,
    }


def chart_bundle(figure: "Figure") -> dict[str, str]:
    """Skip unsupported figures without changing the original output."""
    try:
        chart = _line_chart(figure)
        if chart is None:
            return {}
        payload = json.dumps(chart, allow_nan=False, separators=(",", ":"))
    except (AttributeError, IndexError, TypeError, ValueError, OverflowError):
        return {}
    return {CHART_MIME: payload} if len(payload) <= 512 * 1024 else {}


def register_chart_formatter(shell: Any) -> None:
    """Register a deferred figure formatter without importing Matplotlib in the kernel."""
    from IPython.core.formatters import BaseFormatter

    class ChartFormatter(BaseFormatter):
        # Enabling the inline backend removes Figure type registrations from every
        # formatter. Keep the type check on the formatter itself across backend changes.
        def __call__(self, obj: Any) -> dict[str, Any] | None:
            module = sys.modules.get("matplotlib.figure")
            if not self.enabled or not isinstance(obj, getattr(module, "Figure", ())):
                return None
            payload = chart_bundle(obj).get(CHART_MIME)
            return json.loads(payload) if payload else None

    shell.display_formatter.formatters[CHART_MIME] = ChartFormatter(format_type=CHART_MIME)
