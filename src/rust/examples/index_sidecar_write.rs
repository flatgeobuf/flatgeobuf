//! Build an index sidecar for a FlatGeobuf file.
//!
//!     cargo run --release --features index-sidecar --example index_sidecar_write -- \
//!         data.fgb data.fgb.fgx btree:STATE unique:FIPS trigram:NAME
//!
//! Each index is `btree:COLUMN`, `unique:COLUMN` (a B-tree where every key occurs once) or
//! `trigram:COLUMN` (substring search on a String column). A B-tree on several columns is
//! written with a comma list, `btree:A,B` or `unique:A,B`, and serves queries on A, on A and B,
//! and on A with a range on B.

use flatgeobuf::index_sidecar::{IndexSpec, write_sidecar};
use std::fs::File;
use std::io::BufWriter;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: index_sidecar_write DATA.fgb OUT.fgx (btree|unique|trigram):COLUMN...");
        std::process::exit(2);
    }
    let mut specs = Vec::new();
    for a in &args[2..] {
        let (kind, column) = a.split_once(':').ok_or("index must be KIND:COLUMN")?;
        specs.push(match kind {
            "btree" => IndexSpec::composite_btree(&column.split(',').collect::<Vec<_>>()),
            "unique" => IndexSpec::unique_composite_btree(&column.split(',').collect::<Vec<_>>()),
            "trigram" => IndexSpec::trigram(column),
            _ => return Err(format!("unknown index kind {kind:?}").into()),
        });
    }
    let data = File::open(&args[0])?;
    let out = BufWriter::new(File::create(&args[1])?);
    write_sidecar(data, &specs, out)?;
    Ok(())
}
