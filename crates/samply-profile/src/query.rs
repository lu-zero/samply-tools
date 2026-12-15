//! The query vocabulary: what a row is grouped by, ordered by, and how a call
//! tree is walked.
//!
//! These are the engine's concepts, not the command line's, but they derive
//! [`ValueEnum`] here so that `--group-by dso` and `GroupBy::Dso` are one
//! definition.

use winnow_args::ValueEnum;

use crate::profile::{Error, Profile, Row, Weight};

/// The attribute rows are grouped by.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
#[arg(rename_all = "kebab-case")]
pub enum GroupBy {
    /// The function name.
    Symbol,
    /// The library or executable the frame belongs to.
    Dso,
    /// The thread that was running.
    Thread,
    /// The process the thread belongs to.
    Process,
    /// The category the frame carries.
    Category,
}

impl GroupBy {
    /// The spelling both the shell and the engine use.
    pub const fn as_str(self) -> &'static str {
        match self {
            GroupBy::Symbol => "symbol",
            GroupBy::Dso => "dso",
            GroupBy::Thread => "thread",
            GroupBy::Process => "process",
            GroupBy::Category => "category",
        }
    }
}

/// How rows are ordered.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
#[arg(rename_all = "kebab-case")]
pub enum SortKey {
    /// Total time, the subtree weight.
    Total,
    /// Self time, the innermost frame's weight.
    SelfTime,
    /// The number of samples.
    Samples,
    /// The name, alphabetically.
    Name,
}

/// Which way a call tree is walked from the frames a filter matches.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
#[arg(rename_all = "kebab-case")]
pub enum Direction {
    /// What the matched frames call.
    Callees,
    /// Who called the matched frames.
    Callers,
}

/// A filter expression, such as `name =~ /malloc/ and dso == "libc.so.6"`.
///
/// Named `Filter` rather than `Match` because `match` is a keyword in every
/// language the grammar will be written in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    text: String,
}

impl Filter {
    /// Parse `text`.
    ///
    /// TODO: the grammar. Until it exists this keeps the text as typed, which
    /// is enough for the command line to hand a filter to the engine and for
    /// error messages to quote what was asked for.
    pub fn parse(text: &str) -> Result<Self, Error> {
        Ok(Self {
            text: text.to_owned(),
        })
    }

    /// The expression as typed.
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

/// What a query aggregates over.
#[derive(Debug, Clone)]
pub struct Query {
    /// Fold self time rather than total time.
    pub self_time: bool,
    /// What rows are grouped by.
    pub group_by: GroupBy,
    /// How they are ordered.
    pub sort: SortKey,
    /// How many to keep, after ordering.
    pub limit: Option<usize>,
    /// Which frames count at all.
    pub filter: Option<Filter>,
}

impl Default for Query {
    fn default() -> Self {
        Self {
            self_time: false,
            group_by: GroupBy::Symbol,
            sort: SortKey::Total,
            limit: None,
            filter: None,
        }
    }
}

/// A node of an expanded call tree.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeNode {
    /// The frame or group this node stands for.
    pub name: String,
    /// The weight of the samples whose innermost frame is this node.
    pub self_weight: Weight,
    /// The weight of every sample passing through this node.
    pub total_weight: Weight,
    /// What it calls, or what called it, depending on the direction asked for.
    pub children: Vec<TreeNode>,
}

/// A tree of [`TreeNode`]s, from the frames a filter matched.
#[derive(Debug, Clone, PartialEq)]
pub struct Tree {
    /// The matched frames, one root each.
    pub roots: Vec<TreeNode>,
}

/// One line of a comparison between two profiles.
#[derive(Debug, Clone, PartialEq)]
pub struct DiffRow {
    /// The frame or group, as matched across both profiles.
    pub name: String,
    /// Its weight in the baseline.
    pub base: Weight,
    /// Its weight in the profile compared against the baseline.
    pub new: Weight,
    /// `new - base`.
    pub delta: Weight,
    /// The change in share of the total, between -1 and 1.
    pub change: f64,
}

/// The rows of `query`, ordered and truncated.
pub fn rows(_profile: &Profile, _query: &Query) -> Result<Vec<Row>, Error> {
    // TODO: fold every sample's stack into self and total weights, keyed by
    // `query.group_by`, after applying `query.filter`.
    Err(Error::Unimplemented("folding stacks into rows"))
}

/// A single row holding every sample the query keeps.
pub fn total(_profile: &Profile, _query: &Query) -> Result<Row, Error> {
    // TODO: the sum over `rows` without grouping.
    Err(Error::Unimplemented("summing a query"))
}

/// The call tree `depth` levels below the frames `query`'s filter matches.
pub fn tree(
    _profile: &Profile,
    _query: &Query,
    _direction: Direction,
    _depth: usize,
) -> Result<Tree, Error> {
    // TODO: walk `stackTable.prefixOffset` down from the matched stacks, or up
    // by an inverted index of parents, and fold the weights on the way.
    Err(Error::Unimplemented("expanding a call tree"))
}

/// The profile as folded stacks, one `a;b;c weight` line per stack.
pub fn folded(_profile: &Profile, _query: &Query) -> Result<String, Error> {
    // TODO: the format inferno and speedscope read: semicolon-joined names,
    // innermost last, then the weight.
    Err(Error::Unimplemented("folding stacks to text"))
}

/// What moved between `base` and `new`, matched on `query.group_by`.
pub fn diff(
    base: &Profile,
    new: &Profile,
    _query: &Query,
    _threshold: f64,
) -> Result<Vec<DiffRow>, Error> {
    if base.unit() != new.unit() {
        return Err(Error::Format(format!(
            "the profiles count different units ({:?} and {:?})",
            base.unit(),
            new.unit()
        )));
    }
    // TODO: group both sides, match rows by name, keep what changed by more
    // than `threshold` of the total.
    Err(Error::Unimplemented("comparing two profiles"))
}
