#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 1 ]]; then
    printf 'Usage: %s Turbobook.app\n' "$0" >&2
    exit 1
fi

app_path="$1"
helper="$app_path/Contents/Helpers/turbobook"
identity="${CODESIGN_IDENTITY:--}"

codesign_args=(--force --sign "$identity")
if [[ "$identity" != "-" ]]; then
    codesign_args+=(--options runtime --timestamp)
fi
if [[ -n "${CODESIGN_KEYCHAIN:-}" ]]; then
    codesign_args+=(--keychain "$CODESIGN_KEYCHAIN")
fi

codesign "${codesign_args[@]}" "$helper"
codesign "${codesign_args[@]}" "$app_path"
codesign --verify --strict "$helper"
codesign --verify --deep --strict "$app_path"
