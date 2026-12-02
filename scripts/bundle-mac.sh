#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
cargo build --locked --release --bin turbobook
cargo build --locked --release --manifest-path desktop/Cargo.toml --target-dir desktop/target
out=desktop/target/bundle
bundle="$out/Turbobook.app"
stage="$(mktemp -d desktop/target/.bundle.XXXXXX)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/Turbobook.app/Contents/MacOS" "$stage/Turbobook.app/Contents/Helpers" "$out"
install -m 755 target/release/turbobook "$stage/Turbobook.app/Contents/Helpers/turbobook"
codesign --force --sign - "$stage/Turbobook.app/Contents/Helpers/turbobook"
install -m 755 desktop/target/release/turbobook-mac "$stage/Turbobook.app/Contents/MacOS/Turbobook"
install -m 644 desktop/Info.plist "$stage/Turbobook.app/Contents/Info.plist"
codesign --force --sign - "$stage/Turbobook.app"
codesign --verify --strict "$stage/Turbobook.app"
if [[ -e "$bundle" ]]; then
    mv "$bundle" "$stage/previous.app"
fi
mv "$stage/Turbobook.app" "$bundle"
printf '%s\n' "$PWD/$bundle"
