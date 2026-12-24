#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 || "$2" != *.tar.gz ]]; then
    printf 'Usage: %s Turbobook.app.zip CLI_ARCHIVE.tar.gz\n' "$0" >&2
    exit 2
fi

package="$(basename "$2" .tar.gz)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
unzip -p "$1" Turbobook.app/Contents/Helpers/turbobook > "$work/helper"
if ! tar -xOzf "$2" "$package/turbobook" | cmp -s "$work/helper" -; then
    printf 'error: the archived Mac CLI differs from the signed app helper\n' >&2
    exit 1
fi
