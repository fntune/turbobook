import os
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path
from zipfile import ZipFile

import pytest


ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / "scripts"


def _git(repo: Path, *args: str) -> str:
    return subprocess.run(
        ["git", *args], cwd=repo, text=True, capture_output=True, check=True
    ).stdout.strip()


def _write_versions(repo: Path, cli: str, desktop: str) -> None:
    (repo / "desktop").mkdir(exist_ok=True)
    (repo / "Cargo.toml").write_text(f'[package]\nversion = "{cli}"\n')
    (repo / "desktop" / "Cargo.toml").write_text(f'[package]\nversion = "{desktop}"\n')
    _git(repo, "add", "Cargo.toml", "desktop/Cargo.toml")
    _git(repo, "commit", "-m", f"Set package versions to {cli} and {desktop}")
    _git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")


@pytest.fixture
def release_repository(tmp_path: Path) -> Path:
    repo = tmp_path / "repo"
    repo.mkdir()
    _git(repo, "init", "-b", "main")
    _git(repo, "config", "user.email", "test@example.com")
    _git(repo, "config", "user.name", "Release Tests")
    _write_versions(repo, "0.2.0", "0.2.0")
    _git(repo, "tag", "-a", "v0.2.0", "-m", "Release")
    _git(repo, "tag", "v0.2.0-alias")
    return repo


def _metadata(
    repo: Path, **env: str
) -> tuple[subprocess.CompletedProcess[str], dict[str, str]]:
    output = repo / "outputs"
    result = subprocess.run(
        [sys.executable, SCRIPTS / "release-metadata.py"],
        cwd=repo,
        text=True,
        capture_output=True,
        env={
            **os.environ,
            "GITHUB_EVENT_NAME": "workflow_dispatch",
            "GITHUB_REF": "refs/heads/main",
            "GITHUB_SHA": _git(repo, "rev-parse", "HEAD"),
            "GITHUB_OUTPUT": str(output),
            "INPUT_TAG": "",
            "INPUT_DRY_RUN": "true",
            "INPUT_SIGN_MAC": "false",
            **env,
        },
    )
    outputs = {}
    if output.exists():
        outputs = dict(line.split("=", 1) for line in output.read_text().splitlines())
    return result, outputs


def test_branch_dry_run_does_not_sign_or_publish(release_repository: Path) -> None:
    result, outputs = _metadata(release_repository, GITHUB_REF="refs/heads/feature")
    assert result.returncode == 0, result.stderr
    assert outputs == {
        "tag": "v0.2.0-dryrun",
        "app_version": "0.2.0",
        "cli_version": "0.2.0",
        "prerelease": "false",
        "publish": "false",
        "sign_mac": "false",
    }


def test_main_can_rehearse_beta_without_publishing(release_repository: Path) -> None:
    _write_versions(release_repository, "0.3.0-beta.1", "0.3.0-beta.1")
    result, outputs = _metadata(release_repository, INPUT_SIGN_MAC="true")
    assert result.returncode == 0, result.stderr
    assert outputs == {
        "tag": "v0.3.0-beta.1-dryrun",
        "app_version": "0.3.0",
        "cli_version": "0.3.0-beta.1",
        "prerelease": "true",
        "publish": "false",
        "sign_mac": "true",
    }


def test_feature_cannot_rehearse_signing(release_repository: Path) -> None:
    result, outputs = _metadata(
        release_repository, GITHUB_REF="refs/heads/feature", INPUT_SIGN_MAC="true"
    )
    assert result.returncode != 0
    assert "signed builds require the main branch or a v* tag" in result.stderr
    assert not outputs


@pytest.mark.parametrize(("version", "prerelease"), [("0.2.0", "false"), ("0.3.0-beta.1", "true")])
def test_release_tag_sets_publication_kind(
    release_repository: Path, version: str, prerelease: str
) -> None:
    tag = f"v{version}"
    if version != "0.2.0":
        _write_versions(release_repository, version, version)
        _git(release_repository, "tag", tag)
    result, outputs = _metadata(
        release_repository, GITHUB_EVENT_NAME="push", GITHUB_REF=f"refs/tags/{tag}"
    )
    assert result.returncode == 0, result.stderr
    assert outputs["tag"] == tag
    assert outputs["publish"] == "true"
    assert outputs["sign_mac"] == "true"
    assert outputs["prerelease"] == prerelease


@pytest.mark.parametrize(
    ("cli", "desktop"),
    [("0.3.0-beta.2", "0.3.0-beta.1"), ("0.3.0-beta.1", "0.3.0")],
)
def test_manual_publication_requires_both_manifest_versions(
    release_repository: Path, cli: str, desktop: str
) -> None:
    tag = "v0.3.0-beta.1"
    _write_versions(release_repository, cli, desktop)
    _git(release_repository, "tag", tag)
    result, outputs = _metadata(release_repository, INPUT_TAG=tag, INPUT_DRY_RUN="false")
    assert result.returncode != 0
    assert f"must match Cargo.toml ({cli}) and desktop/Cargo.toml ({desktop})" in result.stderr
    assert not outputs


def test_manual_signed_beta_rehearsal_can_use_tag_ref(release_repository: Path) -> None:
    tag = "v0.3.0-beta.1"
    _write_versions(release_repository, "0.3.0-beta.1", "0.3.0-beta.1")
    _git(release_repository, "tag", tag)
    result, outputs = _metadata(
        release_repository, GITHUB_REF=f"refs/tags/{tag}", INPUT_SIGN_MAC="true"
    )
    assert result.returncode == 0, result.stderr
    assert outputs["tag"] == tag
    assert outputs["publish"] == "false"
    assert outputs["sign_mac"] == "true"


def test_manual_publish_rejects_other_tag_at_same_commit(release_repository: Path) -> None:
    result, outputs = _metadata(
        release_repository,
        GITHUB_REF="refs/tags/v0.2.0",
        INPUT_TAG="v0.2.0-alias",
        INPUT_DRY_RUN="false",
    )
    assert result.returncode != 0
    assert "requested tag does not match the workflow ref" in result.stderr
    assert not outputs


def test_manual_publish_rejects_tag_at_other_commit(release_repository: Path) -> None:
    _git(release_repository, "commit", "--allow-empty", "-m", "Advance main")
    _git(release_repository, "update-ref", "refs/remotes/origin/main", "HEAD")
    result, outputs = _metadata(
        release_repository, INPUT_TAG="v0.2.0", INPUT_DRY_RUN="false"
    )
    assert result.returncode != 0
    assert "does not point to the workflow commit" in result.stderr
    assert not outputs


def test_manual_publish_requires_existing_tag(release_repository: Path) -> None:
    result, outputs = _metadata(
        release_repository, INPUT_TAG="v0.2.1", INPUT_DRY_RUN="false"
    )
    assert result.returncode != 0
    assert "release tag v0.2.1 must already exist" in result.stderr
    assert not outputs


def test_tagged_commit_outside_main_cannot_sign(release_repository: Path) -> None:
    _git(release_repository, "switch", "-c", "feature")
    _git(release_repository, "commit", "--allow-empty", "-m", "Unmerged commit")
    _git(release_repository, "tag", "v0.2.1")
    result, outputs = _metadata(
        release_repository, GITHUB_EVENT_NAME="push", GITHUB_REF="refs/tags/v0.2.1"
    )
    assert result.returncode != 0
    assert "signed builds require a commit in main" in result.stderr
    assert not outputs


@pytest.mark.parametrize(
    ("credentials", "error"),
    [
        ({}, "A Developer ID Application identity is required"),
        (
            {"APPLE_DEVELOPER_IDENTITY": "Developer ID Application: Test (A123456789)"},
            "A Developer ID signing certificate is required",
        ),
        (
            {
                "APPLE_DEVELOPER_IDENTITY": "Developer ID Application: Test (A123456789)",
                "APPLE_CERT_P12": "unused",
            },
            "An Apple ID or notarization API credentials are required",
        ),
    ],
)
def test_release_requires_signing_and_notary_credentials(
    tmp_path: Path, credentials: dict[str, str], error: str
) -> None:
    output = tmp_path / "Turbobook.app.zip"
    env = {key: value for key, value in os.environ.items() if not key.startswith("APPLE_")}
    result = subprocess.run(
        [SCRIPTS / "sign-mac-release.sh", tmp_path / "staged.zip", output],
        env={**env, **credentials},
        text=True,
        capture_output=True,
    )
    assert result.returncode != 0
    assert error in result.stderr
    assert not output.exists()


def test_cli_archive_preserves_executable_and_runtime_recipe(tmp_path: Path) -> None:
    binary = tmp_path / "helper"
    binary.write_bytes(b"signed\x00cli")
    package = "turbobook-v0.3.0-beta.1-darwin-arm64"
    archive = tmp_path / "dist" / f"{package}.tar.gz"
    subprocess.run([SCRIPTS / "package-cli.sh", binary, archive], check=True)

    with tarfile.open(archive, "r:gz") as packaged:
        cli = packaged.getmember(f"{package}/turbobook")
        assert cli.mode == 0o755
        for name, source in {
            "turbobook": binary,
            "LICENSE": ROOT / "LICENSE",
            "LICENSE-APACHE.txt": ROOT / "desktop/vendor/gpui-base/LICENSE-APACHE",
            "THIRD-PARTY.txt": ROOT / "THIRD-PARTY.txt",
            "README.md": ROOT / "README.md",
            "Dockerfile.runtime": ROOT / "runtime" / "Dockerfile",
        }.items():
            contents = packaged.extractfile(f"{package}/{name}")
            assert contents is not None
            with contents:
                assert contents.read() == source.read_bytes()


def test_mac_licenses_preserve_bundled_python_notices(tmp_path: Path) -> None:
    licenses = tmp_path / "Contents/Resources/Licenses"
    licenses.mkdir(parents=True)
    python_notice = licenses / "LICENSE.zlib-ng.txt"
    python_notice.write_text("Bundled runtime notice")

    subprocess.run(["bash", SCRIPTS / "install-licenses.sh", "mac", licenses], check=True)

    assert python_notice.read_text() == "Bundled runtime notice"
    assert (licenses / "Turbobook.txt").read_bytes() == (ROOT / "LICENSE").read_bytes()
    apache = ROOT / "desktop/vendor/gpui-base/LICENSE-APACHE"
    assert (licenses / "LICENSE-APACHE.txt").read_bytes() == apache.read_bytes()
    credits = (licenses / "THIRD-PARTY.txt").read_text()
    for project in ("modalkit", "gpui-base", "gpui-pre-macos", "similar"):
        assert project in credits


@pytest.mark.parametrize(
    ("helper", "expected_error"),
    [
        (b"signed\x00cli", ""),
        (b"different\x00cli", "archived Mac CLI differs from the signed app helper"),
        (None, "filename not matched"),
    ],
)
def test_staged_mac_cli_must_match_app_helper(
    tmp_path: Path, helper: bytes | None, expected_error: str
) -> None:
    binary = tmp_path / "helper"
    binary.write_bytes(b"signed\x00cli")
    archive = tmp_path / "turbobook-v0.3.0-beta.1-darwin-arm64.tar.gz"
    subprocess.run([SCRIPTS / "package-cli.sh", binary, archive], check=True)

    app = tmp_path / "Turbobook.app.zip"
    with ZipFile(app, "w") as packaged:
        packaged.writestr("Turbobook.app/Contents/MacOS/Turbobook", b"desktop")
        if helper is not None:
            packaged.writestr("Turbobook.app/Contents/Helpers/turbobook", helper)

    result = subprocess.run(
        [SCRIPTS / "verify-mac-cli.sh", app, archive], text=True, capture_output=True
    )
    if expected_error:
        assert result.returncode != 0
        assert expected_error in result.stderr
    else:
        assert result.returncode == 0, result.stderr


@pytest.mark.skipif(sys.platform != "darwin", reason="requires macOS code signing and ditto")
def test_extracted_adhoc_app_passes_dry_run_but_fails_release(tmp_path: Path) -> None:
    app = tmp_path / "Turbobook.app"
    contents = app / "Contents"
    desktop_bin = contents / "MacOS" / "Turbobook"
    helper = contents / "Helpers" / "turbobook"
    desktop_bin.parent.mkdir(parents=True)
    helper.parent.mkdir()
    shutil.copy("/usr/bin/true", desktop_bin)
    shutil.copy("/usr/bin/true", helper)
    shutil.copy2(ROOT / "desktop" / "Info.plist", contents / "Info.plist")

    subprocess.run(
        [SCRIPTS / "sign-mac-app.sh", app],
        env={**os.environ, "CODESIGN_IDENTITY": "-", "CODESIGN_KEYCHAIN": ""},
        check=True,
    )
    archive = tmp_path / "Turbobook.app.zip"
    subprocess.run(
        ["ditto", "-c", "-k", "--sequesterRsrc", "--keepParent", app, archive],
        check=True,
    )
    verify = SCRIPTS / "verify-mac-archive.sh"
    subprocess.run([verify, archive], check=True)
    cli_package = "turbobook-v0.3.0-beta.1-darwin-arm64"
    rehearsal = tmp_path / "rehearsal" / f"{cli_package}.tar.gz"
    subprocess.run([SCRIPTS / "package-cli.sh", helper, rehearsal], check=True)
    subprocess.run([SCRIPTS / "verify-mac-cli.sh", archive, rehearsal], check=True)
    subprocess.run(["tar", "-xzf", rehearsal, "-C", rehearsal.parent], check=True)
    subprocess.run(
        ["codesign", "--verify", "--strict", rehearsal.parent / cli_package / "turbobook"],
        check=True,
    )

    release = subprocess.run(
        [verify, archive, "A123456789"], text=True, capture_output=True
    )
    assert release.returncode != 0
    assert "failed to satisfy specified code requirement" in release.stderr

    cli_archive = tmp_path / f"{cli_package}.tar.gz"
    smoke = subprocess.run(
        [
            SCRIPTS / "test-mac-release.sh",
            archive,
            "A123456789",
            "0.3.0-beta.1",
            "0.3.0",
            cli_archive,
        ],
        text=True,
        capture_output=True,
    )
    assert smoke.returncode != 0
    assert "failed to satisfy specified code requirement" in smoke.stderr
    assert not cli_archive.exists()
