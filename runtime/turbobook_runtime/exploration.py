"""Run exploration code in a separate interpreter with selected inputs."""

import contextlib
import math
import os
import queue
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from collections.abc import Callable
from dataclasses import dataclass
from functools import cached_property
from pathlib import Path
from typing import Any, BinaryIO


MAX_FRAME_BYTES = 8 * 1024 * 1024
MAX_EXPLORATIONS = 4
EXPERIMENT_TIMEOUT = 120.0
SANDBOX_IMAGE = "turbobook/runtime:python3.12"

_CONTAINER_BOOTSTRAP = """
import json, os, socket, subprocess, sys, threading
launch = json.loads(sys.stdin.buffer.readline(512 * 1024))
bridge, endpoint = socket.socketpair()
worker = subprocess.Popen(
    [sys.executable, "-u", "-c", launch[0], str(endpoint.fileno()),
     launch[1], launch[2], launch[3]],
    pass_fds=(endpoint.fileno(),), stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
)
endpoint.close()
def receive():
    try:
        while chunk := sys.stdin.buffer.read1(64 * 1024):
            bridge.sendall(chunk)
    except OSError:
        pass
    finally:
        bridge.shutdown(socket.SHUT_WR)
threading.Thread(target=receive, daemon=True).start()
try:
    while chunk := bridge.recv(64 * 1024):
        sys.stdout.buffer.write(chunk)
        sys.stdout.buffer.flush()
finally:
    worker.kill()
    worker.wait()
"""


class _Peer:
    def __init__(
        self,
        process: subprocess.Popen[bytes],
        connection: socket.socket,
        directory: tempfile.TemporaryDirectory[str] | None = None,
        cleanup_container: tuple[str, str] | None = None,
    ) -> None:
        self.process = process
        self.connection = connection
        self.connection.setblocking(False)
        self._recv_buf = bytearray()
        self.directory = directory
        self.cleanup_container = cleanup_container
        self.write_lock = threading.Lock()
        self.close_lock = threading.Lock()
        self.bridge_threads: tuple[threading.Thread, ...] = ()
        self.closed = False
        self._broken = False

    def _abort_transport(self) -> None:
        self._broken = True
        with contextlib.suppress(OSError):
            self.connection.shutdown(socket.SHUT_RDWR)

    def read_frame(self, deadline: float | None = None) -> bytes:
        if self._broken:
            raise ConnectionError("The Explore runtime disconnected.")
        while True:
            nl = self._recv_buf.find(b"\n")
            if nl >= 0:
                if nl + 1 > MAX_FRAME_BYTES:
                    raise ConnectionError("The Explore runtime disconnected.")
                frame = bytes(self._recv_buf[: nl + 1])
                del self._recv_buf[: nl + 1]
                return frame
            if len(self._recv_buf) >= MAX_FRAME_BYTES:
                raise ConnectionError("The Explore runtime disconnected.")
            if deadline is not None:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError("The Explore operation timed out.")
            else:
                remaining = None
            try:
                readable, _, _ = select.select([self.connection], [], [], remaining)
            except (OSError, ValueError) as error:
                raise ConnectionError("The Explore runtime disconnected.") from error
            if not readable:
                raise TimeoutError("The Explore operation timed out.")
            try:
                chunk = self.connection.recv(65536)
            except BlockingIOError:
                continue
            if not chunk:
                if self._recv_buf:
                    raise ConnectionError("The Explore runtime disconnected.")
                return b""
            self._recv_buf.extend(chunk)

    def read(self, deadline: float) -> dict[str, Any]:
        frame = self.read_frame(deadline)
        if not frame:
            raise ConnectionError("The Explore runtime disconnected.")
        return json.loads(frame)

    def send(self, message: dict[str, Any], *, deadline: float | None = None) -> None:
        frame = _json_bytes(message) + b"\n"
        if len(frame) > MAX_FRAME_BYTES:
            raise ValueError("The Explore request exceeds the 8 MiB frame limit.")
        self.send_raw(frame, deadline=deadline)

    def send_raw(
        self, frame: bytes | Callable[[], bytes], *, deadline: float | None = None
    ) -> None:
        if deadline is None:
            acquired = self.write_lock.acquire()
        else:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("The Explore operation timed out.")
            acquired = self.write_lock.acquire(timeout=remaining)
        if not acquired:
            raise TimeoutError("The Explore operation timed out.")
        sent = 0
        view = memoryview(b"")
        try:
            if self._broken or self.closed:
                raise ConnectionError("The Explore runtime disconnected.")
            if deadline is not None and deadline - time.monotonic() <= 0:
                raise TimeoutError("The Explore operation timed out.")
            raw = frame() if callable(frame) else frame
            view = memoryview(raw)
            while sent < len(view):
                if deadline is not None:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise TimeoutError("The Explore operation timed out.")
                else:
                    remaining = None
                try:
                    _, writable, _ = select.select([], [self.connection], [], remaining)
                except (OSError, ValueError) as error:
                    raise ConnectionError("The Explore runtime disconnected.") from error
                if not writable:
                    raise TimeoutError("The Explore operation timed out.")
                if deadline is not None and time.monotonic() >= deadline:
                    raise TimeoutError("The Explore operation timed out.")
                try:
                    written = self.connection.send(view[sent : sent + 65536])
                except BlockingIOError:
                    continue
                if written == 0:
                    raise BrokenPipeError("The Explore runtime disconnected.")
                sent += written
        except BaseException:
            if 0 < sent < len(view):
                self._abort_transport()
            raise
        finally:
            self.write_lock.release()

    def close(self) -> None:
        with self.close_lock:
            if self.closed:
                return
            self.closed = True
        self._broken = True
        if self.directory is not None:
            # Signal the process group before closing the socket. On macOS, signaling it
            # while the child exits in its disconnect handler can return EPERM.
            try:
                os.killpg(self.process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            except PermissionError:
                # The group can already be exiting. Popen checks for an exited child.
                self.process.kill()
        with contextlib.suppress(OSError):
            self.connection.shutdown(socket.SHUT_RDWR)
        self.connection.close()
        if self.cleanup_container is not None:
            docker, container = self.cleanup_container
            with contextlib.suppress(OSError, subprocess.TimeoutExpired):
                subprocess.run(
                    [docker, "rm", "--force", container],
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=3,
                    check=False,
                )
        if self.directory is None:
            self.process.kill()
        self.process.wait()
        for thread in self.bridge_threads:
            thread.join(timeout=2.0)
        if self.directory is not None:
            with contextlib.suppress(OSError):
                self.directory.cleanup()


def _build_font_index() -> tuple[str, bytes] | None:
    """Build a clean, version-specific font list outside the notebook and experiment."""
    # On macOS Matplotlib runs system_profiler for each new config directory.
    # Only the helper uses directory discovery alone. The experiment keeps its PATH.
    with tempfile.TemporaryDirectory(prefix="turbobook-fonts-") as directory:
        try:
            result = subprocess.run(
                [sys.executable, "-I", "-c", "import matplotlib.font_manager"],
                cwd=directory,
                env={
                    "HOME": directory, "TMPDIR": directory, "MPLCONFIGDIR": directory,
                    "MPLBACKEND": "Agg", "PATH": os.devnull,
                },
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=2,
                check=False,
            )
        except (OSError, subprocess.TimeoutExpired):
            return None
        if result.returncode:
            return None
        for path in Path(directory).glob("fontlist-v*.json"):
            with path.open("rb") as stream:
                content = stream.read(MAX_FRAME_BYTES + 1)
            if 0 < len(content) <= MAX_FRAME_BYTES:
                return path.name, content
    return None


def _local_peer(
    launch: tuple[str, str, str], font_index: tuple[str, bytes] | None,
) -> _Peer:
    worker, codec, runner = launch
    directory = tempfile.TemporaryDirectory(prefix="turbobook-explore-")
    connection, endpoint = socket.socketpair()
    try:
        env = {
            key: value
            for key, value in os.environ.items()
            if key in ("PATH", "LANG") or key.startswith("LC_")
        }
        env.update(
            HOME=directory.name,
            TMPDIR=directory.name,
            MPLCONFIGDIR=directory.name,
            MPLBACKEND="Agg",
            OPENBLAS_NUM_THREADS="1",
        )
        if font_index is not None:
            name, content = font_index
            (Path(directory.name) / name).write_bytes(content)
        process = subprocess.Popen(
            [sys.executable, "-u", "-c", worker, str(endpoint.fileno()), codec, runner, "--experiment"],
            env=env,
            cwd=directory.name,
            pass_fds=(endpoint.fileno(),),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
    except (OSError, ValueError):
        connection.close()
        directory.cleanup()
        raise
    finally:
        endpoint.close()
    return _Peer(process, connection, directory=directory)


def _release_endpoint(
    endpoint: socket.socket, remaining: list[int], lock: threading.Lock
) -> None:
    with lock:
        remaining[0] -= 1
        should_close = remaining[0] == 0
    if should_close:
        with contextlib.suppress(OSError):
            endpoint.close()


def _pipe_to_socket(
    stream: BinaryIO,
    endpoint: socket.socket,
    remaining: list[int],
    lock: threading.Lock,
) -> None:
    try:
        with stream:
            while chunk := os.read(stream.fileno(), 64 * 1024):
                endpoint.sendall(chunk)
    except OSError:
        pass
    finally:
        with contextlib.suppress(OSError):
            endpoint.shutdown(socket.SHUT_WR)
        _release_endpoint(endpoint, remaining, lock)


def _socket_to_pipe(
    endpoint: socket.socket,
    stream: BinaryIO,
    remaining: list[int],
    lock: threading.Lock,
) -> None:
    try:
        with stream:
            while chunk := endpoint.recv(64 * 1024):
                stream.write(chunk)
                stream.flush()
    except OSError:
        pass
    finally:
        _release_endpoint(endpoint, remaining, lock)


def _container_peer(launch: tuple[str, str, str], *, experiment: bool) -> _Peer:
    docker = shutil.which("docker") or next(
        (path for path in ("/usr/local/bin/docker", "/opt/homebrew/bin/docker") if os.access(path, os.X_OK)),
        None,
    )
    if not docker:
        raise RuntimeError("Install Docker or OrbStack to start a sandbox.")
    image = os.environ.get("TURBOBOOK_SANDBOX_IMAGE", SANDBOX_IMAGE)
    container = f"turbobook-{uuid.uuid4().hex}"
    connection, endpoint = socket.socketpair()
    try:
        process = subprocess.Popen(
            [
                docker, "run", "--rm", "-i", "--name", container,
                "--label", "org.fntune.turbobook=sandbox",
                "--label", f"org.fntune.turbobook.worker={os.getpid()}",
                "--pull", "never", "--network", "none", "--read-only",
                "--user", "65534:65534", "--cap-drop", "ALL",
                "--security-opt", "no-new-privileges",
                "--pids-limit", "64", "--memory", "2g", "--cpus", "2",
                "--tmpfs", "/tmp:rw,nosuid,nodev,noexec,mode=1777,size=256m",
                "--workdir", "/tmp", "--env", "HOME=/tmp",
                "--env", "MPLCONFIGDIR=/tmp/mpl", "--env", "OPENBLAS_NUM_THREADS=1",
                "--entrypoint", "python", "--", image, "-u", "-c", _CONTAINER_BOOTSTRAP,
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
    except OSError:
        connection.close()
        endpoint.close()
        raise
    peer = _Peer(process, connection, cleanup_container=(docker, container))
    assert process.stdin is not None and process.stdout is not None
    try:
        mode = "--experiment" if experiment else "--sandbox-worker"
        process.stdin.write(_json_bytes([*launch, mode]) + b"\n")
        process.stdin.flush()
        remaining = [2]
        endpoint_lock = threading.Lock()
        t_out = threading.Thread(
            target=_pipe_to_socket, args=(process.stdout, endpoint, remaining, endpoint_lock), daemon=True
        )
        t_in = threading.Thread(
            target=_socket_to_pipe, args=(endpoint, process.stdin, remaining, endpoint_lock), daemon=True
        )
        peer.bridge_threads = (t_out, t_in)
        t_out.start()
        t_in.start()
    except OSError:
        endpoint.close()
        peer.close()
        raise
    return peer


_DISCARD_TIMEOUT = 5.0
_OOB_COMMANDS = frozenset(("interrupt", "stdin_reply", "widget_update"))
_INSPECTION_TIMEOUTS = {"inspect_vars": 8.0, "complete": 8.0, "introspect_schema": 10.0}
_SPECIAL_FRAME_TOKENS = (
    b'"checkpoint_',
    b'"interrupt"',
    b'"stdin_reply"',
    b'"widget_update"',
    b'"inspect_vars"',
    b'"complete"',
    b'"introspect_schema"',
)


def _finite_num(value: Any) -> float | None:
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        try:
            fv = float(value)
        except OverflowError:
            return None
        if math.isfinite(fv):
            return fv
    return None


def _inspection_deadline(
    message: dict[str, Any], default_s: float, anchor_t0: float | None = None
) -> float:
    now = time.monotonic()
    tms = _finite_num(message.get("timeout_ms"))
    dl = now + (min(default_s, max(0.0, tms / 1000.0)) if tms is not None else default_s)
    offset = _finite_num(message.get("deadline_offset_ms"))
    if anchor_t0 is not None and offset is not None:
        incoming_dl = now if offset <= 0 else anchor_t0 + offset / 1000.0
        dl = min(dl, incoming_dl)
    return dl


def _utf8_json_bytes(value: object) -> bytes:
    try:
        return json.dumps(
            value, ensure_ascii=False, allow_nan=False, separators=(",", ":")
        ).encode("utf-8")
    except UnicodeEncodeError:
        return _json_bytes(value)


def _expired_inspection_event(cmd: str, request_id: str) -> dict[str, Any]:
    if cmd == "inspect_vars":
        return {"event": "variables", "request_id": request_id, "variables": []}
    if cmd == "complete":
        return {"event": "completions", "request_id": request_id, "items": []}
    return {"event": "schema", "request_id": request_id, "tables": [], "error": "Kernel inspection timed out."}


@dataclass(frozen=True, slots=True)
class _RawFrameItem:
    frame: bytes


@dataclass(frozen=True, slots=True)
class _InspectionItem:
    message: dict[str, Any]
    deadline: float


@dataclass(frozen=True, slots=True)
class _CheckpointItem:
    message: dict[str, Any]


_WorkItem = _RawFrameItem | _InspectionItem | _CheckpointItem


def run_container_worker(connection: socket.socket, launch: tuple[str, str, str]) -> None:
    """Proxy a main worker running in an isolated Docker container."""
    try:
        peer = _container_peer(launch, experiment=False)
    except (OSError, RuntimeError) as error:
        connection.sendall(_json_bytes({"event": "startup_error", "message": str(error)}) + b"\n")
        return

    replies: queue.SimpleQueue[dict[str, Any] | None] = queue.SimpleQueue()
    work_queue: queue.SimpleQueue[_WorkItem | None] = queue.SimpleQueue()
    send_lock = threading.Lock()
    peer_closed = threading.Event()
    proxy_t0 = 0.0

    def send(frame: bytes) -> None:
        with send_lock:
            connection.sendall(frame)

    def make_rpc(deadline: float) -> Callable[[dict[str, Any]], dict[str, Any]]:
        def rpc(message: dict[str, Any]) -> dict[str, Any]:
            if peer_closed.is_set():
                raise ConnectionError("The sandbox runtime disconnected.")
            now = time.monotonic()
            if now >= deadline:
                raise TimeoutError("The sandbox checkpoint timed out.")
            if message["command"] == "checkpoint_discard":
                wait_until = min(deadline, now + _DISCARD_TIMEOUT)
            else:
                wait_until = deadline
            try:
                peer.send(message, deadline=wait_until)
            except TimeoutError as error:
                raise TimeoutError("The sandbox checkpoint timed out.") from error
            expected_id = message["request_id"]
            while True:
                remaining = wait_until - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError("The sandbox checkpoint timed out.")
                try:
                    reply = replies.get(timeout=remaining)
                except queue.Empty as error:
                    raise TimeoutError("The sandbox checkpoint timed out.") from error
                if reply is None:
                    raise ConnectionError("The sandbox runtime disconnected.")
                if reply.get("request_id") == expected_id:
                    return reply
                # Quarantine/drain late replies from timed-out sub-RPCs.
        return rpc

    def work_loop() -> None:
        try:
            while True:
                item = work_queue.get()
                if item is None:
                    return
                if isinstance(item, _InspectionItem):
                    message = item.message
                    deadline = item.deadline
                    cmd = message.get("command", "")
                    rid = message.get("request_id", "")

                    def _build_inspection(
                        m: dict[str, Any] = message, dl: float = deadline
                    ) -> bytes:
                        remaining = dl - time.monotonic()
                        if remaining <= 0:
                            raise TimeoutError("The Explore operation timed out.")
                        forwarded = dict(m)
                        forwarded["timeout_ms"] = round(remaining * 1000.0, 3)
                        forwarded["deadline_offset_ms"] = round((dl - proxy_t0) * 1000.0, 3)
                        out_frame = _utf8_json_bytes(forwarded) + b"\n"
                        if len(out_frame) > MAX_FRAME_BYTES:
                            raise ValueError("The Explore request exceeds the 8 MiB frame limit.")
                        return out_frame

                    try:
                        peer.send_raw(_build_inspection, deadline=deadline)
                    except (TimeoutError, ValueError):
                        send(_json_bytes(_expired_inspection_event(cmd, rid)) + b"\n")
                        if peer._broken:
                            return
                elif isinstance(item, _CheckpointItem):
                    message = item.message
                    cp_deadline = time.monotonic() + EXPERIMENT_TIMEOUT
                    event = checkpoint_event(
                        message,
                        lambda m=message, d=cp_deadline: relay_checkpoint(
                            m, make_rpc(d), sandbox=True, timeout=EXPERIMENT_TIMEOUT
                        ),
                    )
                    send(_json_bytes(event) + b"\n")
                else:
                    peer.send_raw(item.frame)
        except OSError:
            pass
        finally:
            with contextlib.suppress(OSError):
                peer.connection.shutdown(socket.SHUT_RDWR)

    def commands() -> None:
        try:
            with connection.makefile("rb") as reader:
                while frame := reader.readline(MAX_FRAME_BYTES + 1):
                    if len(frame) > MAX_FRAME_BYTES:
                        break
                    if any(tok in frame for tok in _SPECIAL_FRAME_TOKENS):
                        message = json.loads(frame)
                        cmd = message.get("command", "")
                        if cmd in _OOB_COMMANDS:
                            peer.send_raw(frame, deadline=time.monotonic() + _DISCARD_TIMEOUT)
                            continue
                        if cmd in _INSPECTION_TIMEOUTS:
                            dl = _inspection_deadline(message, _INSPECTION_TIMEOUTS[cmd], proxy_t0)
                            if time.monotonic() >= dl:
                                send(_json_bytes(_expired_inspection_event(cmd, message.get("request_id", ""))) + b"\n")
                                continue
                            work_queue.put(_InspectionItem(message, dl))
                            continue
                        if cmd.startswith("checkpoint_"):
                            work_queue.put(_CheckpointItem(message))
                            continue
                    work_queue.put(_RawFrameItem(frame))
        except (OSError, ValueError):
            pass
        finally:
            work_queue.put(None)
            with contextlib.suppress(OSError):
                peer.connection.shutdown(socket.SHUT_RDWR)

    work_thread: threading.Thread | None = None
    try:
        try:
            ready = peer.read(time.monotonic() + 14)
            proxy_t0 = time.monotonic()
        except (OSError, ValueError):
            ready = {
                "event": "startup_error",
                "message": f"Start Docker and prepare the {SANDBOX_IMAGE} image before connecting.",
            }
        send(_json_bytes(ready) + b"\n")
        if ready["event"] != "ready":
            return
        work_thread = threading.Thread(target=work_loop, daemon=True)
        work_thread.start()
        threading.Thread(target=commands, daemon=True).start()
        while frame := peer.read_frame():
            if b'"checkpoint"' in frame:
                message = json.loads(frame)
                if message["event"] == "checkpoint":
                    replies.put(message)
                    continue
            send(frame)
    except OSError:
        pass
    finally:
        peer_closed.set()
        replies.put(None)
        work_queue.put(None)
        peer.close()
        if work_thread is not None:
            work_thread.join(timeout=1.0)


class Explorer:
    """Own the experiments for one notebook interpreter."""

    def __init__(
        self,
        namespace: dict[str, Any],
        emit: Callable[[dict[str, Any]], None],
        launch: tuple[str, str, str],
        *,
        inside_sandbox: bool,
    ) -> None:
        self.namespace = namespace
        self.emit = emit
        self.launch = launch
        self.inside_sandbox = inside_sandbox
        self.peers: dict[str, _Peer] = {}
        self.starting: _Peer | None = None
        self.active: tuple[str, _Peer] | None = None

    @cached_property
    def _font_index(self) -> tuple[str, bytes] | None:
        # Never reuse a file written by a previous experiment.
        return _build_font_index() if sys.platform == "darwin" else None

    def _create(self, sandbox: bool) -> _Peer:
        new_container = sandbox and not self.inside_sandbox
        try:
            peer = (
                _container_peer(self.launch, experiment=True)
                if new_container else _local_peer(self.launch, self._font_index)
            )
        except OSError as error:
            raise RuntimeError("Could not start the Explore runtime.") from error
        self.starting = peer
        try:
            if peer.read(time.monotonic() + 10)["event"] != "ready":
                raise RuntimeError("The Explore runtime did not start.")
        except (OSError, ValueError, RuntimeError):
            peer.close()
            if new_container:
                raise RuntimeError(
                    f"Start Docker and prepare the {SANDBOX_IMAGE} image before exploring."
                ) from None
            raise
        finally:
            self.starting = None
        return peer

    def _import(self, peer: _Peer, names: list[str]) -> dict[str, Any]:
        values, skipped = make_snapshot(self.namespace, names)
        deadline = time.monotonic() + 12
        peer.send({"command": "install_snapshot", "values": values}, deadline=deadline)
        result = peer.read(deadline)
        if result.get("event") != "snapshot_installed":
            raise RuntimeError("The Explore runtime did not confirm its inputs.")
        result["skipped"].extend(skipped)
        return {key: result[key] for key in ("imported", "skipped")}

    def _action(self, action: dict[str, Any]) -> dict[str, Any]:
        op = action.get("op")
        if op == "inspect_runtime":
            return inspect_runtime(self.namespace)
        if op == "inspect_variable":
            return inspect_variable(self.namespace, action["name"])
        identifier = action["id"]
        if type(identifier) is not str or not 0 < len(identifier) <= 128:
            raise ValueError("An exploration ID must contain 1 to 128 characters.")
        if op == "create_exploration":
            sandbox = action.get("sandbox", False)
            if type(sandbox) is not bool:
                raise ValueError("Specify sandbox as true or false.")
            if identifier in self.peers:
                raise ValueError("This exploration already exists.")
            if len(self.peers) >= MAX_EXPLORATIONS:
                raise ValueError("Close an exploration before starting another.")
            self.peers[identifier] = self._create(sandbox)
            if self.inside_sandbox:
                isolation = "sandbox_process"
            else:
                isolation = "sandbox" if sandbox else "process"
            return {"id": identifier, "isolation": isolation}
        if op == "close_exploration":
            peer = self.peers.pop(identifier, None)
            if peer is not None:
                peer.close()
            return {"id": identifier}
        if op == "import_variables":
            peer = self.peers.get(identifier)
            if peer is None:
                raise ValueError("This exploration is not open.")
            try:
                result = self._import(peer, action["names"])
            except (OSError, RuntimeError):
                self.peers.pop(identifier).close()
                raise
            return {"id": identifier, **result}
        raise ValueError("Unknown exploration operation.")

    def request(self, request_id: str, action: dict[str, Any]) -> None:
        event = {"event": "exploration", "request_id": request_id, "result": None}
        try:
            event["result"] = self._action(action)
        except (OSError, ValueError, RuntimeError) as error:
            event["error"] = str(error)[:1024]
        except (KeyError, TypeError):
            event["error"] = "Invalid exploration request."
        self.emit(event)

    def execute(
        self,
        run: str,
        identifier: str,
        source: str,
        names: list[str],
        interrupted: Callable[[], bool],
    ) -> None:
        peer = None
        sent = False
        try:
            peer = self._create(sandbox=False) if identifier == "" else self.peers.get(identifier)
            if peer is None:
                raise ValueError("This exploration is not open.")
            if names:
                if identifier:
                    raise ValueError("Import variables before running a named exploration.")
                result = self._import(peer, names)
                if result["skipped"]:
                    skipped = ", ".join(item["name"] for item in result["skipped"])
                    raise ValueError(f"Cannot import the selected variables: {skipped}.")
            self.active = (run, peer)
            if interrupted():
                self.emit({"event": "finished", "run": run, "outcome": "interrupted"})
                return
            deadline = time.monotonic() + EXPERIMENT_TIMEOUT
            peer.send({"command": "execute", "run": run, "source": source}, deadline=deadline)
            sent = True
            while True:
                event = peer.read(deadline)
                if event.get("run") != run:
                    continue
                if event["event"] == "output":
                    self.emit(event)
                elif event["event"] == "finished":
                    # A scratch process cannot replace the live runtime's memory measurements.
                    event.pop("rss_bytes", None)
                    self.emit(event)
                    return
        except (OSError, ValueError, RuntimeError) as error:
            self.emit(
                {
                    "event": "output", "run": run,
                    "output": {"type": "error", "text": str(error)[:1024]},
                }
            )
            self.emit({"event": "finished", "run": run, "outcome": "failed"})
            if identifier and peer is not None and (sent or not isinstance(error, ValueError)):
                evicted = self.peers.pop(identifier, None)
                if evicted is not None:
                    evicted.close()
        finally:
            self.active = None
            if not identifier and peer is not None:
                peer.close()

    def interrupt(self, run: str) -> bool:
        active = self.active
        if active is None or active[0] != run:
            return False
        with contextlib.suppress(OSError):
            active[1].send(
                {"command": "interrupt", "run": run},
                deadline=time.monotonic() + _DISCARD_TIMEOUT,
            )
        return True

    def close(self) -> None:
        peers = set(self.peers.values())
        if self.starting is not None:
            peers.add(self.starting)
        if self.active is not None:
            peers.add(self.active[1])
        for peer in peers:
            peer.close()
