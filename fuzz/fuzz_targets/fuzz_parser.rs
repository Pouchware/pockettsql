#![no_main]

use libfuzzer_sys::fuzz_target;
use pockettsql_parser::parse_batches;

fuzz_target!(|data: &[u8]| {
    if let Ok(sql) = std::str::from_utf8(data) {
        let _ = parse_batches(sql);
    }
});
