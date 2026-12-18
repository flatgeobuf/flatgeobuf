//! Experimental attribute index sidecar, see `doc/index-sidecar.md`.
//!
//! Enabled with the `index-sidecar` feature. The format is a draft and may change.

mod casefold_table;
mod codec;
#[allow(unused_imports, dead_code, clippy::all, mismatched_lifetime_syntaxes)]
mod index_generated;
mod query;
mod reader;
mod tree;
mod writer;

pub use codec::KeyValue;
pub use query::{Condition, Op, parse_conditions, select};
pub use reader::{
    Bound, DEFAULT_LIMIT, FetchConfig, RangeFeatureFetcher, SidecarReader, Stats, intersect,
    read_header,
};
pub use tree::RangeRead;
pub use writer::{IndexKind, IndexSpec, write_sidecar};

/// Magic bytes of a sidecar: `fgx`, major version 1, `fgx`, patch level 0.
pub const MAGIC: [u8; 8] = [b'f', b'g', b'x', 1, b'f', b'g', b'x', 0];

/// Conventional sidecar location for a data file name or URL.
pub fn sidecar_name(data_name: &str) -> String {
    format!("{data_name}.fgx")
}

#[cfg(test)]
mod composite_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod where_tests;
