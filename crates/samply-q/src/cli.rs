//! The `samply-q` command line.

use std::path::PathBuf;

use samply_profile::{Direction, GroupBy, Percent, SortKey, SymbolMode};
use winnow_args::{Args, Subcommand, ValueEnum};

/// Query a samply profile: self and total time, call trees, diffs, folded
/// stacks.
#[derive(Args, Debug)]
#[arg(
    name = "samply-q",
    version,
    about = "Query a samply profile: self and total time, trees, diffs, folded stacks.",
    example(
        "samply-q top --sort self -n 20 run.jslb.gz",
        header = "The hottest functions"
    ),
    example(
        "samply-q diff old.jslb.gz new.jslb.gz --by symbol --threshold 2%",
        header = "What a change cost"
    ),
    example("samply-q fold run.jslb.gz > out.folded", header = "Folded stacks")
)]
pub struct Cli {
    #[arg(flatten)]
    pub global: Global,
    #[arg(subcommand)]
    pub command: Command,
}

/// Flags every query takes.
#[derive(Args, Debug)]
pub struct Global {
    /// Output format.
    #[arg(short, long, global, default = "table")]
    pub format: OutputFormat,
    /// Where function names come from.
    #[arg(long, global, value_name = "MODE", default = "auto")]
    pub symbols: SymbolMode,
    /// Write to this file instead of standard output.
    #[arg(short, long, global, value_name = "FILE")]
    pub output: Option<PathBuf>,
    /// When to color the table.
    ///
    /// Only the human table is colored; tsv, csv and json are never.
    #[arg(long, global, value_name = "WHEN", default = "auto")]
    pub color: ColorWhen,
    /// Do not print a header line.
    #[arg(long, global)]
    pub no_header: bool,
    /// Print less (repeat for silence).
    #[arg(short, long, global, count)]
    pub quiet: u8,
    /// Print the query before running it.
    #[arg(short, long, global)]
    pub verbose: bool,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// The hottest frames.
    #[arg(alias = "t")]
    Top(Top),
    /// Sums grouped by one attribute.
    Stat(Stat),
    /// Expand a call tree from the frames a filter matches.
    Tree(Tree),
    /// Attribute time to one frame's callers or callees.
    Attr(Attr),
    /// Compare two profiles.
    Diff(Diff),
    /// Folded stacks, for inferno or speedscope.
    Fold(Fold),
}

#[derive(Args, Debug)]
pub struct Top {
    /// Order the rows by this column.
    #[arg(short, long, value_name = "KEY", default = "total")]
    pub sort: SortKey,
    /// How many rows.
    #[arg(short = 'n', long, value_name = "N", default = "20")]
    pub limit: usize,
    /// Keep only frames matching FILTER (`=~` is a substring, not a regex).
    #[arg(long = "match", value_name = "FILTER")]
    pub matcher: Option<String>,
    /// The profile.
    #[arg(positional, value_name = "PROFILE")]
    pub profile: PathBuf,
}

#[derive(Args, Debug)]
pub struct Stat {
    /// Group by this attribute.
    #[arg(short, long, value_name = "ATTR", default = "symbol")]
    pub group_by: GroupBy,
    /// Count self time instead of total time.
    #[arg(long = "self")]
    pub self_time: bool,
    /// Order the rows by this column.
    #[arg(short, long, value_name = "KEY", default = "total")]
    pub sort: SortKey,
    /// Keep only frames matching FILTER (`=~` is a substring, not a regex).
    #[arg(long = "match", value_name = "FILTER")]
    pub matcher: Option<String>,
    /// The profile.
    #[arg(positional, value_name = "PROFILE")]
    pub profile: PathBuf,
}

#[derive(Args, Debug)]
pub struct Tree {
    /// Which frames to expand from.
    #[arg(long = "match", value_name = "FILTER")]
    pub matcher: Option<String>,
    /// Whether to show what the matched frames call, or who called them.
    #[arg(long, value_name = "WAY", default = "callees")]
    pub direction: Direction,
    /// How many levels to expand.
    #[arg(short, long, value_name = "N", default = "5")]
    pub depth: usize,
    /// Name tree nodes by this attribute.
    #[arg(short, long, value_name = "ATTR", default = "symbol")]
    pub group_by: GroupBy,
    /// The profile.
    #[arg(positional, value_name = "PROFILE")]
    pub profile: PathBuf,
}

#[derive(Args, Debug)]
pub struct Attr {
    /// Restrict the samples the query runs over (`=~` is a substring, not a regex).
    #[arg(long = "where", value_name = "FILTER")]
    pub predicate: Option<String>,
    /// Attribute self time rather than total time.
    #[arg(long = "self")]
    pub self_time: bool,
    /// Print the total rather than the breakdown.
    #[arg(long)]
    pub sum: bool,
    /// Split by this attribute.
    #[arg(short, long, value_name = "ATTR", default = "symbol")]
    pub group_by: GroupBy,
    /// The profile.
    #[arg(positional, value_name = "PROFILE")]
    pub profile: PathBuf,
}

#[derive(Args, Debug)]
pub struct Diff {
    /// The baseline.
    #[arg(positional, value_name = "BASE")]
    pub base: PathBuf,
    /// The profile to compare against it.
    #[arg(positional, value_name = "NEW")]
    pub new: PathBuf,
    /// What to match rows on.
    #[arg(short, long, value_name = "ATTR", default = "symbol")]
    pub by: GroupBy,
    /// Report rows that moved by more than this share of the total.
    #[arg(short, long, value_name = "PCT", default = "0%")]
    pub threshold: Percent,
    /// Fail when a row grew by more than this share of the total.
    ///
    /// Judged on every row, not on the ones `--threshold` shows.
    #[arg(long, value_name = "PCT", default = "0%")]
    pub regression_threshold: Percent,
    /// Exit non-zero when a row grew by more than the threshold.
    #[arg(long)]
    pub fail_on_regression: bool,
    /// Order by the change in share, rather than the largest weight.
    #[arg(long)]
    pub by_delta: bool,
    /// Keep only frames matching FILTER (`=~` is a substring, not a regex).
    #[arg(long = "match", value_name = "FILTER")]
    pub matcher: Option<String>,
}

#[derive(Args, Debug)]
pub struct Fold {
    /// Fold self time only.
    #[arg(long = "self")]
    pub self_time: bool,
    /// Fold only the subtree below frames matching this filter.
    #[arg(long = "match", value_name = "FILTER")]
    pub matcher: Option<String>,
    /// The profile.
    #[arg(positional, value_name = "PROFILE")]
    pub profile: PathBuf,
}

/// When output is colored.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[arg(rename_all = "kebab-case")]
pub enum ColorWhen {
    /// When standard output is a terminal and `NO_COLOR` is unset.
    #[default]
    Auto,
    /// Always, even into a pipe.
    Always,
    /// Never.
    Never,
}

/// How rows are written.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[arg(rename_all = "kebab-case")]
pub enum OutputFormat {
    /// Aligned columns for a terminal.
    #[default]
    Table,
    /// Tab-separated, one header line.
    Tsv,
    /// Comma-separated, one header line.
    Csv,
    /// One JSON document: the unit, the total and the rows.
    Json,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &[&str]) -> Cli {
        Cli::parse_from(line).unwrap()
    }

    #[test]
    fn a_query_names_its_profile_last() {
        let cli = parse(&["top", "--sort", "self", "-n", "5", "run.jslb.gz"]);
        assert_eq!(cli.global.format, OutputFormat::Table);
        let Command::Top(top) = cli.command else {
            panic!("not top")
        };
        assert_eq!(top.sort, SortKey::SelfTime);
        assert_eq!(top.limit, 5);
        assert_eq!(top.profile, std::path::Path::new("run.jslb.gz"));
    }

    #[test]
    fn a_global_flag_parses_on_either_side_of_the_subcommand() {
        let cli = parse(&["stat", "-f", "tsv", "--group-by", "dso", "p.jslb"]);
        assert_eq!(cli.global.format, OutputFormat::Tsv);
        let Command::Stat(stat) = cli.command else {
            panic!("not stat")
        };
        assert_eq!(stat.group_by, GroupBy::Dso);
    }

    #[test]
    fn a_negative_name_is_a_word_after_the_separator() {
        let cli = parse(&["fold", "--", "-weird.jslb"]);
        let Command::Fold(fold) = cli.command else {
            panic!("not fold")
        };
        assert_eq!(fold.profile, std::path::Path::new("-weird.jslb"));
    }

    #[test]
    fn a_non_numeric_depth_is_a_loud_error() {
        let error = Cli::parse_from(["tree", "--depth", "deep", "p.jslb"]).unwrap_err();
        assert!(error.to_string().contains("--depth"), "{error}");
    }

    #[test]
    fn a_choice_is_checked_against_the_engine_vocabulary() {
        let error = Cli::parse_from(["stat", "--group-by", "inlined", "p.jslb"]).unwrap_err();
        assert!(error.to_string().contains("symbol"), "{error}");
    }

    #[test]
    fn a_missing_profile_is_an_error() {
        let error = Cli::parse_from(["stat"]).unwrap_err();
        assert!(error.to_string().contains("PROFILE"), "{error}");
    }
}
