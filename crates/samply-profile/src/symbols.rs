//! Where function names come from.

use std::path::{Path, PathBuf};

use winnow_args::ValueEnum;

use crate::profile::{Error, Source};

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
    /// Ask a running `samply load` through `POST /{token}/symbolicate/v5`.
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
/// Empty for every mode but `auto` today: the profile's own tables are the
/// only source, so nothing is added to what a row already reads.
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

/// Resolve the frames of `source` the way `mode` says.
///
/// A profile carries the names samply had at record time, and a
/// presymbolicated one carries all of them, so those are a source in their
/// own right: `auto` uses them and only expects more when a `.syms.json`
/// companion sits beside the file. `none` reports no coverage at all because
/// nothing was asked. The sidecar reader and the symbol server are the next
/// piece of work, and they fail loudly rather than let a half-named profile
/// look complete.
pub fn attach(source: &Source, mode: SymbolMode) -> Result<Symbols, Error> {
    let sidecar = sidecar_path(source.path());
    match mode {
        SymbolMode::None => Ok(Symbols {
            coverage: Coverage::default(),
        }),
        SymbolMode::Auto if sidecar.exists() => Err(sidecar_hole()),
        SymbolMode::Auto => Ok(profile_names(source)),
        SymbolMode::Sidecar if sidecar.exists() => Err(sidecar_hole()),
        SymbolMode::Sidecar => Err(Error::Usage(format!(
            "no `.syms.json` beside {}",
            source.path().display()
        ))),
        SymbolMode::Server => Err(Error::Unimplemented(
            "asking a `samply load` server for names",
        )),
    }
}

/// The sidecar reader, one message for both modes that reach it.
fn sidecar_hole() -> Error {
    Error::Unimplemented("reading the `.syms.json` beside the profile")
}

/// The names the profile already carries, and how many frames have one.
fn profile_names(source: &Source) -> Symbols {
    let profile = source.profile();
    let total = profile.frame_count() as u64;
    let resolved = (0..profile.frame_count() as u32)
        .filter(|frame| profile.frame_has_name(*frame))
        .count() as u64;
    Symbols {
        coverage: Coverage { resolved, total },
    }
}

/// The `.syms.json` samply writes beside the profile at `path`.
///
/// Every extension goes: `prof.jslb.gz` and `prof.json.gz` both pair with
/// `prof.syms.json`, which is what samply's own companion lookup does.
fn sidecar_path(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    while path.extension().is_some() {
        path.set_extension("");
    }
    path.set_extension("syms.json");
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_companion_drops_every_extension() {
        assert_eq!(
            sidecar_path(Path::new("/d/prof.jslb.gz")),
            Path::new("/d/prof.syms.json")
        );
        assert_eq!(
            sidecar_path(Path::new("/d/prof.json")),
            Path::new("/d/prof.syms.json")
        );
        assert_eq!(
            sidecar_path(Path::new("/d/prof")),
            Path::new("/d/prof.syms.json")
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
