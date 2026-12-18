//! The index sidecar fixtures in test/data (read by the TypeScript tests) must be what the
//! current writer produces. Regenerate them with script/gen_fgx_fixtures.sh.
#![cfg(feature = "index-sidecar")]

use flatgeobuf::index_sidecar::{IndexSpec, write_sidecar};
use std::fs::File;

fn check(name: &str, specs: &[IndexSpec]) {
    check_to(name, &format!("{name}.fgx"), specs);
}

fn check_to(name: &str, sidecar: &str, specs: &[IndexSpec]) {
    let data = File::open(format!("../../test/data/{name}")).unwrap();
    let mut out = Vec::new();
    write_sidecar(data, specs, &mut out).unwrap();
    let fixture = std::fs::read(format!("../../test/data/{sidecar}")).unwrap();
    assert!(
        out == fixture,
        "test/data/{sidecar} is out of date, run script/gen_fgx_fixtures.sh"
    );
}

#[test]
fn fixtures_match_the_writer() {
    check(
        "countries.fgb",
        &[
            IndexSpec::unique_btree("id"),
            IndexSpec::btree("name"),
            IndexSpec::trigram("name"),
        ],
    );
    check_to(
        "countries.fgb",
        "countries.composite.fgb.fgx",
        &[
            IndexSpec::unique_btree("id"),
            IndexSpec::composite_btree(&["name", "id"]),
            IndexSpec::trigram("name"),
        ],
    );
    check(
        "UScounties.fgb",
        &[
            IndexSpec::unique_btree("FIPS"),
            IndexSpec::btree("STATE"),
            IndexSpec::trigram("NAME"),
        ],
    );
    check(
        "poly00.fgb",
        &[
            IndexSpec::btree("EAS_ID"),
            IndexSpec::btree("AREA"),
            IndexSpec::trigram("PRFEDEA"),
        ],
    );
    let all = [
        "byte", "ubyte", "bool", "short", "ushort", "int", "uint", "long", "ulong", "float",
        "double", "string",
    ];
    let mut all_with_datetime = all.to_vec();
    all_with_datetime.push("datetime");
    let mut specs: Vec<IndexSpec> = all.iter().map(|c| IndexSpec::btree(c)).collect();
    specs.push(IndexSpec::trigram("string"));
    specs.push(IndexSpec::btree("datetime"));
    check("alldatatypes.fgb", &specs);
    check_to(
        "alldatatypes.fgb",
        "alldatatypes.composite.fgb.fgx",
        &[IndexSpec::composite_btree(&all_with_datetime)],
    );
}
