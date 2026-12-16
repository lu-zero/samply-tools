//! The profile itself: what a weight counts, and what a row is.

use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use debugid::DebugId;
use json_slabs::{ParsedFile, SlabPlaceholder};
use serde_json::Value;

// A child module on purpose: the perf.data reader builds this module's
// private tables directly instead of duplicating them. `#[path]` keeps the
// file at `src/perf_data.rs`.
#[path = "perf_data.rs"]
pub(crate) mod perf_data;

/// What a profile's weights count.
///
/// Each thread's `weightType` decides it: absent or `"samples"` is a sample
/// count, `"tracing-ms"` is already milliseconds, and `"bytes"` is bytes. A
/// run that mixes them has no single unit and is refused rather than added
/// together. A sample count is scaled to milliseconds by `meta.interval` when
/// there is one, and stays a count otherwise; a recording therefore produces
/// [`Unit::Milliseconds`]. `Samples` is for a weight that already counts
/// events and has no interval to scale by.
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
    /// `libs[]`, index-stable with `frameTable.lib`.
    libs: Vec<Lib>,
    /// `meta.categories[].name`.
    categories: Vec<Option<String>>,
    /// `meta.symbolicated`: whether the profile's names are already complete.
    symbolicated: bool,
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
        self.frame_own_name(frame).unwrap_or(UNKNOWN)
    }

    /// The name the profile's own tables give `frame`, when they give one.
    ///
    /// The same lookup as [`Profile::frame_name`], without the `[unknown]`
    /// placeholder: a symbol source needs to tell "no name" from a name that
    /// happens to look like the placeholder.
    pub(crate) fn frame_own_name(&self, frame: u32) -> Option<&str> {
        let frame = self.frames.get(frame as usize)?;
        frame
            .func
            .and_then(|func| self.funcs.get(func as usize).copied().flatten())
            .and_then(|name| self.strings.get(name as usize))
            .and_then(|name| name.as_deref())
    }

    /// The library or executable of `frame`, or `"[unknown]"`.
    pub(crate) fn frame_dso(&self, frame: u32) -> &str {
        let Some(frame) = self.frames.get(frame as usize) else {
            return UNKNOWN;
        };
        if frame.flags & FLAG_HAS_ADDRESS == 0 {
            return UNKNOWN;
        }
        frame
            .lib
            .and_then(|lib| self.libs.get(lib as usize))
            .and_then(|lib| lib.name.as_deref())
            .unwrap_or(UNKNOWN)
    }

    /// The image-relative address of `frame`, when it has one.
    ///
    /// Only meaningful with `frameTable.flags` bit `hasAddress`, which is why
    /// the reader stores it only for such a frame. The value is the raw bit
    /// pattern of the column: an `Int32` slab may hold a negative number for an
    /// address above `i32::MAX`, and that is an address, not a missing cell.
    pub(crate) fn frame_address(&self, frame: u32) -> Option<u32> {
        self.frames.get(frame as usize)?.address
    }

    /// The `libs` index of `frame`, when it has one.
    pub(crate) fn frame_lib(&self, frame: u32) -> Option<u32> {
        self.frames.get(frame as usize)?.lib
    }

    /// Whether `frame` is an inlined frame rather than a real stack frame.
    pub(crate) fn frame_is_inlined(&self, frame: u32) -> bool {
        self.frames
            .get(frame as usize)
            .is_some_and(|frame| frame.flags & FLAG_IS_INLINED != 0)
    }

    /// The [`DebugId`] of `lib`, parsed from its breakpad id.
    ///
    /// The profile spells it as breakpad text and a `.syms.json` spells the
    /// same id hyphenated, so the caller parses once here rather than compare
    /// strings.
    pub(crate) fn lib_debug_id(&self, lib: u32) -> Option<DebugId> {
        let lib = self.libs.get(lib as usize)?;
        // A nil id names no module: every JIT and vdso would otherwise share it.
        DebugId::from_breakpad(lib.breakpad_id.as_deref()?)
            .ok()
            .filter(|id| !id.is_nil())
    }

    /// The debug name of `lib`, which a symbol server matches a module by.
    ///
    /// The profile's `libs[].debugName`, never its path: a server keys its
    /// symbol files by the debug name, and a path would not name a module.
    pub(crate) fn lib_debug_name(&self, lib: u32) -> Option<&str> {
        self.libs.get(lib as usize)?.debug_name.as_deref()
    }

    /// How many entries `libs` holds.
    pub(crate) fn lib_count(&self) -> usize {
        self.libs.len()
    }

    /// Whether the profile says its names are already complete.
    pub fn symbolicated(&self) -> bool {
        self.symbolicated
    }

    /// The category of `frame`, or `"[unknown]"`.
    pub(crate) fn frame_category(&self, frame: u32) -> &str {
        let Some(frame) = self.frames.get(frame as usize) else {
            return UNKNOWN;
        };
        // TODO: a frame with no category inherits its ancestor's (S3).
        if frame.flags & FLAG_HAS_CATEGORY == 0 {
            return UNKNOWN;
        }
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

    /// How many nodes the profile's `stackTable` holds.
    pub(crate) fn stack_count(&self) -> usize {
        self.stacks.len()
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
    /// and `.jslb.gz`, plus a Linux `perf.data`. The extension is a hint only;
    /// the leading magic bytes choose the reader, because samply 0.13.1 writes
    /// JSON even to a `.jslb.gz` name. A `perf.data` is streamed from the file
    /// rather than read into memory, because it can be gigabytes.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, Error> {
        let path = path.into();
        // Sniff the magic from the file itself: a perf.data is a stream of
        // records and can be gigabytes, so it is never read into a Vec.
        let mut magic = [0u8; 4];
        let mut filled = 0;
        {
            let mut file = std::fs::File::open(&path).map_err(|source| Error::Io {
                path: path.clone(),
                source,
            })?;
            while filled < magic.len() {
                match file.read(&mut magic[filled..]) {
                    Ok(0) => break,
                    Ok(read) => filled += read,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(source) => {
                        return Err(Error::Io {
                            path: path.clone(),
                            source,
                        });
                    }
                }
            }
        }
        let profile = if filled == magic.len() && &magic == b"PERF" {
            perf_data::read(&path)?
        } else {
            let bytes = std::fs::read(&path).map_err(|source| Error::Io {
                path: path.clone(),
                source,
            })?;
            read_profile(&bytes)?
        };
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

    /// Take the profile, dropping the path with the rest of the source.
    pub fn into_profile(self) -> Profile {
        self.profile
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
    /// The profile is well formed but counts something this reader cannot
    /// represent, such as a mix of weight types in one run.
    Unsupported(String),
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
            Error::Unsupported(message) => write!(f, "unsupported profile: {message}"),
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

/// An address column entry as a 32-bit address.
///
/// A negative `i32` is the high half of the address space, so it is the bit
/// pattern that is wanted, not the number; anything that fits no 32-bit
/// address at all is a format error instead of a silent truncation.
fn address_of(value: i64) -> Result<u32, Error> {
    if let Ok(value) = i32::try_from(value) {
        return Ok(value as u32);
    }
    u32::try_from(value).map_err(|_| {
        Error::Format(format!(
            "frameTable.address {value} is not a 32-bit address"
        ))
    })
}

/// The JSLB signature, without its version word.
const JSLB_MAGIC: &[u8] = b"\xDC\xDFJSLB";

// The bits of `frameTable.flags` this reader uses (processed profile v71+).
// The rest (native symbol, line, column) do not change a row, but `inlined`
// does change which frame a name may be overridden on.
const FLAG_IS_INLINED: u8 = 1 << 0;
const FLAG_HAS_ADDRESS: u8 = 1 << 1;
const FLAG_HAS_CATEGORY: u8 = 1 << 2;

/// A profile from before the flags column: every frame had an address and a
/// category.
const LEGACY_FRAME_FLAGS: u8 = FLAG_HAS_ADDRESS | FLAG_HAS_CATEGORY;

/// One frame, flattened to the lookups a row needs.
#[derive(Debug, Clone)]
struct Frame {
    func: Option<u32>,
    lib: Option<u32>,
    category: Option<u32>,
    /// `frameTable.address`, the image-relative address, when the frame has
    /// one.
    address: Option<u32>,
    /// `frameTable.flags`, which says whether `lib`, `category` and `address`
    /// mean anything, and whether this is an inlined frame.
    flags: u8,
}

/// One library, index-stable with `frameTable.lib`.
///
/// Every field is optional in the format: a library can be known only by its
/// path, and `breakpadId` is what a symbol source matches on.
#[derive(Debug, Clone)]
struct Lib {
    name: Option<String>,
    /// Kept for the symbol server, which matches a module by its debug name.
    debug_name: Option<String>,
    breakpad_id: Option<String>,
    /// Kept for the symbol server, which confirms a module by its code id.
    #[allow(dead_code)]
    code_id: Option<String>,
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
        // Already in memory, so parse from a cursor; `Source::open` streams
        // the same file from disk instead.
        perf_data::read_from(std::io::Cursor::new(bytes))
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

    /// A whole value, reading a `{"$s": N}` slab placeholder if it is one.
    ///
    /// Any root value can be a slab, so every table the reader pulls out of
    /// the document goes through here, not just the string array.
    fn resolve(&self, path: &str, value: &Value) -> Result<Value, Error> {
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

    /// A string table, as an inline array or a JSON slab.
    ///
    /// A non-string entry stays `None`, so a lookup through it is `"[unknown]"`
    /// rather than a failure of the whole profile.
    fn strings(&self, path: &str) -> Result<Vec<Option<String>>, Error> {
        let Some(value) = self.get(path) else {
            return Ok(Vec::new());
        };
        let value = self.resolve(path, value)?;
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

    /// The function names, and how many functions the tables describe.
    ///
    /// `funcTable.length` is only a claim: allocating it before checking it
    /// lets a one-line file ask for exabytes. When the name column exists it
    /// is the count; otherwise the count is what `frameTable.func` actually
    /// refers to, and the names stay empty (every function is nameless, which
    /// is what an unreferenced function would have been anyway).
    fn funcs(&self, string_count: usize) -> Result<(Vec<Option<u32>>, usize), Error> {
        let declared = self
            .get("shared.funcTable.length")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let Some(value) = self.get("shared.funcTable.name") else {
            let referenced = match self.get("shared.frameTable.func") {
                Some(value) => self.ints(value, "frameTable.func")?,
                None => Vec::new(),
            };
            let mut count = 0usize;
            for (index, func) in referenced.into_iter().enumerate() {
                let Some(func) = func.filter(|func| *func >= 0) else {
                    continue;
                };
                let func = usize::try_from(func).map_err(|_| {
                    Error::Format(format!(
                        "frameTable.func[{index}] = {func} does not fit in an index"
                    ))
                })?;
                if func > u32::MAX as usize {
                    return Err(Error::Format(format!(
                        "frameTable.func[{index}] = {func} does not fit in an index"
                    )));
                }
                count = count.max(func + 1);
            }
            if let Some(declared) = declared
                && declared < count
            {
                return Err(Error::Format(format!(
                    "funcTable.length is {declared}, but frameTable.func refers to function {}",
                    count - 1
                )));
            }
            return Ok((Vec::new(), count));
        };

        let names = self.ints(value, "funcTable.name")?;
        let count = names.len();
        if let Some(declared) = declared
            && declared != count
        {
            return Err(Error::Format(format!(
                "funcTable.name has {count} entries, but funcTable.length is {declared}"
            )));
        }
        let mut funcs = vec![None; count];
        for (index, name) in names.into_iter().enumerate() {
            funcs[index] =
                resolve_index(name, string_count, "stringArray", "funcTable.name", index)?;
        }
        Ok((funcs, count))
    }

    fn frames(
        &self,
        func_count: usize,
        lib_count: usize,
        category_count: usize,
    ) -> Result<Vec<Frame>, Error> {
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
        let addresses = match self.get("shared.frameTable.address") {
            Some(value) => Some(self.ints(value, "frameTable.address")?),
            None => None,
        };
        let flags = match self.get("shared.frameTable.flags") {
            Some(value) => Some(self.ints(value, "frameTable.flags")?),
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
            ("frameTable.address", &addresses),
            ("frameTable.flags", &flags),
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
            let flags = match flags.as_ref().and_then(|column| column[index]) {
                Some(flags) => u8::try_from(flags).map_err(|_| {
                    Error::Format(format!("frameTable.flags[{index}] = {flags} is not a byte"))
                })?,
                None => LEGACY_FRAME_FLAGS,
            };
            let has_address = flags & FLAG_HAS_ADDRESS != 0;
            let has_category = flags & FLAG_HAS_CATEGORY != 0;

            let func = resolve_index(
                funcs[index],
                func_count,
                "funcTable",
                "frameTable.func",
                index,
            )?;
            // A column whose flag is unset is not a reference at all, so it is
            // neither followed nor rejected.
            let lib = if has_address {
                resolve_index(
                    libs.as_ref().and_then(|column| column[index]),
                    lib_count,
                    "libs",
                    "frameTable.lib",
                    index,
                )?
            } else {
                None
            };
            let category = if has_category {
                resolve_index(
                    categories.as_ref().and_then(|column| column[index]),
                    category_count,
                    "meta.categories",
                    "frameTable.category",
                    index,
                )?
            } else {
                None
            };
            // An address is not an index: it is kept as the bit pattern of the
            // column. A negative `i32` slab entry is the high half of the
            // address space, not a missing value, so it is reinterpreted and
            // never treated as "absent"; a value that fits neither a signed
            // nor an unsigned 32-bit address is malformed rather than wrapped.
            let address = if has_address {
                addresses
                    .as_ref()
                    .and_then(|column| column[index])
                    .map(address_of)
                    .transpose()?
            } else {
                None
            };
            frames.push(Frame {
                func,
                lib,
                category,
                address,
                flags,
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
                // The old spelling is a parent index: Firefox's v66 upgrader
                // did `prefixOffset[i] = p === null ? 0 : i - p`, so `null` is
                // a root and `0` is a perfectly good parent.
                let Some(prefix) = prefix else {
                    parents.push(None);
                    continue;
                };
                if prefix < 0 {
                    return Err(Error::Format(format!(
                        "stackTable.prefix[{index}] = {prefix} is negative"
                    )));
                }
                let prefix = usize::try_from(prefix).map_err(|_| {
                    Error::Format(format!(
                        "stackTable.prefix[{index}] = {prefix} does not fit in an index"
                    ))
                })?;
                if prefix >= count {
                    return Err(Error::Format(format!(
                        "stackTable.prefix[{index}] = {prefix} is past the stack table"
                    )));
                }
                let parent = u32::try_from(prefix).map_err(|_| {
                    Error::Format(format!(
                        "stackTable.prefix[{index}] = {prefix} does not fit in an index"
                    ))
                })?;
                parents.push(Some(parent));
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

        let symbolicated = self
            .get("meta.symbolicated")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let strings = self.strings("shared.stringArray")?;
        let (funcs, func_count) = self.funcs(strings.len())?;
        let libs = self.libs()?;
        let categories = self.categories()?;
        let frames = self.frames(func_count, libs.len(), categories.len())?;
        let stacks = self.stacks(frames.len())?;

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

        // A thread's `weightType` decides what its weights count. One run can
        // only be one unit, so a mix is refused rather than added together.
        let mut all_samples = true;
        let mut all_tracing = true;
        let mut all_bytes = true;
        let mut present: Vec<&str> = Vec::new();
        for kind in &weight_types {
            let name = match kind.as_deref() {
                None | Some("samples") => "samples",
                Some("tracing-ms") => "tracing-ms",
                Some("bytes") => "bytes",
                Some(other) => {
                    return Err(Error::Unsupported(format!(
                        "unknown sample weight type `{other}`"
                    )));
                }
            };
            if !present.contains(&name) {
                present.push(name);
            }
            match name {
                "samples" => {
                    all_tracing = false;
                    all_bytes = false;
                }
                "tracing-ms" => {
                    all_samples = false;
                    all_bytes = false;
                }
                _ => {
                    all_samples = false;
                    all_tracing = false;
                }
            }
        }
        // With no threads every set is empty, and the first rule decides by
        // the interval alone.
        let (unit, factor) = if all_samples && interval_ms.is_some_and(|ms| ms > 0.0) {
            (Unit::Milliseconds, interval_ms.unwrap_or(0.0))
        } else if all_samples {
            (Unit::Samples, 1.0)
        } else if all_tracing {
            (Unit::Milliseconds, 1.0)
        } else if all_bytes {
            (Unit::Bytes, 1.0)
        } else {
            return Err(Error::Unsupported(format!(
                "mixed sample weight types: {}",
                present.join(", ")
            )));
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
            let stack_column =
                self.ints(stack_value, &format!("threads[{index}].samples.stack"))?;
            // `weight` is `null | number[]`: null (or absent) means one per
            // sample, which is what the v29 upgrader writes explicitly.
            let weight_column = match samples_object.get("weight") {
                None | Some(Value::Null) => vec![1.0; stack_column.len()],
                Some(weight_value) => {
                    self.numbers(weight_value, &format!("threads[{index}].samples.weight"))?
                }
            };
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
            symbolicated,
            threads,
            samples,
        })
    }

    fn libs(&self) -> Result<Vec<Lib>, Error> {
        let Some(value) = self.get("libs") else {
            return Ok(Vec::new());
        };
        let value = self.resolve("libs", value)?;
        let array = value
            .as_array()
            .ok_or_else(|| Error::Format("libs is not an array".to_owned()))?;
        let field =
            |lib: &Value, name: &str| lib.get(name).and_then(Value::as_str).map(str::to_owned);
        Ok(array
            .iter()
            .map(|lib| Lib {
                name: field(lib, "name"),
                debug_name: field(lib, "debugName"),
                breakpad_id: field(lib, "breakpadId"),
                code_id: field(lib, "codeId"),
            })
            .collect())
    }

    fn categories(&self) -> Result<Vec<Option<String>>, Error> {
        let Some(value) = self.get("meta.categories") else {
            return Ok(Vec::new());
        };
        let value = self.resolve("meta.categories", value)?;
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

/// Resolve one table index.
///
/// A null or negative entry is absent, and the caller gets `None`. A present
/// entry is range-checked against its table and narrowed with `try_from`, so a
/// value too big for a `u32` is an error rather than a silent wrap to another
/// row.
fn resolve_index(
    value: Option<i64>,
    table_len: usize,
    table: &str,
    column: &str,
    row: usize,
) -> Result<Option<u32>, Error> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value < 0 {
        return Ok(None);
    }
    let index = usize::try_from(value).map_err(|_| {
        Error::Format(format!(
            "{column}[{row}] = {value} does not fit in an index"
        ))
    })?;
    if index >= table_len {
        return Err(Error::Format(format!(
            "{column}[{row}] = {index} is past {table}"
        )));
    }
    let index = u32::try_from(index).map_err(|_| {
        Error::Format(format!(
            "{column}[{row}] = {index} does not fit in an index"
        ))
    })?;
    Ok(Some(index))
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
    use std::str::FromStr as _;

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
                    "stackTable": {"length": 3, "prefix": [null, null, 1], "frame": [0, 1, 2]},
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
                    "funcTable": {"length": 3, "name": [0, 1, 2]},
                    "stringArray": ["main", "work", "idle"]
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
    fn a_bytes_weight_is_bytes() {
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
        assert_eq!(profile.unit(), Unit::Bytes);
        assert_eq!(profile.total_weight(), Weight::new(3.0));
    }

    #[test]
    fn a_tracing_ms_weight_is_already_milliseconds() {
        let profile = read(
            r#"{
                "meta": {"interval": 2},
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["main"]
                },
                "threads": [{"name": "t", "samples": {"weightType": "tracing-ms", "stack": [0], "weight": [3]}}]
            }"#,
        )
        .unwrap();
        assert_eq!(profile.unit(), Unit::Milliseconds);
        // The interval does not scale a weight that is already milliseconds.
        assert_eq!(profile.total_weight(), Weight::new(3.0));
    }

    #[test]
    fn a_mix_of_weight_types_is_unsupported() {
        let error = read(
            r#"{
                "meta": {"interval": 1},
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["main"]
                },
                "threads": [
                    {"name": "a", "samples": {"weightType": "samples", "stack": [0], "weight": [1]}},
                    {"name": "b", "samples": {"weightType": "bytes", "stack": [0], "weight": [1]}}
                ]
            }"#,
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Unsupported(message) if message.contains("samples") && message.contains("bytes")),
            "{error}"
        );
    }

    #[test]
    fn an_unknown_weight_type_is_unsupported() {
        let error = read(
            r#"{
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["main"]
                },
                "threads": [{"name": "t", "samples": {"weightType": "furlongs", "stack": [0], "weight": [1]}}]
            }"#,
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Unsupported(message) if message.contains("furlongs")),
            "{error}"
        );
    }

    #[test]
    fn an_absent_or_null_weight_is_one_per_sample() {
        let profile = |weight: &str| {
            read(&format!(
                r#"{{
                    "shared": {{
                        "stackTable": {{"length": 1, "prefixOffset": [0], "frame": [0]}},
                        "frameTable": {{"length": 1, "func": [0]}},
                        "funcTable": {{"length": 1, "name": [0]}},
                        "stringArray": ["main"]
                    }},
                    "threads": [{{"name": "t", "samples": {{"stack": [0, 0]{weight}}}}}]
                }}"#
            ))
            .unwrap()
        };
        for profile in [profile(""), profile(r#", "weight": null"#)] {
            assert_eq!(profile.unit(), Unit::Samples);
            assert_eq!(profile.sample_count(), 2);
            assert_eq!(profile.total_weight(), Weight::new(2.0));
        }
    }

    #[test]
    fn a_huge_func_table_length_is_an_error_not_an_allocation() {
        let error =
            read(r#"{"shared":{"funcTable":{"length":18446744073709551615}},"threads":[]}"#)
                .unwrap_err();
        assert!(matches!(&error, Error::Format(_)), "{error}");
    }

    #[test]
    fn a_func_table_without_names_is_counted_by_what_is_referenced() {
        let profile = read(
            r#"{
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [1]},
                    "funcTable": {"length": 2}
                },
                "threads": [{"name": "t", "samples": {"stack": [0], "weight": [1]}}]
            }"#,
        )
        .unwrap();
        assert_eq!(profile.frame_name(0), "[unknown]");
        // A declared length shorter than what is referenced is malformed.
        let error = read(
            r#"{
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [1]},
                    "funcTable": {"length": 1}
                },
                "threads": []
            }"#,
        )
        .unwrap_err();
        assert!(matches!(&error, Error::Format(_)), "{error}");
    }

    #[test]
    fn an_index_past_its_table_is_an_error_not_a_wrapped_row() {
        let base = |frame_extra: &str, func_name: &str, strings: &str| {
            format!(
                r#"{{
                    "shared": {{
                        "stackTable": {{"length": 1, "prefixOffset": [0], "frame": [0]}},
                        "frameTable": {{"length": 1, "func": [0]{frame_extra}}},
                        "funcTable": {{"length": 1, "name": [{func_name}]}},
                        "stringArray": {strings}
                    }},
                    "threads": []
                }}"#
            )
        };
        // `as u32` would turn this into 0 and name the wrong function.
        let error = read(&base("", "4294967296", r#"["main"]"#)).unwrap_err();
        assert!(
            matches!(&error, Error::Format(message) if message.contains("funcTable.name")),
            "{error}"
        );
        // A frame index too big for the function table's count.
        let error = read(
            r#"{
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "func": [4294967296]},
                    "funcTable": {"length": 1}
                },
                "threads": []
            }"#,
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Format(message) if message.contains("frameTable.func")),
            "{error}"
        );
        // A lib index past `libs`, when the frame has an address.
        let error = read(&base(r#", "flags": [2], "lib": [5]"#, "0", r#"["main"]"#)).unwrap_err();
        assert!(
            matches!(&error, Error::Format(message) if message.contains("frameTable.lib")),
            "{error}"
        );
        // A category index past `meta.categories`, when the frame has one.
        let error = read(&base(
            r#", "flags": [4], "category": [5]"#,
            "0",
            r#"["main"]"#,
        ))
        .unwrap_err();
        assert!(
            matches!(&error, Error::Format(message) if message.contains("frameTable.category")),
            "{error}"
        );
    }

    #[test]
    fn an_address_is_a_bit_pattern_and_only_counts_with_has_address() {
        let profile = read(
            r#"{
                "shared": {
                    "stackTable": {"length": 2, "prefixOffset": [0, 0], "frame": [0, 1]},
                    "frameTable": {"length": 2, "flags": [2, 0], "func": [0, 1], "address": [-1, 4660]},
                    "funcTable": {"length": 2, "name": [0, 1]},
                    "stringArray": ["main", "other"]
                },
                "threads": []
            }"#,
        )
        .unwrap();
        // An Int32 slab writes 0xffffffff as -1; it is an address, not a hole.
        assert_eq!(profile.frame_address(0), Some(u32::MAX));
        // Without the hasAddress bit the column is not a reference at all.
        assert_eq!(profile.frame_address(1), None);
    }

    #[test]
    fn a_lib_keeps_its_breakpad_id_and_meta_says_symbolicated() {
        let debug_id = DebugId::from_str("dfb8e43a-f242-3d73-a453-aeb6a777ef75").unwrap();
        let breakpad = debug_id.breakpad().to_string();
        let profile = read(&format!(
            r#"{{
                "meta": {{"symbolicated": true}},
                "libs": [{{"name": "libx.so", "debugName": "libx.so", "breakpadId": "{breakpad}", "codeId": "abc"}}],
                "shared": {{
                    "stackTable": {{"length": 1, "prefixOffset": [0], "frame": [0]}},
                    "frameTable": {{"length": 1, "flags": [2], "func": [0], "lib": [0], "address": [4660]}},
                    "funcTable": {{"length": 1, "name": [0]}},
                    "stringArray": ["main"]
                }},
                "threads": []
            }}"#
        ))
        .unwrap();
        assert!(profile.symbolicated());
        assert_eq!(profile.frame_dso(0), "libx.so");
        // The profile's breakpad spelling and the sidecar's display spelling
        // are one id once parsed.
        assert_eq!(profile.lib_debug_id(0), Some(debug_id));
    }

    #[test]
    fn a_frame_without_an_address_has_no_dso() {
        let profile = read(
            r#"{
                "libs": [{"name": "libc.so.6"}],
                "meta": {"categories": [{"name": "Other"}]},
                "shared": {
                    "stackTable": {"length": 1, "prefixOffset": [0], "frame": [0]},
                    "frameTable": {"length": 1, "flags": [4], "func": [0], "lib": [99], "category": [0]},
                    "funcTable": {"length": 1, "name": [0]},
                    "stringArray": ["main"]
                },
                "threads": [{"name": "t", "samples": {"stack": [0], "weight": [1]}}]
            }"#,
        )
        .unwrap();
        // flags = hasCategory only: the bogus lib index is not a reference.
        assert_eq!(profile.frame_dso(0), "[unknown]");
        assert_eq!(profile.frame_category(0), "Other");
    }

    #[test]
    fn a_slabbed_libs_table_is_resolved() {
        let mut builder = json_slabs::Builder::new();
        let libs = builder.add_json_slab(br#"[{"name":"libc.so.6"}]"#.to_vec());
        let categories = builder.add_json_slab(br#"[{"name":"Other"}]"#.to_vec());
        let skeleton = format!(
            r#"{{
                "libs": {libs:#},
                "meta": {{"categories": {categories:#}}},
                "shared": {{
                    "stackTable": {{"length": 1, "prefixOffset": [0], "frame": [0]}},
                    "frameTable": {{"length": 1, "flags": [6], "func": [0], "lib": [0], "category": [0]}},
                    "funcTable": {{"length": 1, "name": [0]}},
                    "stringArray": ["main"]
                }},
                "threads": []
            }}"#
        );
        let bytes = builder.finish(skeleton.as_bytes());
        let profile = read_profile(&bytes).unwrap();
        assert_eq!(profile.frame_dso(0), "libc.so.6");
        assert_eq!(profile.frame_category(0), "Other");
    }
}
