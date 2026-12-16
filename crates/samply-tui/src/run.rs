//! Opening, recording, and what the terminal does with a profile.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;

use ratatui::crossterm::event;
use samply_profile::profile::{Error, Source};
use samply_profile::symbols;

use crate::app::App;
use crate::cli::{Attach, Cli, Global, Load, Mode, Record};

/// Run `cli`.
pub fn run(cli: Cli) -> Result<(), Error> {
    let Cli { global, command } = cli;
    match command {
        Mode::Load(args) => load(&global, args),
        Mode::Record(args) => record(&global, args),
        Mode::Attach(args) => attach(&global, args),
    }
}

fn load(global: &Global, args: Load) -> Result<(), Error> {
    if global.output.is_some() {
        return Err(Error::Usage(
            "load opens an existing profile; `--output` belongs to record and attach".to_owned(),
        ));
    }
    browse(global, args.profile)
}

/// Open `profile` and run the terminal on it.
///
/// `--output` is not checked here: `record` and `attach` have already written
/// the file it names, and they hand it to the same browser.
fn browse(global: &Global, profile: PathBuf) -> Result<(), Error> {
    if global.quiet == 0 {
        eprintln!("Reading {}", profile.display());
    }
    let source = Source::open(profile)?;
    app(global, source)
}

/// The terminal itself.
///
/// A browser needs a terminal to draw in and to read keys from; with either
/// redirected, say so instead of writing escape codes into a file or waiting
/// for keys that never come.
fn app(global: &Global, source: Source) -> Result<(), Error> {
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        return Err(Error::Usage(
            "the terminal interface needs a terminal (stdin and stdout must be a tty)".to_owned(),
        ));
    }
    let path = source.path().to_path_buf();
    let symbols = symbols::attach(&source, global.symbols)?;
    // Moved, not cloned: a 300k-sample profile is not worth two copies.
    let mut app = App::new(path, source.into_profile(), symbols);
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, &mut app);
    ratatui::restore();
    result
}

/// Draw, wait for a key, repeat until the app says to leave.
fn event_loop(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> Result<(), Error> {
    loop {
        terminal.draw(|frame| app.draw(frame))?;
        let event = event::read()?;
        let event::Event::Key(key) = event else {
            continue;
        };
        if app.key(key) {
            return Ok(());
        }
    }
}

/// Record a command, then open what it wrote.
fn record(global: &Global, args: Record) -> Result<(), Error> {
    only_user_code(args.user_only)?;
    let profile = global
        .output
        .clone()
        .unwrap_or_else(|| cache_profile("record"));

    prepare(&profile)?;
    let mut samply = Command::new("samply");
    samply
        .arg("record")
        .arg("--save-only")
        .arg("--output")
        .arg(&profile)
        .arg("--rate")
        .arg(global.rate.to_string());

    if let Some(seconds) = args.seconds {
        samply.arg("--duration").arg(seconds_arg(seconds));
    }
    if args.presymbolicate {
        samply.arg("--presymbolicate");
    }
    if let Some(directory) = &args.directory {
        samply.current_dir(directory);
    }
    samply.arg("--").args(&args.command);

    run_samply(&mut samply)?;
    browse(global, profile)
}

/// Record a running process, then open what it wrote.
///
/// samply serves a finished file only, so this is one recording window, not a
/// live view: the profile appears when the window closes.
fn attach(global: &Global, args: Attach) -> Result<(), Error> {
    only_user_code(args.user_only)?;
    let profile = global
        .output
        .clone()
        .unwrap_or_else(|| cache_profile(&format!("attach-{}", args.pid)));

    prepare(&profile)?;
    let mut samply = Command::new("samply");
    samply
        .arg("record")
        .arg("--save-only")
        .arg("--output")
        .arg(&profile)
        .arg("--rate")
        .arg(global.rate.to_string())
        .arg("--pid")
        .arg(args.pid.to_string())
        .arg("--duration")
        .arg(seconds_arg(args.seconds));

    run_samply(&mut samply)?;
    browse(global, profile)
}

/// `--user-only` is not samply's: it samples the kernel unconditionally, which
/// needs `perf_event_paranoid <= 1`. Say so instead of failing at the syscall.
fn only_user_code(user_only: bool) -> Result<(), Error> {
    if user_only {
        return Err(Error::Usage(
            "`--user-only`: samply has no such flag; set `kernel.perf_event_paranoid` to 1"
                .to_owned(),
        ));
    }
    Ok(())
}

/// The profile a recording writes when no `--output` says otherwise.
///
/// The name is unique per run: two recordings, or two open terminals, must not
/// overwrite each other's profile.
fn cache_profile(tag: &str) -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("samply-tui")
        .join(format!("{}.jslb.gz", unique_tag(tag)))
}

/// `tag`, the process, the clock and a serial: a name no other run takes.
fn unique_tag(tag: &str) -> String {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("{tag}-{}-{nanos}-{serial}", std::process::id())
}

/// Make the directory the profile will be written into.
fn prepare(profile: &Path) -> Result<(), Error> {
    let Some(directory) = profile.parent() else {
        return Ok(());
    };
    if directory.as_os_str().is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(directory).map_err(|source| Error::Io {
        path: directory.to_path_buf(),
        source,
    })
}

/// `--duration` counts seconds, and takes them as a number.
fn seconds_arg(seconds: samply_profile::HumanDuration) -> String {
    format!("{:.3}", seconds.as_secs_f64())
}

/// Run the `samply` we built and wait for it.
///
/// Its stdio is inherited, so the recorder's own progress and the recorded
/// command's output go where the user would see them. A non-zero exit is
/// reported, not turned into a missing profile error later.
fn run_samply(samply: &mut Command) -> Result<(), Error> {
    let program = samply.get_program().to_string_lossy().into_owned();
    match samply.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(Error::Usage(format!(
            "`{program} record` exited with {status}"
        ))),
        Err(source) => Err(Error::Io {
            path: PathBuf::new(),
            source: std::io::Error::new(source.kind(), format!("running `{program}`: {source}")),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winnow_args::Args;

    #[test]
    fn a_profile_lands_under_the_cache_directory() {
        let one = cache_profile("1234");
        let other = cache_profile("1234");
        assert!(
            one.parent().unwrap().ends_with("samply-tui"),
            "{}",
            one.display()
        );
        let name = one.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("1234-"), "{name}");
        assert!(name.ends_with(".jslb.gz"), "{name}");
        assert_ne!(one, other, "two recordings keep separate files");
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_fails_is_an_error_that_says_so() {
        let mut ok = Command::new("sh");
        ok.args(["-c", "exit 0"]);
        assert!(run_samply(&mut ok).is_ok());

        let mut bad = Command::new("sh");
        bad.args(["-c", "exit 3"]);
        let error = run_samply(&mut bad).unwrap_err();
        assert!(error.to_string().contains("exited"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_recorder_names_the_program() {
        let mut missing = Command::new("samply-no-such-program");
        let error = run_samply(&mut missing).unwrap_err();
        assert!(
            error.to_string().contains("samply-no-such-program"),
            "{error}"
        );
    }

    #[test]
    fn only_the_user_flag_is_refused_by_name() {
        assert!(only_user_code(false).is_ok());
        let error = only_user_code(true).unwrap_err();
        assert!(error.to_string().contains("user-only"), "{error}");
    }

    #[test]
    fn a_duration_is_written_as_seconds() {
        let cli = Cli::parse_from(["attach", "1", "-s", "1.5m"]).unwrap();
        let Mode::Attach(attach) = cli.command else {
            panic!("not attach")
        };
        assert_eq!(seconds_arg(attach.seconds), "90.000");
    }

    #[test]
    fn a_recorded_profile_is_named_when_it_is_built() {
        // The command samply is asked to run, checked before it runs.
        let cli = Cli::parse_from([
            "record",
            "-o",
            "out.jslb.gz",
            "--rate",
            "100",
            "--",
            "./app",
            "--bench",
        ])
        .unwrap();
        let Mode::Record(record) = cli.command else {
            panic!("not record")
        };
        assert_eq!(record.command.len(), 2);
        assert_eq!(record.directory, None);
    }
}
