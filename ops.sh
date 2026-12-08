#!/usr/bin/env bash
# Usage:
#   ./ops.sh build [debug|release]          build (default: debug)
#   ./ops.sh run [debug|release]            build + run in the terminal (default: debug)
#   ./ops.sh window [debug|release]         build + run the standalone egui window (default: debug)
#   ./ops.sh test [filter]                  cargo test
#   ./ops.sh check                          clippy -D warnings + tests
#   ./ops.sh install                        cargo install into ~/.cargo/bin/ccsm (replaces it)
#   ./ops.sh pack                           release build into .install/bin/ccsm
#   ./ops.sh usage                          show this help
#   ./ops.sh a + b                          chain: run in order, stop at the first failure (e.g. check + install)
set -euo pipefail
# Chain commands with +, run in order, stop at the first failure: ./ops.sh a + b  (or a+b)
if [[ "$*" == *+* ]]; then
  step=()
  run_step() {
    ((${#step[@]})) || return 0
    bash "$0" "${step[@]}" || { echo "Stopped: '${step[*]}' failed." >&2; exit 1; }
    step=()
  }
  for a in "$@"; do
    while [[ "$a" == *+* ]]; do
      [ -n "${a%%+*}" ] && step+=("${a%%+*}")
      run_step
      a="${a#*+}"
    done
    [ -n "$a" ] && step+=("$a")
  done
  run_step
  exit 0
fi
root="$(cd "$(dirname "$0")" && pwd)"
cd "$root"

usage() { sed -n '2,11p' "$0" | sed 's/^# //'; }

# Sets $flags for cargo; exits on a bad profile (not in a subshell, so exit really exits).
set_profile() {
  case "$1" in
    debug) flags=() ;;
    release) flags=(--release) ;;
    *) echo "unknown profile: $1 (use debug or release)" >&2; exit 1 ;;
  esac
}

cmd="${1:-}"
shift || true
case "$cmd" in
  build)
    set_profile "${1:-debug}"
    cargo build "${flags[@]}"
    ;;
  run)
    set_profile "${1:-debug}"
    cargo run "${flags[@]}"
    ;;
  window)
    set_profile "${1:-debug}"
    cargo run "${flags[@]}" --features standalone
    ;;
  test)
    cargo test "$@"
    ;;
  check)
    cargo clippy --all-targets -- -D warnings
    cargo test -q
    ;;
  install)
    cargo install --locked --force --path "$root"
    ;;
  pack)
    cargo install --locked --path "$root" --root "$root/.install"
    echo "installed: $root/.install/bin/ccsm"
    ;;
  usage | "")
    usage
    ;;
  *)
    echo "unknown command: $cmd" >&2
    usage >&2
    exit 1
    ;;
esac
