#!/usr/bin/env python3

import logging
import os
import re
import subprocess
import tomllib
from pathlib import Path
from typing import NoReturn


VERSION = re.compile(
    r"(?P<core>(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*))"
    r"(?:-(?P<prerelease>[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
)
TAG = re.compile(r"v[0-9A-Za-z][0-9A-Za-z._-]*")


def _fail(message: str) -> NoReturn:
    raise SystemExit(f"error: {message}")


def _git(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(["git", *args], text=True, capture_output=True)


def _package_version(manifest: Path) -> str:
    with manifest.open("rb") as file:
        package = tomllib.load(file).get("package")
    version = package.get("version") if isinstance(package, dict) else None
    if not isinstance(version, str):
        _fail(f"cannot read the package version in {manifest}")
    return version


def _verify_source(ref: str, commit: str, tag: str | None, sign_mac: bool) -> None:
    head = _git("rev-parse", "--verify", "HEAD")
    if head.returncode or head.stdout.strip() != commit:
        _fail("checkout does not match the workflow commit")
    if sign_mac:
        if ref != "refs/heads/main" and not ref.startswith("refs/tags/v"):
            _fail("signed builds require the main branch or a v* tag")
        ancestry = _git("merge-base", "--is-ancestor", commit, "refs/remotes/origin/main")
        if ancestry.returncode:
            _fail("signed builds require a commit in main")
    if tag:
        tag_ref = f"refs/tags/{tag}"
        if ref.startswith("refs/tags/") and ref != tag_ref:
            _fail("requested tag does not match the workflow ref")
        tagged = _git("rev-parse", "--verify", f"{tag_ref}^{{commit}}")
        if tagged.returncode:
            _fail(f"release tag {tag} must already exist")
        if tagged.stdout.strip() != commit:
            _fail(f"release tag {tag} does not point to the workflow commit")


def main() -> None:
    """Validate the release source and write the GitHub Actions outputs."""
    event = os.environ["GITHUB_EVENT_NAME"]
    ref = os.environ["GITHUB_REF"]
    commit = os.environ["GITHUB_SHA"]
    requested_tag = os.environ.get("INPUT_TAG", "")
    ref_tag = ref.removeprefix("refs/tags/") if ref.startswith("refs/tags/v") else ""
    if event == "push":
        if not ref_tag:
            _fail("release pushes must use a v* tag")
        tag = ref_tag
        publish = True
    elif event == "workflow_dispatch":
        tag = requested_tag or ref_tag
        publish = os.environ.get("INPUT_DRY_RUN") == "false"
        if publish and not requested_tag:
            _fail("tag is required when dry_run is false")
    else:
        _fail(f"unsupported release event: {event}")

    sign_mac = publish or os.environ.get("INPUT_SIGN_MAC") == "true"
    root_version = _package_version(Path("Cargo.toml"))
    tag = tag or f"v{root_version}-dryrun"
    if not TAG.fullmatch(tag) or ".." in tag:
        _fail(f"invalid release tag: {tag}")

    verify_tag = publish or (sign_mac and bool(requested_tag or ref_tag))
    _verify_source(ref, commit, tag if verify_tag else None, sign_mac)
    desktop_version = _package_version(Path("desktop/Cargo.toml"))
    if publish:
        if tag[1:] != root_version or tag[1:] != desktop_version:
            _fail(
                f"tag {tag} must match Cargo.toml ({root_version}) "
                f"and desktop/Cargo.toml ({desktop_version})"
            )
    elif root_version != desktop_version:
        _fail(
            f"Cargo.toml ({root_version}) must match desktop/Cargo.toml ({desktop_version})"
        )

    match = VERSION.fullmatch(root_version)
    if not match:
        _fail(f"unsupported package version: {root_version}")
    prerelease = match["prerelease"]
    if prerelease and any(
        part.isdecimal() and len(part) > 1 and part.startswith("0")
        for part in prerelease.split(".")
    ):
        _fail(f"invalid prerelease version: {root_version}")

    outputs = {
        "tag": tag,
        "app_version": match["core"],
        "cli_version": root_version,
        "prerelease": str(bool(prerelease)).lower(),
        "publish": str(publish).lower(),
        "sign_mac": str(sign_mac).lower(),
    }
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as file:
        file.writelines(f"{key}={value}\n" for key, value in outputs.items())
    logging.info("Prepared %s at %s (publish=%s, sign_mac=%s)", tag, commit, publish, sign_mac)


if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO, format="%(message)s")
    main()
