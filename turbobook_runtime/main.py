"""
turbobook-runtime entry point.
Run with: python -m turbobook_runtime
"""

import logging
import os
import sys

from turbobook_runtime.protocol import (
    ProtocolError,
    read_message,
    send_protocol_error,
    send_ready,
    send_status,
)
from turbobook_runtime.runtime import TurbobookRuntime


def _setup_logging() -> None:
    log_target = os.environ.get("TB_RUNTIME_LOG", "").strip()
    if not log_target:
        logging.getLogger().addHandler(logging.NullHandler())
        return

    level_name = os.environ.get("TB_RUNTIME_LOG_LEVEL", "INFO").upper().strip()
    level = getattr(logging, level_name, logging.INFO)

    kwargs: dict = {
        "level": level,
        "format": "%(asctime)s %(levelname)s %(message)s",
    }

    if log_target.lower() == "stderr":
        kwargs["stream"] = sys.stderr
    else:
        kwargs["filename"] = log_target

    logging.basicConfig(**kwargs)


log = logging.getLogger(__name__)


def main() -> None:
    """Main entry point for turbobook runtime."""
    _setup_logging()
    session_id = os.environ.get("TB_SESSION_ID", "default")
    pid = os.getpid()

    log.info("starting turbobook runtime pid=%d session=%s", pid, session_id)

    # Send ready message
    send_ready(pid, session_id)

    # Create runtime instance
    runtime = TurbobookRuntime(session_id)

    # Main message loop
    while True:
        try:
            msg = read_message()
            if msg is None:
                log.info("stdin closed, exiting")
                break

            log.debug("received: %s", msg)
            msg_type = msg.get("type")

            if msg_type == "execute":
                req_id = msg["id"]
                code = msg["code"]
                send_status(req_id, "busy")
                runtime.execute(req_id, code)
                send_status(req_id, "idle")

            elif msg_type == "input_reply":
                req_id = msg["id"]
                value = msg["value"]
                runtime.handle_input_reply(req_id, value)

            elif msg_type == "shutdown":
                log.info("shutdown requested")
                break

            else:
                send_protocol_error(f"unknown message type: {msg_type}")

        except ProtocolError as e:
            log.error("protocol error: %s", e)
            send_protocol_error(str(e))

        except Exception as e:
            log.exception("unexpected error")
            send_protocol_error(f"internal error: {e}")

    log.info("exiting")


if __name__ == "__main__":
    main()
