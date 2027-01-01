#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: scripts/bundle-mac.sh

Build and sign Turbobook.app with its bundled Contents/Helpers/turbobook CLI.

Environment variables:
  OUTPUT_DIR         Output directory for Turbobook.app (default: desktop/target/bundle)
  CODESIGN_IDENTITY  Signing identity for codesign (default: "-" for ad-hoc signing)
  CODESIGN_KEYCHAIN  Optional keychain path passed to codesign --keychain
  RUST_TARGET        Optional Rust target triple (e.g. aarch64-apple-darwin)
  APP_VERSION        Optional marketing version written to CFBundleShortVersionString
  APP_BUILD_VERSION  Optional build number written to CFBundleVersion
EOF
}

if [[ $# -gt 0 ]]; then
    case "$1" in
        -h|--help)
            usage
            exit 0
            ;;
        *)
            printf 'error: unknown argument: %s\n' "$1" >&2
            usage >&2
            exit 1
            ;;
    esac
fi

script_dir="$(cd "$(dirname "$0")" && pwd -P)"
repo_root="$(cd "$script_dir/.." && pwd -P)"

if [[ -n "${OUTPUT_DIR:-}" ]]; then
    case "$OUTPUT_DIR" in
        /*) out="$OUTPUT_DIR" ;;
        *) out="$PWD/$OUTPUT_DIR" ;;
    esac
else
    out="$repo_root/desktop/target/bundle"
fi

rust_target="${RUST_TARGET:-}"
app_version="${APP_VERSION:-}"
app_build_version="${APP_BUILD_VERSION:-}"

cd "$repo_root"

desktop_version="$(sed -n 's/^version = "\([^"]*\)".*/\1/p' desktop/Cargo.toml | head -n 1)"
if [[ ! "$desktop_version" =~ ^([0-9]+\.[0-9]+\.[0-9]+)(-([0-9A-Za-z.-]+))?$ ]]; then
    printf 'error: unsupported desktop/Cargo.toml version: %s\n' "$desktop_version" >&2
    exit 1
fi
desktop_core="${BASH_REMATCH[1]}"
desktop_prerelease="${BASH_REMATCH[3]:-}"

cli_args=(build --locked --release --bin turbobook)
desktop_args=(build --locked --release --manifest-path desktop/Cargo.toml --target-dir desktop/target)
if [[ -n "$rust_target" ]]; then
    cli_args+=(--target "$rust_target")
    desktop_args+=(--target "$rust_target")
    cli_bin="target/$rust_target/release/turbobook"
    desktop_bin="desktop/target/$rust_target/release/turbobook-mac"
else
    cli_bin="target/release/turbobook"
    desktop_bin="desktop/target/release/turbobook-mac"
fi

cargo "${cli_args[@]}"
cargo "${desktop_args[@]}"

mkdir -p "$out"
out_abs="$(cd "$out" && pwd -P)"
bundle="$out_abs/Turbobook.app"
stage="$(mktemp -d "$out_abs/.bundle.XXXXXX")"
trap 'rm -rf "$stage"' EXIT

contents="$stage/Turbobook.app/Contents"
mkdir -p "$contents/MacOS" "$contents/Helpers" "$contents/Resources"
install -m 755 "$cli_bin" "$contents/Helpers/turbobook"
install -m 755 "$desktop_bin" "$contents/MacOS/Turbobook"
install -m 644 desktop/Info.plist "$contents/Info.plist"
install -m 644 examples/{demo,checkpoints}.tb "$contents/Resources/"
"$script_dir/install-licenses.sh" mac "$contents/Resources/Licenses"
"$script_dir/build-mac-icon.sh" "$repo_root/desktop/store/Icon.svg" "$contents/Resources/AppIcon.icns"
plutil -replace CFBundleIconFile -string AppIcon "$contents/Info.plist"

if [[ -n "$app_version" ]]; then
    clean_version="${app_version#v}"
    if [[ ! "$clean_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
        printf 'error: invalid APP_VERSION: %s\n' "$app_version" >&2
        exit 1
    fi
    if [[ "$clean_version" != "$desktop_core" ]]; then
        printf 'error: APP_VERSION (%s) does not match desktop/Cargo.toml core version (%s)\n' \
            "$clean_version" "$desktop_core" >&2
        exit 1
    fi
    plutil -replace CFBundleShortVersionString -string "$clean_version" "$contents/Info.plist"
else
    plist_short_version="$(plutil -extract CFBundleShortVersionString raw -o - "$contents/Info.plist")"
    if [[ "$plist_short_version" != "$desktop_core" ]]; then
        printf 'error: desktop/Info.plist CFBundleShortVersionString (%s) does not match desktop/Cargo.toml core version (%s)\n' \
            "$plist_short_version" "$desktop_core" >&2
        exit 1
    fi
fi

if [[ -n "$app_build_version" ]]; then
    if [[ ! "$app_build_version" =~ ^[0-9]+(\.[0-9]+){0,2}$ ]]; then
        printf 'error: invalid APP_BUILD_VERSION: %s\n' "$app_build_version" >&2
        exit 1
    fi
    plutil -replace CFBundleVersion -string "$app_build_version" "$contents/Info.plist"
else
    plist_build_version="$(plutil -extract CFBundleVersion raw -o - "$contents/Info.plist")"
    if [[ ! "$plist_build_version" =~ ^[0-9]+(\.[0-9]+){0,2}$ ]]; then
        printf 'error: invalid desktop/Info.plist CFBundleVersion: %s\n' "$plist_build_version" >&2
        exit 1
    fi
    if [[ "$plist_build_version" =~ ^[0-9]+$ && "$desktop_prerelease" =~ \.([0-9]+)$ ]]; then
        prerelease_num="${BASH_REMATCH[1]}"
        if [[ "$plist_build_version" != "$prerelease_num" ]]; then
            plutil -replace CFBundleVersion -string "${plist_build_version}.${prerelease_num}" "$contents/Info.plist"
        fi
    fi
fi
plutil -lint "$contents/Info.plist" >/dev/null

"$script_dir/sign-mac-app.sh" "$stage/Turbobook.app"

if [[ -e "$bundle" ]]; then
    mv "$bundle" "$stage/previous.app"
fi
mv "$stage/Turbobook.app" "$bundle"
printf '%s\n' "$bundle"
