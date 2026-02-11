import os
import sys
import signal
import socket
import threading
import traceback

from turbobook_runtime.protocol import MessageReader, MessageWriter
from turbobook_runtime.runtime import TurbobookRuntime


_exec_thread: threading.Thread | None = None


def _handle_sigint(_signum: int, _frame: object) -> None:
    """Raise KeyboardInterrupt in the execution thread."""
    t = _exec_thread
    if t is not None and t.is_alive() and t.ident is not None:
        import ctypes
        ctypes.pythonapi.PyThreadState_SetAsyncExc(
            ctypes.c_ulong(t.ident),
            ctypes.py_object(KeyboardInterrupt),
        )


def main() -> None:
    """Entry point: connect to Unix socket and run the message loop."""
    sock_path = os.environ.get("TB_SOCKET")
    if not sock_path:
        print("TB_SOCKET not set", file=sys.stderr)
        sys.exit(1)

    signal.signal(signal.SIGINT, _handle_sigint)

    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.connect(sock_path)

    reader = MessageReader(sock)
    writer = MessageWriter(sock)
    runtime = TurbobookRuntime()

    # Send ready notification
    writer.write_message({"method": "ready", "params": {"version": "0.1.0", "pid": os.getpid()}})

    # Message loop
    while True:
        msg = reader.read_message()
        if msg is None:
            break

        method = msg.get("method", "")
        params = msg.get("params", {})

        if method == "execute":
            cell_id = params["id"]
            code = params["code"]
            writer.write_message({"method": "status", "params": {"id": cell_id, "state": "busy"}})
            _run_cell(runtime, cell_id, code, writer)
            writer.write_message({"method": "status", "params": {"id": cell_id, "state": "idle"}})
        elif method == "interrupt":
            _handle_sigint(0, None)
        elif method == "shutdown":
            break

    sock.close()


def _run_cell(runtime: TurbobookRuntime, cell_id: str, code: str, writer: MessageWriter) -> None:
    """Run cell execution in a thread so the main thread can handle SIGINT."""
    global _exec_thread
    result_holder: list[Exception | None] = [None]

    def target() -> None:
        try:
            runtime.execute(cell_id, code, lambda m: writer.write_message(m))
        except KeyboardInterrupt:
            writer.write_message({
                "method": "error",
                "params": {
                    "id": cell_id,
                    "ename": "KeyboardInterrupt",
                    "evalue": "Execution interrupted",
                    "traceback": traceback.format_exception(KeyboardInterrupt()),
                },
            })
        except Exception as e:
            result_holder[0] = e

    _exec_thread = threading.Thread(target=target)
    _exec_thread.start()
    _exec_thread.join()
    _exec_thread = None

    if result_holder[0] is not None:
        raise result_holder[0]
