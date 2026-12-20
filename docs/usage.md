# Using samply-tools

Both binaries take a profile written by [samply] (or an imported `perf.data`)
and read it the same way. The engine sniffs the file's magic bytes, so the
extension is a hint only: samply 0.13.1 writes JSON even into a `.jslb.gz` name.

[samply]: https://github.com/mstange/samply

## samply-q

```console
$ samply-q [GLOBAL OPTIONS] <COMMAND> [OPTIONS] <PROFILE>
```

| command | what it answers |
|---|---|
| `top` (alias `t`) | the hottest frames, `--sort total\|self-time\|samples\|name`, `-n N` |
| `stat` | sums grouped by `--group-by symbol\|dso\|thread\|process\|category` |
| `tree` | expand a call tree from the frames `--match` selects, `--direction callees\|callers`, `--depth N` |
| `attr` | attribute time to one frame's callers or callees; `--where` restricts the samples, `--sum` prints one total |
| `diff` | compare two profiles, `--by <group>`, `--threshold PCT`, `--by-delta`, `--fail-on-regression` |
| `fold` | folded stacks (`a;b;c weight`), for inferno or speedscope |

Global flags: `-f/--format table|tsv|csv|json`, `--symbols auto|sidecar|server|none`,
`-o/--output FILE`, `--color auto|always|never`, `--no-header`, `-q/--quiet`
(repeatable), `-v/--verbose`.

Only the table is ever colored: `tsv`, `csv` and `json` stay plain so a
pipeline can rely on them. `auto` (the default) colors when standard output is
a terminal, `NO_COLOR` is unset and `TERM` is not `dumb`; `always` and `never`
override that.

Every command that takes `--match` accepts a filter (see
[`filters.md`](filters.md)). A profile named `-weird.jslb` goes after `--`.

### Exit codes

| code | meaning |
|---|---|
| `0` | the query ran |
| `1` | `--fail-on-regression` found a row that grew past `--regression-threshold` |
| `2` | a bad command line, an unreadable profile, or an unimplemented piece |

The regression gate judges every matched row; `--threshold` only trims what the
report shows. `samply-tui` exits `0` when the terminal ran and `2` for anything
that stopped it.

### Output

The table puts the name last, where the eye lands; TSV and CSV put it first,
where `cut -f1` lands. Machine formats carry the unit once, in the header
(`self_ms`, `total_ms`) or in the envelope:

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

Shares are fractions in JSON and percentages in the table. A grouped `total` is
inclusive: it counts a sample once per group it passes through, so with
`--group-by dso` the column can sum past the run's total, exactly as
`perf report` prints it.

## samply-tui

```console
$ samply-tui load run.jslb.gz          # open an existing profile
$ samply-tui record -- ./app --bench   # record a command, then open it
$ samply-tui attach <pid> -s 10s       # record a running process for a window
```

`record` and `attach` need the `samply` binary on `PATH` and enough
`perf_event_paranoid` headroom for samply to open its events; `--user-only` is
refused because samply has no such flag yet.

| key | what it does |
|---|---|
| `j` / `k`, PgUp/PgDn, Home/End | move |
| `s` | cycle the sort |
| `a` | cycle the grouping |
| `t` | rows / caller tree |
| `f` | flame bars |
| `d` | details line |
| `/` | edit a filter (`Enter` applies, `Esc` cancels) |
| `Enter` | zoom into the selected line |
| `Esc` | pop one zoom, or quit at the top |
| `r` | reset filter and history |
| `q` | quit |

The views share one query and one filter history; each keeps its own cursor.
Zooming picks the field of the current grouping, so a dso row zooms by dso.
