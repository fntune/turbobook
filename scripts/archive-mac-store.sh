#!/usr/bin/env bash
# Create an Apple Silicon archive. Upload is a separate operation.
set -euo pipefail
: "${APPLE_TEAM_ID:?Set the Apple Developer team ID}"
: "${STORE_BUILD_NUMBER:?Set a new positive integer build number}"
[[ "$APPLE_TEAM_ID" =~ ^[A-Z0-9]{10}$ && "$STORE_BUILD_NUMBER" =~ ^[1-9][0-9]*$ ]] || exit 2
cd "$(dirname "$0")/.."
repo="$PWD"
desktop_version="$(sed -n 's/^version = "\([^"]*\)".*/\1/p' desktop/Cargo.toml | head -n 1)"
if [[ ! "$desktop_version" =~ ^([0-9]+\.[0-9]+\.[0-9]+)(-([0-9A-Za-z.-]+))?$ ]]; then
  echo "Unsupported desktop/Cargo.toml version: $desktop_version" >&2
  exit 1
fi
desktop_core="${BASH_REMATCH[1]}"
plist_short_version="$(plutil -extract CFBundleShortVersionString raw -o - desktop/Info.plist)"
if [[ "$plist_short_version" != "$desktop_core" ]]; then
  echo "desktop/Info.plist CFBundleShortVersionString ($plist_short_version) does not match desktop/Cargo.toml core version ($desktop_core)" >&2
  exit 1
fi
out="${OUTPUT_DIR:-$repo/desktop/target/store}"
mkdir -p "$out"
out="$(cd "$out" && pwd -P)"
archive="$out/Turbobook-$STORE_BUILD_NUMBER.xcarchive"
[[ ! -e "$archive" ]] || { echo "Archive already exists at $archive" >&2; exit 1; }
stage="$(mktemp -d "$out/.store.XXXXXXXX")"
trap 'rm -rf "$stage"' EXIT
# The full distribution contains the dependency notices omitted by install-only builds.
release=20260924
source_repo=astral-sh/python-build-standalone
dist="https://github.com/$source_repo/releases/download/$release"
curl --fail --silent --show-error --location --retry 2 \
  "$dist/cpython-3.13.15%2B$release-aarch64-apple-darwin-pgo%2Blto-full.tar.zst" \
  -o "$stage/python.tar.zst"
(
  cd "$stage"
  echo 'aa76e997b7bb159002dd38938e57ce06fc07bf73621131d3d126d459df4e9ac7  python.tar.zst' | shasum -a 256 -c -
  tar -xf python.tar.zst python/install python/licenses python/PYTHON.json
  # This upstream release lists the zlib-ng notice but omitted it from the archive.
  curl --fail --silent --show-error --location --retry 2 \
    "https://raw.githubusercontent.com/$source_repo/ad129d50ec78ef5bde087c41af39c34c7f1d4272/LICENSE.zlib-ng.txt" \
    -o python/licenses/LICENSE.zlib-ng.txt
  echo '6c9f0d975b41afaa34d22f55bb8986ce69e5cb7ad327cb2b28820cd425edf5ee  python/licenses/LICENSE.zlib-ng.txt' | shasum -a 256 -c -
)
python_home="$stage/python/install"
[[ "$("$python_home/bin/python3.13" -I -V)" == "Python 3.13.15" ]] || exit 2
# The Store manifest describes a build with usage reporting disabled.
unset TURBOBOOK_POSTHOG_KEY TURBOBOOK_POSTHOG_HOST
cargo build --locked --release --bin turbobook --features mac-app-store --target-dir target
cargo build --locked --release --manifest-path desktop/Cargo.toml --features mac-app-store --target-dir desktop/target
cp desktop/store/{project.yml,App.entitlements,Helper.entitlements} desktop/Info.plist "$stage"
info="$stage/Info.plist"
plutil -replace CFBundleVersion -string "$STORE_BUILD_NUMBER" "$info"
plutil -replace LSApplicationCategoryType -string public.app-category.developer-tools "$info"
plutil -replace CFBundleIconFile -string AppIcon "$info"
payload="$stage/payload"
assets="$payload/Resources"
runtime="$assets/lib/python3.13"
tools="$payload/Helpers"
mkdir -p "$payload/MacOS" "$tools" "$runtime"
install -m 755 desktop/target/release/turbobook-mac "$payload/MacOS/Turbobook"
install -m 755 target/release/turbobook "$tools/turbobook"
install -m 755 "$python_home/bin/python3.13" "$tools/python3.13"
# Reject links to libraries outside the operating system.
if otool -L "$tools/python3.13" | tail -n +2 | grep -Ev '^[[:space:]]+(/usr/lib/|/System/Library/)' ; then
  echo "Unexpected dependency in standalone Python" >&2
  exit 1
fi
rsync -r --exclude=__pycache__ --exclude='*.pyc' --exclude=site-packages \
  --exclude=lib-dynload --exclude='config-*' --exclude=ensurepip --exclude=idlelib \
  --exclude=tkinter --exclude=turtledemo --exclude=test --exclude=tests \
  "$python_home/lib/python3.13/" "$runtime/"
test -s "$runtime/LICENSE.txt"
cp -R "$stage/python/licenses" "$assets/Licenses"
bash "$repo/scripts/install-licenses.sh" mac "$assets/Licenses"
printf '%s\n' '../Resources/lib/python3.13' > "$assets/python3.13._pth"
ln -s ../Resources/python3.13._pth "$tools/python3.13._pth"
"$tools/python3.13" -IB -c 'import json, sqlite3, ssl, statistics, sys
from pathlib import Path
if list(map(Path, sys.path)) != [Path(sys.argv[1]).resolve()]:
    sys.exit("Python did not isolate the bundled standard library")' "$runtime"
plutil -lint desktop/store/PrivacyInfo.xcprivacy
cp desktop/store/PrivacyInfo.xcprivacy examples/{demo,checkpoints}.tb "$assets"
"$repo/scripts/build-mac-icon.sh" "$repo/desktop/store/Icon.svg" "$assets/AppIcon.icns"
chmod -R a+rX "$payload"
cd "$stage"
xcodegen generate --spec project.yml
xcodebuild -project Turbobook.xcodeproj -scheme Turbobook -configuration Release \
  -destination 'generic/platform=macOS' -derivedDataPath "$stage/DerivedData" \
  -archivePath "$archive" DEVELOPMENT_TEAM="$APPLE_TEAM_ID" archive
"$repo/desktop/store/verify.sh" "$archive"
echo "$archive"
