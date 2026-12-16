//! Reading, symbol resolution and aggregation for samply profiles.
//!
//! The vocabulary here is shared by both front ends: [`GroupBy`], [`SortKey`],
//! [`SymbolMode`] and [`Percent`] are what the command line parses and what
//! the engine matches on, so a query cannot mean one thing in the shell and
//! another in the terminal.
//!
//! ```
//! use samply_profile::{GroupBy, Percent, Query};
//!
//! let query = Query { group_by: GroupBy::Dso, ..Query::default() };
//! assert_eq!(query.group_by.as_str(), "dso");
//! assert_eq!(Percent::from_share(0.02).to_string(), "2.0%");
//! ```

pub mod cli;
pub mod profile;
pub mod query;
mod symbol_server;
pub mod symbols;

pub use cli::{HumanDuration, Percent, completion_shell};
pub use profile::{Error, Profile, Row, Source, Unit, Weight};
pub use query::{DiffRow, Direction, Fields, Filter, GroupBy, Query, SortKey, Tree, TreeNode};
pub use symbols::{Coverage, SymbolMode, Symbols};
