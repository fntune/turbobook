#!/usr/bin/env bash
# Re-render docs/hero.svg: run turbobook on examples/demo.tb inside a detached
# tmux session, run every cell, open the last one in vim normal mode, capture
# the pane with its colors and convert it to SVG.
#
# Needs: go, tmux, python3 (with `python` on PATH for the kernel).
# Run from the repository root: scripts/hero.sh
set -euo pipefail

COLS=100
ROWS=22
SOCK=turbobook-hero   # private tmux server, so your own sessions are untouched
SESSION=hero

cd "$(dirname "$0")/.."
go build -o turbobook .

home=$(mktemp -d)        # empty HOME, so the recent-files list stays out of the shot
capture=$(mktemp)
cleanup() {
  tmux -L "$SOCK" kill-session -t "$SESSION" 2>/dev/null || true
  rm -rf "$home" "$capture"
}
trap cleanup EXIT

t() { tmux -L "$SOCK" "$@"; }

t -f /dev/null new-session -d -s "$SESSION" -x "$COLS" -y "$ROWS" \
  "HOME=$home TERM=xterm-256color ./turbobook examples/demo.tb"
sleep 2                  # kernel start-up

for _ in 1 2 3; do
  t send-keys -t "$SESSION" C-j   # Ctrl+J runs the focused cell
  sleep 1
  t send-keys -t "$SESSION" j     # next cell
done
sleep 0.5
t send-keys -t "$SESSION" Enter   # edit the last cell in normal mode
sleep 0.5
t send-keys -t "$SESSION" 3       # 3w: three words forward
t send-keys -t "$SESSION" w
sleep 0.5

t capture-pane -t "$SESSION" -e -p > "$capture"
python3 scripts/ansi2svg.py "$capture" docs/hero.svg --cols "$COLS" --rows "$ROWS"
echo "wrote docs/hero.svg"
