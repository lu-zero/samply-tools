//! Fold a profile and print its hottest rows.
//!
//! ```console
//! $ cargo run -p samply-profile --example quickstart -- run.jslb.gz
//! ```

use std::env;

use samply_profile::symbols::{self, SymbolMode};
use samply_profile::{Query, SortKey, Source, query};

fn main() -> Result<(), samply_profile::Error> {
    let Some(path) = env::args_os().nth(1) else {
        eprintln!("usage: quickstart <profile>");
        return Ok(());
    };
    let source = Source::open(path)?;
    let symbols = symbols::attach(&source, SymbolMode::None)?;
    let query = Query {
        sort: SortKey::SelfTime,
        limit: Some(10),
        ..Query::default()
    };
    for row in query::rows(source.profile(), &symbols, &query)? {
        println!("{:>10.1}  {}", row.self_weight.get(), row.name);
    }
    Ok(())
}
