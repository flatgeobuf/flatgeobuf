//! Select features with conditions on indexed columns, using an index sidecar.
//!
//!     cargo run --release --features index-sidecar --example index_sidecar_query -- \
//!         data.fgb data.fgb.fgx [--limit N|all] CONDITION...
//!
//! Each condition is `OP:COLUMN=VALUE` with OP one of `eq`, `gt`, `gte`, `lt`, `lte`, `contains`
//! (ignores case) and `contains-cs` (compares exactly). All conditions must hold. A `gt` or `gte`
//! and a `lt` or `lte` on the same column make one range. The value is read as the type of the
//! column. For example:
//!
//!     ... -- parcels.fgb parcels.fgb.fgx --limit 20 eq:STATE=TX gte:AREA=1000 lt:AREA=5000 contains:NAME=wash
//!
//! At most 100 features are returned unless `--limit` says otherwise. It prints the offset and
//! properties of each, then how many requests and bytes the index and the data file cost.

use flatgeobuf::FeatureProperties;
use flatgeobuf::geozero::{ColumnValue, PropertyProcessor};
use flatgeobuf::index_sidecar::{
    DEFAULT_LIMIT, FetchConfig, RangeFeatureFetcher, SidecarReader, parse_conditions, read_header,
    select,
};
use std::fs::File;

/// Collects the properties of a feature as `name=value` text.
struct Line(Vec<String>);

impl PropertyProcessor for Line {
    fn property(
        &mut self,
        _idx: usize,
        name: &str,
        value: &ColumnValue,
    ) -> flatgeobuf::geozero::error::Result<bool> {
        let text = match value {
            ColumnValue::Byte(v) => v.to_string(),
            ColumnValue::UByte(v) => v.to_string(),
            ColumnValue::Bool(v) => v.to_string(),
            ColumnValue::Short(v) => v.to_string(),
            ColumnValue::UShort(v) => v.to_string(),
            ColumnValue::Int(v) => v.to_string(),
            ColumnValue::UInt(v) => v.to_string(),
            ColumnValue::Long(v) => v.to_string(),
            ColumnValue::ULong(v) => v.to_string(),
            ColumnValue::Float(v) => v.to_string(),
            ColumnValue::Double(v) => v.to_string(),
            ColumnValue::String(v) | ColumnValue::Json(v) | ColumnValue::DateTime(v) => {
                format!("{v:?}")
            }
            ColumnValue::Binary(v) => format!("<{} bytes>", v.len()),
        };
        self.0.push(format!("{name}={text}"));
        Ok(false)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut limit = DEFAULT_LIMIT;
    if let Some(at) = args.iter().position(|a| a == "--limit") {
        let value = args.get(at + 1).ok_or("--limit needs a number or `all`")?;
        limit = if value == "all" {
            usize::MAX
        } else {
            value
                .parse()
                .map_err(|_| format!("bad --limit {value:?}"))?
        };
        args.drain(at..=at + 1);
    }
    if args.len() < 3 {
        eprintln!(
            "usage: index_sidecar_query DATA.fgb SIDECAR.fgx [--limit N|all] OP:COLUMN=VALUE..."
        );
        std::process::exit(2);
    }
    let mut data_for_header = File::open(&args[0])?;
    let header = read_header(&mut data_for_header)?;
    let conditions = parse_conditions(&header, &args[2..])?;
    let mut sidecar = SidecarReader::open(File::open(&args[1])?, &header)?;
    let mut data = RangeFeatureFetcher::open(File::open(&args[0])?, FetchConfig::default())?;

    let mut n = 0u64;
    let truncated = select(
        &mut sidecar,
        &mut data,
        &conditions,
        limit,
        |offset, feature| {
            let mut line = Line(Vec::new());
            feature
                .process_properties(&mut line)
                .map_err(|e| flatgeobuf::Error::IndexSidecar(e.to_string()))?;
            println!("{offset}\t{}", line.0.join(" "));
            n += 1;
            Ok(())
        },
    )?;
    let (s, d) = (sidecar.stats(), data.stats());
    eprintln!(
        "{n} features{}; index {} requests {} bytes; data {} requests {} bytes",
        if truncated {
            " (more matched: raise --limit)"
        } else {
            ""
        },
        s.requests,
        s.bytes,
        d.requests,
        d.bytes,
    );
    Ok(())
}
