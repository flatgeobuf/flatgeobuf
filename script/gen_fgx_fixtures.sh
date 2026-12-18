#!/bin/sh
# Regenerates the index sidecar test fixtures in test/data with the Rust writer. Run after a
# change to the sidecar format; a Rust test fails when the fixtures are out of date.
set -e
cd "$(dirname "$0")/.."
W="cargo run -q --release --manifest-path src/rust/Cargo.toml --features index-sidecar --example index_sidecar_write --"
D=test/data
$W $D/countries.fgb $D/countries.fgb.fgx unique:id btree:name trigram:name
# A composite index: readers that support one column skip it, which a TypeScript test checks.
$W $D/countries.fgb $D/countries.composite.fgb.fgx unique:id btree:name,id trigram:name
$W $D/UScounties.fgb $D/UScounties.fgb.fgx unique:FIPS btree:STATE trigram:NAME
$W $D/poly00.fgb $D/poly00.fgb.fgx btree:EAS_ID btree:AREA trigram:PRFEDEA
$W $D/alldatatypes.fgb $D/alldatatypes.fgb.fgx btree:byte btree:ubyte btree:bool btree:short \
    btree:ushort btree:int btree:uint btree:long btree:ulong btree:float btree:double btree:string \
    trigram:string btree:datetime
# One composite index over every column type, to compare the key encoding of each type.
$W $D/alldatatypes.fgb $D/alldatatypes.composite.fgb.fgx btree:byte,ubyte,bool,short,ushort,int,uint,long,ulong,float,double,string,datetime
