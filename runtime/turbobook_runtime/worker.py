"""Embedded interpreter for the Rust session host.

The session host embeds tables.py before this script.
"""

import ast, base64, builtins, codecs, contextlib, datetime, functools, getpass, inspect, io, json, keyword, math, os, queue, re, reprlib, resource, shlex, shutil, signal, socket, statistics, struct, subprocess, sys, threading, time, traceback, types, weakref
from collections import OrderedDict
from collections.abc import Callable, Iterable, Mapping, Sequence
from typing import Any, NoReturn

if "_capture_table" not in globals():
    if __name__ == "__main__":
        from tables import MAX_TABLE_COLUMNS, MAX_TABLE_ROWS, TABLE_MIME, _capture_table, _clip, _encode, _pandas_table, _polars_table
    else:
        from runtime.turbobook_runtime.tables import MAX_TABLE_COLUMNS, MAX_TABLE_ROWS, TABLE_MIME, _capture_table, _clip, _encode, _pandas_table, _polars_table

MAX_FRAME = 8 * 1024 * 1024
MAX_STREAM_BYTES = 1024 * 1024
MAX_STREAM_EVENTS = 8192
MAX_TEXT_BYTES = 16 * 1024
MAX_DISPLAY_BYTES = 4 * 1024 * 1024
MAX_DISPLAY_EVENTS = 256
MAX_PNG_BYTES = 2 * 1024 * 1024
MAX_PNG_PIXELS = 2560 * 2560
MAX_SVG_BYTES = 2 * 1024 * 1024
MAX_RICH_TEXT_BYTES = 256 * 1024
MAX_JSON_BYTES = 512 * 1024
MAX_VARS, MAX_COMPLETIONS, MAX_WIDGETS, MAX_STDIN_PROMPT_BYTES = 200, 100, 256, 4096
_INSP_TTL = {"inspect_vars": 8.0, "complete": 8.0, "introspect_schema": 10.0}
def _fin(v: Any) -> float | None:
    if isinstance(v, (int, float)) and not isinstance(v, bool):
        try:
            if math.isfinite(f := float(v)): return f
        except OverflowError: pass
    return None
def _insp_dl(m: dict[str, Any], d: float, t0: float | None = None) -> float:
    t, o, n = _fin(m.get("timeout_ms")), _fin(m.get("deadline_offset_ms")), time.monotonic()
    dl = n + (min(d, max(0.0, t / 1e3)) if t is not None else d)
    return min(dl, n if o <= 0 else t0 + o / 1e3) if t0 is not None and o is not None else dl
def _insp_exp(c: str, r: str) -> dict[str, Any]:
    return {"event": "variables", "request_id": r, "variables": []} if c == "inspect_vars" else ({"event": "completions", "request_id": r, "items": []} if c == "complete" else {"event": "schema", "request_id": r, "tables": [], "error": "Kernel inspection timed out."})
WIDGET_MIME = "application/vnd.turbobook.widget+json"
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"

_PREVIEW_REPR = reprlib.Repr()
for _k, _v in (("maxlevel", 3), ("maxtuple", 6), ("maxlist", 6), ("maxarray", 6), ("maxdict", 4), ("maxset", 6), ("maxfrozenset", 6), ("maxdeque", 6), ("maxstring", 96), ("maxlong", 40), ("maxother", 120)):
    setattr(_PREVIEW_REPR, _k, _v)


def _telemetry() -> dict[str, Any]:
    rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    return {"pid": os.getpid(), "python_version": f"{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}", "rss_bytes": int(rss) if sys.platform == "darwin" else int(rss) * 1024}


class _TableResult(list[dict[str, Any]]):
    def __init__(self, columns: Sequence[str], dtypes: Sequence[str], rows: Sequence[Sequence[Any]]) -> None:
        self.columns, self.dtypes = list(columns), list(dtypes)
        self._raw_rows = [tuple(row) for row in rows]
        super().__init__(dict(zip(self.columns, row, strict=False)) for row in self._raw_rows)

    @property
    def shape(self) -> tuple[int, int]:
        return (len(self), len(self.columns))

    def iter_table_rows(self, limit: int, col_limit: int) -> Iterable[Sequence[Any]]:
        cols = self.columns[:col_limit]
        if len(self) == len(self._raw_rows):
            return (row[:col_limit] for row in self._raw_rows[:limit])
        return ([item.get(col) for col in cols] for item in self[:limit])


class _Markdown:
    def __init__(self, text: str) -> None:
        self.text = text

    def _repr_markdown_(self) -> str:
        return self.text

    def __repr__(self) -> str:
        return self.text


class _Widget:
    def __init__(self, worker: "_Worker", widget_id: str, kind: str, label: str, value: Any, extra: dict[str, Any] | None = None) -> None:
        self._worker, self.widget_id, self.kind, self.label, self._value, self._extra = worker, widget_id, kind, label, value, dict(extra or {})

    @property
    def value(self) -> Any:
        with self._worker._widgets_lock:
            return self._value

    @value.setter
    def value(self, new_value: Any) -> None:
        with self._worker._widgets_lock:
            self._value = new_value

    def to_payload(self) -> dict[str, Any]:
        with self._worker._widgets_lock:
            return {"widget_id": self.widget_id, "kind": self.kind, "label": self.label, "value": self._value, **self._extra}

    def __repr__(self) -> str:
        return f"Widget({self.kind}, label={self.label!r}, value={self.value!r})"


def _table(value: Any) -> tuple[str, str] | None:
    if isinstance(value, _TableResult):
        count, width = value.shape
        col_names = value.columns[:MAX_TABLE_COLUMNS]
        col_types = value.dtypes[:MAX_TABLE_COLUMNS]
        rows = value.iter_table_rows(MAX_TABLE_ROWS, MAX_TABLE_COLUMNS)
        return _capture_table(count, width, col_names, col_types, rows)
    pandas = sys.modules.get("pandas")
    if isinstance(value, getattr(pandas, "DataFrame", ())):
        return _pandas_table(value)
    polars = sys.modules.get("polars")
    if isinstance(value, getattr(polars, "DataFrame", ())):
        return _polars_table(value)
    return None


class _ImageBuffer(io.BytesIO):
    def write(self, data: bytes) -> int:
        if self.tell() + len(data) > MAX_PNG_BYTES:
            raise ValueError("PNG exceeds 2 MiB")
        return super().write(data)


def _png(value: Any) -> bytes | None:
    figure = sys.modules.get("matplotlib.figure")
    pil_image = sys.modules.get("PIL.Image")
    if isinstance(value, getattr(figure, "Figure", ())):
        with _ImageBuffer() as buffer:
            width, height = value.get_size_inches()
            dpi = min(value.dpi, 1600 / max(width, height))
            value.savefig(buffer, format="png", dpi=dpi)
            image = buffer.getvalue()
    elif isinstance(value, getattr(pil_image, "Image", ())):
        if value.width <= 0 or value.height <= 0 or value.width * value.height > MAX_PNG_PIXELS:
            raise ValueError("PNG exceeds the pixel limit")
        with _ImageBuffer() as buffer:
            value.save(buffer, format="PNG")
            image = buffer.getvalue()
    else:
        if isinstance(value, type):
            return None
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


def _unwrap_repr_result(raw: Any) -> Any:
    if isinstance(raw, tuple) and raw:
        return raw[0]
    return raw


def _call_rich_repr(value: Any, method_name: str) -> Any:
    if isinstance(value, type):
        return None
    method = getattr(value, method_name, None)
    if not callable(method):
        return None
    try:
        return _unwrap_repr_result(method())
    except Exception:
        return None


def _representation(value: Any) -> dict[str, str]:
    if isinstance(value, _Widget):
        text, _ = _clip(repr(value), MAX_TEXT_BYTES)
        payload = _encode(value.to_payload()).decode("utf-8")
        return {"text/plain": text, WIDGET_MIME: payload}
    if isinstance(value, _Markdown):
        text, _ = _clip(value.text, MAX_TEXT_BYTES)
        md, _ = _clip(value.text, MAX_RICH_TEXT_BYTES)
        return {"text/plain": text, "text/markdown": md}

    table = _table(value)
    if table is not None:
        text, preview = table
        return {"text/plain": text, TABLE_MIME: preview}

    text, _ = _clip(repr(value), MAX_TEXT_BYTES)
    data: dict[str, str] = {"text/plain": text}

    try:
        image = _png(value)
    except Exception as error:
        detail, _ = _clip(str(error), 1024)
        data["text/plain"] = f"{text}\n[PNG unavailable: {detail}]"
    else:
        if image is not None:
            data["image/png"] = base64.b64encode(image).decode("ascii")

    svg = _call_rich_repr(value, "_repr_svg_")
    if isinstance(svg, bytes):
        svg = svg.decode("utf-8", errors="replace")
    if isinstance(svg, str) and svg:
        svg_bytes = svg.encode("utf-8", errors="replace")
        if len(svg_bytes) <= MAX_SVG_BYTES:
            data["image/svg+xml"] = svg_bytes.decode("utf-8")

    markdown = _call_rich_repr(value, "_repr_markdown_")
    if isinstance(markdown, str) and markdown:
        data["text/markdown"] = _clip(markdown, MAX_RICH_TEXT_BYTES)[0]

    latex = _call_rich_repr(value, "_repr_latex_")
    if isinstance(latex, str) and latex:
        data["text/latex"] = _clip(latex, MAX_RICH_TEXT_BYTES)[0]

    json_repr = _call_rich_repr(value, "_repr_json_")
    if json_repr is not None:
        try:
            if isinstance(json_repr, str):
                encoded_json = json_repr
            else:
                encoded_json = json.dumps(
                    json_repr, ensure_ascii=False, separators=(",", ":"), default=str
                )
            enc_json = encoded_json.encode("utf-8", errors="replace")
            if len(enc_json) <= MAX_JSON_BYTES:
                data["application/json"] = enc_json.decode("utf-8")
        except Exception:
            pass

    return data


# Output Capture & Streams


class _Capture:
    def __init__(
        self, run: str, emit: Callable[[dict[str, Any]], None],
        chart_bundle: Callable[[Any], dict[str, str]] | None = None,
    ) -> None:
        self.run = run
        self.emit = emit
        self.chart_bundle = chart_bundle
        self.remaining = MAX_STREAM_BYTES
        self.events = MAX_STREAM_EVENTS
        self.truncated = False
        self.display_remaining = MAX_DISPLAY_BYTES
        self.display_events = MAX_DISPLAY_EVENTS
        self.display_truncated = False
        self.displayed_figures: dict[int, weakref.ref[Any] | None] = {}
        self.displayed_widgets: set[str] = set()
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

    def widget_displayed(self, widget: _Widget) -> bool:
        with self.lock:
            return widget.widget_id in self.displayed_widgets

    def output(self, output: dict[str, Any]) -> None:
        with self.lock:
            if self.active:
                self.emit({"event": "output", "run": self.run, "output": output})

    def display_data(self, data: dict[str, str]) -> None:
        with self.lock:
            if not self.active or self.display_truncated:
                return
            output = {"type": "execute_result", "text": data["text/plain"], "data": data}
            self.display_remaining -= len(_encode(output))
            self.display_events -= 1
            if self.display_remaining >= 0 and self.display_events >= 0:
                self.output(output)
            else:
                self.output({"type": "execute_result", "text": "[Cell display output truncated]"})
                self.display_truncated = True

    def display(self, value: Any) -> None:
        with self.lock:
            if not self.active or self.display_truncated:
                return
            figure = sys.modules.get("matplotlib.figure")
            is_figure = isinstance(value, getattr(figure, "Figure", ()))
            if is_figure:
                self._record_figure(value)
            elif isinstance(value, _Widget):
                self.displayed_widgets.add(value.widget_id)
                value._worker._remember_widget(value)
            data = _representation(value)
            if is_figure and self.chart_bundle and "image/png" in data:
                data.update(self.chart_bundle(value))
            self.display_data(data)

    def stream(self, name: str, text: str) -> None:
        with self.lock:
            for offset in range(0, len(text), MAX_TEXT_BYTES // 4):
                if not self.active or self.truncated:
                    return
                length = min(self.remaining, MAX_TEXT_BYTES)
                piece, clipped = _clip(text[offset : offset + MAX_TEXT_BYTES // 4], max(length, 3))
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
            self.emit({"event": "finished", "run": self.run, "outcome": outcome, **_telemetry()})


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
                self.capture.stream(self.name, self.decoder.decode(data[offset : offset + MAX_TEXT_BYTES]))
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


# Traceback Trimming & Error Formatting


def _is_worker_frame(tb: types.TracebackType) -> bool:
    frame = tb.tb_frame
    return frame.f_code.co_filename == _WORKER_FILE and frame.f_globals is _WORKER_GLOBALS


def _is_asyncio_frame(tb: types.TracebackType) -> bool:
    mod = tb.tb_frame.f_globals.get("__name__", "")
    return isinstance(mod, str) and (mod == "asyncio" or mod.startswith("asyncio."))


def _has_cell_frame(tb: types.TracebackType | None) -> bool:
    current = tb
    while current is not None:
        if current.tb_frame.f_code.co_filename == "<cell>":
            return True
        current = current.tb_next
    return False


def _trim_traceback(tb: types.TracebackType | None) -> types.TracebackType | None:
    while tb is not None and _is_worker_frame(tb):
        tb = tb.tb_next
    # When top-level await fails inside user code, skip leading asyncio event-loop frames
    # before the first <cell> frame while preserving user asyncio calls inside <cell>.
    if tb is not None and _is_asyncio_frame(tb) and _has_cell_frame(tb):
        while tb is not None and (_is_asyncio_frame(tb) or _is_worker_frame(tb)):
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


# Lazy Matplotlib Pyplot Hook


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


# Essential Magics & Shell Escapes Preprocessor + Runner

_CELL_MAGIC_RE = re.compile(r"^%%([A-Za-z_][A-Za-z0-9_]*)(?:[ \t]+(.*)|[ \t]*)$")
_LINE_MAGIC_RE = re.compile(r"^([ \t]*)%([A-Za-z_][A-Za-z0-9_]*)(?:[ \t]+(.*)|[ \t]*)$")
_MAGIC_ASSIGN_RE = re.compile(
    r"^([ \t]*)([A-Za-z_][A-Za-z0-9_]*)[ \t]*=[ \t]*%([A-Za-z_][A-Za-z0-9_]*)(?:[ \t]+(.*)|[ \t]*)$"
)
_SHELL_LINE_RE = re.compile(r"^([ \t]*)!(?!=)(.*)$")
_SHELL_ASSIGN_RE = re.compile(r"^([ \t]*)([A-Za-z_][A-Za-z0-9_]*)[ \t]*=[ \t]*!(?!=)(.+)$")
_MAGIC_HELPER = "__turbobook_magic__"


def _advance_line_state(
    line: str,
    triple_quote: str | None,
    bracket_depth: int,
) -> tuple[str | None, int, bool]:
    """Track Python triple-quoted strings, brackets, and trailing backslash continuation."""
    i = 0
    n = len(line)
    in_single_quote: str | None = None
    in_comment = False

    while i < n:
        ch = line[i]
        if triple_quote is not None:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if line[i : i + 3] == triple_quote:
                triple_quote = None
                i += 3
                continue
            i += 1
            continue

        if in_single_quote is not None:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == in_single_quote:
                in_single_quote = None
            i += 1
            continue

        if ch == "#":
            in_comment = True
            break
        if ch in ("'", '"'):
            if line[i : i + 3] == ch * 3:
                triple_quote = ch * 3
                i += 3
            else:
                in_single_quote = ch
                i += 1
            continue
        if ch in "([{":
            bracket_depth += 1
        elif ch in ")]}":
            bracket_depth = max(0, bracket_depth - 1)
        i += 1

    stripped = line.rstrip(" \t\r\n")
    continued = (
        triple_quote is None
        and not in_comment
        and stripped.endswith("\\")
        and (len(stripped) - len(stripped.rstrip("\\"))) % 2 == 1
    )
    return triple_quote, bracket_depth, continued


def _preprocess_source(source: str) -> tuple[str | None, str, str]:
    """Preprocess cell magics, line magics, and shell escapes.

    Returns (cell_magic_name, cell_magic_arg, body_or_python_source).
    When cell_magic_name is None, the 3rd element is valid Python source preserving line numbers.
    """
    lines = source.splitlines(keepends=True)
    if not lines:
        return None, "", source

    # Check for cell magic (%%time / %%timeit / etc.) on the first non-blank line.
    first_non_blank = next((idx for idx, ln in enumerate(lines) if ln.strip()), None)
    if first_non_blank is not None:
        first_line = lines[first_non_blank].rstrip("\r\n")
        match = _CELL_MAGIC_RE.match(first_line)
        if match:
            magic_name = match.group(1)
            magic_arg = (match.group(2) or "").strip()
            body = "".join(lines[first_non_blank + 1 :])
            return magic_name, magic_arg, body

    out_lines: list[str] = []
    triple_quote: str | None = None
    bracket_depth = 0
    continued = False
    i = 0
    total = len(lines)

    while i < total:
        raw_line = lines[i]
        line_ending = "\n" if raw_line.endswith("\n") else ""
        stripped_nl = raw_line.rstrip("\r\n")

        if triple_quote is None and bracket_depth == 0 and not continued:
            shell_match = _SHELL_LINE_RE.match(stripped_nl)
            if shell_match:
                indent = shell_match.group(1)
                cmd_parts = [shell_match.group(2)]
                extra_lines = 0
                while cmd_parts[-1].endswith("\\") and i + 1 < total:
                    cmd_parts[-1] = cmd_parts[-1][:-1]
                    i += 1
                    extra_lines += 1
                    cmd_parts.append(lines[i].rstrip("\r\n"))
                cmd = "".join(cmd_parts).strip()
                out_lines.append(f"{indent}{_MAGIC_HELPER}.shell({cmd!r}){line_ending}")
                out_lines.extend("\n" for _ in range(extra_lines))
                i += 1
                continue

            assign_match = _SHELL_ASSIGN_RE.match(stripped_nl)
            if assign_match:
                indent, var_name, cmd_text = (
                    assign_match.group(1),
                    assign_match.group(2),
                    assign_match.group(3).strip(),
                )
                out_lines.append(
                    f"{indent}{var_name} = {_MAGIC_HELPER}.shell({cmd_text!r}, True){line_ending}"
                )
                i += 1
                continue

            magic_assign_match = _MAGIC_ASSIGN_RE.match(stripped_nl)
            if magic_assign_match:
                indent, var_name, magic_name, magic_arg = (
                    magic_assign_match.group(1),
                    magic_assign_match.group(2),
                    magic_assign_match.group(3),
                    (magic_assign_match.group(4) or "").strip(),
                )
                out_lines.append(
                    f"{indent}{var_name} = {_MAGIC_HELPER}.line({magic_name!r}, {magic_arg!r}){line_ending}"
                )
                i += 1
                continue

            magic_match = _LINE_MAGIC_RE.match(stripped_nl)
            if magic_match:
                indent = magic_match.group(1)
                magic_name = magic_match.group(2)
                magic_arg = (magic_match.group(3) or "").strip()
                out_lines.append(
                    f"{indent}{_MAGIC_HELPER}.line({magic_name!r}, {magic_arg!r}){line_ending}"
                )
                i += 1
                continue

        out_lines.append(raw_line)
        triple_quote, bracket_depth, continued = _advance_line_state(
            stripped_nl, triple_quote, bracket_depth
        )
        i += 1

    return None, "", "".join(out_lines)


def _interpolate_shell(cmd: str, namespace: dict[str, Any]) -> str:
    """Interpolate {var} / {expr} from namespace in shell commands; preserve {{}} and non-Python braces."""
    out: list[str] = []
    i = 0
    n = len(cmd)
    while i < n:
        ch = cmd[i]
        if ch == "{":
            if i + 1 < n and cmd[i + 1] == "{":
                out.append("{")
                i += 2
                continue
            depth = 1
            j = i + 1
            while j < n and depth > 0:
                if cmd[j] == "{":
                    depth += 1
                elif cmd[j] == "}":
                    depth -= 1
                j += 1
            if depth == 0:
                expr = cmd[i + 1 : j - 1].strip()
                if expr:
                    try:
                        if expr in namespace:
                            val = namespace[expr]
                        else:
                            val = eval(expr, namespace)
                    except Exception:
                        out.append(cmd[i:j])
                    else:
                        out.append(str(val))
                else:
                    out.append(cmd[i:j])
                i = j
                continue
        elif ch == "}" and i + 1 < n and cmd[i + 1] == "}":
            out.append("}")
            i += 2
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def _format_duration(seconds: float) -> str:
    if seconds < 1e-6:
        return f"{seconds * 1e9:.1f} ns"
    if seconds < 1e-3:
        return f"{seconds * 1e6:.2f} µs"
    if seconds < 1.0:
        return f"{seconds * 1e3:.2f} ms"
    return f"{seconds:.3f} s"


def _parse_timeit_args(arg: str) -> tuple[int, int, bool, bool, str]:
    """Parse optional -n N, -r R, -q, -o flags from a %timeit / %%timeit argument line."""
    number = 0
    repeat = 5
    quiet = False
    return_result = False
    rest = arg.lstrip()

    while rest.startswith("-"):
        m_num = re.match(r"^-n\s*(\d+)(?:\s+(.*)|$)", rest)
        if m_num:
            number = max(1, int(m_num.group(1)))
            rest = (m_num.group(2) or "").lstrip()
            continue
        m_rep = re.match(r"^-r\s*(\d+)(?:\s+(.*)|$)", rest)
        if m_rep:
            repeat = max(1, int(m_rep.group(1)))
            rest = (m_rep.group(2) or "").lstrip()
            continue
        m_flag = re.match(r"^-([qo])(?:\s+(.*)|$)", rest)
        if m_flag:
            if m_flag.group(1) == "q":
                quiet = True
            else:
                return_result = True
            rest = (m_flag.group(2) or "").lstrip()
            continue
        break

    return number, repeat, quiet, return_result, rest


def _terminate_process_group(proc: subprocess.Popen[bytes]) -> None:
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    except OSError:
        try:
            proc.terminate()
        except OSError:
            return
    try:
        proc.wait(timeout=0.3)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            try:
                proc.kill()
            except OSError:
                pass
        try:
            proc.wait(timeout=1.0)
        except subprocess.TimeoutExpired:
            pass


class _MagicRunner:
    """Executes line/cell magics and shell escapes on behalf of _Worker."""

    def __init__(self, worker: "_Worker") -> None:
        self._worker = worker
        self._oldpwd: str | None = None

    def _run_subprocess(
        self,
        args: str | Sequence[str],
        *,
        shell: bool,
        capture_output: bool = False,
        env: dict[str, str] | None = None,
    ) -> list[str] | None:
        capture = self._worker.capture
        self._worker._interrupt(0, None)
        proc = subprocess.Popen(
            args,
            shell=shell,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            stdin=subprocess.DEVNULL,
            env=env,
            start_new_session=True,
        )
        captured_chunks: list[str] = []
        captured_bytes = 0

        def _pump(pipe: Any, stream_name: str, collect: bool) -> None:
            nonlocal captured_bytes
            fd = pipe.fileno()
            decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")

            def _emit(text: str) -> None:
                nonlocal captured_bytes
                if not text:
                    return
                if collect:
                    rem = MAX_STREAM_BYTES - captured_bytes
                    if rem > 0:
                        enc = text.encode("utf-8")
                        if len(enc) <= rem:
                            captured_chunks.append(text)
                            captured_bytes += len(enc)
                        else:
                            captured_chunks.append(enc[:rem].decode("utf-8", errors="ignore"))
                            captured_bytes = MAX_STREAM_BYTES
                elif capture is not None:
                    capture.stream(stream_name, text)

            try:
                while chunk := os.read(fd, 4096):
                    _emit(decoder.decode(chunk))
                _emit(decoder.decode(b"", final=True))
            except OSError:
                pass
            finally:
                with contextlib.suppress(OSError):
                    pipe.close()

        assert proc.stdout is not None and proc.stderr is not None
        t_out = threading.Thread(
            target=_pump, args=(proc.stdout, "stdout", capture_output), daemon=True
        )
        t_err = threading.Thread(target=_pump, args=(proc.stderr, "stderr", False), daemon=True)
        t_out.start()
        t_err.start()

        try:
            while proc.poll() is None:
                self._worker._interrupt(0, None)
                try:
                    proc.wait(timeout=0.05)
                except subprocess.TimeoutExpired:
                    pass
        except BaseException:
            _terminate_process_group(proc)
            raise
        finally:
            if proc.poll() is None:
                _terminate_process_group(proc)
            t_out.join(timeout=2.0)
            t_err.join(timeout=2.0)

        if capture_output:
            return "".join(captured_chunks).splitlines()
        return None

    def shell(self, cmd: str, capture_output: bool = False) -> list[str] | None:
        expanded = _interpolate_shell(cmd, self._worker.namespace)
        return self._run_subprocess(expanded, shell=True, capture_output=capture_output)

    def _time_source(self, source: str, capture: _Capture | None) -> Any:
        t_cpu0 = os.times()
        t_wall0 = time.perf_counter()
        value = self._worker._exec_python(source, capture, display_final=False)
        t_wall1 = time.perf_counter()
        t_cpu1 = os.times()
        user_dt = max(0.0, t_cpu1.user - t_cpu0.user)
        sys_dt = max(0.0, t_cpu1.system - t_cpu0.system)
        total_cpu = user_dt + sys_dt
        wall_dt = max(0.0, t_wall1 - t_wall0)
        summary = (
            f"CPU times: user {_format_duration(user_dt)}, sys: {_format_duration(sys_dt)}, "
            f"total: {_format_duration(total_cpu)}\n"
            f"Wall time: {_format_duration(wall_dt)}\n"
        )
        if capture is not None:
            capture.stream("stdout", summary)
        else:
            sys.stdout.write(summary)
        return value

    def _timeit_source(self, arg: str, body: str | None, capture: _Capture | None) -> Any:
        number, repeat, quiet, return_result, rest = _parse_timeit_args(arg)
        setup_src = ""
        if body is None:
            stmt_src = rest
        else:
            setup_src = rest
            stmt_src = body
        if not stmt_src.strip():
            raise ValueError("%timeit requires a statement to time")

        ns = dict(self._worker.namespace)
        if setup_src.strip():
            exec(compile(setup_src, "<timeit-setup>", "exec", dont_inherit=True), ns)

        stmt_code = compile(stmt_src, "<timeit>", "exec", dont_inherit=True)

        def _run_n(loops: int) -> float:
            start = time.perf_counter()
            for _ in range(loops):
                exec(stmt_code, ns)
            return time.perf_counter() - start

        if number == 0:
            number = 1
            for candidate in (1, 10, 100, 1_000, 10_000, 100_000, 1_000_000):
                self._worker._interrupt(0, None)
                elapsed = _run_n(candidate)
                number = candidate
                if elapsed >= 0.02:
                    break

        timings: list[float] = []
        for _ in range(repeat):
            self._worker._interrupt(0, None)
            timings.append(_run_n(number) / number)

        mean = statistics.fmean(timings)
        stdev = statistics.stdev(timings) if len(timings) > 1 else 0.0
        loops_word = "loop" if number == 1 else "loops"
        summary = (
            f"{_format_duration(mean)} ± {_format_duration(stdev)} per loop "
            f"(mean ± std. dev. of {repeat} runs, {number:,} {loops_word} each)\n"
        )
        if not quiet:
            if capture is not None:
                capture.stream("stdout", summary)
            else:
                sys.stdout.write(summary)
        if return_result:
            return {
                "mean_seconds": mean,
                "stdev_seconds": stdev,
                "loops": number,
                "repeat": repeat,
                "timings": timings,
            }
        return None

    def cell(self, name: str, arg: str, body: str, capture: _Capture) -> Any:
        if name == "time":
            value = self._time_source(body, capture)
            if value is not None:
                if not (isinstance(value, _Widget) and capture.widget_displayed(value)):
                    capture.display(value)
            return None
        if name == "timeit":
            value = self._timeit_source(arg, body, capture)
            if value is not None:
                capture.display(value)
            return None
        raise ValueError(f"Unknown cell magic: %%{name}")

    def line(self, name: str, arg: str) -> Any:
        capture = self._worker.capture
        if name == "time":
            if not arg:
                raise ValueError("%time requires a statement")
            return self._time_source(arg, capture)

        if name == "timeit":
            return self._timeit_source(arg, None, capture)

        if name == "pwd":
            return os.getcwd()

        if name == "cd":
            target = arg.strip()
            if not target:
                dest = os.path.expanduser("~")
            elif target == "-":
                if self._oldpwd is None:
                    raise FileNotFoundError("No previous directory recorded")
                dest = self._oldpwd
            else:
                try:
                    parts = shlex.split(target)
                    dest = parts[0] if parts else target
                except ValueError:
                    dest = target
                dest = os.path.expanduser(os.path.expandvars(dest))
            prev = os.getcwd()
            os.chdir(dest)
            self._oldpwd = prev
            os.environ["OLDPWD"] = prev
            new_cwd = os.getcwd()
            os.environ["PWD"] = new_cwd
            if capture is not None:
                capture.stream("stdout", new_cwd + "\n")
            return None

        if name == "env":
            if not arg:
                return dict(os.environ)
            if "=" in arg:
                key, val = arg.split("=", 1)
                key = key.strip()
                os.environ[key] = val
                if capture is not None:
                    capture.stream("stdout", f"env: {key}={val}\n")
                return None
            parts = arg.split(None, 1)
            if len(parts) == 2:
                key, val = parts[0], parts[1]
                os.environ[key] = val
                if capture is not None:
                    capture.stream("stdout", f"env: {key}={val}\n")
                return None
            key = parts[0]
            return os.environ[key]

        if name == "whos":
            items = _inspect_variables(self._worker.namespace)
            if not items:
                text = "Interactive namespace is empty.\n"
            else:
                name_w = max(len("Variable"), max(len(v["name"]) for v in items))
                type_w = max(len("Type"), max(len(v["type_name"]) for v in items))
                header = f"{'Variable':<{name_w}}  {'Type':<{type_w}}  Data/Info"
                sep = "-" * min(len(header) + 12, 72)
                rows = [header, sep]
                for v in items:
                    info = v["preview"]
                    if v["shape"]:
                        info = f"{v['shape']}  {info}"
                    rows.append(f"{v['name']:<{name_w}}  {v['type_name']:<{type_w}}  {info}")
                text = "\n".join(rows) + "\n"
            if capture is not None:
                capture.stream("stdout", text)
            return None

        if name == "reset":
            self._worker._reset_namespace()
            return None

        if name == "pip":
            expanded = _interpolate_shell(arg, self._worker.namespace)
            parsed = shlex.split(expanded) if expanded else []
            self._run_subprocess([sys.executable, "-m", "pip", *parsed], shell=False)
            return None

        if name == "uv":
            uv_bin = shutil.which("uv")
            if uv_bin is None:
                raise FileNotFoundError("uv executable not found on PATH")
            expanded = _interpolate_shell(arg, self._worker.namespace)
            parsed = shlex.split(expanded) if expanded else []
            env = dict(os.environ)
            env["UV_PYTHON"] = sys.executable
            if (
                len(parsed) >= 2
                and parsed[0] == "pip"
                and "--python" not in parsed
                and "-p" not in parsed
            ):
                parsed = [parsed[0], parsed[1], "--python", sys.executable, *parsed[2:]]
            self._run_subprocess([uv_bin, *parsed], shell=False, env=env)
            return None

        if name in ("matplotlib", "pylab"):
            os.environ["MPLBACKEND"] = "Agg"
            return None

        raise ValueError(f"Unknown line magic: %{name}")


# Live Variable Introspection & Runtime Completions


def _is_pandas_df(value: Any) -> bool:
    pandas = sys.modules.get("pandas")
    return isinstance(value, getattr(pandas, "DataFrame", ()))


def _is_polars_df(value: Any) -> bool:
    polars = sys.modules.get("polars")
    return isinstance(value, getattr(polars, "DataFrame", ()))


def _var_columns(value: Any) -> list[list[str]]:
    try:
        if isinstance(value, _TableResult) or _is_pandas_df(value) or _is_polars_df(value):
            return [[_clip(str(c), 128)[0], _clip(str(dt), 64)[0]] for c, dt in zip(value.columns[:200], value.dtypes[:200], strict=False)]
    except Exception:
        pass
    return []


def _var_shape(value: Any) -> str | None:
    try:
        if isinstance(value, _TableResult) or _is_pandas_df(value) or _is_polars_df(value):
            rows, cols = value.shape
            return f"({rows}, {cols})"
        shape = getattr(value, "shape", None)
        if isinstance(shape, tuple) and all(isinstance(d, int) for d in shape):
            return str(shape)
        if isinstance(value, (list, tuple, dict, set, frozenset, bytes, bytearray)):
            return str(len(value))
    except Exception:
        pass
    return None


def _var_size_bytes(value: Any) -> int | None:
    try:
        if _is_pandas_df(value):
            return int(value.memory_usage(deep=False).sum())
        if _is_polars_df(value):
            return int(value.estimated_size())
        nbytes = getattr(value, "nbytes", None)
        if isinstance(nbytes, int):
            return nbytes
        return int(sys.getsizeof(value))
    except Exception:
        return None


def _safe_preview(value: Any) -> str:
    try:
        if isinstance(value, _TableResult) or _is_pandas_df(value) or _is_polars_df(value):
            rows, cols = value.shape
            col_names = [str(c) for c in list(value.columns)[:4]]
            suffix = ", …" if cols > 4 else ""
            raw = f"{rows:,} rows × {cols:,} cols [{', '.join(col_names)}{suffix}]"
        else:
            raw = _PREVIEW_REPR.repr(value)
    except Exception:
        raw = f"<{type(value).__name__}>"
    single_line = " ".join(raw.splitlines())
    return _clip(single_line, 120)[0]


def _inspect_variables(namespace: dict[str, Any]) -> list[dict[str, Any]]:
    result: list[dict[str, Any]] = []
    for name in sorted(namespace.keys()):
        if len(result) >= MAX_VARS:
            break
        if (name.startswith("__") and name.endswith("__")) or name in ("_tb", "display"):
            continue
        value = namespace.get(name)
        if isinstance(value, types.ModuleType):
            continue
        if isinstance(
            value,
            (types.FunctionType, types.BuiltinFunctionType, types.BuiltinMethodType, type),
        ):
            if getattr(value, "__module__", None) != "__main__":
                continue
        val_type = type(value)
        module_name = getattr(val_type, "__module__", None)
        u = lambda s: s.encode("utf-8", "replace").decode("utf-8")
        result.append(
            {
                "name": u(name),
                "type_name": u(val_type.__name__),
                "module": u(str(module_name)) if module_name else None,
                "shape": _var_shape(value),
                "size_bytes": _var_size_bytes(value),
                "preview": _safe_preview(value),
                "columns": _var_columns(value),
            }
        )
    return result


_SUBSCRIPT_COMPLETE_RE = re.compile(
    r"([A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*)\[(?:\s*\[)?(?:[^\[\]]*,\s*|\s*)(['\"])([^'\"]*)$"
)
_ATTR_COMPLETE_RE = re.compile(
    r"([A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*)\.([A-Za-z_0-9]*)$"
)
_IDENT_COMPLETE_RE = re.compile(r"(?:^|[^A-Za-z0-9_.])([A-Za-z_][A-Za-z0-9_]*)$")


def _resolve_expr(expr: str, namespace: dict[str, Any]) -> tuple[bool, Any]:
    parts = expr.split(".")
    if not parts:
        return False, None
    head = parts[0]
    if head in namespace:
        current = namespace[head]
    elif hasattr(builtins, head):
        current = getattr(builtins, head)
    else:
        return False, None
    for part in parts[1:]:
        try:
            current = getattr(current, part)
        except Exception:
            return False, None
    return True, current


def _format_signature(obj: Any) -> str | None:
    try:
        sig = inspect.signature(obj)
    except (ValueError, TypeError):
        return None
    return _clip(str(sig), 120)[0]


def _classify_value(value: Any, *, on_instance: bool = False) -> tuple[str, str]:
    if isinstance(value, types.ModuleType):
        return "module", "module"
    if isinstance(value, type):
        sig = _format_signature(value)
        return "class", sig or "class"
    if isinstance(value, property):
        return "property", "property"
    if callable(value):
        sig = _format_signature(value)
        kind = "method" if on_instance else "function"
        return kind, sig or type(value).__name__
    if _is_pandas_df(value) or _is_polars_df(value) or isinstance(value, _TableResult):
        rows, cols = value.shape
        return "variable", f"DataFrame ({rows}×{cols})"
    return ("field" if on_instance else "variable"), type(value).__name__


def _complete_code(
    namespace: dict[str, Any], code: str, line: int, col: int
) -> list[dict[str, Any]]:
    lines = code.split("\n")
    if line < 0 or line >= len(lines):
        before = ""
    else:
        before = lines[line][: max(0, col)]

    items: list[dict[str, Any]] = []
    seen: set[str] = set()

    def _add(label: str, kind: str, detail: str | None, insert_text: str | None = None) -> None:
        if label in seen or len(items) >= MAX_COMPLETIONS:
            return
        seen.add(label)
        items.append(
            {
                "label": label,
                "kind": kind,
                "detail": detail,
                "insert_text": insert_text if insert_text is not None else label,
                "source": "runtime",
            }
        )

    # 1. Subscript completions: DataFrame columns (df["col) and dict keys (d["key)
    sub_match = _SUBSCRIPT_COMPLETE_RE.search(before)
    if sub_match:
        expr, _quote, prefix = sub_match.group(1), sub_match.group(2), sub_match.group(3)
        found, obj = _resolve_expr(expr, namespace)
        if not found:
            return []
        cols = _var_columns(obj)
        if cols:
            for col_name, dtype in cols:
                if col_name.startswith(prefix):
                    _add(col_name, "column", dtype)
            return items
        if isinstance(obj, Mapping):
            count = 0
            for key, val in obj.items():
                count += 1
                if count > 500:
                    break
                if isinstance(key, str) and key.startswith(prefix):
                    _add(key, "key", type(val).__name__)
            items.sort(key=lambda item: item["label"])
            return items
        return []

    # 2. Attribute chains: obj.<Tab>, np.lin<Tab>, df.<Tab>
    attr_match = _ATTR_COMPLETE_RE.search(before)
    if attr_match:
        expr, prefix = attr_match.group(1), attr_match.group(2)
        found, obj = _resolve_expr(expr, namespace)
        if not found:
            return []
        show_private = prefix.startswith("_")

        # Include DataFrame columns first for df.<Tab>
        for col_name, dtype in _var_columns(obj):
            if col_name.isidentifier() and col_name.startswith(prefix):
                if show_private or not col_name.startswith("_"):
                    _add(col_name, "column", f"column ({dtype})")

        try:
            names = sorted(set(dir(obj)))
        except Exception:
            names = []

        on_instance = not isinstance(obj, (type, types.ModuleType))
        for name in names:
            if len(items) >= MAX_COMPLETIONS:
                break
            if not show_private and name.startswith("_"):
                continue
            if not name.startswith(prefix):
                continue
            try:
                static = inspect.getattr_static(obj, name)
            except Exception:
                static = None
            if isinstance(static, property):
                _add(name, "property", "property")
                continue
            try:
                attr = getattr(obj, name)
            except Exception:
                _add(name, "field", None)
                continue
            kind, detail = _classify_value(attr, on_instance=on_instance)
            _add(name, kind, detail)
        return items

    # 3. Global & builtin identifiers + Python keywords
    ident_match = _IDENT_COMPLETE_RE.search(before)
    prefix = ident_match.group(1) if ident_match else ""
    show_private = prefix.startswith("_")

    for name in sorted(namespace.keys()):
        if len(items) >= MAX_COMPLETIONS:
            break
        if name == _MAGIC_HELPER:
            continue
        if not show_private and name.startswith("_"):
            continue
        if prefix and not name.startswith(prefix):
            continue
        kind, detail = _classify_value(namespace[name], on_instance=False)
        _add(name, kind, detail)

    if prefix:
        for name in sorted(vars(builtins).keys()):
            if len(items) >= MAX_COMPLETIONS:
                break
            if not show_private and name.startswith("_"):
                continue
            if not name.startswith(prefix):
                continue
            kind, detail = _classify_value(getattr(builtins, name), on_instance=False)
            _add(name, kind, detail)

        for kw in sorted(keyword.kwlist):
            if len(items) >= MAX_COMPLETIONS:
                break
            if kw.startswith(prefix):
                _add(kw, "keyword", "keyword")

    return items


# Lightweight _tb Widget & Display API


class _TurbobookAPI:
    def __init__(self, worker: "_Worker") -> None:
        self._worker, self._seq = worker, 0

    def _new_widget(self, kind: str, label: str, value: Any, extra: dict[str, Any] | None = None, widget_id: str | None = None) -> _Widget:
        with self._worker._widgets_lock:
            if widget_id is None:
                self._seq += 1
                widget_id = f"w_{self._seq}"
            widget = _Widget(self._worker, widget_id, kind, str(label), value, extra)
        self._worker._remember_widget(widget)
        if self._worker.capture is not None:
            self._worker.capture.display(widget)
        return widget

    def input(self, label: str, value: str = "", *, widget_id: str | None = None) -> _Widget:
        return self._new_widget("input", label, str(value), widget_id=widget_id)

    def select(self, label: str, options: Sequence[Any], value: Any = None, *, widget_id: str | None = None) -> _Widget:
        opts = list(options)
        return self._new_widget("select", label, opts[0] if value is None and opts else value, extra={"options": opts}, widget_id=widget_id)

    def slider(self, label: str, min: int | float = 0, max: int | float = 100, step: int | float = 1, value: int | float | None = None, *, widget_id: str | None = None) -> _Widget:
        return self._new_widget("slider", label, min if value is None else value, extra={"min": min, "max": max, "step": step}, widget_id=widget_id)

    def checkbox(self, label: str, value: bool = False, *, widget_id: str | None = None) -> _Widget:
        return self._new_widget("checkbox", label, bool(value), widget_id=widget_id)

    def progress(self, current: int | float, total: int | float, label: str = "") -> None:
        ratio = 0.0 if total <= 0 else max(0.0, min(1.0, float(current) / float(total)))
        percent = round(ratio * 100.0, 1)
        payload = {"kind": "progress", "current": current, "total": total, "percent": percent, "label": str(label)}
        text = f"{label}: {current}/{total} ({percent:.0f}%)" if label else f"{current}/{total} ({percent:.0f}%)"
        if self._worker.capture is not None:
            self._worker.capture.display_data({"text/plain": text, WIDGET_MIME: _encode(payload).decode("utf-8")})

    def markdown(self, text: str) -> None:
        if self._worker.capture is not None:
            self._worker.capture.display(_Markdown(str(text)))

    def display(self, val: Any) -> None:
        self._worker._display(val)


# SQL Cell Execution & Schema Introspection


def _sql_tail_state(sql: str) -> int:
    """Return 0 if only whitespace/complete comments, 1 if in unclosed --, 2 if SQL token, 3 if unclosed /*."""
    i = 0
    n = len(sql)
    while i < n:
        ch = sql[i]
        if ch.isspace():
            i += 1
        elif ch == "-" and i + 1 < n and sql[i + 1] == "-":
            nl = sql.find("\n", i + 2)
            if nl < 0:
                return 1
            i = nl + 1
        elif ch == "/" and i + 1 < n and sql[i + 1] == "*":
            end = sql.find("*/", i + 2)
            if end < 0:
                return 3
            i = end + 2
        else:
            return 2
    return 0


def _split_sqlite_statements(sql: str) -> list[str]:
    import sqlite3

    out: list[str] = []
    n, i, start, tok, trig, depth, dot, bs = len(sql), 0, 0, False, 0, 0, False, False
    while i < n:
        ch = sql[i]
        if ch.isspace():
            i += 1
        elif ch == "-" and i + 1 < n and sql[i + 1] == "-":
            nl = sql.find("\n", i + 2)
            i = n if nl < 0 else nl + 1
        elif ch == "/" and i + 1 < n and sql[i + 1] == "*":
            end = sql.find("*/", i + 2)
            if end < 0:
                tok, i = True, n
            else:
                i = end + 2
        elif ch in ("'", '"', "`"):
            tok, dot, bs = True, False, False
            if trig in (0, 1, 2, 5, 6):
                trig = -1
            i += 1
            while i < n:
                j = sql.find(ch, i)
                if j < 0:
                    i = n
                    break
                i = j + 2 if j + 1 < n and sql[j + 1] == ch else j + 1
                if i == j + 1:
                    break
        elif ch == "[":
            tok, dot, bs = True, False, False
            if trig in (0, 1, 2, 5, 6):
                trig = -1
            end = sql.find("]", i + 1)
            i = n if end < 0 else end + 1
        elif ch == ";":
            dot = False
            if tok:
                if depth == 0:
                    if sqlite3.complete_statement(sql[start : i + 1]):
                        out.append(sql[start:i].strip())
                        start, tok, trig, depth, bs = i + 1, False, 0, 0, False
                    elif trig == 4:
                        depth, bs = 1, True
                elif trig == 4:
                    depth, bs = 1, True
            else:
                start, trig, depth, bs = i + 1, 0, 0, False
            i += 1
        elif ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and (sql[j].isalnum() or sql[j] in "_$"):
                j += 1
            w, tok = sql[i:j].upper(), True
            if not dot:
                if trig == 0:
                    trig = 1 if w == "CREATE" else (5 if w == "EXPLAIN" else -1)
                elif trig == 5:
                    trig = 6 if w == "QUERY" else (1 if w == "CREATE" else -1)
                elif trig == 6:
                    trig = 0 if w == "PLAN" else -1
                elif trig == 1:
                    trig = 3 if w == "TRIGGER" else (2 if w in ("TEMP", "TEMPORARY") else -1)
                elif trig == 2:
                    trig = 3 if w == "TRIGGER" else -1
                elif trig == 3 and w == "BEGIN":
                    trig, depth, bs = 4, 1, True
                elif trig == 4:
                    if w == "CASE":
                        depth += 1
                    elif w == "END":
                        if depth > 1:
                            depth -= 1
                        elif depth == 1 and bs:
                            depth = 0
                    bs = False
            else:
                bs = False
            dot, i = False, j
        elif ch.isdigit():
            tok, dot, bs = True, False, False
            if trig in (0, 1, 2, 5, 6):
                trig = -1
            j = i + 1
            while j < n and (sql[j].isalnum() or sql[j] == "_"):
                j += 1
            i = j
        else:
            tok, dot, bs = True, ch == ".", False
            if trig in (0, 1, 2, 5, 6):
                trig = -1
            i += 1
    if tok and start < n:
        out.append(sql[start:].strip())
    return out


def _split_sql_statements(sql: str) -> list[str]:
    stmts, buf, i, n = [], [], 0, len(sql)
    in_sq = in_dq = in_lc = in_bc = False
    dtag: str | None = None
    while i < n:
        ch, nxt = sql[i], sql[i + 1] if i + 1 < n else ""
        if in_lc:
            buf.append(ch)
            if ch == "\n":
                in_lc = False
            i += 1
        elif in_bc:
            if ch == "*" and nxt == "/":
                buf.append("*/")
                in_bc, i = False, i + 2
            else:
                buf.append(ch)
                i += 1
        elif dtag is not None:
            if sql.startswith(dtag, i):
                buf.append(dtag)
                i, dtag = i + len(dtag), None
            else:
                buf.append(ch)
                i += 1
        elif in_sq:
            buf.append(ch)
            if ch == "'":
                if nxt == "'":
                    buf.append(nxt)
                    i += 2
                    continue
                in_sq = False
            i += 1
        elif in_dq:
            buf.append(ch)
            if ch == '"':
                if nxt == '"':
                    buf.append(nxt)
                    i += 2
                    continue
                in_dq = False
            i += 1
        elif ch == "-" and nxt == "-":
            buf.append("--")
            in_lc, i = True, i + 2
        elif ch == "/" and nxt == "*":
            buf.append("/*")
            in_bc, i = True, i + 2
        elif ch == "'":
            buf.append(ch)
            in_sq, i = True, i + 1
        elif ch == '"':
            buf.append(ch)
            in_dq, i = True, i + 1
        elif ch == "$" and (m_tag := re.match(r"^\$[A-Za-z0-9_]*\$", sql[i:])):
            dtag = m_tag.group(0)
            buf.append(dtag)
            i += len(dtag)
        elif ch == ";":
            stmt = "".join(buf).strip()
            if stmt and _sql_tail_state(stmt) >= 2:
                stmts.append(stmt)
            buf, i = [], i + 1
        else:
            buf.append(ch)
            i += 1
    tail = "".join(buf).strip()
    if tail and _sql_tail_state(tail) >= 2:
        stmts.append(tail)
    return stmts


def _infer_column_types(col_names: Sequence[str], rows: Sequence[Sequence[Any]]) -> list[str]:
    inferred: list[str] = []
    sample = rows[:100]
    for col_idx in range(len(col_names)):
        seen_types: set[str] = set()
        for row in sample:
            if col_idx >= len(row):
                continue
            val = row[col_idx]
            if val is None:
                continue
            if isinstance(val, bool):
                seen_types.add("boolean")
            elif isinstance(val, int):
                seen_types.add("integer")
            elif isinstance(val, float):
                seen_types.add("real")
            elif isinstance(val, bytes):
                seen_types.add("blob")
            elif isinstance(val, (datetime.date, datetime.datetime)):
                seen_types.add("timestamp")
            else:
                seen_types.add("text")
        if not seen_types:
            inferred.append("null")
        elif len(seen_types) == 1:
            inferred.append(next(iter(seen_types)))
        elif seen_types == {"integer", "real"}:
            inferred.append("real")
        else:
            inferred.append("text")
    return inferred


def _dedupe_column_names(names: Sequence[str]) -> list[str]:
    counts: dict[str, int] = {}
    unique: list[str] = []
    for name in names:
        n = counts.get(name, 0)
        counts[name] = n + 1
        unique.append(name if n == 0 else f"{name}_{n}")
    return unique


def _build_bound_result(
    col_names: Sequence[str], col_types: Sequence[str], rows: Sequence[Sequence[Any]]
) -> Any:
    # Prefer Pandas if cleanly importable, then Polars, else lightweight _TableResult (list of dicts).
    try:
        import pandas as pd  # type: ignore[import-not-found]

        return pd.DataFrame(rows, columns=list(col_names))
    except Exception:
        pass

    try:
        import polars as pl  # type: ignore[import-not-found]

        unique_names = _dedupe_column_names(col_names)
        if not rows:
            return pl.DataFrame({name: [] for name in unique_names})
        return pl.DataFrame(rows, schema=unique_names, orient="row", strict=False)
    except Exception:
        pass

    return _TableResult(col_names, col_types, rows)


def _normalize_connection(connection: dict[str, Any] | None) -> dict[str, Any]:
    if not connection:
        return {"type": "duckdb", "path": ":memory:"}
    spec = dict(connection)
    raw_kind = str(spec.get("type") or spec.get("kind") or "duckdb").strip().lower()
    aliases = {"postgresql": "postgres", "sqlite3": "sqlite"}
    spec["type"] = aliases.get(raw_kind, raw_kind)
    return spec


def _expand_db_path(path: str | None) -> str:
    if not path or path == ":memory:":
        return ":memory:"
    if path.startswith("file:"):
        return path
    return os.path.expanduser(os.path.expandvars(path))


_SQL_KW = frozenset(
    "add all alter analyse analyze and anti any array as asc asof asymmetric at authorization autoincrement "
    "between binary both by case cast check collate collation column commit concurrently constraint create "
    "cross default deferrable delete desc describe distinct do drop else end escape except exists false fetch "
    "for foreign freeze from full glob group having ilike in index initially inner insert intersect into is "
    "isnull join lambda lateral leading left like limit natural not nothing notnull null offset on only or "
    "order outer overlaps pivot pivot_longer pivot_wider placing positional primary qualify references "
    "returning right select semi set show similar some summarize symmetric table tablesample then to trailing "
    "transaction true union unique unpack unpivot update using values variadic verbose when where window with".split()
)


def _is_plain_sql_ident(s: str) -> bool:
    return bool(s) and s[0].isascii() and (s[0].isalpha() or s[0] == "_") and all(c.isascii() and (c.isalnum() or c == "_") for c in s) and s.lower() not in _SQL_KW


def _quote_sql_ident(s: str) -> str:
    return '"' + s.replace('"', '""') + '"'


def _format_sql_table_name(parts: tuple[str, ...]) -> str:
    return ".".join(p if _is_plain_sql_ident(p) else _quote_sql_ident(p) for p in parts)


def _preview_sql_for_table(entry: dict[str, Any], limit: int = 50) -> str:
    tbl = entry.get("table")
    if isinstance(tbl, str) and tbl:
        parts = [p for p in (entry.get("catalog"), entry.get("schema"), tbl) if isinstance(p, str) and p]
        return f"SELECT * FROM {'.'.join(_quote_sql_ident(p) for p in parts)} LIMIT {limit}"
    return f"SELECT * FROM {_quote_sql_ident(str(entry.get('name') or ''))} LIMIT {limit}"


def _duckdb_in_tx(conn: Any) -> bool:
    if not (callable(getattr(conn, "extract_statements", None)) and callable(getattr(conn, "rollback", None))):
        return False
    try:
        r1 = conn.execute("SELECT txid_current()").fetchall()
        r2 = conn.execute("SELECT txid_current()").fetchall()
        return len(r1) == 1 and len(r2) == 1 and r1[0][0] == r2[0][0]
    except Exception as err:
        m = str(err).lower()
        return "transaction" in m or "aborted" in m


def _duckdb_temp_views(conn: Any) -> set[str] | None:
    if not (callable(getattr(conn, "extract_statements", None)) and callable(getattr(conn, "rollback", None))):
        return None
    try:
        rows = conn.execute("SELECT view_name FROM duckdb_views() WHERE database_name='temp' AND schema_name='main'").fetchall()
        return {str(r[0]) for r in rows}
    except Exception:
        return None


class _SqlEngine:
    def __init__(self) -> None:
        self._memory_conns: dict[tuple[str, str], Any] = {}
        self._duckdb_registered: dict[int, set[str]] = {}

    def _namespace_dataframes(self, namespace: dict[str, Any]) -> dict[str, Any]:
        pa_table = getattr(sys.modules.get("pyarrow"), "Table", ())
        return {k: v for k, v in list(namespace.items()) if k.isidentifier() and not k.startswith("_") and (_is_pandas_df(v) or _is_polars_df(v) or isinstance(v, pa_table))}

    def _reconcile_duckdb(self, conn: Any, namespace: dict[str, Any] | None = None, *, clear_all: bool = False) -> None:
        tracked = self._duckdb_registered.get(id(conn))
        if not tracked:
            return
        in_tx = _duckdb_in_tx(conn)
        keep = set() if clear_all or namespace is None else set(self._namespace_dataframes(namespace))
        rem, unreg = set(tracked), set()
        for name in list(rem):
            if name in keep:
                continue
            with contextlib.suppress(Exception):
                conn.unregister(name)
                unreg.add(name)
        if unreg and not in_tx:
            views = _duckdb_temp_views(conn)
            for name in unreg:
                if views is None or name not in views:
                    rem.discard(name)
        if rem:
            self._duckdb_registered[id(conn)] = rem
        else:
            self._duckdb_registered.pop(id(conn), None)

    def reset_namespace_bindings(self) -> None:
        for (kind, _), conn in list(self._memory_conns.items()):
            if kind == "duckdb":
                self._reconcile_duckdb(conn, clear_all=True)

    def _get_sqlite_conn(self, spec: dict[str, Any]) -> tuple[Any, bool]:
        import sqlite3

        path = _expand_db_path(spec.get("path") or spec.get("database"))
        if path == ":memory:":
            key = ("sqlite", str(spec.get("name") or ":memory:"))
            conn = self._memory_conns.get(key)
            if conn is None:
                conn = sqlite3.connect(":memory:")
                self._memory_conns[key] = conn
            return conn, False
        return sqlite3.connect(path), True

    def _get_duckdb_conn(
        self, spec: dict[str, Any], namespace: dict[str, Any] | None = None
    ) -> tuple[Any, bool]:
        try:
            import duckdb  # type: ignore[import-not-found]
        except ImportError as err:
            raise RuntimeError(
                "DuckDB is not installed in this Python environment. "
                "Install it with '%pip install duckdb' or use a 'sqlite' connection."
            ) from err

        path = _expand_db_path(spec.get("path") or spec.get("database"))
        if path == ":memory:":
            key = ("duckdb", str(spec.get("name") or ":memory:"))
            conn = self._memory_conns.get(key)
            if conn is None:
                conn = duckdb.connect(":memory:")
                self._memory_conns[key] = conn
            should_close = False
        else:
            conn = duckdb.connect(path)
            should_close = True

        if namespace is not None:
            self._register_namespace_dataframes(conn, namespace, track=not should_close)
        return conn, should_close

    def _register_namespace_dataframes(self, conn: Any, namespace: dict[str, Any], *, track: bool = True) -> None:
        current = self._namespace_dataframes(namespace)
        if not track:
            for k, v in current.items():
                with contextlib.suppress(Exception):
                    conn.register(k, v)
            return
        tracked = set(self._duckdb_registered.get(id(conn), set()))
        in_tx = _duckdb_in_tx(conn)
        unreg, unreg_err, reg_err = set(), {}, {}
        for k in list(tracked):
            try:
                conn.unregister(k)
                unreg.add(k)
            except Exception as err:
                unreg_err[k] = err
        if unreg and not in_tx:
            views = _duckdb_temp_views(conn)
            for k in unreg:
                if views is None or k not in views:
                    tracked.discard(k)
                else:
                    unreg_err[k] = RuntimeError("view remained registered in DuckDB catalog")
        for k, v in current.items():
            try:
                conn.register(k, v)
                tracked.add(k)
                unreg_err.pop(k, None)
            except Exception as err:
                reg_err[k] = err
        if tracked:
            self._duckdb_registered[id(conn)] = tracked
        else:
            self._duckdb_registered.pop(id(conn), None)
        if unreg_err:
            bad = next(iter(unreg_err))
            detail = reg_err.get(bad) or unreg_err[bad]
            raise RuntimeError(f"Failed to synchronize DuckDB DataFrame view {bad!r}: {detail}") from detail

    def _open_external_conn(self, spec: dict[str, Any]) -> tuple[Any, str]:
        kind, extra = spec["type"], dict(spec.get("extra") or {})
        path_val = spec.get("path")
        path_url = path_val if isinstance(path_val, str) and "://" in path_val else None
        url = spec.get("url") or spec.get("dsn") or extra.get("url") or extra.get("dsn") or path_url
        host, port, database = spec.get("host") or "localhost", spec.get("port"), spec.get("database") or ""
        user, password, ssl_mode = spec.get("user") or spec.get("username"), spec.get("password"), spec.get("ssl_mode") or spec.get("sslmode")
        if url and kind in {"mysql", "clickhouse"}:
            import urllib.parse

            parsed = urllib.parse.urlsplit(url)
            if parsed.hostname and not spec.get("host"):
                host = parsed.hostname
            if parsed.port and not port:
                port = parsed.port
            if parsed.username and not user:
                user = urllib.parse.unquote(parsed.username)
            if parsed.password is not None and password is None:
                password = urllib.parse.unquote(parsed.password)
            if parsed.path.lstrip("/") and not database:
                database = parsed.path.lstrip("/")

        if kind == "postgres":
            pg_kwargs: dict[str, Any] = {"host": host, "dbname": database}
            if port:
                pg_kwargs["port"] = int(port)
            if user:
                pg_kwargs["user"] = user
            if password is not None:
                pg_kwargs["password"] = password
            if ssl_mode:
                pg_kwargs["sslmode"] = ssl_mode
            for mod_name in ("psycopg", "psycopg2"):
                try:
                    mod = __import__(mod_name)
                    return (mod.connect(url) if url else mod.connect(**pg_kwargs)), "dbapi"
                except ImportError:
                    pass
            return self._open_sqlalchemy(spec, "postgresql", "psycopg[binary]")

        if kind == "mysql":
            my_kwargs: dict[str, Any] = {"host": host, "database": database}
            if port:
                my_kwargs["port"] = int(port)
            if user:
                my_kwargs["user"] = user
            if password is not None:
                my_kwargs["password"] = password
            for mod_name in ("pymysql", "mysql.connector"):
                try:
                    mod = __import__(mod_name, fromlist=["connect"])
                    return mod.connect(**my_kwargs), "dbapi"
                except ImportError:
                    pass
            return self._open_sqlalchemy(spec, "mysql+pymysql", "pymysql")

        if kind == "snowflake":
            try:
                import snowflake.connector  # type: ignore[import-not-found]

                kwargs = {f: v for f in ("account", "user", "password", "warehouse", "database", "authenticator", "role", "schema") if (v := spec.get(f) or extra.get(f)) is not None}
                return snowflake.connector.connect(**kwargs), "dbapi"
            except ImportError:
                pass
            return self._open_sqlalchemy(spec, "snowflake", "snowflake-connector-python")

        if kind == "bigquery":
            try:
                from google.cloud import bigquery  # type: ignore[import-not-found]

                return bigquery.Client(project=(spec.get("project") or database or extra.get("project")) or None), "bigquery"
            except ImportError:
                pass
            return self._open_sqlalchemy(spec, "bigquery", "google-cloud-bigquery")

        if kind == "clickhouse":
            try:
                import clickhouse_connect  # type: ignore[import-not-found]

                kwargs: dict[str, Any] = {"host": host}
                if port:
                    kwargs["port"] = int(port)
                if user:
                    kwargs["username"] = user
                if password is not None:
                    kwargs["password"] = password
                if database:
                    kwargs["database"] = database
                return clickhouse_connect.get_client(**kwargs), "clickhouse_connect"
            except ImportError:
                pass
            return self._open_sqlalchemy(spec, "clickhouse", "clickhouse-connect")

        raise ValueError(f"Unsupported SQL connection type: {kind!r}")

    def _open_sqlalchemy(self, spec: dict[str, Any], dialect: str, install_hint: str) -> tuple[Any, str]:
        kind = spec["type"]
        try:
            import sqlalchemy  # type: ignore[import-not-found]
        except ImportError as err:
            raise RuntimeError(f"No driver installed for {kind!r}. Install with '%pip install {install_hint}' (or '%pip install sqlalchemy {install_hint}').") from err
        extra = dict(spec.get("extra") or {})
        path_val = spec.get("path")
        path_url = path_val if isinstance(path_val, str) and "://" in path_val else None
        url = spec.get("url") or spec.get("dsn") or extra.get("url") or extra.get("dsn") or path_url
        if url:
            engine = sqlalchemy.create_engine(url)
        else:
            sa_url = sqlalchemy.engine.URL.create(
                drivername=dialect, username=spec.get("user") or spec.get("username"), password=spec.get("password"),
                host=spec.get("host") or "localhost", port=int(spec["port"]) if spec.get("port") else None, database=spec.get("database"),
            )
            engine = sqlalchemy.create_engine(sa_url)
        try:
            conn = engine.connect()
        except Exception as err:
            engine.dispose()
            raise RuntimeError(f"Failed to connect to {kind!r} via SQLAlchemy ({err}). You may need '%pip install {install_hint}'.") from err
        return (engine, conn), "sqlalchemy"

    def execute(
        self,
        sql: str,
        connection: dict[str, Any] | None,
        namespace: dict[str, Any],
        into: str | None,
        capture: _Capture,
    ) -> None:
        spec = _normalize_connection(connection)
        kind = spec["type"]
        if kind == "sqlite":
            statements = _split_sqlite_statements(sql)
        elif kind == "duckdb":
            statements = []
        else:
            statements = _split_sql_statements(sql)
        if kind != "duckdb" and not statements:
            return

        bind_into = bool(into and into.isidentifier())
        col_names: list[str] = []
        col_types: list[str] = []
        rows: list[tuple[Any, ...]] = []
        total_rows = 0
        row_count_exact = True
        rowcount: int = -1

        def _fetch(cursor: Any) -> tuple[list[tuple[Any, ...]], int, bool]:
            if not bind_into and callable(getattr(cursor, "fetchmany", None)):
                fetched = [tuple(r) for r in cursor.fetchmany(MAX_TABLE_ROWS + 1)]
                has_more = len(fetched) > MAX_TABLE_ROWS
                preview_rows = fetched[:MAX_TABLE_ROWS]
                return preview_rows, len(preview_rows), not has_more
            fetched = [tuple(r) for r in cursor.fetchall()]
            return (fetched if bind_into else fetched[:MAX_TABLE_ROWS]), len(fetched), True

        if kind == "sqlite":
            conn, should_close = self._get_sqlite_conn(spec)
            cur = conn.cursor()
            try:
                try:
                    for stmt in statements:
                        cur.execute(stmt)
                        if cur.description:
                            col_names = [str(desc[0]) for desc in cur.description]
                            rows, total_rows, row_count_exact = _fetch(cur)
                            col_types = _infer_column_types(col_names, rows)
                        else:
                            rowcount = cur.rowcount
                finally:
                    # Finalize any active statement (e.g. INSERT ... RETURNING >101 rows) before commit.
                    cur.close()
                conn.commit()
            except BaseException:
                if getattr(conn, "in_transaction", False):
                    with contextlib.suppress(Exception):
                        conn.rollback()
                raise
            finally:
                if should_close:
                    conn.close()

        elif kind == "duckdb":
            conn, should_close = self._get_duckdb_conn(spec, namespace)
            in_tx = (not should_close) and _duckdb_in_tx(conn)
            try:
                if callable(getattr(conn, "extract_statements", None)):
                    parsed = [(st.query, getattr(getattr(st, "type", None), "name", "")) for st in conn.extract_statements(sql)]
                else:
                    parsed = [(st, "") for st in _split_sql_statements(sql)]
                if not parsed:
                    return
                for stmt, st_type in parsed:
                    rel = conn.execute(stmt)
                    if rel is not None and getattr(rel, "description", None):
                        col_names = [str(desc[0]) for desc in rel.description]
                        col_types = [
                            str(desc[1]) if len(desc) > 1 and desc[1] is not None else "ANY"
                            for desc in rel.description
                        ]
                        rows, total_rows, row_count_exact = _fetch(rel)
                        if not row_count_exact and callable(getattr(rel, "abort", None)):
                            with contextlib.suppress(Exception):
                                rel.abort()
                    elif rel is not None:
                        rowcount = getattr(rel, "rowcount", -1)
                    if not should_close and (in_tx or st_type == "TRANSACTION"):
                        now_tx = _duckdb_in_tx(conn)
                        if not now_tx:
                            self._reconcile_duckdb(conn, namespace, clear_all=True)
                            self._register_namespace_dataframes(conn, namespace, track=True)
                        in_tx = now_tx
            except BaseException:
                rolled_back = False
                try:
                    conn.rollback()
                    rolled_back = True
                except Exception:
                    pass
                if not should_close:
                    self._reconcile_duckdb(conn, namespace, clear_all=rolled_back)
                raise
            finally:
                if should_close:
                    conn.close()

        else:
            handle, mode = self._open_external_conn(spec)
            try:
                if mode == "dbapi":
                    cur = handle.cursor()
                    try:
                        for stmt in statements:
                            cur.execute(stmt)
                            if cur.description:
                                col_names = [str(desc[0]) for desc in cur.description]
                                rows, total_rows, row_count_exact = _fetch(cur)
                                col_types = _infer_column_types(col_names, rows)
                            else:
                                rowcount = cur.rowcount
                    finally:
                        with contextlib.suppress(Exception):
                            cur.close()
                    if hasattr(handle, "commit"):
                        handle.commit()
                elif mode == "sqlalchemy":
                    import sqlalchemy  # type: ignore[import-not-found]

                    _engine, sa_conn = handle
                    for stmt in statements:
                        res = sa_conn.execute(sqlalchemy.text(stmt))
                        if res.returns_rows:
                            col_names = [str(k) for k in res.keys()]
                            rows, total_rows, row_count_exact = _fetch(res)
                            col_types = _infer_column_types(col_names, rows)
                        else:
                            rowcount = res.rowcount
                    sa_conn.commit()
                elif mode == "bigquery":
                    import itertools

                    for stmt in statements:
                        job = handle.query(stmt)
                        res = job.result()
                        if res.schema:
                            col_names = [field.name for field in res.schema]
                            col_types = [field.field_type for field in res.schema]
                            if bind_into:
                                rows = [tuple(r.values()) for r in res]
                                total_rows = len(rows)
                                row_count_exact = True
                            else:
                                fetched = [
                                    tuple(r.values())
                                    for r in itertools.islice(res, MAX_TABLE_ROWS + 1)
                                ]
                                has_more = len(fetched) > MAX_TABLE_ROWS
                                rows = fetched[:MAX_TABLE_ROWS]
                                raw_total = getattr(res, "total_rows", None)
                                if isinstance(raw_total, int) and raw_total >= len(fetched):
                                    total_rows = raw_total
                                    row_count_exact = True
                                else:
                                    total_rows = len(rows)
                                    row_count_exact = not has_more
                elif mode == "clickhouse_connect":
                    for stmt in statements:
                        res = handle.query(stmt)
                        if getattr(res, "column_names", None):
                            col_names = [str(c) for c in res.column_names]
                            col_types = [
                                str(t.name) if hasattr(t, "name") else str(t)
                                for t in getattr(res, "column_types", ["ANY"] * len(col_names))
                            ]
                            result_rows = res.result_rows
                            total_rows = len(result_rows)
                            row_count_exact = True
                            rows = [
                                tuple(r)
                                for r in (result_rows if bind_into else result_rows[:MAX_TABLE_ROWS])
                            ]
            finally:
                if mode == "sqlalchemy":
                    engine, sa_conn = handle
                    sa_conn.close()
                    engine.dispose()
                elif hasattr(handle, "close"):
                    handle.close()

        if col_names:
            text, preview = _capture_table(
                total_rows,
                len(col_names),
                col_names[:MAX_TABLE_COLUMNS],
                col_types[:MAX_TABLE_COLUMNS],
                (row[:MAX_TABLE_COLUMNS] for row in rows[:MAX_TABLE_ROWS]),
                row_count_exact=row_count_exact,
            )
            capture.display_data({"text/plain": text, TABLE_MIME: preview})
            if bind_into:
                namespace[into] = _build_bound_result(col_names, col_types, rows)
        else:
            msg = f"OK ({rowcount} rows affected)\n" if rowcount >= 0 else "OK\n"
            capture.stream("stdout", msg)
            if bind_into:
                namespace[into] = _TableResult([], [], [])

    def introspect_schema(
        self, connection: dict[str, Any] | None, namespace: dict[str, Any]
    ) -> list[dict[str, Any]]:
        spec = _normalize_connection(connection)
        kind = spec["type"]
        tables: list[dict[str, Any]] = []

        if kind == "sqlite":
            conn, should_close = self._get_sqlite_conn(spec)
            try:
                cur = conn.cursor()
                srcs = (("main", "sqlite_master"),) if should_close else (("main", "sqlite_master"), ("temp", "sqlite_temp_master"))
                raw_tbls: list[tuple[str, str, list[dict[str, str]]]] = []
                for src, mst in srcs:
                    cur.execute(f"SELECT name FROM {mst} WHERE type IN ('table','view') AND name NOT LIKE 'sqlite_%' ORDER BY name")
                    for (r,) in cur.fetchall():
                        tbl = str(r)
                        cur.execute(f'PRAGMA {src}.table_info("{tbl.replace(chr(34), chr(34)*2)}")')
                        raw_tbls.append((src, tbl, [{"name": str(c[1]), "dtype": str(c[2] or "ANY")} for c in cur.fetchall()]))
                cur.close()
                m_set = {t.lower() for s, t, _ in raw_tbls if s == "main"}
                t_set = {t.lower() for s, t, _ in raw_tbls if s == "temp"}
                for src, tbl, cols in raw_tbls:
                    amb = (src == "main" and tbl.lower() in t_set) or (src == "temp" and tbl.lower() in m_set)
                    tables.append({"name": _format_sql_table_name((src, tbl) if amb else (tbl,)), "catalog": None, "schema": src, "table": tbl, "columns": cols})
            finally:
                if should_close:
                    conn.close()
            return tables

        if kind == "duckdb":
            conn, should_close = self._get_duckdb_conn(spec, namespace)
            try:
                cur = conn.execute(
                    "SELECT table_catalog, table_schema, table_name, column_name, data_type, current_catalog(), current_schema() "
                    "FROM information_schema.columns WHERE table_schema NOT IN ('information_schema','pg_catalog') "
                    "ORDER BY table_catalog, table_schema, table_name, ordinal_position"
                )
                grouped: dict[tuple[str, str, str], list[dict[str, str]]] = {}
                cur_cat, cur_sch = "memory", "main"
                for r in cur.fetchall():
                    if len(r) >= 5:
                        cat, sch, tbl, col, dt = str(r[0]), str(r[1]), str(r[2]), str(r[3]), str(r[4])
                        if len(r) >= 6 and r[5] is not None:
                            cur_cat = str(r[5])
                        if len(r) >= 7 and r[6] is not None:
                            cur_sch = str(r[6])
                    else:
                        cat, sch, tbl, col, dt = cur_cat, cur_sch, str(r[0]), str(r[1]), str(r[2])
                    grouped.setdefault((cat, sch, tbl), []).append({"name": col, "dtype": dt})
                all_cats = {c.lower() for c, _, _ in grouped} | {cur_cat.lower(), "temp"}
                def_sch = {s.lower() for c, s, _ in grouped if c == cur_cat}
                tmp_sch = {s.lower() for c, s, _ in grouped if c == "temp"}
                if callable(getattr(conn, "rollback", None)):
                    with contextlib.suppress(Exception):
                        for sc, ss in conn.execute("SELECT catalog_name, schema_name FROM information_schema.schemata").fetchall():
                            scl, ssl = str(sc).lower(), str(ss).lower()
                            all_cats.add(scl)
                            if scl == cur_cat.lower():
                                def_sch.add(ssl)
                            elif scl == "temp":
                                tmp_sch.add(ssl)
                cur_tbls = {t.lower() for c, s, t in grouped if c == cur_cat and (s or "main") == cur_sch}
                main_tbls = {t.lower() for c, s, t in grouped if c == cur_cat and (s or "main") == "main"}
                tmp_main = {t.lower() for c, s, t in grouped if c == "temp" and (s or "main") == "main"}
                tmp_pairs = {((s or "main").lower(), t.lower()) for c, s, t in grouped if c == "temp"}
                seen_tmp: set[str] = set()
                for (cat, sch, tbl), cols in grouped.items():
                    sn = sch or "main"
                    if cat == cur_cat:
                        if sn == cur_sch:
                            if tbl.lower() in tmp_main:
                                parts: tuple[str, ...] = (cat, sn, tbl)
                            elif cur_sch != "main" and tbl.lower() in main_tbls:
                                parts = (cat, sn, tbl) if (sn.lower() in all_cats or (sn.lower(), tbl.lower()) in tmp_pairs) else (sn, tbl)
                            else:
                                parts = (tbl,)
                        else:
                            parts = (cat, sn, tbl) if (sn.lower() in all_cats or (sn.lower(), tbl.lower()) in tmp_pairs) else (sn, tbl)
                    elif cat == "temp":
                        if sn == "main":
                            seen_tmp.add(tbl.lower())
                            parts = ("temp", sn, tbl) if "temp" in def_sch else (("temp", tbl) if tbl.lower() in (cur_tbls | main_tbls) else (tbl,))
                        else:
                            parts = ("temp", sn, tbl)
                    else:
                        parts = ((cat, sn, tbl) if cat.lower() in (def_sch | tmp_sch) else (cat, tbl)) if sn == "main" else (cat, sn, tbl)
                    tables.append({"name": _format_sql_table_name(parts), "catalog": cat, "schema": sn, "table": tbl, "columns": cols})
                seen = {t["name"].lower() for t in tables} | seen_tmp
                for name, val in sorted(namespace.items()):
                    if name.lower() in seen or not name.isidentifier() or name.startswith("_"):
                        continue
                    df_cols = _var_columns(val)
                    if df_cols:
                        parts = ("temp", "main", name) if "temp" in def_sch else (("temp", name) if name.lower() in (cur_tbls | main_tbls) else (name,))
                        tables.append({"name": _format_sql_table_name(parts), "catalog": "temp", "schema": "main", "table": name, "columns": [{"name": c, "dtype": dt} for c, dt in df_cols]})
            finally:
                if should_close:
                    conn.close()
            return tables

        # External databases via information_schema (Postgres, MySQL, Snowflake, ClickHouse) or BigQuery
        handle, mode = self._open_external_conn(spec)
        try:
            if mode == "bigquery":
                for dataset in handle.list_datasets():
                    for tbl_item in handle.list_tables(dataset.reference):
                        tbl = handle.get_table(tbl_item.reference)
                        tables.append(
                            {
                                "name": f"{dataset.dataset_id}.{tbl.table_id}",
                                "columns": [
                                    {"name": f.name, "dtype": f.field_type} for f in tbl.schema
                                ],
                            }
                        )
                return tables

            info_query = (
                "SELECT table_schema, table_name, column_name, data_type "
                "FROM information_schema.columns "
                "WHERE table_schema NOT IN "
                "('information_schema', 'pg_catalog', 'mysql', 'performance_schema', 'sys') "
                "ORDER BY table_schema, table_name, ordinal_position"
            )
            if mode == "dbapi":
                cur = handle.cursor()
                cur.execute(info_query)
                schema_rows = cur.fetchall()
            elif mode == "sqlalchemy":
                import sqlalchemy  # type: ignore[import-not-found]

                _engine, sa_conn = handle
                schema_rows = sa_conn.execute(sqlalchemy.text(info_query)).fetchall()
            elif mode == "clickhouse_connect":
                res = handle.query(info_query)
                schema_rows = res.result_rows
            else:
                schema_rows = []

            grouped_ext: dict[str, list[dict[str, str]]] = {}
            for row in schema_rows:
                schema_name, tbl_name, col_name, dtype = (
                    str(row[0]),
                    str(row[1]),
                    str(row[2]),
                    str(row[3]),
                )
                qualified = tbl_name if schema_name in ("public", "main", "") else f"{schema_name}.{tbl_name}"
                grouped_ext.setdefault(qualified, []).append({"name": col_name, "dtype": dtype})
            for tbl, cols in grouped_ext.items():
                tables.append({"name": tbl, "columns": cols})
        finally:
            if mode == "sqlalchemy":
                engine, sa_conn = handle
                sa_conn.close()
                engine.dispose()
            elif hasattr(handle, "close"):
                handle.close()
        return tables


# Worker Core & Entrypoint


class _Worker:
    def __init__(
        self,
        connection: socket.socket,
        extension: dict[str, Any],
        launch: tuple[str, str, str] | None = None,
        mode: str = "",
    ) -> None:
        self.connection = connection
        self.commands: queue.SimpleQueue[dict[str, Any]] = queue.SimpleQueue()
        self.events: queue.SimpleQueue[dict[str, Any]] = queue.SimpleQueue()
        self.capture: _Capture | None = None
        self._widgets_lock = threading.Lock()
        self._widgets: OrderedDict[str, _Widget] = OrderedDict()
        self._widgets_weak: weakref.WeakValueDictionary[str, _Widget] = weakref.WeakValueDictionary()
        self._tb_api = _TurbobookAPI(self)
        self._magic = _MagicRunner(self)
        self._sql = _SqlEngine()
        self._loop: Any = None
        self.namespace: dict[str, Any] = {}
        self._reset_namespace()
        self.experiment = mode == "--experiment"
        self.runtime_kind = "docker" if mode == "--sandbox-worker" else "local"
        self.extension = extension
        self.explorer = extension["Explorer"](self.namespace, self.events.put, launch, inside_sandbox=mode == "--sandbox-worker") if launch is not None and not self.experiment else None

        self.active_run: str | None = None
        self.pending_interrupt: tuple[str, int] = ("", 0)
        self._interrupt_seq = 0
        self.delivered_interrupt_seq = 0
        self.interrupted_run: str | None = None

        self._stdin_lock = threading.Lock()
        self._stdin_event = threading.Event()
        self._stdin_waiting_run: str | None = None
        self._stdin_reply_text: str | None = None
        self._stdin_interrupted = False
        self._t0 = time.monotonic()

    def _remember_widget(self, widget: _Widget) -> None:
        with self._widgets_lock:
            wid = widget.widget_id
            self._widgets_weak[wid] = widget
            if wid in self._widgets:
                self._widgets.move_to_end(wid)
            self._widgets[wid] = widget
            while len(self._widgets) > MAX_WIDGETS:
                self._widgets.popitem(last=False)

    def _reset_namespace(self) -> None:
        with self._widgets_lock:
            self._widgets.clear()
            self._widgets_weak.clear()
        self._sql.reset_namespace_bindings()
        self.namespace.clear()
        self.namespace.update(
            {
                "__name__": "__main__",
                "display": self._display,
                "_tb": self._tb_api,
                _MAGIC_HELPER: self._magic,
            }
        )

    def _get_event_loop(self) -> Any:
        import asyncio

        if self._loop is None or self._loop.is_closed():
            self._loop = asyncio.new_event_loop()
            asyncio.set_event_loop(self._loop)
        return self._loop

    def _run_coro(self, coro: Any) -> Any:
        import asyncio

        loop = self._get_event_loop()
        asyncio.set_event_loop(loop)
        task = loop.create_task(coro)
        try:
            return loop.run_until_complete(task)
        except BaseException:
            if not task.done():
                task.cancel()
                saved_run = self.active_run
                self.active_run = None
                try:
                    loop.run_until_complete(asyncio.gather(task, return_exceptions=True))
                except BaseException:
                    pass
                finally:
                    self.active_run = saved_run
            raise

    def _request_stdin(self, prompt: str, password: bool) -> str:
        if self.experiment:
            raise EOFError("Explore runs do not accept interactive input")
        run = self.active_run
        if run is None:
            raise EOFError("stdin is not available outside a cell run")
        self._interrupt(0, None)
        with self._stdin_lock:
            self._stdin_reply_text = None
            self._stdin_interrupted = False
            self._stdin_event.clear()
            self._stdin_waiting_run = run
        self.events.put(
            {
                "event": "stdin_request",
                "run": run,
                "prompt": _clip(prompt, MAX_STDIN_PROMPT_BYTES)[0],
                "password": password,
            }
        )
        try:
            while not self._stdin_event.wait(timeout=0.05):
                self._interrupt(0, None)
            with self._stdin_lock:
                if self._stdin_interrupted:
                    self.interrupted_run = run
                    raise KeyboardInterrupt("Execution interrupted")
                text = self._stdin_reply_text
            if text is None:
                raise EOFError("EOF when reading a line")
            if text.endswith("\r\n"):
                text = text[:-2]
            elif text.endswith("\n"):
                text = text[:-1]
            return text
        finally:
            with self._stdin_lock:
                self._stdin_waiting_run = None
                self._stdin_reply_text = None
                self._stdin_interrupted = False
                self._stdin_event.clear()

    def _stdin_input(self, prompt: Any = "") -> str:
        prompt_str = "" if prompt is None else str(prompt)
        return self._request_stdin(prompt_str, password=False)

    def _stdin_getpass(self, prompt: str = "Password: ", stream: Any = None) -> str:
        del stream
        return self._request_stdin(str(prompt), password=True)

    def run(self) -> NoReturn:
        main_thread = threading.get_ident()
        signal.signal(signal.SIGUSR1, self._interrupt)
        os.environ.setdefault("MPLBACKEND", "Agg")
        builtins.input = self._stdin_input
        getpass.getpass = self._stdin_getpass
        self._install_pyplot_hook()
        threading.Thread(target=self._receive, args=(main_thread,), daemon=True, name="turbobook-commands").start()
        threading.Thread(target=self._send, daemon=True, name="turbobook-events").start()
        self._t0 = time.monotonic()
        self.events.put({"event": "ready", "version": 1, **_telemetry()})
        while True:
            message = self.commands.get()
            cmd = message.get("command")
            if cmd == "execute":
                self._execute(message["run"], message["source"])
            elif cmd == "execute_sql":
                self._execute_sql(message["run"], message.get("sql", ""), message.get("connection"), message.get("into"))
            elif cmd in _INSP_TTL:
                rid, dl = message.get("request_id", ""), message.get("_dl")
                if dl is not None and time.monotonic() >= dl:
                    self.events.put(_insp_exp(cmd, rid))
                elif cmd == "inspect_vars":
                    self._handle_inspect_vars(rid)
                elif cmd == "complete":
                    self._handle_complete(rid, message.get("code", ""), int(message.get("line", 0)), int(message.get("col", 0)))
                else:
                    self._handle_introspect_schema(rid, message.get("connection"))
            elif cmd.startswith("checkpoint_"):
                if self.explorer is None:
                    self.events.put({"event": "checkpoint", "request_id": message.get("request_id", ""), "result": None, "error": "Checkpoints are not enabled in this worker."})
                else:
                    self.events.put(self.extension["checkpoint_event"](message, lambda: self.extension["checkpoint_command"](self.namespace, message, self.runtime_kind)))
            elif cmd == "exploration_request" and self.explorer is not None:
                self.explorer.request(message["request_id"], message["action"])
            elif cmd == "execute_experiment" and self.explorer is not None:
                run = message["run"]
                self.explorer.execute(run, message["exploration"], message["source"], message["names"], lambda: self.pending_interrupt[0] == run)
            elif cmd == "install_snapshot" and self.experiment:
                result = self.extension["install_snapshot"](self.namespace, message["values"])
                self.events.put({"event": "snapshot_installed", **result})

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
                    cmd = message.get("command")
                    if cmd in (
                        "execute", "execute_sql", "inspect_vars", "complete", "introspect_schema",
                        "exploration_request", "execute_experiment", "install_snapshot",
                        "checkpoint_capture", "checkpoint_restore", "checkpoint_delete",
                        "checkpoint_download", "checkpoint_read", "checkpoint_write",
                        "checkpoint_discard",
                    ):
                        if cmd in _INSP_TTL:
                            dl = _insp_dl(message, _INSP_TTL[cmd], self._t0)
                            if time.monotonic() >= dl:
                                self.events.put(_insp_exp(cmd, message.get("request_id", "")))
                                continue
                            message["_dl"] = dl
                        self.commands.put(message)
                    elif cmd == "interrupt":
                        target_run = message["run"]
                        self._interrupt_seq += 1
                        self.pending_interrupt = (target_run, self._interrupt_seq)
                        if self.explorer is not None and self.explorer.interrupt(target_run):
                            continue
                        with self._stdin_lock:
                            if self._stdin_waiting_run == target_run:
                                self._stdin_interrupted = True
                                self._stdin_event.set()
                        signal.pthread_kill(main_thread, signal.SIGUSR1)
                    elif cmd == "stdin_reply":
                        target_run = message.get("run")
                        with self._stdin_lock:
                            if self._stdin_waiting_run is not None and (
                                not target_run or target_run == self._stdin_waiting_run
                            ):
                                self._stdin_reply_text = message.get("text")
                                self._stdin_event.set()
                    elif cmd == "widget_update":
                        widget_id = message.get("widget_id")
                        new_value = message.get("value")
                        with self._widgets_lock:
                            widget = self._widgets.get(widget_id)
                            if widget is not None:
                                widget._value = new_value
                                self._widgets.move_to_end(widget_id)
                            else:
                                widget = self._widgets_weak.get(widget_id)
                                if widget is not None:
                                    widget._value = new_value
        finally:
            if self.explorer is not None:
                self.explorer.close()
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

    def _handle_inspect_vars(self, request_id: str) -> None:
        variables = _inspect_variables(self.namespace)
        self.events.put({"event": "variables", "request_id": request_id, "variables": variables})

    def _handle_complete(self, request_id: str, code: str, line: int, col: int) -> None:
        items = _complete_code(self.namespace, code, line, col)
        self.events.put({"event": "completions", "request_id": request_id, "items": items})

    def _handle_introspect_schema(self, request_id: str, connection: dict[str, Any] | None) -> None:
        try:
            tables = self._sql.introspect_schema(connection, self.namespace)
        except Exception as error:
            self.events.put({"event": "schema", "request_id": request_id, "tables": [], "error": _clip(_scrub_sql_secrets(str(error), connection), 1024)[0]})
            return
        self.events.put({"event": "schema", "request_id": request_id, "tables": tables})

    def _exec_python(
        self, source: str, capture: _Capture | None, *, display_final: bool = True
    ) -> Any:
        cell_magic, magic_arg, body = _preprocess_source(source)
        if cell_magic is not None:
            assert capture is not None
            return self._magic.cell(cell_magic, magic_arg, body, capture)

        flags = ast.PyCF_ALLOW_TOP_LEVEL_AWAIT
        tree = compile(body, "<cell>", "exec", ast.PyCF_ONLY_AST | flags, dont_inherit=True)
        assert isinstance(tree, ast.Module)
        value: Any = None
        if tree.body and isinstance(tree.body[-1], ast.Expr):
            final = ast.Expression(tree.body.pop().value)
            statements = compile(tree, "<cell>", "exec", flags, dont_inherit=True)
            expression = compile(final, "<cell>", "eval", flags, dont_inherit=True)
            if statements.co_flags & inspect.CO_COROUTINE:
                self._run_coro(eval(statements, self.namespace))
            else:
                exec(statements, self.namespace)
            value = eval(expression, self.namespace)
            if expression.co_flags & inspect.CO_COROUTINE:
                value = self._run_coro(value)
            if display_final and value is not None and capture is not None:
                if not (isinstance(value, _Widget) and capture.widget_displayed(value)):
                    capture.display(value)
        else:
            compiled = compile(tree, "<cell>", "exec", flags, dont_inherit=True)
            if compiled.co_flags & inspect.CO_COROUTINE:
                self._run_coro(eval(compiled, self.namespace))
            else:
                exec(compiled, self.namespace)
        return value

    def _execute(self, run: str, source: str) -> None:
        capture = _Capture(run, self.events.put, self.extension.get("chart_bundle"))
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
                    self._exec_python(source, capture, display_final=True)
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

    def _execute_sql(
        self,
        run: str,
        sql: str,
        connection: dict[str, Any] | None,
        into: str | None,
    ) -> None:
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
                    self._sql.execute(sql, connection, self.namespace, into, capture)
            finally:
                self.active_run = None
        except BaseException as error:
            self.active_run = None
            outcome = "interrupted" if isinstance(error, KeyboardInterrupt) else "failed"
            capture.output(_scrub_error_output(_error(error), connection))
        else:
            if self.interrupted_run == run:
                outcome = "interrupted"
        finally:
            stdout.buffer.finish()
            stderr.buffer.finish()
            capture.finish(outcome)
            self.capture = None


_URL_CRED_RE = re.compile(r"([A-Za-z][A-Za-z0-9+.-]*://[^/\s:@?#]+:)[^/\s@?#]+(@)")


def _collect_sql_secrets(spec: dict[str, Any] | None) -> list[str]:
    if not isinstance(spec, dict):
        return []
    secrets: list[str] = []

    def _walk(obj: Any) -> None:
        if isinstance(obj, dict):
            for k, v in obj.items():
                low = str(k).lower()
                if isinstance(v, str) and v:
                    if low != "authenticator" and any(
                        tok in low
                        for tok in ("pass", "pwd", "secret", "token", "key", "cred", "auth")
                    ):
                        secrets.append(v)
                    elif "://" in v and "@" in v:
                        m = _URL_CRED_RE.search(v)
                        if m:
                            part = v[m.end(1) : m.start(2)]
                            if part:
                                secrets.append(part)
                else:
                    _walk(v)
        elif isinstance(obj, list):
            for item in obj:
                _walk(item)

    _walk(spec)
    secrets.sort(key=len, reverse=True)
    return secrets


def _scrub_sql_secrets(text: str, spec: dict[str, Any] | None) -> str:
    redacted = _URL_CRED_RE.sub(r"\1[REDACTED]\2", text)
    for secret in _collect_sql_secrets(spec):
        redacted = redacted.replace(secret, "[REDACTED]")
    return redacted


def _scrub_error_output(err: dict[str, Any], spec: dict[str, Any] | None) -> dict[str, Any]:
    cleaned = dict(err)
    for field in ("text", "evalue"):
        if isinstance(cleaned.get(field), str):
            cleaned[field] = _scrub_sql_secrets(cleaned[field], spec)
    if isinstance(cleaned.get("traceback"), list):
        cleaned["traceback"] = [
            _scrub_sql_secrets(line, spec) if isinstance(line, str) else line
            for line in cleaned["traceback"]
        ]
    return cleaned


def _host_disconnected() -> NoReturn:
    if os.getpgrp() == os.getpid():
        os.killpg(os.getpgrp(), signal.SIGKILL)
    os._exit(0)


def main() -> None:
    """Start the interpreter on the already-connected private socket."""
    with socket.socket(fileno=int(sys.argv[1])) as connection:
        os.set_inheritable(connection.fileno(), False)
        if sys.version_info < (3, 12):
            connection.sendall(
                _encode({"event": "startup_error", "message": "Turbobook requires Python 3.12 or newer"}) + b"\n"
            )
            raise SystemExit(1)
        launch = None
        extension: dict[str, Any] = {"__name__": "_turbobook_exploration"}
        mode = sys.argv[4] if len(sys.argv) > 4 else ""
        if len(sys.argv) >= 4:
            args = sys.orig_argv
            if "-c" in args:
                worker_source = args[args.index("-c") + 1]
            else:
                with open(__file__, encoding="utf-8") as script:
                    worker_source = script.read()
            codec, runner = sys.argv[2:4]
            launch = (worker_source, codec, runner)
            exec(compile(codec + "\n" + runner, "<exploration>", "exec"), extension)
            if mode == "--container":
                extension["run_container_worker"](connection, launch)
                return
        sys.argv[:] = [""]
        _Worker(connection, extension, launch, mode).run()


if __name__ == "__main__":
    main()
