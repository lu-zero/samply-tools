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

The command lines are complete and tested; the engine is a set of holes.

| | |
|---|---|
| `samply-q` / `samply-tui` argument parsing | done, with tests |
| `samply-q` row output (table, tsv, csv, json) | done |
| readers (`JSLB`, `JSON`, `perf.data`) | not written |
| symbol resolution, aggregation, trees, diff | not written |
| the terminal interface | not written |

Every hole returns `Error::Unimplemented`, so nothing produces a wrong number
while it is missing: `samply-q top p.jslb.gz` says what is not implemented yet
and exits non-zero.

## Use

```console
$ samply record --save-only -o run.jslb.gz -- ./app --bench
$ samply-q top --self -n 20 run.jslb.gz
$ samply-q stat --group-by dso run.jslb.gz
$ samply-q tree --match 'name =~ /malloc/' --direction callees --depth 5 run.jslb.gz
$ samply-q diff base.jslb.gz new.jslb.gz --by symbol --threshold 2% --fail-on-regression
$ samply-q fold run.jslb.gz > out.folded && inferno-flamegraph out.folded > flame.svg
$ samply-tui load run.jslb.gz
$ samply-tui record -- ./app --bench
```

## Decisions

- **Arguments** are parsed with [winnow-args]; a `ValueEnum` is the single
  definition of a choice, so `--group-by dso` in the shell and
  `GroupBy::Dso` in the engine cannot drift. The filter expression stays a
  string at argument-parse time and is parsed by its own grammar later.
- **Input** is whatever samply produces: `.jslb`, `.jslb.gz`, `.json`,
  `.json.gz`, plus imported `perf.data`. The extension is a hint; the magic
  decides, because samply 0.13.1 writes JSON even to a `.jslb.gz` name.
- **JSLB load is ~3× faster than JSON** on a 300k-sample profile (29 ms vs
  81 ms) at ~14% more bytes, which gzip mostly takes back.
- **Symbols** are never linked in: they come from a profile's
  `.syms.json` companion or from a running `samply load` server through
  `POST /{token}/symbolicate/v5`. `wholesym` stays out of this tree.
- **No live view**: samply serves a finished file. `attach` re-records windows
  and opens the last one.
- **`perf_event_paranoid`** must be ≤ 1 because samply samples the kernel
  unconditionally; `--user-only` is here for the flag upstream does not have
  yet. The number is reported, not worked around.

[winnow-args]: https://github.com/lu-zero/winnow-args
