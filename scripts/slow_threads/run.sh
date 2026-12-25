#!/bin/sh
# Runs tests whose threads are slow, to find those that depend on timing.
#
# Usage: scripts/slow_threads/run.sh [workers|test] [cargo nextest run args...]
#
# `workers` delays background threads, `test` the thread of the test itself.
# SLOW_THREADS_US sets the longest delay (default 15000). Delays add up: with much
# longer ones, a test that wakes threads very often runs into its watchdog.
# Linux only.
set -eu

case "${1:-}" in
workers | test) mode=$1 && shift ;;
*) mode=workers ;;
esac

source=$(cd "$(dirname "$0")" && pwd)
build=${CARGO_TARGET_DIR:-$source/../../target}/slow_threads
mkdir -p "$build"
build=$(cd "$build" && pwd)
cc -O2 -Wall -Werror -shared -fPIC -o "$build/slow_threads.so" "$source/slow_threads.c" -ldl

# Only the tests are slow, not cargo.
printf '#!/bin/sh\nLD_PRELOAD="%s" exec "$@"\n' "$build/slow_threads.so" > "$build/runner"
chmod +x "$build/runner"

target=$(rustc -vV | sed -n 's/^host: //p' | tr 'a-z-' 'A-Z_')
export "CARGO_TARGET_${target}_RUNNER=$build/runner"
export SLOW_THREADS="$mode"
exec cargo nextest run "$@"
