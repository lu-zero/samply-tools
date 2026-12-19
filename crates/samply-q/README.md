# samply-q

Query a [samply](https://github.com/mstange/samply) profile from the shell:
self and total time, grouped sums, call trees, diffs and folded stacks, without
piping profile JSON through `jaq`.

```console
$ cargo install samply-q
$ samply record --save-only -o run.jslb.gz -- ./app --bench
$ samply-q top --sort self -n 20 run.jslb.gz
$ samply-q stat --group-by dso run.jslb.gz
```

## Commands

| command | what it answers |
|---|---|
| `top` (alias `t`) | the hottest frames, `--sort total\|self-time\|samples\|name`, `-n N` |
| `stat` | sums grouped by `--group-by symbol\|dso\|thread\|process\|category` |
| `tree` | a call tree from the frames `--match` selects, `--direction callees\|callers` |
| `attr` | time attributed to one frame's callers or callees; `--sum` for one total |
| `diff` | two profiles compared, `--by <group>`, `--fail-on-regression` |
| `fold` | folded stacks for inferno or speedscope |

`-f/--format` is `table`, `tsv`, `csv` or `json`; the machine formats name the
unit once (`self_ms`, `total_ms`). `--symbols` is `auto`, `sidecar`, `server` or
`none`.

Exit codes: `0` ran, `1` a regression crossed the threshold, `2` an error.

## Filters

```console
$ samply-q top --match 'name =~ "malloc" or dso == "libc.so.6"' run.jslb.gz
```

`=~` is a case-sensitive substring match, not a regex. The whole language is in
[`docs/filters.md`](https://github.com/lu-zero/samply-tools/blob/main/docs/filters.md).

## Reading

`samply-q` reads `JSLB`, `JSON`, their gzip forms, the older per-thread-table
layout samply 0.13.1 wrote, and `perf.data`. The extension is a hint; the magic
decides.

Part of [samply-tools](https://github.com/lu-zero/samply-tools); the engine is
[`samply-profile`](https://crates.io/crates/samply-profile), and the full
command surface is in
[`docs/usage.md`](https://github.com/lu-zero/samply-tools/blob/main/docs/usage.md).

## License

MIT or Apache-2.0, at your option.
