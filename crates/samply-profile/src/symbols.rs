//! Where function names come from.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;

use debugid::DebugId;
use serde_json::Value;
use winnow_args::ValueEnum;

use crate::profile::{Error, Profile, Source};
use crate::symbol_server::Server;

/// Where function names come from.
///
/// samply embeds no symbols by default: frames carry a library and a relative
/// address, and the front end asks for the names later. `wholesym` is not
/// linked here, so the two sources are the companion file samply can write and
/// the server it can run.
#[derive(ValueEnum, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[arg(rename_all = "kebab-case")]
pub enum SymbolMode {
    /// The names the profile carries, plus its `.syms.json` if it has one.
    #[default]
    Auto,
    /// Only the `.syms.json` samply writes beside a presymbolicated profile.
    Sidecar,
    /// Ask a `samply load` server (started for the profile) through
    /// `POST /{token}/symbolicate/v5`.
    Server,
    /// Never resolve: a frame without a name stays `[unknown]`.
    None,
}

/// How many frames a symbol source could name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Frames the source gave a name to.
    pub resolved: u64,
    /// Frames it was asked about.
    pub total: u64,
}

impl Coverage {
    /// `resolved` as a share of `total`, between 0 and 1.
    pub fn share(&self) -> f64 {
        if self.total > 0 {
            self.resolved as f64 / self.total as f64
        } else {
            0.0
        }
    }
}

/// The names a profile's frames resolve to.
///
/// The profile's own tables are the base; a `.syms.json` or a symbol server
/// can override some frames through [`Symbols::name`]. The map is per frame,
/// and only frames such a source may safely override are in it: an inlined
/// frame shares its library and address with the frame around it, so a
/// per-frame override would be silently wrong there.
///
/// In `server` mode this owns the `samply load` child that answered: dropping
/// the `Symbols` kills and reaps it, so a query must keep it alive for as long
/// as it reads names.
#[derive(Debug, Default)]
pub struct Symbols {
    coverage: Coverage,
    external: HashMap<u32, Box<str>>,
    warning: Option<String>,
    /// The symbol server child, when `server` mode started one.
    server: Option<Server>,
}

impl Symbols {
    /// How much of the profile could be named, for a status line.
    pub fn coverage(&self) -> Coverage {
        self.coverage
    }

    /// The name a symbol source resolved `frame` to, if it has one of its own.
    ///
    /// `None` means "keep the profile's name", not "no name at all".
    pub fn name(&self, frame: u32) -> Option<&str> {
        self.external.get(&frame).map(|name| name.as_ref())
    }

    /// What a lenient mode could not read, for a status line.
    ///
    /// `auto` reports a malformed or unreadable sidecar here and keeps the
    /// profile's names; `sidecar`, which was asked for it explicitly, fails
    /// instead.
    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }
}

#[cfg(test)]
impl Symbols {
    /// A source that names the given frames, for query tests that need a
    /// resolved name without a sidecar file.
    pub(crate) fn with_names(names: &[(u32, &str)]) -> Self {
        let external = names
            .iter()
            .map(|&(frame, name)| (frame, Box::<str>::from(name)))
            .collect();
        Self {
            external,
            ..Self::default()
        }
    }
}

/// Resolve the frames of `source` the way `mode` says.
///
/// A profile carries the names samply had at record time, and a
/// presymbolicated one carries all of them, so those are a source in their
/// own right: `auto` uses them and only expects more when a `.syms.json`
/// companion sits beside the file. `none` reports no coverage at all because
/// nothing was asked. `server` also starts `samply load` and asks it for the
/// frames still unresolved after the profile and the sidecar; a server that
/// cannot start or answer is an error rather than a half-named profile.
pub fn attach(source: &Source, mode: SymbolMode) -> Result<Symbols, Error> {
    let profile = source.profile();
    match mode {
        SymbolMode::None => Ok(Symbols::default()),
        SymbolMode::Auto => {
            // A symbolicated profile already has every name the sidecar could
            // add, and its frames no longer share the addresses the sidecar
            // was written for.
            if profile.symbolicated() {
                return Ok(profile_names(profile));
            }
            let (external, warning) = lenient_sidecar(profile, source.path());
            Ok(finish(profile, external, warning))
        }
        SymbolMode::Sidecar => {
            let path = find_sidecar(source.path()).ok_or_else(|| {
                Error::Usage(format!(
                    "no `.syms.json` beside {}",
                    source.path().display()
                ))
            })?;
            let bytes = std::fs::read(&path).map_err(|source| Error::Io {
                path: path.clone(),
                source,
            })?;
            let external = sidecar_names(&bytes, profile)?;
            Ok(finish(profile, external, None))
        }
        SymbolMode::Server => {
            // The sidecar is exact and cheap, so it still runs first; the
            // server is only asked about what it could not name.
            let (mut external, sidecar_warning) = lenient_sidecar(profile, source.path());
            let server = Server::start(source.path())?;
            let (extra, server_warning) = server.resolve(profile, &external)?;
            external.extend(extra);
            let warning = match (sidecar_warning, server_warning) {
                (Some(first), Some(second)) => Some(format!("{first}; {second}")),
                (first, second) => first.or(second),
            };
            let mut symbols = finish(profile, external, warning);
            // Keep the child alive in the returned value: it serves the names
            // the query is about to read.
            symbols.server = Some(server);
            Ok(symbols)
        }
    }
}

/// The sidecar's names when there is one, read leniently.
///
/// A missing companion is no names; a malformed or unreadable one is no names
/// and a warning, because the profile's own names still stand.
fn lenient_sidecar(profile: &Profile, path: &Path) -> (HashMap<u32, Box<str>>, Option<String>) {
    // A symbolicated profile already has every name the sidecar could add.
    if profile.symbolicated() {
        return (HashMap::new(), None);
    }
    let Some(path) = find_sidecar(path) else {
        return (HashMap::new(), None);
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => return (HashMap::new(), Some(format!("{}: {error}", path.display()))),
    };
    match sidecar_names(&bytes, profile) {
        Ok(external) => (external, None),
        Err(error) => (HashMap::new(), Some(format!("{}: {error}", path.display()))),
    }
}

/// The names the profile already carries, and how many frames have one.
fn profile_names(profile: &Profile) -> Symbols {
    finish(profile, HashMap::new(), None)
}

/// Assemble a symbol source and measure what its final names cover.
///
/// `total` is every frame in the profile, and `resolved` counts a frame only
/// when its final name is a real one: `[unknown]` is the profile's placeholder
/// and `0x1a2b` is how an unsymbolicated native frame is named after its
/// address, so counting either as resolved would report a raw profile as
/// fully symbolicated.
fn finish(profile: &Profile, external: HashMap<u32, Box<str>>, warning: Option<String>) -> Symbols {
    let total = profile.frame_count() as u64;
    let resolved = (0..profile.frame_count() as u32)
        .filter(|frame| {
            let name = external
                .get(frame)
                .map(|name| &**name)
                .unwrap_or_else(|| profile.frame_name(*frame));
            is_resolved(name)
        })
        .count() as u64;
    Symbols {
        coverage: Coverage { resolved, total },
        external,
        warning,
        server: None,
    }
}

/// Whether `name` says something about the frame rather than where it was.
///
/// An empty name says nothing, and a sidecar can hand one over: it must not
/// count as resolved, nor blank a row. The symbol server uses the same rule to
/// decide which frames are still worth asking about.
pub(crate) fn is_resolved(name: &str) -> bool {
    !name.trim().is_empty() && name != "[unknown]" && !is_hex_address(name)
}

/// Whether `name` is the `0x1a2b` placeholder for a raw address.
///
/// samply writes it lowercase with at least one digit; the uppercase prefix is
/// accepted because nothing in the format forbids it, but a bare `0x` is a
/// name, not an address.
fn is_hex_address(name: &str) -> bool {
    name.strip_prefix("0x")
        .or_else(|| name.strip_prefix("0X"))
        .is_some_and(|digits| {
            !digits.is_empty() && digits.chars().all(|digit| digit.is_ascii_hexdigit())
        })
}

/// The `.syms.json` candidates for the profile at `path`, in the order to try.
///
/// Three writers spelled the companion differently:
///
/// - `prof.syms.json`, the one samply itself computes by dropping every
///   extension;
/// - `prof.json.syms.json`, from a writer that kept the profile's inner name;
/// - `prof.jslb.syms.json`, from one that dropped only the compression.
///
/// For `prof.jslb.gz` that is exactly those three.
fn sidecar_paths(path: &Path) -> Vec<PathBuf> {
    let mut base = path.to_path_buf();
    while base.extension().is_some() {
        base.set_extension("");
    }
    let mut all = base.clone();
    all.set_extension("syms.json");
    let mut inner = base;
    inner.set_extension("json.syms.json");
    let mut compressed = path.to_path_buf();
    if compressed.extension().is_some() {
        compressed.set_extension("");
    }
    // Append, do not replace: the remaining extension is part of the name.
    let mut name = compressed.into_os_string();
    name.push(".syms.json");
    vec![all, inner, PathBuf::from(name)]
}

/// The first `.syms.json` actually beside the profile.
fn find_sidecar(path: &Path) -> Option<PathBuf> {
    sidecar_paths(path)
        .into_iter()
        .find(|candidate| candidate.exists())
}

/// One library's symbols, read out of a sidecar.
#[derive(Debug, Default)]
struct SidecarLibrary {
    /// `symbol_table[i].symbol`, an index into the string table.
    symbols: Vec<u32>,
    /// `(rva, index into symbols)`, sorted by rva for an exact lookup.
    known_addresses: Vec<(u32, u32)>,
}

/// A parsed `.syms.json`: the shared string table and the libraries by id.
#[derive(Debug, Default)]
struct Sidecar {
    string_table: Vec<String>,
    libraries: HashMap<DebugId, SidecarLibrary>,
}

impl Sidecar {
    /// Parse the sidecar. Every index is bounds-checked as it is read, so a
    /// malformed file is an error and never a panic.
    fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|error| format_error(&format!("it is not JSON: {error}")))?;
        // `null` is the format's "no symbols at all", not a malformed file.
        if value.is_null() {
            return Ok(Self::default());
        }
        let object = value
            .as_object()
            .ok_or_else(|| format_error("it is not an object"))?;
        let string_table = object
            .get("string_table")
            .and_then(Value::as_array)
            .ok_or_else(|| format_error("string_table is missing"))?;
        let string_table: Vec<String> = string_table
            .iter()
            .enumerate()
            .map(|(index, value)| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format_error(&format!("string_table[{index}] is not a string")))
            })
            .collect::<Result<_, _>>()?;
        let data = object
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| format_error("data is missing"))?;

        let mut libraries = HashMap::new();
        for (library_index, library) in data.iter().enumerate() {
            let debug_id = library
                .get("debug_id")
                .and_then(Value::as_str)
                .and_then(|text| DebugId::from_str(text).ok())
                .ok_or_else(|| {
                    format_error(&format!(
                        "data[{library_index}].debug_id is missing or not a debug id"
                    ))
                })?;
            // A nil id is what a JIT or vdso module has: it names nothing, and
            // the profile side refuses to match it, so drop the entry.
            if debug_id.is_nil() {
                continue;
            }
            let symbol_table = library
                .get("symbol_table")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    format_error(&format!("data[{library_index}].symbol_table is missing"))
                })?;
            let mut symbols = Vec::with_capacity(symbol_table.len());
            for (index, symbol) in symbol_table.iter().enumerate() {
                let string = symbol
                    .get("symbol")
                    .and_then(Value::as_u64)
                    .and_then(|value| usize::try_from(value).ok())
                    .filter(|value| *value < string_table.len())
                    .ok_or_else(|| {
                        format_error(&format!(
                            "data[{library_index}].symbol_table[{index}].symbol \
                             is missing or past string_table"
                        ))
                    })?;
                symbols.push(u32::try_from(string).map_err(|_| {
                    format_error(&format!(
                        "data[{library_index}].symbol_table[{index}].symbol \
                         does not fit in an index"
                    ))
                })?);
            }
            let known_addresses = library
                .get("known_addresses")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    format_error(&format!("data[{library_index}].known_addresses is missing"))
                })?;
            let mut addresses = Vec::with_capacity(known_addresses.len());
            for (index, pair) in known_addresses.iter().enumerate() {
                let pair = pair
                    .as_array()
                    .filter(|pair| pair.len() == 2)
                    .ok_or_else(|| {
                        format_error(&format!(
                            "data[{library_index}].known_addresses[{index}] is not a pair"
                        ))
                    })?;
                let rva = pair[0]
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or_else(|| {
                        format_error(&format!(
                            "data[{library_index}].known_addresses[{index}] has no rva"
                        ))
                    })?;
                let symbol = pair[1]
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok())
                    .filter(|value| *value < symbols.len())
                    .ok_or_else(|| {
                        format_error(&format!(
                            "data[{library_index}].known_addresses[{index}] \
                             points past symbol_table"
                        ))
                    })?;
                let symbol = u32::try_from(symbol).map_err(|_| {
                    format_error(&format!(
                        "data[{library_index}].known_addresses[{index}] \
                         does not fit in an index"
                    ))
                })?;
                addresses.push((rva, symbol));
            }
            addresses.sort_unstable_by_key(|(rva, _)| *rva);
            // An rva may only mean one thing: the exact lookup would pick
            // arbitrarily between two entries, so a conflict is malformed and
            // a repeat of the same answer is dropped.
            let mut unique: Vec<(u32, u32)> = Vec::with_capacity(addresses.len());
            for (rva, symbol) in addresses {
                match unique.last() {
                    Some(&(last_rva, last_symbol)) if last_rva == rva => {
                        if last_symbol != symbol {
                            return Err(format_error(&format!(
                                "data[{library_index}].known_addresses maps rva {rva:#x} \
                                 to two symbols"
                            )));
                        }
                    }
                    _ => unique.push((rva, symbol)),
                }
            }
            if libraries
                .insert(
                    debug_id,
                    SidecarLibrary {
                        symbols,
                        known_addresses: unique,
                    },
                )
                .is_some()
            {
                return Err(format_error(&format!(
                    "data[{library_index}] repeats debug id {debug_id}"
                )));
            }
        }
        Ok(Self {
            string_table,
            libraries,
        })
    }

    /// The name for `rva` in `library`, if the sidecar knows that exact address.
    ///
    /// `known_addresses` is an exact match, not a range: an address that was
    /// not sampled when the sidecar was written has no answer.
    fn name(&self, library: &SidecarLibrary, rva: u32) -> Option<&str> {
        let position = library
            .known_addresses
            .binary_search_by_key(&rva, |(address, _)| *address)
            .ok()?;
        let symbol = *library
            .symbols
            .get(library.known_addresses[position].1 as usize)?;
        self.string_table.get(symbol as usize).map(String::as_str)
    }
}

/// The names a sidecar gives the profile's frames.
///
/// Modules match by [`DebugId`] (the profile spells it as breakpad text, the
/// sidecar hyphenated) and frames by exact image-relative address. A frame is
/// only overridden when it is a real frame: an inlined frame shares its
/// library and address with the frame around it, and a symbolicated profile
/// already has the answer.
fn sidecar_names(bytes: &[u8], profile: &Profile) -> Result<HashMap<u32, Box<str>>, Error> {
    let sidecar = Sidecar::parse(bytes)?;
    let mut external = HashMap::new();
    if profile.symbolicated() {
        return Ok(external);
    }
    let debug_ids: Vec<Option<DebugId>> = (0..profile.lib_count() as u32)
        .map(|lib| profile.lib_debug_id(lib))
        .collect();
    for frame in 0..profile.frame_count() as u32 {
        if profile.frame_is_inlined(frame) {
            continue;
        }
        let Some(lib) = profile.frame_lib(frame) else {
            continue;
        };
        let Some(debug_id) = debug_ids.get(lib as usize).copied().flatten() else {
            continue;
        };
        let Some(library) = sidecar.libraries.get(&debug_id) else {
            continue;
        };
        let Some(address) = profile.frame_address(frame) else {
            continue;
        };
        if let Some(name) = sidecar.name(library, address)
            && !name.trim().is_empty()
        {
            external.insert(frame, Box::<str>::from(name));
        }
    }
    Ok(external)
}

/// A sidecar problem, with the file named and [`Error::Format`]'s wording.
fn format_error(message: &str) -> Error {
    Error::Format(format!("the `.syms.json`: {message}"))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::profile::read_profile;

    /// The same id as breakpad text and as the sidecar writes it.
    fn debug_id() -> DebugId {
        DebugId::from_str("dfb8e43a-f242-3d73-a453-aeb6a777ef75").unwrap()
    }

    /// A minimal profile with `frames` native frames, all in library 0 at the
    /// addresses and flags given.
    fn profile(
        libs: &str,
        symbolicated: bool,
        flags: &str,
        addresses: &str,
        names: &str,
    ) -> Profile {
        let frames = flags.split(',').count();
        let indexes: Vec<String> = (0..frames).map(|index| index.to_string()).collect();
        let indexes = indexes.join(",");
        let zeros = vec!["0"; frames].join(",");
        let libs_column = vec!["0"; frames].join(",");
        read_profile(
            format!(
                r#"{{
                    "meta": {{"interval": 1, "symbolicated": {symbolicated}}},
                    "libs": {libs},
                    "shared": {{
                        "stackTable": {{"length": {frames}, "prefixOffset": [{zeros}], "frame": [{indexes}]}},
                        "frameTable": {{"length": {frames}, "flags": [{flags}], "func": [{indexes}], "lib": [{libs_column}], "address": [{addresses}]}},
                        "funcTable": {{"length": {frames}, "name": [{indexes}]}},
                        "stringArray": {names}
                    }},
                    "threads": []
                }}"#
            )
            .as_bytes(),
        )
        .unwrap()
    }

    fn libs(breakpad: &str) -> String {
        format!(r#"[{{"name": "libx.so", "debugName": "libx.so", "breakpadId": "{breakpad}"}}]"#)
    }

    /// A sidecar naming rva 0x1234 of `debug_id()` "resolved".
    fn sidecar(known: &str, symbols: &str, strings: &str) -> String {
        format!(
            r#"{{"string_table": {strings}, "data": [{{
                "debug_name": "libx.so",
                "debug_id": "{}",
                "code_id": "",
                "symbol_table": {symbols},
                "known_addresses": {known}
            }}]}}"#,
            debug_id()
        )
    }

    fn names(bytes: &str, profile: &Profile) -> Result<HashMap<u32, Box<str>>, Error> {
        sidecar_names(bytes.as_bytes(), profile)
    }

    #[test]
    fn breakpad_and_display_spellings_of_one_id_match() {
        let breakpad = debug_id().breakpad().to_string();
        // The profile writes breakpad (uppercase, no hyphens); the sidecar
        // writes the display form (hyphenated, lowercase).
        assert_ne!(breakpad, debug_id().to_string());
        let profile = profile(&libs(&breakpad), false, "2", "4660", r#"["0x1234"]"#);
        let external = names(
            &sidecar(
                "[[4660, 0]]",
                r#"[{"rva": 4660, "symbol": 1}]"#,
                r#"["UNKNOWN", "main"]"#,
            ),
            &profile,
        )
        .unwrap();
        assert_eq!(external.get(&0).map(|name| &**name), Some("main"));
    }

    #[test]
    fn an_address_the_sidecar_does_not_know_is_a_miss() {
        let profile = profile(
            &libs(&debug_id().breakpad().to_string()),
            false,
            "2",
            "4660",
            r#"["0x1234"]"#,
        );
        // The rva is close, but `known_addresses` is an exact match.
        let external = names(
            &sidecar(
                "[[4659, 0]]",
                r#"[{"rva": 4659, "symbol": 1}]"#,
                r#"["UNKNOWN", "main"]"#,
            ),
            &profile,
        )
        .unwrap();
        assert!(external.is_empty());
    }

    #[test]
    fn a_malformed_index_is_a_format_error_not_a_panic() {
        let profile = profile(
            &libs(&debug_id().breakpad().to_string()),
            false,
            "2",
            "4660",
            r#"["0x1234"]"#,
        );
        let cases = [
            // symbol_table[0].symbol is past string_table
            sidecar(
                "[[4660, 0]]",
                r#"[{"rva": 4660, "symbol": 9}]"#,
                r#"["UNKNOWN"]"#,
            ),
            // known_addresses points past symbol_table
            sidecar(
                "[[4660, 9]]",
                r#"[{"rva": 4660, "symbol": 0}]"#,
                r#"["UNKNOWN"]"#,
            ),
            // a known address is not a pair
            sidecar(
                "[[4660]]",
                r#"[{"rva": 4660, "symbol": 0}]"#,
                r#"["UNKNOWN"]"#,
            ),
            // string_table has a non-string
            sidecar("[[4660, 0]]", r#"[{"rva": 4660, "symbol": 0}]"#, r#"[7]"#),
            // not even the shape the format promises
            r#"{"data": []}"#.to_owned(),
        ];
        for case in cases {
            let error = names(&case, &profile).unwrap_err();
            assert!(matches!(error, Error::Format(_)), "{case}: {error}");
        }
    }

    #[test]
    fn an_unsorted_known_addresses_resolves_every_rva() {
        let profile = profile(
            &libs(&debug_id().breakpad().to_string()),
            false,
            "2,2",
            "4660,5000",
            r#"["0x1234", "0x1388"]"#,
        );
        // Written in the wrong order on purpose: the reader sorts.
        let external = names(
            &sidecar(
                "[[5000, 0], [4660, 0]]",
                r#"[{"rva": 4660, "symbol": 1}]"#,
                r#"["UNKNOWN", "main"]"#,
            ),
            &profile,
        )
        .unwrap();
        assert_eq!(external.get(&0).map(|name| &**name), Some("main"));
        assert_eq!(external.get(&1).map(|name| &**name), Some("main"));
    }

    #[test]
    fn a_null_sidecar_names_nothing() {
        let profile = profile("[]", false, "0", "0", r#"["main"]"#);
        assert!(names("null", &profile).unwrap().is_empty());
    }

    #[test]
    fn a_repeated_or_conflicting_entry_is_a_format_error() {
        let profile = profile(
            &libs(&debug_id().breakpad().to_string()),
            false,
            "2",
            "4660",
            r#"["0x1234"]"#,
        );
        // The same module listed twice.
        let twice = format!(
            r#"{{"string_table": ["UNKNOWN", "main"], "data": [
                {{"debug_name": "libx.so", "debug_id": "{id}", "code_id": "",
                  "symbol_table": [{{"rva": 4660, "symbol": 1}}],
                  "known_addresses": [[4660, 0]]}},
                {{"debug_name": "libx.so", "debug_id": "{id}", "code_id": "",
                  "symbol_table": [], "known_addresses": []}}
            ]}}"#,
            id = debug_id()
        );
        for case in [
            twice,
            // One rva, two different symbols.
            sidecar(
                "[[4660, 0], [4660, 1]]",
                r#"[{"rva": 4660, "symbol": 1}, {"rva": 4660, "symbol": 2}]"#,
                r#"["UNKNOWN", "main", "other"]"#,
            ),
        ] {
            let error = names(&case, &profile).unwrap_err();
            assert!(matches!(error, Error::Format(_)), "{case}: {error}");
        }
    }

    #[test]
    fn a_hex_placeholder_is_not_coverage() {
        assert!(!is_resolved("[unknown]"));
        assert!(!is_resolved("0x1a2b"));
        assert!(!is_resolved("0X1A2B"));
        assert!(is_resolved("main"));
        // A bare prefix has no digits, so it is a name; so is nothing at all.
        assert!(is_resolved("0x"));
        assert!(!is_resolved(""));
        assert!(!is_resolved("   "));

        let profile = profile("[]", false, "0,0", "0,0", r#"["0x1a2b", "main"]"#);
        let symbols = finish(&profile, HashMap::new(), None);
        assert_eq!(
            symbols.coverage(),
            Coverage {
                resolved: 1,
                total: 2
            }
        );
    }

    #[test]
    fn a_symbolicated_profile_ignores_the_sidecar() {
        let breakpad = debug_id().breakpad().to_string();
        let profile = profile(&libs(&breakpad), true, "2", "4660", r#"["0x1234"]"#);
        let external = names(
            &sidecar(
                "[[4660, 0]]",
                r#"[{"rva": 4660, "symbol": 1}]"#,
                r#"["UNKNOWN", "main"]"#,
            ),
            &profile,
        )
        .unwrap();
        assert!(
            external.is_empty(),
            "a symbolicated profile keeps its names"
        );
    }

    #[test]
    fn an_external_name_wins_for_a_frame_but_not_for_an_inlined_one() {
        let breakpad = debug_id().breakpad().to_string();
        // Frame 0 is a real frame (hasAddress); frame 1 is inlined on the same
        // library and address (hasAddress | isInlined).
        let profile = profile(
            &libs(&breakpad),
            false,
            "2,3",
            "4660,4660",
            r#"["outer", "inner"]"#,
        );
        let external = names(
            &sidecar(
                "[[4660, 0]]",
                r#"[{"rva": 4660, "symbol": 1}]"#,
                r#"["UNKNOWN", "main"]"#,
            ),
            &profile,
        )
        .unwrap();
        assert_eq!(external.get(&0).map(|name| &**name), Some("main"));
        assert!(
            !external.contains_key(&1),
            "an inlined frame shares its outer frame's address"
        );
    }

    /// A directory that cleans itself up, for the two tests that need a path.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SERIAL: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "samply-tools-symbols-{tag}-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn profile_file(dir: &TempDir, text: &str) -> Source {
        let path = dir.0.join("prof.json");
        std::fs::write(&path, text).unwrap();
        Source::open(path).unwrap()
    }

    /// A profile with no frames, for the tests about which file is read.
    const EMPTY_PROFILE: &str = r#"{
        "shared": {
            "stackTable": {"length": 0, "prefixOffset": [], "frame": []},
            "frameTable": {"length": 0, "func": []},
            "funcTable": {"length": 0, "name": []},
            "stringArray": []
        },
        "threads": []
    }"#;

    #[test]
    fn auto_ignores_a_sidecar_beside_a_symbolicated_profile() {
        let dir = TempDir::new("auto");
        let breakpad = debug_id().breakpad().to_string();
        let text = format!(
            r#"{{
                "meta": {{"interval": 1, "symbolicated": true}},
                "libs": {libs},
                "shared": {{
                    "stackTable": {{"length": 1, "prefixOffset": [0], "frame": [0]}},
                    "frameTable": {{"length": 1, "flags": [2], "func": [0], "lib": [0], "address": [4660]}},
                    "funcTable": {{"length": 1, "name": [0]}},
                    "stringArray": ["0x1234"]
                }},
                "threads": []
            }}"#,
            libs = libs(&breakpad)
        );
        let source = profile_file(&dir, &text);
        // Malformed on purpose: a symbolicated profile must not even open it,
        // or a broken companion would warn about names nobody needs.
        std::fs::write(dir.0.join("prof.syms.json"), b"not json").unwrap();
        let symbols = attach(&source, SymbolMode::Auto).unwrap();
        assert!(symbols.name(0).is_none());
        assert!(symbols.warning().is_none());
    }

    #[test]
    fn none_does_not_even_look_at_a_broken_sidecar() {
        let dir = TempDir::new("none");
        let source = profile_file(&dir, EMPTY_PROFILE);
        std::fs::write(dir.0.join("prof.syms.json"), b"not json").unwrap();
        let symbols = attach(&source, SymbolMode::None).unwrap();
        assert_eq!(symbols.coverage(), Coverage::default());
        assert!(symbols.name(0).is_none());
        assert!(symbols.warning().is_none());
    }

    #[test]
    fn auto_reports_a_malformed_sidecar_as_a_warning() {
        let dir = TempDir::new("warning");
        let source = profile_file(&dir, EMPTY_PROFILE);
        std::fs::write(dir.0.join("prof.syms.json"), b"not json").unwrap();
        let symbols = attach(&source, SymbolMode::Auto).unwrap();
        assert!(symbols.warning().is_some());
        // `sidecar` asked for it, so it fails instead.
        assert!(matches!(
            attach(&source, SymbolMode::Sidecar),
            Err(Error::Format(_))
        ));
        // And `sidecar` with no companion at all is a usage error.
        std::fs::remove_file(dir.0.join("prof.syms.json")).unwrap();
        assert!(matches!(
            attach(&source, SymbolMode::Sidecar),
            Err(Error::Usage(_))
        ));
    }

    #[test]
    fn every_companion_spelling_is_tried_in_order() {
        let paths = sidecar_paths(Path::new("/d/prof.jslb.gz"));
        assert_eq!(
            paths,
            [
                PathBuf::from("/d/prof.syms.json"),
                PathBuf::from("/d/prof.json.syms.json"),
                PathBuf::from("/d/prof.jslb.syms.json"),
            ]
        );
    }

    #[test]
    fn the_share_of_an_empty_source_is_zero() {
        assert_eq!(Coverage::default().share(), 0.0);
        assert_eq!(
            Coverage {
                resolved: 3,
                total: 4
            }
            .share(),
            0.75
        );
    }
}
