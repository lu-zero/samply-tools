//! `samply-tui`: browse what a samply profile recorded.

mod app;
mod cli;
mod run;

use std::process::ExitCode;

use samply_profile::completion_shell;
use winnow_args::Args;

use crate::cli::Cli;

/// `0` if the terminal ran, `2` for anything that stopped it: the terminal has
/// no "regressed" answer to give `1`.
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
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("samply-tui: {error}");
            ExitCode::from(2)
        }
    }
}
