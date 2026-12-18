#![no_main]
use libfuzzer_sys::fuzz_target;
use squishdb::index::{decode_btree_block, decode_index_block};
use squishdb::pax::{decompress_bytes, CompressionAlgo};

fuzz_target!(|data: &[u8]| {
    if data.len() < 5 {
        return;
    }
    let Ok(algo) = CompressionAlgo::from_u8(data[0] % 4) else { return };
    let raw_len = u32::from_le_bytes([data[1], data[2], data[3], data[4]]) % (1 << 24);
    let body = &data[5..];
    let crc = crc32fast::hash(body);
    let _ = decompress_bytes(body, algo, raw_len as usize);
    let _ = decode_index_block(body, algo, raw_len, crc);
    let _ = decode_btree_block(body, algo, raw_len, crc);
});
