# samply-profile

The engine under [`samply-q`](https://crates.io/crates/samply-q) and
[`samply-tui`](https://crates.io/crates/samply-tui): read a
[samply](https://github.com/mstange/samply) profile, resolve its symbols, and
fold its samples into rows, call trees, folded stacks or diffs.

- **Input**: `JSLB`, `JSON`, their gzip forms, the older per-thread-table
  layout, and `perf.data`. The magic bytes decide, not the extension.
- **Symbols**: the profile's own names, a `.syms.json` sidecar, or a running
  `samply load` symbol server. `wholesym` is not linked in.
- **Queries**: self and total weights, grouping by symbol/dso/thread/process/
  category, a filter language, call trees in both directions, folded stacks,
  and profile diffs.

## Example

```rust
use samply_profile::symbols::{self, SymbolMode};
use samply_profile::{query, Query, SortKey, Source};

fn main() -> Result<(), samply_profile::Error> {
    let source = Source::open("run.jslb.gz")?;
    let symbols = symbols::attach(&source, SymbolMode::None)?;
    let query = Query { sort: SortKey::SelfTime, limit: Some(10), ..Query::default() };
    for row in query::rows(source.profile(), &symbols, &query)? {
        println!("{:>10.1}  {}", row.self_weight.get(), row.name);
    }
    Ok(())
}
```

A runnable version is in [`examples/quickstart.rs`](examples/quickstart.rs):

```console
$ cargo run -p samply-profile --example quickstart -- run.jslb.gz
```

## The one definition

Self time, total time and the filter language live here and only here: both
front ends call these functions, so a query cannot mean one thing in the shell
and another in the terminal. A group counts a sample once, even in a recursive
stack; a filtered walk stops attributing where the `Query` says.

## Where it sits

Part of [samply-tools](https://github.com/lu-zero/samply-tools):

- [`docs/usage.md`](https://github.com/lu-zero/samply-tools/blob/main/docs/usage.md)
- [`docs/filters.md`](https://github.com/lu-zero/samply-tools/blob/main/docs/filters.md)
- [`docs/design.md`](https://github.com/lu-zero/samply-tools/blob/main/docs/design.md)

## License

MIT or Apache-2.0, at your option.
