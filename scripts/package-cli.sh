#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 || "$2" != *.tar.gz ]]; then
    printf 'Usage: %s CLI_BINARY OUTPUT.tar.gz\n' "$0" >&2
    exit 2
fi

repo="$(cd "$(dirname "$0")/.." && pwd -P)"
binary="$1"
archive="$2"
package="$(basename "$archive" .tar.gz)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

mkdir "$work/$package"
install -m 755 "$binary" "$work/$package/turbobook"
bash "$repo/scripts/install-licenses.sh" cli "$work/$package"
install -m 644 "$repo/README.md" "$work/$package"
install -m 644 "$repo/runtime/Dockerfile" "$work/$package/Dockerfile.runtime"
COPYFILE_DISABLE=1 tar -C "$work" -czf "$work/archive.tar.gz" "$package"
if ! tar -xOzf "$work/archive.tar.gz" "$package/turbobook" | cmp -s "$binary" -; then
    printf 'error: the CLI in %s differs from the source binary\n' "$archive" >&2
    exit 1
fi
tar -tzf "$work/archive.tar.gz"
mkdir -p "$(dirname "$archive")"
mv "$work/archive.tar.gz" "$archive"
