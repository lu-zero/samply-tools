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

/// One thread of a profile from before the shared tables, with its own copy of
/// the tables and the libraries they index.
struct LegacyThread {
    thread: Value,
    /// Where the thread was found, for naming a malformed field.
    path: String,
    /// The process name, for a `processes[].threads[]` profile.
    process_name: Option<String>,
    /// `threads[].libs`, or `processes[].libs` when the thread has none.
    libs: Option<Value>,
}

/// The identity of a library, for merging the per-thread `libs` tables.
///
/// The same module appears under several threads; the first spelling wins so
/// that one library keeps one index, as the shared table would have it.
type LibKey = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// One thread's samples after remapping: stacks, weights when the source had
/// any, and the weight type.
type LegacySamples = (Vec<Value>, Option<Vec<Value>>, Option<String>);

fn lib_key(lib: &Value) -> LibKey {
    let field = |name: &str| lib.get(name).and_then(Value::as_str).map(str::to_owned);
    (
        field("name"),
        field("debugName"),
        field("breakpadId"),
        field("codeId"),
    )
}

/// Append `lib` to the merged table unless an equal library is already there,
/// and return its index.
fn push_lib(lib: &Value, libs: &mut Vec<Value>, keys: &mut Vec<LibKey>) -> usize {
    let key = lib_key(lib);
    if let Some(index) = keys.iter().position(|existing| *existing == key) {
        return index;
    }
    keys.push(key);
    libs.push(lib.clone());
    libs.len() - 1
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
            check_acyclic(&parents, "stackTable.prefix")?;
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

    /// The threads of a profile from before the shared tables.
    ///
    /// Top-level `threads[]` when there are any, otherwise the older
    /// `processes[].threads[]`; a process's `libs` is inherited by its threads.
    fn legacy_threads(&self) -> Result<Vec<LegacyThread>, Error> {
        let mut threads = Vec::new();
        if let Some(value) = self.get("threads") {
            let value = self.resolve("threads", value)?;
            let array = value
                .as_array()
                .ok_or_else(|| Error::Format("threads is not an array".to_owned()))?;
            for (index, thread) in array.iter().enumerate() {
                threads.push(LegacyThread {
                    thread: thread.clone(),
                    path: format!("threads[{index}]"),
                    process_name: None,
                    libs: thread.get("libs").cloned(),
                });
            }
            if !threads.is_empty() {
                return Ok(threads);
            }
        }

        let Some(value) = self.get("processes") else {
            return Ok(threads);
        };
        let value = self.resolve("processes", value)?;
        let processes = value
            .as_array()
            .ok_or_else(|| Error::Format("processes is not an array".to_owned()))?;
        for (process_index, process) in processes.iter().enumerate() {
            let process_name = process
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let process_libs = process.get("libs").cloned();
            let Some(value) = process.get("threads") else {
                continue;
            };
            let array = value.as_array().ok_or_else(|| {
                Error::Format(format!(
                    "processes[{process_index}].threads is not an array"
                ))
            })?;
            for (thread_index, thread) in array.iter().enumerate() {
                threads.push(LegacyThread {
                    thread: thread.clone(),
                    path: format!("processes[{process_index}].threads[{thread_index}]"),
                    process_name: process_name.clone(),
                    libs: thread.get("libs").cloned().or_else(|| process_libs.clone()),
                });
            }
        }
        Ok(threads)
    }

    /// The per-thread tables of an old profile folded into one shared set.
    ///
    /// Firefox moved `stringArray`, `funcTable`, `frameTable`, `stackTable`
    /// and `libs` from each thread into one shared table; this does the same
    /// while reading, so the rest of the reader only ever sees the new layout.
    /// Local indexes are remapped as each thread's rows are appended: a
    /// function name is offset by the strings already copied, a frame's `func`
    /// and `lib` by the functions and libraries, a stack's `frame` and parent
    /// by the frames and stacks. Returns `None` when no thread carries tables,
    /// so the caller keeps its original error for a profile that has neither.
    fn flatten_thread_tables(&self) -> Result<Option<Value>, Error> {
        let legacy = self.legacy_threads()?;
        let has_tables = legacy.iter().any(|thread| {
            ["stackTable", "frameTable", "funcTable", "stringArray"]
                .iter()
                .any(|table| thread.thread.get(*table).is_some())
        });
        if !has_tables {
            return Ok(None);
        }

        let mut strings: Vec<Value> = Vec::new();
        let mut func_names: Vec<Value> = Vec::new();
        let mut frame_func: Vec<Value> = Vec::new();
        let mut frame_lib: Vec<Value> = Vec::new();
        let mut frame_category: Vec<Value> = Vec::new();
        let mut frame_address: Vec<Value> = Vec::new();
        let mut frame_flags: Vec<Value> = Vec::new();
        let mut stack_frame: Vec<Value> = Vec::new();
        let mut stack_prefix: Vec<Value> = Vec::new();
        let mut libs: Vec<Value> = Vec::new();
        let mut lib_keys: Vec<LibKey> = Vec::new();

        // A top-level table comes first, so an equal thread-local library
        // resolves to it: the shared spelling wins.
        if let Some(value) = self.get("libs") {
            let value = self.resolve("libs", value)?;
            let array = value
                .as_array()
                .ok_or_else(|| Error::Format("libs is not an array".to_owned()))?;
            for lib in array {
                push_lib(lib, &mut libs, &mut lib_keys);
            }
        }

        let mut out_threads = Vec::with_capacity(legacy.len());
        for LegacyThread {
            thread,
            path,
            process_name,
            libs: thread_libs,
        } in legacy
        {
            let local_libs = match &thread_libs {
                Some(value) => {
                    let value = self.resolve(&format!("{path}.libs"), value)?;
                    let array = value
                        .as_array()
                        .ok_or_else(|| Error::Format(format!("{path}.libs is not an array")))?;
                    let mut map = Vec::with_capacity(array.len());
                    for lib in array {
                        map.push(push_lib(lib, &mut libs, &mut lib_keys));
                    }
                    Some(map)
                }
                None => None,
            };

            let string_base = strings.len();
            let local_strings = match thread.get("stringArray") {
                Some(value) => {
                    let value = self.resolve(&format!("{path}.stringArray"), value)?;
                    value
                        .as_array()
                        .ok_or_else(|| {
                            Error::Format(format!("{path}.stringArray is not an array"))
                        })?
                        .clone()
                }
                None => Vec::new(),
            };
            strings.extend(local_strings.iter().cloned());

            let func_table = thread.get("funcTable");
            let func_declared = func_table
                .and_then(|table| table.get("length"))
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let local_func_names = match func_table.and_then(|table| table.get("name")) {
                Some(value) => self.ints(value, &format!("{path}.funcTable.name"))?,
                None => Vec::new(),
            };
            let local_frame_funcs = match thread.get("frameTable").and_then(|t| t.get("func")) {
                Some(value) => self.ints(value, &format!("{path}.frameTable.func"))?,
                None => Vec::new(),
            };
            // As in `funcs`: a declared length is only a claim, so the name
            // column (or what the frames refer to) decides how many rows to
            // make, and the claim is checked against that.
            let local_func_count = if !local_func_names.is_empty() {
                let count = local_func_names.len();
                if let Some(declared) = func_declared
                    && declared != count
                {
                    return Err(Error::Format(format!(
                        "{path}.funcTable.name has {count} entries, but funcTable.length is {declared}"
                    )));
                }
                count
            } else {
                let mut count = 0usize;
                for (index, func) in local_frame_funcs.iter().enumerate() {
                    let Some(func) = func.filter(|func| *func >= 0) else {
                        continue;
                    };
                    let func = usize::try_from(func).map_err(|_| {
                        Error::Format(format!(
                            "{path}.frameTable.func[{index}] = {func} does not fit in an index"
                        ))
                    })?;
                    count = count.max(func + 1);
                }
                if let Some(declared) = func_declared
                    && declared < count
                {
                    return Err(Error::Format(format!(
                        "{path}.funcTable.length is {declared}, but frameTable.func refers to function {}",
                        count - 1
                    )));
                }
                count
            };

            let func_base = func_names.len();
            for index in 0..local_func_count {
                let name = local_func_names.get(index).copied().flatten();
                let name = match name {
                    Some(name) if name >= 0 => {
                        let name = usize::try_from(name).map_err(|_| {
                            Error::Format(format!(
                                "{path}.funcTable.name[{index}] = {name} does not fit in an index"
                            ))
                        })?;
                        if name >= local_strings.len() {
                            return Err(Error::Format(format!(
                                "{path}.funcTable.name[{index}] = {name} is past stringArray"
                            )));
                        }
                        Value::from((string_base + name) as u64)
                    }
                    _ => Value::Null,
                };
                func_names.push(name);
            }

            let frame_table = thread.get("frameTable");
            let frame_declared = frame_table
                .and_then(|table| table.get("length"))
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let column = |name: &str| -> Result<Option<Vec<Option<i64>>>, Error> {
                match frame_table.and_then(|table| table.get(name)) {
                    Some(value) => Ok(Some(
                        self.ints(value, &format!("{path}.frameTable.{name}"))?,
                    )),
                    None => Ok(None),
                }
            };
            let local_frame_libs = column("lib")?;
            let local_frame_categories = column("category")?;
            let local_frame_addresses = column("address")?;
            let local_frame_flags = column("flags")?;
            let local_frame_count = match frame_declared {
                Some(declared) => {
                    if local_frame_funcs.len() != declared {
                        return Err(Error::Format(format!(
                            "{path}.frameTable.func has {} entries, but frameTable.length is {declared}",
                            local_frame_funcs.len()
                        )));
                    }
                    declared
                }
                None => local_frame_funcs.len(),
            };
            for (name, column) in [
                ("lib", &local_frame_libs),
                ("category", &local_frame_categories),
                ("address", &local_frame_addresses),
                ("flags", &local_frame_flags),
            ] {
                if let Some(column) = column
                    && column.len() != local_frame_count
                {
                    return Err(Error::Format(format!(
                        "{path}.frameTable.{name} has {} entries, but frameTable.length is {local_frame_count}",
                        column.len()
                    )));
                }
            }

            let frame_base = frame_func.len();
            for index in 0..local_frame_count {
                let func = local_frame_funcs[index];
                let func = match func {
                    Some(func) if func >= 0 => {
                        let func = usize::try_from(func).map_err(|_| {
                            Error::Format(format!(
                                "{path}.frameTable.func[{index}] = {func} does not fit in an index"
                            ))
                        })?;
                        if func >= local_func_count {
                            return Err(Error::Format(format!(
                                "{path}.frameTable.func[{index}] = {func} is past funcTable"
                            )));
                        }
                        Value::from((func_base + func) as u64)
                    }
                    _ => Value::Null,
                };
                frame_func.push(func);

                let flags = local_frame_flags
                    .as_ref()
                    .and_then(|column| column[index])
                    .unwrap_or(LEGACY_FRAME_FLAGS as i64);
                // An out-of-range flags value is left for `frames` to reject;
                // here only its hasAddress bit decides whether `lib` is read.
                let has_address = flags >= 0 && flags & i64::from(FLAG_HAS_ADDRESS) != 0;
                let lib = if has_address {
                    match local_frame_libs.as_ref().and_then(|column| column[index]) {
                        Some(lib) if lib >= 0 => {
                            let lib = usize::try_from(lib).map_err(|_| {
                                Error::Format(format!(
                                    "{path}.frameTable.lib[{index}] = {lib} does not fit in an index"
                                ))
                            })?;
                            let global = match &local_libs {
                                Some(map) => {
                                    let Some(global) = map.get(lib) else {
                                        return Err(Error::Format(format!(
                                            "{path}.frameTable.lib[{index}] = {lib} is past libs"
                                        )));
                                    };
                                    *global
                                }
                                None => {
                                    if lib >= libs.len() {
                                        return Err(Error::Format(format!(
                                            "{path}.frameTable.lib[{index}] = {lib} is past libs"
                                        )));
                                    }
                                    lib
                                }
                            };
                            Value::from(global as u64)
                        }
                        _ => Value::Null,
                    }
                } else {
                    Value::Null
                };
                frame_lib.push(lib);
                frame_category.push(
                    local_frame_categories
                        .as_ref()
                        .and_then(|column| column[index])
                        .map(Value::from)
                        .unwrap_or(Value::Null),
                );
                frame_address.push(
                    local_frame_addresses
                        .as_ref()
                        .and_then(|column| column[index])
                        .map(Value::from)
                        .unwrap_or(Value::Null),
                );
                frame_flags.push(Value::from(flags));
            }

            let stack_table = thread.get("stackTable");
            let stack_declared = stack_table
                .and_then(|table| table.get("length"))
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let local_stack_frames = match stack_table.and_then(|table| table.get("frame")) {
                Some(value) => self.ints(value, &format!("{path}.stackTable.frame"))?,
                None => Vec::new(),
            };
            let local_offsets = match stack_table.and_then(|table| table.get("prefixOffset")) {
                Some(value) => Some(self.ints(value, &format!("{path}.stackTable.prefixOffset"))?),
                None => None,
            };
            let local_prefixes = match (
                local_offsets.is_some(),
                stack_table.and_then(|t| t.get("prefix")),
            ) {
                (false, Some(value)) => {
                    Some(self.ints(value, &format!("{path}.stackTable.prefix"))?)
                }
                _ => None,
            };
            let local_stack_count = match stack_declared {
                Some(declared) => {
                    if local_stack_frames.len() != declared {
                        return Err(Error::Format(format!(
                            "{path}.stackTable.frame has {} entries, but stackTable.length is {declared}",
                            local_stack_frames.len()
                        )));
                    }
                    declared
                }
                None => local_stack_frames.len(),
            };
            for (name, column) in [
                ("prefixOffset", &local_offsets),
                ("prefix", &local_prefixes),
            ] {
                if let Some(column) = column
                    && column.len() != local_stack_count
                {
                    return Err(Error::Format(format!(
                        "{path}.stackTable.{name} has {} entries, but stackTable.length is {local_stack_count}",
                        column.len()
                    )));
                }
            }
            let parents: Vec<Option<u32>> = if let Some(offsets) = local_offsets {
                let mut parents = Vec::with_capacity(local_stack_count);
                for (index, offset) in offsets.into_iter().enumerate() {
                    let offset = offset.ok_or_else(|| {
                        Error::Format(format!("{path}.stackTable.prefixOffset[{index}] is null"))
                    })?;
                    if offset < 0 {
                        return Err(Error::Format(format!(
                            "{path}.stackTable.prefixOffset[{index}] = {offset} is negative"
                        )));
                    }
                    let offset = offset as usize;
                    if offset == 0 {
                        parents.push(None);
                    } else {
                        let parent = index.checked_sub(offset).ok_or_else(|| {
                            Error::Format(format!(
                                "{path}.stackTable.prefixOffset[{index}] = {offset} points before the start"
                            ))
                        })?;
                        parents.push(Some(parent as u32));
                    }
                }
                parents
            } else if let Some(prefixes) = local_prefixes {
                let mut parents = Vec::with_capacity(local_stack_count);
                for (index, prefix) in prefixes.into_iter().enumerate() {
                    let Some(prefix) = prefix else {
                        parents.push(None);
                        continue;
                    };
                    if prefix < 0 {
                        return Err(Error::Format(format!(
                            "{path}.stackTable.prefix[{index}] = {prefix} is negative"
                        )));
                    }
                    let prefix = usize::try_from(prefix).map_err(|_| {
                        Error::Format(format!(
                            "{path}.stackTable.prefix[{index}] = {prefix} does not fit in an index"
                        ))
                    })?;
                    if prefix >= local_stack_count {
                        return Err(Error::Format(format!(
                            "{path}.stackTable.prefix[{index}] = {prefix} is past the stack table"
                        )));
                    }
                    parents.push(Some(prefix as u32));
                }
                check_acyclic(&parents, &format!("{path}.stackTable.prefix"))?;
                parents
            } else if local_stack_count == 0 {
                Vec::new()
            } else {
                return Err(Error::Format(format!(
                    "{path}.stackTable.prefixOffset is missing (and so is stackTable.prefix)"
                )));
            };

            let stack_base = stack_frame.len();
            for index in 0..local_stack_count {
                let frame = match local_stack_frames[index] {
                    Some(frame) if frame >= 0 => {
                        let frame = usize::try_from(frame).map_err(|_| {
                            Error::Format(format!(
                                "{path}.stackTable.frame[{index}] = {frame} does not fit in an index"
                            ))
                        })?;
                        if frame >= local_frame_count {
                            return Err(Error::Format(format!(
                                "{path}.stackTable.frame[{index}] = {frame} is past frameTable"
                            )));
                        }
                        Value::from((frame_base + frame) as u64)
                    }
                    Some(frame) => {
                        return Err(Error::Format(format!(
                            "{path}.stackTable.frame[{index}] = {frame} is negative"
                        )));
                    }
                    None => {
                        return Err(Error::Format(format!(
                            "{path}.stackTable.frame[{index}] is null"
                        )));
                    }
                };
                stack_frame.push(frame);
                stack_prefix.push(match parents[index] {
                    Some(parent) => Value::from((stack_base + parent as usize) as u64),
                    None => Value::Null,
                });
            }

            let samples = thread
                .get("samples")
                .ok_or_else(|| Error::Format(format!("{path}.samples is missing")))?;
            let (sample_stacks, sample_weights, weight_type) =
                self.legacy_samples(samples, &path, local_stack_count, stack_base)?;
            let mut samples = serde_json::Map::new();
            samples.insert("stack".to_owned(), Value::Array(sample_stacks));
            if let Some(weights) = sample_weights {
                samples.insert("weight".to_owned(), Value::Array(weights));
            }
            if let Some(weight_type) = weight_type {
                samples.insert("weightType".to_owned(), Value::String(weight_type));
            }
            let mut out = serde_json::Map::new();
            for field in ["name", "tid"] {
                if let Some(value) = thread.get(field) {
                    out.insert(field.to_owned(), value.clone());
                }
            }
            let process = thread
                .get("processName")
                .and_then(Value::as_str)
                .filter(|process| !process.is_empty())
                .map(str::to_owned)
                .or(process_name);
            if let Some(process) = process {
                out.insert("processName".to_owned(), Value::String(process));
            }
            out.insert("samples".to_owned(), Value::Object(samples));
            out_threads.push(Value::Object(out));
        }

        let mut shared = serde_json::Map::new();
        shared.insert("stringArray".to_owned(), Value::Array(strings));
        shared.insert(
            "funcTable".to_owned(),
            serde_json::json!({"length": func_names.len(), "name": func_names}),
        );
        shared.insert(
            "frameTable".to_owned(),
            serde_json::json!({
                "length": frame_func.len(),
                "func": frame_func,
                "lib": frame_lib,
                "category": frame_category,
                "address": frame_address,
                "flags": frame_flags,
            }),
        );
        shared.insert(
            "stackTable".to_owned(),
            serde_json::json!({
                "length": stack_frame.len(),
                "frame": stack_frame,
                "prefix": stack_prefix,
            }),
        );

        let mut root = serde_json::Map::new();
        if let Some(meta) = self.get("meta") {
            root.insert("meta".to_owned(), meta.clone());
        }
        root.insert("shared".to_owned(), Value::Object(shared));
        if !libs.is_empty() || self.get("libs").is_some() {
            root.insert("libs".to_owned(), Value::Array(libs));
        }
        root.insert("threads".to_owned(), Value::Array(out_threads));
        Ok(Some(Value::Object(root)))
    }

    /// One thread's samples, with stack indexes already remapped.
    ///
    /// A sample is a stack index and a weight; the old formats spell them as
    /// columns of an object or as an array of sample objects (or bare stack
    /// indexes). Returns the remapped stacks, the weights when the source had
    /// any, and the weight type.
    fn legacy_samples(
        &self,
        samples: &Value,
        path: &str,
        stack_count: usize,
        stack_base: usize,
    ) -> Result<LegacySamples, Error> {
        let remap = |stack: Option<i64>, position: &str| -> Result<Value, Error> {
            match stack {
                None => Ok(Value::Null),
                Some(stack) if stack < 0 => Ok(Value::Null),
                Some(stack) => {
                    let stack = usize::try_from(stack).map_err(|_| {
                        Error::Format(format!("{position} = {stack} does not fit in an index"))
                    })?;
                    if stack >= stack_count {
                        return Err(Error::Format(format!(
                            "{position} = {stack} is past stackTable"
                        )));
                    }
                    Ok(Value::from((stack_base + stack) as u64))
                }
            }
        };

        let mut stacks = Vec::new();
        let mut weights = Vec::new();
        let mut any_weight = false;
        let mut all_weight = true;
        let mut weight_type = None;
        match samples {
            Value::Object(object) => {
                let value = object
                    .get("stack")
                    .ok_or_else(|| Error::Format(format!("{path}.samples.stack is missing")))?;
                let stack_column = self.ints(value, &format!("{path}.samples.stack"))?;
                let weight_column = match object.get("weight") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(self.numbers(value, &format!("{path}.samples.weight"))?),
                };
                if let Some(weight) = &weight_column
                    && weight.len() != stack_column.len()
                {
                    return Err(Error::Format(format!(
                        "{path}.samples.weight has {} entries but stack has {}",
                        weight.len(),
                        stack_column.len()
                    )));
                }
                weight_type = object
                    .get("weightType")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                for (position, stack) in stack_column.into_iter().enumerate() {
                    stacks.push(remap(stack, &format!("{path}.samples.stack[{position}]"))?);
                    weights.push(
                        weight_column
                            .as_ref()
                            .map(|weight| Value::from(weight[position]))
                            .unwrap_or(Value::Null),
                    );
                }
                any_weight = weight_column.is_some();
                all_weight = weight_column.is_some();
            }
            Value::Array(array) => {
                for (position, sample) in array.iter().enumerate() {
                    let sample_path = format!("{path}.samples[{position}]");
                    let (stack, weight) = match sample {
                        Value::Object(object) => {
                            let stack = object.get("stack").ok_or_else(|| {
                                Error::Format(format!("{sample_path}.stack is missing"))
                            })?;
                            let stack = stack.as_i64().ok_or_else(|| {
                                Error::Format(format!("{sample_path}.stack is not an integer"))
                            })?;
                            let weight = match object.get("weight") {
                                None | Some(Value::Null) => None,
                                Some(value) => Some(value.as_f64().ok_or_else(|| {
                                    Error::Format(format!("{sample_path}.weight is not a number"))
                                })?),
                            };
                            (Some(stack), weight)
                        }
                        Value::Number(number) => (number.as_i64(), None),
                        _ => {
                            return Err(Error::Format(format!("{sample_path} is not a sample")));
                        }
                    };
                    any_weight |= weight.is_some();
                    all_weight &= weight.is_some();
                    stacks.push(remap(stack, &sample_path)?);
                    weights.push(weight.map(Value::from).unwrap_or(Value::Null));
                }
            }
            _ => {
                return Err(Error::Format(format!(
                    "{path}.samples is not an object or an array"
                )));
            }
        }
        // A weight column with holes would be read as "one" per hole, which
        // is a guess; a source that weights only some samples is refused.
        let weights = if any_weight && !all_weight {
            return Err(Error::Format(format!(
                "{path}.samples has weights for only some entries"
            )));
        } else if any_weight {
            Some(weights)
        } else {
            None
        };
        Ok((stacks, weights, weight_type))
    }

    /// Turn the document into the tables a query walks.
    fn profile(mut self) -> Result<Profile, Error> {
        // Before the shared tables, every thread carried its own; fold them
        // into the shared shape so there is one reader below.
        if self.get("shared.stackTable").is_none()
            && let Some(root) = self.flatten_thread_tables()?
        {
            self.root = root;
        }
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
fn check_acyclic(parents: &[Option<u32>], column: &str) -> Result<(), Error> {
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
                        "{column} has a cycle through stack {node}"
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
    use crate::Symbols;
    use crate::query::{self, Query};

    const OUT_JSON: &[u8] = include_bytes!("../tests/fixtures/out.json");
    const OUT_JSLB: &[u8] = include_bytes!("../tests/fixtures/out.jslb");
    // A real samply 0.13.1 profile (processed profile v55), cut down to two
    // threads and six samples, and the same tree written in the shared layout.
    const V55_THREAD_TABLES: &[u8] = include_bytes!("../tests/fixtures/v55-thread-tables.json");
    const V55_EQUIVALENT_V75: &[u8] = include_bytes!("../tests/fixtures/v55-equivalent-v75.json");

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

    #[test]
    fn per_thread_tables_fold_to_the_shared_layout() {
        let old = read_profile(V55_THREAD_TABLES).unwrap();
        let new = read_profile(V55_EQUIVALENT_V75).unwrap();
        assert_eq!(old.unit(), new.unit());
        assert_eq!(old.interval(), new.interval());
        assert_eq!(old.total_weight(), new.total_weight());
        assert_eq!(old.sample_count(), new.sample_count());
        assert_eq!(old.thread_count(), new.thread_count());
        assert_eq!(old.frame_count(), new.frame_count());
        assert_eq!(old.stack_count(), new.stack_count());
        for (old, new) in old.samples().iter().zip(new.samples()) {
            assert_eq!(old.thread, new.thread);
            assert_eq!(old.stack, new.stack);
            assert_eq!(old.weight, new.weight);
        }
        for stack in 0..old.stack_count() as u32 {
            assert_eq!(old.stack_parent(stack), new.stack_parent(stack));
            assert_eq!(old.stack_frame(stack), new.stack_frame(stack));
        }
        for frame in 0..old.frame_count() as u32 {
            assert_eq!(old.frame_name(frame), new.frame_name(frame));
            assert_eq!(old.frame_dso(frame), new.frame_dso(frame));
            assert_eq!(old.frame_category(frame), new.frame_category(frame));
        }
        let symbols = Symbols::default();
        let query = Query::default();
        assert_eq!(
            query::rows(&old, &symbols, &query).unwrap(),
            query::rows(&new, &symbols, &query).unwrap()
        );
    }

    #[test]
    fn a_thread_local_index_past_its_table_is_a_format_error() {
        // A stack frame past the thread's frameTable.
        let error = read(
            r#"{
                "threads": [{
                    "name": "t",
                    "stringArray": ["main"],
                    "funcTable": {"length": 1, "name": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "stackTable": {"length": 1, "prefix": [null], "frame": [4]},
                    "samples": {"stack": [0], "weight": [1]}
                }]
            }"#,
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Format(message) if message.contains("threads[0].stackTable.frame")),
            "{error}"
        );
        // A function name past the thread's stringArray.
        let error = read(
            r#"{
                "threads": [{
                    "name": "t",
                    "stringArray": ["main"],
                    "funcTable": {"length": 1, "name": [4]},
                    "frameTable": {"length": 1, "func": [0]},
                    "stackTable": {"length": 1, "prefix": [null], "frame": [0]},
                    "samples": {"stack": [0], "weight": [1]}
                }]
            }"#,
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Format(message) if message.contains("threads[0].funcTable.name")),
            "{error}"
        );
        // A sample stack past the thread's stackTable.
        let error = read(
            r#"{
                "threads": [{
                    "name": "t",
                    "stringArray": ["main"],
                    "funcTable": {"length": 1, "name": [0]},
                    "frameTable": {"length": 1, "func": [0]},
                    "stackTable": {"length": 1, "prefix": [null], "frame": [0]},
                    "samples": {"stack": [4], "weight": [1]}
                }]
            }"#,
        )
        .unwrap_err();
        assert!(
            matches!(&error, Error::Format(message) if message.contains("threads[0].samples.stack")),
            "{error}"
        );
    }

    #[test]
    fn a_thread_local_prefix_chain_reads_null_as_root() {
        let profile = read(
            r#"{
                "threads": [{
                    "name": "t",
                    "stringArray": ["main", "work", "idle"],
                    "funcTable": {"length": 3, "name": [0, 1, 2]},
                    "frameTable": {"length": 3, "func": [0, 1, 2]},
                    "stackTable": {"length": 3, "prefix": [null, 0, 1], "frame": [0, 1, 2]},
                    "samples": {"stack": [2], "weight": [1]}
                }]
            }"#,
        )
        .unwrap();
        // `null` is the root and `0` is a parent, not a root.
        assert_eq!(profile.stack_parent(0), None);
        assert_eq!(profile.stack_parent(1), Some(0));
        assert_eq!(profile.stack_parent(2), Some(1));
    }

    #[test]
    fn the_old_and_new_spellings_of_a_tree_agree() {
        let old = read(
            r#"{
                "threads": [{
                    "name": "t",
                    "stringArray": ["main", "work", "idle"],
                    "funcTable": {"length": 3, "name": [0, 1, 2]},
                    "frameTable": {"length": 3, "func": [0, 1, 2]},
                    "stackTable": {"length": 3, "prefix": [null, 0, 1], "frame": [0, 1, 2]},
                    "samples": {"stack": [2], "weight": [1]}
                }]
            }"#,
        )
        .unwrap();
        let new = read(
            r#"{
                "shared": {
                    "stringArray": ["main", "work", "idle"],
                    "funcTable": {"length": 3, "name": [0, 1, 2]},
                    "frameTable": {"length": 3, "func": [0, 1, 2]},
                    "stackTable": {"length": 3, "prefixOffset": [0, 1, 1], "frame": [0, 1, 2]}
                },
                "threads": [{"name": "t", "samples": {"stack": [2], "weight": [1]}}]
            }"#,
        )
        .unwrap();
        for stack in 0..3 {
            assert_eq!(old.stack_parent(stack), new.stack_parent(stack));
            assert_eq!(old.stack_frame(stack), new.stack_frame(stack));
        }
        assert_eq!(old.total_weight(), new.total_weight());
        assert_eq!(old.unit(), new.unit());
    }

    #[test]
    fn thread_local_libs_are_merged_and_deduped() {
        let profile = read(
            r#"{
                "threads": [
                    {
                        "name": "a",
                        "libs": [{"name": "libc.so.6"}, {"name": "liba.so"}],
                        "stringArray": ["one", "two"],
                        "funcTable": {"length": 2, "name": [0, 1]},
                        "frameTable": {"length": 2, "flags": [2, 2], "func": [0, 1], "lib": [0, 1]},
                        "stackTable": {"length": 2, "prefix": [null, null], "frame": [0, 1]},
                        "samples": {"stack": [0], "weight": [1]}
                    },
                    {
                        "name": "b",
                        "libs": [{"name": "libc.so.6"}, {"name": "libb.so"}],
                        "stringArray": ["three"],
                        "funcTable": {"length": 1, "name": [0]},
                        "frameTable": {"length": 1, "flags": [2], "func": [0], "lib": [0]},
                        "stackTable": {"length": 1, "prefix": [null], "frame": [0]},
                        "samples": {"stack": [0], "weight": [1]}
                    }
                ]
            }"#,
        )
        .unwrap();
        // libc appears under both threads but keeps the first index.
        assert_eq!(profile.lib_count(), 3);
        assert_eq!(profile.frame_dso(0), "libc.so.6");
        assert_eq!(profile.frame_dso(1), "liba.so");
        assert_eq!(profile.frame_dso(2), "libc.so.6");
        // The second thread's stack 0 is the first thread's stack 2.
        assert_eq!(profile.samples()[1].stack, Some(2));
    }

    #[test]
    fn process_thread_tables_and_libs_are_read() {
        let profile = read(
            r#"{
                "processes": [{
                    "name": "proc",
                    "libs": [{"name": "libc.so.6"}],
                    "threads": [{
                        "tid": "7",
                        "stringArray": ["main"],
                        "funcTable": {"length": 1, "name": [0]},
                        "frameTable": {"length": 1, "flags": [2], "func": [0], "lib": [0]},
                        "stackTable": {"length": 1, "prefix": [null], "frame": [0]},
                        "samples": {"stack": [0], "weight": [1]}
                    }]
                }]
            }"#,
        )
        .unwrap();
        assert_eq!(profile.thread_count(), 1);
        assert_eq!(profile.thread_process(0), "proc");
        assert_eq!(profile.frame_dso(0), "libc.so.6");
        assert_eq!(profile.sample_count(), 1);
    }

    #[test]
    fn the_oldest_samples_array_is_read() {
        let profile = read(
            r#"{
                "threads": [{
                    "name": "t",
                    "stringArray": ["main", "work"],
                    "funcTable": {"length": 2, "name": [0, 1]},
                    "frameTable": {"length": 2, "func": [0, 1]},
                    "stackTable": {"length": 2, "prefix": [null, 0], "frame": [0, 1]},
                    "samples": [{"stack": 0, "weight": 2}, {"stack": 1, "weight": 3}]
                }]
            }"#,
        )
        .unwrap();
        assert_eq!(profile.sample_count(), 2);
        assert_eq!(profile.samples()[0].stack, Some(0));
        assert_eq!(profile.samples()[0].weight, Weight::new(2.0));
        assert_eq!(profile.samples()[1].stack, Some(1));
        assert_eq!(profile.samples()[1].weight, Weight::new(3.0));
    }
}
