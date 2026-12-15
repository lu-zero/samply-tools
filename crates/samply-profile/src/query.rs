//! The query vocabulary: what a row is grouped by, ordered by, and how a call
//! tree is walked.
//!
//! These are the engine's concepts, not the command line's, but they derive
//! [`ValueEnum`] here so that `--group-by dso` and `GroupBy::Dso` are one
//! definition.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use winnow::combinator::{alt, delimited, eof, opt};
use winnow::error::{ContextError, ErrMode, StrContext, StrContextValue};
use winnow::token::{any, literal, take_while};
use winnow::{ModalResult, Parser};
use winnow_args::ValueEnum;

use crate::profile::{Error, Profile, Row, Sample, Weight};
use crate::symbols::Symbols;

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
    #[arg(alias = "self")]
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

/// The attributes a filter can test, one value per frame.
///
/// This is what the grammar sees; it knows nothing about [`Profile`].
#[derive(Debug, Clone, Copy)]
pub struct Fields<'a> {
    /// The function name.
    pub name: &'a str,
    /// The library or executable.
    pub dso: &'a str,
    /// The thread that was running.
    pub thread: &'a str,
    /// The process the thread belongs to.
    pub process: &'a str,
    /// The category the frame carries.
    pub category: &'a str,
}

/// A filter expression, such as `name =~ /malloc/ and dso == "libc.so.6"`.
///
/// The grammar is:
///
/// ```text
/// expr   := or
/// or     := and ("or" and)*
/// and    := not ("and" not)*
/// not    := "not" not | atom
/// atom   := "(" expr ")" | field op value
/// field  := name | dso | thread | process | category
/// op     := "==" | "!=" | "=~" | "!~"
/// value  := "..." (double-quoted, \" and \\ escapes) | /.../ | bare-word
/// ```
///
/// `=~` and `!~` mean *contains* and *does not contain*: plain,
/// case-sensitive text, **not** a regular expression. `==` and `!=` compare
/// the whole value exactly. A `/.../` value runs to the first unescaped `/`
/// (with `\/` and `\\` escapes); a bare word runs to whitespace, `(`, `)` or
/// `"`, and cannot start with `/` or `"` (use the quoted forms for those).
/// Precedence is `not`, then `and`, then `or`, and parentheses override it.
///
/// Named `Filter` rather than `Match` because `match` is a keyword in every
/// language the grammar will be written in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    text: String,
    expr: Expr,
}

impl Filter {
    /// Parse `text`.
    ///
    /// A malformed expression is an [`Error::Usage`] naming the text, where
    /// it failed, and what was expected there.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let mut input = text;
        let mut state = ParseState::default();
        let parsed = or_expr(&mut input, &mut state).and_then(|expr| {
            winnow::ascii::multispace0.parse_next(&mut input)?;
            eof.parse_next(&mut input)?;
            Ok(expr)
        });
        // The depth error is about the shape of the expression, not about the
        // byte it stopped at, so it names the limit rather than a position.
        if state.too_deep {
            return Err(Error::Usage(
                "filter nests too deeply (at most 64 levels)".to_owned(),
            ));
        }
        match parsed {
            Ok(expr) => Ok(Self {
                text: text.to_owned(),
                expr,
            }),
            Err(error) => Err(usage_error(text, input, &error)),
        }
    }

    /// Whether `fields` satisfies the expression.
    pub fn matches(&self, fields: Fields<'_>) -> bool {
        self.expr.matches(fields)
    }

    /// The expression as typed.
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

/// One parsed filter expression.
///
/// `And` and `Or` are n-ary so that a flat chain is one level deep: matching
/// and dropping it are loops, not a walk down a left-nested spine. `Not` is
/// recursive, but the parser caps how deeply `not` and `(` may nest.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Expr {
    Test { field: Field, op: Op, value: String },
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

impl Expr {
    fn matches(&self, fields: Fields<'_>) -> bool {
        match self {
            Expr::Test { field, op, value } => {
                let actual = field.read(fields);
                let value = value.as_str();
                match op {
                    Op::Eq => actual == value,
                    Op::Ne => actual != value,
                    Op::Contains => actual.contains(value),
                    Op::NotContains => !actual.contains(value),
                }
            }
            Expr::Not(inner) => !inner.matches(fields),
            Expr::And(items) => items.iter().all(|item| item.matches(fields)),
            Expr::Or(items) => items.iter().any(|item| item.matches(fields)),
        }
    }
}

/// An attribute a filter can test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Dso,
    Thread,
    Process,
    Category,
}

impl Field {
    fn read(self, fields: Fields<'_>) -> &str {
        match self {
            Field::Name => fields.name,
            Field::Dso => fields.dso,
            Field::Thread => fields.thread,
            Field::Process => fields.process,
            Field::Category => fields.category,
        }
    }
}

/// How a test compares a field to its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    /// `==`
    Eq,
    /// `!=`
    Ne,
    /// `=~`, contains
    Contains,
    /// `!~`, does not contain
    NotContains,
}

/// How deeply `not` and `(` may nest.
///
/// The grammar itself is unbounded, but the AST is walked recursively through
/// `Not`, so a hostile or accidental chain must be refused rather than
/// overflow the stack. 64 levels is far more than a real filter uses.
const MAX_NESTING: usize = 64;

/// The nesting depth of the parser, and whether it hit [`MAX_NESTING`].
#[derive(Default)]
struct ParseState {
    depth: usize,
    too_deep: bool,
}

impl ParseState {
    /// Enter one `not` or `(`.
    fn enter(&mut self) -> ModalResult<()> {
        if self.depth >= MAX_NESTING {
            self.too_deep = true;
            return Err(ErrMode::Cut(ContextError::new()));
        }
        self.depth += 1;
        Ok(())
    }

    /// Leave one.
    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }
}

fn or_expr(input: &mut &str, state: &mut ParseState) -> ModalResult<Expr> {
    let first = and_expr(input, state)?;
    let mut items = vec![first];
    loop {
        let checkpoint = *input;
        match keyword("or").parse_next(input) {
            Ok(_) => items.push(and_expr(input, state)?),
            Err(ErrMode::Backtrack(_)) => {
                *input = checkpoint;
                break;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(if items.len() == 1 {
        items.pop().expect("one item")
    } else {
        Expr::Or(items)
    })
}

fn and_expr(input: &mut &str, state: &mut ParseState) -> ModalResult<Expr> {
    let first = not_expr(input, state)?;
    let mut items = vec![first];
    loop {
        let checkpoint = *input;
        match keyword("and").parse_next(input) {
            Ok(_) => items.push(not_expr(input, state)?),
            Err(ErrMode::Backtrack(_)) => {
                *input = checkpoint;
                break;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(if items.len() == 1 {
        items.pop().expect("one item")
    } else {
        Expr::And(items)
    })
}

fn not_expr(input: &mut &str, state: &mut ParseState) -> ModalResult<Expr> {
    let checkpoint = *input;
    match keyword("not").parse_next(input) {
        Ok(_) => {
            state.enter()?;
            let inner = not_expr(input, state);
            state.leave();
            Ok(Expr::Not(Box::new(inner?)))
        }
        Err(ErrMode::Backtrack(_)) => {
            *input = checkpoint;
            atom(input, state)
        }
        Err(error) => Err(error),
    }
}

fn atom(input: &mut &str, state: &mut ParseState) -> ModalResult<Expr> {
    let checkpoint = *input;
    match paren(input, state) {
        Ok(expr) => Ok(expr),
        Err(ErrMode::Backtrack(_)) => {
            *input = checkpoint;
            field_expr
                .context(StrContext::Expected(StrContextValue::Description(
                    "a field, `not`, or `(`",
                )))
                .parse_next(input)
        }
        Err(error) => Err(error),
    }
}

fn paren(input: &mut &str, state: &mut ParseState) -> ModalResult<Expr> {
    spaced('(').parse_next(input)?;
    // Once the `(` is seen the expression is the only thing this can be, so a
    // failure inside is reported there rather than backtracked into "not a
    // field".
    state.enter()?;
    let expr = or_expr(input, state).map_err(ErrMode::cut);
    let close = spaced(')')
        .context(StrContext::Expected(StrContextValue::Description("`)`")))
        .parse_next(input)
        .map_err(ErrMode::cut);
    state.leave();
    let expr = expr?;
    close?;
    Ok(expr)
}

fn field_expr(input: &mut &str) -> ModalResult<Expr> {
    let field = field.parse_next(input)?;
    let op = operator.parse_next(input)?;
    let value = value.parse_next(input)?;
    Ok(Expr::Test { field, op, value })
}

fn field(input: &mut &str) -> ModalResult<Field> {
    alt((
        keyword("name").value(Field::Name),
        keyword("dso").value(Field::Dso),
        keyword("thread").value(Field::Thread),
        keyword("process").value(Field::Process),
        keyword("category").value(Field::Category),
    ))
    .parse_next(input)
}

fn operator(input: &mut &str) -> ModalResult<Op> {
    delimited(
        winnow::ascii::multispace0,
        alt((
            literal("==").value(Op::Eq),
            literal("!=").value(Op::Ne),
            literal("=~").value(Op::Contains),
            literal("!~").value(Op::NotContains),
        )),
        winnow::ascii::multispace0,
    )
    .context(StrContext::Expected(StrContextValue::Description(
        "one of `==`, `!=`, `=~`, `!~`",
    )))
    .parse_next(input)
}

fn value(input: &mut &str) -> ModalResult<String> {
    alt((quoted, slash, bare))
        .context(StrContext::Expected(StrContextValue::Description(
            "a value",
        )))
        .parse_next(input)
}

/// A `"..."` value: `\"` and `\\` are the escapes, and any other backslash is
/// literal.
fn quoted(input: &mut &str) -> ModalResult<String> {
    winnow::ascii::multispace0.parse_next(input)?;
    '"'.parse_next(input)?;
    let mut value = String::new();
    loop {
        match any.parse_next(input)? {
            '"' => break,
            '\\' => match opt(any).parse_next(input)? {
                Some('"') => value.push('"'),
                Some('\\') => value.push('\\'),
                Some(other) => {
                    value.push('\\');
                    value.push(other);
                }
                None => return Err(ErrMode::Backtrack(ContextError::new())),
            },
            c => value.push(c),
        }
    }
    winnow::ascii::multispace0.parse_next(input)?;
    Ok(value)
}

/// A `/.../` value: it runs to the first unescaped `/`, and `\/` and `\\` are
/// the escapes. Any other backslash is literal.
fn slash(input: &mut &str) -> ModalResult<String> {
    winnow::ascii::multispace0.parse_next(input)?;
    '/'.parse_next(input)?;
    let mut value = String::new();
    loop {
        match any.parse_next(input)? {
            '/' => break,
            '\\' => match opt(any).parse_next(input)? {
                Some('/') => value.push('/'),
                Some('\\') => value.push('\\'),
                Some(other) => {
                    value.push('\\');
                    value.push(other);
                }
                None => return Err(ErrMode::Backtrack(ContextError::new())),
            },
            c => value.push(c),
        }
    }
    winnow::ascii::multispace0.parse_next(input)?;
    Ok(value)
}

/// A bare value: everything up to whitespace, `(`, `)` or `"`.
fn bare(input: &mut &str) -> ModalResult<String> {
    winnow::ascii::multispace0.parse_next(input)?;
    // A leading `/` or `"` belongs to the other two forms. Check before
    // consuming: an unterminated `/.../` must report the opening delimiter,
    // not the end of the input the failed form ran to.
    if input.starts_with('/') || input.starts_with('"') {
        return Err(ErrMode::Backtrack(ContextError::new()));
    }
    let word = take_while(1.., |c: char| {
        !c.is_whitespace() && !matches!(c, '(' | ')' | '"')
    })
    .parse_next(input)?;
    winnow::ascii::multispace0.parse_next(input)?;
    Ok(word.to_owned())
}

/// A keyword, with a word boundary so `or` does not match the `or` of `orange`.
fn keyword<'i>(word: &'static str) -> impl Parser<&'i str, &'i str, ErrMode<ContextError>> {
    move |input: &mut &'i str| -> ModalResult<&'i str> {
        winnow::ascii::multispace0.parse_next(input)?;
        let rest = *input;
        let matched = literal(word).parse_next(input)?;
        if input
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            *input = rest;
            return Err(ErrMode::Backtrack(ContextError::new()));
        }
        winnow::ascii::multispace0.parse_next(input)?;
        Ok(matched)
    }
}

/// `parser` with optional whitespace on either side.
fn spaced<'i>(
    parser: impl Parser<&'i str, char, ErrMode<ContextError>>,
) -> impl Parser<&'i str, char, ErrMode<ContextError>> {
    delimited(
        winnow::ascii::multispace0,
        parser,
        winnow::ascii::multispace0,
    )
}

/// Turn a parse failure into a usage error naming the text and the place.
fn usage_error(text: &str, rest: &str, error: &ErrMode<ContextError>) -> Error {
    let at = text.len().saturating_sub(rest.len());
    // `rest` is always a suffix of `text`, but a malformed input must never
    // panic on the way to an error message.
    let near = text.get(at..).unwrap_or("");
    let word: String = near
        .split_whitespace()
        .next()
        .unwrap_or("")
        .chars()
        .take(24)
        .collect();
    let found = if word.is_empty() {
        "unexpected end of input".to_owned()
    } else {
        format!("unexpected `{word}`")
    };
    let expected = match error {
        ErrMode::Backtrack(context) | ErrMode::Cut(context) => context.to_string(),
        ErrMode::Incomplete(_) => String::new(),
    };
    if expected.is_empty() {
        Error::Usage(format!("filter `{text}`: {found} at byte {at}"))
    } else {
        Error::Usage(format!(
            "filter `{text}`: {found} at byte {at} ({expected})"
        ))
    }
}

/// What a query aggregates over.
#[derive(Debug, Clone)]
pub struct Query {
    /// Count each sample only at its innermost frame.
    ///
    /// This changes what is counted, not just the order: every row's
    /// `total_weight` becomes its `self_weight`, which is what `--self`
    /// promises and what `perf report`'s self columns show. [`SortKey::SelfTime`]
    /// on its own only ranks the ordinary inclusive totals by their self
    /// column, so the two are not the same request.
    pub self_time: bool,
    /// What rows are grouped by.
    pub group_by: GroupBy,
    /// How they are ordered.
    pub sort: SortKey,
    /// How many to keep, after ordering.
    pub limit: Option<usize>,
    /// Which frames count at all.
    ///
    /// A filter selects *frames*, not samples. Walking a sample from its
    /// innermost frame to the root, frames that do not match are skipped:
    /// `self_weight` goes to the innermost matching frame, `total_weight` to
    /// every matching frame's group (once per group), and a sample with no
    /// matching frame contributes to no row. With `self_time`, the walk stops
    /// after the innermost matching frame. `=~` and `!~` test that a field
    /// contains the text; they are not regular expressions, and matching is
    /// case-sensitive.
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

impl Query {
    /// Whether `frame`, seen on `thread`, is kept by the filter.
    fn matches_frame(
        &self,
        profile: &Profile,
        symbols: &Symbols,
        thread: usize,
        frame: u32,
    ) -> bool {
        let Some(filter) = &self.filter else {
            return true;
        };
        filter.matches(Fields {
            name: frame_name(profile, symbols, frame),
            dso: profile.frame_dso(frame),
            thread: profile.thread_name(thread),
            process: profile.thread_process(thread),
            category: profile.frame_category(frame),
        })
    }
}

/// The name a frame is shown under: a symbol source's when it has one, the
/// profile's own otherwise.
fn frame_name<'a>(profile: &'a Profile, symbols: &'a Symbols, frame: u32) -> &'a str {
    symbols
        .name(frame)
        .unwrap_or_else(|| profile.frame_name(frame))
}

/// The stack nodes of one sample that a query keeps, innermost first.
///
/// This is the one definition of what a filter does to a sample, shared by
/// [`fold`], [`folded`], [`tree`] and [`diff`]: a non-matching frame is
/// skipped, and with `self_time` the walk stops after the innermost matching
/// frame. The item is `(depth, stack)`, where `depth` counts every frame from
/// the innermost one, matched or not, so a caller can index the full path.
struct Kept<'a> {
    profile: &'a Profile,
    symbols: &'a Symbols,
    query: &'a Query,
    thread: usize,
    stack: Option<u32>,
    depth: usize,
    done: bool,
}

impl<'a> Kept<'a> {
    fn new(profile: &'a Profile, symbols: &'a Symbols, query: &'a Query, sample: &Sample) -> Self {
        Self {
            profile,
            symbols,
            query,
            thread: sample.thread,
            stack: sample.stack,
            depth: 0,
            done: false,
        }
    }
}

impl Iterator for Kept<'_> {
    type Item = (usize, u32);

    fn next(&mut self) -> Option<(usize, u32)> {
        if self.done {
            return None;
        }
        let mut stack = self.stack?;
        loop {
            let frame = self.profile.stack_frame(stack)?;
            let depth = self.depth;
            self.depth += 1;
            self.stack = self.profile.stack_parent(stack);
            if self
                .query
                .matches_frame(self.profile, self.symbols, self.thread, frame)
            {
                if self.query.self_time {
                    self.done = true;
                }
                return Some((depth, stack));
            }
            stack = self.stack?;
        }
    }
}

/// A node of an expanded call tree.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeNode {
    /// The frame or group this node stands for.
    pub name: String,
    /// The weight of the samples whose innermost *kept* frame is this node.
    ///
    /// Kept means the filter kept it: the innermost frame on the walk when
    /// there is no filter, and the innermost frame matching it otherwise, even
    /// though the walk may keep expanding past that frame. With `self_time`
    /// the walk stops at this node.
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
pub fn rows(profile: &Profile, symbols: &Symbols, query: &Query) -> Result<Vec<Row>, Error> {
    let mut rows = fold(profile, symbols, query)?;
    if let Some(limit) = query.limit {
        rows.truncate(limit);
    }
    Ok(rows)
}

/// A single row holding every sample the query keeps.
///
/// It sums the per-group *inclusive* totals, so its `total_weight` is the
/// footer of the grouped table, not the weight of the run: a sample that
/// passes through several frames is counted in several rows' totals. On the
/// test profile the rows sum to 12 while [`Profile::total_weight`] is 6. That
/// is what `attr --sum` wants; for the run's own weight ask the profile.
///
/// With a filter it is the sum of the rows the filter keeps, so a sample with
/// no matching frame is in it nowhere and it can be less than the run's
/// weight.
pub fn total(profile: &Profile, symbols: &Symbols, query: &Query) -> Result<Row, Error> {
    // A limit trims the breakdown, not the total: every kept sample is summed.
    let rows = fold(profile, symbols, query)?;
    let mut total = Row {
        name: "total".to_owned(),
        self_weight: Weight::ZERO,
        total_weight: Weight::ZERO,
        samples: 0,
    };
    for row in rows {
        total.self_weight.add(row.self_weight);
        total.total_weight.add(row.total_weight);
        total.samples += row.samples;
    }
    Ok(total)
}

/// Every group of `query`, ordered but not truncated.
fn fold(profile: &Profile, symbols: &Symbols, query: &Query) -> Result<Vec<Row>, Error> {
    let mut groups: HashMap<&str, Row> = HashMap::new();
    // A group counts a sample once, however many times its name appears in the
    // stack: a recursive function is one row, not one per call. One set is
    // reused across samples so the check stays O(1) without reallocating.
    let mut seen: HashSet<&str> = HashSet::new();
    for sample in profile.samples() {
        // A sample with a null stack has no frame to attribute, so it adds to
        // no row: not to self, not to total, and not to any group's count.
        if sample.stack.is_none() {
            continue;
        }
        seen.clear();
        let mut innermost = true;
        for (_depth, stack) in Kept::new(profile, symbols, query, sample) {
            let Some(frame) = profile.stack_frame(stack) else {
                continue;
            };
            let name = group_name(profile, symbols, query.group_by, sample.thread, frame);
            let row = groups.entry(name).or_insert_with(|| Row {
                name: name.to_owned(),
                self_weight: Weight::ZERO,
                total_weight: Weight::ZERO,
                samples: 0,
            });
            if seen.insert(name) {
                row.total_weight.add(sample.weight);
            }
            if innermost {
                row.self_weight.add(sample.weight);
                row.samples += 1;
                innermost = false;
                // `--self`: the sample is counted here and nowhere above, so
                // every row's total is its self.
                if query.self_time {
                    break;
                }
            }
        }
    }

    let mut rows: Vec<Row> = groups.into_values().collect();
    sort_rows(&mut rows, query.sort);
    Ok(rows)
}

/// The name `frame` groups under, for the attribute `group_by` picks.
fn group_name<'a>(
    profile: &'a Profile,
    symbols: &'a Symbols,
    group_by: GroupBy,
    thread: usize,
    frame: u32,
) -> &'a str {
    match group_by {
        GroupBy::Symbol => frame_name(profile, symbols, frame),
        GroupBy::Dso => profile.frame_dso(frame),
        GroupBy::Thread => profile.thread_name(thread),
        GroupBy::Process => profile.thread_process(thread),
        GroupBy::Category => profile.frame_category(frame),
    }
}

/// Order rows by `sort`, with the name breaking every tie.
fn sort_rows(rows: &mut [Row], sort: SortKey) {
    rows.sort_by(|a, b| {
        let order = match sort {
            SortKey::Total => b.total_weight.get().partial_cmp(&a.total_weight.get()),
            SortKey::SelfTime => b.self_weight.get().partial_cmp(&a.self_weight.get()),
            SortKey::Samples => Some(b.samples.cmp(&a.samples)),
            SortKey::Name => Some(Ordering::Equal),
        };
        order
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// One node while a tree is being built.
#[derive(Debug)]
struct BuildNode {
    name: String,
    /// The `(stack, thread)` pairs this node stands for. Thread is part of the
    /// pair because `--group-by thread` names the same stack differently on
    /// different threads.
    pairs: Vec<(u32, usize)>,
    /// Children by group name, indexes into the next level.
    children: HashMap<String, usize>,
    self_weight: Weight,
    total_weight: Weight,
}

impl BuildNode {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            pairs: Vec::new(),
            children: HashMap::new(),
            self_weight: Weight::ZERO,
            total_weight: Weight::ZERO,
        }
    }
}

/// The call tree `depth` levels below the frames `query`'s filter matches.
///
/// Without a filter the roots are the stack-table roots. Sibling nodes with
/// the same [`GroupBy`] name merge, so the tree is a tree of names, not of
/// stack nodes. `depth = 0` is the roots alone. Children are ordered by total
/// weight, then name, so the hottest call comes first and the output is
/// deterministic.
pub fn tree(
    profile: &Profile,
    symbols: &Symbols,
    query: &Query,
    direction: Direction,
    depth: usize,
) -> Result<Tree, Error> {
    // The inverse index, built once: for every stack node, the nodes it calls.
    // The caller direction is the parent each node already stores.
    let stack_count = profile.stack_count();
    let mut callees: Vec<Vec<u32>> = vec![Vec::new(); stack_count];
    for stack in 0..stack_count {
        let stack = stack as u32;
        if let Some(parent) = profile.stack_parent(stack) {
            callees[parent as usize].push(stack);
        }
    }

    let mut path: Vec<u32> = Vec::new();
    let mut kept: Vec<usize> = Vec::new();

    // The roots: the frames the filter keeps, or the root of each sample's
    // stack when there is no filter. A root is a `(stack, thread)` pair so a
    // stack shared between threads is named in each.
    let mut roots: Vec<BuildNode> = Vec::new();
    let mut root_index: HashMap<&str, usize> = HashMap::new();
    let mut root_by_pair: HashMap<(u32, usize), usize> = HashMap::new();
    for sample in profile.samples() {
        fill_path(profile, sample, &mut path);
        if path.is_empty() {
            continue;
        }
        kept.clear();
        kept.extend(Kept::new(profile, symbols, query, sample).map(|(depth, _)| depth));
        for &index in root_positions(query, direction, &kept) {
            let pair = (path[index], sample.thread);
            if root_by_pair.contains_key(&pair) {
                continue;
            }
            let Some(frame) = profile.stack_frame(pair.0) else {
                continue;
            };
            let name = group_name(profile, symbols, query.group_by, sample.thread, frame);
            let slot = match root_index.get(name) {
                Some(&slot) => slot,
                None => {
                    roots.push(BuildNode::new(name));
                    let slot = roots.len() - 1;
                    root_index.insert(name, slot);
                    slot
                }
            };
            roots[slot].pairs.push(pair);
            root_by_pair.insert(pair, slot);
        }
    }
    if roots.is_empty() {
        return Ok(Tree { roots: Vec::new() });
    }
    for node in &mut roots {
        node.pairs.sort_unstable();
        node.pairs.dedup();
    }
    let mut levels: Vec<Vec<BuildNode>> = vec![roots];

    // `self_time` keeps only the innermost matching frame, which is level 0,
    // so there is nothing below it to expand.
    let expand = if query.self_time { 0 } else { depth };
    for _ in 0..expand {
        let current = levels.last().expect("level 0 exists");
        if current.is_empty() {
            break;
        }
        let mut next: Vec<BuildNode> = Vec::new();
        let mut child_maps: Vec<HashMap<String, usize>> = vec![HashMap::new(); current.len()];
        for (index, node) in current.iter().enumerate() {
            let children = &mut child_maps[index];
            for &(stack, thread) in &node.pairs {
                match direction {
                    Direction::Callees => {
                        for &callee in &callees[stack as usize] {
                            add_child(&mut next, children, profile, symbols, query, thread, callee);
                        }
                    }
                    Direction::Callers => {
                        if let Some(parent) = profile.stack_parent(stack) {
                            add_child(&mut next, children, profile, symbols, query, thread, parent);
                        }
                    }
                }
            }
        }
        let level = levels.len() - 1;
        for (index, children) in child_maps.into_iter().enumerate() {
            levels[level][index].children = children;
        }
        for node in &mut next {
            node.pairs.sort_unstable();
            node.pairs.dedup();
        }
        levels.push(next);
    }

    // Weights: every sample walks once from the one root the direction keeps,
    // adding itself to each node on the way, and its self to the node that
    // stands for the innermost kept frame.
    let mut seen: HashSet<(usize, usize)> = HashSet::new();
    let mut seen_self: HashSet<(usize, usize)> = HashSet::new();
    for sample in profile.samples() {
        fill_path(profile, sample, &mut path);
        if path.is_empty() {
            continue;
        }
        kept.clear();
        kept.extend(Kept::new(profile, symbols, query, sample).map(|(depth, _)| depth));
        seen.clear();
        seen_self.clear();
        for &root in root_positions(query, direction, &kept) {
            let Some(&root_index) = root_by_pair.get(&(path[root], sample.thread)) else {
                continue;
            };
            // The level of the innermost kept frame on this walk: `kept` is
            // innermost first, and a callee walk counts levels down from the
            // outermost one.
            let innermost = match direction {
                Direction::Callees => root - kept[0],
                Direction::Callers => 0,
            };
            let steps = match direction {
                Direction::Callees => root,
                Direction::Callers => path.len() - 1 - root,
            };
            let steps = steps.min(depth);
            // `self_time` counts the innermost kept frame and expands no
            // further.
            let steps = if query.self_time {
                steps.min(innermost)
            } else {
                steps
            };
            let mut index = root_index;
            for level in 0..=steps {
                let key = (level, index);
                if seen.insert(key) {
                    levels[level][index].total_weight.add(sample.weight);
                }
                if level == innermost && seen_self.insert(key) {
                    levels[level][index].self_weight.add(sample.weight);
                }
                if level == steps {
                    break;
                }
                let next_stack = match direction {
                    Direction::Callees => path[root - level - 1],
                    Direction::Callers => path[root + level + 1],
                };
                let Some(frame) = profile.stack_frame(next_stack) else {
                    break;
                };
                let name = group_name(profile, symbols, query.group_by, sample.thread, frame);
                match levels[level][index].children.get(name) {
                    Some(&child) => index = child,
                    None => break,
                }
            }
        }
    }

    Ok(finish_tree(levels))
}

/// Fill `path` with the sample's stack, innermost first.
fn fill_path(profile: &Profile, sample: &Sample, path: &mut Vec<u32>) {
    path.clear();
    let mut stack = sample.stack;
    while let Some(node) = stack {
        path.push(node);
        stack = profile.stack_parent(node);
    }
}

/// The position in `path` that starts a tree, if any.
///
/// A Callee tree roots at the *outermost* kept frame and expands down from
/// it; a Caller tree roots at the *innermost* kept frame and expands up. Every
/// other kept frame lies on that one walk, so one root per sample loses
/// nothing and a sample is walked once, not once per matched ancestor. With no
/// filter every frame is kept, so Callees starts at the stack root and
/// Callers at the innermost frame. With `self_time` only the innermost
/// matching frame is kept and both directions start there.
fn root_positions<'a>(query: &Query, direction: Direction, kept: &'a [usize]) -> &'a [usize] {
    if query.self_time {
        kept.get(..1).unwrap_or(&[])
    } else {
        match direction {
            Direction::Callees => kept.get(kept.len().saturating_sub(1)..).unwrap_or(&[]),
            Direction::Callers => kept.get(..1).unwrap_or(&[]),
        }
    }
}

/// Add `stack` to the child of `parent` named by `group_by`, creating the child
/// node when it is the first.
fn add_child(
    next: &mut Vec<BuildNode>,
    children: &mut HashMap<String, usize>,
    profile: &Profile,
    symbols: &Symbols,
    query: &Query,
    thread: usize,
    stack: u32,
) {
    let Some(frame) = profile.stack_frame(stack) else {
        return;
    };
    let name = group_name(profile, symbols, query.group_by, thread, frame);
    let slot = match children.get(name) {
        Some(&slot) => slot,
        None => {
            next.push(BuildNode::new(name));
            let slot = next.len() - 1;
            children.insert(name.to_owned(), slot);
            slot
        }
    };
    next[slot].pairs.push((stack, thread));
}

/// Turn the levels into a [`Tree`], deepest first so a child is built before
/// its parent, and order every sibling list.
fn finish_tree(levels: Vec<Vec<BuildNode>>) -> Tree {
    let mut next: Vec<Option<TreeNode>> = Vec::new();
    for level in levels.iter().rev() {
        let mut built: Vec<Option<TreeNode>> = Vec::with_capacity(level.len());
        for node in level {
            let mut children: Vec<TreeNode> = node
                .children
                .values()
                .filter_map(|&child| next.get_mut(child).and_then(Option::take))
                .collect();
            children.sort_by(sort_tree_nodes);
            built.push(Some(TreeNode {
                name: node.name.clone(),
                self_weight: node.self_weight,
                total_weight: node.total_weight,
                children,
            }));
        }
        next = built;
    }
    let mut roots: Vec<TreeNode> = next.into_iter().flatten().collect();
    roots.sort_by(sort_tree_nodes);
    Tree { roots }
}

fn sort_tree_nodes(a: &TreeNode, b: &TreeNode) -> Ordering {
    b.total_weight
        .get()
        .partial_cmp(&a.total_weight.get())
        .unwrap_or(Ordering::Equal)
        .then_with(|| a.name.cmp(&b.name))
}

/// The profile as folded stacks, one `a;b;c weight` line per stack.
///
/// The path is root first and innermost last (the inferno and speedscope
/// convention), keeps only the frames the filter matches, and is named by
/// `group_by`. Lines with the same path merge, and the lines are sorted, so
/// the output is deterministic. The weight is written at full precision.
pub fn folded(profile: &Profile, symbols: &Symbols, query: &Query) -> Result<String, Error> {
    // Keyed by the name sequence, not the joined line: a group name may itself
    // contain `;`, and `a;b`,`c` must not merge with `a`,`b;c`.
    let mut paths: HashMap<Vec<&str>, Weight> = HashMap::new();
    for sample in profile.samples() {
        let mut names: Vec<&str> = Kept::new(profile, symbols, query, sample)
            .filter_map(|(_depth, stack)| profile.stack_frame(stack))
            .map(|frame| group_name(profile, symbols, query.group_by, sample.thread, frame))
            .collect();
        if names.is_empty() {
            continue;
        }
        names.reverse();
        paths
            .entry(names)
            .or_insert(Weight::ZERO)
            .add(sample.weight);
    }
    let mut lines: Vec<(&Vec<&str>, &Weight)> = paths.iter().collect();
    lines.sort_by(|a, b| a.0.cmp(b.0));
    let mut text = String::new();
    for (path, weight) in lines {
        text.push_str(&path.join(";"));
        text.push(' ');
        text.push_str(&weight.to_string());
        text.push('\n');
    }
    Ok(text)
}

/// What moved between `base` and `new`, matched on `query.group_by`.
///
/// Every group of either profile comes back, including the ones that did not
/// move, and `change` is the difference in share of each profile's own total
/// (so differing durations compare fairly). A group on one side only is zero
/// on the other. Rows are sorted by `change` descending, then by name, so the
/// output is deterministic. Ordering and any display threshold belong to the
/// caller: a regression gate must see the rows the display threw away.
pub fn diff(
    base: &Profile,
    base_symbols: &Symbols,
    new: &Profile,
    new_symbols: &Symbols,
    query: &Query,
) -> Result<Vec<DiffRow>, Error> {
    if base.unit() != new.unit() {
        return Err(Error::Usage(format!(
            "the profiles count different units ({} and {})",
            base.unit(),
            new.unit()
        )));
    }
    let base_rows = fold(base, base_symbols, query)?;
    let new_rows = fold(new, new_symbols, query)?;
    let base_by_name: HashMap<&str, Weight> = base_rows
        .iter()
        .map(|row| (row.name.as_str(), row.total_weight))
        .collect();
    let new_by_name: HashMap<&str, Weight> = new_rows
        .iter()
        .map(|row| (row.name.as_str(), row.total_weight))
        .collect();

    let mut names: Vec<&str> = base_by_name
        .keys()
        .chain(new_by_name.keys())
        .copied()
        .collect();
    names.sort_unstable();
    names.dedup();

    let base_total = base.total_weight();
    let new_total = new.total_weight();
    let mut rows: Vec<DiffRow> = names
        .into_iter()
        .map(|name| {
            let base = base_by_name.get(name).copied().unwrap_or(Weight::ZERO);
            let new = new_by_name.get(name).copied().unwrap_or(Weight::ZERO);
            DiffRow {
                name: name.to_owned(),
                base,
                new,
                delta: Weight::new(new.get() - base.get()),
                change: new.share_of(new_total) - base.share_of(base_total),
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.change
            .partial_cmp(&a.change)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::read_profile;

    const PROFILE: &str = r#"{
        "meta": {"interval": 1, "categories": [{"name": "Other"}, {"name": "GC"}]},
        "libs": [{"name": "libc.so.6"}],
        "shared": {
            "stackTable": {"length": 3, "prefixOffset": [0, 1, 2], "frame": [0, 1, 2]},
            "frameTable": {"length": 3, "func": [0, 1, 2], "lib": [0, 0, 0], "category": [0, 1, 0]},
            "funcTable": {"length": 3, "name": [0, 1, 2]},
            "stringArray": ["main", "work", "idle"]
        },
        "threads": [
            {"name": "worker", "tid": "7", "processName": "app", "samples": {"weightType": "samples", "stack": [1, 2], "weight": [2, 3]}},
            {"name": "", "tid": "9", "processName": "app2", "samples": {"weightType": "samples", "stack": [2], "weight": [1]}}
        ]
    }"#;

    fn profile() -> crate::profile::Profile {
        read_profile(PROFILE.as_bytes()).unwrap()
    }

    fn no_symbols() -> Symbols {
        Symbols::default()
    }

    fn rows_by(query: Query) -> Vec<(String, f64, f64, u64)> {
        rows(&profile(), &no_symbols(), &query)
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.name,
                    row.self_weight.get(),
                    row.total_weight.get(),
                    row.samples,
                )
            })
            .collect()
    }

    fn fields<'a>(
        name: &'a str,
        dso: &'a str,
        thread: &'a str,
        process: &'a str,
        category: &'a str,
    ) -> Fields<'a> {
        Fields {
            name,
            dso,
            thread,
            process,
            category,
        }
    }

    fn matches(filter: &str, fields: Fields<'_>) -> bool {
        Filter::parse(filter)
            .unwrap_or_else(|error| panic!("{filter}: {error}"))
            .matches(fields)
    }

    fn plain<'a>() -> Fields<'a> {
        fields("main", "libc.so.6", "worker", "app", "GC")
    }

    #[test]
    fn a_filter_has_not_then_and_then_or() {
        let idle = fields("idle", "libc.so.6", "worker", "app", "Other");
        // `and` binds tighter: this is `main or (idle and GC)`, which is false.
        assert!(!matches(
            "name == main or name == idle and category == GC",
            idle
        ));
        // Parentheses override it.
        assert!(matches(
            "(name == main or name == idle) and category == Other",
            idle
        ));
        // `not` binds tighter than `and`: without the parentheses the `not`
        // applies to the first test only.
        assert!(!matches("not name == idle and name == main", idle));
        assert!(matches("not (name == idle and name == main)", idle));
    }

    #[test]
    fn a_filter_reads_every_field() {
        let fields = plain();
        for (field, value) in [
            ("name", "main"),
            ("dso", "libc.so.6"),
            ("thread", "worker"),
            ("process", "app"),
            ("category", "GC"),
        ] {
            assert!(
                matches(&format!("{field} == {value}"), fields),
                "{field} == {value}"
            );
            assert!(
                !matches(&format!("{field} == other"), fields),
                "{field} == other"
            );
        }
    }

    #[test]
    fn contains_is_case_sensitive_text_not_a_regex() {
        let malloc = fields("malloc_usable", "", "", "", "");
        assert!(matches("name =~ alloc", malloc));
        assert!(!matches("name =~ ALLOC", malloc));
        assert!(matches("name !~ zzz", malloc));
        assert!(!matches("name !~ alloc", malloc));
        // A regex would match `mal.*`; contains does not.
        assert!(!matches("name =~ /mal.*/", malloc));
        assert!(matches("name =~ /mal/", malloc));
        // Exact comparison is the whole value.
        assert!(matches("name == malloc_usable", malloc));
        assert!(!matches("name == malloc", malloc));
        assert!(matches("name != malloc", malloc));
    }

    #[test]
    fn a_quoted_value_keeps_its_spaces_and_escapes() {
        let spaced = fields("hello world", "", "", "", "");
        assert!(matches(r#"name == "hello world""#, spaced));
        assert!(matches(r#"name =~ "lo wo""#, spaced));
        assert!(!matches("name == hello", spaced));
        let quoted = fields(r#"a"b\c"#, "", "", "", "");
        assert!(matches(r#"name == "a\"b\\c""#, quoted));
        let slashed = fields("a/b", "", "", "", "");
        assert!(matches(r"name == /a\/b/", slashed));
    }

    #[test]
    fn not_negates_whatever_follows() {
        let main = plain();
        assert!(!matches("not name == main", main));
        assert!(matches("not not name == main", main));
        assert!(matches("not (name == work or name == idle)", main));
    }

    #[test]
    fn a_bad_filter_is_a_usage_error_that_quotes_it() {
        for text in [
            "name = main",
            "name",
            "(name == main",
            "name == main)",
            "",
            "name =~ ",
            "(((",
        ] {
            let error = Filter::parse(text).unwrap_err();
            let Error::Usage(message) = &error else {
                panic!("{text}: {error}");
            };
            assert!(message.contains(text), "{text}: {message}");
            assert!(message.contains("filter `"), "{text}: {message}");
        }
        let Error::Usage(message) = Filter::parse("name = main").unwrap_err() else {
            unreachable!()
        };
        assert!(message.contains("byte"), "{message}");
    }

    #[test]
    fn a_filter_that_nests_too_deeply_is_refused_not_a_stack_overflow() {
        let too_deep = "filter nests too deeply (at most 64 levels)";
        let nots = format!("{}name == main", "not ".repeat(10_000));
        assert_eq!(Filter::parse(&nots).unwrap_err().to_string(), too_deep);
        let parens = format!("{}name == main{}", "(".repeat(2_000), ")".repeat(2_000));
        assert_eq!(Filter::parse(&parens).unwrap_err().to_string(), too_deep);
    }

    #[test]
    fn a_flat_chain_is_one_level_and_still_matches() {
        let text = std::iter::repeat_n("name == main", 10_000)
            .collect::<Vec<_>>()
            .join(" and ");
        let filter = Filter::parse(&text).unwrap();
        assert!(filter.matches(plain()));
        assert!(!filter.matches(fields("other", "", "", "", "")));
    }

    #[test]
    fn an_unterminated_slash_points_at_its_opening() {
        let Error::Usage(message) = Filter::parse("name == /unterminated").unwrap_err() else {
            panic!("not a usage error")
        };
        assert!(message.contains("byte 8"), "{message}");
    }

    #[test]
    fn a_stack_contributes_self_once_and_total_at_every_depth() {
        let rows = rows_by(Query::default());
        assert_eq!(
            rows,
            [
                ("main".to_owned(), 0.0, 6.0, 0),
                ("idle".to_owned(), 4.0, 4.0, 2),
                ("work".to_owned(), 2.0, 2.0, 1),
            ]
        );
        let self_sum: f64 = rows.iter().map(|row| row.1).sum();
        let total_sum: f64 = rows.iter().map(|row| row.2).sum();
        assert_eq!(self_sum, 6.0);
        assert_eq!(total_sum, 12.0);
    }

    #[test]
    fn grouping_reads_the_attribute_a_row_is_keyed_on() {
        let grouped = |group_by| {
            let query = Query {
                group_by,
                ..Query::default()
            };
            rows_by(query)
        };
        assert_eq!(
            grouped(GroupBy::Dso),
            [("libc.so.6".to_owned(), 6.0, 6.0, 3)]
        );
        assert_eq!(
            grouped(GroupBy::Thread),
            [
                ("worker".to_owned(), 5.0, 5.0, 2),
                ("[tid 9]".to_owned(), 1.0, 1.0, 1),
            ]
        );
        assert_eq!(
            grouped(GroupBy::Process),
            [
                ("app".to_owned(), 5.0, 5.0, 2),
                ("app2".to_owned(), 1.0, 1.0, 1),
            ]
        );
        assert_eq!(
            grouped(GroupBy::Category),
            [
                ("Other".to_owned(), 4.0, 6.0, 2),
                ("GC".to_owned(), 2.0, 2.0, 1),
            ]
        );
    }

    #[test]
    fn a_sort_breaks_ties_by_name() {
        let profile = read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 3, "prefixOffset": [0, 0, 0], "frame": [0, 1, 2]},
                    "frameTable": {"length": 3, "func": [0, 1, 2]},
                    "funcTable": {"length": 3, "name": [0, 1, 2]},
                    "stringArray": ["zulu", "alpha", "mike"]
                },
                "threads": [{"name": "t", "samples": {"stack": [0, 1, 2], "weight": [2, 2, 1]}}]
            }"#,
        )
        .unwrap();
        let names = |sort| {
            rows(
                &profile,
                &no_symbols(),
                &Query {
                    sort,
                    ..Query::default()
                },
            )
            .unwrap()
            .into_iter()
            .map(|row| row.name)
            .collect::<Vec<_>>()
        };
        // zulu and alpha tie at 2, and the name breaks it.
        assert_eq!(names(SortKey::Total), ["alpha", "zulu", "mike"]);
        assert_eq!(names(SortKey::SelfTime), ["alpha", "zulu", "mike"]);
        // Every row has one sample, so all three tie and the name orders them.
        assert_eq!(names(SortKey::Samples), ["alpha", "mike", "zulu"]);
        assert_eq!(names(SortKey::Name), ["alpha", "mike", "zulu"]);
    }

    #[test]
    fn a_limit_applies_after_the_sort() {
        let query = Query {
            limit: Some(2),
            ..Query::default()
        };
        let rows = rows_by(query);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "main");
        assert_eq!(rows[1].0, "idle");
    }

    #[test]
    fn self_time_counts_only_the_innermost_frame() {
        let query = Query {
            self_time: true,
            ..Query::default()
        };
        let rows = rows_by(query);
        // Every row's total collapses onto its self, and an ancestor with no
        // sample of its own disappears entirely.
        assert_eq!(
            rows,
            [
                ("idle".to_owned(), 4.0, 4.0, 2),
                ("work".to_owned(), 2.0, 2.0, 1),
            ]
        );
    }

    #[test]
    fn a_filter_skips_frames_and_keeps_self_at_the_innermost_match() {
        // `GC` is only the middle frame. A sample whose innermost frame is
        // `idle` still has `work` as its innermost *matching* frame, so its
        // weight is `work`'s self, not `idle`'s.
        let query = Query {
            filter: Some(Filter::parse("category == GC").unwrap()),
            ..Query::default()
        };
        assert_eq!(rows_by(query), [("work".to_owned(), 2.0, 2.0, 1)]);
    }

    #[test]
    fn a_filter_matches_the_thread_of_the_sample() {
        let query = Query {
            filter: Some(Filter::parse("thread == worker").unwrap()),
            ..Query::default()
        };
        assert_eq!(
            rows_by(query),
            [
                ("main".to_owned(), 0.0, 5.0, 0),
                ("idle".to_owned(), 3.0, 3.0, 1),
                ("work".to_owned(), 2.0, 2.0, 1),
            ]
        );
    }

    #[test]
    fn a_filter_names_a_frame_the_way_the_row_will() {
        // The profile only has a hex placeholder; a sidecar resolves it.
        let profile = read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["0x1234"]
                },
                "threads": [{"name": "t", "samples": {"stack": [0], "weight": [5]}}]
            }"#,
        )
        .unwrap();
        let symbols = Symbols::with_names(&[(0, "malloc")]);
        let query = Query {
            filter: Some(Filter::parse("name =~ malloc").unwrap()),
            ..Query::default()
        };
        let rows = rows(&profile, &symbols, &query).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "malloc");
        assert_eq!(rows[0].self_weight, Weight::new(5.0));
    }

    #[test]
    fn every_view_names_a_frame_the_way_the_sidecar_does() {
        // The profile only has a hex placeholder; a sidecar resolves it.
        let profile = read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["0x1234"]
                },
                "threads": [{"name": "t", "samples": {"stack": [0], "weight": [5]}}]
            }"#,
        )
        .unwrap();
        let query = Query::default();
        let plain = no_symbols();

        // Without the sidecar the placeholder is the name.
        assert_eq!(rows(&profile, &plain, &query).unwrap()[0].name, "0x1234");
        assert_eq!(folded(&profile, &plain, &query).unwrap(), "0x1234 5\n");
        assert_eq!(
            tree(&profile, &plain, &query, Direction::Callers, 1)
                .unwrap()
                .roots[0]
                .name,
            "0x1234"
        );

        // With it, every view agrees on the resolved name.
        let symbols = Symbols::with_names(&[(0, "malloc")]);
        assert_eq!(rows(&profile, &symbols, &query).unwrap()[0].name, "malloc");
        assert_eq!(folded(&profile, &symbols, &query).unwrap(), "malloc 5\n");
        assert_eq!(
            tree(&profile, &symbols, &query, Direction::Callers, 1)
                .unwrap()
                .roots[0]
                .name,
            "malloc"
        );
    }

    #[test]
    fn a_filter_that_matches_nothing_makes_no_rows_and_no_total() {
        let query = Query {
            filter: Some(Filter::parse("name == absent").unwrap()),
            ..Query::default()
        };
        assert!(rows_by(query.clone()).is_empty());
        let total = total(&profile(), &no_symbols(), &query).unwrap();
        assert_eq!(total.self_weight, Weight::ZERO);
        assert_eq!(total.total_weight, Weight::ZERO);
        assert_eq!(total.samples, 0);
    }

    #[test]
    fn a_recursive_stack_counts_its_group_once() {
        let profile = read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 3, "prefixOffset": [0, 1, 1], "frame": [0, 1, 2]},
                    "frameTable": {"length": 3, "func": [0, 1, 0]},
                    "funcTable": {"length": 2, "name": [0, 1]},
                    "stringArray": ["A", "B"]
                },
                "threads": [{"name": "t", "samples": {"stack": [2], "weight": [5]}}]
            }"#,
        )
        .unwrap();
        // Stack 2 is A, its caller 1 is B, whose caller 0 is A again.
        let rows = rows(&profile, &no_symbols(), &Query::default()).unwrap();
        let row = |name: &str| rows.iter().find(|row| row.name == name).unwrap();
        assert_eq!(row("A").self_weight, Weight::new(5.0));
        assert_eq!(row("A").total_weight, Weight::new(5.0));
        assert_eq!(row("B").total_weight, Weight::new(5.0));
    }

    #[test]
    fn a_legacy_prefix_and_a_prefix_offset_fold_alike() {
        let profile = |stack: &str| {
            read_profile(
                format!(
                    r#"{{
                        "shared": {{
                            "stackTable": {{"length": 3, {stack}, "frame": [0, 1, 2]}},
                            "frameTable": {{"length": 3, "func": [0, 1, 2]}},
                            "funcTable": {{"length": 3, "name": [0, 1, 2]}},
                            "stringArray": ["main", "work", "idle"]
                        }},
                        "threads": [{{"name": "t", "samples": {{"stack": [2], "weight": [1]}}}}]
                    }}"#
                )
                .as_bytes(),
            )
            .unwrap()
        };
        // 0 <- 1 <- 2, in both spellings.
        let offset = profile(r#""prefixOffset": [0, 1, 1]"#);
        let prefix = profile(r#""prefix": [null, 0, 1]"#);
        assert_eq!(
            rows(&offset, &no_symbols(), &Query::default()).unwrap(),
            rows(&prefix, &no_symbols(), &Query::default()).unwrap()
        );
    }

    #[test]
    fn total_sums_the_rows_without_grouping() {
        let profile = profile();
        let total = total(&profile, &no_symbols(), &Query::default()).unwrap();
        assert_eq!(total.name, "total");
        assert_eq!(total.self_weight.get(), 6.0);
        // The inclusive footer: every sample counted once per stack depth.
        assert_eq!(total.total_weight.get(), 12.0);
        // The run itself weighs each sample once.
        assert_eq!(profile.total_weight().get(), 6.0);
        assert_eq!(total.samples, 3);
    }

    #[test]
    fn a_total_is_not_truncated_by_a_limit() {
        let query = Query {
            limit: Some(1),
            ..Query::default()
        };
        let total = total(&profile(), &no_symbols(), &query).unwrap();
        assert_eq!(total.self_weight.get(), 6.0);
        assert_eq!(total.total_weight.get(), 12.0);
        assert_eq!(total.samples, 3);
    }

    #[test]
    fn a_null_stack_is_counted_nowhere() {
        let profile = read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["main"]
                },
                "threads": [{"name": "t", "samples": {"stack": [null], "weight": [5]}}]
            }"#,
        )
        .unwrap();
        // The sample is still part of the run's weight and count...
        assert_eq!(profile.total_weight(), Weight::new(5.0));
        assert_eq!(profile.sample_count(), 1);
        // ...but it has no frame to attribute, so it makes no row.
        assert!(
            rows(&profile, &no_symbols(), &Query::default())
                .unwrap()
                .is_empty()
        );
        let total = total(&profile, &no_symbols(), &Query::default()).unwrap();
        assert_eq!(total.self_weight, Weight::ZERO);
        assert_eq!(total.total_weight, Weight::ZERO);
    }

    #[test]
    fn a_null_stack_under_a_filter_is_counted_nowhere_either() {
        let profile = read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["main"]
                },
                "threads": [{"name": "t", "samples": {"stack": [null], "weight": [5]}}]
            }"#,
        )
        .unwrap();
        let query = Query {
            filter: Some(Filter::parse("name == main").unwrap()),
            ..Query::default()
        };
        assert!(rows(&profile, &no_symbols(), &query).unwrap().is_empty());
        assert_eq!(folded(&profile, &no_symbols(), &query).unwrap(), "");
        assert!(
            tree(&profile, &no_symbols(), &query, Direction::Callees, 3)
                .unwrap()
                .roots
                .is_empty()
        );
    }

    #[test]
    fn an_empty_profile_folds_to_nothing() {
        let profile = read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 0, "prefixOffset": [], "frame": []},
                    "frameTable": {"length": 0, "func": []},
                    "funcTable": {"length": 0, "name": []},
                    "stringArray": []
                },
                "threads": []
            }"#,
        )
        .unwrap();
        assert_eq!(profile.sample_count(), 0);
        assert_eq!(profile.thread_count(), 0);
        assert_eq!(profile.total_weight(), Weight::ZERO);
        assert!(
            rows(&profile, &no_symbols(), &Query::default())
                .unwrap()
                .is_empty()
        );
        let total = total(&profile, &no_symbols(), &Query::default()).unwrap();
        assert_eq!(total.name, "total");
        assert_eq!(total.total_weight, Weight::ZERO);
        assert_eq!(
            folded(&profile, &no_symbols(), &Query::default()).unwrap(),
            ""
        );
        assert!(
            tree(
                &profile,
                &no_symbols(),
                &Query::default(),
                Direction::Callees,
                3
            )
            .unwrap()
            .roots
            .is_empty()
        );
    }

    #[test]
    fn folded_is_root_first_one_sorted_line_per_path() {
        let profile = read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 3, "prefixOffset": [0, 1, 1], "frame": [0, 1, 2]},
                    "frameTable": {"length": 3, "func": [0, 1, 2]},
                    "funcTable": {"length": 3, "name": [0, 1, 2]},
                    "stringArray": ["root", "middle", "leaf"]
                },
                "threads": [{"name": "t", "samples": {"stack": [2, 1], "weight": [5, 2]}}]
            }"#,
        )
        .unwrap();
        let query = Query {
            filter: Some(Filter::parse("name == root or name == leaf").unwrap()),
            ..Query::default()
        };
        assert_eq!(
            folded(&profile, &no_symbols(), &query).unwrap(),
            "root 2\nroot;leaf 5\n"
        );
        let self_query = Query {
            self_time: true,
            ..query.clone()
        };
        assert_eq!(
            folded(&profile, &no_symbols(), &self_query).unwrap(),
            "leaf 5\nroot 2\n"
        );
        let none = Query {
            filter: Some(Filter::parse("name == absent").unwrap()),
            ..Query::default()
        };
        assert_eq!(folded(&profile, &no_symbols(), &none).unwrap(), "");
    }

    #[test]
    fn folded_keys_by_names_so_a_semicolon_in_a_name_does_not_merge() {
        // Two samples whose joined lines are both `a;b;c`: one is the path
        // a;b -> c, the other a -> b;c. They are different stacks.
        let profile = read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 4, "prefixOffset": [0, 1, 0, 1], "frame": [0, 1, 2, 3]},
                    "frameTable": {"length": 4, "func": [0, 1, 2, 3]},
                    "funcTable": {"length": 4, "name": [0, 1, 2, 3]},
                    "stringArray": ["a;b", "c", "a", "b;c"]
                },
                "threads": [{"name": "t", "samples": {"stack": [1, 3], "weight": [2, 3]}}]
            }"#,
        )
        .unwrap();
        let text = folded(&profile, &no_symbols(), &Query::default()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, ["a;b;c 3", "a;b;c 2"]);
    }

    fn diff_profile(names: &[&str], weights: &[f64]) -> crate::profile::Profile {
        let count = names.len();
        let names: Vec<String> = names.iter().map(|name| format!("\"{name}\"")).collect();
        let indexes: Vec<String> = (0..count).map(|index| index.to_string()).collect();
        let indexes = indexes.join(",");
        let zeros = vec!["0"; count].join(",");
        let weights: Vec<String> = weights.iter().map(f64::to_string).collect();
        read_profile(
            format!(
                r#"{{
                    "shared": {{
                        "stackTable": {{"length": {count}, "prefixOffset": [{zeros}], "frame": [{indexes}]}},
                        "frameTable": {{"length": {count}, "func": [{indexes}]}},
                        "funcTable": {{"length": {count}, "name": [{indexes}]}},
                        "stringArray": [{}]
                    }},
                    "threads": [{{"name": "t", "samples": {{"stack": [{indexes}], "weight": [{}]}}}}]
                }}"#,
                names.join(","),
                weights.join(","),
            )
            .as_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn diff_matches_by_name_and_shares_each_side_by_its_own_total() {
        let base = diff_profile(
            &["grown", "shrunk", "only_base", "flat"],
            &[2.0, 5.0, 1.0, 2.0],
        );
        let new = diff_profile(
            &["grown", "shrunk", "only_new", "flat"],
            &[8.0, 3.0, 5.0, 4.0],
        );
        let rows = diff(&base, &no_symbols(), &new, &no_symbols(), &Query::default()).unwrap();
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["only_new", "grown", "flat", "only_base", "shrunk"]);
        let row = |name: &str| rows.iter().find(|row| row.name == name).unwrap();
        assert_eq!(row("grown").base, Weight::new(2.0));
        assert_eq!(row("grown").new, Weight::new(8.0));
        assert_eq!(row("grown").delta, Weight::new(6.0));
        assert!((row("grown").change - 0.2).abs() < 1e-12);
        assert_eq!(row("shrunk").delta, Weight::new(-2.0));
        assert!((row("shrunk").change + 0.35).abs() < 1e-12);
        assert_eq!(row("only_new").base, Weight::ZERO);
        assert_eq!(row("only_new").new, Weight::new(5.0));
        assert!((row("only_new").change - 0.25).abs() < 1e-12);
        assert_eq!(row("only_base").new, Weight::ZERO);
        assert_eq!(row("only_base").delta, Weight::new(-1.0));
        assert!((row("only_base").change + 0.1).abs() < 1e-12);
        // The run got twice as long, but flat kept its share: exactly flat.
        assert_eq!(row("flat").delta, Weight::new(2.0));
        assert_eq!(row("flat").change, 0.0);
    }

    #[test]
    fn a_diff_between_units_is_refused_as_a_usage_error() {
        let empty = read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 0, "prefixOffset": [], "frame": []},
                    "frameTable": {"length": 0, "func": []},
                    "funcTable": {"length": 0, "name": []},
                    "stringArray": []
                },
                "threads": []
            }"#,
        )
        .unwrap();
        assert!(matches!(
            diff(
                &profile(),
                &no_symbols(),
                &empty,
                &no_symbols(),
                &Query::default()
            ),
            Err(Error::Usage(_))
        ));
    }

    fn tree_profile() -> crate::profile::Profile {
        read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 4, "prefixOffset": [0, 1, 1, 3], "frame": [0, 1, 2, 3]},
                    "frameTable": {"length": 4, "func": [0, 1, 2, 3]},
                    "funcTable": {"length": 4, "name": [0, 1, 2, 3]},
                    "stringArray": ["A", "B", "C", "D"]
                },
                "threads": [{"name": "t", "samples": {"stack": [2, 3, 1], "weight": [5, 2, 1]}}]
            }"#,
        )
        .unwrap()
    }

    fn node<'a>(nodes: &'a [TreeNode], name: &str) -> &'a TreeNode {
        nodes
            .iter()
            .find(|node| node.name == name)
            .unwrap_or_else(|| panic!("no node {name}"))
    }

    fn self_sum(nodes: &[TreeNode]) -> f64 {
        nodes
            .iter()
            .map(|node| node.self_weight.get() + self_sum(&node.children))
            .sum()
    }

    #[test]
    fn a_callee_tree_expands_down_from_the_matched_frames() {
        let query = Query {
            filter: Some(Filter::parse("name == A").unwrap()),
            ..Query::default()
        };
        let tree = tree(
            &tree_profile(),
            &no_symbols(),
            &query,
            Direction::Callees,
            2,
        )
        .unwrap();
        assert_eq!(tree.roots.len(), 1);
        let root = &tree.roots[0];
        assert_eq!(root.name, "A");
        // A is the innermost kept frame in every sample, so all self is A's,
        // even though the walk keeps expanding below it.
        assert_eq!(root.self_weight, Weight::new(8.0));
        assert_eq!(root.total_weight, Weight::new(8.0));
        let names: Vec<&str> = root
            .children
            .iter()
            .map(|node| node.name.as_str())
            .collect();
        assert_eq!(names, ["B", "D"]);
        let b = node(&root.children, "B");
        assert_eq!(b.self_weight, Weight::ZERO);
        assert_eq!(b.total_weight, Weight::new(6.0));
        let d = node(&root.children, "D");
        assert_eq!(d.self_weight, Weight::ZERO);
        assert_eq!(d.total_weight, Weight::new(2.0));
        let c = node(&b.children, "C");
        assert_eq!(c.self_weight, Weight::ZERO);
        assert_eq!(c.total_weight, Weight::new(5.0));
    }

    #[test]
    fn a_broad_filter_walks_each_sample_once_and_keeps_its_self() {
        let profile = profile();
        let query = Query {
            filter: Some(Filter::parse("name !~ zzz").unwrap()),
            ..Query::default()
        };
        let callees = tree(&profile, &no_symbols(), &query, Direction::Callees, 10).unwrap();
        // Everything hangs off the outermost frame, not one root per matched
        // frame.
        assert_eq!(callees.roots.len(), 1);
        assert_eq!(callees.roots[0].name, "main");
        assert_eq!(self_sum(&callees.roots), profile.total_weight().get());
        let callers = tree(&profile, &no_symbols(), &query, Direction::Callers, 10).unwrap();
        assert_eq!(self_sum(&callers.roots), profile.total_weight().get());
    }

    #[test]
    fn a_caller_tree_puts_self_on_the_innermost_kept_frame() {
        // B calls A, and only A matches.
        let profile = read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 2, "prefixOffset": [0, 1], "frame": [0, 1]},
                    "frameTable": {"length": 2, "func": [0, 1]},
                    "funcTable": {"length": 2, "name": [0, 1]},
                    "stringArray": ["A", "B"]
                },
                "threads": [{"name": "t", "samples": {"stack": [1], "weight": [5]}}]
            }"#,
        )
        .unwrap();
        let query = Query {
            filter: Some(Filter::parse("name == A").unwrap()),
            ..Query::default()
        };
        let rows = rows(&profile, &no_symbols(), &query).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "A");
        assert_eq!(rows[0].self_weight, Weight::new(5.0));
        // The caller tree agrees: A is its root and owns the self.
        let tree = tree(&profile, &no_symbols(), &query, Direction::Callers, 5).unwrap();
        assert_eq!(tree.roots.len(), 1);
        assert_eq!(tree.roots[0].name, "A");
        assert_eq!(tree.roots[0].self_weight, Weight::new(5.0));
    }

    #[test]
    fn self_time_in_a_tree_stops_at_the_innermost_kept_frame() {
        let query = Query {
            self_time: true,
            filter: Some(Filter::parse("name == A").unwrap()),
            ..Query::default()
        };
        let tree = tree(
            &tree_profile(),
            &no_symbols(),
            &query,
            Direction::Callees,
            5,
        )
        .unwrap();
        assert_eq!(tree.roots.len(), 1);
        assert_eq!(tree.roots[0].name, "A");
        assert_eq!(tree.roots[0].self_weight, Weight::new(8.0));
        assert!(tree.roots[0].children.is_empty());
    }

    #[test]
    fn a_caller_tree_expands_up_and_self_needs_the_root() {
        let query = Query {
            filter: Some(Filter::parse("name == C").unwrap()),
            ..Query::default()
        };
        let tree = tree(
            &tree_profile(),
            &no_symbols(),
            &query,
            Direction::Callers,
            2,
        )
        .unwrap();
        assert_eq!(tree.roots.len(), 1);
        let root = &tree.roots[0];
        assert_eq!(root.name, "C");
        assert_eq!(root.self_weight, Weight::new(5.0));
        assert_eq!(root.total_weight, Weight::new(5.0));
        let b = node(&root.children, "B");
        // The one sample whose innermost frame is B never passes through C,
        // so it is not B's self here, even though it is B's self in the run.
        assert_eq!(b.self_weight, Weight::ZERO);
        assert_eq!(b.total_weight, Weight::new(5.0));
        let a = node(&b.children, "A");
        assert_eq!(a.self_weight, Weight::ZERO);
        assert_eq!(a.total_weight, Weight::new(5.0));
    }

    #[test]
    fn a_tree_with_no_filter_starts_at_the_stack_roots() {
        let tree = tree(
            &tree_profile(),
            &no_symbols(),
            &Query::default(),
            Direction::Callees,
            0,
        )
        .unwrap();
        assert_eq!(tree.roots.len(), 1);
        assert_eq!(tree.roots[0].name, "A");
        assert_eq!(tree.roots[0].total_weight, Weight::new(8.0));
        assert!(tree.roots[0].children.is_empty());
    }

    #[test]
    fn a_recursive_caller_walk_stops_at_the_depth() {
        // A <- B <- A: the frame repeats two levels up.
        let profile = read_profile(
            br#"{
                "shared": {
                    "stackTable": {"length": 3, "prefixOffset": [0, 1, 1], "frame": [0, 1, 0]},
                    "frameTable": {"length": 2, "func": [0, 1]},
                    "funcTable": {"length": 2, "name": [0, 1]},
                    "stringArray": ["A", "B"]
                },
                "threads": [{"name": "t", "samples": {"stack": [2], "weight": [5]}}]
            }"#,
        )
        .unwrap();
        let query = Query {
            filter: Some(Filter::parse("name == A").unwrap()),
            ..Query::default()
        };
        // A depth far past the chain must terminate at the root of the stack.
        let tree = tree(&profile, &no_symbols(), &query, Direction::Callers, 100).unwrap();
        assert_eq!(tree.roots.len(), 1);
        let root = &tree.roots[0];
        assert_eq!(root.name, "A");
        // The sample passes through the root once, however many A nodes it
        // meets on the way.
        assert_eq!(root.total_weight, Weight::new(5.0));
        let b = node(&root.children, "B");
        let a = node(&b.children, "A");
        assert_eq!(a.total_weight, Weight::new(5.0));
        assert_eq!(a.self_weight, Weight::ZERO);
        assert!(a.children.is_empty());
    }
}
