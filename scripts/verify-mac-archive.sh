#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 ]]; then
    printf 'Usage: %s Turbobook.app.zip [developer-team-id]\n' "$0" >&2
    exit 1
fi

team_id="${2:-}"
verify_dir="$(mktemp -d "${TMPDIR:-/tmp}/turbobook-verify.XXXXXX")"
trap 'rm -rf "$verify_dir"' EXIT
ditto -x -k "$1" "$verify_dir"

app_path="$verify_dir/Turbobook.app"
helper="$app_path/Contents/Helpers/turbobook"
test -x "$app_path/Contents/MacOS/Turbobook"
test -x "$helper"
plutil -lint "$app_path/Contents/Info.plist"

codesign_args=(--verify --strict --verbose=2)
if [[ -n "$team_id" ]]; then
    [[ "$team_id" =~ ^[A-Z0-9]{10}$ ]]
    # Apple certificate extension for Developer ID Application.
    requirement='anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists'
    requirement+=" and certificate leaf[subject.OU] = \"$team_id\""
    codesign_args+=(-R "=$requirement")
fi
codesign "${codesign_args[@]}" "$helper"
codesign "${codesign_args[@]}" --deep "$app_path"

if [[ -n "$team_id" ]]; then
    xcrun stapler validate "$app_path"
    assessment="$(spctl --assess --type execute --ignore-cache --no-cache --verbose=4 "$app_path" 2>&1)" \
        || { printf '%s\n' "$assessment" >&2; exit 1; }
    printf '%s\n' "$assessment"
    grep -Fx 'source=Notarized Developer ID' <<< "$assessment"
fi
