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
  APP_VERSION        Optional version string written to the staged Info.plist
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

cd "$repo_root"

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
bash "$script_dir/install-licenses.sh" mac "$contents/Resources/Licenses"

if [[ -n "$app_version" ]]; then
    clean_version="${app_version#v}"
    plutil -replace CFBundleShortVersionString -string "$clean_version" "$contents/Info.plist"
fi

"$script_dir/sign-mac-app.sh" "$stage/Turbobook.app"

if [[ -e "$bundle" ]]; then
    mv "$bundle" "$stage/previous.app"
fi
mv "$stage/Turbobook.app" "$bundle"
printf '%s\n' "$bundle"
