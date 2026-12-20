//! The `samply-tui` command line.

use std::ffi::OsString;
use std::path::PathBuf;

use samply_profile::{HumanDuration, SymbolMode};
use winnow_args::{Args, Subcommand};

/// Browse a samply profile: rows, call tree, flame bars, details.
#[derive(Args, Debug)]
#[arg(
    name = "samply-tui",
    version,
    about = "Browse a samply profile in the terminal.",
    example("samply-tui load run.jslb.gz", header = "Open a profile"),
    example(
        "samply-tui record -- ./app --bench",
        header = "Record a command, then open it"
    ),
    example(
        "samply-tui attach 1234 -s 10",
        header = "Record a running process for ten seconds"
    )
)]
pub struct Cli {
    #[arg(flatten)]
    pub global: Global,
    #[arg(subcommand)]
    pub command: Mode,
}

/// Flags every mode takes.
#[derive(Args, Debug)]
pub struct Global {
    /// Where function names come from.
    #[arg(long, global, value_name = "MODE", default = "auto")]
    pub symbols: SymbolMode,
    /// Sampling frequency, in Hz.
    #[arg(short, long, global, value_name = "HZ", default = "1000")]
    pub rate: u32,
    /// Keep the profile here instead of the cache directory.
    #[arg(short, long, global, value_name = "FILE")]
    pub output: Option<PathBuf>,
    /// Print less.
    #[arg(short, long, global, count)]
    pub quiet: u8,
}

#[derive(Subcommand, Debug)]
pub enum Mode {
    /// Open an existing profile.
    #[arg(alias = "open")]
    Load(Load),
    /// Record a command, then open it.
    Record(Record),
    /// Record an already running process, then open it.
    Attach(Attach),
}

#[derive(Args, Debug)]
pub struct Load {
    /// The profile.
    #[arg(positional, value_name = "PROFILE")]
    pub profile: PathBuf,
}

#[derive(Args, Debug)]
pub struct Record {
    /// Sample only user code (not supported: samply has no such flag yet).
    #[arg(long)]
    pub user_only: bool,
    /// Write the symbol names beside the profile, so it opens without a server.
    #[arg(long)]
    pub presymbolicate: bool,
    /// Stop after this long.
    #[arg(short, long, value_name = "DURATION")]
    pub seconds: Option<HumanDuration>,
    /// Change to this directory before starting the command.
    #[arg(short = 'C', long, value_name = "DIR")]
    pub directory: Option<PathBuf>,
    /// The command to record and its argument, after `--`.
    #[arg(positional, required, double_dash = "required", value_name = "CMD")]
    pub command: Vec<OsString>,
}

#[derive(Args, Debug)]
pub struct Attach {
    /// The process to attach to.
    #[arg(positional, value_name = "PID")]
    pub pid: u32,
    /// How long to record for.
    #[arg(short, long, value_name = "DURATION", default = "10")]
    pub seconds: HumanDuration,
    /// Sample only user code (not supported: samply has no such flag yet).
    #[arg(long)]
    pub user_only: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &[&str]) -> Cli {
        Cli::parse_from(line).unwrap()
    }

    #[test]
    fn record_takes_every_word_after_the_separator() {
        let cli = parse(&["record", "--", "./app", "--bench", "-v"]);
        let Mode::Record(record) = cli.command else {
            panic!("not record")
        };
        assert_eq!(
            record.command,
            [
                OsString::from("./app"),
                OsString::from("--bench"),
                OsString::from("-v")
            ]
        );
        assert_eq!(record.seconds, None);
    }

    #[test]
    fn record_needs_the_separator_and_a_command() {
        let error = Cli::parse_from(["record", "./app"]).unwrap_err();
        assert!(error.to_string().contains("--"), "{error}");

        let error = Cli::parse_from(["record"]).unwrap_err();
        assert!(error.to_string().contains("CMD"), "{error}");
    }

    #[test]
    fn a_global_flag_parses_on_either_side_of_the_subcommand() {
        let cli = parse(&["load", "p.jslb", "--symbols", "none"]);
        assert_eq!(cli.global.symbols, SymbolMode::None);
        let Mode::Load(load) = cli.command else {
            panic!("not load")
        };
        assert_eq!(load.profile, std::path::Path::new("p.jslb"));
    }

    #[test]
    fn a_duration_takes_a_unit() {
        let cli = parse(&["attach", "1234", "-s", "500ms"]);
        let Mode::Attach(attach) = cli.command else {
            panic!("not attach")
        };
        assert_eq!(attach.seconds.as_secs_f64(), 0.5);
        assert_eq!(attach.pid, 1234);
    }

    #[test]
    fn attaching_defaults_to_ten_seconds() {
        let cli = parse(&["attach", "1"]);
        let Mode::Attach(attach) = cli.command else {
            panic!("not attach")
        };
        assert_eq!(attach.seconds.as_secs_f64(), 10.0);
    }

    #[test]
    fn a_mode_is_required() {
        let error = Cli::parse_from::<_, &str>([]).unwrap_err();
        assert!(error.to_string().contains("subcommand"), "{error}");
    }
}
