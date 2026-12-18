#![no_main]
use libfuzzer_sys::fuzz_target;
use squishdb::storage::Catalog;

fuzz_target!(|data: &[u8]| {
    let _ = Catalog::deserialize(data);
    let _ = Catalog::deserialize_v4(data);
});
