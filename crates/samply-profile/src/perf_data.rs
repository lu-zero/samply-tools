//! Reading a Linux `perf.data` into the same tables the JSON reader builds.
//!
//! A perf.data is a stream of records, not one document, so it is read from
//! the file itself rather than from a byte slice: these files are gigabytes.
//! `linux-perf-data` parses the records; this module only turns them into the
//! vocabulary the queries already understand.
//!
//! This is a child module of [`super`] (declared from `profile.rs`), so it can
//! build the reader's private tables directly instead of duplicating them.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::Path;
use std::time::Duration;

use linux_perf_data::linux_perf_event_reader::{
    CpuMode, EventRecord, Mmap2FileId, SampleFormat, constants::PERF_CONTEXT_MAX,
};
use linux_perf_data::{
    AttributeDescription, DsoInfo, DsoKey, Endianness, PerfFileReader, PerfFileRecord,
};

use super::{Error, FLAG_HAS_ADDRESS, Frame, Lib, Profile, Sample, Stack, Thread, Unit, Weight};

/// Read the perf.data at `path`.
///
/// The file is streamed record by record; it is never held in memory whole.
pub fn read(path: &Path) -> Result<Profile, Error> {
    let file = File::open(path).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })?;
    read_from(BufReader::with_capacity(1 << 20, file))
}

/// Read a perf.data from anything seekable, such as a file or a byte slice.
pub(crate) fn read_from<R: Read + Seek>(reader: R) -> Result<Profile, Error> {
    let PerfFileReader {
        mut perf_file,
        mut record_iter,
    } = PerfFileReader::parse_file(reader)
        .map_err(|error| Error::Format(format!("the perf.data header: {error}")))?;

    let attributes = perf_file.event_attributes();
    let main_attr = main_event(attributes)?;
    let unit = unit_of(attributes[main_attr].name.as_deref());
    let endian = perf_file.endian();
    let build_ids = perf_file.build_ids().unwrap_or_default();
    let mut builder = Builder::new(endian, build_ids, unit);

    loop {
        let record = record_iter
            .next_record(&mut perf_file)
            .map_err(|error| Error::Format(format!("the perf.data records: {error}")))?;
        let Some(record) = record else {
            break;
        };
        match record {
            PerfFileRecord::EventRecord { attr_index, record } => {
                // A record whose body does not parse is not a reason to lose
                // the rest of a multi-gigabyte file; samply skips it too.
                let Ok(parsed) = record.parse() else {
                    continue;
                };
                match parsed {
                    EventRecord::Sample(sample) if attr_index == main_attr => {
                        let (Some(pid), Some(tid)) = (sample.pid, sample.tid) else {
                            continue;
                        };
                        let callchain = sample.callchain.map(|chain| {
                            (0..chain.len())
                                .filter_map(|index| chain.get(index))
                                .collect::<Vec<_>>()
                        });
                        builder.sample(pid, tid, sample.ip, sample.period, callchain.as_deref());
                    }
                    EventRecord::Comm(comm) => {
                        let name = comm.name.as_slice();
                        let name = String::from_utf8_lossy(name.as_ref()).into_owned();
                        builder.comm(comm.pid, comm.tid, name);
                    }
                    EventRecord::Mmap(mmap) => {
                        let path = mmap.path.as_slice();
                        builder.mmap(MmapInput {
                            pid: mmap.pid,
                            address: mmap.address,
                            length: mmap.length,
                            page_offset: mmap.page_offset,
                            path: path.as_ref(),
                            cpu_mode: mmap.cpu_mode,
                            inline_build_id: None,
                        });
                    }
                    EventRecord::Mmap2(mmap) => {
                        let inline_build_id = match &mmap.file_id {
                            Mmap2FileId::BuildId(build_id) => Some(build_id.clone()),
                            Mmap2FileId::InodeAndVersion(_) => None,
                        };
                        let path = mmap.path.as_slice();
                        builder.mmap(MmapInput {
                            pid: mmap.pid,
                            address: mmap.address,
                            length: mmap.length,
                            page_offset: mmap.page_offset,
                            path: path.as_ref(),
                            cpu_mode: mmap.cpu_mode,
                            inline_build_id,
                        });
                    }
                    _ => {}
                }
            }
            PerfFileRecord::UserRecord(_) => {}
        }
    }

    Ok(builder.finish())
}

/// The attribute index whose samples are the profile's own event.
///
/// `perf record` writes the sampled event first, but a file can also carry
/// auxiliary events (sched_switch and friends). The first attribute that
/// samples an IP with a callchain is the one that can become stacks.
/// What the periods count, as well as the event's name says it.
///
/// A period is an event count, never a duration: `cycles` counts cycles and
/// `instructions` instructions, and an event nothing names is just an event.
/// `Unit::Samples` would claim a sample count the weights do not hold.
fn unit_of(event: Option<&str>) -> Unit {
    let Some(event) = event else {
        return Unit::Events;
    };
    let event = event.to_ascii_lowercase();
    if event.contains("cycles") {
        Unit::Cycles
    } else if event.contains("instructions") {
        Unit::Instructions
    } else {
        Unit::Events
    }
}

fn main_event(attributes: &[AttributeDescription]) -> Result<usize, Error> {
    if attributes.is_empty() {
        return Err(Error::Format(
            "perf.data has no event attributes".to_owned(),
        ));
    }
    for (index, attribute) in attributes.iter().enumerate() {
        if has_callchain(attribute.attr.sample_format).is_ok() {
            return Ok(index);
        }
    }
    Err(Error::Unsupported(
        "perf.data without callchains; record it with -g".to_owned(),
    ))
}

/// Whether a sample format can produce a stack at all.
///
/// Without `PERF_SAMPLE_CALLCHAIN` there is nothing to fold: the samples carry
/// no stack, and inventing one from the instruction pointer would be a lie.
fn has_callchain(format: SampleFormat) -> Result<(), Error> {
    if format.contains(SampleFormat::CALLCHAIN) && format.contains(SampleFormat::IP) {
        Ok(())
    } else {
        Err(Error::Unsupported(
            "perf.data without callchains; record it with -g".to_owned(),
        ))
    }
}

/// One mapping record, as the conversion needs it.
struct MmapInput<'a> {
    pid: i32,
    address: u64,
    length: u64,
    page_offset: u64,
    path: &'a [u8],
    cpu_mode: CpuMode,
    inline_build_id: Option<Vec<u8>>,
}

/// One library mapping of a process: where it starts and ends, and which lib.
#[derive(Debug, Clone)]
struct Mapping {
    start: u64,
    end: u64,
    page_offset: u64,
    lib: u32,
}

/// One thread, before its comm is final.
#[derive(Debug, Clone)]
struct ThreadEntry {
    pid: i32,
    tid: i32,
    name: String,
}

/// A frame's identity before it is a row: a library and an image-relative
/// address. The full `u64` is kept here so two addresses that do not fit a
/// `Frame.address` still stay distinct frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FrameKey {
    lib: Option<u32>,
    address: Option<u64>,
}

/// Folds perf.data records into the tables a [`Profile`] holds.
///
/// The conversion is split from the record loop so it can be tested from
/// records alone, without a file: `comm`, `mmap` and `sample` take the same
/// values the parsed records carry.
struct Builder {
    endian: Endianness,
    /// What the sample weights count.
    unit: Unit,
    build_ids: HashMap<DsoKey, DsoInfo>,
    threads: Vec<ThreadEntry>,
    thread_index: HashMap<(i32, i32), usize>,
    /// The latest comm of each (pid, tid).
    comms: HashMap<(i32, i32), String>,
    /// Mappings of each process, in record order.
    mappings: HashMap<i32, Vec<Mapping>>,
    /// Kernel mappings, recorded with a negative pid, shared by every process.
    kernel: Vec<Mapping>,
    libs: Vec<Lib>,
    lib_index: HashMap<(DsoKey, Vec<u8>), u32>,
    frames: Vec<Frame>,
    frame_index: HashMap<FrameKey, u32>,
    strings: Vec<Option<String>>,
    funcs: Vec<Option<u32>>,
    stacks: Vec<Stack>,
    stack_index: HashMap<(u32, Option<u32>), u32>,
    samples: Vec<Sample>,
    total_weight: Weight,
}

impl Builder {
    fn new(endian: Endianness, build_ids: HashMap<DsoKey, DsoInfo>, unit: Unit) -> Self {
        Self {
            endian,
            unit,
            build_ids,
            threads: Vec::new(),
            thread_index: HashMap::new(),
            comms: HashMap::new(),
            mappings: HashMap::new(),
            kernel: Vec::new(),
            libs: Vec::new(),
            lib_index: HashMap::new(),
            frames: Vec::new(),
            frame_index: HashMap::new(),
            strings: Vec::new(),
            funcs: Vec::new(),
            stacks: Vec::new(),
            stack_index: HashMap::new(),
            samples: Vec::new(),
            total_weight: Weight::ZERO,
        }
    }

    /// Record a comm, keeping the latest for a thread.
    fn comm(&mut self, pid: i32, tid: i32, name: String) {
        if tid == 0 {
            // The idle thread has no useful stack; samply drops it too.
            return;
        }
        self.comms.insert((pid, tid), name);
    }

    /// Record an executable (or any) mapping of a process.
    fn mmap(&mut self, record: MmapInput<'_>) {
        let MmapInput {
            pid,
            address,
            length,
            page_offset,
            path,
            cpu_mode,
            inline_build_id,
        } = record;
        if length == 0 {
            return;
        }
        // The same canonicalization samply uses: anonymous and stack mappings
        // are not libraries, while the kernel, vdso and kernel modules are.
        let Some(key) = DsoKey::detect(path, cpu_mode) else {
            return;
        };
        let build_id =
            inline_build_id.or_else(|| self.build_ids.get(&key).map(|info| info.build_id.clone()));
        let lib = self.lib(&key, build_id);
        // Kernel mappings are recorded with a negative pid and, for the kernel
        // text image, a page offset equal to the mapping's virtual address.
        // samply maps the kernel image with relative address 0 at its start, so
        // the address is relative to the mapping, not to a file offset.
        let page_offset = if pid < 0 { 0 } else { page_offset };
        let mapping = Mapping {
            start: address,
            end: address.saturating_add(length),
            page_offset,
            lib,
        };
        if pid < 0 {
            self.kernel.push(mapping);
        } else {
            self.mappings.entry(pid).or_default().push(mapping);
        }
    }

    /// The index of the library `key` names, adding it once.
    fn lib(&mut self, key: &DsoKey, build_id: Option<Vec<u8>>) -> u32 {
        let dedup = (key.clone(), build_id.clone().unwrap_or_default());
        if let Some(&index) = self.lib_index.get(&dedup) {
            return index;
        }
        let index = self.libs.len() as u32;
        let name = key.name().to_owned();
        self.libs.push(Lib {
            name: Some(name.clone()),
            debug_name: Some(name),
            breakpad_id: build_id
                .as_deref()
                .and_then(|id| breakpad_id(id, self.endian)),
            code_id: build_id.as_deref().map(hex),
        });
        self.lib_index.insert(dedup, index);
        index
    }

    /// One sample: its thread, its callchain and its weight.
    ///
    /// The callchain is leaf-first, as perf writes it; the stack table is
    /// built so a node's parent is its caller, exactly like the JSON reader's
    /// `prefixOffset` column.
    fn sample(
        &mut self,
        pid: i32,
        tid: i32,
        ip: Option<u64>,
        period: Option<u64>,
        callchain: Option<&[u64]>,
    ) {
        if tid == 0 {
            return;
        }
        let thread = self.thread(pid, tid);

        let mut addresses: Vec<u64> = callchain
            .unwrap_or_default()
            .iter()
            .copied()
            // Context markers (`PERF_CONTEXT_KERNEL` and friends) are not
            // addresses; they are all at or above this value.
            .filter(|address| *address < PERF_CONTEXT_MAX)
            .collect();
        if addresses.is_empty()
            && let Some(ip) = ip
        {
            // samply does the same when a callchain is empty: the instruction
            // pointer alone is still an honest one-frame stack.
            addresses.push(ip);
        }

        let mut parent = None;
        for address in addresses.iter().rev() {
            let frame = self.frame(pid, *address);
            let index = self.stack(frame, parent);
            parent = Some(index);
        }

        let weight = Weight::new(period.map_or(1.0, |period| period as f64));
        self.total_weight.add(weight);
        self.samples.push(Sample {
            thread,
            stack: parent,
            weight,
        });
    }

    /// The index of a thread, adding it on first sight.
    fn thread(&mut self, pid: i32, tid: i32) -> usize {
        if let Some(&index) = self.thread_index.get(&(pid, tid)) {
            return index;
        }
        let index = self.threads.len();
        let name = self
            .comms
            .get(&(pid, tid))
            .cloned()
            .unwrap_or_else(|| format!("[tid {tid}]"));
        self.threads.push(ThreadEntry { pid, tid, name });
        self.thread_index.insert((pid, tid), index);
        index
    }

    /// The frame for `address`, resolving it against the process's mappings.
    fn frame(&mut self, pid: i32, address: u64) -> u32 {
        let mapping = self
            .mappings
            .get(&pid)
            .and_then(|mappings| find_mapping(mappings, address))
            .or_else(|| find_mapping(&self.kernel, address));
        let key = match mapping {
            Some(mapping) => FrameKey {
                lib: Some(mapping.lib),
                address: Some(
                    address
                        .wrapping_sub(mapping.start)
                        .wrapping_add(mapping.page_offset),
                ),
            },
            None => FrameKey {
                lib: None,
                address: None,
            },
        };
        if let Some(&index) = self.frame_index.get(&key) {
            return index;
        }

        let index = self.frames.len() as u32;
        let (func, flags) = match (key.lib, key.address) {
            (Some(lib), Some(address)) => {
                let library = self.libs[lib as usize]
                    .name
                    .as_deref()
                    .unwrap_or(super::UNKNOWN);
                let name = format!("{library}+0x{address:x}");
                let string = self.strings.len() as u32;
                self.strings.push(Some(name));
                let func = self.funcs.len() as u32;
                self.funcs.push(Some(string));
                (Some(func), FLAG_HAS_ADDRESS)
            }
            _ => (None, 0),
        };
        self.frames.push(Frame {
            func,
            lib: key.lib,
            category: None,
            address: key.address.and_then(|address| u32::try_from(address).ok()),
            flags,
        });
        self.frame_index.insert(key, index);
        index
    }

    /// The stack node for `frame` under `parent`, shared when it repeats.
    fn stack(&mut self, frame: u32, parent: Option<u32>) -> u32 {
        if let Some(&index) = self.stack_index.get(&(frame, parent)) {
            return index;
        }
        let index = self.stacks.len() as u32;
        self.stacks.push(Stack { frame, parent });
        self.stack_index.insert((frame, parent), index);
        index
    }

    /// Turn the collected records into the profile the queries read.
    fn finish(self) -> Profile {
        let threads: Vec<Thread> = self
            .threads
            .iter()
            .map(|entry| {
                let name = self
                    .comms
                    .get(&(entry.pid, entry.tid))
                    .cloned()
                    .unwrap_or_else(|| entry.name.clone());
                // The main thread is the one whose tid is the pid.
                let process = self
                    .comms
                    .get(&(entry.pid, entry.pid))
                    .cloned()
                    .unwrap_or_else(|| name.clone());
                Thread { name, process }
            })
            .collect();
        let sample_count = self.samples.len() as u64;
        Profile {
            // A perf sample's weight is its event period, an event count, not
            // a duration: even when the sample carries a timestamp, nothing
            // here can turn cycles into milliseconds. The unit names what the
            // event counts, when its name says.
            unit: self.unit,
            interval: Duration::ZERO,
            total_weight: self.total_weight,
            sample_count,
            thread_count: threads.len(),
            strings: self.strings,
            funcs: self.funcs,
            frames: self.frames,
            stacks: self.stacks,
            libs: self.libs,
            categories: Vec::new(),
            symbolicated: false,
            threads,
            samples: self.samples,
        }
    }
}

/// The most recent mapping containing `address`.
fn find_mapping(mappings: &[Mapping], address: u64) -> Option<&Mapping> {
    mappings
        .iter()
        .rev()
        .find(|mapping| mapping.start <= address && address < mapping.end)
}

/// A build ID as the breakpad text a profile spells it with.
///
/// An ELF build ID is not a UUID, but breakpad and the symbol servers treat
/// its first 16 bytes as one: the first three fields are read in the file's
/// endianness and written back big-endian. This mirrors samply's
/// `DebugId::from_identifier`, so the ids match the ones its import writes.
fn breakpad_id(build_id: &[u8], endian: Endianness) -> Option<String> {
    if build_id.is_empty() {
        return None;
    }
    let mut bytes = [0u8; 16];
    let shared = build_id.len().min(bytes.len());
    bytes[..shared].copy_from_slice(&build_id[..shared]);
    if endian == Endianness::LittleEndian {
        bytes[..4].reverse();
        bytes[4..6].reverse();
        bytes[6..8].reverse();
    }
    if bytes.iter().all(|byte| *byte == 0) {
        return None;
    }
    let mut text = String::with_capacity(33);
    for byte in bytes {
        write!(text, "{byte:02X}").expect("writing to a String cannot fail");
    }
    // A breakpad id always carries an appendix; zero is the only one here.
    text.push('0');
    Some(text)
}

/// A build ID as lowercase hex, for `libs[].codeId`.
fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(text, "{byte:02x}").expect("writing to a String cannot fail");
    }
    text
}

#[cfg(test)]
mod tests {
    use linux_perf_data::linux_perf_event_reader::SampleFormat;

    use super::*;

    fn builder() -> Builder {
        Builder::new(Endianness::LittleEndian, HashMap::new(), Unit::Events)
    }

    #[test]
    fn the_event_name_decides_the_unit() {
        assert_eq!(unit_of(Some("armv8_pmuv3_0/cycles/P")), Unit::Cycles);
        assert_eq!(unit_of(Some("instructions")), Unit::Instructions);
        assert_eq!(unit_of(Some("cache-misses")), Unit::Events);
        assert_eq!(unit_of(None), Unit::Events);
    }

    fn map(
        builder: &mut Builder,
        pid: i32,
        address: u64,
        length: u64,
        page_offset: u64,
        path: &[u8],
        cpu_mode: CpuMode,
    ) {
        builder.mmap(MmapInput {
            pid,
            address,
            length,
            page_offset,
            path,
            cpu_mode,
            inline_build_id: None,
        });
    }

    #[test]
    fn a_callchain_becomes_a_parent_linked_stack() {
        let mut builder = builder();
        builder.comm(100, 100, "main".to_owned());
        builder.comm(100, 101, "worker".to_owned());
        map(
            &mut builder,
            100,
            0x1000,
            0x1000,
            0,
            b"/usr/lib/libc.so.6",
            CpuMode::User,
        );
        // Leaf-first: 0x1100 is the innermost frame, 0x1000 its caller.
        builder.sample(100, 101, Some(0x1100), Some(7), Some(&[0x1100, 0x1000]));
        let profile = builder.finish();

        assert_eq!(profile.unit(), Unit::Events);
        assert_eq!(profile.sample_count(), 1);
        assert_eq!(profile.total_weight(), Weight::new(7.0));
        assert_eq!(profile.thread_count(), 1);
        assert_eq!(profile.thread_name(0), "worker");
        assert_eq!(profile.thread_process(0), "main");

        let sample = &profile.samples()[0];
        let leaf = sample.stack.unwrap();
        assert_eq!(profile.frame_name(leaf), "libc.so.6+0x100");
        assert_eq!(profile.frame_dso(leaf), "libc.so.6");
        assert_eq!(profile.frame_address(leaf), Some(0x100));
        let caller = profile.stack_parent(leaf).unwrap();
        assert_eq!(profile.frame_name(caller), "libc.so.6+0x0");
        assert_eq!(profile.stack_parent(caller), None);

        assert_eq!(profile.lib_debug_id(0), None);
    }

    #[test]
    fn context_markers_are_not_frames() {
        let mut builder = builder();
        map(
            &mut builder,
            1,
            0x1000,
            0x1000,
            0,
            b"/usr/lib/libc.so.6",
            CpuMode::User,
        );
        builder.sample(
            1,
            1,
            None,
            Some(1),
            Some(&[0x1100, PERF_CONTEXT_MAX, 0x1000]),
        );
        let profile = builder.finish();
        let leaf = profile.samples()[0].stack.unwrap();
        let caller = profile.stack_parent(leaf).unwrap();
        assert_eq!(profile.frame_name(leaf), "libc.so.6+0x100");
        assert_eq!(profile.frame_name(caller), "libc.so.6+0x0");
        assert_eq!(profile.stack_parent(caller), None);
    }

    #[test]
    fn an_empty_callchain_falls_back_to_the_ip() {
        let mut builder = builder();
        map(
            &mut builder,
            1,
            0x1000,
            0x1000,
            0,
            b"/usr/lib/libc.so.6",
            CpuMode::User,
        );
        builder.sample(1, 1, Some(0x1234), Some(1), Some(&[]));
        let profile = builder.finish();
        let leaf = profile.samples()[0].stack.unwrap();
        assert_eq!(profile.frame_name(leaf), "libc.so.6+0x234");
        assert_eq!(profile.stack_parent(leaf), None);
    }

    #[test]
    fn a_missing_period_weighs_one() {
        let mut builder = builder();
        builder.sample(1, 1, None, None, Some(&[0x1234]));
        let profile = builder.finish();
        assert_eq!(profile.total_weight(), Weight::new(1.0));
    }

    #[test]
    fn an_unmapped_address_is_unknown() {
        let mut builder = builder();
        builder.sample(1, 1, None, Some(1), Some(&[0x1234]));
        let profile = builder.finish();
        let leaf = profile.samples()[0].stack.unwrap();
        assert_eq!(profile.frame_name(leaf), "[unknown]");
        assert_eq!(profile.frame_dso(leaf), "[unknown]");
        assert_eq!(profile.frame_address(leaf), None);
    }

    #[test]
    fn the_kernel_mapping_is_shared_by_every_process() {
        let mut builder = builder();
        map(
            &mut builder,
            -1,
            0xffff_8000_0000_0000,
            0x1000,
            0,
            b"[kernel.kallsyms]_text",
            CpuMode::Kernel,
        );
        builder.sample(42, 42, None, Some(1), Some(&[0xffff_8000_0000_0100]));
        let profile = builder.finish();
        let leaf = profile.samples()[0].stack.unwrap();
        assert_eq!(profile.frame_name(leaf), "[kernel.kallsyms]+0x100");
        assert_eq!(profile.frame_dso(leaf), "[kernel.kallsyms]");
    }

    #[test]
    fn a_repeated_stack_is_shared() {
        let mut builder = builder();
        map(
            &mut builder,
            1,
            0x1000,
            0x1000,
            0,
            b"/usr/lib/libc.so.6",
            CpuMode::User,
        );
        builder.sample(1, 1, None, Some(1), Some(&[0x1100, 0x1000]));
        builder.sample(1, 1, None, Some(1), Some(&[0x1100, 0x1000]));
        let profile = builder.finish();
        assert_eq!(profile.samples().len(), 2);
        assert_eq!(profile.samples()[0].stack, profile.samples()[1].stack);
        // Two frames and two stack nodes, not four.
        assert_eq!(profile.frame_count(), 2);
        assert_eq!(profile.stack_count(), 2);
    }

    #[test]
    fn the_idle_thread_is_dropped() {
        let mut builder = builder();
        builder.comm(0, 0, "swapper".to_owned());
        builder.sample(0, 0, None, Some(1), Some(&[0x1234]));
        let profile = builder.finish();
        assert_eq!(profile.sample_count(), 0);
        assert_eq!(profile.thread_count(), 0);
    }

    #[test]
    fn a_sample_format_without_a_callchain_is_unsupported() {
        let error = has_callchain(SampleFormat::IP | SampleFormat::TID).unwrap_err();
        assert!(
            matches!(&error, Error::Unsupported(message) if message.contains("without callchains")),
            "{error}"
        );
        assert!(has_callchain(SampleFormat::IP | SampleFormat::CALLCHAIN).is_ok());
    }

    #[test]
    fn an_empty_input_is_a_format_error() {
        let empty: &[u8] = &[];
        let error = read_from(std::io::Cursor::new(empty)).unwrap_err();
        assert!(matches!(&error, Error::Format(_)), "{error}");
    }

    #[test]
    fn a_truncated_header_is_a_format_error() {
        let error = read_from(std::io::Cursor::new(b"PERF".as_slice())).unwrap_err();
        assert!(
            matches!(&error, Error::Format(message) if message.contains("perf.data header")),
            "{error}"
        );
    }
}
