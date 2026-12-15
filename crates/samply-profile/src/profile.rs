//! The profile itself: what a weight counts, and what a row is.

use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use json_slabs::{ParsedFile, SlabPlaceholder};
use serde_json::Value;

/// What a profile's weights count.
///
/// A profile's `meta.sampleUnits` and each thread's `weightType` decide it:
/// time-based sampling counts milliseconds, event-based sampling counts
/// samples, cycles or instructions, and an imported `perf.data` counts
/// whatever its events count.
///
/// A live samply recording writes `weightType: "samples"` and a sampling
/// interval in `meta.interval` milliseconds, so its weights are counts that
/// the reader scales: one sample is `interval` milliseconds. The rule is in
/// [`Profile::open`]'s reader, once, and [`Unit::Milliseconds`] is what a
/// recording produces. `Samples` is for a weight that already counts events
/// and has no interval to scale by.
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
    /// `total` must come from the same profile: a weight from one profile
    /// divided by another's total is meaningless, and nothing here can tell
    /// the units apart. Callers holding two profiles pass both totals
    /// explicitly, as [`crate::query::DiffRow`] does.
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
    /// `shared.stringArray`, indexed by `funcTable.name`.
    strings: Vec<Option<String>>,
    /// `funcTable.name`, one entry per function.
    funcs: Vec<Option<u32>>,
    /// `frameTable`, flattened to the columns a query asks for.
    frames: Vec<Frame>,
    /// `stackTable`, with each parent resolved once at load time.
    stacks: Vec<Stack>,
    /// `libs[].name`.
    libs: Vec<Option<String>>,
    /// `meta.categories[].name`.
    categories: Vec<Option<String>>,
    /// `threads[]`, named the way a row groups them.
    threads: Vec<Thread>,
    /// Every sample, in file order.
    samples: Vec<Sample>,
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

    /// Every sample, for the folding in [`crate::query`].
    pub(crate) fn samples(&self) -> &[Sample] {
        &self.samples
    }

    /// The frame a stack node stands on, if `stack` is in range.
    pub(crate) fn stack_frame(&self, stack: u32) -> Option<u32> {
        self.stacks.get(stack as usize).map(|stack| stack.frame)
    }

    /// The parent of a stack node, or `None` at a root.
    pub(crate) fn stack_parent(&self, stack: u32) -> Option<u32> {
        self.stacks
            .get(stack as usize)
            .and_then(|stack| stack.parent)
    }

    /// The symbol name of `frame`, or `"[unknown]"`.
    pub(crate) fn frame_name(&self, frame: u32) -> &str {
        let Some(frame) = self.frames.get(frame as usize) else {
            return UNKNOWN;
        };
        frame
            .func
            .and_then(|func| self.funcs.get(func as usize).copied().flatten())
            .and_then(|name| self.strings.get(name as usize))
            .and_then(|name| name.as_deref())
            .unwrap_or(UNKNOWN)
    }

    /// The library or executable of `frame`, or `"[unknown]"`.
    pub(crate) fn frame_dso(&self, frame: u32) -> &str {
        let Some(frame) = self.frames.get(frame as usize) else {
            return UNKNOWN;
        };
        frame
            .lib
            .and_then(|lib| self.libs.get(lib as usize))
            .and_then(|lib| lib.as_deref())
            .unwrap_or(UNKNOWN)
    }

    /// The category of `frame`, or `"[unknown]"`.
    pub(crate) fn frame_category(&self, frame: u32) -> &str {
        let Some(frame) = self.frames.get(frame as usize) else {
            return UNKNOWN;
        };
        frame
            .category
            .and_then(|category| self.categories.get(category as usize))
            .and_then(|category| category.as_deref())
            .unwrap_or(UNKNOWN)
    }

    /// The name of `thread`, as a row groups it.
    pub(crate) fn thread_name(&self, thread: usize) -> &str {
        self.threads
            .get(thread)
            .map(|thread| thread.name.as_str())
            .unwrap_or(UNKNOWN)
    }

    /// The process of `thread`, as a row groups it.
    pub(crate) fn thread_process(&self, thread: usize) -> &str {
        self.threads
            .get(thread)
            .map(|thread| thread.process.as_str())
            .unwrap_or(UNKNOWN)
    }

    /// How many frames the profile's `frameTable` holds.
    pub(crate) fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Whether the profile's own tables name `frame`.
    pub(crate) fn frame_has_name(&self, frame: u32) -> bool {
        self.frame_name(frame) != UNKNOWN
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
    /// Accepts what samply writes and reads: `.json`, `.json.gz`, `.jslb`
    /// and `.jslb.gz`. The extension is a hint only; the leading magic bytes
    /// choose the reader, because samply 0.13.1 writes JSON even to a
    /// `.jslb.gz` name. An imported `perf.data` is recognised and refused as
    /// not implemented rather than misread as JSON.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, Error> {
        let path = path.into();
        let bytes = std::fs::read(&path).map_err(|source| Error::Io {
            path: path.clone(),
            source,
        })?;
        let profile = read_profile(&bytes)?;
        Ok(Self { path, profile })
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
    ///
    /// Inclusive: a sample counts once per *group* it passes through, so this
    /// is not a partition of the run. With `--group-by dso` one sample can
    /// contribute to two rows at two stack depths, and the column can sum
    /// past [`Profile::total_weight`]; with `--group-by symbol` the sum over
    /// rows is the run's weight counted once per stack depth. Both are the
    /// inclusive totals `perf report` prints, not a bug.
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
    /// A file could not be read or written.
    Io {
        /// The file that failed, when the caller knows it.
        path: PathBuf,
        /// Why it failed.
        source: std::io::Error,
    },
    /// The file does not hold what it claims to.
    Format(String),
    /// The command line asked for something that cannot be done.
    ///
    /// Distinct from [`Error::Format`]: the input was fine, the request was
    /// not. The two profiles of a diff counting different units belong here.
    Usage(String),
    /// The engine does not do this yet.
    Unimplemented(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { path, source } if path.as_os_str().is_empty() => write!(f, "{source}"),
            Error::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Error::Format(message) => write!(f, "malformed profile: {message}"),
            Error::Usage(message) => f.write_str(message),
            Error::Unimplemented(what) => write!(f, "not implemented yet: {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    /// An I/O error with no path attached; a caller that knows the file
    /// attaches it, and the message then names it.
    fn from(source: std::io::Error) -> Self {
        Error::Io {
            path: PathBuf::new(),
            source,
        }
    }
}

/// The name a row carries when the profile has nothing for it.
const UNKNOWN: &str = "[unknown]";

/// The JSLB signature, without its version word.
const JSLB_MAGIC: &[u8] = b"\xDC\xDFJSLB";

/// One frame, flattened to the lookups a row needs.
#[derive(Debug, Clone)]
struct Frame {
    func: Option<u32>,
    lib: Option<u32>,
    category: Option<u32>,
}

/// One stack node: a frame and its caller.
#[derive(Debug, Clone)]
struct Stack {
    frame: u32,
    parent: Option<u32>,
}

/// One thread, named the way a row groups it.
#[derive(Debug, Clone)]
struct Thread {
    name: String,
    process: String,
}

/// One sample: the thread it ran on, its innermost stack node, and its weight.
#[derive(Debug, Clone)]
pub(crate) struct Sample {
    pub(crate) thread: usize,
    pub(crate) stack: Option<u32>,
    pub(crate) weight: Weight,
}

/// Read `bytes`, whatever container they are in.
///
/// Sniffing, not the extension: gzip first, then JSLB, then JSON. A file that
/// was gzipped is sniffed again once it is decompressed.
pub(crate) fn read_profile(bytes: &[u8]) -> Result<Profile, Error> {
    let decompressed;
    let bytes = if bytes.starts_with(&[0x1f, 0x8b]) {
        decompressed = gunzip(bytes)?;
        &decompressed[..]
    } else {
        bytes
    };

    if bytes.starts_with(JSLB_MAGIC) {
        Reader::jslb(bytes)?.profile()
    } else if bytes.starts_with(b"PERF") {
        Err(Error::Unimplemented("the perf.data importer"))
    } else {
        Reader::json(bytes)?.profile()
    }
}

/// Inflate a gzip stream.
fn gunzip(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    let mut decoder = flate2::read::GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|error| Error::Format(format!("the gzip stream: {error}")))?;
    Ok(out)
}

/// A profile document: plain JSON, or the root skeleton of a JSLB container.
struct Reader<'a> {
    root: Value,
    slabs: Option<ParsedFile<'a>>,
}

impl<'a> Reader<'a> {
    fn json(bytes: &[u8]) -> Result<Self, Error> {
        let root = serde_json::from_slice(bytes)
            .map_err(|error| Error::Format(format!("the profile JSON: {error}")))?;
        Ok(Self { root, slabs: None })
    }

    fn jslb(bytes: &'a [u8]) -> Result<Self, Error> {
        let slabs = ParsedFile::parse(bytes)
            .map_err(|error| Error::Format(format!("the JSLB container: {error}")))?;
        let root = serde_json::from_slice(slabs.root_json_bytes())
            .map_err(|error| Error::Format(format!("the JSLB root JSON: {error}")))?;
        Ok(Self {
            root,
            slabs: Some(slabs),
        })
    }

    /// The value at a dotted path, such as `shared.stackTable.frame`.
    fn get(&self, path: &str) -> Option<&Value> {
        let mut value = &self.root;
        for part in path.split('.') {
            value = value.get(part)?;
        }
        Some(value)
    }

    fn require(&self, path: &str) -> Result<&Value, Error> {
        self.get(path)
            .ok_or_else(|| Error::Format(format!("{path} is missing")))
    }

    /// The slab index a `{"$s": N}` placeholder names.
    fn slab(value: &Value) -> Option<usize> {
        value.get("$s").and_then(Value::as_u64).map(|i| i as usize)
    }

    /// A whole JSON value, resolving a slab placeholder when there is one.
    fn subjson(&self, path: &str) -> Result<Value, Error> {
        let value = self.require(path)?;
        let Some(index) = Self::slab(value) else {
            return Ok(value.clone());
        };
        let slabs = self.slabs.as_ref().ok_or_else(|| {
            Error::Format(format!(
                "{path} is a slab placeholder in a plain JSON profile"
            ))
        })?;
        let bytes = slabs
            .read_subjson_bytes(SlabPlaceholder(index))
            .map_err(|error| Error::Format(format!("{path}: {error}")))?;
        serde_json::from_slice(bytes).map_err(|error| Error::Format(format!("{path}: {error}")))
    }

    /// An integer column, as an inline array or a typed slab.
    ///
    /// A null stays `None`; a negative index is kept for the caller to reject
    /// or read as "missing".
    fn ints(&self, value: &Value, what: &str) -> Result<Vec<Option<i64>>, Error> {
        if let Some(index) = Self::slab(value) {
            let slabs = self.slabs.as_ref().ok_or_else(|| {
                Error::Format(format!(
                    "{what} is a slab placeholder in a plain JSON profile"
                ))
            })?;
            return Ok(self
                .slab_ints(slabs, index, what)?
                .into_iter()
                .map(Some)
                .collect());
        }
        let array = value
            .as_array()
            .ok_or_else(|| Error::Format(format!("{what} is not an array")))?;
        array
            .iter()
            .enumerate()
            .map(|(index, value)| match value {
                Value::Null => Ok(None),
                Value::Number(number) => number
                    .as_i64()
                    .map(Some)
                    .ok_or_else(|| Error::Format(format!("{what}[{index}] is not an integer"))),
                _ => Err(Error::Format(format!("{what}[{index}] is not an integer"))),
            })
            .collect()
    }

    /// Read an integer slab whatever width the writer chose for it.
    ///
    /// The indexes are small, so the writer narrows them: `frameTable.category`
    /// is a `u8` slab while `stackTable.frame` is `i32`. The logical column is
    /// the same, so decode by the stored type rather than assuming `i32`.
    fn slab_ints(
        &self,
        slabs: &ParsedFile<'_>,
        index: usize,
        what: &str,
    ) -> Result<Vec<i64>, Error> {
        use json_slabs::SlabType;

        let placeholder = SlabPlaceholder(index);
        let slab_type = slabs
            .slab_at(placeholder)
            .map_err(|error| Error::Format(format!("{what}: {error}")))?
            .slab_type;
        let read = |error: json_slabs::DecodeError| Error::Format(format!("{what}: {error}"));
        let values = match slab_type {
            SlabType::Int8 => slabs
                .read::<i8>(placeholder)
                .map_err(read)?
                .into_iter()
                .map(i64::from)
                .collect(),
            SlabType::Uint8 => slabs
                .read::<u8>(placeholder)
                .map_err(read)?
                .into_iter()
                .map(i64::from)
                .collect(),
            SlabType::Int16 => slabs
                .read::<i16>(placeholder)
                .map_err(read)?
                .into_iter()
                .map(i64::from)
                .collect(),
            SlabType::Uint16 => slabs
                .read::<u16>(placeholder)
                .map_err(read)?
                .into_iter()
                .map(i64::from)
                .collect(),
            SlabType::Int32 => slabs
                .read::<i32>(placeholder)
                .map_err(read)?
                .into_iter()
                .map(i64::from)
                .collect(),
            SlabType::Uint32 => slabs
                .read::<u32>(placeholder)
                .map_err(read)?
                .into_iter()
                .map(i64::from)
                .collect(),
            SlabType::Int64 => slabs.read::<i64>(placeholder).map_err(read)?,
            SlabType::Uint64 => slabs
                .read::<u64>(placeholder)
                .map_err(read)?
                .into_iter()
                .map(|value| {
                    i64::try_from(value).map_err(|_| {
                        Error::Format(format!("{what}: {value} does not fit in an index"))
                    })
                })
                .collect::<Result<_, _>>()?,
            SlabType::Float32 | SlabType::Float64 | SlabType::Json => {
                return Err(Error::Format(format!(
                    "{what}: slab {index} is {}, expected an integer slab",
                    slab_type.name()
                )));
            }
        };
        Ok(values)
    }

    /// A numeric column, as an inline array.
    fn numbers(&self, value: &Value, what: &str) -> Result<Vec<f64>, Error> {
        if Self::slab(value).is_some() {
            return Err(Error::Format(format!(
                "{what} is a slab, expected an array of numbers"
            )));
        }
        let array = value
            .as_array()
            .ok_or_else(|| Error::Format(format!("{what} is not an array")))?;
        array
            .iter()
            .enumerate()
            .map(|(index, value)| match value {
                Value::Number(number) => number
                    .as_f64()
                    .ok_or_else(|| Error::Format(format!("{what}[{index}] is not a number"))),
                _ => Err(Error::Format(format!("{what}[{index}] is not a number"))),
            })
            .collect()
    }

    /// A string table, as an inline array or a JSON slab.
    ///
    /// A non-string entry stays `None`, so a lookup through it is `"[unknown]"`
    /// rather than a failure of the whole profile.
    fn strings(&self, path: &str) -> Result<Vec<Option<String>>, Error> {
        let Some(value) = self.get(path) else {
            return Ok(Vec::new());
        };
        let value = match Self::slab(value) {
            Some(index) => {
                let slabs = self.slabs.as_ref().ok_or_else(|| {
                    Error::Format(format!(
                        "{path} is a slab placeholder in a plain JSON profile"
                    ))
                })?;
                let bytes = slabs
                    .read_subjson_bytes(SlabPlaceholder(index))
                    .map_err(|error| Error::Format(format!("{path}: {error}")))?;
                serde_json::from_slice(bytes)
                    .map_err(|error| Error::Format(format!("{path}: {error}")))?
            }
            None => value.clone(),
        };
        let array = value
            .as_array()
            .ok_or_else(|| Error::Format(format!("{path} is not an array")))?;
        Ok(array
            .iter()
            .map(|value| value.as_str().map(str::to_owned))
            .collect())
    }

    /// The sampling interval in milliseconds, when the profile carries one.
    fn interval_ms(&self) -> Result<Option<f64>, Error> {
        let Some(value) = self.get("meta.interval") else {
            return Ok(None);
        };
        let ms = value
            .as_f64()
            .ok_or_else(|| Error::Format("meta.interval is not a number".to_owned()))?;
        if !ms.is_finite() || ms < 0.0 {
            return Err(Error::Format(
                "meta.interval is negative or not finite".to_owned(),
            ));
        }
        Ok(Some(ms))
    }

    fn funcs(&self) -> Result<Vec<Option<u32>>, Error> {
        let declared = self
            .get("shared.funcTable.length")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let names = match self.get("shared.funcTable.name") {
            Some(value) => self.ints(value, "funcTable.name")?,
            None => Vec::new(),
        };
        let count = declared.unwrap_or(names.len());
        if !names.is_empty() && names.len() != count {
            return Err(Error::Format(format!(
                "funcTable.name has {} entries, but funcTable.length is {count}",
                names.len()
            )));
        }
        let mut funcs = vec![None; count];
        for (func, name) in names.into_iter().enumerate() {
            funcs[func] = match name {
                Some(name) if name >= 0 => Some(name as u32),
                _ => None,
            };
        }
        Ok(funcs)
    }

    fn frames(&self, func_count: usize) -> Result<Vec<Frame>, Error> {
        let declared = self
            .get("shared.frameTable.length")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let funcs = self.ints(self.require("shared.frameTable.func")?, "frameTable.func")?;
        let libs = match self.get("shared.frameTable.lib") {
            Some(value) => Some(self.ints(value, "frameTable.lib")?),
            None => None,
        };
        let categories = match self.get("shared.frameTable.category") {
            Some(value) => Some(self.ints(value, "frameTable.category")?),
            None => None,
        };

        let count = declared.unwrap_or(funcs.len());
        if funcs.len() != count {
            return Err(Error::Format(format!(
                "frameTable.func has {} entries, but frameTable.length is {count}",
                funcs.len()
            )));
        }
        for (path, column) in [
            ("frameTable.lib", &libs),
            ("frameTable.category", &categories),
        ] {
            if let Some(column) = column
                && column.len() != count
            {
                return Err(Error::Format(format!(
                    "{path} has {} entries, but frameTable.length is {count}",
                    column.len()
                )));
            }
        }

        let mut frames = Vec::with_capacity(count);
        for index in 0..count {
            let func = match funcs[index] {
                Some(func) if func >= 0 => {
                    let func = func as usize;
                    if func >= func_count {
                        return Err(Error::Format(format!(
                            "frameTable.func[{index}] = {func} is past funcTable"
                        )));
                    }
                    Some(func as u32)
                }
                _ => None,
            };
            let lib = libs
                .as_ref()
                .and_then(|column| column[index])
                .filter(|lib| *lib >= 0)
                .map(|lib| lib as u32);
            let category = categories
                .as_ref()
                .and_then(|column| column[index])
                .filter(|category| *category >= 0)
                .map(|category| category as u32);
            frames.push(Frame {
                func,
                lib,
                category,
            });
        }
        Ok(frames)
    }

    fn stacks(&self, frame_count: usize) -> Result<Vec<Stack>, Error> {
        let declared = self
            .get("shared.stackTable.length")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let frames = self.ints(self.require("shared.stackTable.frame")?, "stackTable.frame")?;
        let offsets = match self.get("shared.stackTable.prefixOffset") {
            Some(value) => Some(self.ints(value, "stackTable.prefixOffset")?),
            None => None,
        };
        let prefixes = match (offsets.is_some(), self.get("shared.stackTable.prefix")) {
            (false, Some(value)) => Some(self.ints(value, "stackTable.prefix")?),
            _ => None,
        };

        let count = declared.unwrap_or(frames.len());
        if frames.len() != count {
            return Err(Error::Format(format!(
                "stackTable.frame has {} entries, but stackTable.length is {count}",
                frames.len()
            )));
        }
        for (path, column) in [
            ("stackTable.prefixOffset", &offsets),
            ("stackTable.prefix", &prefixes),
        ] {
            if let Some(column) = column
                && column.len() != count
            {
                return Err(Error::Format(format!(
                    "{path} has {} entries, but stackTable.length is {count}",
                    column.len()
                )));
            }
        }

        let parents: Vec<Option<u32>> = if let Some(offsets) = offsets {
            let mut parents = Vec::with_capacity(count);
            for (index, offset) in offsets.into_iter().enumerate() {
                let offset = offset.ok_or_else(|| {
                    Error::Format(format!("stackTable.prefixOffset[{index}] is null"))
                })?;
                if offset < 0 {
                    return Err(Error::Format(format!(
                        "stackTable.prefixOffset[{index}] = {offset} is negative"
                    )));
                }
                let offset = offset as usize;
                if offset == 0 {
                    parents.push(None);
                } else {
                    let parent = index.checked_sub(offset).ok_or_else(|| {
                        Error::Format(format!(
                            "stackTable.prefixOffset[{index}] = {offset} points before the start"
                        ))
                    })?;
                    parents.push(Some(parent as u32));
                }
            }
            parents
        } else if let Some(prefixes) = prefixes {
            let mut parents = Vec::with_capacity(count);
            for (index, prefix) in prefixes.into_iter().enumerate() {
                let prefix = prefix
                    .ok_or_else(|| Error::Format(format!("stackTable.prefix[{index}] is null")))?;
                if prefix < 0 {
                    return Err(Error::Format(format!(
                        "stackTable.prefix[{index}] = {prefix} is negative"
                    )));
                }
                let prefix = prefix as usize;
                // The old spelling: 0 means "no parent", even though 0 is a
                // valid stack.
                if prefix == 0 {
                    parents.push(None);
                } else {
                    if prefix >= count {
                        return Err(Error::Format(format!(
                            "stackTable.prefix[{index}] = {prefix} is past the stack table"
                        )));
                    }
                    parents.push(Some(prefix as u32));
                }
            }
            check_acyclic(&parents)?;
            parents
        } else if count == 0 {
            Vec::new()
        } else {
            return Err(Error::Format(
                "stackTable.prefixOffset is missing (and so is stackTable.prefix)".to_owned(),
            ));
        };

        let mut stacks = Vec::with_capacity(count);
        for index in 0..count {
            let frame = match frames[index] {
                Some(frame) if frame >= 0 => {
                    let frame = frame as usize;
                    if frame >= frame_count {
                        return Err(Error::Format(format!(
                            "stackTable.frame[{index}] = {frame} is past frameTable"
                        )));
                    }
                    frame as u32
                }
                Some(frame) => {
                    return Err(Error::Format(format!(
                        "stackTable.frame[{index}] = {frame} is negative"
                    )));
                }
                None => {
                    return Err(Error::Format(format!("stackTable.frame[{index}] is null")));
                }
            };
            stacks.push(Stack {
                frame,
                parent: parents[index],
            });
        }
        Ok(stacks)
    }

    /// Turn the document into the tables a query walks.
    fn profile(self) -> Result<Profile, Error> {
        let interval_ms = self.interval_ms()?;
        let interval = match interval_ms {
            Some(ms) => Duration::try_from_secs_f64(ms / 1000.0)
                .map_err(|error| Error::Format(format!("meta.interval: {error}")))?,
            None => Duration::ZERO,
        };

        let strings = self.strings("shared.stringArray")?;
        let funcs = self.funcs()?;
        let frames = self.frames(funcs.len())?;
        let stacks = self.stacks(frames.len())?;
        let libs = self.libs()?;
        let categories = self.categories()?;

        let threads_value = self.subjson("threads")?;
        let threads_array = threads_value
            .as_array()
            .ok_or_else(|| Error::Format("threads is not an array".to_owned()))?;

        let mut threads = Vec::with_capacity(threads_array.len());
        let mut weight_types = Vec::with_capacity(threads_array.len());
        for (index, thread) in threads_array.iter().enumerate() {
            let name = thread_name(thread, index);
            let process = thread
                .get("processName")
                .and_then(Value::as_str)
                .filter(|process| !process.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| name.clone());
            let weight_type = thread
                .get("samples")
                .and_then(|samples| samples.get("weightType"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            threads.push(Thread { name, process });
            weight_types.push(weight_type);
        }

        // A weight is milliseconds only when the interval is known and every
        // thread counts samples; a mix of weight types is left as recorded,
        // because one number cannot be two units.
        let scales = interval_ms.is_some_and(|ms| ms > 0.0)
            && weight_types
                .iter()
                .all(|kind| kind.as_deref().is_none_or(|kind| kind == "samples"));
        let unit = if scales {
            Unit::Milliseconds
        } else {
            Unit::Samples
        };
        let factor = if scales {
            interval_ms.unwrap_or(0.0)
        } else {
            1.0
        };

        let stack_count = stacks.len();
        let mut samples = Vec::new();
        let mut total_weight = Weight::ZERO;
        let mut sample_count = 0u64;
        for (index, thread) in threads_array.iter().enumerate() {
            let samples_object = thread
                .get("samples")
                .ok_or_else(|| Error::Format(format!("threads[{index}].samples is missing")))?;
            let stack_value = samples_object.get("stack").ok_or_else(|| {
                Error::Format(format!("threads[{index}].samples.stack is missing"))
            })?;
            let weight_value = samples_object.get("weight").ok_or_else(|| {
                Error::Format(format!("threads[{index}].samples.weight is missing"))
            })?;
            let stack_column =
                self.ints(stack_value, &format!("threads[{index}].samples.stack"))?;
            let weight_column =
                self.numbers(weight_value, &format!("threads[{index}].samples.weight"))?;
            if stack_column.len() != weight_column.len() {
                return Err(Error::Format(format!(
                    "threads[{index}].samples.weight has {} entries but stack has {}",
                    weight_column.len(),
                    stack_column.len()
                )));
            }
            for (position, (stack, weight)) in
                stack_column.into_iter().zip(weight_column).enumerate()
            {
                sample_count += 1;
                let stack = match stack {
                    None => None,
                    Some(stack) if stack < 0 => None,
                    Some(stack) => {
                        let stack = stack as usize;
                        if stack >= stack_count {
                            return Err(Error::Format(format!(
                                "threads[{index}].samples.stack[{position}] = {stack} is past stackTable"
                            )));
                        }
                        Some(stack as u32)
                    }
                };
                let weight = Weight::new(weight * factor);
                total_weight.add(weight);
                samples.push(Sample {
                    thread: index,
                    stack,
                    weight,
                });
            }
        }

        Ok(Profile {
            unit,
            interval,
            total_weight,
            sample_count,
            thread_count: threads.len(),
            strings,
            funcs,
            frames,
            stacks,
            libs,
            categories,
            threads,
            samples,
        })
    }

    fn libs(&self) -> Result<Vec<Option<String>>, Error> {
        let Some(value) = self.get("libs") else {
            return Ok(Vec::new());
        };
        let array = value
            .as_array()
            .ok_or_else(|| Error::Format("libs is not an array".to_owned()))?;
        Ok(array
            .iter()
            .map(|lib| lib.get("name").and_then(Value::as_str).map(str::to_owned))
            .collect())
    }

    fn categories(&self) -> Result<Vec<Option<String>>, Error> {
        let Some(value) = self.get("meta.categories") else {
            return Ok(Vec::new());
        };
        let array = value
            .as_array()
            .ok_or_else(|| Error::Format("meta.categories is not an array".to_owned()))?;
        Ok(array
            .iter()
            .map(|category| {
                category
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect())
    }
}

/// The name of a thread, or `[tid N]` when it has none.
fn thread_name(thread: &Value, index: usize) -> String {
    if let Some(name) = thread
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        return name.to_owned();
    }
    let tid = match thread.get("tid") {
        Some(Value::String(tid)) => tid.clone(),
        Some(Value::Number(tid)) => tid.to_string(),
        _ => index.to_string(),
    };
    format!("[tid {tid}]")
}

/// Reject a legacy `prefix` column that loops.
///
/// The stack table is a forest; a parent chain that comes back on itself is
/// malformed, and walking it would never end.
fn check_acyclic(parents: &[Option<u32>]) -> Result<(), Error> {
    let mut state = vec![0u8; parents.len()];
    let mut path = Vec::new();
    for start in 0..parents.len() {
        if state[start] != 0 {
            continue;
        }
        path.clear();
        let mut current = Some(start);
        while let Some(node) = current {
            match state[node] {
                0 => {
                    state[node] = 1;
                    path.push(node);
                    current = parents[node].map(|parent| parent as usize);
                }
                1 => {
                    return Err(Error::Format(format!(
                        "stackTable.prefix has a cycle through stack {node}"
                    )));
                }
                _ => break,
            }
        }
        for node in path.drain(..) {
            state[node] = 2;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUT_JSON: &[u8] = include_bytes!("../tests/fixtures/out.json");
    const OUT_JSLB: &[u8] = include_bytes!("../tests/fixtures/out.jslb");

    fn read(text: &str) -> Result<Profile, Error> {
        read_profile(text.as_bytes())
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn a_json_profile_and_its_jslb_encoding_agree() {
        let json = read_profile(OUT_JSON).unwrap();
        let jslb = read_profile(OUT_JSLB).unwrap();
        assert_eq!(json.unit(), jslb.unit());
        assert_eq!(json.interval(), jslb.interval());
        assert_eq!(json.total_weight(), jslb.total_weight());
        assert_eq!(json.sample_count(), jslb.sample_count());
        assert_eq!(json.thread_count(), jslb.thread_count());
        assert_eq!(json.samples().len(), jslb.samples().len());
        for (json, jslb) in json.samples().iter().zip(jslb.samples()) {
            assert_eq!(json.thread, jslb.thread);
            assert_eq!(json.stack, jslb.stack);
            assert_eq!(json.weight, jslb.weight);
        }
        for frame in 0..3 {
            assert_eq!(json.frame_name(frame), jslb.frame_name(frame));
            assert_eq!(json.frame_dso(frame), jslb.frame_dso(frame));
            assert_eq!(json.frame_category(frame), jslb.frame_category(frame));
        }
        assert_eq!(json.thread_name(0), jslb.thread_name(0));
        assert_eq!(json.thread_process(0), jslb.thread_process(0));
    }

    #[test]
    fn gzip_is_sniffed_on_both_encodings() {
        let json = read_profile(&gzip(OUT_JSON)).unwrap();
        let jslb = read_profile(&gzip(OUT_JSLB)).unwrap();
        assert_eq!(json.total_weight(), jslb.total_weight());
        assert_eq!(json.sample_count(), 8);
        assert_eq!(json.sample_count(), jslb.sample_count());
        assert_eq!(json.interval(), Duration::from_millis(1));
    }

    #[test]
    fn a_prefix_offset_walks_to_the_parent() {
        let profile = read(
            r#"{
                "meta": {"interval": 1},
                "shared": {
                    "stackTable": {"length": 3, "prefixOffset": [0, 1, 2], "frame": [0, 1, 2]},
                    "frameTable": {"length": 3, "func": [0, 1, 2]},
                    "funcTable": {"length": 3, "name": [0, 1, 2]},
                    "stringArray": ["main", "work", "idle"]
                },
                "threads": [{"name": "t", "tid": "1", "samples": {"weightType": "samples", "stack": [2], "weight": [1]}}]
            }"#,
        )
        .unwrap();
        assert_eq!(profile.stack_parent(2), Some(0));
        assert_eq!(profile.stack_parent(1), Some(0));
        assert_eq!(profile.stack_parent(0), None);
    }

    #[test]
    fn a_legacy_prefix_column_is_a_fallback() {
        let profile = read(
            r#"{
                "shared": {
                    "stackTable": {"length": 3, "prefix": [0, 0, 1], "frame": [0, 1, 2]},
                    "frameTable": {"length": 3, "func": [0, 1, 2]},
                    "funcTable": {"length": 3, "name": [0, 1, 2]},
                    "stringArray": ["main", "work", "idle"]
                },
                "threads": []
            }"#,
        )
        .unwrap();
        assert_eq!(profile.stack_parent(0), None);
        assert_eq!(profile.stack_parent(1), None);
        assert_eq!(profile.stack_parent(2), Some(1));
    }

    #[test]
    fn a_prefix_cycle_is_a_format_error() {
        let error = read(
            r#"{
                "shared": {
                    "stackTable": {"length": 3, "prefix": [0, 2, 1], "frame": [0, 1, 2]},
                    "frameTable": {"length": 3, "func": [0, 1, 2]},
                    "funcTable": {"length": 3, "name": [0, 1, 2]}
                },
                "threads": []
            }"#,
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Format(message) if message.contains("stackTable.prefix")),
            "{error}"
        );
    }

    #[test]
    fn a_stack_frame_past_the_frame_table_is_named() {
        let error = read(
            r#"{
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [7]},
                    "frameTable": {"length": 1, "func": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["main"]
                },
                "threads": []
            }"#,
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Format(message) if message.contains("stackTable.frame")),
            "{error}"
        );
    }

    #[test]
    fn a_sample_stack_past_the_stack_table_is_named() {
        let error = read(
            r#"{
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["main"]
                },
                "threads": [{"name": "t", "samples": {"stack": [9], "weight": [1]}}]
            }"#,
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Format(message) if message.contains("threads[0].samples.stack")),
            "{error}"
        );
    }

    #[test]
    fn a_sample_weight_past_the_stack_entries_is_named() {
        let error = read(
            r#"{
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["main"]
                },
                "threads": [{"name": "t", "samples": {"stack": [0, 0], "weight": [1]}}]
            }"#,
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Format(message) if message.contains("threads[0].samples.weight")),
            "{error}"
        );
    }

    #[test]
    fn a_sample_weight_is_scaled_by_the_interval() {
        let profile = read(
            r#"{
                "meta": {"interval": 2},
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["main"]
                },
                "threads": [{"name": "t", "samples": {"weightType": "samples", "stack": [0], "weight": [3]}}]
            }"#,
        )
        .unwrap();
        assert_eq!(profile.unit(), Unit::Milliseconds);
        assert_eq!(profile.interval(), Duration::from_millis(2));
        assert_eq!(profile.total_weight(), Weight::new(6.0));
    }

    #[test]
    fn a_non_sample_weight_is_left_as_recorded() {
        let profile = read(
            r#"{
                "meta": {"interval": 2},
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["main"]
                },
                "threads": [{"name": "t", "samples": {"weightType": "bytes", "stack": [0], "weight": [3]}}]
            }"#,
        )
        .unwrap();
        assert_eq!(profile.unit(), Unit::Samples);
        assert_eq!(profile.total_weight(), Weight::new(3.0));
    }
}
