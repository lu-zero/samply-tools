#!/usr/bin/env bash
# Re-record the demo casts beside this script.
#
# Each cast shows the command's own --help first, then runs it for real.
# Needs `asciinema` and, for the terminal demo, `expect` (it drives the TUI's
# keys through a pty with fixed delays). Play a cast with
# `asciinema play docs/casts/tui.cast`; render a GIF with `agg` if installed.
set -euo pipefail
cd "$(dirname "$0")/../.."
# Nothing here reads the keyboard (expect drives the TUI), and asciinema
# forwards its stdin to the pty: an open pipe that never ends would hang it.
exec </dev/null
# The demos should show the color: this shell may be dumb, or asking for none.
export TERM=xterm-256color
unset NO_COLOR

cargo build -q
cast=docs/casts
profile=crates/samply-profile/tests/fixtures/out.jslb
q=./target/debug/samply-q

# The help first, a pause to read it, then the demonstrated command.
record() {
    local name=$1 command=$2
    asciinema rec --overwrite --idle-time-limit 2 \
        -c "$command; sleep 1; $command" "$cast/$name.cast"
}

# `record` above cannot show two different commands, so spell each one out.
demo() {
    local name=$1 help=$2 run=$3
    asciinema rec --overwrite --idle-time-limit 2 \
        -c "$help; sleep 2; $run" "$cast/$name.cast"
}

demo top "$q top --help" "$q top -n 5 $profile"
demo stat "$q stat --help" "$q stat --group-by dso $profile"
demo fold "$q fold --help" "$q fold $profile"
demo filter "$q top --help" "$q top --match 'name =~ \\"main\\"' $profile"
asciinema rec --overwrite --idle-time-limit 2 \
    -c "expect -c 'set timeout 10; spawn ./target/debug/samply-tui load --help; expect eof; after 2000; spawn ./target/debug/samply-tui load $profile; after 800; send t; after 800; send f; after 800; send d; after 800; send q; expect eof'" \
    "$cast/tui.cast"
