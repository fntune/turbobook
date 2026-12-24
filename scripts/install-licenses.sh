#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd -P)"
dest="${2:?Set the package license directory}"
case "${1:?Select cli or mac}" in
    cli) license=LICENSE ;;
    mac) license=Turbobook.txt ;;
    *) printf 'Expected cli or mac\n' >&2; exit 2 ;;
esac

mkdir -p "$dest"
install -m 644 "$repo/LICENSE" "$dest/$license"
install -m 644 "$repo/THIRD-PARTY.txt" "$dest/THIRD-PARTY.txt"
install -m 644 "$repo/desktop/vendor/gpui-base/LICENSE-APACHE" "$dest/LICENSE-APACHE.txt"
