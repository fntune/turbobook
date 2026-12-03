"""Check that a completed reply survives a thread history write failure in a signed Mac app."""

import argparse
import hashlib
import json
import logging
import os
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable, Iterator
from contextlib import ExitStack, contextmanager
from pathlib import Path
from typing import Any

import ApplicationServices as AX
import AppKit
import Quartz

from reply_peer import CHUNKS, PROMPT, RUN_TITLE, SESSION


CMD = Quartz.kCGEventFlagMaskCommand
REPLY = "".join(CHUNKS)


def _write(path: Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def _read(path: Path) -> Any:
    return json.loads(path.read_text(encoding="utf-8"))


def _digest(path: Path) -> str:
    with path.open("rb") as content:
        return hashlib.file_digest(content, "sha256").hexdigest()


def _wait(probe: Callable[[], Any], description: str) -> Any:
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        time.sleep(0.08)
    raise TimeoutError(f"Timed out waiting for {description}")


def _attr(element: Any, key: str) -> Any:
    if element is not None:
        error, value = AX.AXUIElementCopyAttributeValue(element, key, None)
        if error == AX.kAXErrorSuccess:
            return value
    return None


def _title(node: Any) -> str:
    return _attr(node, "AXTitle") or _attr(node, "AXDescription") or ""


def _nodes(node: Any) -> Iterator[Any]:
    yield node
    for child in _attr(node, "AXChildren") or []:
        yield from _nodes(child)


def _control(root: Any, prefix: str) -> Any:
    return next((node for node in _nodes(root) if _title(node).startswith(prefix)), None)


def _key(pid: int, code: int, flags: int = 0, text: str = "") -> None:
    for down in (True, False):
        event = Quartz.CGEventCreateKeyboardEvent(None, code, down)
        Quartz.CGEventSetFlags(event, flags)
        if text:
            Quartz.CGEventKeyboardSetUnicodeString(event, len(text), text)
        Quartz.CGEventPostToPid(pid, event)
    time.sleep(0.12)


def _action(node: Any, action: str = "AXPress") -> None:
    result = AX.AXUIElementPerformAction(node, action)
    if result:
        raise RuntimeError(f"{action} for {_title(node)} returned {result}")


def _front(app: Any, name: str) -> Any:
    def focused() -> Any:
        window = _attr(app, "AXFocusedWindow")
        return window if _title(window).startswith(name) else None

    return _wait(focused, f"{name} in front")


def _window(app: Any, name: str) -> Any:
    return next((window for window in _attr(app, "AXWindows") or []
                 if _title(window).startswith(name)), None)


def _window_info(pid: int) -> dict:
    rows = Quartz.CGWindowListCopyWindowInfo(Quartz.kCGWindowListOptionOnScreenOnly, 0)
    return next(row for row in rows if row["kCGWindowOwnerPID"] == pid and row["kCGWindowLayer"] == 0)


def _focus_cell(pid: int) -> None:
    assert AppKit.NSWorkspace.sharedWorkspace().frontmostApplication().processIdentifier() == pid
    bounds = _window_info(pid)["kCGWindowBounds"]
    point = (bounds["X"] + 260, bounds["Y"] + 82)
    Quartz.CGWarpMouseCursorPosition(point)
    for action in (Quartz.kCGEventMouseMoved, Quartz.kCGEventLeftMouseDown, Quartz.kCGEventLeftMouseUp):
        event = Quartz.CGEventCreateMouseEvent(None, action, point, Quartz.kCGMouseButtonLeft)
        Quartz.CGEventPost(Quartz.kCGHIDEventTap, event)
    time.sleep(0.2)


def _open_recent(app: Any, name: str) -> Any:
    menu = _attr(app, "AXMenuBar")
    file_menu = _wait(lambda: _control(menu, "File"), "File menu")
    _action(file_menu)
    recent = _wait(lambda: _control(file_menu, "Open Recent"), "Open Recent")
    if _control(recent, name) is None:
        _action(recent)
    _action(_wait(lambda: _control(recent, name), name))
    return _front(app, name)


def _request_close(pid: int, app: Any, name: str) -> None:
    window = _wait(lambda: _window(app, name), name)
    _action(window, "AXRaise")
    _front(app, name)
    _key(pid, 13, CMD)


def _close(pid: int, app: Any, name: str) -> None:
    _request_close(pid, app, name)
    _wait(lambda: _window(app, name) is None, f"{name} closed")


def _capture(output: Path, stage: str, pid: int, app: Any, window: Any) -> str:
    nodes = [{key: str(value) for key in ("AXRole", "AXTitle", "AXDescription", "AXValue", "AXIdentifier")
              if (value := _attr(node, key)) is not None} for node in _nodes(window)]
    _write(output / f"{stage}.json", {"pid": pid, "window": _title(window), "accessibility": nodes})
    assert _title(window) == _title(_attr(app, "AXFocusedWindow"))
    number = _window_info(pid)["kCGWindowNumber"]
    image = output / f"{stage}.png"
    subprocess.run(["screencapture", "-x", "-o", "-l", str(number), image], check=True, timeout=8)
    source = Quartz.CGImageSourceCreateWithURL(AppKit.NSURL.fileURLWithPath_(str(image)), None)
    frame = Quartz.CGImageSourceCreateImageAtIndex(source, 0, None)
    width, height = Quartz.CGImageGetWidth(frame), Quartz.CGImageGetHeight(frame)
    left = width * 780 // 1100
    crop = Quartz.CGImageCreateWithImageInRect(frame, Quartz.CGRectMake(left, 0, width - left, height))
    transcript = output / f"{stage}-transcript.png"
    target = Quartz.CGImageDestinationCreateWithURL(
        AppKit.NSURL.fileURLWithPath_(str(transcript)), "public.png", 1, None,
    )
    Quartz.CGImageDestinationAddImage(target, crop, None)
    if not Quartz.CGImageDestinationFinalize(target):
        raise RuntimeError(f"Cannot save {transcript}")
    text = subprocess.check_output(
        ["tesseract", transcript, "stdout", "--psm", "6"],
        stderr=subprocess.DEVNULL, text=True, timeout=8,
    )
    (output / f"{stage}.txt").write_text(text, encoding="utf-8")
    return text


def _reply(output: Path, stage: str, pid: int, app: Any, window: Any) -> None:
    try:
        _action(_wait(lambda: _control(window, "View reply"), "cell View reply"))
        _wait(lambda: _control(window, "Inspect run · ReplyFixture.tb"), "agent run receipt")
        _action(_wait(lambda: _control(window, "Agent activity (1)"), "agent activity"))
        _wait(lambda: _control(window, "Hide agent activity"), "expanded agent activity")
    finally:
        text = _capture(output, stage, pid, app, window)
    assert all(text.count(chunk.strip()) == 1 for chunk in CHUNKS), text
    assert text.splitlines().count("Completed") == 1 and RUN_TITLE in text, text


def _allow_retry(out: Path, pid: int, app: Any, book: Path, recovery_dir: Path) -> None:
    running = AppKit.NSRunningApplication.runningApplicationWithProcessIdentifier_(pid)
    assert running.terminate()
    _wait(lambda: _control(app, "Retry Save"), "blocked AppKit quit")
    _capture(out, "02-quit-blocked", pid, app, _attr(app, "AXFocusedWindow"))
    _action(_wait(lambda: _control(app, "Keep Open"), "Keep Open"))
    _wait(lambda: _control(app, "Keep Open") is None, "quit prompt dismissed")
    assert _window(app, book.name) is not None and not running.isTerminated()
    _request_close(pid, app, book.name)
    retry = _wait(lambda: _control(app, "Retry Save"), "blocked-close retry")
    _capture(out, "02-close-blocked", pid, app, _attr(app, "AXFocusedWindow"))
    assert _window(app, book.name) is not None and not os.access(recovery_dir, os.W_OK)
    clipboard = AppKit.NSPasteboard.generalPasteboard()
    original_items = [
        {kind: item.dataForType_(kind) for kind in item.types()}
        for item in clipboard.pasteboardItems() or []
    ]
    prior_count = clipboard.changeCount()
    _action(_wait(lambda: _control(app, "Copy Reply"), "Copy Reply"))
    _wait(lambda: clipboard.changeCount() != prior_count, "clipboard update")
    copied_count = clipboard.changeCount()
    try:
        copied = clipboard.stringForType_(AppKit.NSPasteboardTypeString)
        assert copied == REPLY, copied
        (out / "copied-reply.txt").write_text(copied, encoding="utf-8")
        _wait(lambda: (button := _control(app, "Retry Save")) and button != retry,
              "Retry Save after Copy Reply")
        _capture(out, "02-reply-copied", pid, app, _attr(app, "AXFocusedWindow"))
    finally:
        if clipboard.changeCount() == copied_count:
            items = []
            for original in original_items:
                item = AppKit.NSPasteboardItem.alloc().init()
                for kind, data in original.items():
                    if data is not None:
                        item.setData_forType_(data, kind)
                items.append(item)
            clipboard.clearContents()
            if items:
                clipboard.writeObjects_(items)
    recovery_dir.chmod(0o700)
    _action(_wait(lambda: _control(app, "Retry Save"), "repaired recovery retry"))
    _wait(lambda: _window(app, book.name) is None, f"{book.name} closed after Retry Save")


@contextmanager
def _desktop(binary: Path, book: Path, env: dict[str, str], log_path: Path) -> Iterator[tuple]:
    with log_path.open("a", encoding="utf-8") as log:
        process = subprocess.Popen([binary, book], env=env, stdout=log, stderr=log)
        app = AX.AXUIElementCreateApplication(process.pid)
        try:
            running = _wait(lambda: AppKit.NSRunningApplication.runningApplicationWithProcessIdentifier_(
                process.pid), "Turbobook process")
            _wait(lambda: _window(app, book.name), book.name)
            running.activateWithOptions_(AppKit.NSApplicationActivateIgnoringOtherApps)
            _wait(lambda: running.isActive(), "Turbobook active")
            window = _front(app, book.name)
            _wait(lambda: _control(window, "Python source for cell 1"), "notebook Python cell")
            yield process, app, window
        finally:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=8)


def _run(bundle: Path, out: Path, runtime: str, double_failure: bool) -> None:
    first = out / "first" / "ReplyFixture.tb"
    second = out / "second" / "OtherProject.tb"
    marker = first.parent / "executions.txt"
    books = (first,) if double_failure else (first, second)
    for book in books:
        book.parent.mkdir()
        source = f"with open({str(marker)!r}, 'a') as file:\n    file.write('executed\\n')\n"
        _write(book, {"version": 1, "metadata": {}, "cells": [
            {"type": "code", "id": "fixture", "source": source, "outputs": [], "meta": {}},
        ]})
    state = Path(runtime) / "state"
    desktop = state / "desktop"
    desktop.mkdir(parents=True, mode=0o700)
    peer = Path(__file__).resolve().with_name("reply_peer.py")
    python = Path(sys.executable).resolve(strict=True)
    _write(desktop / "settings.json", {"material": "frame", "editing_mode": "standard", "adapter": {
        "executable": str(python), "arguments": [str(peer)],
    }, "project_folders": [str(book.parent) for book in books]})
    env = os.environ | {"TURBOBOOK_STATE_DIR": str(state), "TURBOBOOK_RUNTIME_DIR": runtime}
    cli = bundle / "Contents/Helpers/turbobook"
    binary = bundle / "Contents/MacOS/Turbobook"
    project_id = hashlib.sha256(os.fsencode(first.parent)).hexdigest()
    history = desktop / "threads" / project_id
    recovery = desktop / "reply-recovery" / project_id
    log_path = out / "desktop.log"
    _write(out / "package.json", {str(path): _digest(path) for path in (cli, binary)})

    def command(book: Path, *args: str) -> dict:
        data = subprocess.check_output([cli, "--notebook", book, *args], env=env, text=True, timeout=15)
        return json.loads(data)

    with ExitStack() as cleanup:
        for book in books:
            command(book, "--python", str(python), "session", "start")
            cleanup.callback(command, book, "session", "stop", "--force")
        with _desktop(binary, first, env, log_path) as (process, app, window):
            pid = process.pid
            _focus_cell(pid)
            _key(pid, 40, CMD)
            try:
                _wait(lambda: _control(window, "Cell agent prompt"), "cell agent composer")
                for letter in PROMPT:
                    _key(pid, 0, text=letter)
                _wait(lambda: _attr(_control(window, "Cell agent prompt"), "AXValue") == PROMPT,
                      "exact prompt in composer")
            except TimeoutError:
                _capture(out, "composer-failure", pid, app, window)
                raise
            _key(pid, 36, CMD)
            receipt = first.parent / "run-receipt.json"
            _wait(receipt.is_file, "ACP fixture notebook run")
            run_id = _read(receipt)["run"]
            assert command(first, "run", "wait", run_id)["data"]["run"]["outcome"] == "succeeded"
            _wait(lambda: _control(window, "Result technical details"), "run result in notebook")
            before_save = first.read_bytes()
            _key(pid, 1, CMD)
            _wait(lambda: first.read_bytes() != before_save, "notebook save")
            trail, = history.glob("*.json")
            running = _read(trail)
            assert len(running["turns"]) == 1 and running["turns"][0]["status"] == "Running"
            original_mode = history.stat().st_mode & 0o777
            cleanup.callback(history.chmod, original_mode)
            history.chmod(0o500)
            assert not os.access(history, os.W_OK)
            if double_failure:
                recovery.parent.mkdir(mode=0o500)
                cleanup.callback(recovery.parent.chmod, 0o700)
                assert not os.access(recovery.parent, os.W_OK)
            (first.parent / "complete-reply").touch()
            _wait(lambda: "Turbobook agent reply history" in log_path.read_text(encoding="utf-8"),
                  "canonical history write failure")
            _reply(out, "01-completed-with-history-blocked", pid, app, window)
            assert _read(trail) == running
            _write(out / "canonical-while-blocked.json", running)
            if double_failure:
                _allow_retry(out, pid, app, first, recovery.parent)
            else:
                _open_recent(app, second.name)
                _close(pid, app, first.name)
                _front(app, second.name)
                assert process.poll() is None
                window = _open_recent(app, first.name)
                _reply(out, "02-reopened-with-other-project-open", pid, app, window)
                _close(pid, app, second.name)
                _close(pid, app, first.name)
            assert process.wait(timeout=8) == 0
        assert not os.access(history, os.W_OK), f"History writable before restart: {history.stat().st_mode:o}"
        with _desktop(binary, first, env, log_path) as (process, app, window):
            restarted = process.pid
            assert restarted != pid
            assert not os.access(history, os.W_OK), f"History writable after restart: {history.stat().st_mode:o}"
            _reply(out, "03-restarted-with-history-blocked", restarted, app, window)
            assert _read(trail) == running
            saved, = recovery.glob("*.json")
            recovered = _read(saved)
            _write(out / "recovery-before-repair.json", recovered)
            _close(restarted, app, first.name)
            assert process.wait(timeout=8) == 0
        history.chmod(original_mode)
        with _desktop(binary, first, env, log_path) as (process, app, window):
            _reply(out, "04-reopened-after-history-repair", process.pid, app, window)
            record = _read(trail)
            assert record == recovered
            assert record["id"] == running["id"] and record["session"] == SESSION
            turn, = record["turns"]
            assert turn["id"] == running["turns"][0]["id"] and turn["session"] == SESSION
            assert turn["response"] == REPLY and turn["status"] == "Complete"
            assert turn["activity"] == [f"{RUN_TITLE} · Completed"]
            link, = turn["links"]
            assert link["run"] == run_id and not list(recovery.glob("*.json"))
            _close(process.pid, app, first.name)
            assert process.wait(timeout=8) == 0
        requests = [json.loads(line)["method"] for line in
                    (first.parent / "agent-wire.jsonl").read_text(encoding="utf-8").splitlines()]
        assert requests == ["initialize", "session/new", "session/prompt"], requests
        assert marker.read_text(encoding="utf-8").splitlines() == ["executed"]
        _write(out / "result.json", {"first_pid": pid, "restart_pid": restarted, "thread": record,
                                    "agent_requests": requests, "cell_executions": 1,
                                    "double_failure": double_failure})
        logging.info("Reply recovery checks passed. Evidence: %s", out)


def main() -> None:
    """Run the Mac desktop check for one signed package."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--double-failure", action="store_true")
    parser.add_argument("--use-foreground", action="store_true",
                        help="Activate the package, send input, and capture its windows on this desktop.")
    args = parser.parse_args()
    if not args.use_foreground:
        parser.error("This check brings Turbobook to the front. Use a dedicated test desktop with "
                     "--use-foreground, or run the headless tests in scripts/desktop/README.md.")
    if not AX.AXIsProcessTrusted() or not Quartz.CGPreflightScreenCaptureAccess():
        parser.error("This Python process needs Accessibility and Screen Recording access.")
    bundle = args.bundle.resolve(strict=True)
    subprocess.run(["codesign", "--verify", "--deep", "--strict", bundle], check=True)
    args.output.mkdir(mode=0o700, parents=True)
    with tempfile.TemporaryDirectory(prefix="tb-reply-", dir="/private/tmp") as runtime:
        _run(bundle, args.output.resolve(strict=True), runtime, args.double_failure)


if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO)
    main()
