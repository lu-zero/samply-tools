#!/usr/bin/env bash
# Re-record the demo casts beside this script.
#
# Needs `asciinema` and, for the terminal demo, `expect` (it drives the TUI's
# keys through a pty with fixed delays). Play a cast with
# `asciinema play docs/casts/tui.cast`; render a GIF with `agg` if installed.
set -euo pipefail
cd "$(dirname "$0")/../.."

cargo build -q
cast=docs/casts
profile=crates/samply-profile/tests/fixtures/out.jslb

record() {
    local name=$1 command=$2
    asciinema rec --overwrite --idle-time-limit 1 -c "$command" "$cast/$name.cast"
}

record top "./target/debug/samply-q top -n 5 $profile"
record stat "./target/debug/samply-q stat --group-by dso $profile"
record fold "./target/debug/samply-q fold $profile"
record filter "./target/debug/samply-q top --match 'name =~ \"main\"' $profile"
record tui "expect -c 'set timeout 10; spawn ./target/debug/samply-tui load $profile; after 800; send t; after 800; send f; after 800; send d; after 800; send q; expect eof'"
