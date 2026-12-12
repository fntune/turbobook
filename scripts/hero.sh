#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
root="$PWD"
binary="${TURBOBOOK_BIN:-$root/target/release/turbobook}"
if [[ -z "${TURBOBOOK_BIN:-}" ]]; then
  cargo build --release --locked
fi
binary="$(cd "$(dirname "$binary")" && pwd)/$(basename "$binary")"
test -x "$binary"
python_path="$(python -c 'import sys; sys.stdout.write(sys.executable)')"

sandbox="$(mktemp -d /tmp/turbobook-hero.XXXXXX)"
socket="$sandbox/t"
cols=100
rows=22
tm() { tmux -S "$socket" -f /dev/null "$@"; }
cleanup() {
  tm kill-server 2>/dev/null || true
  rm -rf "$sandbox"
}
trap cleanup EXIT

cp examples/demo.tb "$sandbox/demo.tb"
cd "$sandbox"
export TURBOBOOK_STATE_DIR="$sandbox/state"
tm new-session -d -s hero -x "$cols" -y "$rows" -c "$sandbox" \
  env "HOME=$sandbox" TERM=xterm-256color "$binary" --python "$python_path" demo.tb

for ((attempt = 0; attempt < 50; attempt++)); do
  if "$binary" --notebook demo.tb session status --metadata >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done
"$binary" --notebook demo.tb cell run-all --request-id hero

capture=""
for ((attempt = 0; attempt < 50; attempt++)); do
  capture="$(tm capture-pane -e -p -t hero)"
  if [[ "$capture" == *"max: 90 ms"* && "$capture" == *"(2, [42, 90])"* ]]; then
    break
  fi
  sleep 0.1
done
if [[ "$capture" != *"max: 90 ms"* || "$capture" != *"(2, [42, 90])"* ]]; then
  printf 'The terminal did not show the sample results.\n' >&2
  exit 1
fi

printf '%s\n' "$capture" | python "$root/scripts/ansi2svg.py" - "$root/docs/hero.svg" --cols "$cols" --rows "$rows"
