//! Turning a parsed command line into engine calls.
//!
//! Every command is the same three steps: open the profile, ask the engine,
//! write the answer. The engine's holes are the only reason any of them fails
//! today, and each hole says what it is.

use std::cmp::Ordering;
use std::path::Path;

use samply_profile::profile::{Error, Source};
use samply_profile::query::{self, DiffRow, Filter, Query};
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
        sort: args.sort,
        limit: Some(args.limit),
        filter: filter(args.matcher.as_deref())?,
        ..Query::default()
    };
    show(global, &query);

    let (source, symbols) = open(global, &args.profile)?;
    let rows = query::rows(source.profile(), &symbols, &query)?;
    let mut out = Out::new(global)?;
    out.rows(&rows, source.profile())?;
    out.finish()?;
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

    let (source, symbols) = open(global, &args.profile)?;
    let rows = query::rows(source.profile(), &symbols, &query)?;
    let mut out = Out::new(global)?;
    out.rows(&rows, source.profile())?;
    out.finish()?;
    Ok(Outcome::Ok)
}

fn tree(global: &Global, args: Tree) -> Result<Outcome, Error> {
    let query = Query {
        group_by: args.group_by,
        filter: filter(args.matcher.as_deref())?,
        ..Query::default()
    };
    show(global, &query);

    let (source, symbols) = open(global, &args.profile)?;
    let tree = query::tree(
        source.profile(),
        &symbols,
        &query,
        args.direction,
        args.depth,
    )?;
    let mut out = Out::new(global)?;
    out.tree(&tree, source.profile())?;
    out.finish()?;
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

    let (source, symbols) = open(global, &args.profile)?;
    let mut out = Out::new(global)?;
    if args.sum {
        let row = query::total(source.profile(), &symbols, &query)?;
        out.rows(&[row], source.profile())?;
    } else {
        let rows = query::rows(source.profile(), &symbols, &query)?;
        out.rows(&rows, source.profile())?;
    }
    out.finish()?;
    Ok(Outcome::Ok)
}

fn diff(global: &Global, args: Diff) -> Result<Outcome, Error> {
    let query = Query {
        group_by: args.by,
        filter: filter(args.matcher.as_deref())?,
        ..Query::default()
    };
    show(global, &query);

    let (base, base_symbols) = open(global, &args.base)?;
    let (new, new_symbols) = open(global, &args.new)?;
    let all = query::diff(
        base.profile(),
        &base_symbols,
        new.profile(),
        &new_symbols,
        &query,
    )?;

    // The gate judges every matched row, before `--threshold` trims what is
    // shown: raising the report threshold must not silence a regression.
    let regressed = args.fail_on_regression
        && all
            .iter()
            .any(|row| row.change > args.regression_threshold.get());

    let mut rows: Vec<DiffRow> = all
        .into_iter()
        .filter(|row| row.change.abs() >= args.threshold.get())
        .collect();
    if args.by_delta {
        rows.sort_by(|a, b| {
            b.delta
                .get()
                .abs()
                .partial_cmp(&a.delta.get().abs())
                .unwrap_or(Ordering::Equal)
        });
    }

    let mut out = Out::new(global)?;
    out.diff(&rows, base.profile(), new.profile())?;
    out.finish()?;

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

    let (source, symbols) = open(global, &args.profile)?;
    let text = query::folded(source.profile(), &symbols, &query)?;
    let mut out = Out::new(global)?;
    out.text(&text)?;
    out.finish()?;
    Ok(Outcome::Ok)
}

/// Open the profile and the symbol source that names its frames.
///
/// [`Symbols`] is an input to every query: a row groups by the name it
/// resolves, which is the profile's own unless a sidecar overrides it.
fn open(global: &Global, path: &Path) -> Result<(Source, Symbols), Error> {
    let source = Source::open(path)?;
    let symbols = symbols::attach(&source, global.symbols)?;
    // `auto` falls back on purpose, but a user with a truncated companion
    // deserves to know why the names did not appear.
    if let Some(warning) = symbols.warning()
        && global.quiet == 0
    {
        eprintln!("samply-q: warning: {warning}");
    }
    if global.verbose {
        let coverage = symbols.coverage();
        if coverage.total > 0 {
            eprintln!(
                "symbols: {}/{} frames named",
                coverage.resolved, coverage.total
            );
        }
    }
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
