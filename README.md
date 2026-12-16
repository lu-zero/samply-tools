# samply-tools

Two front ends over one engine, reading the profiles [samply] writes.

- **`samply-q`** — scriptable extraction: hot frames, grouped sums, call trees,
  diffs, folded stacks. The replacement for piping a profile through `jaq`.
- **`samply-tui`** — interactive browser: call tree, flame graph, annotate. The
  replacement for `perf report`.
- **`samply-profile`** — the engine both sit on: the readers, symbol
  resolution, stack folding and aggregation, and the query vocabulary.

Self time, total time and the filter language have exactly one definition, in
`crates/samply-profile`. Two implementations of "self" is the failure mode this
layout exists to prevent.

[samply]: https://github.com/samply/samply

## Status

The readers and the row folding work end to end; the rest is still holes.

| | |
|---|---|
| argument parsing (both binaries) | done, with tests |
| `JSLB`, gzip and `JSON` readers | done, tested against each other |
| row output (table, tsv, csv, json) | done |
| `rows` / `total` folding, grouping, sorting | done |
| filters, folded stacks, diffs, call trees | done (engine and `samply-q` writers) |
| `perf.data` import | done: callchains plus user-stack unwinding for empty ones (names are `lib+offset`) |
| `.syms.json` and symbol-server resolution | done (`auto` reads a sidecar; `--symbols server` asks a `samply load` server) |
| the terminal interface | browse, sort, filter, group, zoom, caller tree, flame bars, details (no annotate yet) |

Every hole returns `Error::Unimplemented` naming what is missing, so nothing
produces a wrong number while it is absent: `samply-q tree p.jslb.gz` says what
is not implemented yet and exits `2`.

## Use

```console
$ samply record --save-only -o run.jslb.gz -- ./app --bench
$ samply-q top --sort self -n 20 run.jslb.gz
$ samply-q stat --group-by dso run.jslb.gz
$ samply-q tree --match 'name =~ /malloc/' --direction callees --depth 5 run.jslb.gz
$ samply-q diff base.jslb.gz new.jslb.gz --by symbol --threshold 2% \
      --fail-on-regression --regression-threshold 1%
$ samply-q fold run.jslb.gz > out.folded && inferno-flamegraph out.folded > flame.svg
$ samply-tui load run.jslb.gz
$ samply-tui record -- ./app --bench
```

The terminal browser: `j`/`k` move, `s` sorts, `a` groups, `t` toggles the
caller tree, `f` shows the flame bars, `d` toggles a details line, `/` filters,
Enter zooms into the selected line, Esc pops one zoom (or quits at the top),
`r` resets, `q` quits.

`samply-q` exit codes: `0` ran, `1` `--fail-on-regression` found a row that
grew past `--regression-threshold`, `2` a bad command line, an unreadable
profile, or an unimplemented piece. The regression gate judges every matched
row; `--threshold` only trims what the report shows.

Machine formats carry the unit once, in the header (`self_ms`, `total_ms`) or
in the envelope:

```console
$ samply-q stat -f json run.jslb.gz
{
  "unit": "ms",
  "total": 300000.0,
  "rows": [
    { "name": "malloc", "self": 1234.0, "total": 5678.0,
      "self_share": 0.0041, "total_share": 0.0189, "samples": 1234 }
  ]
}
```

Shares are fractions in JSON and percentages in the table. A grouped
`total` is inclusive: it counts a sample once per group it passes through, so
with `--group-by dso` the column can sum past the run's total, exactly as
`perf report` prints it.

## Filters

`--match` (and `--where` on `attr`) keeps only the frames that match:

```
FILTER := atom (("and" | "or") atom)* | "not" FILTER | "(" FILTER ")"
atom   := field op value
field  := name | dso | thread | process | category
op     := == | != | =~ | !~
value  := "quoted text" | /slash quoted/ | bare-word
```

`==` and `!=` compare the whole value; `=~` and `!~` are **case-sensitive
substring** matches, not regular expressions. `not` binds tighter than `and`,
which binds tighter than `or`.

A filter selects frames, and one rule serves every query: non-matching frames
are skipped, self time goes to the innermost matching frame, total time to each
matching group once, a sample with no matching frame contributes nowhere, and
`--self` stops at the innermost match. So `total()` under a filter is the sum
of the kept rows, which can be less than the run's weight.

```console
$ samply-q top --match 'name =~ "malloc" or dso == "libc.so.6"' run.jslb.gz
$ samply-q tree --match 'name == "main"' --direction callers run.jslb.gz
$ samply-q fold --match 'thread == "worker"' run.jslb.gz > worker.folded
```

## Decisions

- **Arguments** are parsed with [winnow-args]; a `ValueEnum` is the single
  definition of a choice, so `--group-by dso` in the shell and
  `GroupBy::Dso` in the engine cannot drift. The filter expression stays a
  string at argument-parse time and is parsed by its own grammar later.
- **Input** is whatever samply produces: `.jslb`, `.jslb.gz`, `.json`,
  `.json.gz`, plus imported `perf.data`. The extension is a hint; the magic
  decides, because samply 0.13.1 writes JSON even to a `.jslb.gz` name. A
  `perf.data` is recognised and refused rather than misread.
- **Weights** are scaled where samply expects it: a live recording writes
  `weightType: "samples"` and an interval in milliseconds, so one sample is
  `interval` ms and the unit is time. Only a profile whose threads all agree on
  a samples-like weight type is scaled; a mix keeps the recorded counts.
- **`--self`** counts each sample only at its innermost frame, so a row's total
  equals its self. `--sort self` merely orders ordinary inclusive totals by
  their self column; they are different questions.
- **JSLB load is ~3× faster than JSON** on a 300k-sample profile (29 ms vs
  81 ms) at ~14% more bytes, which gzip mostly takes back.
- **Symbols** are never linked in: they come from a profile's
  `.syms.json` companion or from a running `samply load` server through
  `POST /{token}/symbolicate/v5`. `wholesym` stays out of this tree. `auto`
  reads the profile's own names plus a sidecar if one is there, and never
  starts a process; `--symbols server` starts `samply load --no-open`, reads
  the token from its URL, and kills it when `Symbols` is dropped. Server
  names only fill frames that are still placeholders, because module
  matching by name and breakpad id is fuzzier than the sidecar's exact
  `DebugId` match. `--verbose` reports the coverage.
- **No live view**: samply serves a finished file. `attach` records one
  window and opens the file it wrote; it is not a live stream.
- **`perf_event_paranoid`** must be ≤ 1 because samply samples the kernel
  unconditionally; `--user-only` is here for the flag upstream does not have
  yet. The number is reported, not worked around.

[winnow-args]: https://github.com/lu-zero/winnow-args
