#!/usr/bin/env bash
set -euo pipefail

fail() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

[[ ( $# == 4 || $# == 5 ) && -n "$2" && -n "$3" && -n "$4" ]] \
    || fail "usage: $0 Turbobook.app.zip developer-team-id cli-version bundle-version [CLI_ARCHIVE.tar.gz]"

script_dir="$(cd "$(dirname "$0")" && pwd -P)"
"$script_dir/verify-mac-archive.sh" "$1" "$2"

# Keep the Unix socket directory short enough for macOS.
work="$(mktemp -d /tmp/turbobook-smoke.XXXXXX)"
app_pid=""
trap '
    if [[ -n "$app_pid" ]]; then
        kill "$app_pid" 2>/dev/null || true
        wait "$app_pid" 2>/dev/null || true
    fi
    rm -rf "$work"
' EXIT

ditto -x -k "$1" "$work"
contents="$work/Turbobook.app/Contents"
helper="$contents/Helpers/turbobook"
sample="$work/demo.tb"
bundle_version="$(plutil -extract CFBundleShortVersionString raw -o - "$contents/Info.plist")"
[[ "$bundle_version" == "$4" ]] \
    || fail "expected Mac bundle version $4, got $bundle_version"

export DO_NOT_TRACK=1
export TURBOBOOK_STATE_DIR="$work/state"
export TURBOBOOK_RUNTIME_DIR="$work/run"
cli_version="$("$helper" --version)"
[[ "$cli_version" == "turbobook $3" ]] \
    || fail "expected bundled helper version turbobook $3, got $cli_version"
printf '%s\n' "$cli_version"

cp "$contents/Resources/demo.tb" "$sample"
"$helper" verify "$sample" | tee "$work/verification.json"
grep -Fq 'p50: 13.0 ms' "$work/verification.json" \
    || fail "the bundled demo did not produce the expected median"

"$contents/MacOS/Turbobook" "$sample" > "$work/app.log" 2>&1 &
app_pid=$!
for _ in {1..30}; do
    kill -0 "$app_pid" 2>/dev/null || break
    # Status only connects. It cannot start the session the app must create.
    if "$helper" --notebook "$sample" session status > "$work/session.json" 2> "$work/session.log"; then
        editor_count="$(plutil -extract data.editor_count raw -expect integer -o - "$work/session.json")"
        if [[ "$editor_count" -gt 0 ]]; then
            printf 'The Mac app opened the sample with %s editor(s).\n' "$editor_count"
            "$helper" --notebook "$sample" session stop --force
            if [[ $# == 5 ]]; then
                "$script_dir/package-cli.sh" "$helper" "$5"
            fi
            exit 0
        fi
    fi
    sleep 1
done
cat "$work/app.log" >&2
if [[ -f "$work/session.log" ]]; then
    cat "$work/session.log" >&2
fi
fail "the Mac app did not open the bundled demo in a live session"
