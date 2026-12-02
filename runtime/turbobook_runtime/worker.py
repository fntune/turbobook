"""Embedded interpreter for the Rust session host."""

import ast
import base64
import codecs
import contextlib
import datetime
import functools
import io
import json
import math
import numbers
import os
import queue
import signal
import socket
import struct
import sys
import threading
import traceback
import types
import weakref
from collections.abc import Callable, Iterable, Sequence
from typing import Any, NoReturn

MAX_FRAME = 8 * 1024 * 1024
MAX_STREAM_BYTES = 1024 * 1024
MAX_STREAM_EVENTS = 8192
MAX_TEXT_BYTES = 16 * 1024
MAX_DISPLAY_BYTES = 4 * 1024 * 1024
MAX_DISPLAY_EVENTS = 256
MAX_PNG_BYTES = 2 * 1024 * 1024
MAX_PNG_PIXELS = 2560 * 2560
MAX_TABLE_ROWS = 100
MAX_TABLE_COLUMNS = 32
MAX_TABLE_BYTES = 256 * 1024
MAX_VALUE_BYTES = 1024
TABLE_MIME = "application/vnd.turbobook.table+json"
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"


def _encode(value: object) -> bytes:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode(
        "utf-8", errors="replace"
    )


def _clip(text: str, limit: int) -> tuple[str, bool]:
    # Limit the input to the encoder as a Unicode character uses at least one byte.
    encoded = text[:limit].encode("utf-8", errors="replace")
    if len(text) > limit or len(encoded) > limit:
        return encoded[: limit - 3].decode("utf-8", errors="ignore") + "…", True
    return encoded.decode("utf-8"), False


def _scalar(value: Any) -> tuple[str | float | int | bool | None, bool]:
    pandas = sys.modules.get("pandas")
    if value is None or value is getattr(pandas, "NA", None) or value is getattr(pandas, "NaT", None):
        return None, False
    numpy = sys.modules.get("numpy")
    if isinstance(value, bool) or isinstance(value, getattr(numpy, "bool_", ())):
        return bool(value), False
    if isinstance(value, numbers.Integral):
        integer = int(value)
        if -(2**53 - 1) <= integer <= 2**53 - 1:
            return integer, False
        # JSON clients can represent large integers precisely as strings.
        if integer.bit_length() <= 4096:
            return _clip(str(integer), MAX_VALUE_BYTES)
        return ("-…" if integer < 0 else "…"), True
    if isinstance(value, numbers.Real):
        number = float(value)
        return (number if math.isfinite(number) else None), False
    if isinstance(value, (datetime.date, datetime.time)):
        return _clip(value.isoformat(), MAX_VALUE_BYTES)
    if isinstance(value, bytes):
        clipped = value[: MAX_VALUE_BYTES // 4]
        text, truncated = _clip(repr(clipped), MAX_VALUE_BYTES)
        return text, truncated or len(value) > len(clipped)
    return _clip(value if isinstance(value, str) else repr(value), MAX_VALUE_BYTES)


def _capture_table(
    total_rows: int,
    total_columns: int,
    names: Iterable[object],
    types: Iterable[object],
    rows: Iterable[Sequence[object]],
) -> tuple[str, str]:
    columns = [
        {"name": _clip(str(name), 256)[0], "dtype": _clip(str(dtype), 128)[0]}
        for name, dtype in zip(names, types, strict=True)
    ]
    values: list[list[str | float | int | bool | None]] = []
    preview = {
        "total_rows": total_rows,
        "total_columns": total_columns,
        "columns": columns,
        "rows": values,
        "omitted_rows": total_rows,
        "omitted_columns": total_columns - len(columns),
        "truncated_values": 0,
    }
    available = MAX_TABLE_BYTES - len(_encode(preview)) - 32
    for row in rows:
        scalars = [_scalar(value) for value in row]
        converted = [value for value, _ in scalars]
        available -= len(_encode(converted)) + 1
        if available < 0:
            break
        values.append(converted)
        preview["truncated_values"] += sum(truncated for _, truncated in scalars)
    preview["omitted_rows"] = total_rows - len(values)

    heading = f"{total_rows:,} rows × {total_columns:,} columns"
    text_rows = [" | ".join(_clip(column["name"], 24)[0] for column in columns[:8])]
    text_rows.extend(
        " | ".join(_clip("null" if value is None else str(value), 24)[0] for value in row[:8])
        for row in values[:8]
    )
    if total_rows > 8 or total_columns > 8 or preview["truncated_values"]:
        text_rows.append("… (preview)")
    return "\n".join([heading, *text_rows]), _encode(preview).decode("utf-8")


def _table(value: Any) -> tuple[str, str] | None:
    pandas = sys.modules.get("pandas")
    if isinstance(value, getattr(pandas, "DataFrame", ())):
        count, width = value.shape
        subset = value.iloc[:MAX_TABLE_ROWS, :MAX_TABLE_COLUMNS]
        rows = subset.itertuples(index=False, name=None) if width else ([] for _ in range(len(subset)))
        return _capture_table(count, width, subset.columns, subset.dtypes, rows)
    polars = sys.modules.get("polars")
    if isinstance(value, getattr(polars, "DataFrame", ())):
        count, width = value.shape
        subset = value.head(MAX_TABLE_ROWS).select(value.columns[:MAX_TABLE_COLUMNS])
        return _capture_table(count, width, subset.columns, subset.dtypes, subset.iter_rows())
    return None


class _ImageBuffer(io.BytesIO):
    def write(self, data: bytes) -> int:
        if self.tell() + len(data) > MAX_PNG_BYTES:
            raise ValueError("PNG exceeds 2 MiB")
        return super().write(data)


def _png(value: Any) -> bytes | None:
    figure = sys.modules.get("matplotlib.figure")
    if isinstance(value, getattr(figure, "Figure", ())):
        with _ImageBuffer() as buffer:
            width, height = value.get_size_inches()
            dpi = min(value.dpi, 1600 / max(width, height))
            value.savefig(buffer, format="png", dpi=dpi)
            image = buffer.getvalue()
    else:
        render = getattr(value, "_repr_png_", None)
        if not callable(render):
            return None
        image = render()
        if isinstance(image, tuple):
            image = image[0]
        if isinstance(image, str) and len(image) <= 4 * math.ceil(MAX_PNG_BYTES / 3):
            image = base64.b64decode(image, validate=True)

    if image is None:
        return None
    if not isinstance(image, bytes) or not 24 <= len(image) <= MAX_PNG_BYTES:
        raise ValueError("invalid PNG value or PNG exceeds 2 MiB")
    if image[:8] != PNG_SIGNATURE or image[12:16] != b"IHDR":
        raise ValueError("invalid PNG header")
    width, height = struct.unpack(">II", image[16:24])
    if not width or not height or width * height > MAX_PNG_PIXELS:
        raise ValueError("PNG exceeds the pixel limit")
    return image


def _representation(value: Any) -> dict[str, str]:
    table = _table(value)
    if table is not None:
        text, preview = table
        return {"text/plain": text, TABLE_MIME: preview}
    text, _ = _clip(repr(value), MAX_TEXT_BYTES)
    try:
        image = _png(value)
    except Exception as error:
        detail, _ = _clip(str(error), 1024)
        return {"text/plain": f"{text}\n[PNG unavailable: {detail}]"}
    if image is not None:
        return {"text/plain": text, "image/png": base64.b64encode(image).decode("ascii")}
    return {"text/plain": text}


class _Capture:
    def __init__(self, run: str, emit: Callable[[dict[str, Any]], None]) -> None:
        self.run = run
        self.emit = emit
        self.remaining = MAX_STREAM_BYTES
        self.events = MAX_STREAM_EVENTS
        self.truncated = False
        self.display_remaining = MAX_DISPLAY_BYTES
        self.display_events = MAX_DISPLAY_EVENTS
        self.display_truncated = False
        self.displayed_figures: dict[int, weakref.ref[Any] | None] = {}
        self.active = True
        self.lock = threading.RLock()

    def _record_figure(self, value: Any) -> None:
        try:
            ref: weakref.ref[Any] | None = weakref.ref(value)
        except TypeError:
            ref = None
        self.displayed_figures[id(value)] = ref

    def figure_displayed(self, value: Any) -> bool:
        with self.lock:
            key = id(value)
            if key not in self.displayed_figures:
                return False
            ref = self.displayed_figures[key]
            return ref is None or ref() is value

    def forget_figure(self, value: Any) -> None:
        with self.lock:
            key = id(value)
            ref = self.displayed_figures.get(key)
            if ref is None or ref() is None or ref() is value:
                self.displayed_figures.pop(key, None)

    def output(self, output: dict[str, Any]) -> None:
        with self.lock:
            if self.active:
                self.emit({"event": "output", "run": self.run, "output": output})

    def display(self, value: Any) -> None:
        with self.lock:
            if not self.active or self.display_truncated:
                return
            figure = sys.modules.get("matplotlib.figure")
            if isinstance(value, getattr(figure, "Figure", ())):
                self._record_figure(value)
            data = _representation(value)
            output = {"type": "execute_result", "text": data["text/plain"], "data": data}
            self.display_remaining -= len(_encode(output))
            self.display_events -= 1
            if self.display_remaining >= 0 and self.display_events >= 0:
                self.output(output)
            else:
                self.output({"type": "execute_result", "text": "[Cell display output truncated]"})
                self.display_truncated = True

    def stream(self, name: str, text: str) -> None:
        with self.lock:
            for offset in range(0, len(text), MAX_TEXT_BYTES // 4):
                if not self.active or self.truncated:
                    return
                length = min(self.remaining, MAX_TEXT_BYTES)
                piece, clipped = _clip(text[offset:offset + MAX_TEXT_BYTES // 4], max(length, 3))
                self.remaining -= len(piece.encode("utf-8"))
                self.events -= 1
                if self.remaining >= 0 and self.events >= 0:
                    self.output({"type": name, "name": name, "text": piece})
                if clipped or self.remaining < 0 or self.events < 0:
                    self.output({"type": name, "name": name, "text": "\n[Text output truncated]\n"})
                    self.truncated = True

    def finish(self, outcome: str) -> None:
        with self.lock:
            self.active = False
            self.emit({"event": "finished", "run": self.run, "outcome": outcome})


class _BinaryStream(io.BufferedIOBase):
    def __init__(self, capture: _Capture, name: str) -> None:
        self.capture = capture
        self.name = name
        self.decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")

    def writable(self) -> bool:
        return True

    def write(self, data: bytes) -> int:
        with self.capture.lock:
            # Decode in pieces so a single binary write cannot allocate an unbounded preview.
            for offset in range(0, len(data), MAX_TEXT_BYTES):
                if self.capture.truncated or not self.capture.active:
                    break
                self.capture.stream(self.name, self.decoder.decode(data[offset:offset + MAX_TEXT_BYTES]))
        return len(data)

    def finish(self) -> None:
        self.capture.stream(self.name, self.decoder.decode(b"", final=True))


class _TextStream(io.TextIOBase):
    def __init__(self, capture: _Capture, name: str) -> None:
        self.capture = capture
        self.name = name
        self.buffer = _BinaryStream(capture, name)

    @property
    def encoding(self) -> str:
        return "utf-8"

    @property
    def errors(self) -> str:
        return "replace"

    def writable(self) -> bool:
        return True

    def write(self, text: str) -> int:
        if not isinstance(text, str):
            raise TypeError("stream write requires text")
        self.capture.stream(self.name, text)
        return len(text)


def _is_worker_frame(tb: types.TracebackType) -> bool:
    frame = tb.tb_frame
    return frame.f_code.co_filename == _WORKER_FILE and frame.f_globals is _WORKER_GLOBALS


def _trim_traceback(tb: types.TracebackType | None) -> types.TracebackType | None:
    while tb is not None and _is_worker_frame(tb):
        tb = tb.tb_next
    frames: list[types.TracebackType] = []
    current = tb
    while current is not None:
        frames.append(current)
        current = current.tb_next
    while frames and _is_worker_frame(frames[-1]):
        frames.pop()
    if not frames:
        return None
    if frames[-1].tb_next is None:
        return tb
    trimmed: types.TracebackType | None = None
    for node in reversed(frames):
        trimmed = types.TracebackType(trimmed, node.tb_frame, node.tb_lasti, node.tb_lineno)
    return trimmed


def _trim_exception_tracebacks(
    error: BaseException,
) -> list[tuple[BaseException, types.TracebackType | None]]:
    saved: list[tuple[BaseException, types.TracebackType | None]] = []
    seen: set[int] = set()
    pending: list[BaseException] = [error]
    while pending:
        current = pending.pop()
        if id(current) in seen:
            continue
        seen.add(id(current))
        original = current.__traceback__
        trimmed = _trim_traceback(original)
        if trimmed is not original:
            saved.append((current, original))
            current.__traceback__ = trimmed
        if current.__cause__ is not None:
            pending.append(current.__cause__)
        if current.__context__ is not None:
            pending.append(current.__context__)
        if isinstance(current, BaseExceptionGroup):
            pending.extend(current.exceptions)
    return saved


def _error(error: BaseException) -> dict[str, Any]:
    name = type(error).__name__
    try:
        message, _ = _clip(str(error), 4096)
    except Exception:
        message = "[exception message unavailable]"
    saved = _trim_exception_tracebacks(error)
    try:
        stack = [
            _clip(line, 2048)[0]
            for line in traceback.format_exception(error, limit=16)[-20:]
        ]
    finally:
        for exc, original in saved:
            exc.__traceback__ = original
    return {
        "type": "error",
        "text": f"{name}: {message}" if message else name,
        "ename": name,
        "evalue": message,
        "traceback": stack,
    }


_WORKER_FILE = _error.__code__.co_filename
_WORKER_GLOBALS = globals()


class _PyplotLoader:
    def __init__(self, loader: Any, hook: Callable[[Any], None]) -> None:
        self._loader = loader
        self._hook = hook

    def create_module(self, spec: Any) -> Any:
        create = getattr(self._loader, "create_module", None)
        return create(spec) if callable(create) else None

    def exec_module(self, module: Any) -> None:
        self._loader.exec_module(module)
        self._hook(module)

    def __getattr__(self, name: str) -> Any:
        return getattr(self._loader, name)


class _PyplotFinder:
    def __init__(self, hook: Callable[[Any], None]) -> None:
        self._hook = hook
        self._active = False

    def find_spec(
        self,
        fullname: str,
        path: Sequence[str] | None = None,
        target: Any = None,
    ) -> Any:
        if fullname != "matplotlib.pyplot" or self._active:
            return None
        self._active = True
        try:
            for finder in list(sys.meta_path):
                if finder is self:
                    continue
                find_spec = getattr(finder, "find_spec", None)
                if not callable(find_spec):
                    continue
                spec = find_spec(fullname, path, target)
                if spec is not None and callable(getattr(spec.loader, "exec_module", None)):
                    spec.loader = _PyplotLoader(spec.loader, self._hook)
                    return spec
            return None
        finally:
            self._active = False


class _Worker:
    def __init__(self, connection: socket.socket) -> None:
        self.connection = connection
        self.commands: queue.SimpleQueue[tuple[str, str]] = queue.SimpleQueue()
        self.events: queue.SimpleQueue[dict[str, Any]] = queue.SimpleQueue()
        self.capture: _Capture | None = None
        self.namespace: dict[str, Any] = {"__name__": "__main__", "display": self._display}
        self.active_run: str | None = None
        self.pending_interrupt: tuple[str, int] = ("", 0)
        self._interrupt_seq = 0
        self.delivered_interrupt_seq = 0
        self.interrupted_run: str | None = None

    def run(self) -> NoReturn:
        main_thread = threading.get_ident()
        signal.signal(signal.SIGUSR1, self._interrupt)
        os.environ.setdefault("MPLBACKEND", "Agg")
        self._install_pyplot_hook()
        threading.Thread(
            target=self._receive, args=(main_thread,), daemon=True, name="turbobook-commands"
        ).start()
        threading.Thread(target=self._send, daemon=True, name="turbobook-events").start()
        self.events.put({"event": "ready", "version": 1})
        while True:
            run, source = self.commands.get()
            self._execute(run, source)

    def _install_pyplot_hook(self) -> None:
        sys.meta_path.insert(0, _PyplotFinder(self._patch_pyplot))
        pyplot = sys.modules.get("matplotlib.pyplot")
        if pyplot is not None:
            self._patch_pyplot(pyplot)

    def _patch_pyplot(self, module: Any) -> None:
        original = getattr(module, "show", None)

        def show(*_args: Any, **_kwargs: Any) -> None:
            self._flush_figures()

        if callable(original):
            functools.update_wrapper(show, original)
        module.show = show

    def _flush_figures(self) -> None:
        capture = self.capture
        if capture is None:
            return
        pylab = sys.modules.get("matplotlib._pylab_helpers")
        if pylab is None:
            return
        for manager in list(pylab.Gcf.get_all_fig_managers()):
            figure = manager.canvas.figure
            try:
                if not capture.figure_displayed(figure):
                    capture.display(figure)
            finally:
                pylab.Gcf.destroy(manager.num)
                capture.forget_figure(figure)

    def _discard_figures(self) -> None:
        pylab = sys.modules.get("matplotlib._pylab_helpers")
        if pylab is None:
            return
        try:
            pylab.Gcf.destroy_all()
        except Exception:
            pass

    def _interrupt(self, _sig: int, _frame: object) -> None:
        run = self.active_run
        target_run, seq = self.pending_interrupt
        if run is not None and run == target_run and seq > self.delivered_interrupt_seq:
            self.delivered_interrupt_seq = seq
            self.interrupted_run = run
            raise KeyboardInterrupt("Execution interrupted")

    def _receive(self, main_thread: int) -> NoReturn:
        try:
            with self.connection.makefile("rb") as channel:
                while frame := channel.readline(MAX_FRAME + 1):
                    if len(frame) > MAX_FRAME or not frame.endswith(b"\n"):
                        break
                    message = json.loads(frame)
                    if message["command"] == "execute":
                        self.commands.put((message["run"], message["source"]))
                    elif message["command"] == "interrupt":
                        self._interrupt_seq += 1
                        self.pending_interrupt = (message["run"], self._interrupt_seq)
                        signal.pthread_kill(main_thread, signal.SIGUSR1)
                    else:
                        break
        finally:
            _host_disconnected()

    def _send(self) -> NoReturn:
        try:
            while True:
                self.connection.sendall(_encode(self.events.get()) + b"\n")
        finally:
            _host_disconnected()

    def _display(self, value: Any) -> None:
        if self.capture is not None:
            self.capture.display(value)

    def _execute(self, run: str, source: str) -> None:
        capture = _Capture(run, self.events.put)
        stdout = _TextStream(capture, "stdout")
        stderr = _TextStream(capture, "stderr")

        outcome = "succeeded"
        self.interrupted_run = None
        try:
            try:
                self.active_run = run
                self.capture = capture
                self._interrupt(0, None)
                with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                    tree = compile(source, "<cell>", "exec", ast.PyCF_ONLY_AST, dont_inherit=True)
                    assert isinstance(tree, ast.Module)
                    if tree.body and isinstance(tree.body[-1], ast.Expr):
                        final = ast.Expression(tree.body.pop().value)
                        statements = compile(tree, "<cell>", "exec", dont_inherit=True)
                        expression = compile(final, "<cell>", "eval", dont_inherit=True)
                        exec(statements, self.namespace)
                        value = eval(expression, self.namespace)
                        if value is not None:
                            capture.display(value)
                    else:
                        exec(compile(tree, "<cell>", "exec", dont_inherit=True), self.namespace)
                    self._flush_figures()
            finally:
                self.active_run = None
        except BaseException as error:
            self.active_run = None
            self._discard_figures()
            outcome = "interrupted" if isinstance(error, KeyboardInterrupt) else "failed"
            capture.output(_error(error))
        else:
            if self.interrupted_run == run:
                outcome = "interrupted"
        finally:
            stdout.buffer.finish()
            stderr.buffer.finish()
            capture.finish(outcome)
            self.capture = None


def _host_disconnected() -> NoReturn:
    if os.getpgrp() == os.getpid():
        os.killpg(os.getpgrp(), signal.SIGKILL)
    os._exit(0)


def main() -> NoReturn:
    """Start the interpreter on the already-connected private socket."""
    with socket.socket(fileno=int(sys.argv[1])) as connection:
        os.set_inheritable(connection.fileno(), False)
        if sys.version_info < (3, 12):
            connection.sendall(
                _encode({"event": "startup_error", "message": "Turbobook requires Python 3.12 or newer"}) + b"\n"
            )
            raise SystemExit(1)
        sys.argv[:] = [""]
        _Worker(connection).run()


if __name__ == "__main__":
    main()
