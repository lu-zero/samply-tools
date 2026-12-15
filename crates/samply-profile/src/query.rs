//! The query vocabulary: what a row is grouped by, ordered by, and how a call
//! tree is walked.
//!
//! These are the engine's concepts, not the command line's, but they derive
//! [`ValueEnum`] here so that `--group-by dso` and `GroupBy::Dso` are one
//! definition.

use std::cmp::Ordering;
use std::collections::HashMap;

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
pub fn rows(profile: &Profile, query: &Query) -> Result<Vec<Row>, Error> {
    let mut rows = fold(profile, query)?;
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
pub fn total(profile: &Profile, query: &Query) -> Result<Row, Error> {
    // A limit trims the breakdown, not the total: every kept sample is summed.
    let rows = fold(profile, query)?;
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
fn fold(profile: &Profile, query: &Query) -> Result<Vec<Row>, Error> {
    if query.filter.is_some() {
        return Err(Error::Unimplemented("the filter grammar"));
    }

    let mut groups: HashMap<&str, Row> = HashMap::new();
    for sample in profile.samples() {
        // A sample with a null stack has no frame to attribute, so it adds to
        // no row: not to self, not to total, and not to any group's count.
        let Some(mut stack) = sample.stack else {
            continue;
        };
        // A group counts a sample once, however many times its name appears in
        // the stack: a recursive function is one row, not one per call. The
        // stack is short, so a linear scan is cheaper than a set.
        let mut seen: Vec<&str> = Vec::new();
        let mut innermost = true;
        while let Some(frame) = profile.stack_frame(stack) {
            let name = group_name(profile, query.group_by, sample.thread, frame);
            let row = groups.entry(name).or_insert_with(|| Row {
                name: name.to_owned(),
                self_weight: Weight::ZERO,
                total_weight: Weight::ZERO,
                samples: 0,
            });
            if !seen.contains(&name) {
                seen.push(name);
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
            let Some(parent) = profile.stack_parent(stack) else {
                break;
            };
            stack = parent;
        }
    }

    let mut rows: Vec<Row> = groups.into_values().collect();
    sort_rows(&mut rows, query.sort);
    Ok(rows)
}

/// The name `frame` groups under, for the attribute `group_by` picks.
fn group_name(profile: &Profile, group_by: GroupBy, thread: usize, frame: u32) -> &str {
    match group_by {
        GroupBy::Symbol => profile.frame_name(frame),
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
///
/// Every group of either profile comes back, including the ones that did not
/// move, and `change` is the difference in share of each profile's own total
/// (so differing durations compare fairly). Ordering and any display
/// threshold belong to the caller: a regression gate must see the rows the
/// display threw away.
pub fn diff(base: &Profile, new: &Profile, _query: &Query) -> Result<Vec<DiffRow>, Error> {
    if base.unit() != new.unit() {
        return Err(Error::Usage(format!(
            "the profiles count different units ({} and {})",
            base.unit(),
            new.unit()
        )));
    }
    // TODO: group both sides, match rows by name.
    Err(Error::Unimplemented("comparing two profiles"))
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

    fn rows_by(query: Query) -> Vec<(String, f64, f64, u64)> {
        rows(&profile(), &query)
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
        let rows = rows(&profile, &Query::default()).unwrap();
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
            rows(&offset, &Query::default()).unwrap(),
            rows(&prefix, &Query::default()).unwrap()
        );
    }

    #[test]
    fn total_sums_the_rows_without_grouping() {
        let profile = profile();
        let total = total(&profile, &Query::default()).unwrap();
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
        let total = total(&profile(), &query).unwrap();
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
        assert!(rows(&profile, &Query::default()).unwrap().is_empty());
        let total = total(&profile, &Query::default()).unwrap();
        assert_eq!(total.self_weight, Weight::ZERO);
        assert_eq!(total.total_weight, Weight::ZERO);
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
        assert!(rows(&profile, &Query::default()).unwrap().is_empty());
        let total = total(&profile, &Query::default()).unwrap();
        assert_eq!(total.name, "total");
        assert_eq!(total.total_weight, Weight::ZERO);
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
            diff(&profile(), &empty, &Query::default()),
            Err(Error::Usage(_))
        ));
    }

    #[test]
    fn a_filter_is_refused_rather_than_ignored() {
        let query = Query {
            filter: Some(Filter::parse("name =~ /malloc/").unwrap()),
            ..Query::default()
        };
        assert!(matches!(
            rows(&profile(), &query),
            Err(Error::Unimplemented("the filter grammar"))
        ));
        assert!(matches!(
            total(&profile(), &query),
            Err(Error::Unimplemented("the filter grammar"))
        ));
    }
}
