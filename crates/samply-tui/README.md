# samply-tui

Browse a [samply](https://github.com/mstange/samply) profile in the terminal:
rows, a caller tree, flame bars and zoom, the way `perf report` taught people to
read a profile.

```console
$ cargo install samply-tui
$ samply-tui load run.jslb.gz
$ samply-tui record -- ./app --bench
$ samply-tui attach <pid> -s 10s
```

`record` and `attach` run the `samply` binary from your `PATH` and then open
what it wrote; the rest is self-contained. There is no live view: samply serves
finished files, so `attach` records one window.

## Keys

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

It reads what [samply](https://github.com/mstange/samply) writes, and needs a
terminal on both stdin and stdout.

Part of [samply-tools](https://github.com/lu-zero/samply-tools); the engine is
[`samply-profile`](https://crates.io/crates/samply-profile).

## License

MIT or Apache-2.0, at your option.
