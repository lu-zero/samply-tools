//! The parts of the command line both binaries share.

use std::ffi::OsString;
use std::fmt;
use std::ops::Deref;
use std::time::Duration;

use winnow_args::complete::Shell;
use winnow_args::error::BoxError;
use winnow_args::value::to_str;
use winnow_args::{BStr, FromArg};

/// A share of the total, written `2%` or `0.02`.
///
/// `samply-q diff --threshold` takes it, and so will every UI that asks "how
/// big a change matters".
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Percent(f64);

impl Percent {
    /// `share` is between 0 and 1.
    pub const fn from_share(share: f64) -> Self {
        Self(share)
    }

    /// The share, between 0 and 1.
    pub const fn get(self) -> f64 {
        self.0
    }
}

impl fmt::Display for Percent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.1}%", self.0 * 100.0)
    }
}

impl FromArg for Percent {
    fn from_arg(value: &BStr) -> Result<Self, BoxError> {
        let text = to_str(value)?;
        let (digits, scale) = match text.strip_suffix('%') {
            Some(digits) => (digits, 0.01),
            None => (text, 1.0),
        };
        let share: f64 = digits.trim().parse()?;
        if !(0.0..=1.0).contains(&(share * scale)) {
            return Err("a share is between 0% and 100%, or between 0 and 1".into());
        }
        Ok(Self(share * scale))
    }
}

/// A duration written for a person: `10`, `500ms`, `1.5m`, `2h`.
///
/// A bare number is seconds, as `perf record --duration` takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HumanDuration(Duration);

impl HumanDuration {
    /// The duration.
    pub const fn get(self) -> Duration {
        self.0
    }
}

impl Deref for HumanDuration {
    type Target = Duration;

    fn deref(&self) -> &Duration {
        &self.0
    }
}

impl From<HumanDuration> for Duration {
    fn from(value: HumanDuration) -> Self {
        value.0
    }
}

impl fmt::Display for HumanDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}s", self.0.as_secs_f64())
    }
}

impl FromArg for HumanDuration {
    fn from_arg(value: &BStr) -> Result<Self, BoxError> {
        let text = to_str(value)?;
        let split = text
            .find(|c: char| c.is_ascii_alphabetic())
            .unwrap_or(text.len());
        let (number, unit) = text.split_at(split);
        let number: f64 = number.trim().parse()?;
        let seconds = match unit.trim() {
            "" | "s" => number,
            "ms" => number / 1000.0,
            "m" | "min" => number * 60.0,
            "h" => number * 3600.0,
            other => return Err(format!("`{other}` is not s, ms, m or h").into()),
        };
        if !(seconds.is_finite() && seconds >= 0.0) {
            return Err("a duration is a finite, non-negative number".into());
        }
        Ok(Self(Duration::from_secs_f64(seconds)))
    }
}

/// The shell whose completion script `--<shell>-completion` asks for.
///
/// Call it before parsing: the selector is not a flag of any command.
pub fn completion_shell(args: &[OsString]) -> Option<Shell> {
    let word = args.first()?.to_str()?;
    let name = word.strip_prefix("--")?.strip_suffix("-completion")?;
    Shell::ALL
        .iter()
        .copied()
        .find(|shell| shell.as_str() == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn percent(text: &str) -> Result<f64, BoxError> {
        Percent::from_arg(BStr::new(text.as_bytes())).map(|p| p.get())
    }

    fn seconds(text: &str) -> Result<f64, BoxError> {
        HumanDuration::from_arg(BStr::new(text.as_bytes())).map(|d| d.0.as_secs_f64())
    }

    #[test]
    fn a_share_is_a_percentage_or_a_fraction() {
        assert_eq!(percent("2%").unwrap(), 0.02);
        assert_eq!(percent("0.02").unwrap(), 0.02);
        assert_eq!(percent("1").unwrap(), 1.0);
        assert_eq!(Percent::from_share(0.02).to_string(), "2.0%");
        assert!(percent("250%").is_err());
        assert!(percent("-1%").is_err());
        assert!(percent("two%").is_err());
    }

    #[test]
    fn a_duration_takes_a_unit() {
        assert_eq!(seconds("10").unwrap(), 10.0);
        assert_eq!(seconds("10s").unwrap(), 10.0);
        assert_eq!(seconds("500ms").unwrap(), 0.5);
        assert_eq!(seconds("1.5m").unwrap(), 90.0);
        assert_eq!(seconds("2h").unwrap(), 7200.0);
        assert!(seconds("10x").is_err());
        assert!(seconds("-3").is_err());
        assert!(seconds("inf").is_err());
    }

    #[test]
    fn only_a_shell_selector_names_a_shell() {
        let shells = |word: &str| completion_shell(&[OsString::from(word)]);
        assert_eq!(shells("--bash-completion"), Some(Shell::Bash));
        assert_eq!(shells("--zsh-completion"), Some(Shell::Zsh));
        assert_eq!(shells("--nushell-completion"), None);
        assert_eq!(shells("--help"), None);
    }
}
