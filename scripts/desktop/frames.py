"""Report timing for one or more Turbobook Agent benchmarks from Mac app stderr."""

import argparse
from bisect import bisect_right
from collections import Counter, defaultdict
from dataclasses import dataclass, field
import gzip
from itertools import pairwise
import json
import logging
from math import inf, isfinite
from pathlib import Path
from statistics import median, quantiles
import sys
from typing import Literal, TypedDict


FrameSource = Literal["async", "ca", "transaction"]


@dataclass(frozen=True)
class Frame:
    callback: float
    draw: float
    ready: float
    submitted: float
    key: bool
    parsed: int


@dataclass(frozen=True)
class ScrollStep:
    timestamp: float
    position: tuple[int, float]
    active: bool


@dataclass(frozen=True)
class WorkerAcquisition:
    queued: float
    started: float
    ready: float


@dataclass
class Recording:
    start: float = 0
    mode: str = ""
    foreground: bool = False
    focus_events: list[tuple[float, bool]] = field(default_factory=list)
    active_at_start: bool = False
    power_at_start: str = ""
    thermal_at_start: str = ""
    callbacks: list[float] = field(default_factory=list)
    callback_sources: dict[float, FrameSource] = field(default_factory=dict)
    gpui_starts: dict[float, float] = field(default_factory=dict)
    deferred_ticks: list[float] = field(default_factory=list)
    targets: dict[float, float] = field(default_factory=dict)
    frames: list[Frame] = field(default_factory=list)
    acquisitions: dict[float, WorkerAcquisition] = field(default_factory=dict)
    steps: list[ScrollStep] = field(default_factory=list)
    presentations: dict[float, float] = field(default_factory=dict)
    received: dict[int, float] = field(default_factory=dict)


class DrawTiming(TypedDict):
    callback_to_draw_ms: dict[str, float]
    gpui_to_draw_ms: dict[str, float]
    drawable_wait_ms: dict[str, float]
    metal_submit_ms: dict[str, float]
    callback_to_submit_ms: dict[str, float]


class Hitches(TypedDict):
    gap_threshold_ms: float
    count: int
    excess_ms: float


@dataclass(frozen=True)
class CallbackInterval:
    begin: float
    end: float
    before_gpui_callback: float
    before_and_between_draws: float
    drawable_wait: float
    metal_submit: float
    submit_to_next_callback: float | None

    @property
    def duration(self) -> float:
        return self.end - self.begin


class CallbackStages(TypedDict):
    before_gpui_callback: float
    before_and_between_draws: float
    drawable_wait: float
    metal_submit: float
    submit_to_next_callback: float
    without_draw: float


class SlowCallbacks(Hitches):
    stage_totals_ms: CallbackStages


class LongestCallback(TypedDict):
    offset_ms: float
    duration_ms: float
    stage_totals_ms: CallbackStages


class CallbackTiming(TypedDict):
    intervals: int
    intervals_without_draw: int
    covered_ms: float
    boundary_ms: float
    interval_ms: dict[str, float]
    submit_to_next_callback_ms: dict[str, float]
    stage_totals_ms: CallbackStages
    slow_intervals: SlowCallbacks
    longest_interval: LongestCallback | None


class TargetEstimatePosition(TypedDict):
    before_callback: int
    before_gpui_callback: int
    before_draw: int
    during_drawable_wait: int
    during_submission: int
    at_or_after_submission: int


class TargetTiming(TypedDict):
    draws_with_target: int
    nonzero_draws_with_target: int
    submitted_after_target: int
    min_submit_lead_ms: float
    display_minus_target_ms: dict[str, float]
    estimate_position: TargetEstimatePosition


class WorkerTiming(TypedDict):
    draws: int
    pending_at_callback: int
    queue_delay_ms: dict[str, float]
    drawable_wait_ms: dict[str, float]
    callback_to_ready_ms: dict[str, float]
    handoff_ms: dict[str, float]
    ready_to_draw_ms: dict[str, float]


class Report(DrawTiming):
    mode: str
    seconds: float
    foreground_trial: bool
    focus_losses: int
    max_text_gap_ms: float | None
    refresh_hz: int
    power_at_start: str
    thermal_at_start: str
    target_frames: int
    callbacks: int
    callback_timing: CallbackTiming
    deferred_ticks: int
    draws: int
    frame_source_draws: dict[str, int]
    worker_acquisition: WorkerTiming | None
    inactive_draws: int
    scroll_steps: int
    inactive_scroll_steps: int
    changed_positions: int
    presented: int
    fps: float
    zero_timestamps: int
    nonzero_timestamps: int
    duplicate_timestamps: int
    shared_presentation_times: int
    interval_ms: dict[str, float]
    presented_in_window: int
    fps_in_window: float
    presentation_gap_ms: dict[str, float]
    presentation_gap_count: int
    hitches: Hitches
    draw_timing_by_result: dict[str, DrawTiming]
    submit_to_present_ms: dict[str, float]
    target_timing: TargetTiming | None
    text_updates: int
    text_updates_matched: int
    view_to_present_ms: dict[str, float]
    warnings: list[str]


def _positive_timestamp(value: str) -> float:
    stamp = float(value)
    if not isfinite(stamp) or stamp <= 0:
        raise ValueError("Expected a positive, finite timestamp.")
    return stamp


def _window_state(value: str) -> bool:
    if value not in {"true", "false"}:
        raise ValueError("Missing key window state.")
    return value == "true"


def read_recording(path: Path) -> Recording:
    """Read one reply, including presentation callbacks that arrive out of order."""
    data = Recording()
    size = 0
    parsed = 0
    last_text = 0.0
    source = (
        gzip.open(path, "rt", encoding="utf-8")
        if path.suffix == ".gz"
        else path.open(encoding="utf-8")
    )
    with source:
        for line_number, line in enumerate(source, 1):
            if not line.startswith("tb-"):
                continue
            event, *values = line.split()
            try:
                match event:
                    case "tb-stream":
                        if data.start:
                            raise ValueError("Run only one reply per log.")
                        start, _, mode, active, power, thermal = values
                        if mode not in {"scroll", "still"}:
                            raise ValueError("Expected a scroll or still benchmark.")
                        data.start = _positive_timestamp(start)
                        data.mode = mode
                        data.active_at_start = _window_state(active)
                        data.power_at_start = power
                        data.thermal_at_start = thermal
                    case "tb-foreground":
                        if values or data.mode != "scroll" or data.foreground:
                            raise ValueError("Expected one foreground scroll interval.")
                        data.foreground = True
                    case "tb-focus":
                        when, active = values
                        data.focus_events.append(
                            (_positive_timestamp(when), _window_state(active))
                        )
                    case "tb-begin":
                        when, *frame_source = values
                        stamp = _positive_timestamp(when)
                        if data.callbacks:
                            previous = data.callbacks[-1]
                            if stamp <= previous:
                                raise ValueError(
                                    "Frame callback timestamps must increase."
                                )
                            if stamp < data.gpui_starts.get(previous, previous):
                                raise ValueError(
                                    "Frame callback starts before the preceding GPUI start."
                                )
                        if data.frames and stamp < data.frames[-1].submitted:
                            raise ValueError(
                                "Frame callback starts before the previous draw ends."
                            )
                        match frame_source:
                            case []:
                                pass
                            case ["async" | "ca" | "transaction" as kind]:
                                data.callback_sources[stamp] = kind
                            case _:
                                raise ValueError("Invalid frame callback source.")
                        data.callbacks.append(stamp)
                    case "tb-resume":
                        when, resumed = values
                        stamp = _positive_timestamp(when)
                        gpui_start = _positive_timestamp(resumed)
                        if (
                            not data.callbacks
                            or data.callbacks[-1] != stamp
                            or data.callback_sources.get(stamp) != "async"
                            or stamp in data.gpui_starts
                            or gpui_start < stamp
                        ):
                            raise ValueError(
                                "GPUI start must follow one accepted async callback."
                            )
                        data.gpui_starts[stamp] = gpui_start
                    case "tb-frame-deferred":
                        (when,) = values
                        data.deferred_ticks.append(_positive_timestamp(when))
                    case "tb-target":
                        when, target = values
                        stamp = _positive_timestamp(when)
                        if (
                            not data.callbacks
                            or stamp != data.callbacks[-1]
                            or stamp in data.targets
                        ):
                            raise ValueError(
                                "Target must match one preceding frame callback."
                            )
                        data.targets[stamp] = _positive_timestamp(target)
                    case "tb-step":
                        when, row, offset, active, _, _ = values
                        stamp = _positive_timestamp(when)
                        position = (int(row), float(offset))
                        if not isfinite(position[1]):
                            raise ValueError("Scroll position must be finite.")
                        data.steps.append(
                            ScrollStep(stamp, position, _window_state(active))
                        )
                    case "tb-text":
                        when, total, available = values
                        stamp = _positive_timestamp(when)
                        next_size = int(total)
                        next_parsed = int(available)
                        if (
                            stamp < last_text
                            or next_size < size
                            or not parsed <= next_parsed <= next_size
                        ):
                            raise ValueError(
                                "Text measurements require a cumulative reply in time order."
                            )
                        last_text, size, parsed = stamp, next_size, next_parsed
                        data.received.setdefault(size, stamp)
                    case "tb-draw":
                        start, acquired, queued, key = values
                        draw = _positive_timestamp(start)
                        ready = _positive_timestamp(acquired)
                        submitted = _positive_timestamp(queued)
                        if not data.callbacks:
                            raise ValueError("Draw has no preceding frame callback.")
                        callback = data.callbacks[-1]
                        if not callback <= draw <= ready <= submitted:
                            raise ValueError("Draw timestamps are out of order.")
                        if data.frames and draw <= data.frames[-1].draw:
                            raise ValueError("Draw timestamps must increase.")
                        if data.frames and draw < data.frames[-1].submitted:
                            raise ValueError(
                                "Draw starts before the previous draw ends."
                            )
                        if data.callback_sources.get(callback) == "async":
                            gpui_start = data.gpui_starts.get(callback)
                            if gpui_start is None or gpui_start > draw or ready != draw:
                                raise ValueError(
                                    "An async draw requires a GPUI start and a ready drawable."
                                )
                        data.frames.append(
                            Frame(
                                callback,
                                draw,
                                ready,
                                submitted,
                                _window_state(key),
                                parsed,
                            )
                        )
                    case "tb-acquire":
                        start, queued, started, available = values
                        draw = _positive_timestamp(start)
                        acquisition = WorkerAcquisition(
                            _positive_timestamp(queued),
                            _positive_timestamp(started),
                            _positive_timestamp(available),
                        )
                        if (
                            not acquisition.queued
                            <= acquisition.started
                            <= acquisition.ready
                            <= draw
                        ):
                            raise ValueError(
                                "Worker acquisition timestamps are out of order."
                            )
                        if draw in data.acquisitions:
                            raise ValueError(
                                "Duplicate worker acquisition for one draw."
                            )
                        data.acquisitions[draw] = acquisition
                    case "tb-present":
                        start, shown = values
                        draw = _positive_timestamp(start)
                        presented = float(shown)
                        if not isfinite(presented) or presented < 0:
                            raise ValueError("Invalid Metal presentation timestamp.")
                        if draw in data.presentations:
                            raise ValueError("Duplicate Metal callback for one draw.")
                        data.presentations[draw] = presented
                    case "tb-no-drawable":
                        raise ValueError("No Metal drawable. Check window visibility.")
            except ValueError as error:
                raise ValueError(f"{path}:{line_number} {event}: {error}") from error
    if not data.start or not data.received:
        raise ValueError("No reply recorded.")
    draws = {frame.draw: frame for frame in data.frames}
    async_draws = {
        frame.draw
        for frame in data.frames
        if data.callback_sources.get(frame.callback) == "async"
    }
    if data.acquisitions.keys() != async_draws:
        raise ValueError("Each async draw must have one matching worker acquisition.")
    if any(
        data.gpui_starts[draws[draw].callback] < acquisition.ready
        for draw, acquisition in data.acquisitions.items()
    ):
        raise ValueError("A worker drawable must be ready when GPUI starts.")
    for draw, presented in data.presentations.items():
        if draw not in draws:
            raise ValueError("Metal presentation has no matching draw.")
        if presented and presented < draws[draw].ready:
            raise ValueError("Metal presentation precedes drawable acquisition.")
    return data


def _milliseconds(samples: list[float]) -> dict[str, float]:
    if not samples:
        return {}
    p95 = (
        quantiles(samples, n=100, method="inclusive")[94]
        if len(samples) > 1
        else samples[0]
    )
    return {
        "median": round(1000 * median(samples), 3),
        "p95": round(1000 * p95, 3),
        "max": round(1000 * max(samples), 3),
    }


def _draw_timing(data: Recording, frames: list[Frame]) -> DrawTiming:
    return {
        "callback_to_draw_ms": _milliseconds([f.draw - f.callback for f in frames]),
        "gpui_to_draw_ms": _milliseconds(
            [f.draw - data.gpui_starts.get(f.callback, f.callback) for f in frames]
        ),
        "drawable_wait_ms": _milliseconds(
            [
                f.ready - f.draw
                for f in frames
                if data.callback_sources.get(f.callback) != "async"
            ]
        ),
        "metal_submit_ms": _milliseconds([f.submitted - f.ready for f in frames]),
        "callback_to_submit_ms": _milliseconds(
            [f.submitted - f.callback for f in frames]
        ),
    }


def _stage_totals_ms(intervals: list[CallbackInterval]) -> CallbackStages:
    return {
        "before_gpui_callback": round(
            1000 * sum(i.before_gpui_callback for i in intervals), 3
        ),
        "before_and_between_draws": round(
            1000 * sum(i.before_and_between_draws for i in intervals), 3
        ),
        "drawable_wait": round(1000 * sum(i.drawable_wait for i in intervals), 3),
        "metal_submit": round(1000 * sum(i.metal_submit for i in intervals), 3),
        "submit_to_next_callback": round(
            1000
            * sum(
                i.submit_to_next_callback
                for i in intervals
                if i.submit_to_next_callback is not None
            ),
            3,
        ),
        "without_draw": round(
            1000
            * sum(
                i.duration - i.before_gpui_callback
                for i in intervals
                if i.submit_to_next_callback is None
            ),
            3,
        ),
    }


def _callback_timing(
    data: Recording, start: float, stop: float, period: float
) -> CallbackTiming:
    frames_by_callback: dict[float, list[Frame]] = defaultdict(list)
    for frame in data.frames:
        if start <= frame.callback < stop:
            frames_by_callback[frame.callback].append(frame)

    intervals = []
    for begin, end in pairwise(data.callbacks):
        if begin < start:
            continue
        if end > stop:
            break
        frames = frames_by_callback.get(begin, [])
        before_draw = 0.0
        gpui_start = data.gpui_starts.get(begin, begin)
        cursor = gpui_start
        for frame in frames:
            before_draw += frame.draw - cursor
            cursor = frame.submitted
        intervals.append(
            CallbackInterval(
                begin=begin,
                end=end,
                before_gpui_callback=gpui_start - begin,
                before_and_between_draws=before_draw,
                drawable_wait=sum(frame.ready - frame.draw for frame in frames),
                metal_submit=sum(frame.submitted - frame.ready for frame in frames),
                submit_to_next_callback=end - cursor if frames else None,
            )
        )

    covered = sum(interval.duration for interval in intervals)
    threshold = 1.5 * period
    slow = [interval for interval in intervals if interval.duration > threshold]
    post_submit = [
        i.submit_to_next_callback
        for i in intervals
        if i.submit_to_next_callback is not None
    ]
    longest = max(intervals, key=lambda interval: interval.duration, default=None)
    return {
        "intervals": len(intervals),
        "intervals_without_draw": len(intervals) - len(post_submit),
        "covered_ms": round(1000 * covered, 3),
        "boundary_ms": round(1000 * ((stop - start) - covered), 3),
        "interval_ms": _milliseconds([interval.duration for interval in intervals]),
        "submit_to_next_callback_ms": _milliseconds(post_submit),
        "stage_totals_ms": _stage_totals_ms(intervals),
        "slow_intervals": {
            "gap_threshold_ms": round(1000 * threshold, 3),
            "count": len(slow),
            "excess_ms": round(1000 * sum(i.duration - period for i in slow), 3),
            "stage_totals_ms": _stage_totals_ms(slow),
        },
        "longest_interval": {
            "offset_ms": round(1000 * (longest.begin - start), 3),
            "duration_ms": round(1000 * longest.duration, 3),
            "stage_totals_ms": _stage_totals_ms([longest]),
        }
        if longest is not None
        else None,
    }


def _worker_timing(data: Recording, frames: list[Frame]) -> WorkerTiming | None:
    worker_frames = [
        (f, data.acquisitions[f.draw]) for f in frames if f.draw in data.acquisitions
    ]
    if not worker_frames:
        return None
    pending = [a.ready - f.callback for f, a in worker_frames if a.ready > f.callback]
    return {
        "draws": len(worker_frames),
        "pending_at_callback": len(pending),
        "queue_delay_ms": _milliseconds(
            [a.started - a.queued for _, a in worker_frames]
        ),
        "drawable_wait_ms": _milliseconds(
            [a.ready - a.started for _, a in worker_frames]
        ),
        "callback_to_ready_ms": _milliseconds(pending),
        "handoff_ms": _milliseconds(
            [
                data.gpui_starts[f.callback] - max(f.callback, a.ready)
                for f, a in worker_frames
            ]
        ),
        "ready_to_draw_ms": _milliseconds(
            [frame.draw - a.ready for frame, a in worker_frames]
        ),
    }


def _target_timing(data: Recording, frames: list[Frame]) -> TargetTiming | None:
    targeted = [
        (frame, data.targets[frame.callback])
        for frame in frames
        if frame.callback in data.targets
    ]
    if not targeted:
        return None
    leads = [target - frame.submitted for frame, target in targeted]
    differences = [
        data.presentations[frame.draw] - target
        for frame, target in targeted
        if data.presentations[frame.draw]
    ]
    positions = Counter(
        bisect_right(
            (
                frame.callback,
                data.gpui_starts.get(frame.callback, frame.callback),
                frame.draw,
                frame.ready,
                frame.submitted,
            ),
            target,
        )
        for frame, target in targeted
    )
    return {
        "draws_with_target": len(targeted),
        "nonzero_draws_with_target": len(differences),
        "submitted_after_target": sum(lead < 0 for lead in leads),
        "min_submit_lead_ms": round(1000 * min(leads), 3),
        "display_minus_target_ms": _milliseconds(differences),
        "estimate_position": {
            "before_callback": positions[0],
            "before_gpui_callback": positions[1],
            "before_draw": positions[2],
            "during_drawable_wait": positions[3],
            "during_submission": positions[4],
            "at_or_after_submission": positions[5],
        },
    }


def _text_lags(data: Recording, arrivals: list[tuple[int, float]]) -> list[float]:
    prefixes: dict[float, int] = {}
    first_unobserved = inf
    for frame in data.frames:
        shown = data.presentations.get(frame.draw)
        if shown is None:
            first_unobserved = frame.ready
            break
        if shown:
            # A shared display time only establishes the prefix common to both drawables.
            prefixes[shown] = min(prefixes.get(shown, frame.parsed), frame.parsed)

    lags = []
    for shown, size in sorted(prefixes.items()):
        if shown >= first_unobserved:
            break
        while len(lags) < len(arrivals) and arrivals[len(lags)][0] <= size:
            lag = shown - arrivals[len(lags)][1]
            if lag < 0:
                raise ValueError(
                    "A parsed text prefix appears before its recorded update."
                )
            lags.append(lag)
        if len(lags) == len(arrivals):
            break
    return lags


def _longest_gap(times: list[float], start: float, stop: float) -> float | None:
    # Keep both real endpoints even when a pause crosses a measurement boundary.
    return max(
        (b - a for a, b in pairwise(times) if b > start and a < stop),
        default=None,
    )


def summarize(data: Recording, hz: int, seconds: float) -> Report:
    """Report draw outcomes and presentation gaps for one time window."""
    if hz <= 0 or not isfinite(seconds) or seconds <= 0:
        raise ValueError("Both display rate and duration must be positive and finite.")
    start = data.start
    stop = start + seconds
    frames = [frame for frame in data.frames if start <= frame.draw < stop]
    if (
        not frames
        or max(data.callbacks[-1], data.frames[-1].draw) < stop
        or any(f.draw not in data.presentations for f in data.frames if f.draw < stop)
    ):
        raise ValueError(
            "Incomplete measurement. Allow the reply and callbacks to finish."
        )

    nonzero = [frame for frame in frames if data.presentations[frame.draw]]
    zero = [frame for frame in frames if not data.presentations[frame.draw]]
    timestamps = Counter(data.presentations[frame.draw] for frame in nonzero)
    displayed = sorted(timestamps)
    if not displayed:
        raise ValueError(
            "No valid presentation timestamps. Verify visibility and repeat the test."
        )

    steps = [step for step in data.steps if start <= step.timestamp < stop]
    if data.mode == "scroll" and not steps:
        raise ValueError("No scroll samples. Check the active window and test fixture.")
    changed_positions = sum(a.position != b.position for a, b in zip(steps, steps[1:]))
    inactive_draws = sum(not frame.key for frame in frames)
    inactive_steps = sum(not step.active for step in steps)
    intervals = [b - a for a, b in zip(displayed, displayed[1:])]
    in_window = sorted(
        {shown for shown in data.presentations.values() if start <= shown < stop}
    )
    gaps = [b - a for a, b in zip(in_window, in_window[1:])]
    period = 1 / hz
    hitch_threshold = 1.5 * period
    hitches = [gap for gap in gaps if gap > hitch_threshold]

    arrivals = [
        (size, when)
        for size, when in data.received.items()
        if size and start <= when < stop
    ]
    lags = _text_lags(data, arrivals)
    warnings = []
    focus_losses = sum(
        not active for when, active in data.focus_events if start <= when < stop
    )
    text_times = [when for size, when in data.received.items() if size]
    max_text_gap = _longest_gap(text_times, start, stop)
    if not data.active_at_start or inactive_draws or inactive_steps or focus_losses:
        warnings.append(
            "Window inactive during measurement. Exclude from foreground comparisons."
        )
    if data.mode == "scroll" and not changed_positions:
        warnings.append("No visible list movement. Use a notebook with more content.")
    if data.foreground:
        if not text_times or text_times[0] > start or text_times[-1] < stop:
            warnings.append("The reply did not span the full foreground interval.")
        if not arrivals or max_text_gap is None or max_text_gap > 1:
            warnings.append("No new reply text for more than one second.")
        changes = [
            b.timestamp for a, b in pairwise(data.steps) if a.position != b.position
        ]
        if not changes or changes[0] > start or changes[-1] < stop:
            warnings.append("Notebook movement did not span the foreground interval.")
        elif (gap := _longest_gap(changes, start, stop)) is not None and gap > 1:
            warnings.append("No notebook movement for more than one second.")
    elif not arrivals or arrivals[-1][1] < stop - 0.25:
        warnings.append(
            "Text stopped before the measurement ended. Check the reply duration."
        )
    if len(lags) < len(arrivals):
        warnings.append(
            "Some text updates have no confirmed presentation. Check the reply and callback logs."
        )
    if not in_window:
        warnings.append(
            "No Metal presentation times fall inside the measurement clock window."
        )

    return {
        "mode": data.mode,
        "seconds": seconds,
        "foreground_trial": data.foreground,
        "focus_losses": focus_losses,
        "max_text_gap_ms": round(1000 * max_text_gap, 3) if max_text_gap is not None else None,
        "refresh_hz": hz,
        "power_at_start": data.power_at_start,
        "thermal_at_start": data.thermal_at_start,
        "target_frames": round(hz * seconds),
        "callbacks": sum(start <= stamp < stop for stamp in data.callbacks),
        "callback_timing": _callback_timing(data, start, stop, period),
        "deferred_ticks": sum(start <= stamp < stop for stamp in data.deferred_ticks),
        "draws": len(frames),
        "frame_source_draws": dict(
            Counter(
                data.callback_sources.get(frame.callback, "unknown") for frame in frames
            )
        ),
        "worker_acquisition": _worker_timing(data, frames),
        "inactive_draws": inactive_draws,
        "scroll_steps": len(steps),
        "inactive_scroll_steps": inactive_steps,
        "changed_positions": changed_positions,
        "presented": len(displayed),
        "fps": round(len(displayed) / seconds, 2),
        "zero_timestamps": len(zero),
        "nonzero_timestamps": len(nonzero),
        "duplicate_timestamps": len(nonzero) - len(displayed),
        "shared_presentation_times": sum(count > 1 for count in timestamps.values()),
        "interval_ms": _milliseconds(intervals),
        "presented_in_window": len(in_window),
        "fps_in_window": round(len(in_window) / seconds, 2),
        "presentation_gap_ms": _milliseconds(gaps),
        "presentation_gap_count": len(gaps),
        "hitches": {
            "gap_threshold_ms": round(1000 * hitch_threshold, 3),
            "count": len(hitches),
            "excess_ms": round(1000 * sum(gap - period for gap in hitches), 3),
        },
        **_draw_timing(data, frames),
        "draw_timing_by_result": {
            "zero_timestamp": _draw_timing(data, zero),
            "nonzero_timestamp": _draw_timing(data, nonzero),
        },
        "submit_to_present_ms": _milliseconds(
            [data.presentations[f.draw] - f.submitted for f in nonzero]
        ),
        "target_timing": _target_timing(data, frames),
        "text_updates": len(arrivals),
        "text_updates_matched": len(lags),
        "view_to_present_ms": _milliseconds(lags),
        "warnings": warnings,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", nargs="+", type=Path)
    parser.add_argument("--hz", required=True, type=int)
    parser.add_argument("--seconds", type=float, default=10)
    parser.add_argument(
        "--strict", action="store_true", help="Reject trials with measurement warnings."
    )
    args = parser.parse_args()
    reports = []
    for path in args.log:
        try:
            result = summarize(read_recording(path), args.hz, args.seconds)
        except (OSError, ValueError) as error:
            parser.error(f"{path}: {error}")
        warnings = result["warnings"]
        if args.strict and warnings:
            parser.error(f"{path}: {warnings[0]}")
        for warning in warnings:
            logging.warning("%s: %s", path, warning)
        reports.append({"log": str(path), "report": result})
    output = reports[0]["report"] if len(reports) == 1 else reports
    json.dump(output, sys.stdout, indent=2)
    sys.stdout.write("\n")


if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO, format="%(message)s")
    main()
