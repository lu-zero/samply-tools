//! Asking the symbol server `samply load` runs for names.
//!
//! `samply load <profile>` serves the profile and a symbolication endpoint
//! over plain HTTP on localhost. This module owns the whole conversation: it
//! spawns the child, reads the URL it prints, POSTs one symbolication request,
//! and maps the answer back to frame indexes.
//!
//! The transport is HTTP/1.1 over [`TcpStream`] against localhost, so it is
//! spoken here directly rather than pulled from a crate: the request is one
//! POST, and the response is one JSON body framed by `Content-Length` or
//! chunked encoding.
//!
//! The [`Server`] owns the child. Dropping it kills and reaps the process, so
//! a query keeps the [`Server`] alive (through [`crate::symbols::Symbols`])
//! exactly as long as it reads names from it.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::net::{TcpStream, ToSocketAddrs as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::profile::{Error, Profile};
use crate::symbols::is_resolved;

/// How long the child has to print its URL.
const URL_DEADLINE: Duration = Duration::from_secs(10);
/// How long connecting to the local server may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one read or write may take.
///
/// Generous: the server looks up every requested address before it writes the
/// answer, so the first byte can be minutes away on a big profile.
const IO_TIMEOUT: Duration = Duration::from_secs(300);
/// The largest answer body accepted, so a broken server cannot exhaust memory.
const BODY_LIMIT: usize = 64 * 1024 * 1024;
/// The largest single header line accepted.
const LINE_LIMIT: usize = 64 * 1024;

/// Frame names a source added, and anything it could not do.
type Resolved = (HashMap<u32, Box<str>>, Option<String>);

/// A running `samply load`, and the symbol server URL it printed.
///
/// The child is killed and reaped when this is dropped: there is no other
/// shutdown path, and the server has nothing worth flushing.
#[derive(Debug)]
pub(crate) struct Server {
    /// Where the URL the child printed points, parsed once so a bad one fails
    /// at start.
    endpoint: Endpoint,
    /// Owned only so that dropping the `Server` kills and reaps the child.
    _child: ChildGuard,
}

impl Server {
    /// Start `samply load --no-open` on `profile` and read its URL.
    pub(crate) fn start(profile: &Path) -> Result<Self, Error> {
        let args = [
            OsString::from("load"),
            OsString::from("--no-open"),
            // A profile may start with a dash.
            OsString::from("--"),
            profile.as_os_str().to_owned(),
        ];
        Self::start_with(OsStr::new("samply"), &args, URL_DEADLINE)
    }

    /// Start `program` with `args`, as [`Server::start`] does with `samply`.
    ///
    /// Split out so tests can use a shell that prints a URL instead of
    /// depending on a `samply` binary.
    fn start_with(program: &OsStr, args: &[OsString], deadline: Duration) -> Result<Self, Error> {
        let mut command = Command::new(program);
        command
            .args(args)
            // The child never reads us; a piped stdin would only be a handle
            // to leak.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            // Inherited, not piped: nobody drains a stderr pipe here, and a
            // full one would block the child.
            .stderr(Stdio::inherit());
        let child = command
            .spawn()
            .map_err(|error| context(format!("spawning `{}`", program.to_string_lossy()), error))?;
        // From here the guard owns it: every early return kills and reaps it.
        let guard = ChildGuard(child);
        let (base, child) = read_url(guard, deadline)?;
        // A bad URL drops the guard (and so the child) on the way out.
        let endpoint = Endpoint::parse(&base)?;
        Ok(Self {
            endpoint,
            _child: child,
        })
    }

    /// Ask the server what `request` holds and map the answer back.
    fn resolve_request(&self, request: Request) -> Result<Resolved, Error> {
        let body = request.to_json().to_string();
        let (status, response) =
            http_post(&self.endpoint, body.as_bytes(), CONNECT_TIMEOUT, IO_TIMEOUT)?;
        if !(200..300).contains(&status) {
            return Err(match title(&response) {
                Some(title) => {
                    failure(format!("the symbol server answered HTTP {status}: {title}"))
                }
                None => failure(format!("the symbol server answered HTTP {status}")),
            });
        }
        request.apply(&response)
    }
}

/// Name the frames the profile and sidecar left unresolved.
///
/// `named` is what the earlier sources resolved; a frame with a real name
/// there is not asked about. The answer only fills gaps, so a server's
/// fuzzier module matching can never replace an exact name.
///
/// The server is started only when there is something to ask, and it is
/// stopped before this returns: the names are all the caller needs from it.
/// A module the server could not load is a warning, not an error: the rest
/// of the answer is still usable. Returns the new names and that warning.
pub(crate) fn resolve(
    profile_path: &Path,
    profile: &Profile,
    named: &HashMap<u32, Box<str>>,
) -> Result<Resolved, Error> {
    let request = Request::build(profile, named);
    if request.frames.is_empty() {
        return Ok((HashMap::new(), None));
    }
    let server = Server::start(profile_path)?;
    server.resolve_request(request)
}

/// The child process, killed and reaped on drop.
///
/// A guard rather than a plain [`Child`] so that every error path between the
/// spawn and the finished [`Server`] still cleans up.
#[derive(Debug)]
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Read the symbol server URL from the child's stdout, with a deadline.
///
/// Takes the guard by value and gives it back on success, so a timeout can
/// drop it (closing the pipe the reader thread is blocked on) before joining
/// that thread.
fn read_url(mut guard: ChildGuard, deadline: Duration) -> Result<(String, ChildGuard), Error> {
    let stdout = guard
        .0
        .stdout
        .take()
        .ok_or_else(|| failure("the child has no stdout to read the URL from"))?;
    let (sender, receiver) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            match lines.next() {
                Some(Ok(line)) => {
                    if let Some(value) = symbol_server_value(&line) {
                        let _ = sender.send(Ok(value.to_owned()));
                        return;
                    }
                }
                Some(Err(error)) => {
                    let _ = sender.send(Err(format!("reading the child's output: {error}")));
                    return;
                }
                None => {
                    let _ = sender.send(Err("the child printed no symbol server URL".to_owned()));
                    return;
                }
            }
        }
    });
    match receiver.recv_timeout(deadline) {
        Ok(Ok(line)) => {
            let _ = reader.join();
            Ok((percent_decode(&line)?, guard))
        }
        Ok(Err(message)) => {
            let _ = reader.join();
            // If it has already exited, its status explains the silence; the
            // stderr it inherited has the real reason.
            let status = guard.0.try_wait().ok().flatten();
            Err(failure(match status {
                Some(status) => format!("{message} (the child exited with {status})"),
                None => message,
            }))
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Kill first: the reader is blocked on a pipe the child holds.
            drop(guard);
            let _ = reader.join();
            Err(failure(format!(
                "the child did not print a symbol server URL within {:.1}s",
                deadline.as_secs_f64()
            )))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = reader.join();
            Err(failure("the child's output reader stopped"))
        }
    }
}

/// The percent-encoded `symbolServer=` value on a profiler URL line.
///
/// samply prints `http://.../?symbolServer=http%3A%2F%2F...`; the value runs
/// to the next `&` or whitespace. `None` when the line has no such parameter.
fn symbol_server_value(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once("symbolServer=")?;
    let end = rest
        .find(|c: char| c == '&' || c == '#' || c.is_whitespace())
        .unwrap_or(rest.len());
    let value = &rest[..end];
    (!value.is_empty()).then_some(value)
}

/// Decode `%XX` escapes.
///
/// `+` is left alone: the URL is produced with `utf8_percent_encode`, which
/// writes a space as `%20`, so `+` is an ordinary character here.
fn percent_decode(text: &str) -> Result<String, Error> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            decoded.push(bytes[index]);
            index += 1;
            continue;
        }
        let high = bytes.get(index + 1).copied().and_then(hex_digit);
        let low = bytes.get(index + 2).copied().and_then(hex_digit);
        match (high, low) {
            (Some(high), Some(low)) => {
                decoded.push(high << 4 | low);
                index += 3;
            }
            _ => return Err(failure(format!("bad percent escape in {text:?}"))),
        }
    }
    String::from_utf8(decoded)
        .map_err(|_| failure(format!("{text:?} is not UTF-8 after percent-decoding")))
}

/// One hex digit's value.
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Where a symbol server URL points.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Endpoint {
    host: String,
    port: u16,
    /// The full request path, ending in `/symbolicate/v5`.
    path: String,
}

impl Endpoint {
    /// Split `http://host[:port][/path]` and append the symbolication path.
    ///
    /// Only cleartext HTTP is spoken here; the server samply starts has no TLS.
    fn parse(base: &str) -> Result<Self, Error> {
        let rest = base.strip_prefix("http://").ok_or_else(|| {
            failure(format!(
                "the symbol server URL {base:?} is not a cleartext http:// URL"
            ))
        })?;
        let (authority, path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, "/"),
        };
        let (host, port) = split_authority(authority)?;
        let path = path.trim_end_matches('/');
        Ok(Self {
            host: host.to_owned(),
            port,
            path: format!("{path}/symbolicate/v5"),
        })
    }

    /// The `Host` header value, with the port and IPv6 brackets HTTP wants.
    fn host_header(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Split `host[:port]`, with `[::1]` brackets around an IPv6 host.
fn split_authority(authority: &str) -> Result<(&str, u16), Error> {
    let default_port = 80;
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or_else(|| {
            failure(format!(
                "the symbol server URL has an unclosed address: {authority:?}"
            ))
        })?;
        let port = match tail {
            "" => default_port,
            tail => tail
                .strip_prefix(':')
                .and_then(|port| port.parse().ok())
                .ok_or_else(|| {
                    failure(format!(
                        "the symbol server URL has a bad port: {authority:?}"
                    ))
                })?,
        };
        return Ok((host, port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => {
            let port = port.parse().map_err(|_| {
                failure(format!(
                    "the symbol server URL has a bad port: {authority:?}"
                ))
            })?;
            Ok((host, port))
        }
        None => Ok((authority, default_port)),
    }
}

/// POST `body` to `endpoint` and read the status and the whole body.
fn http_post(
    endpoint: &Endpoint,
    body: &[u8],
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<(u16, Vec<u8>), Error> {
    let mut stream = connect(&endpoint.host, endpoint.port, connect_timeout)?;
    stream
        .set_read_timeout(Some(io_timeout))
        .map_err(|error| context("setting the read timeout", error))?;
    stream
        .set_write_timeout(Some(io_timeout))
        .map_err(|error| context("setting the write timeout", error))?;

    let head = format!(
        "POST {} HTTP/1.1\r\n\
         Host: {}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n",
        endpoint.path,
        endpoint.host_header(),
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .map_err(|error| write_error("sending the request", error))?;
    stream
        .write_all(body)
        .map_err(|error| write_error("sending the request body", error))?;
    stream
        .flush()
        .map_err(|error| write_error("sending the request", error))?;

    read_response(&mut stream)
}

/// Connect to the first address that answers, with a timeout on each.
fn connect(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, Error> {
    let addresses = (host, port)
        .to_socket_addrs()
        .map_err(|error| context(format!("resolving {host}:{port}"), error))?;
    let mut last = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error),
        }
    }
    Err(context(
        format!("connecting to {host}:{port}"),
        last.unwrap_or_else(|| std::io::Error::other("no address to try")),
    ))
}

/// Read a status line, headers and body, honouring the body framing.
fn read_response(stream: &mut TcpStream) -> Result<(u16, Vec<u8>), Error> {
    let mut reader = BufReader::new(stream);

    let status = read_line(&mut reader)?;
    let mut parts = status.split_whitespace();
    let version = parts.next().unwrap_or("");
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(failure(format!("malformed HTTP status line {status:?}")));
    }
    let code: u16 = parts
        .next()
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| failure(format!("malformed HTTP status line {status:?}")))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let line = read_line(&mut reader)?;
        if line.is_empty() {
            break;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| failure(format!("malformed HTTP header line {line:?}")))?;
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                let length: usize = value.parse().map_err(|_| {
                    failure(format!(
                        "the symbol server's Content-Length {value:?} is not a number"
                    ))
                })?;
                // RFC 9112: disagreeing lengths are a framing error; the same
                // one repeated is harmless.
                if content_length.is_some_and(|seen| seen != length) {
                    return Err(failure(
                        "the symbol server sent two different Content-Length values",
                    ));
                }
                content_length = Some(length);
            }
            // `chunked` anywhere in any encoding list means the body is
            // chunked, whatever a later header says.
            "transfer-encoding" => {
                chunked |= value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("chunked"));
            }
            _ => {}
        }
    }

    let body = if chunked {
        read_chunked(&mut reader)?
    } else if let Some(length) = content_length {
        if length > BODY_LIMIT {
            return Err(failure(format!(
                "the symbol server's answer is {length} bytes, over the {BODY_LIMIT}-byte limit"
            )));
        }
        let mut body = vec![0; length];
        reader
            .read_exact(&mut body)
            .map_err(|error| read_error("reading the answer body", error))?;
        body
    } else {
        // No framing: `Connection: close` means the end of the body is EOF.
        read_to_end(&mut reader)?
    };
    Ok((code, body))
}

/// Read one CRLF-terminated line, without the terminator.
fn read_line(reader: &mut impl BufRead) -> Result<String, Error> {
    let mut line = Vec::new();
    // Bound the read itself, or one newline-free line would be buffered in
    // full before the limit could reject it.
    let read = reader
        .take(LINE_LIMIT as u64 + 1)
        .read_until(b'\n', &mut line)
        .map_err(|error| read_error("reading the answer", error))?;
    if read == 0 {
        return Err(failure(
            "the symbol server closed the connection before the answer was complete",
        ));
    }
    if line.len() > LINE_LIMIT {
        return Err(failure("the symbol server sent an oversized header line"));
    }
    if line.ends_with(b"\n") {
        line.pop();
    }
    if line.ends_with(b"\r") {
        line.pop();
    }
    String::from_utf8(line).map_err(|_| failure("the symbol server's answer is not UTF-8"))
}

/// Read a chunked body, including its trailers.
fn read_chunked(reader: &mut impl BufRead) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    loop {
        let line = read_line(reader)?;
        // A chunk size may carry extensions after `;`.
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| {
            failure(format!(
                "the symbol server sent a bad chunk size {size_text:?}"
            ))
        })?;
        if size == 0 {
            // Trailers end at an empty line.
            while !read_line(reader)?.is_empty() {}
            return Ok(body);
        }
        let Some(end) = body
            .len()
            .checked_add(size)
            .filter(|end| *end <= BODY_LIMIT)
        else {
            return Err(failure(format!(
                "the symbol server's answer is over the {BODY_LIMIT}-byte limit"
            )));
        };
        let start = body.len();
        body.resize(end, 0);
        reader
            .read_exact(&mut body[start..])
            .map_err(|error| read_error("reading a chunk", error))?;
        let mut terminator = [0u8; 2];
        reader
            .read_exact(&mut terminator)
            .map_err(|error| read_error("reading a chunk", error))?;
        if terminator != *b"\r\n" {
            return Err(failure("a chunk does not end with CRLF"));
        }
    }
}

/// Read the rest of the stream, up to [`BODY_LIMIT`].
fn read_to_end(reader: &mut impl std::io::Read) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| read_error("reading the answer body", error))?;
        if read == 0 {
            return Ok(body);
        }
        if body.len() + read > BODY_LIMIT {
            return Err(failure(format!(
                "the symbol server's answer is over the {BODY_LIMIT}-byte limit"
            )));
        }
        body.extend_from_slice(&buffer[..read]);
    }
}

/// One symbolication request: modules, the addresses asked about, and whose
/// frames each address belongs to.
#[derive(Debug, Default)]
struct Request {
    /// Module index -> `(debug name, breakpad id)`, only for modules a
    /// requested frame actually uses.
    memory_map: Vec<(String, String)>,
    /// The unique `(module index, address)` pairs, in request order.
    frames: Vec<(u32, u32)>,
    /// Profile frame indexes for each entry of `frames`.
    owners: Vec<Vec<u32>>,
}

impl Request {
    /// Collect every frame that has an address, a usable module, and no real
    /// name yet, deduplicating `(module, address)` pairs.
    fn build(profile: &Profile, named: &HashMap<u32, Box<str>>) -> Self {
        let mut request = Self::default();
        let mut modules: HashMap<(String, String), u32> = HashMap::new();
        let mut pairs: HashMap<(u32, u32), usize> = HashMap::new();

        for frame in 0..profile.frame_count() as u32 {
            // An inlined frame shares its outer frame's library and address;
            // naming it per frame would be silently wrong, exactly as it
            // would be for the sidecar.
            if profile.frame_is_inlined(frame) {
                continue;
            }
            if named
                .get(&frame)
                .map(|name| &**name)
                .or_else(|| profile.frame_own_name(frame))
                .is_some_and(is_resolved)
            {
                continue;
            }
            let Some(lib) = profile.frame_lib(frame) else {
                continue;
            };
            let Some(debug_id) = profile.lib_debug_id(lib) else {
                continue;
            };
            let Some(address) = profile.frame_address(frame) else {
                continue;
            };
            let Some(debug_name) = profile.lib_debug_name(lib) else {
                continue;
            };
            // The server validates this field and rejects the whole request
            // over one bad byte, so a module whose name it cannot accept is
            // left to stay unresolved rather than spoil every other module.
            if !valid_debug_name(debug_name) {
                continue;
            }
            let key = (debug_name.to_owned(), debug_id.breakpad().to_string());
            let module = *modules.entry(key.clone()).or_insert_with(|| {
                request.memory_map.push(key);
                (request.memory_map.len() - 1) as u32
            });
            let pair = (module, address);
            match pairs.entry(pair) {
                Entry::Occupied(entry) => request.owners[*entry.get()].push(frame),
                Entry::Vacant(entry) => {
                    entry.insert(request.frames.len());
                    request.frames.push(pair);
                    request.owners.push(vec![frame]);
                }
            }
        }
        request
    }

    /// The `{"jobs":[{"memoryMap":...,"stacks":...}]}` body.
    ///
    /// One single-frame stack per unique pair: the answer's stacks then line
    /// up with [`Request::frames`] one to one, with no second deduplication.
    fn to_json(&self) -> Value {
        let memory_map: Vec<Value> = self
            .memory_map
            .iter()
            .map(|(name, breakpad)| json!([name, breakpad]))
            .collect();
        let stacks: Vec<Value> = self
            .frames
            .iter()
            .map(|&(module, address)| json!([[module, address]]))
            .collect();
        json!({"jobs": [{"memoryMap": memory_map, "stacks": stacks}]})
    }

    /// Read the answer into frame names.
    fn apply(&self, body: &[u8]) -> Result<Resolved, Error> {
        let value: Value = serde_json::from_slice(body)
            .map_err(|error| failure(format!("the symbol server's answer is not JSON: {error}")))?;
        // Query errors come back as HTTP 200 with a title, so the shape is
        // what tells them apart, not the status.
        if let Some(title) = value.get("title").and_then(Value::as_str) {
            return Err(failure(format!("the symbol server: {title}")));
        }
        let job = value
            .get("results")
            .and_then(Value::as_array)
            .and_then(|results| results.first())
            .ok_or_else(|| failure("the symbol server's answer has no results"))?;
        let stacks = job
            .get("stacks")
            .and_then(Value::as_array)
            .ok_or_else(|| failure("the symbol server's answer has no stacks"))?;
        if stacks.len() != self.frames.len() {
            return Err(failure(format!(
                "the symbol server answered {} stacks for {} frames",
                stacks.len(),
                self.frames.len()
            )));
        }

        let mut named = HashMap::new();
        for (index, stack) in stacks.iter().enumerate() {
            let Some(frame) = stack.as_array().and_then(|frames| frames.first()) else {
                continue;
            };
            // The top-level `function` is the outer function at the address.
            // `inlines` are the frames the debug info inlined into it; they
            // cannot be matched to profile frames reliably, so they are not
            // used to name anything (the same rule as the sidecar's).
            let Some(function) = frame.get("function").and_then(Value::as_str) else {
                continue;
            };
            if function.trim().is_empty() {
                continue;
            }
            for &profile_frame in &self.owners[index] {
                named.insert(profile_frame, Box::<str>::from(function));
            }
        }
        Ok((named, module_errors(job)))
    }
}

/// Whether a debug name passes the server's `ValidDebugName` check.
///
/// Mirrors `is_valid_debug_filename` in samply's `request_json.rs`: ASCII
/// alphanumerics and `_.+{}[]:@<> ~-`. An empty name is allowed by that check.
fn valid_debug_name(name: &str) -> bool {
    name.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'_' | b'.'
                    | b'+'
                    | b'{'
                    | b'}'
                    | b'['
                    | b']'
                    | b':'
                    | b'@'
                    | b'<'
                    | b'>'
                    | b' '
                    | b'~'
                    | b'-'
            )
    })
}

/// A warning for modules the server could not load, if any.
///
/// `found_modules` is not consulted: it says a module's symbol map loaded, not
/// that an address resolved, and the frames carry the answer anyway.
fn module_errors(job: &Value) -> Option<String> {
    let errors = job.get("module_errors")?.as_object()?;
    if errors.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for (module, errors) in errors {
        let messages: Vec<&str> = errors
            .as_array()
            .map(|errors| {
                errors
                    .iter()
                    .filter_map(|error| error.get("message").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default();
        if messages.is_empty() {
            parts.push(module.clone());
        } else {
            parts.push(format!("{module}: {}", messages.join(", ")));
        }
    }
    Some(format!(
        "the symbol server could not load {}",
        parts.join("; ")
    ))
}

/// The `title` of an error body, if it has one.
fn title(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(body)
        .ok()?
        .get("title")?
        .as_str()
        .map(str::to_owned)
}

/// An error with no file attached, whose message is shown as is.
fn failure(message: impl Into<String>) -> Error {
    std::io::Error::other(message.into()).into()
}

/// An I/O error with `what` in front of it.
fn context(what: impl fmt::Display, error: std::io::Error) -> Error {
    std::io::Error::new(error.kind(), format!("{what}: {error}")).into()
}

/// A read error, with a timeout said in words.
fn read_error(what: &str, error: std::io::Error) -> Error {
    match error.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => failure(format!(
            "the symbol server did not answer within the timeout ({what})"
        )),
        _ => context(what, error),
    }
}

/// A write error, with a timeout said in words.
fn write_error(what: &str, error: std::io::Error) -> Error {
    match error.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => failure(format!(
            "the symbol server did not accept the request within the timeout ({what})"
        )),
        _ => context(what, error),
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::str::FromStr as _;
    use std::thread::JoinHandle;

    use debugid::DebugId;

    use super::*;
    use crate::profile::read_profile;

    /// The same id as breakpad text and as the sidecar writes it.
    fn debug_id() -> DebugId {
        DebugId::from_str("dfb8e43a-f242-3d73-a453-aeb6a777ef75").unwrap()
    }

    #[test]
    fn a_symbol_server_url_is_read_out_of_the_profiler_line() {
        let line = "http://127.0.0.1:3000/?symbolServer=http%3A%2F%2F127.0.0.1%3A3000%2Fabc";
        let value = symbol_server_value(line).unwrap();
        assert_eq!(percent_decode(value).unwrap(), "http://127.0.0.1:3000/abc");

        // The profiler origin does not matter; the parameter is the last one.
        let line = "https://profiler.firefox.com/from-url/http%3A%2F%2Fx%2F?symbolServer=http%3A%2F%2F127.0.0.1%3A3001%2Ftoken&other=1";
        let value = symbol_server_value(line).unwrap();
        assert_eq!(
            percent_decode(value).unwrap(),
            "http://127.0.0.1:3001/token"
        );
    }

    #[test]
    fn a_line_without_a_symbol_server_names_nothing() {
        assert_eq!(
            symbol_server_value("Local server listening at http://127.0.0.1:3000"),
            None
        );
        assert_eq!(symbol_server_value("symbolServer="), None);
        // A `+` is not a space in this encoding.
        assert_eq!(
            percent_decode(symbol_server_value("?symbolServer=a+b").unwrap()).unwrap(),
            "a+b"
        );
        // A bad escape is an error, not a silently mangled URL.
        assert!(percent_decode("a%2").is_err());
    }

    #[test]
    fn an_endpoint_splits_authority_and_path() {
        let endpoint = Endpoint::parse("http://127.0.0.1:3000/token").unwrap();
        assert_eq!(
            endpoint,
            Endpoint {
                host: "127.0.0.1".to_owned(),
                port: 3000,
                path: "/token/symbolicate/v5".to_owned(),
            }
        );
        assert_eq!(endpoint.host_header(), "127.0.0.1:3000");

        let endpoint = Endpoint::parse("http://127.0.0.1/token/").unwrap();
        assert_eq!(endpoint.port, 80);
        assert_eq!(endpoint.path, "/token/symbolicate/v5");

        assert!(Endpoint::parse("https://127.0.0.1:3000/token").is_err());
        assert!(Endpoint::parse("nonsense").is_err());
        assert!(Endpoint::parse("http://127.0.0.1:notaport/token").is_err());
    }

    /// A listener that answers one request with `response` and then closes.
    fn serve_once(response: &'static [u8]) -> (Endpoint, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream);
            stream.write_all(response).unwrap();
        });
        (
            Endpoint {
                host: "127.0.0.1".to_owned(),
                port,
                path: "/symbolicate/v5".to_owned(),
            },
            handle,
        )
    }

    /// Consume one request, headers and body, so the client never blocks.
    fn read_request(stream: &mut TcpStream) {
        let mut reader = BufReader::new(stream);
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
    }

    fn post(response: &'static [u8]) -> Result<Vec<u8>, Error> {
        let (endpoint, handle) = serve_once(response);
        let timeout = Duration::from_secs(5);
        let result = http_post(&endpoint, b"{}", timeout, timeout).map(|(_, body)| body);
        handle.join().unwrap();
        result
    }

    #[test]
    fn a_content_length_body_is_read() {
        let body = post(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello").unwrap();
        assert_eq!(body, b"hello");
    }

    #[test]
    fn a_chunked_body_is_read() {
        let body =
            post(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n")
                .unwrap();
        assert_eq!(body, b"hello");
    }

    #[test]
    fn a_body_without_framing_runs_to_eof() {
        let body = post(b"HTTP/1.1 200 OK\r\n\r\nhello").unwrap();
        assert_eq!(body, b"hello");
    }

    #[test]
    fn a_malformed_status_line_is_an_error() {
        assert!(post(b"NOT HTTP\r\n\r\n").is_err());
        assert!(post(b"HTTP/1.1\r\n\r\n").is_err());
    }

    #[test]
    fn a_truncated_body_is_an_error() {
        // Ten promised, five sent, then the connection closes.
        assert!(post(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello").is_err());
        // A chunk that stops mid-way is the same.
        assert!(post(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel").is_err());
    }

    #[test]
    fn a_silent_server_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release, released) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream);
            // Hold the connection open until the client has given up.
            let _ = released.recv();
        });
        let endpoint = Endpoint {
            host: "127.0.0.1".to_owned(),
            port,
            path: "/symbolicate/v5".to_owned(),
        };
        let timeout = Duration::from_millis(100);
        let error = http_post(&endpoint, b"{}", timeout, timeout).unwrap_err();
        assert!(error.to_string().contains("timeout"), "{error}");
        release.send(()).unwrap();
        handle.join().unwrap();
    }

    /// A minimal profile: `libs` is the JSON array, and each frame is
    /// `(flags, lib, address, name)`.
    fn profile(libs: &str, frames: &[(u32, u32, u32, &str)]) -> Profile {
        let flags: Vec<String> = frames.iter().map(|frame| frame.0.to_string()).collect();
        let funcs: Vec<String> = (0..frames.len()).map(|index| index.to_string()).collect();
        let lib_column: Vec<String> = frames.iter().map(|frame| frame.1.to_string()).collect();
        let addresses: Vec<String> = frames.iter().map(|frame| frame.2.to_string()).collect();
        let names: Vec<String> = frames
            .iter()
            .map(|frame| format!("{:?}", frame.3))
            .collect();
        read_profile(
            format!(
                r#"{{
                    "meta": {{"interval": 1}},
                    "libs": {libs},
                    "shared": {{
                        "stackTable": {{"length": {count}, "prefixOffset": [{zeros}], "frame": [{indexes}]}},
                        "frameTable": {{"length": {count}, "flags": [{flags}], "func": [{funcs}], "lib": [{lib_column}], "address": [{addresses}]}},
                        "funcTable": {{"length": {count}, "name": [{funcs}]}},
                        "stringArray": [{names}]
                    }},
                    "threads": []
                }}"#,
                count = frames.len(),
                zeros = vec!["0"; frames.len()].join(","),
                indexes = funcs.join(","),
                flags = flags.join(","),
                funcs = funcs.join(","),
                lib_column = lib_column.join(","),
                addresses = addresses.join(","),
                names = names.join(","),
            )
            .as_bytes(),
        )
        .unwrap()
    }

    fn libs(entries: &[(&str, &str)]) -> String {
        let entries: Vec<String> = entries
            .iter()
            .map(|(name, breakpad)| {
                format!(
                    r#"{{"name": "{name}", "debugName": "{name}", "breakpadId": "{breakpad}"}}"#
                )
            })
            .collect();
        format!("[{}]", entries.join(","))
    }

    #[test]
    fn a_request_keeps_only_frames_it_can_ask_about_and_dedups_pairs() {
        let breakpad = debug_id().breakpad().to_string();
        let other = "111111112222333344445555555555556";
        // lib 0 is asked about, lib 1 too, lib 2 never (its frame is named).
        let profile = profile(
            &libs(&[
                ("libc.so.6", &breakpad),
                ("libm.so.6", other),
                ("unused.so", other),
            ]),
            &[
                // Two frames, same lib and address: one pair, two owners.
                (2, 0, 0x1000, "[unknown]"),
                (2, 0, 0x1000, "[unknown]"),
                // A second module.
                (2, 1, 0x2000, "0x2000"),
                // Already named, so never sent.
                (2, 2, 0x3000, "already"),
                // Inlined: shares its outer frame's address.
                (3, 0, 0x1000, "[unknown]"),
                // No address.
                (0, 0, 0x4000, "[unknown]"),
            ],
        );
        let request = Request::build(&profile, &HashMap::new());
        assert_eq!(request.frames, [(0, 0x1000), (1, 0x2000)]);
        assert_eq!(request.owners, [vec![0, 1], vec![2]]);
        assert_eq!(request.memory_map.len(), 2);
        assert_eq!(request.memory_map[0], ("libc.so.6".to_owned(), breakpad));
        assert_eq!(request.memory_map[1].0, "libm.so.6");

        let body = request.to_json();
        assert_eq!(body["jobs"][0]["memoryMap"][0][0], "libc.so.6");
        assert_eq!(
            body["jobs"][0]["memoryMap"][0][1],
            debug_id().breakpad().to_string()
        );
        assert_eq!(body["jobs"][0]["stacks"], json!([[[0, 4096]], [[1, 8192]]]));
    }

    #[test]
    fn a_request_skips_a_module_the_server_would_reject() {
        let breakpad = debug_id().breakpad().to_string();
        let profile = profile(
            &libs(&[("path/with/slash", &breakpad), ("", &breakpad)]),
            &[(2, 0, 0x10, "[unknown]"), (2, 1, 0x20, "[unknown]")],
        );
        let request = Request::build(&profile, &HashMap::new());
        // The slash is not a valid debug name; the empty one is allowed.
        assert_eq!(request.memory_map.len(), 1);
        assert_eq!(request.memory_map[0].0, "");
        assert_eq!(request.frames, [(0, 0x20)]);
    }

    fn request(frames: &[(u32, u32)]) -> Request {
        Request {
            memory_map: vec![("libc.so.6".to_owned(), debug_id().breakpad().to_string())],
            frames: frames.to_vec(),
            // One profile frame per pair, numbered in request order.
            owners: (0..frames.len()).map(|index| vec![index as u32]).collect(),
        }
    }

    #[test]
    fn an_answer_names_the_frames_it_has_a_function_for() {
        let request = request(&[(0, 0x10), (0, 0x20), (0, 0x30)]);
        // A different function per stack: a mapping that only handled the
        // first stack, or shifted the owners, would fail here.
        let body = br#"{"results":[{
            "stacks": [
                [{"frame": 0, "module": "libc.so.6", "module_offset": "0x10", "function": "malloc"}],
                [{"frame": 0, "module": "libc.so.6", "module_offset": "0x20", "function": "free"}],
                [{"frame": 0, "module": "libc.so.6", "module_offset": "0x30"}]
            ],
            "found_modules": {"libc.so.6/dfb8e43a": true}
        }]}"#;
        let (named, warning) = request.apply(body).unwrap();
        assert_eq!(named.get(&0).map(|name| &**name), Some("malloc"));
        assert_eq!(named.get(&1).map(|name| &**name), Some("free"));
        assert!(
            !named.contains_key(&2),
            "a frame with no function is a miss"
        );
        assert!(warning.is_none());
    }

    #[test]
    fn a_short_answer_is_an_error() {
        let request = request(&[(0, 0x10), (0, 0x20)]);
        let body = br#"{"results":[{"stacks": [[{"frame": 0, "module": "libc.so.6"}]], "found_modules": {}}]}"#;
        let error = request.apply(body).unwrap_err();
        assert!(error.to_string().contains("stack"), "{error}");
    }

    #[test]
    fn nothing_to_ask_starts_no_server() {
        // An empty profile has no frame to send, so a path that no server
        // could ever serve must not even be spawned.
        let profile = profile(&libs(&[]), &[]);
        let (named, warning) =
            resolve(Path::new("/does/not/exist.jslb"), &profile, &HashMap::new()).unwrap();
        assert!(named.is_empty());
        assert!(warning.is_none());
    }

    #[test]
    fn a_title_is_an_error_even_on_http_200() {
        let request = request(&[(0, 0x10)]);
        let error = request
            .apply(br#"{"title": "Couldn't parse request: invalid debug_id"}"#)
            .unwrap_err();
        assert!(error.to_string().contains("invalid debug_id"), "{error}");
        // And the same body is what the status check reads.
        assert_eq!(title(br#"{"title": "nope"}"#).as_deref(), Some("nope"));
    }

    #[test]
    fn inlines_do_not_override_the_outer_function() {
        let request = request(&[(0, 0x10)]);
        let body = br#"{"results":[{
            "stacks": [[{
                "frame": 0, "module": "libc.so.6", "module_offset": "0x10",
                "function": "outer",
                "inlines": [{"function": "inner", "file": "a.rs", "line": 7}]
            }]],
            "found_modules": {}
        }]}"#;
        let (named, _) = request.apply(body).unwrap();
        assert_eq!(named.get(&0).map(|name| &**name), Some("outer"));
    }

    #[test]
    fn a_module_error_is_a_warning_not_a_failure() {
        let request = request(&[(0, 0x10)]);
        let body = br#"{"results":[{
            "stacks": [[{"frame": 0, "module": "libc.so.6", "module_offset": "0x10"}]],
            "found_modules": {"libc.so.6/dfb8e43a": false},
            "module_errors": {"libc.so.6/dfb8e43a": [{"name": "NotFound", "message": "no file"}]}
        }]}"#;
        let (named, warning) = request.apply(body).unwrap();
        assert!(named.is_empty());
        let warning = warning.unwrap();
        assert!(warning.contains("libc.so.6"), "{warning}");
        assert!(warning.contains("no file"), "{warning}");
    }

    #[test]
    fn the_breakpad_spelling_is_pure_hex_with_the_appendix() {
        let id = DebugId::from_str("dfb8e43a-f242-3d73-a453-aeb6a777ef75-a").unwrap();
        let name = id.breakpad().to_string();
        assert!(name.bytes().all(|byte| byte.is_ascii_hexdigit()), "{name}");
        assert!(name.ends_with('a'), "{name}");
        // The server parses exactly this spelling back.
        assert_eq!(DebugId::from_breakpad(&name).unwrap(), id);
    }

    /// A command line for `sh -c`.
    #[cfg(unix)]
    fn shell(script: &str) -> (OsString, Vec<OsString>) {
        (
            OsString::from("sh"),
            vec![OsString::from("-c"), OsString::from(script)],
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_prints_the_url_is_read_and_then_reaped() {
        let (program, args) =
            shell("echo 'http://127.0.0.1:9/?symbolServer=http%3A%2F%2F127.0.0.1%3A9%2Ftoken'");
        let server = Server::start_with(&program, &args, Duration::from_secs(5)).unwrap();
        assert_eq!(
            server.endpoint,
            Endpoint {
                host: "127.0.0.1".to_owned(),
                port: 9,
                path: "/token/symbolicate/v5".to_owned(),
            }
        );
        // Dropping kills and reaps; nothing may outlive the test.
        drop(server);
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_prints_no_url_is_an_error() {
        let (program, args) = shell("echo 'not a url'");
        let error = Server::start_with(&program, &args, Duration::from_secs(5)).unwrap_err();
        assert!(
            error.to_string().contains("no symbol server URL"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_wedged_child_times_out_and_is_killed() {
        // `exec` so the killed process is the one holding the pipe: the
        // reader thread can then be joined without waiting out the sleep.
        let (program, args) = shell("exec sleep 5");
        let error = Server::start_with(&program, &args, Duration::from_millis(200)).unwrap_err();
        assert!(error.to_string().contains("did not print"), "{error}");
    }
}
