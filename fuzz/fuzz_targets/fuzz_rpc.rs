#![no_main]

use libfuzzer_sys::fuzz_target;
use pockettsql_tds::rpc::parse_rpc;

fuzz_target!(|data: &[u8]| {
    let _ = parse_rpc(data);
});
