# samply-tools

[![CI](https://github.com/lu-zero/samply-tools/actions/workflows/ci.yml/badge.svg)](https://github.com/lu-zero/samply-tools/actions/workflows/ci.yml)

Two front ends over one engine, for the profiles [samply] writes.

| | |
|---|---|
| **`samply-q`** | Scriptable queries: hot frames, grouped sums, call trees, diffs, folded stacks. The replacement for piping a profile through `jaq`. |
| **`samply-tui`** | Interactive browser for the terminal: rows, caller tree, flame bars, zoom, details. The replacement for `perf report`. |
| **`samply-profile`** | The engine both sit on: readers, symbol resolution, stack folding and aggregation. |

Self time, total time and the filter language have exactly one definition, in
`samply-profile`. Two implementations of "self" is the failure mode this
layout exists to prevent.

[samply]: https://github.com/mstange/samply
[asciinema]: https://asciinema.org

## Install

```console
$ cargo install --path crates/samply-q
$ cargo install --path crates/samply-tui
```

Rust 1.88 or newer, plus a C compiler: the `perf.data` reader links zstd.
`samply-tui record` and `attach` run the `samply` binary from your `PATH`;
everything else is self-contained.

## Use

```console
$ samply record --save-only -o run.jslb.gz -- ./app --bench
$ samply-q top --sort self -n 20 run.jslb.gz
$ samply-q stat --group-by dso run.jslb.gz
$ samply-q diff base.jslb.gz new.jslb.gz --threshold 2% --fail-on-regression
$ samply-q fold run.jslb.gz > out.folded && inferno-flamegraph out.folded > flame.svg
$ samply-tui load run.jslb.gz
```

## Status

Everything the command lines advertise is implemented and tested.

| | |
|---|---|
| input | `JSLB`, `JSON`, their gzip forms, pre-shared-table profiles (samply 0.13.1 and older), and `perf.data` |
| queries | rows, totals, filters, folded stacks, diffs, call trees |
| symbols | the profile's own names, a `.syms.json` sidecar, or a `samply load` symbol server |
| `samply-q` | six subcommands, four output formats, three exit codes |
| `samply-tui` | rows, caller tree, flame bars, details, sort/group/filter/zoom |

What is still out of reach:

- A `perf.data` needs callchains (`perf record -g`); empty ones are unwound from
  the user stack on aarch64 only.
- A frame without a name stays `[unknown]` or `lib+0xoffset` unless a sidecar or
  a symbol server names it.
- The terminal has no annotate pane (source or assembly) yet.
- There is no live view: samply serves finished files, so `attach` records one
  window and opens it when the window closes.

## Demos

Recorded terminal sessions live in [`docs/casts`](docs/casts) and replay with
[asciinema]:

```console
$ asciinema play docs/casts/tui.cast
$ asciinema play docs/casts/top.cast
```

[`docs/casts/record.sh`](docs/casts/record.sh) re-records them all.

## Documentation

- [`docs/usage.md`](docs/usage.md) — every command, output format, exit code
  and terminal key.
- [`docs/filters.md`](docs/filters.md) — the filter language, with the one rule
  every query follows.
- [`docs/design.md`](docs/design.md) — why the tree is shaped this way, and the
  decisions behind it.

## License

MIT or Apache-2.0, at your option.
