//! Where function names come from.

use winnow_args::ValueEnum;

use crate::profile::{Error, Profile};

/// Where function names come from.
///
/// samply embeds no symbols by default: frames carry a library and a relative
/// address, and the front end asks for the names later. `wholesym` is not
/// linked here, so the two sources are the companion file samply can write and
/// the server it can run.
#[derive(ValueEnum, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[arg(rename_all = "kebab-case")]
pub enum SymbolMode {
    /// The profile's `.syms.json` companion if it has one, else a symbol server.
    #[default]
    Auto,
    /// Only the `.syms.json` samply writes beside a presymbolicated profile.
    Sidecar,
    /// Ask a running `samply load` through `POST /{token}/symbolicate/v5`.
    Server,
    /// Never resolve: frames show as `module+0x…`.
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
#[derive(Debug)]
pub struct Symbols {
    coverage: Coverage,
}

impl Symbols {
    /// How much of the profile could be named, for a status line.
    pub fn coverage(&self) -> Coverage {
        self.coverage
    }
}

/// Resolve `profile`'s frames the way `mode` says.
pub fn attach(_profile: &Profile, _mode: SymbolMode) -> Result<Symbols, Error> {
    // TODO: read the `.syms.json` companion when there is one; otherwise spawn
    // `samply load -n <profile>`, scrape the token from its stdout, and batch
    // (library, address) pairs through `/symbolicate/v5` behind a cache. Never
    // ask for a frame twice.
    Err(Error::Unimplemented("symbol resolution"))
}
