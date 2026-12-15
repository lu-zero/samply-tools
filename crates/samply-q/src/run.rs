//! Turning a parsed command line into engine calls.
//!
//! Every command is the same three steps: open the profile, ask the engine,
//! write the answer. The engine's holes are the only reason any of them fails
//! today, and each hole says what it is.

use std::cmp::Ordering;
use std::path::Path;

use samply_profile::profile::{Error, Source};
use samply_profile::query::{self, Filter, Query, SortKey};
use samply_profile::symbols::{self, Symbols};

use crate::cli::{Attr, Cli, Command, Diff, Fold, Global, Stat, Top, Tree};
use crate::out::Out;

/// How a query ended, for the exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The query ran and nothing crossed the threshold.
    Ok,
    /// A diff's `--fail-on-regression` found a frame that grew.
    Regressed,
}

/// Run `cli`.
pub fn run(cli: Cli) -> Result<Outcome, Error> {
    let Cli { global, command } = cli;
    match command {
        Command::Top(args) => top(&global, args),
        Command::Stat(args) => stat(&global, args),
        Command::Tree(args) => tree(&global, args),
        Command::Attr(args) => attr(&global, args),
        Command::Diff(args) => diff(&global, args),
        Command::Fold(args) => fold(&global, args),
    }
}

fn top(global: &Global, args: Top) -> Result<Outcome, Error> {
    let query = Query {
        self_time: args.self_time,
        sort: if args.samples {
            SortKey::Samples
        } else if args.self_time {
            SortKey::SelfTime
        } else {
            SortKey::Total
        },
        limit: Some(args.limit),
        filter: filter(args.matcher.as_deref())?,
        ..Query::default()
    };
    show(global, &query);

    let (source, _symbols) = open(global, &args.profile)?;
    let rows = query::rows(source.profile(), &query)?;
    Out::new(global)?.rows(&rows, source.profile())?;
    Ok(Outcome::Ok)
}

fn stat(global: &Global, args: Stat) -> Result<Outcome, Error> {
    let query = Query {
        self_time: args.self_time,
        group_by: args.group_by,
        sort: args.sort,
        filter: filter(args.matcher.as_deref())?,
        ..Query::default()
    };
    show(global, &query);

    let (source, _symbols) = open(global, &args.profile)?;
    let rows = query::rows(source.profile(), &query)?;
    Out::new(global)?.rows(&rows, source.profile())?;
    Ok(Outcome::Ok)
}

fn tree(global: &Global, args: Tree) -> Result<Outcome, Error> {
    let query = Query {
        group_by: args.group_by,
        filter: filter(args.matcher.as_deref())?,
        ..Query::default()
    };
    show(global, &query);

    let (source, _symbols) = open(global, &args.profile)?;
    let tree = query::tree(source.profile(), &query, args.direction, args.depth)?;
    Out::new(global)?.tree(&tree)?;
    Ok(Outcome::Ok)
}

fn attr(global: &Global, args: Attr) -> Result<Outcome, Error> {
    let query = Query {
        self_time: args.self_time,
        group_by: args.group_by,
        filter: filter(args.predicate.as_deref())?,
        ..Query::default()
    };
    show(global, &query);

    let (source, _symbols) = open(global, &args.profile)?;
    let mut out = Out::new(global)?;
    if args.sum {
        let row = query::total(source.profile(), &query)?;
        out.rows(&[row], source.profile())?;
    } else {
        let rows = query::rows(source.profile(), &query)?;
        out.rows(&rows, source.profile())?;
    }
    Ok(Outcome::Ok)
}

fn diff(global: &Global, args: Diff) -> Result<Outcome, Error> {
    let query = Query {
        group_by: args.by,
        filter: filter(args.matcher.as_deref())?,
        ..Query::default()
    };
    show(global, &query);

    let (base, _base_symbols) = open(global, &args.base)?;
    let (new, _new_symbols) = open(global, &args.new)?;
    let mut rows = query::diff(base.profile(), new.profile(), &query, args.threshold.get())?;

    if args.by_delta {
        rows.sort_by(|a, b| {
            b.delta
                .get()
                .abs()
                .partial_cmp(&a.delta.get().abs())
                .unwrap_or(Ordering::Equal)
        });
    }

    Out::new(global)?.diff(&rows, new.profile())?;

    let regressed =
        args.fail_on_regression && rows.iter().any(|row| row.change > args.threshold.get());
    Ok(if regressed {
        Outcome::Regressed
    } else {
        Outcome::Ok
    })
}

fn fold(global: &Global, args: Fold) -> Result<Outcome, Error> {
    let query = Query {
        self_time: args.self_time,
        filter: filter(args.matcher.as_deref())?,
        ..Query::default()
    };
    show(global, &query);

    let (source, _symbols) = open(global, &args.profile)?;
    let text = query::folded(source.profile(), &query)?;
    Out::new(global)?.text(&text)?;
    Ok(Outcome::Ok)
}

/// Open the profile and the symbol source that names its frames.
///
/// The [`Symbols`] must outlive the query: a server-backed source answers
/// lookups while the rows are being built, so dropping it early would leave
/// frames unnamed.
fn open(global: &Global, path: &Path) -> Result<(Source, Symbols), Error> {
    let source = Source::open(path)?;
    let symbols = symbols::attach(source.profile(), global.symbols)?;
    Ok((source, symbols))
}

fn filter(text: Option<&str>) -> Result<Option<Filter>, Error> {
    text.map(Filter::parse).transpose()
}

/// Print the query when `--verbose` asked for it, before anything can fail.
fn show(global: &Global, query: &Query) {
    if global.verbose {
        eprintln!("{query:#?}");
    }
}
