import gzip
import json
from pathlib import Path
import sys

import pytest

from scripts.desktop.frames import main, read_recording, summarize


@pytest.mark.parametrize(
    ("original", "replacement", "expected_gap", "problem"),
    [
        ("", "", 900, None),
        (
            "tb-begin 5.7",
            "tb-focus 5.5 false\ntb-focus 5.6 true\ntb-begin 5.7",
            900,
            "Window inactive",
        ),
        ("tb-text 6.1 3 3\n", "", 250, "reply did not span"),
        ("tb-step 4.9 0 4 true Unknown Nominal\n", "", 900, "movement did not span"),
        ("tb-step 6.1 0 24 true Unknown Nominal\n", "", 900, "movement did not span"),
        ("tb-text 4.95", "tb-text 4.0", 1200, "No new reply text"),
        ("tb-text 6.1", "tb-text 6.3", 1100, "No new reply text"),
        ("tb-text 6.1", "tb-text 6.2", 1000, None),
        ("tb-text 6.1 3 3", "tb-text 6.1 3 3\ntb-text 8 4 4", 900, None),
    ],
)
def test_foreground_scroll_requires_focus_motion_and_live_text(
    tmp_path: Path,
    original: str,
    replacement: str,
    expected_gap: int,
    problem: str | None,
) -> None:
    log = tmp_path / "stream.log"
    trace = """tb-step 4.8 0 0 true Unknown Nominal
tb-step 4.9 0 4 true Unknown Nominal
tb-text 4.95 1 1
tb-stream 5.0 100 scroll true Unknown Nominal
tb-foreground
tb-begin 5.1
tb-step 5.11 0 10 true Unknown Nominal
tb-text 5.2 2 2
tb-draw 5.21 5.22 5.23 true
tb-present 5.21 5.25
tb-begin 5.7
tb-step 5.71 0 20 true Unknown Nominal
tb-draw 5.72 5.73 5.74 true
tb-present 5.72 5.75
tb-begin 6.05
tb-text 6.1 3 3
tb-step 6.1 0 24 true Unknown Nominal
"""
    log.write_text(trace.replace(original, replacement))
    report = summarize(read_recording(log), 120, 1)
    assert report["foreground_trial"]
    assert report["max_text_gap_ms"] == expected_gap
    assert report["focus_losses"] == int(problem == "Window inactive")
    if problem is None:
        assert not report["warnings"]
    else:
        assert any(problem in warning for warning in report["warnings"])


def test_unknown_focus_state_invalidates_measurement(tmp_path: Path) -> None:
    log = tmp_path / "stream.log"
    log.write_text("tb-focus 5.1 unknown\n")
    with pytest.raises(ValueError, match="key window state"):
        read_recording(log)


def test_frame_report_counts_display_times_and_preserves_pending_text(
    tmp_path: Path,
) -> None:
    log = tmp_path / "stream.log"
    log.write_text(
        """tb-stream 5.0 100 scroll true Unknown Nominal
tb-begin 5.0
tb-step 5.001 0 0 true Unknown Nominal
tb-text 5.002 4 4
tb-draw 5.003 5.004 5.005 true
tb-begin 5.008
tb-step 5.009 0 10 true Unknown Nominal
tb-text 5.010 8 8
tb-draw 5.011 5.012 5.013 true
tb-present 5.011 5.025
tb-present 5.003 0
tb-begin 5.016
tb-step 5.017 0 20 false Unknown Nominal
tb-draw 5.018 5.019 5.020 false
tb-present 5.018 5.025
tb-begin 5.060
tb-draw 5.062 5.063 5.064 false
"""
    )
    result = summarize(read_recording(log), 120, 0.05)
    assert result["target_frames"] == 6
    assert result["draws"] == 3
    assert result["changed_positions"] == 2
    assert result["inactive_draws"] == 1
    assert result["zero_timestamps"] == 1
    assert result["nonzero_timestamps"] == 2
    assert result["duplicate_timestamps"] == 1
    assert result["shared_presentation_times"] == 1
    assert result["presented"] == 1
    assert result["text_updates_matched"] == 2
    assert result["view_to_present_ms"]["median"] == 19


def test_frame_report_refuses_missing_and_invalid_presentations(tmp_path: Path) -> None:
    log = tmp_path / "stream.log"
    stream = """tb-stream 1.0 100 still true Unknown Nominal
tb-begin 1.0
tb-text 1.001 4 4
tb-draw 1.002 1.003 1.004 true
tb-begin 1.060
tb-draw 1.061 1.062 1.063 true
"""
    log.write_text(stream)
    with pytest.raises(ValueError, match="Incomplete"):
        summarize(read_recording(log), 120, 0.05)
    log.write_text(stream + "tb-present 1.002 0\n")
    with pytest.raises(ValueError, match="No valid"):
        summarize(read_recording(log), 120, 0.05)


def test_report_uses_display_clock_for_gaps_and_common_text_for_shared_times(
    tmp_path: Path,
) -> None:
    log = tmp_path / "stream.log.gz"
    with gzip.open(log, "wt", encoding="utf-8") as source:
        source.write(
            """tb-begin 9.994
tb-draw 9.995 9.996 9.997 true
tb-stream 10.0 100 still true Unknown Nominal
tb-text 10.003 4 4
tb-begin 10.003
tb-target 10.003 10.018
tb-draw 10.004 10.005 10.006 true
tb-present 9.995 10.002
tb-text 10.009 8 8
tb-begin 10.009
tb-target 10.009 10.017
tb-draw 10.010 10.011 10.012 true
tb-begin 10.016
tb-draw 10.017 10.019 10.020 true
tb-present 10.010 10.018
tb-present 10.004 10.018
tb-begin 10.033
tb-draw 10.034 10.035 10.036 true
tb-present 10.017 10.031
tb-begin 10.040
tb-draw 10.041 10.042 10.043 true
tb-present 10.034 10.052
tb-present 10.041 10.058
tb-begin 10.060
"""
        )
    result = summarize(read_recording(log), 120, 0.05)
    assert result["callbacks"] == 5
    assert result["draws"] == 5
    assert result["presented"] == 4
    assert result["presented_in_window"] == 3
    assert result["presentation_gap_count"] == 2
    assert result["interval_ms"]["max"] == 21
    assert result["presentation_gap_ms"]["max"] == 16
    assert result["hitches"] == {
        "gap_threshold_ms": 12.5,
        "count": 2,
        "excess_ms": 12.333,
    }
    assert result["text_updates_matched"] == 2
    assert result["view_to_present_ms"]["median"] == 18.5
    target = result["target_timing"]
    assert target is not None
    assert target["draws_with_target"] == 2
    assert target["submitted_after_target"] == 0
    assert target["min_submit_lead_ms"] == 5
    assert target["display_minus_target_ms"]["max"] == 1
    assert target["estimate_position"]["at_or_after_submission"] == 2


def test_callback_intervals_partition_covered_time(tmp_path: Path) -> None:
    log = tmp_path / "stream.log"
    log.write_text(
        """tb-stream 1.0 100 still true Unknown Nominal
tb-text 1.001 4 4
tb-begin 1.002
tb-draw 1.004 1.005 1.006 true
tb-draw 1.007 1.008 1.009 true
tb-begin 1.012
tb-present 1.004 1.015
tb-present 1.007 1.025
tb-begin 1.032
tb-draw 1.034 1.037 1.040 true
tb-begin 1.044
tb-draw 1.045 1.046 1.047 true
tb-present 1.034 1.050
tb-present 1.045 1.054
tb-begin 1.055
"""
    )
    result = summarize(read_recording(log), 120, 0.05)
    timing = result["callback_timing"]
    assert result["draws"] == 4
    assert timing["intervals"] == 3
    assert timing["intervals_without_draw"] == 1
    assert timing["covered_ms"] == 42
    assert timing["boundary_ms"] == 8
    assert timing["stage_totals_ms"] == {
        "before_gpui_callback": 0,
        "before_and_between_draws": 5,
        "drawable_wait": 5,
        "metal_submit": 5,
        "submit_to_next_callback": 7,
        "without_draw": 20,
    }
    assert timing["submit_to_next_callback_ms"]["max"] == 4
    assert timing["slow_intervals"]["count"] == 1
    assert timing["slow_intervals"]["excess_ms"] == 11.667
    longest = timing["longest_interval"]
    assert longest is not None
    assert longest["offset_ms"] == 12
    assert longest["duration_ms"] == 20
    assert longest["stage_totals_ms"]["without_draw"] == 20


def test_async_acquisition_reports_worker_wait_and_gpui_start_separately(
    tmp_path: Path,
) -> None:
    log = tmp_path / "stream.log"
    log.write_text(
        """tb-stream 1.0 100 still true Unknown Nominal
tb-text 1.001 4 4
tb-begin 1.002 async
tb-target 1.002 1.009
tb-frame-deferred 1.010
tb-resume 1.002 1.018
tb-acquire 1.020 0.994 0.996 1.016
tb-draw 1.020 1.020 1.022 true
tb-present 1.020 1.033
tb-begin 1.025 transaction
tb-target 1.025 1.029
tb-draw 1.028 1.031 1.032 true
tb-present 1.028 1.041
tb-begin 1.040 async
tb-begin 1.051 transaction
"""
    )
    result = summarize(read_recording(log), 120, 0.05)

    assert result["frame_source_draws"] == {"async": 1, "transaction": 1}
    assert result["deferred_ticks"] == 1
    assert result["drawable_wait_ms"]["median"] == 3
    assert result["callback_to_draw_ms"]["max"] == 18
    assert result["gpui_to_draw_ms"]["max"] == 3
    assert result["worker_acquisition"] == {
        "draws": 1,
        "pending_at_callback": 1,
        "queue_delay_ms": {"median": 2, "p95": 2, "max": 2},
        "drawable_wait_ms": {"median": 20, "p95": 20, "max": 20},
        "callback_to_ready_ms": {"median": 14, "p95": 14, "max": 14},
        "handoff_ms": {"median": 2, "p95": 2, "max": 2},
        "ready_to_draw_ms": {"median": 4, "p95": 4, "max": 4},
    }
    timing = result["callback_timing"]
    assert timing["covered_ms"] == 38
    assert timing["stage_totals_ms"] == {
        "before_gpui_callback": 16,
        "before_and_between_draws": 5,
        "drawable_wait": 3,
        "metal_submit": 3,
        "submit_to_next_callback": 11,
        "without_draw": 0,
    }
    targets = result["target_timing"]
    assert targets is not None
    assert targets["submitted_after_target"] == 2
    assert targets["estimate_position"]["before_gpui_callback"] == 1
    assert targets["estimate_position"]["during_drawable_wait"] == 1


@pytest.mark.parametrize(
    ("acquisition", "error"),
    [
        ("", "must have one matching worker acquisition"),
        ("tb-acquire 1.007 1.003 1.004 1.006\n", "ready when GPUI starts"),
    ],
)
def test_async_draw_requires_worker_to_finish_before_gpui_starts(
    tmp_path: Path, acquisition: str, error: str
) -> None:
    log = tmp_path / "stream.log"
    log.write_text(
        """tb-stream 1.0 100 still true Unknown Nominal
tb-text 1.001 4 4
tb-begin 1.002 async
tb-resume 1.002 1.005
tb-draw 1.007 1.007 1.009 true
"""
        + acquisition
    )
    with pytest.raises(ValueError, match=error):
        read_recording(log)


@pytest.mark.parametrize(
    ("presentations", "error"),
    [
        ("tb-present 1.002 nan\n", "Invalid Metal presentation timestamp"),
        ("tb-present 1.002 1.001\n", "precedes drawable acquisition"),
        ("tb-present 1.012 1.020\n", "has no matching draw"),
        ("tb-present 1.002 1.020\ntb-present 1.002 0\n", "Duplicate Metal callback"),
    ],
)
def test_parser_rejects_unusable_presentation_evidence(
    tmp_path: Path,
    presentations: str,
    error: str,
) -> None:
    log = tmp_path / "stream.log"
    log.write_text(
        """tb-stream 1.0 100 still true Unknown Nominal
tb-begin 1.0
tb-text 1.001 4 4
tb-draw 1.002 1.003 1.004 true
"""
        + presentations
    )
    with pytest.raises(ValueError, match=error):
        read_recording(log)


def test_cli_separates_reports_from_warnings_and_can_reject_invalid_trials(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    caplog: pytest.LogCaptureFixture,
) -> None:
    log = tmp_path / "hidden.log"
    log.write_text(
        """tb-stream 1.0 100 still false Unknown Nominal
tb-text 1.001 4 4
tb-begin 1.002
tb-draw 1.003 1.004 1.005 false
tb-present 1.003 1.009
tb-begin 1.070
"""
    )
    args = ["frames", str(log), str(log), "--hz", "120", "--seconds", "0.05"]
    monkeypatch.setattr(sys, "argv", args)
    main()
    reports = json.loads(capsys.readouterr().out)
    assert [item["report"]["inactive_draws"] for item in reports] == [1, 1]
    assert "Window inactive" in caplog.text
    monkeypatch.setattr(sys, "argv", [*args, "--strict"])
    with pytest.raises(SystemExit) as failure:
        main()
    assert failure.value.code == 2
    assert "Window inactive" in capsys.readouterr().err
