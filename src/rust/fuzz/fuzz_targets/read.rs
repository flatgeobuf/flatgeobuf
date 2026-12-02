#![no_main]

use flatgeobuf::*;
use libfuzzer_sys::fuzz_target;
use std::io;

fuzz_target!(|data: &[u8]| {
    let mut buf_reader = io::BufReader::new(io::Cursor::new(data));
    let fgb = match FgbReader::open(&mut buf_reader) {
        Ok(n) => n,
        Err(_) => return,
    };
    let _ = fgb.header();
    let mut features = match fgb.select_all_seq() {
        Ok(n) => n,
        Err(_) => return,
    };
    while let Ok(Some(_feature)) = features.next() {}
});
