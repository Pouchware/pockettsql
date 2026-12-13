#![no_main]

use libfuzzer_sys::fuzz_target;
use pockettsql_tds::bulk::parse_bulk_load_payload;
use pockettsql_tds::login7::parse_login7;
use pockettsql_tds::packet::PacketHeader;
use pockettsql_tds::prelogin::parse_prelogin;

fuzz_target!(|data: &[u8]| {
    if data.len() >= 8 {
        let mut hdr = [0u8; 8];
        hdr.copy_from_slice(&data[..8]);
        let _ = PacketHeader::from_bytes(&hdr);
    }
    let _ = parse_prelogin(data);
    let _ = parse_login7(data);
    let _ = parse_bulk_load_payload(data);
});
