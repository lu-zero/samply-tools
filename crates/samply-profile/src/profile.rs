//! The profile itself: what a weight counts, and what a row is.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What a profile's weights count.
///
/// A profile's `meta.sampleUnits` and each thread's `weightType` decide it:
/// time-based sampling counts milliseconds, event-based sampling counts
/// samples, cycles or instructions, and an imported `perf.data` counts
/// whatever its events count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Milliseconds, from a time-based sampling interval.
    Milliseconds,
    /// Samples, from a frequency-based interval.
    Samples,
    /// CPU cycles.
    Cycles,
    /// Retired instructions.
    Instructions,
    /// Bytes, from a counter event.
    Bytes,
    /// An event nothing more specific names.
    Events,
}

impl Unit {
    /// A short name, as a column header carries it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Unit::Milliseconds => "ms",
            Unit::Samples => "samples",
            Unit::Cycles => "cycles",
            Unit::Instructions => "instructions",
            Unit::Bytes => "bytes",
            Unit::Events => "events",
        }
    }
}

impl fmt::Display for Unit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A quantity in a profile's [`Unit`].
///
/// Weights from two profiles of different units cannot be compared: a diff
/// between milliseconds and cycles is meaningless, and the engine refuses it.
#[derive(Debug, Clone, Copy, Default, PartialEq, PartialOrd)]
pub struct Weight(f64);

impl Weight {
    /// Nothing at all.
    pub const ZERO: Self = Self(0.0);

    /// `value`, in the profile's unit.
    pub const fn new(value: f64) -> Self {
        Self(value)
    }

    /// The number, in the profile's unit.
    pub const fn get(self) -> f64 {
        self.0
    }

    /// This weight as a share of `total`, between 0 and 1.
    ///
    /// Zero when `total` is zero, so callers can format it without a guard.
    pub fn share_of(self, total: Weight) -> f64 {
        if total.0 > 0.0 { self.0 / total.0 } else { 0.0 }
    }

    /// Add `other` to this weight.
    pub fn add(&mut self, other: Weight) {
        self.0 += other.0;
    }
}

impl fmt::Display for Weight {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::ops::AddAssign for Weight {
    fn add_assign(&mut self, other: Self) {
        self.add(other);
    }
}

/// A loaded profile.
///
/// Opaque: the tables it was folded from are the reader's business, and every
/// question about them is asked through [`crate::query`].
#[derive(Debug, Clone)]
pub struct Profile {
    unit: Unit,
    interval: Duration,
    total_weight: Weight,
    sample_count: u64,
    thread_count: usize,
}

impl Profile {
    /// What the weights count.
    pub fn unit(&self) -> Unit {
        self.unit
    }

    /// The sampling interval the profile was recorded with.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// The weight of every sample in the run, which makes a share of it.
    pub fn total_weight(&self) -> Weight {
        self.total_weight
    }

    /// How many samples the profile holds, over all threads.
    pub fn sample_count(&self) -> u64 {
        self.sample_count
    }

    /// How many threads it holds.
    pub fn thread_count(&self) -> usize {
        self.thread_count
    }
}

/// A profile file and the [`Profile`] read from it.
#[derive(Debug)]
pub struct Source {
    path: PathBuf,
    profile: Profile,
}

impl Source {
    /// Read a profile from `path`.
    ///
    /// Accepts what samply writes and reads: `.jslb`, `.jslb.gz`, `.json`,
    /// `.json.gz` and an imported `perf.data`. The extension is a hint only;
    /// the leading magic bytes choose the reader, because samply 0.13.1 writes
    /// JSON even to a `.jslb.gz` name.
    pub fn open(_path: impl Into<PathBuf>) -> Result<Self, Error> {
        // TODO: sniff the magic (JSLB, gzip, JSON, `PERF\0`), then dispatch to
        // the JSLB reader, the JSON reader or the perf.data importer.
        Err(Error::Unimplemented("the JSLB, JSON and perf.data readers"))
    }

    /// The file this came from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The profile.
    pub fn profile(&self) -> &Profile {
        &self.profile
    }
}

/// One aggregated line: a frame or a group, and the weight under it.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// The symbol name, dso, thread, process or category, depending on how
    /// the rows were grouped.
    pub name: String,
    /// The weight of the samples whose innermost frame is this row.
    pub self_weight: Weight,
    /// The weight of every sample whose stack contains this row.
    pub total_weight: Weight,
    /// How many samples contributed to `self_weight`.
    pub samples: u64,
}

impl Row {
    /// `self_weight` as a share of `total`.
    pub fn self_share(&self, total: Weight) -> f64 {
        self.self_weight.share_of(total)
    }

    /// `total_weight` as a share of `total`.
    pub fn total_share(&self, total: Weight) -> f64 {
        self.total_weight.share_of(total)
    }
}

/// What can go wrong reading a profile or running a query.
#[derive(Debug)]
pub enum Error {
    /// The file could not be read.
    Io(std::io::Error),
    /// The file does not hold what it claims to.
    Format(String),
    /// The engine does not do this yet.
    Unimplemented(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(error) => write!(f, "{error}"),
            Error::Format(message) => write!(f, "malformed profile: {message}"),
            Error::Unimplemented(what) => write!(f, "not implemented yet: {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::Io(error)
    }
}
