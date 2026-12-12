#!/bin/sh
set -eu

DEFAULT_REPO="fntune/turbobook"
TMP_DIR=""
TMP_BIN=""

usage() {
    cat <<EOF
Usage: install.sh [OPTIONS]

Install the turbobook CLI from GitHub Releases with SHA-256 verification.

Options:
  -v, --version VERSION  Release tag to install (default: latest; env: TURBOBOOK_VERSION)
  -d, --dir DIR          Installation directory (default: \$HOME/.local/bin; env: TURBOBOOK_INSTALL_DIR)
  -r, --repo OWNER/REPO  GitHub repository (default: ${DEFAULT_REPO}; env: TURBOBOOK_REPO)
  -h, --help             Show this help message and exit

Environment:
  TURBOBOOK_REPO         Override GitHub repository (default: ${DEFAULT_REPO})
  TURBOBOOK_VERSION      Override release tag (default: latest)
  TURBOBOOK_INSTALL_DIR  Override install directory (default: \$HOME/.local/bin)
  TURBOBOOK_DOWNLOAD_URL Override base URL containing release archives and checksums.txt
  GITHUB_TOKEN           Optional token for GitHub API requests when resolving latest
EOF
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

cleanup() {
    if [ -n "$TMP_BIN" ] && [ -e "$TMP_BIN" ]; then
        rm -f "$TMP_BIN"
    fi
    if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
        rm -rf "$TMP_DIR"
    fi
}

on_signal() {
    cleanup
    exit 130
}

detect_os() {
    raw_os="$(uname -s)"
    case "$raw_os" in
        Darwin)
            printf '%s\n' "darwin"
            ;;
        Linux)
            printf '%s\n' "linux"
            ;;
        *)
            die "Unsupported operating system '${raw_os}'. Prebuilt turbobook CLI releases support macOS (arm64) and Linux (x86_64, arm64)."
            ;;
    esac
}

detect_arch() {
    os="$1"
    raw_arch="$(uname -m)"
    case "$raw_arch" in
        arm64|aarch64)
            printf '%s\n' "arm64"
            ;;
        x86_64|amd64)
            if [ "$os" = "darwin" ]; then
                # Handle Rosetta 2 shells running on Apple Silicon hardware.
                if command -v sysctl >/dev/null 2>&1 && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || printf '0')" = "1" ]; then
                    printf '%s\n' "arm64"
                    return 0
                fi
                die "Unsupported target 'darwin-x86_64'. Prebuilt macOS releases are provided for Apple Silicon (darwin-arm64) only; build from source with 'cargo install --locked --git https://github.com/${REPO}'."
            fi
            printf '%s\n' "x86_64"
            ;;
        *)
            die "Unsupported architecture '${raw_arch}'. Prebuilt turbobook CLI releases support arm64 (macOS/Linux) and x86_64 (Linux)."
            ;;
    esac
}

detect_downloader() {
    if command -v curl >/dev/null 2>&1; then
        printf '%s\n' "curl"
    elif command -v wget >/dev/null 2>&1; then
        printf '%s\n' "wget"
    else
        die "Neither 'curl' nor 'wget' is available. Install one of them and try again."
    fi
}

download_file() {
    url="$1"
    dest="$2"
    if [ "$DOWNLOADER" = "curl" ]; then
        curl -fsSL --retry 3 --retry-delay 1 -o "$dest" "$url" \
            || die "Failed to download ${url}"
    else
        wget -qO "$dest" "$url" \
            || die "Failed to download ${url}"
    fi
}

resolve_latest_tag() {
    latest_url="https://github.com/${REPO}/releases/latest"
    resolved=""

    if [ "$DOWNLOADER" = "curl" ]; then
        effective_url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$latest_url" 2>/dev/null || true)"
        case "$effective_url" in
            */releases/tag/*)
                resolved="${effective_url##*/releases/tag/}"
                resolved="${resolved%%\?*}"
                resolved="${resolved%%\#*}"
                resolved="${resolved%/}"
                ;;
        esac
    fi

    if [ -z "$resolved" ]; then
        api_url="https://api.github.com/repos/${REPO}/releases/latest"
        api_json="${TMP_DIR}/latest.json"
        if [ "$DOWNLOADER" = "curl" ]; then
            if [ -n "${GITHUB_TOKEN:-}" ]; then
                curl -fsSL \
                    -H "Accept: application/vnd.github+json" \
                    -H "Authorization: Bearer ${GITHUB_TOKEN}" \
                    -o "$api_json" "$api_url" 2>/dev/null || true
            else
                curl -fsSL \
                    -H "Accept: application/vnd.github+json" \
                    -o "$api_json" "$api_url" 2>/dev/null || true
            fi
        else
            if [ -n "${GITHUB_TOKEN:-}" ]; then
                wget -qO "$api_json" \
                    --header="Accept: application/vnd.github+json" \
                    --header="Authorization: Bearer ${GITHUB_TOKEN}" \
                    "$api_url" 2>/dev/null || true
            else
                wget -qO "$api_json" \
                    --header="Accept: application/vnd.github+json" \
                    "$api_url" 2>/dev/null || true
            fi
        fi

        if [ -f "$api_json" ]; then
            resolved="$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$api_json" | head -n 1)"
        fi
    fi

    if [ -z "$resolved" ]; then
        die "Could not resolve the latest release tag for '${REPO}'. Pass --version <tag> explicitly."
    fi

    printf '%s\n' "$resolved"
}

compute_sha256() {
    target_file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$target_file" | awk '{print $1}' | tr '[:upper:]' '[:lower:]'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$target_file" | awk '{print $1}' | tr '[:upper:]' '[:lower:]'
    else
        die "Neither 'sha256sum' nor 'shasum' is available; refusing to install without SHA-256 verification."
    fi
}

verify_checksum() {
    archive_path="$1"
    archive_name="$2"
    checksums_file="$3"

    expected="$(awk -v target="$archive_name" '$2 == target || $2 == "*" target { print $1; exit }' "$checksums_file" | tr '[:upper:]' '[:lower:]')"
    if [ -z "$expected" ]; then
        die "No checksum entry found for '${archive_name}' in checksums.txt."
    fi
    case "$expected" in
        *[!0-9a-f]*)
            die "Invalid SHA-256 checksum format for '${archive_name}' in checksums.txt."
            ;;
    esac
    if [ "${#expected}" -ne 64 ]; then
        die "Invalid SHA-256 checksum length for '${archive_name}' in checksums.txt."
    fi

    actual="$(compute_sha256 "$archive_path")"
    if [ "$actual" != "$expected" ]; then
        printf 'error: SHA-256 checksum mismatch for %s\n' "$archive_name" >&2
        printf '  expected: %s\n' "$expected" >&2
        printf '  actual:   %s\n' "$actual" >&2
        exit 1
    fi
}

validate_tag() {
    tag_val="$1"
    case "$tag_val" in
        ""|*/*|*\\*|*..*|*[[:space:]]*)
            die "Invalid version tag '${tag_val}'."
            ;;
    esac
}

validate_repo() {
    repo_val="$1"
    case "$repo_val" in
        */*/*|/*|*/|""|*..*|*[[:space:]]*)
            die "Invalid GitHub repository '${repo_val}' (expected OWNER/REPO)."
            ;;
        */*)
            ;;
        *)
            die "Invalid GitHub repository '${repo_val}' (expected OWNER/REPO)."
            ;;
    esac
}

normalize_dir() {
    dir_val="$1"
    while [ "$dir_val" != "/" ]; do
        case "$dir_val" in
            */) dir_val="${dir_val%/}" ;;
            *) break ;;
        esac
    done
    printf '%s\n' "$dir_val"
}

main() {
    REPO="${TURBOBOOK_REPO:-$DEFAULT_REPO}"
    VERSION="${TURBOBOOK_VERSION:-latest}"
    INSTALL_DIR="${TURBOBOOK_INSTALL_DIR:-}"
    DOWNLOAD_URL="${TURBOBOOK_DOWNLOAD_URL:-}"

    while [ $# -gt 0 ]; do
        case "$1" in
            -v|--version)
                [ $# -ge 2 ] || die "Option '$1' requires a value."
                [ -n "$2" ] || die "Option '$1' requires a non-empty value."
                VERSION="$2"
                shift 2
                ;;
            --version=*)
                VERSION="${1#*=}"
                [ -n "$VERSION" ] || die "Option '--version' requires a non-empty value."
                shift
                ;;
            -d|--dir)
                [ $# -ge 2 ] || die "Option '$1' requires a value."
                [ -n "$2" ] || die "Option '$1' requires a non-empty value."
                INSTALL_DIR="$2"
                shift 2
                ;;
            --dir=*)
                INSTALL_DIR="${1#*=}"
                [ -n "$INSTALL_DIR" ] || die "Option '--dir' requires a non-empty value."
                shift
                ;;
            -r|--repo)
                [ $# -ge 2 ] || die "Option '$1' requires a value."
                [ -n "$2" ] || die "Option '$1' requires a non-empty value."
                REPO="$2"
                shift 2
                ;;
            --repo=*)
                REPO="${1#*=}"
                [ -n "$REPO" ] || die "Option '--repo' requires a non-empty value."
                shift
                ;;
            -h|--help)
                usage
                exit 0
                ;;
            *)
                die "Unknown option '$1'. Run with --help for usage."
                ;;
        esac
    done

    if [ -z "$INSTALL_DIR" ]; then
        [ -n "${HOME:-}" ] || die "HOME is not set; pass --dir DIR or set TURBOBOOK_INSTALL_DIR."
        INSTALL_DIR="${HOME}/.local/bin"
    fi
    INSTALL_DIR="$(normalize_dir "$INSTALL_DIR")"
    validate_repo "$REPO"

    if ! command -v tar >/dev/null 2>&1; then
        die "'tar' is required to extract the release archive."
    fi

    OS="$(detect_os)"
    ARCH="$(detect_arch "$OS")"
    DOWNLOADER="$(detect_downloader)"

    trap cleanup EXIT
    trap on_signal HUP INT TERM

    tmp_base="${TMPDIR:-/tmp}"
    tmp_base="$(normalize_dir "$tmp_base")"
    TMP_DIR="$(mktemp -d "${tmp_base}/turbobook-install.XXXXXX")"

    if [ "$VERSION" = "latest" ]; then
        if [ -n "$DOWNLOAD_URL" ]; then
            die "Pass --version <tag> explicitly when using TURBOBOOK_DOWNLOAD_URL."
        fi
        VERSION="$(resolve_latest_tag)"
    else
        case "$VERSION" in
            v*) ;;
            *) VERSION="v${VERSION}" ;;
        esac
    fi
    validate_tag "$VERSION"

    archive_stem="turbobook-${VERSION}-${OS}-${ARCH}"
    archive_name="${archive_stem}.tar.gz"

    if [ -n "$DOWNLOAD_URL" ]; then
        base_url="${DOWNLOAD_URL%/}"
    else
        base_url="https://github.com/${REPO}/releases/download/${VERSION}"
    fi

    archive_path="${TMP_DIR}/${archive_name}"
    checksums_path="${TMP_DIR}/checksums.txt"

    printf 'Downloading %s (%s)...\n' "$archive_name" "$VERSION"
    download_file "${base_url}/${archive_name}" "$archive_path"
    download_file "${base_url}/checksums.txt" "$checksums_path"

    printf 'Verifying SHA-256 checksum...\n'
    verify_checksum "$archive_path" "$archive_name" "$checksums_path"

    extract_dir="${TMP_DIR}/extract"
    mkdir -p "$extract_dir"
    tar -xzf "$archive_path" -C "$extract_dir"

    src_bin=""
    if [ -f "${extract_dir}/${archive_stem}/turbobook" ]; then
        src_bin="${extract_dir}/${archive_stem}/turbobook"
    elif [ -f "${extract_dir}/turbobook" ]; then
        src_bin="${extract_dir}/turbobook"
    else
        src_bin="$(find "$extract_dir" -maxdepth 2 -type f -name turbobook | head -n 1 || true)"
    fi

    if [ -z "$src_bin" ] || [ ! -f "$src_bin" ]; then
        die "Release archive '${archive_name}' did not contain a 'turbobook' binary."
    fi

    mkdir -p "$INSTALL_DIR"
    TMP_BIN="$(mktemp "${INSTALL_DIR}/.turbobook.tmp.XXXXXX")"
    cp "$src_bin" "$TMP_BIN"
    chmod 755 "$TMP_BIN"
    mv -f "$TMP_BIN" "${INSTALL_DIR}/turbobook"
    TMP_BIN=""

    printf 'Installed turbobook %s to %s/turbobook\n' "$VERSION" "$INSTALL_DIR"

    case ":${PATH:-}:" in
        *":${INSTALL_DIR}:"*)
            ;;
        *)
            printf '\nNote: %s is not in your PATH.\n' "$INSTALL_DIR"
            printf 'Add it to your shell profile:\n'
            printf '  export PATH="%s:$%s"\n' "$INSTALL_DIR" "PATH"
            ;;
    esac
    printf '\nOpen or create a notebook: turbobook analysis.tb\n'
}

main "$@"
