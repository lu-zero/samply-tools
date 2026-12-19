# Design

Two front ends, one engine: `samply-profile` reads a profile and answers the
questions both binaries ask, so "self time" or "group by dso" cannot mean two
things. The engine owns the data model (`Profile`, `Row`, `Tree`, `DiffRow`) and
the vocabulary (`GroupBy`, `SortKey`, `Direction`, `SymbolMode`, `Percent`);
the binaries own argument parsing, formatting and the terminal.

## Decisions

- **Arguments** are parsed with [winnow-args]; a `ValueEnum` is the single
  definition of a choice, so `--group-by dso` in the shell and `GroupBy::Dso`
  in the engine cannot drift. The filter expression stays a string at
  argument-parse time and is parsed by its own grammar in the engine.
- **Input** is whatever samply produces: `.jslb`, `.jslb.gz`, `.json`,
  `.json.gz`, the older per-thread-table layout, and `perf.data`. The extension
  is a hint; the magic decides, because samply 0.13.1 writes JSON even to a
  `.jslb.gz` name.
- **Weights** are scaled where samply expects it: a live recording writes
  `weightType: "samples"` and an interval in milliseconds, so one sample is
  `interval` ms and the unit is time. Only a profile whose threads all agree on
  a samples-like weight type is scaled; a mix is refused rather than added
  together. A `perf.data` period is an event count, so its unit comes from the
  event's name (`cycles`, `instructions`, otherwise events).
- **`--self`** counts each sample only at its innermost frame, so a row's total
  equals its self. `--sort self` merely orders ordinary inclusive totals by
  their self column; they are different questions.
- **A group counts a sample once**, even in a recursive stack: a function is
  one row, not one per call.
- **JSLB load is ~3× faster than JSON** on a 300k-sample profile (29 ms vs
  81 ms) at ~14% more bytes, which gzip mostly takes back.
- **Symbols** are never linked in: they come from a profile's `.syms.json`
  companion or from a running `samply load` server through
  `POST /{token}/symbolicate/v5`. `wholesym` stays out of this tree. `auto`
  reads the profile's own names plus a sidecar if one is there, and never
  starts a process; `--symbols server` starts `samply load --no-open`, reads
  the token from its URL, and kills it when the lookup is done. Server names
  only fill frames that are still placeholders, because module matching by
  name and breakpad id is fuzzier than the sidecar's exact `DebugId` match.
- **No live view**: samply serves a finished file. `attach` records one window
  and opens the file it wrote; it is not a live stream.
- **`perf_event_paranoid`** must be low enough for samply to open its events
  (it samples the kernel unconditionally, so usually ≤ 1, and the ring buffer
  also needs `perf_event_mlock_kb` or an adequate memlock limit); `--user-only`
  is here for the flag upstream does not have yet. The number is reported, not
  worked around.

## Numbers are checked against oracles

The same 300k-sample fixture has been folded by three independent
implementations (the engine, a scratch Rust probe and a Python script), which
agree on Σ self `300000`, Σ total `7497495` and the top frames. A real 2.6 GB
`perf.data` is checked against samply's own import, and the small fixture is
committed in both encodings so JSLB and JSON must agree.

[winnow-args]: https://github.com/lu-zero/winnow-args
