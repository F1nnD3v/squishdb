//! Chooses the codec of an INTEGER or REAL chunk by its size after secondary compression.
//!
//! The column encoder picks the shortest stream, but Brotli and Deflate often make a longer stream
//! smaller. Bit-packed values that cross byte borders hide repeats from them. This module compresses
//! at most two other streams of the same values and keeps the smallest. Every stream uses a codec
//! and a bit width that v0.5 reads. docs/experiments/82-stored-size.md has the measurements.

use crate::encoding::{
    bitpack_encode, bits_needed, decode_i64_stream, decode_validity, IntCodec, RealCodec,
};
use crate::pax::{compress_bytes, CompressionAlgo, CompressionProfile};
use crate::types::{write_uvarint, write_zigzag_varint, zigzag_encode, ColumnType, Result};

/// A smaller chunk has too little to gain. The limit skips 1 in 5 attempts and costs 0.02% in size.
const MIN_STORED: usize = 1024;
/// A candidate this many times longer than the first stream rarely ends up smaller.
const MAX_GROWTH: usize = 3;

/// Compresses an encoded column chunk. Replaces `raw` if another codec stores fewer bytes.
pub(crate) fn compress_column(
    col_type: ColumnType,
    raw: &mut Vec<u8>,
    row_count: usize,
    profile: CompressionProfile,
) -> Result<(CompressionAlgo, Vec<u8>)> {
    let mut best = compress_bytes(raw, profile)?;
    if profile == CompressionProfile::None
        || best.1.len() < MIN_STORED
        || !matches!(col_type, ColumnType::Integer | ColumnType::Real)
    {
        return Ok(best);
    }
    // `Fast` skips integers: they are most of the extra time and less than half of the saving.
    if col_type == ColumnType::Integer && profile == CompressionProfile::Fast {
        return Ok(best);
    }
    let mut start = 0;
    let (_, count) = decode_validity(raw, &mut start, row_count)?;
    let (validity, stream) = raw.split_at(start);
    let candidates = if col_type == ColumnType::Integer {
        let vals = decode_i64_stream(stream, &mut 0, count)?;
        vec![whole_byte_offsets(&vals), varint_deltas(&vals)]
    } else if stream[0] == RealCodec::ByteShuffle as u8 {
        vec![unshuffled(&stream[1..], count)]
    } else {
        // shortcut: scaled decimals keep the first integer codec, which costs 0.14% in size.
        // Upgrade when a real dataset with decimals gains more.
        Vec::new()
    };
    let mut smallest = None;
    for candidate in &candidates {
        if candidate == stream || candidate.len() > stream.len() * MAX_GROWTH {
            continue;
        }
        let chunk = [validity, candidate].concat();
        let compressed = compress_bytes(&chunk, profile)?;
        if compressed.1.len() < best.1.len() {
            best = compressed;
            smallest = Some(chunk);
        }
    }
    if let Some(chunk) = smallest {
        *raw = chunk;
    }
    Ok(best)
}

/// Frame of reference with the bit width rounded up to whole bytes.
fn whole_byte_offsets(vals: &[i64]) -> Vec<u8> {
    let min = vals.iter().copied().min().unwrap_or(0);
    let offsets: Vec<u64> = vals.iter().map(|v| v.wrapping_sub(min) as u64).collect();
    let bits = bits_needed(offsets.iter().copied().max().unwrap_or(0)).next_multiple_of(8);
    let mut out = vec![IntCodec::ForBitpack as u8];
    write_zigzag_varint(min, &mut out);
    out.push(bits);
    bitpack_encode(&offsets, bits, &mut out);
    out
}

fn varint_deltas(vals: &[i64]) -> Vec<u8> {
    let mut out = vec![IntCodec::DeltaVarint as u8];
    write_zigzag_varint(vals[0], &mut out);
    for pair in vals.windows(2) {
        write_uvarint(zigzag_encode(pair[1].wrapping_sub(pair[0])), &mut out);
    }
    out
}

/// The values of a `ByteShuffle` stream in the `Raw` codec.
fn unshuffled(lanes: &[u8], count: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + lanes.len());
    out.push(RealCodec::Raw as u8);
    for i in 0..count {
        out.extend((0..8).map(|lane| lanes[lane * count + i]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::{decode_column, encode_column};
    use crate::types::Value;

    const PROFILES: [CompressionProfile; 4] = [
        CompressionProfile::Fast,
        CompressionProfile::Balanced,
        CompressionProfile::Max,
        CompressionProfile::None,
    ];

    /// Pseudo-random values that are the same in every run.
    fn noise(i: usize) -> u64 {
        let x = (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (x ^ (x >> 31)).wrapping_mul(0xBF58_476D_1CE4_E5B9)
    }

    /// Codec tag before and after the choice. Checks the values and that the chunk never grows.
    fn choose(ty: ColumnType, values: &[Value], profile: CompressionProfile) -> (u8, u8) {
        let mut raw = Vec::new();
        encode_column(ty, values, &mut raw).unwrap();
        let first = raw.clone();
        let (_, stored) = compress_column(ty, &mut raw, values.len(), profile).unwrap();
        assert!(stored.len() <= compress_bytes(&first, profile).unwrap().1.len());
        assert_eq!(stored, compress_bytes(&raw, profile).unwrap().1);
        let back = decode_column(ty, &raw, &mut 0, values.len()).unwrap();
        for (a, b) in back.iter().zip(values) {
            match (a, b) {
                (Value::Null, Value::Null) => {}
                (Value::Integer(a), Value::Integer(b)) => assert_eq!(a, b),
                (Value::Real(a), Value::Real(b)) => assert_eq!(a.to_bits(), b.to_bits()),
                _ => panic!("{a:?} is not {b:?}"),
            }
        }
        let tag = |raw: &[u8]| {
            let mut pos = 0;
            decode_validity(raw, &mut pos, values.len()).unwrap();
            raw.get(pos).copied().unwrap_or(u8::MAX)
        };
        (tag(&first), tag(&raw))
    }

    #[test]
    fn keeps_values_and_never_grows() {
        let n = 4096;
        let ints: Vec<Vec<i64>> = vec![
            (0..n).map(|i| noise(i) as i64).collect(),
            (0..n).map(|i| if i % 2 == 0 { i64::MIN } else { i64::MAX - (noise(i) % 9) as i64 }).collect(),
            (0..n).map(|i| (noise(i / 3) % 100_000) as i64).collect(),
            (0..n).map(|i| i as i64 * 10_000 + (noise(i) % 700) as i64).collect(),
            vec![7; n],
            vec![],
        ];
        for vals in &ints {
            for nulls in [0, 3] {
                let ints: Vec<Value> = vals
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| if nulls > 0 && i % nulls == 0 { Value::Null } else { Value::Integer(v) })
                    .collect();
                let reals: Vec<Value> = ints
                    .iter()
                    .map(|v| match v {
                        Value::Integer(i) => Value::Real(f64::from_bits(*i as u64)),
                        other => other.clone(),
                    })
                    .collect();
                for profile in PROFILES {
                    choose(ColumnType::Integer, &ints, profile);
                    choose(ColumnType::Real, &reals, profile);
                }
            }
        }
        for profile in PROFILES {
            choose(ColumnType::Integer, &vec![Value::Null; 100], profile);
        }
    }

    #[test]
    fn stored_size_changes_the_codec() {
        // Repeated doubles: `Raw` keeps each value in one piece.
        let reals: Vec<Value> =
            (0..8192).map(|i| Value::Real((noise(noise(i) as usize % 700) >> 12) as f64 / 7e15)).collect();
        // Sixteen rows per timestamp: run lengths are shorter, but deltas repeat from byte to byte.
        let ints: Vec<Value> =
            (0..16_384).map(|i| Value::Integer(1_700_000_000_000_000_000 + i / 16 * 10_000_000_000)).collect();
        for profile in [CompressionProfile::Fast, CompressionProfile::Balanced, CompressionProfile::Max] {
            assert_eq!(choose(ColumnType::Real, &reals, profile), (2, 3), "{profile:?}");
            let after = if profile == CompressionProfile::Fast { 4 } else { 3 };
            assert_eq!(choose(ColumnType::Integer, &ints, profile), (4, after), "{profile:?}");
        }
        // Without secondary compression the shortest stream is also the smallest chunk.
        assert_eq!(choose(ColumnType::Real, &reals, CompressionProfile::None), (2, 2));
    }
}
