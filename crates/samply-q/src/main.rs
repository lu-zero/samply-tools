//! `samply-q`: ask a samply profile what it holds.
//!
//! Exit codes mean something, so a CI script can tell the cases apart:
//! `0` the query ran, `1` `--fail-on-regression` found a regression, `2`
//! something went wrong (a bad command line, an unreadable profile, a hole
//! in the engine).

mod cli;
mod out;
mod run;

use std::process::ExitCode;

use samply_profile::completion_shell;
use winnow_args::Args;

use crate::cli::Cli;
use crate::run::Outcome;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();

    // Before `parse`: these are not flags any command declares.
    if let Some(answer) = Cli::completion_request(&args) {
        print!("{answer}");
        return ExitCode::SUCCESS;
    }
    if let Some(shell) = completion_shell(&args) {
        print!("{}", Cli::completion_script(shell));
        return ExitCode::SUCCESS;
    }

    match run::run(Cli::parse()) {
        Ok(Outcome::Ok) => ExitCode::SUCCESS,
        Ok(Outcome::Regressed) => ExitCode::from(1),
        Err(error) => {
            eprintln!("samply-q: {error}");
            ExitCode::from(2)
        }
    }
}
