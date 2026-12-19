#![no_main]
use libfuzzer_sys::fuzz_target;
use squishdb::encoding::{decode_column, decode_column_vector};
use squishdb::types::ColumnType;

// Decoders read page bytes after the CRC check. A crafted file passes any CRC,
// so the decoders must reject bad input with an error, never a panic.
fuzz_target!(|data: &[u8]| {
    if data.len() < 3 {
        return;
    }
    let Ok(ty) = ColumnType::from_u8(1 + data[0] % 4) else { return };
    let rows = u16::from_le_bytes([data[1], data[2]]) as usize % 8193;
    let buf = &data[3..];
    let mut pos = 0;
    let _ = decode_column(ty, buf, &mut pos, rows);
    let mut pos = 0;
    let _ = decode_column_vector(ty, buf, &mut pos, rows);
});
