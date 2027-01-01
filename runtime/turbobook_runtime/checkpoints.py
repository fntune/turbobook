"""Save selected data on the compute host. Embedded after exploration_state.py."""

import base64
import errno
import hashlib
import json
import os
import re
import shutil
import sys
import tempfile
import time
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from importlib import import_module
from io import BufferedRandom, BufferedReader
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal, TypedDict

if TYPE_CHECKING or __package__:
    from .exploration_state import (
        MAX_TRANSFER_NAMES,
        MAX_VALUE_BYTES,
        UnsupportedValue,
        _decode_value,
        _encode_value,
        _json_bytes,
        _kind,
        _name_is_public,
        _restore_table,
        _supported_array,
        _validated_arrow_table,
    )


class CheckpointRequest(TypedDict):
    request_id: str
    root: str
    checkpoint_id: str


class CaptureRequest(CheckpointRequest):
    command: Literal["checkpoint_capture"]
    names: list[str]
    budget_bytes: int


class SavedRequest(CheckpointRequest):
    command: Literal["checkpoint_restore", "checkpoint_delete", "checkpoint_download"]
    manifest_sha256: str


class PartRequest(CheckpointRequest):
    file: str
    offset: int


class ReadPart(PartRequest):
    command: Literal["checkpoint_read"]


class WritePart(PartRequest):
    command: Literal["checkpoint_write"]
    part: str


class DiscardTransfer(CheckpointRequest):
    command: Literal["checkpoint_discard"]


class CheckpointItem(TypedDict):
    name: str
    kind: str
    format: str
    size_bytes: int
    sha256: str
    file: str
    layout_sha256: str


class CheckpointError(ValueError):
    """A checkpoint operation failed without publishing partial data."""


_PART_BYTES = 512 * 1024
_MAX_MANIFEST = 256 * 1024
_MANIFEST = "manifest.json"
_SAVED_FORMATS = (
    ("python", "json"),
    ("numpy", "npy"),
    ("pandas", "arrow"),
    ("polars", "arrow"),
    ("arrow", "arrow"),
)
_REMOTE_ROOT = "/tmp/.turbobook-checkpoints"
RuntimeKind = Literal["local", "docker", "colab"]


def _checkpoint_path(request: CheckpointRequest) -> Path:
    identifier = request["checkpoint_id"]
    root = Path(request["root"])
    if not re.fullmatch(r"[A-Za-z0-9_-]{1,128}", identifier) or not root.is_absolute():
        raise CheckpointError("Invalid checkpoint location.")
    return root / identifier


def _checkpoint_json(data: object) -> bytes:
    return json.dumps(data, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def _manifest_bytes(receipt: dict[str, Any]) -> bytes:
    return _checkpoint_json(
        {
            key: receipt[key]
            for key in ("version", "checkpoint_id", "environment", "items", "size_bytes")
        }
    )


def _packages(items: list[CheckpointItem]) -> list[str]:
    # Derive imports from supported data kinds. Never import names supplied by a manifest.
    kinds = {item["kind"] for item in items}
    packages = set()
    if kinds.intersection(("pandas", "polars", "arrow")):
        packages.add("pyarrow")
    if "pandas" in kinds:
        packages.update(("pandas", "numpy"))
    if "polars" in kinds:
        packages.add("polars")
    if "numpy" in kinds:
        packages.add("numpy")
    return sorted(packages)


def _environment(runtime: RuntimeKind, items: list[CheckpointItem]) -> dict[str, Any]:
    # Keep paths, hostnames, credentials and unrelated installed packages out of the manifest.
    environment = {
        "runtime": runtime,
        "implementation": sys.implementation.name,
        "python": ".".join(map(str, sys.version_info[:3])),
        "platform": sys.platform,
        "machine": os.uname().machine,
        "packages": {name: import_module(name).__version__ for name in _packages(items)},
    }
    return {**environment, "id": hashlib.sha256(_checkpoint_json(environment)).hexdigest()}


def _check_environment(environment: dict[str, Any], items: list[CheckpointItem]) -> None:
    # JSON, NPY and Arrow IPC can cross operating systems and minor Python releases.
    if environment["python"].split(".")[0] != str(sys.version_info.major):
        raise CheckpointError("Restore this checkpoint with the same Python major version.")
    for name in _packages(items):
        version = environment["packages"][name]
        if type(version) is not str or not re.fullmatch(r"[0-9A-Za-z.+_-]{1,64}", version):
            raise CheckpointError("The saved package version is invalid.")
        try:
            import_module(name)
        except ImportError as error:
            raise CheckpointError(
                f"Install {name} in this runtime and retry. The checkpoint used {name} {version}."
            ) from error


def _layout_digest(value: Any, kind: str) -> str:
    if kind == "python":
        layout = type(value).__name__
    elif kind == "numpy":
        layout = (value.shape, value.dtype.str)
    elif kind == "arrow":
        layout = (value.shape, [(f.name, str(f.type), f.nullable) for f in value.schema])
    else:
        index = None
        if kind == "pandas":
            if type(value.index) is not import_module("pandas").RangeIndex:
                raise CheckpointError(
                    "Restore the pandas RangeIndex with the saved package versions."
                )
            index = (value.index.start, value.index.stop, value.index.step)
        layout = (value.shape, list(value.columns), list(map(str, value.dtypes)), index)
    return hashlib.sha256(_checkpoint_json(layout)).hexdigest()


def _validate_receipt(receipt: dict[str, Any], identifier: str, digest: str) -> None:
    if (
        receipt["version"] != 1
        or receipt["checkpoint_id"] != identifier
        or hashlib.sha256(_manifest_bytes(receipt)).hexdigest() != digest
    ):
        raise CheckpointError("The checkpoint manifest checksum or version does not match.")
    items = receipt["items"]
    if type(items) is not list or not 1 <= len(items) <= MAX_TRANSFER_NAMES:
        raise CheckpointError("Invalid number of checkpoint items.")
    names: set[str] = set()
    total = 0
    for index, item in enumerate(items):
        name = item["name"]
        if (
            not _name_is_public(name)
            or name in names
            or (item["kind"], item["format"]) not in _SAVED_FORMATS
            or item["file"] != f"{index}.{item['format']}"
            or type(item["size_bytes"]) is not int
            or item["size_bytes"] <= 0
            or not re.fullmatch(r"[a-f0-9]{64}", item["sha256"])
            or not re.fullmatch(r"[a-f0-9]{64}", item["layout_sha256"])
        ):
            raise CheckpointError("Invalid checkpoint item.")
        names.add(name)
        total += item["size_bytes"]
    if total != receipt["size_bytes"]:
        raise CheckpointError("Invalid checkpoint size.")


def _load_receipt(request: SavedRequest) -> dict[str, Any]:
    path = _checkpoint_path(request)
    if path.is_symlink():
        raise CheckpointError("A checkpoint cannot be a symbolic link.")
    with _checkpoint_open(path / _MANIFEST) as file:
        raw = file.read(_MAX_MANIFEST + 1)
    digest = request["manifest_sha256"]
    if len(raw) > _MAX_MANIFEST or hashlib.sha256(raw).hexdigest() != digest:
        raise CheckpointError("The checkpoint manifest checksum does not match.")
    receipt = json.loads(raw)
    _validate_receipt(receipt, request["checkpoint_id"], digest)
    return {**receipt, "manifest_sha256": digest, "skipped": []}


def _checkpoint_open(path: Path) -> BufferedReader:
    return open(path, "rb", opener=lambda name, flags: os.open(name, flags | os.O_NOFOLLOW))


def _check_file(file: BufferedReader | BufferedRandom, item: CheckpointItem) -> None:
    if (
        os.fstat(file.fileno()).st_size != item["size_bytes"]
        or hashlib.file_digest(file, "sha256").hexdigest() != item["sha256"]
    ):
        raise CheckpointError("A checkpoint file failed size or checksum verification.")
    file.seek(0)


@contextmanager
def _publish_checkpoint(path: Path) -> Iterator[Path]:
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    with tempfile.TemporaryDirectory(dir=path.parent, prefix=".saving-") as temp:
        staging = Path(temp)
        yield staging
        try:
            staging.rename(path)
        except OSError as error:
            if error.errno in (errno.EEXIST, errno.ENOTEMPTY):
                raise CheckpointError("This checkpoint already exists.") from error
            raise


def _save_item(
    folder: Path,
    index: int,
    name: str,
    value: Any,
    remaining: int,
) -> CheckpointItem:
    kind = _kind(value)
    if kind is None:
        raise CheckpointError("Select Python data, numeric arrays or flat tables.")
    extension = dict(_SAVED_FORMATS)[kind]
    path = folder / f"{index}.{extension}"
    with path.open("xb") as file:
        if kind == "python":
            file.write(_json_bytes(_encode_value(value)))
        elif kind == "numpy":
            if not _supported_array(value):
                raise CheckpointError("Select a numeric, boolean or date array without metadata.")
            if value.nbytes > remaining:
                raise CheckpointError("The checkpoint exceeds the byte budget.")
            import_module("numpy").save(file, value, allow_pickle=False)
        else:
            table = _validated_arrow_table(value, kind, remaining)
            if not table.num_columns:
                raise CheckpointError("Select a table with at least one column.")
            with import_module("pyarrow").ipc.new_file(file, table.schema) as writer:
                writer.write_table(table, max_chunksize=65536)
        size = file.tell()
        if size > remaining:
            raise CheckpointError("The checkpoint exceeds the byte budget.")
        file.flush()
        os.fsync(file.fileno())
    with path.open("rb") as file:
        checksum = hashlib.file_digest(file, "sha256").hexdigest()
    return {
        "name": name,
        "kind": kind,
        "format": extension,
        "file": path.name,
        "size_bytes": size,
        "sha256": checksum,
        "layout_sha256": _layout_digest(value, kind),
    }


def _write_manifest(folder: Path, receipt: dict[str, Any]) -> None:
    with (folder / _MANIFEST).open("xb") as file:
        file.write(_manifest_bytes(receipt))
        file.flush()
        os.fsync(file.fileno())


def _capture_checkpoint(
    namespace: dict[str, Any],
    request: CaptureRequest,
    runtime: RuntimeKind,
) -> dict[str, Any]:
    names = request["names"]
    budget = request["budget_bytes"]
    if type(budget) is not int or not 0 < budget < 2**64:
        raise CheckpointError("Specify a positive checkpoint byte budget.")
    if (
        type(names) is not list
        or not 1 <= len(names) <= MAX_TRANSFER_NAMES
        or any(not _name_is_public(name) or name not in namespace for name in names)
        or len(set(names)) != len(names)
    ):
        raise CheckpointError(
            "Select 1 to 32 distinct, available variables without credential names."
        )
    items: list[CheckpointItem] = []
    total = 0
    with _publish_checkpoint(_checkpoint_path(request)) as staging:
        for index, name in enumerate(names):
            item = _save_item(staging, index, name, namespace[name], budget - total)
            items.append(item)
            total += item["size_bytes"]
        receipt = {
            "version": 1,
            "checkpoint_id": request["checkpoint_id"],
            "environment": _environment(runtime, items),
            "items": items,
            "size_bytes": total,
        }
        _write_manifest(staging, receipt)
    digest = hashlib.sha256(_manifest_bytes(receipt)).hexdigest()
    return {**receipt, "manifest_sha256": digest, "skipped": []}


def _restore_item(file: BufferedReader, item: CheckpointItem) -> Any:
    _check_file(file, item)
    kind = item["kind"]
    if kind == "python":
        if item["size_bytes"] > MAX_VALUE_BYTES:
            raise CheckpointError("Invalid Python checkpoint size.")
        encoded = json.load(file)
        if encoded["kind"] != "python":
            raise CheckpointError("Invalid Python checkpoint type.")
        return _decode_value(encoded)
    if kind == "numpy":
        return import_module("numpy").load(file, allow_pickle=False)
    with import_module("pyarrow").ipc.open_file(file) as reader:
        table = reader.read_all()
    return _restore_table(table, kind)


def _saved_checkpoint(namespace: dict[str, Any], request: SavedRequest) -> dict[str, Any]:
    path = _checkpoint_path(request)
    receipt = _load_receipt(request)
    if request["command"] == "checkpoint_delete":
        shutil.rmtree(path)
        return {"checkpoint_id": request["checkpoint_id"]}
    if request["command"] == "checkpoint_restore":
        _check_environment(receipt["environment"], receipt["items"])
        restored = {}
        for item in receipt["items"]:
            with _checkpoint_open(path / item["file"]) as file:
                value = _restore_item(file, item)
            if _layout_digest(value, item["kind"]) != item["layout_sha256"]:
                raise CheckpointError(
                    "The restored shape or data types changed. Use the saved package versions."
                )
            restored[item["name"]] = value
        namespace.update(restored)
    return receipt


def checkpoint_event(
    request: dict[str, Any], operation: Callable[[], dict[str, Any]]
) -> dict[str, Any]:
    """Convert expected failures to bounded receipts. Never return data or exception values."""
    event = {"event": "checkpoint", "request_id": request["request_id"], "result": None}
    try:
        event["result"] = operation()
    except (CheckpointError, UnsupportedValue) as error:
        event["error"] = str(error)
    except TimeoutError:
        event["error"] = "The checkpoint operation timed out."
    except ConnectionError:
        event["error"] = "The sandbox disconnected during the checkpoint operation."
    except FileNotFoundError:
        event["error"] = "A checkpoint file is missing on this runtime."
    except ImportError:
        event["error"] = "Install the selected data libraries and PyArrow in the runtime."
    except OSError:
        event["error"] = "Checkpoint I/O failed. Check permissions and free space."
    except (KeyError, TypeError, ValueError, IndexError, OverflowError, RuntimeError, EOFError):
        event["error"] = "The checkpoint request or data is invalid."
    return event


def checkpoint_command(
    namespace: dict[str, Any],
    request: CaptureRequest | SavedRequest | ReadPart | WritePart | DiscardTransfer,
    runtime: RuntimeKind,
) -> dict[str, Any]:
    """Run on the interpreter queue so cells cannot interleave with a checkpoint."""
    if request["command"] == "checkpoint_read":
        if runtime == "local":
            raise CheckpointError("Local checkpoints do not require a remote transfer.")
        return _read_part(request)
    if request["command"] == "checkpoint_capture":
        return _capture_checkpoint(namespace, request, runtime)
    if request["command"] == "checkpoint_write" or request["command"] == "checkpoint_discard":
        if runtime != "docker" or not re.fullmatch(
            rf"{re.escape(_REMOTE_ROOT)}/[0-9a-f]{{32}}", request["root"]
        ):
            raise CheckpointError("Invalid sandbox transfer directory.")
        if request["command"] == "checkpoint_write":
            return _write_part(request)
        try:
            shutil.rmtree(request["root"])
        except FileNotFoundError:
            pass
        return {}
    if request["command"] == "checkpoint_download":
        if runtime != "colab":
            raise CheckpointError("Local checkpoints do not require a remote download.")
        return _saved_checkpoint(namespace, request)
    if request["command"] in ("checkpoint_restore", "checkpoint_delete"):
        return _saved_checkpoint(namespace, request)
    raise CheckpointError("Unknown checkpoint operation.")


def _part_location(request: PartRequest) -> tuple[Path, int]:
    name = request["file"]
    if name != _MANIFEST and not re.fullmatch(r"[0-9]{1,2}\.(json|npy|arrow)", name):
        raise CheckpointError("Invalid checkpoint file name.")
    return _checkpoint_path(request) / name, request["offset"]


def _read_part(request: ReadPart) -> dict[str, Any]:
    path, offset = _part_location(request)
    with _checkpoint_open(path) as file:
        file.seek(offset)
        return {"part": base64.b64encode(file.read(_PART_BYTES)).decode("ascii")}


def _write_part(request: WritePart) -> dict[str, Any]:
    path, offset = _part_location(request)
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    with path.open("ab" if offset else "xb") as file:
        if file.tell() != offset:
            raise CheckpointError("The checkpoint transfer is out of sequence.")
        file.write(base64.b64decode(request["part"], validate=True))
    return {}


def _download_checkpoint(
    request: CaptureRequest | SavedRequest,
    receipt: dict[str, Any],
    fetch: Callable[[str, int], dict[str, Any]],
) -> None:
    digest = (
        request["manifest_sha256"]
        if request["command"] == "checkpoint_download"
        else receipt["manifest_sha256"]
    )
    _validate_receipt(receipt, request["checkpoint_id"], digest)
    if (
        request["command"] == "checkpoint_capture"
        and receipt["size_bytes"] > request["budget_bytes"]
    ):
        raise CheckpointError("The checkpoint exceeds the byte budget.")
    with _publish_checkpoint(_checkpoint_path(request)) as folder:
        for item in receipt["items"]:
            name = item["file"]
            with (folder / name).open("x+b") as file:
                for offset in range(0, item["size_bytes"], _PART_BYTES):
                    part = base64.b64decode(fetch(name, offset)["part"], validate=True)
                    if len(part) != min(_PART_BYTES, item["size_bytes"] - offset):
                        raise CheckpointError("The checkpoint transfer was incomplete.")
                    file.write(part)
                file.flush()
                os.fsync(file.fileno())
                file.seek(0)
                _check_file(file, item)
        _write_manifest(folder, receipt)


def _upload_checkpoint(
    request: SavedRequest,
    send: Callable[[str, int, bytes], None],
) -> None:
    receipt = _load_receipt(request)
    path = _checkpoint_path(request)
    for item in receipt["items"]:
        with _checkpoint_open(path / item["file"]) as file:
            _check_file(file, item)
            while part := file.read(_PART_BYTES):
                send(item["file"], file.tell() - len(part), part)
    send(_MANIFEST, 0, _manifest_bytes(receipt))


_RELAY_TIMEOUT = 120.0


def relay_checkpoint(
    request: CaptureRequest | SavedRequest,
    rpc: Callable[[dict[str, Any]], dict[str, Any]],
    *,
    sandbox: bool,
    timeout: float = _RELAY_TIMEOUT,
) -> dict[str, Any]:
    """Transfer Docker data over the existing socket and Colab data only on explicit download."""
    operation = request["command"]
    if operation not in (
        "checkpoint_capture",
        "checkpoint_restore",
        "checkpoint_delete",
        "checkpoint_download",
    ):
        raise CheckpointError("Unknown checkpoint operation.")
    _checkpoint_path(request)
    if sandbox and request["command"] == "checkpoint_delete":
        return _saved_checkpoint({}, request)
    if sandbox and operation == "checkpoint_download":
        raise CheckpointError("Docker checkpoints are already on this host.")
    root = f"{_REMOTE_ROOT}/{os.urandom(16).hex()}" if sandbox else _REMOTE_ROOT
    remote = {**request, "root": root}
    base_id = request["request_id"]
    deadline = time.monotonic() + timeout
    sub_seq = 0
    transport_failed = False
    remote_dirty = False

    def call(command: str, *, allow_expired: bool = False, **fields: Any) -> dict[str, Any]:
        nonlocal sub_seq, transport_failed
        if not allow_expired and time.monotonic() >= deadline:
            transport_failed = True
            raise TimeoutError("The checkpoint operation timed out.")
        sub_seq += 1
        sub_id = f"{base_id}:{sub_seq}"
        payload = {**remote, "request_id": sub_id, "command": command, **fields}
        try:
            event = rpc(payload)
        except (TimeoutError, ConnectionError, OSError):
            transport_failed = True
            raise
        if event.get("request_id") not in (None, sub_id):
            transport_failed = True
            raise ConnectionError("Unexpected checkpoint reply ID.")
        if event.get("error"):
            raise CheckpointError(event["error"][:1024])
        return event["result"]

    def upload(name: str, offset: int, data: bytes) -> None:
        call(
            "checkpoint_write",
            file=name,
            offset=offset,
            part=base64.b64encode(data).decode("ascii"),
        )

    try:
        if sandbox and request["command"] == "checkpoint_restore":
            remote_dirty = True
            _upload_checkpoint(request, upload)
        remote_dirty = remote_dirty or sandbox
        receipt = call(operation)
        if operation == "checkpoint_download" or (sandbox and operation == "checkpoint_capture"):
            _download_checkpoint(
                request,
                receipt,
                lambda name, offset: call(
                    "checkpoint_read",
                    file=name,
                    offset=offset,
                ),
            )
        return receipt
    finally:
        if sandbox and remote_dirty and not transport_failed:
            try:
                call("checkpoint_discard", allow_expired=True)
            except (CheckpointError, TimeoutError, ConnectionError, OSError):
                pass
