#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
    printf 'Usage: %s ICON_SVG OUTPUT_ICNS\n' "$0" >&2
    exit 2
fi

svg="$1"
output="$2"
test -f "$svg"

stage="$(mktemp -d "${TMPDIR:-/tmp}/turbobook-icon.XXXXXX")"
trap 'rm -rf "$stage"' EXIT

iconset="$stage/AppIcon.iconset"
mkdir -p "$iconset"

if command -v rsvg-convert >/dev/null 2>&1; then
    for size in 16 32 128 256 512; do
        for scale in 1 2; do
            suffix=""
            [[ "$scale" = 1 ]] || suffix="@2x"
            rsvg-convert -w "$((size * scale))" "$svg" \
                -o "$iconset/icon_${size}x${size}${suffix}.png"
        done
    done
elif command -v qlmanage >/dev/null 2>&1 && command -v sips >/dev/null 2>&1; then
    qlmanage -t -s 1024 -o "$stage" "$svg" >/dev/null 2>&1
    rendered="$stage/$(basename "$svg").png"
    test -s "$rendered"
    for size in 16 32 128 256 512; do
        for scale in 1 2; do
            suffix=""
            [[ "$scale" = 1 ]] || suffix="@2x"
            px="$((size * scale))"
            sips -z "$px" "$px" "$rendered" \
                --out "$iconset/icon_${size}x${size}${suffix}.png" >/dev/null
        done
    done
else
    printf 'error: rsvg-convert (or macOS qlmanage + sips) is required to build %s\n' "$output" >&2
    exit 1
fi

mkdir -p "$(dirname "$output")"
iconutil -c icns "$iconset" -o "$output"
