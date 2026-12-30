#!/usr/bin/env python3
"""Run the SSH acceptance test using an ephemeral loopback server and keys."""

import argparse
import getpass
import json
import plistlib
import os
import runpy
from pathlib import Path
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import time


LINUX_TEST_IMAGE = "turbobook/linux-arm64-sshd:local"
LINUX_TEST_DOCKERFILE = """FROM python:3.12-slim
RUN apt-get update && apt-get install -y --no-install-recommends openssh-server
"""


def reserve_port() -> int:
    """Get an available loopback port."""
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def generate_key(path: Path) -> None:
    """Create an OpenSSH key used only by the test."""
    subprocess.run(
        ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(path)],
        check=True,
    )


def client_env(
    root: Path, ssh: str, port: int, user: str, host_public_key: Path, python: str
) -> dict[str, str]:
    """Configure the test client with the test server's verified key."""
    known_hosts = root / "known_hosts"
    known_hosts.write_text(f"[127.0.0.1]:{port} " + host_public_key.read_text())
    config = root / "ssh_config"
    config.write_text(
        f"""Host turbobook-loopback-test
    HostName 127.0.0.1
    Port {port}
    User {user}
    IdentityFile {root / "user"}
    UserKnownHostsFile {known_hosts}
    GlobalKnownHostsFile /dev/null
    IdentitiesOnly yes
"""
    )
    transport = root / "ssh"
    transport.write_text(f"#!/bin/sh\nexec {shlex.quote(ssh)} -F {shlex.quote(str(config))} \"$@\"\n")
    transport.chmod(0o700)
    return {
        **os.environ,
        "PATH": f"{root}:{os.environ['PATH']}",
        "TURBOBOOK_TEST_SSH_DESTINATION": "turbobook-loopback-test",
        "TURBOBOOK_TEST_SSH_PYTHON": python,
    }


def cargo_test(env: dict[str, str]) -> int:
    """Run the same client integration test against either SSH server."""
    return subprocess.run(
        ["cargo", "test", "--locked", "--test", "ssh_host", "--", "--ignored", "--nocapture"],
        env=env,
        cwd=Path(__file__).resolve().parents[1],
        timeout=180,
        check=False,
    ).returncode


def wait_for_server(port: int) -> None:
    """Wait for the test server's loopback socket."""
    until = time.monotonic() + 5
    while time.monotonic() < until:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return
        except ConnectionRefusedError:
            time.sleep(0.05)
    raise RuntimeError("The SSH test server did not start.")


def run_test(root: Path, sshd: str, ssh: str) -> int:
    """Check a local SSH server without the user's SSH configuration."""
    generate_key(root / "user")
    generate_key(root / "host")
    port = reserve_port()
    server = root / "sshd"
    fixture_path = Path(__file__).resolve().parents[1] / "runtime/tests/mock_colab_server.py"
    colab = runpy.run_path(str(fixture_path))["MockColabServer"]()
    colab_env = " ".join(f"{key}={value}" for key, value in colab.env_vars().items())
    server.write_text(
        f"""Port {port}
ListenAddress 127.0.0.1
HostKey {root / "host"}
AuthorizedKeysFile {root / "user.pub"}
PidFile {root / "pid"}
PasswordAuthentication no
UsePAM no
StrictModes no
SetEnv TURBOBOOK_STATE_DIR={root / "state"} TURBOBOOK_RUNTIME_DIR={root / "runtime"} DO_NOT_TRACK=1 {colab_env}
"""
    )
    env = client_env(root, ssh, port, getpass.getuser(), root / "host.pub", sys.executable)
    runtime = colab.create_runtime_record(
        {"variant": "VARIANT_CPU", "accelerator": "NONE", "shape": "SHAPE_STANDARD"}
    )
    env["TURBOBOOK_TEST_SSH_COLAB_RUNTIME"] = runtime["name"]
    with (root / "sshd.log").open("w+") as log:
        peer = subprocess.Popen([sshd, "-D", "-e", "-f", str(server)], stderr=log)
        try:
            wait_for_server(port)
            result = cargo_test(env)
            if result:
                log.seek(0)
                sys.stderr.write(log.read())
            return result
        finally:
            peer.terminate()
            peer.wait(timeout=10)
            colab.close()


def signed_binary(path: Path) -> None:
    """Verify the Developer ID signature of an artifact used in this test."""
    subprocess.run(["codesign", "--verify", "--strict", str(path)], check=True)
    signature = subprocess.run(
        ["codesign", "--display", "--verbose=4", str(path)],
        capture_output=True,
        text=True,
        check=True,
    )
    if "Authority=Developer ID Application:" not in signature.stderr:
        raise RuntimeError(f"Expected a Developer ID Application signature for {path}")


def notebook_status(command: list[str], env: dict[str, str]) -> dict[str, object]:
    """Read the current notebook state through the selected CLI executable."""
    result = subprocess.run(
        [*command, "session", "status"],
        capture_output=True,
        text=True,
        env=env,
        timeout=5,
        check=False,
    )
    if result.returncode:
        return {}
    return json.loads(result.stdout)["data"]


def signed_mac_test(root: Path, bundle: Path, project: Path, env: dict[str, str]) -> None:
    """Open both a local and a remote notebook in the signed Mac application."""
    bundle = bundle.resolve(strict=True)
    helper = bundle / "Contents/Helpers/turbobook"
    executable_name = plistlib.loads((bundle / "Contents/Info.plist").read_bytes())["CFBundleExecutable"]
    executable = bundle / "Contents/MacOS" / executable_name
    signed_binary(bundle)
    signed_binary(helper)
    desktop = root / "mac-state" / "desktop"
    desktop.mkdir(parents=True, mode=0o700)
    local = root / "signed-local.tb"
    remote = project / "signed-remote.tb"
    for path in (local, remote):
        path.write_text(json.dumps({"version": 1, "metadata": {}, "cells": []}))
    connection = {
        "connection": {
            "destination": env["TURBOBOOK_TEST_SSH_DESTINATION"],
            "executable": env["TURBOBOOK_TEST_SSH_EXECUTABLE"],
        }
    }
    workspace = desktop / "workspace_state.json"
    workspace.write_text(
        json.dumps(
            {
                "open_tabs": [{"path": str(local)}, {"path": str(remote), "remote": connection}],
                "active_tab_path": str(remote),
                "active_remote": connection,
            }
        )
    )
    app_env = {
        **env,
        "TURBOBOOK_STATE_DIR": str(desktop.parent),
        "TURBOBOOK_RUNTIME_DIR": str(root / "mac-runtime"),
        "DO_NOT_TRACK": "1",
    }
    local_client = [str(helper), "--notebook", str(local)]
    remote_client = [
        "ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "--",
        env["TURBOBOOK_TEST_SSH_DESTINATION"],
        f"exec {shlex.quote(env['TURBOBOOK_TEST_SSH_EXECUTABLE'])} --notebook {shlex.quote(str(remote))}",
    ]
    with (root / "signed-app.log").open("w+") as log:
        app = subprocess.Popen([str(executable)], stdout=log, stderr=log, env=app_env)
        try:
            until = time.monotonic() + 20
            while time.monotonic() < until and app.poll() is None:
                here = notebook_status(local_client, app_env)
                there = notebook_status(remote_client, app_env)
                if here.get("editor_count") == 1 and there.get("editor_count") == 1:
                    children = subprocess.check_output(
                        ["/bin/ps", "-ax", "-o", "ppid=,command="], text=True
                    )
                    expected = f"{app.pid} {helper} __serve {here['id']}"
                    if not any(line.strip() == expected for line in children.splitlines()):
                        raise RuntimeError("The local editor did not start its signed bundle helper.")
                    live_workspace = json.loads(workspace.read_text())
                    active_remote = live_workspace.get("active_remote") or {}
                    if active_remote.get("session") != there["id"]:
                        time.sleep(0.1)
                        continue
                    sys.stdout.write(
                        f"Developer ID Mac app attached to Linux session {there['id']} "
                        f"and started the signed local helper for session {here['id']}.\n"
                    )
                    return
                time.sleep(0.2)
            log.seek(0)
            raise RuntimeError("The signed application did not attach both editors.\n" + log.read())
        finally:
            if app.poll() is None:
                app.terminate()
                app.wait(timeout=10)


def run_linux_test(
    root: Path, ssh: str, archive: Path, image: str, mac_app: Path | None
) -> int:
    """Exercise the SSH transport with the packaged Linux ARM64 server."""
    exists = subprocess.run(
        ["docker", "image", "inspect", image],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    if exists.returncode and image == LINUX_TEST_IMAGE:
        subprocess.run(
            ["docker", "build", "--platform", "linux/arm64", "--tag", image, "-"],
            input=LINUX_TEST_DOCKERFILE,
            text=True,
            check=True,
        )
    server = root / "server"
    server.mkdir()
    project = root / "project"
    project.mkdir()
    generate_key(root / "user")
    generate_key(server / "host")
    shutil.copyfile(root / "user.pub", server / "authorized_keys")
    run = subprocess.run(
        [
            "docker", "run", "--rm", "--detach", "--pull", "never", "--platform", "linux/arm64",
            "--publish", "127.0.0.1::22",
            "--mount", f"type=bind,source={archive.resolve(strict=True)},target=/artifact.tar.gz,readonly",
            "--mount", f"type=bind,source={server},target=/test-server,readonly",
            "--mount", f"type=bind,source={project},target={project}",
            image,
            "sh", "-ec",
            """
mkdir -p /package /run/sshd
tar --strip-components=1 -xzf /artifact.tar.gz -C /package
exec /usr/sbin/sshd -D -e -h /test-server/host \
    -o AuthorizedKeysFile=/test-server/authorized_keys -o PasswordAuthentication=no \
    -o PermitRootLogin=prohibit-password -o StrictModes=no -o SetEnv=DO_NOT_TRACK=1
""",
        ],
        text=True,
        capture_output=True,
        check=True,
    )
    container = run.stdout.strip()
    try:
        address = subprocess.check_output(["docker", "port", container, "22/tcp"], text=True).strip()
        port = int(address.rsplit(":", 1)[1])
        wait_for_server(port)
        env = client_env(root, ssh, port, "root", server / "host.pub", "/usr/local/bin/python3")
        env.update(
            TURBOBOOK_TEST_SSH_EXECUTABLE="/package/turbobook",
            TURBOBOOK_TEST_SSH_PROJECT_DIR=str(project),
        )
        result = cargo_test(env)
        if result:
            subprocess.run(["docker", "logs", container], check=False)
        elif mac_app is not None:
            signed_mac_test(root, mac_app, project, env)
        return result
    finally:
        subprocess.run(["docker", "stop", container], stdout=subprocess.DEVNULL, check=False)


def main() -> int:
    """Check dependencies and run without installing or changing any SSH service."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linux-package", type=Path, help="test a Linux ARM64 CLI archive in Docker")
    parser.add_argument("--linux-image", default=LINUX_TEST_IMAGE,
                        help="Linux image with OpenSSH server and Python 3.12 or later")
    parser.add_argument(
        "--signed-mac-app", type=Path, help="also open notebooks in a Developer ID Turbobook.app"
    )
    args = parser.parse_args()
    if args.signed_mac_app and args.linux_package is None:
        parser.error("--signed-mac-app requires --linux-package")

    sshd = shutil.which("sshd") or shutil.which("sshd", path="/usr/sbin:/sbin")
    ssh = shutil.which("ssh")
    if not ssh:
        raise RuntimeError("The SSH acceptance test requires an OpenSSH client")
    if args.linux_package is None and not sshd:
        raise RuntimeError("The SSH acceptance test requires OpenSSH client and server")
    if sys.version_info < (3, 12):
        raise RuntimeError("The SSH acceptance test requires Python 3.12 or later")
    with tempfile.TemporaryDirectory(prefix="tb-ssh-test-", dir="/tmp") as name:
        root = Path(name).resolve()
        if args.linux_package is not None:
            return run_linux_test(root, ssh, args.linux_package, args.linux_image, args.signed_mac_app)
        assert sshd is not None
        return run_test(root, sshd, ssh)


if __name__ == "__main__":
    sys.exit(main())
