use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, RandomState};

use crate::buffers::{Buffers, Reuse, NO_BUFFERS};
use crate::index::splitmix64;
use crate::types::{
    read_exact, read_slice, read_u8, read_uvarint, read_zigzag_varint, write_uvarint,
    write_zigzag_varint, zigzag_decode, zigzag_encode, ColumnType, Error, Result, Value,
};
use crate::vector::{ColumnVector, IdentityBuildHasher, TextBuffer};

// ============================================================================
// Validity (NULL) bitmap encoding
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum ValidityMode {
    AllValid = 0,
    AllNull = 1,
    Bitmap = 2,
}

/// Writes which rows have a value, one flag for each row. Returns whether any has one.
pub(crate) fn encode_validity(valid: impl ExactSizeIterator<Item = bool> + Clone, out: &mut Vec<u8>) -> bool {
    let (rows, present) = (valid.len(), valid.clone().filter(|v| *v).count());
    if present == rows {
        out.push(ValidityMode::AllValid as u8);
        return rows > 0;
    }
    if present == 0 {
        out.push(ValidityMode::AllNull as u8);
        return false;
    }
    out.push(ValidityMode::Bitmap as u8);
    let start = out.len();
    out.resize(start + rows.div_ceil(8), 0);
    for (i, v) in valid.enumerate() {
        out[start + (i >> 3)] |= (v as u8) << (i & 7);
    }
    true
}

pub(crate) fn decode_validity(buf: &[u8], pos: &mut usize, row_count: usize) -> Result<(Vec<bool>, usize)> {
    let mode = read_u8(buf, pos)?;
    match mode {
        0 => Ok((vec![true; row_count], row_count)),
        1 => Ok((vec![false; row_count], 0)),
        2 => {
            let byte_len = row_count.div_ceil(8);
            let bytes = read_slice(buf, pos, byte_len)?;
            let mut valid = Vec::with_capacity(row_count);
            let mut non_null = 0usize;
            for i in 0..row_count {
                let is_valid = (bytes[i >> 3] & (1 << (i & 7))) != 0;
                if is_valid {
                    non_null += 1;
                }
                valid.push(is_valid);
            }
            Ok((valid, non_null))
        }
        _ => Err(Error::Corruption(format!("Invalid validity mode: {}", mode))),
    }
}

// ============================================================================
// Tight bit-packing helpers (LSB-first, arbitrary width 0..=64)
// ============================================================================

#[inline]
pub fn bits_needed(max_val: u64) -> u8 {
    if max_val == 0 {
        0
    } else {
        (64 - max_val.leading_zeros()) as u8
    }
}

fn bitpack_encode_iter<I: ExactSizeIterator<Item = u64>>(
    values: I,
    bit_width: u8,
    out: &mut Vec<u8>,
) {
    let count = values.len();
    if bit_width == 0 || count == 0 {
        return;
    }
    debug_assert!(bit_width <= 64);
    if bit_width == 64 {
        out.reserve(count.saturating_mul(8));
        for v in values {
            out.extend_from_slice(&v.to_le_bytes());
        }
        return;
    }
    let total_bits = count.saturating_mul(bit_width as usize);
    let total_bytes = total_bits.div_ceil(8);
    out.reserve(total_bytes);

    let bw = bit_width as u32;
    let mask = (1u64 << bw) - 1;
    let (mut acc, mut acc_bits) = (0u64, 0u32);
    for v in values {
        let v = v & mask;
        acc |= v << acc_bits;
        acc_bits += bw;
        if acc_bits >= 64 {
            out.extend_from_slice(&acc.to_le_bytes());
            acc_bits -= 64;
            acc = v >> (bw - acc_bits);
        }
    }
    out.extend_from_slice(&acc.to_le_bytes()[..acc_bits.div_ceil(8) as usize]);
}

pub fn bitpack_encode(values: &[u64], bit_width: u8, out: &mut Vec<u8>) {
    bitpack_encode_iter(values.iter().copied(), bit_width, out);
}

/// Reads fewer than eight little-endian bytes. Kept out of line so the loop in `bitpack_decode`
/// stays tight.
#[cold]
#[inline(never)]
fn load_tail(bytes: &[u8]) -> u64 {
    bytes.iter().rev().fold(0, |w, &b| (w << 8) | b as u64)
}

pub fn bitpack_decode(buf: &[u8], pos: &mut usize, count: usize, bit_width: u8) -> Result<Vec<u64>> {
    unpack(buf, pos, count, bit_width, || Vec::with_capacity(count), |v| v)
}

/// Unpacks `count` values and maps each of them, so that a column needs one pass and one buffer.
/// Appends them to `out`, which is made after the length of the input is checked.
fn unpack<T>(
    buf: &[u8],
    pos: &mut usize,
    count: usize,
    bit_width: u8,
    out: impl FnOnce() -> Vec<T>,
    mut map: impl FnMut(u64) -> T,
) -> Result<Vec<T>> {
    if bit_width > 64 {
        return Err(Error::Corruption(format!(
            "Invalid bitpack width: {}",
            bit_width
        )));
    }
    if bit_width == 0 {
        let mut out = out();
        out.extend((0..count).map(|_| map(0)));
        return Ok(out);
    }
    if bit_width == 64 {
        let total_bytes = count
            .checked_mul(8)
            .ok_or_else(|| Error::Corruption("Bitpack 64-bit byte count overflow".into()))?;
        let raw = read_slice(buf, pos, total_bytes)?;
        let mut out = out();
        out.extend(raw.chunks_exact(8).map(|b| map(u64::from_le_bytes(b.try_into().unwrap()))));
        return Ok(out);
    }
    let bw = bit_width as usize;
    let total_bits = count
        .checked_mul(bw)
        .ok_or_else(|| Error::Corruption("Bitpack bit count overflow".into()))?;
    let raw = read_slice(buf, pos, total_bits.div_ceil(8))?;

    let mask = (1u64 << bw) - 1;
    let mut out = out();
    out.extend((0..count).map(|i| {
        let bit = i * bw;
        let (at, shift) = (bit >> 3, bit & 7);
        let word = match raw.get(at..at + 8) {
            Some(b) => u64::from_le_bytes(b.try_into().unwrap()),
            None => load_tail(&raw[at..]),
        };
        let mut v = word >> shift;
        if bw > 57 {
            // The value can end in a ninth byte. Two shifts, because `<< 64` overflows.
            v |= raw.get(at + 8).map_or(0, |&b| (b as u64) << 1 << (63 - shift));
        }
        map(v & mask)
    }));
    Ok(out)
}

// ============================================================================
// Integer column codecs (100% lossless across full i64::MIN..=i64::MAX)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IntCodec {
    Constant = 0,
    ForBitpack = 1,
    DeltaBitpack = 2,
    DeltaVarint = 3,
    Rle = 4,
    Dictionary = 5,
    Raw = 6,
}

/// Bytes that `write_uvarint` writes.
fn uvarint_len(v: u64) -> usize {
    (70 - (v | 1).leading_zeros() as usize) / 7
}

fn zigzag_varint_len(v: i64) -> usize {
    uvarint_len(zigzag_encode(v))
}

fn zigzag_deltas(vals: &[i64]) -> impl ExactSizeIterator<Item = u64> + '_ {
    vals.windows(2).map(|w| zigzag_encode(w[1].wrapping_sub(w[0])))
}

/// Calls `run` with the value and the length of each run of equal values, until it returns false.
fn for_each_run(vals: &[i64], mut run: impl FnMut(i64, u64) -> bool) {
    let mut start = 0;
    for i in 1..=vals.len() {
        if i == vals.len() || vals[i] != vals[start] {
            if !run(vals[start], (i - start) as u64) {
                return;
            }
            start = i;
        }
    }
}

/// The different values in the order of their first row, and the number of the value of each row.
/// `None` for more than `max_entries` values, or if their stream has `limit` bytes or more.
fn dictionary(vals: &[i64], max_entries: usize, limit: usize) -> Option<(Vec<i64>, Vec<u64>, usize)> {
    // Mixing keeps different values different. The seed keeps a crafted column from colliding.
    let seed = RandomState::new().hash_one(0);
    let mut map: HashMap<u64, u64, IdentityBuildHasher> = HashMap::default();
    let mut dict: Vec<i64> = Vec::new();
    let mut indices: Vec<u64> = Vec::with_capacity(vals.len());
    let (mut value_bytes, mut len) = (0, 0);
    for &v in vals {
        let next = dict.len() as u64;
        let index = *map.entry(splitmix64(v as u64 ^ seed)).or_insert(next);
        if index == next {
            if dict.len() >= max_entries {
                return None;
            }
            dict.push(v);
            value_bytes += zigzag_varint_len(v);
            // More values only make it longer.
            let packed = (vals.len() * bits_needed(next) as usize).div_ceil(8);
            len = uvarint_len(next + 1) + value_bytes + 1 + packed;
            if len >= limit {
                return None;
            }
        }
        indices.push(index);
    }
    Some((dict, indices, len))
}

/// Writes the shortest stream. It adds up the length of each one first and writes only that one.
pub fn encode_i64_stream(vals: &[i64], out: &mut Vec<u8>) -> IntCodec {
    if vals.is_empty() {
        out.push(IntCodec::Raw as u8);
        return IntCodec::Raw;
    }

    // 1. Constant check
    let first = vals[0];
    if vals.iter().all(|&v| v == first) {
        out.push(IntCodec::Constant as u8);
        write_zigzag_varint(first, out);
        return IntCodec::Constant;
    }

    let mut best_codec = IntCodec::Raw;
    let mut best_len = vals.len() * 8;

    // 2. FOR (Frame-of-Reference) + Bitpack
    let (min_v, max_v) = vals.iter().fold((first, first), |(min, max), &v| (min.min(v), max.max(v)));
    let for_bits = bits_needed(max_v.wrapping_sub(min_v) as u64);
    let packed = (vals.len() * for_bits as usize).div_ceil(8);
    if 12 + packed < best_len {
        best_len = zigzag_varint_len(min_v) + 1 + packed;
        best_codec = IntCodec::ForBitpack;
    }

    // 3. Delta + ZigZag + Bitpack
    let (max_z, varint_bytes) =
        zigzag_deltas(vals).fold((0, 0), |(max, bytes), z| (z.max(max), bytes + uvarint_len(z)));
    let delta_bits = bits_needed(max_z);
    let packed = ((vals.len() - 1) * delta_bits as usize).div_ceil(8);
    if 12 + packed < best_len {
        best_len = zigzag_varint_len(first) + 1 + packed;
        best_codec = IntCodec::DeltaBitpack;
    }

    // 4. Delta + ZigZag + Varint (wins when occasional outliers inflate bit width)
    let len = zigzag_varint_len(first) + varint_bytes;
    if len < best_len {
        best_len = len;
        best_codec = IntCodec::DeltaVarint;
    }

    // 5. RLE (Run-Length Encoding), unless there are too many runs
    let runs = 1 + vals.windows(2).filter(|w| w[0] != w[1]).count();
    if runs < vals.len() / 2 && runs * 2 < best_len {
        let mut len = uvarint_len(runs as u64);
        for_each_run(vals, |v, rows| {
            len += zigzag_varint_len(v) + uvarint_len(rows);
            len < best_len
        });
        if len < best_len {
            best_len = len;
            best_codec = IntCodec::Rle;
        }
    }

    // 6. Dictionary + Bitpack (skip if already compressed below 2 bits/val)
    let mut dict = None;
    if vals.len() >= 8 && best_len > vals.len() / 4 + 8 {
        dict = dictionary(vals, (vals.len() / 2).min(8192), best_len);
        if let Some((.., len)) = dict {
            best_len = len;
            best_codec = IntCodec::Dictionary;
        }
    }

    let start = out.len();
    out.reserve(1 + best_len);
    out.push(best_codec as u8);
    match best_codec {
        IntCodec::ForBitpack => {
            write_zigzag_varint(min_v, out);
            out.push(for_bits);
            bitpack_encode_iter(vals.iter().map(|&v| v.wrapping_sub(min_v) as u64), for_bits, out);
        }
        IntCodec::DeltaBitpack => {
            write_zigzag_varint(first, out);
            out.push(delta_bits);
            bitpack_encode_iter(zigzag_deltas(vals), delta_bits, out);
        }
        IntCodec::DeltaVarint => {
            write_zigzag_varint(first, out);
            zigzag_deltas(vals).for_each(|z| write_uvarint(z, out));
        }
        IntCodec::Rle => {
            write_uvarint(runs as u64, out);
            for_each_run(vals, |v, rows| {
                write_zigzag_varint(v, out);
                write_uvarint(rows, out);
                true
            });
        }
        IntCodec::Dictionary => {
            let (dict, indices, _) = dict.unwrap();
            write_uvarint(dict.len() as u64, out);
            dict.iter().for_each(|&v| write_zigzag_varint(v, out));
            let bits = bits_needed(dict.len() as u64 - 1);
            out.push(bits);
            bitpack_encode(&indices, bits, out);
        }
        IntCodec::Constant | IntCodec::Raw => vals.iter().for_each(|v| out.extend_from_slice(&v.to_le_bytes())),
    }
    debug_assert_eq!(out.len() - start, 1 + best_len);
    best_codec
}

/// Where the varints of one or two bytes are in eight bytes, up to the first longer one. Unused
/// entries read as zero.
#[derive(Clone, Copy)]
struct ShortVarints {
    count: u8,
    bytes: u8,
    shift: [u8; 8],
    /// The bits of the value in its first byte, and in its second one a place to the right.
    low: [u8; 8],
    high: [u16; 8],
}

/// One entry for each set of bytes with a continuation bit.
static SHORT_VARINTS: [ShortVarints; 256] = {
    let mut table = [ShortVarints { count: 0, bytes: 0, shift: [0; 8], low: [0; 8], high: [0; 8] }; 256];
    let mut set = 0;
    while set < 256 {
        let entry = &mut table[set];
        let mut at = 0;
        while at < 8 {
            let long = set >> at & 1;
            if long == 1 && (at == 7 || set >> (at + 1) & 1 == 1) {
                break;
            }
            let i = entry.count as usize;
            entry.shift[i] = 8 * at as u8;
            entry.low[i] = 0x7f;
            entry.high[i] = 0x3f80 * long as u16;
            entry.count += 1;
            at += 1 + long;
        }
        entry.bytes = at as u8;
        set += 1;
    }
    table
};

pub fn decode_i64_stream(buf: &[u8], pos: &mut usize, count: usize) -> Result<Vec<i64>> {
    decode_ints(buf, pos, count, &NO_BUFFERS, false, |v| v)
}

/// Decodes an integer stream and maps each value. A dictionary maps its entries instead, and a
/// `costly` map also runs only once per value if the values are in a small range.
fn decode_ints<T: Reuse>(
    buf: &[u8],
    pos: &mut usize,
    count: usize,
    buffers: &Buffers,
    costly: bool,
    map: impl Fn(i64) -> T,
) -> Result<Vec<T>> {
    let tag = read_u8(buf, pos)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    match tag {
        0 => {
            // Constant
            let v = read_zigzag_varint(buf, pos)?;
            Ok(buffers.collect((0..count).map(|_| map(v))))
        }
        1 => {
            // ForBitpack
            let min_v = read_zigzag_varint(buf, pos)?;
            let bw = read_u8(buf, pos)?;
            let value = |o: u64| map((min_v as u64).wrapping_add(o) as i64);
            if costly && bw <= 8 && count >= 1024 {
                let table: Vec<T> = (0..1 << bw).map(value).collect();
                return unpack(buf, pos, count, bw, || buffers.take(count), |o| table[o as usize]);
            }
            unpack(buf, pos, count, bw, || buffers.take(count), value)
        }
        2 => {
            // DeltaBitpack
            let first = read_zigzag_varint(buf, pos)?;
            let bw = read_u8(buf, pos)?;
            let out = || {
                let mut out = buffers.take(count);
                out.push(map(first));
                out
            };
            let mut cur = first as u64;
            unpack(buf, pos, count - 1, bw, out, |z| {
                cur = cur.wrapping_add(zigzag_decode(z) as u64);
                map(cur as i64)
            })
        }
        3 => {
            // DeltaVarint
            let first = read_zigzag_varint(buf, pos)?;
            if count - 1 > buf.len() - *pos {
                return Err(Error::Corruption("Unexpected EOF reading varint".into()));
            }
            let mut out = buffers.take(count);
            out.resize(count, map(first));
            let mut cur = first as u64;
            let mut next = |z: u64| {
                cur = cur.wrapping_add(zigzag_decode(z) as u64);
                map(cur as i64)
            };
            let (mut done, mut at) = (1, *pos);
            while done < count {
                // All short values of eight bytes at a time, without a branch on their length.
                if let (Some(slots), Some(&word)) =
                    (out[done..].first_chunk_mut::<8>(), buf.get(at..).and_then(|rest| rest.first_chunk()))
                {
                    let word = u64::from_le_bytes(word);
                    let set = (word >> 7 & 0x0101_0101_0101_0101).wrapping_mul(0x0102_0408_1020_4080) >> 56;
                    let short = &SHORT_VARINTS[set as usize];
                    for (i, slot) in slots.iter_mut().enumerate() {
                        let bytes = word >> (short.shift[i] & 63);
                        *slot = next(bytes & short.low[i] as u64 | bytes >> 1 & short.high[i] as u64);
                    }
                    done += short.count as usize;
                    at += short.bytes as usize;
                    if short.bytes >= 7 {
                        continue;
                    }
                    // A longer value follows.
                }
                out[done] = next(read_uvarint(buf, &mut at)?);
                done += 1;
            }
            *pos = at;
            Ok(out)
        }
        4 => {
            // RLE
            let num_runs = read_uvarint(buf, pos)? as usize;
            if num_runs > buf.len().saturating_sub(*pos) {
                return Err(Error::Corruption("RLE int run count exceeds remaining bytes".into()));
            }
            let mut out = buffers.take(count);
            for _ in 0..num_runs {
                let v = read_zigzag_varint(buf, pos)?;
                let r_u64 = read_uvarint(buf, pos)?;
                let rem = (count - out.len()) as u64;
                if r_u64 > rem {
                    return Err(Error::Corruption(format!(
                        "RLE int run length {} exceeds remaining count {}",
                        r_u64, rem
                    )));
                }
                let r = r_u64 as usize;
                out.resize(out.len() + r, map(v));
            }
            if out.len() != count {
                return Err(Error::Corruption(format!(
                    "RLE int decode count mismatch: expected {}, got {}",
                    count,
                    out.len()
                )));
            }
            Ok(out)
        }
        5 => {
            // Dictionary
            let dict_len = read_uvarint(buf, pos)? as usize;
            let rem = buf.len().saturating_sub(*pos);
            if dict_len > rem {
                return Err(Error::Corruption("Int dictionary length exceeds remaining bytes".into()));
            }
            let mut dict = Vec::with_capacity(dict_len);
            for _ in 0..dict_len {
                dict.push(map(read_zigzag_varint(buf, pos)?));
            }
            let bw = read_u8(buf, pos)?;
            let Some(&first) = dict.first() else {
                return Err(Error::Corruption("Int dictionary is empty".into()));
            };
            let mut bad = None;
            let out = unpack(buf, pos, count, bw, || buffers.take(count), |idx| match dict.get(idx as usize) {
                Some(&v) => v,
                None => {
                    bad.get_or_insert(idx);
                    first
                }
            })?;
            if let Some(idx) = bad {
                return Err(Error::Corruption(format!("Int dictionary index out of bounds: {}", idx)));
            }
            Ok(out)
        }
        6 => {
            // Raw
            let mut out = buffers.take(count);
            for _ in 0..count {
                let b = read_exact::<8>(buf, pos)?;
                out.push(map(i64::from_le_bytes(b)));
            }
            Ok(out)
        }
        _ => Err(Error::Corruption(format!("Unknown int codec tag: {}", tag))),
    }
}

// ============================================================================
// Real (f64) column codecs (100% IEEE-754 bit-exact lossless)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RealCodec {
    Constant = 0,
    ScaledDecimal = 1,
    ByteShuffle = 2,
    Raw = 3,
}

/// `f64::round`, which is a slow library call on x86-64 without SSE4.1.
fn round_half_away(x: f64) -> f64 {
    // Larger numbers are whole, and so are infinite ones.
    if x.abs() < (1i64 << 52) as f64 {
        let whole = x as i64;
        let rest = x - whole as f64;
        (whole + i64::from(rest >= 0.5) - i64::from(rest <= -0.5)) as f64
    } else {
        x
    }
}

fn try_scaled_decimal(vals: &[f64]) -> Option<(u8, Vec<i64>)> {
    if vals.is_empty() {
        return None;
    }
    // Check powers of 10 from 10^0 to 10^6, verifying EXACT IEEE-754 bit round-trip!
    const SCALES: [(u8, f64); 7] = [
        (0, 1.0),
        (1, 10.0),
        (2, 100.0),
        (3, 1_000.0),
        (4, 10_000.0),
        (5, 100_000.0),
        (6, 1_000_000.0),
    ];
    let v0 = vals[0];
    if !v0.is_finite() {
        return None;
    }
    let mut ints = Vec::new();
    for &(pow, scale) in &SCALES {
        // Fast reject on first value before allocating or scanning the column.
        let s0 = round_half_away(v0 * scale);
        if s0 < (i64::MIN as f64) || s0 >= (i64::MAX as f64) {
            continue;
        }
        let iv0 = s0 as i64;
        if ((iv0 as f64) / scale).to_bits() != v0.to_bits() {
            continue;
        }

        ints.clear();
        ints.reserve(vals.len());
        ints.push(iv0);
        let mut all_exact = true;
        for &v in &vals[1..] {
            if !v.is_finite() {
                all_exact = false;
                break;
            }
            let scaled_f = round_half_away(v * scale);
            if scaled_f < (i64::MIN as f64) || scaled_f >= (i64::MAX as f64) {
                all_exact = false;
                break;
            }
            let iv = scaled_f as i64;
            let roundtrip = (iv as f64) / scale;
            if roundtrip.to_bits() != v.to_bits() {
                all_exact = false;
                break;
            }
            ints.push(iv);
        }
        if all_exact {
            return Some((pow, ints));
        }
    }
    None
}

pub(crate) fn encode_f64_stream(vals: &[f64], out: &mut Vec<u8>) {
    if vals.is_empty() {
        out.push(RealCodec::Raw as u8);
        return;
    }

    let first_bits = vals[0].to_bits();
    if vals.iter().all(|v| v.to_bits() == first_bits) {
        out.push(RealCodec::Constant as u8);
        out.extend_from_slice(&first_bits.to_le_bytes());
        return;
    }

    // Try exact decimal-scaled integer encoding (huge win for currency, percentages, sensor readings)
    if let Some((pow, ints)) = try_scaled_decimal(vals) {
        let mut cand = Vec::new();
        cand.push(pow);
        encode_i64_stream(&ints, &mut cand);
        if cand.len() < vals.len() * 8 {
            out.push(RealCodec::ScaledDecimal as u8);
            out.extend_from_slice(&cand);
            return;
        }
    }

    // Byte-shuffle (8-lane transpose): groups sign+exponent bytes together so Brotli/Deflate
    // crushes IEEE-754 doubles by 2x-4x even when mantissas vary!
    if vals.len() >= 4 {
        out.push(RealCodec::ByteShuffle as u8);
        let n = vals.len();
        let start = out.len();
        out.resize(start + n * 8, 0);
        for (i, v) in vals.iter().enumerate() {
            let b = v.to_bits().to_le_bytes();
            for lane in 0..8 {
                out[start + lane * n + i] = b[lane];
            }
        }
    } else {
        out.push(RealCodec::Raw as u8);
        for v in vals {
            out.extend_from_slice(&v.to_bits().to_le_bytes());
        }
    }
}

/// Whether the codec of a REAL column says that some value is no whole number. The encoder takes the
/// smallest scale that keeps all values.
pub(crate) fn has_fraction(buf: &[u8], row_count: usize) -> bool {
    let codec = match buf.first() {
        Some(0) => 1,
        Some(2) => 1 + row_count.div_ceil(8),
        _ => return false,
    };
    match buf.get(codec..) {
        Some([1, scale, ..]) => *scale > 0,
        Some([2, ..]) => true,
        _ => false,
    }
}

fn decode_f64_stream(buf: &[u8], pos: &mut usize, count: usize, buffers: &Buffers) -> Result<Vec<f64>> {
    let tag = read_u8(buf, pos)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    match tag {
        0 => {
            let bits = u64::from_le_bytes(read_exact::<8>(buf, pos)?);
            Ok(buffers.collect((0..count).map(|_| f64::from_bits(bits))))
        }
        1 => {
            let pow = read_u8(buf, pos)?;
            if pow > 18 {
                return Err(Error::Corruption(format!(
                    "Invalid ScaledDecimal exponent: {}",
                    pow
                )));
            }
            let scale = 10f64.powi(pow as i32);
            decode_ints(buf, pos, count, buffers, true, |iv| (iv as f64) / scale)
        }
        2 => {
            let total_bytes = count
                .checked_mul(8)
                .ok_or_else(|| Error::Corruption("ByteShuffle byte count overflow".into()))?;
            let raw = read_slice(buf, pos, total_bytes)?;
            // Slices of a known length need no bounds check per byte.
            let lanes: [&[u8]; 8] = std::array::from_fn(|lane| &raw[lane * count..][..count]);
            let mut out = buffers.take(count);
            out.extend((0..count).map(|i| f64::from_le_bytes(std::array::from_fn(|lane| lanes[lane][i]))));
            Ok(out)
        }
        3 => {
            let mut out = buffers.take(count);
            for _ in 0..count {
                let bits = u64::from_le_bytes(read_exact::<8>(buf, pos)?);
                out.push(f64::from_bits(bits));
            }
            Ok(out)
        }
        _ => Err(Error::Corruption(format!("Unknown real codec tag: {}", tag))),
    }
}

// ============================================================================
// Text & Blob column codecs (Constant, Front-Coded Dictionary, Split-Length Raw)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BytesCodec {
    Constant = 0,
    DictionaryFrontCoded = 1,
    RawSplit = 2,
}

fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

/// Returns the distinct values if it had to find all of them.
pub(crate) fn encode_bytes_stream<T: AsRef<[u8]> + Copy + Eq + Hash>(vals: &[T], out: &mut Vec<u8>) -> Option<Vec<T>> {
    if vals.is_empty() {
        out.push(BytesCodec::RawSplit as u8);
        return None;
    }

    // 1. Constant
    let first = vals[0].as_ref();
    if vals.iter().all(|v| v.as_ref() == first) {
        out.push(BytesCodec::Constant as u8);
        write_uvarint(first.len() as u64, out);
        out.extend_from_slice(first);
        return None;
    }

    // 2. Try sorted front-coded Dictionary + int-encoded indices before materializing RawSplit.
    // Record raw insertion IDs in a single pass so we never hash every string twice.
    let total_payload_bytes: usize = vals.iter().map(|v| v.as_ref().len()).sum();
    if vals.len() >= 4 {
        let max_dict = (vals.len() * 3 / 4).min(8192);
        let mut uniq_map: HashMap<T, u32> = HashMap::new();
        let mut uniq_vals: Vec<T> = Vec::new();
        let mut raw_ids: Vec<u32> = Vec::with_capacity(vals.len());
        let mut ok = true;
        for &v in vals {
            if let Some(&id) = uniq_map.get(&v) {
                raw_ids.push(id);
            } else {
                if uniq_vals.len() >= max_dict {
                    ok = false;
                    break;
                }
                let id = uniq_vals.len() as u32;
                uniq_map.insert(v, id);
                uniq_vals.push(v);
                raw_ids.push(id);
            }
        }
        if ok && uniq_vals.len() < vals.len() {
            // Sort dictionary indices lexicographically so front-coding maximizes shared prefixes.
            let mut order: Vec<u32> = (0..uniq_vals.len() as u32).collect();
            order.sort_unstable_by(|&a, &b| uniq_vals[a as usize].as_ref().cmp(uniq_vals[b as usize].as_ref()));
            let mut remap: Vec<i64> = vec![0; uniq_vals.len()];
            for (sorted_idx, &orig_id) in order.iter().enumerate() {
                remap[orig_id as usize] = sorted_idx as i64;
            }

            let mut dict_cand = Vec::new();
            write_uvarint(order.len() as u64, &mut dict_cand);
            let mut prev: &[u8] = &[];
            for &orig_id in &order {
                let entry = uniq_vals[orig_id as usize].as_ref();
                let pfx = common_prefix_len(prev, entry);
                let suffix = &entry[pfx..];
                write_uvarint(pfx as u64, &mut dict_cand);
                write_uvarint(suffix.len() as u64, &mut dict_cand);
                dict_cand.extend_from_slice(suffix);
                prev = entry;
            }

            let indices: Vec<i64> = raw_ids.into_iter().map(|id| remap[id as usize]).collect();
            encode_i64_stream(&indices, &mut dict_cand);

            // Fast win check: if dict_cand is already smaller than payload bytes alone, skip building RawSplit!
            if dict_cand.len() < total_payload_bytes {
                out.push(BytesCodec::DictionaryFrontCoded as u8);
                out.extend_from_slice(&dict_cand);
                return Some(uniq_vals);
            }

            // Close call: compare against exact RawSplit size.
            let mut len_buf = Vec::new();
            let lengths: Vec<i64> = vals.iter().map(|v| v.as_ref().len() as i64).collect();
            encode_i64_stream(&lengths, &mut len_buf);
            if dict_cand.len() < len_buf.len() + total_payload_bytes {
                out.push(BytesCodec::DictionaryFrontCoded as u8);
                out.extend_from_slice(&dict_cand);
                return Some(uniq_vals);
            }
            out.push(BytesCodec::RawSplit as u8);
            out.extend_from_slice(&len_buf);
            out.reserve(total_payload_bytes);
            for &v in vals {
                out.extend_from_slice(v.as_ref());
            }
            return Some(uniq_vals);
        }
    }

    out.push(BytesCodec::RawSplit as u8);
    let lengths: Vec<i64> = vals.iter().map(|v| v.as_ref().len() as i64).collect();
    encode_i64_stream(&lengths, out);
    out.reserve(total_payload_bytes);
    for &v in vals {
        out.extend_from_slice(v.as_ref());
    }
    None
}

fn decode_bytes_stream(buf: &[u8], pos: &mut usize, count: usize) -> Result<Vec<Vec<u8>>> {
    let tag = read_u8(buf, pos)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    match tag {
        0 => {
            let len = usize::try_from(read_uvarint(buf, pos)?)
                .map_err(|_| Error::Corruption("Constant bytes length overflow".into()))?;
            let bytes = read_slice(buf, pos, len)?;
            Ok(vec![bytes.to_vec(); count])
        }
        1 => {
            let dict_len = usize::try_from(read_uvarint(buf, pos)?)
                .map_err(|_| Error::Corruption("Bytes dict length overflow".into()))?;
            let rem = buf.len().saturating_sub(*pos);
            if dict_len > rem {
                return Err(Error::Corruption(
                    "Bytes dictionary length exceeds remaining bytes".into(),
                ));
            }
            let mut dict: Vec<Vec<u8>> = Vec::with_capacity(dict_len);
            for _ in 0..dict_len {
                let pfx = usize::try_from(read_uvarint(buf, pos)?)
                    .map_err(|_| Error::Corruption("Front-coded prefix overflow".into()))?;
                let sfx_len = usize::try_from(read_uvarint(buf, pos)?)
                    .map_err(|_| Error::Corruption("Front-coded suffix overflow".into()))?;
                let sfx = read_slice(buf, pos, sfx_len)?;
                let prev: &[u8] = dict.last().map(|v| v.as_slice()).unwrap_or(&[]);
                if pfx > prev.len() {
                    return Err(Error::Corruption("Front-coded prefix exceeds prev len".into()));
                }
                let total_len = pfx
                    .checked_add(sfx_len)
                    .ok_or_else(|| Error::Corruption("Front-coded entry length overflow".into()))?;
                let mut entry = Vec::with_capacity(total_len);
                entry.extend_from_slice(&prev[..pfx]);
                entry.extend_from_slice(sfx);
                dict.push(entry);
            }
            let indices = decode_i64_stream(buf, pos, count)?;
            let mut out = Vec::with_capacity(count);
            for idx in indices {
                let u = usize::try_from(idx).map_err(|_| {
                    Error::Corruption(format!("Bytes dict index out of bounds: {}", idx))
                })?;
                let item = dict.get(u).ok_or_else(|| {
                    Error::Corruption(format!("Bytes dict index out of bounds: {}", idx))
                })?;
                out.push(item.clone());
            }
            Ok(out)
        }
        2 => {
            let lengths = decode_i64_stream(buf, pos, count)?;
            let mut out = Vec::with_capacity(count);
            for l in lengths {
                let len = usize::try_from(l)
                    .map_err(|_| Error::Corruption(format!("Negative bytes length: {}", l)))?;
                let bytes = read_slice(buf, pos, len)?;
                out.push(bytes.to_vec());
            }
            Ok(out)
        }
        _ => Err(Error::Corruption(format!(
            "Unknown bytes codec tag: {}",
            tag
        ))),
    }
}

// ============================================================================
// Unified Column Encoder / Decoder
// ============================================================================

pub fn encode_column_refs(col_type: ColumnType, values: &[&Value], out: &mut Vec<u8>) -> Result<()> {
    if !encode_validity(values.iter().map(|v| !v.is_null()), out) {
        return Ok(());
    }

    match col_type {
        ColumnType::Integer => {
            let mut ints = Vec::with_capacity(values.len());
            for v in values {
                match v {
                    Value::Null => {}
                    Value::Integer(i) => ints.push(*i),
                    other => {
                        return Err(Error::InvalidData(format!(
                            "Expected Integer, found {:?}",
                            other
                        )))
                    }
                }
            }
            encode_i64_stream(&ints, out);
        }
        ColumnType::Real => {
            let mut reals = Vec::with_capacity(values.len());
            for v in values {
                match v {
                    Value::Null => {}
                    Value::Real(r) => reals.push(*r),
                    Value::Integer(i) => reals.push(*i as f64),
                    other => {
                        return Err(Error::InvalidData(format!(
                            "Expected Real, found {:?}",
                            other
                        )))
                    }
                }
            }
            encode_f64_stream(&reals, out);
        }
        ColumnType::Text => {
            let mut slices: Vec<&[u8]> = Vec::with_capacity(values.len());
            for v in values {
                match v {
                    Value::Null => {}
                    Value::Text(s) => slices.push(s.as_bytes()),
                    other => {
                        return Err(Error::InvalidData(format!(
                            "Expected Text, found {:?}",
                            other
                        )))
                    }
                }
            }
            encode_bytes_stream(&slices, out);
        }
        ColumnType::Blob => {
            let mut slices: Vec<&[u8]> = Vec::with_capacity(values.len());
            for v in values {
                match v {
                    Value::Null => {}
                    Value::Blob(b) => slices.push(b.as_slice()),
                    other => {
                        return Err(Error::InvalidData(format!(
                            "Expected Blob, found {:?}",
                            other
                        )))
                    }
                }
            }
            encode_bytes_stream(&slices, out);
        }
    }
    Ok(())
}

pub fn encode_column(col_type: ColumnType, values: &[Value], out: &mut Vec<u8>) -> Result<()> {
    if !encode_validity(values.iter().map(|v| !v.is_null()), out) {
        return Ok(());
    }

    match col_type {
        ColumnType::Integer => {
            let mut ints = Vec::with_capacity(values.len());
            for v in values {
                match v {
                    Value::Null => {}
                    Value::Integer(i) => ints.push(*i),
                    other => {
                        return Err(Error::InvalidData(format!(
                            "Expected Integer, found {:?}",
                            other
                        )))
                    }
                }
            }
            encode_i64_stream(&ints, out);
        }
        ColumnType::Real => {
            let mut reals = Vec::with_capacity(values.len());
            for v in values {
                match v {
                    Value::Null => {}
                    Value::Real(r) => reals.push(*r),
                    Value::Integer(i) => reals.push(*i as f64),
                    other => {
                        return Err(Error::InvalidData(format!(
                            "Expected Real, found {:?}",
                            other
                        )))
                    }
                }
            }
            encode_f64_stream(&reals, out);
        }
        ColumnType::Text => {
            let mut slices: Vec<&[u8]> = Vec::with_capacity(values.len());
            for v in values {
                match v {
                    Value::Null => {}
                    Value::Text(s) => slices.push(s.as_bytes()),
                    other => {
                        return Err(Error::InvalidData(format!(
                            "Expected Text, found {:?}",
                            other
                        )))
                    }
                }
            }
            encode_bytes_stream(&slices, out);
        }
        ColumnType::Blob => {
            let mut slices: Vec<&[u8]> = Vec::with_capacity(values.len());
            for v in values {
                match v {
                    Value::Null => {}
                    Value::Blob(b) => slices.push(b.as_slice()),
                    other => {
                        return Err(Error::InvalidData(format!(
                            "Expected Blob, found {:?}",
                            other
                        )))
                    }
                }
            }
            encode_bytes_stream(&slices, out);
        }
    }
    Ok(())
}

pub fn decode_column(
    col_type: ColumnType,
    buf: &[u8],
    pos: &mut usize,
    row_count: usize,
) -> Result<Vec<Value>> {
    let (valid, non_null) = decode_validity(buf, pos, row_count)?;
    if non_null == 0 {
        return Ok(vec![Value::Null; row_count]);
    }

    let mut result = Vec::with_capacity(row_count);
    match col_type {
        ColumnType::Integer => {
            let ints = decode_i64_stream(buf, pos, non_null)?;
            let mut it = ints.into_iter();
            for is_valid in valid {
                if is_valid {
                    result.push(Value::Integer(it.next().unwrap()));
                } else {
                    result.push(Value::Null);
                }
            }
        }
        ColumnType::Real => {
            let reals = decode_f64_stream(buf, pos, non_null, &NO_BUFFERS)?;
            let mut it = reals.into_iter();
            for is_valid in valid {
                if is_valid {
                    result.push(Value::Real(it.next().unwrap()));
                } else {
                    result.push(Value::Null);
                }
            }
        }
        ColumnType::Text => {
            let items = decode_bytes_stream(buf, pos, non_null)?;
            let mut it = items.into_iter();
            for is_valid in valid {
                if is_valid {
                    let b = it.next().unwrap();
                    let s = String::from_utf8(b)
                        .map_err(|e| Error::Corruption(format!("Invalid UTF-8 in text col: {}", e)))?;
                    result.push(Value::Text(s));
                } else {
                    result.push(Value::Null);
                }
            }
        }
        ColumnType::Blob => {
            let items = decode_bytes_stream(buf, pos, non_null)?;
            let mut it = items.into_iter();
            for is_valid in valid {
                if is_valid {
                    result.push(Value::Blob(it.next().unwrap()));
                } else {
                    result.push(Value::Null);
                }
            }
        }
    }
    Ok(result)
}

/// Name of an integer stream codec tag, as `decode_i64_stream` reads it.
pub(crate) fn int_codec_name(tag: u8) -> Result<&'static str> {
    const NAMES: [&str; 7] = [
        "constant",
        "for_bitpack",
        "delta_bitpack",
        "delta_varint",
        "rle",
        "dictionary",
        "raw",
    ];
    codec_name(&NAMES, tag)
}

fn codec_name(names: &[&'static str], tag: u8) -> Result<&'static str> {
    names
        .get(tag as usize)
        .copied()
        .ok_or_else(|| Error::Corruption(format!("Unknown codec tag: {}", tag)))
}

/// Codec tag and name of a decompressed column chunk. A chunk with only NULLs has no codec tag.
pub(crate) fn column_codec(
    col_type: ColumnType,
    raw: &[u8],
    row_count: usize,
) -> Result<(Option<u8>, &'static str)> {
    let mut pos = 0usize;
    let (_, non_null) = decode_validity(raw, &mut pos, row_count)?;
    if non_null == 0 {
        return Ok((None, "all_null"));
    }
    let tag = read_u8(raw, &mut pos)?;
    let name = match col_type {
        ColumnType::Integer => int_codec_name(tag)?,
        ColumnType::Real => {
            codec_name(&["constant", "scaled_decimal", "byte_shuffle", "raw"], tag)?
        }
        ColumnType::Text | ColumnType::Blob => {
            codec_name(&["constant", "dictionary_front_coded", "raw_split"], tag)?
        }
    };
    Ok((Some(tag), name))
}

/// Puts the values at the rows that have one, and zeros at the others.
fn spread<T: Reuse + Default>(values: Vec<T>, valid: &[bool], buffers: &Buffers) -> Vec<T> {
    let mut next = values.iter();
    let out = buffers.collect(valid.iter().map(|&ok| if ok { *next.next().unwrap() } else { T::default() }));
    buffers.give(values);
    out
}

/// Fast zero-boxing typed columnar decoder directly into `ColumnVector`!
/// - Preserves dictionary encoding (`ColumnVector::DictText`) with ZERO per-row String cloning!
/// - Decodes `Int64` and `Float64` directly into tight contiguous Vecs without `Value` boxing!
pub fn decode_column_vector(
    col_type: ColumnType,
    buf: &[u8],
    pos: &mut usize,
    row_count: usize,
) -> Result<ColumnVector> {
    decode_column_with(col_type, buf, pos, row_count, &NO_BUFFERS)
}

/// `decode_column_vector` with buffers of earlier columns.
pub(crate) fn decode_column_with(
    col_type: ColumnType,
    buf: &[u8],
    pos: &mut usize,
    row_count: usize,
    buffers: &Buffers,
) -> Result<ColumnVector> {
    let mode = read_u8(buf, pos)?;
    let (valid_opt, non_null): (Option<Vec<bool>>, usize) = match mode {
        0 => (None, row_count),
        1 => (Some(vec![false; row_count]), 0),
        2 => {
            let byte_len = (row_count + 7) / 8;
            let bytes = read_slice(buf, pos, byte_len)?;
            let mut bm = Vec::with_capacity(row_count);
            let mut nn = 0usize;
            for i in 0..row_count {
                let ok = (bytes[i >> 3] & (1 << (i & 7))) != 0;
                if ok {
                    nn += 1;
                }
                bm.push(ok);
            }
            (Some(bm), nn)
        }
        _ => return Err(Error::Corruption(format!("Invalid validity mode: {}", mode))),
    };

    if non_null == 0 {
        return Ok(match col_type {
            ColumnType::Integer => ColumnVector::Int64 {
                data: vec![0; row_count],
                valid: Some(vec![false; row_count]),
            },
            ColumnType::Real => ColumnVector::Float64 {
                data: vec![0.0; row_count],
                valid: Some(vec![false; row_count]),
            },
            ColumnType::Text => ColumnVector::DictText {
                dict: TextBuffer::empty(),
                codes: vec![0; row_count],
                valid: Some(vec![false; row_count]),
            },
            ColumnType::Blob => ColumnVector::Blob {
                data: vec![Vec::new(); row_count],
                valid: Some(vec![false; row_count]),
            },
        });
    }

    match col_type {
        ColumnType::Integer => {
            let ints = decode_ints(buf, pos, non_null, buffers, false, |v| v)?;
            if valid_opt.is_none() {
                Ok(ColumnVector::Int64 {
                    data: ints,
                    valid: None,
                })
            } else {
                let bm = valid_opt.unwrap();
                let data = spread(ints, &bm, buffers);
                Ok(ColumnVector::Int64 {
                    data,
                    valid: Some(bm),
                })
            }
        }
        ColumnType::Real => {
            let reals = decode_f64_stream(buf, pos, non_null, buffers)?;
            if valid_opt.is_none() {
                Ok(ColumnVector::Float64 {
                    data: reals,
                    valid: None,
                })
            } else {
                let bm = valid_opt.unwrap();
                let data = spread(reals, &bm, buffers);
                Ok(ColumnVector::Float64 {
                    data,
                    valid: Some(bm),
                })
            }
        }
        ColumnType::Text => {
            let tag = read_u8(buf, pos)?;
            match tag {
                0 => {
                    // Constant -> 1-entry DictText (ZERO per-row String allocations!)
                    let len = read_uvarint(buf, pos)? as usize;
                    let bytes = read_slice(buf, pos, len)?;
                    let s = String::from_utf8(bytes.to_vec())
                        .map_err(|e| Error::Corruption(format!("Invalid UTF-8: {}", e)))?;
                    Ok(ColumnVector::DictText {
                        dict: TextBuffer::from_single(s),
                        codes: vec![0u32; row_count],
                        valid: valid_opt,
                    })
                }
                1 => {
                    // DictionaryFrontCoded -> contiguous TextBuffer DictText (2 allocations total!)
                    let dict_len = usize::try_from(read_uvarint(buf, pos)?)
                        .map_err(|_| Error::Corruption("Text dict length overflow".into()))?;
                    let rem = buf.len().saturating_sub(*pos);
                    if dict_len > rem {
                        return Err(Error::Corruption(
                            "Text dictionary length exceeds remaining bytes".into(),
                        ));
                    }
                    let mut dict_bytes: Vec<u8> = Vec::with_capacity(dict_len.saturating_mul(8));
                    let mut offsets: Vec<usize> = Vec::with_capacity(dict_len + 1);
                    offsets.push(0);
                    let mut prev_start = 0usize;
                    let mut prev_len = 0usize;
                    for _ in 0..dict_len {
                        let pfx = usize::try_from(read_uvarint(buf, pos)?)
                            .map_err(|_| Error::Corruption("Front-coded prefix overflow".into()))?;
                        let sfx_len = usize::try_from(read_uvarint(buf, pos)?)
                            .map_err(|_| Error::Corruption("Front-coded suffix overflow".into()))?;
                        let sfx = read_slice(buf, pos, sfx_len)?;
                        if pfx > prev_len {
                            return Err(Error::Corruption(
                                "Front-coded prefix exceeds prev len".into(),
                            ));
                        }
                        let total_len = pfx.checked_add(sfx_len).ok_or_else(|| {
                            Error::Corruption("Front-coded entry length overflow".into())
                        })?;
                        let entry_start = dict_bytes.len();
                        dict_bytes.extend_from_within(prev_start..prev_start + pfx);
                        dict_bytes.extend_from_slice(sfx);
                        offsets.push(dict_bytes.len());
                        prev_start = entry_start;
                        prev_len = total_len;
                    }
                    let dict_str = String::from_utf8(dict_bytes)
                        .map_err(|e| Error::Corruption(format!("Invalid UTF-8: {}", e)))?;
                    for &off in &offsets {
                        if !dict_str.is_char_boundary(off) {
                            return Err(Error::Corruption(
                                "Invalid UTF-8 boundary in front-coded dictionary".into(),
                            ));
                        }
                    }
                    let dict = TextBuffer::from_raw_parts(dict_str, offsets);
                    let code = |v| u32::try_from(v).unwrap_or(u32::MAX);
                    let mut codes = decode_ints(buf, pos, non_null, buffers, false, code)?;
                    // The largest code alone decides. A loop that stops at the first wrong one took up
                    // to twice as long if it crossed a cache line (#269).
                    if codes.iter().fold(0, |max: u32, &code| max.max(code)) as usize >= dict_len {
                        return Err(Error::Corruption("Dict idx out of bounds".into()));
                    }
                    if let Some(bm) = &valid_opt {
                        codes = spread(codes, bm, buffers);
                    }
                    Ok(ColumnVector::DictText {
                        dict,
                        codes,
                        valid: valid_opt,
                    })
                }
                2 => {
                    // RawSplit -> contiguous TextBuffer (2 allocations total!)
                    let lengths = decode_i64_stream(buf, pos, non_null)?;
                    let mut total_bytes = 0usize;
                    for &raw_len in &lengths {
                        let len = usize::try_from(raw_len).map_err(|_| {
                            Error::Corruption(format!("Negative text length: {}", raw_len))
                        })?;
                        total_bytes = total_bytes.checked_add(len).ok_or_else(|| {
                            Error::Corruption("RawSplit total text length overflow".into())
                        })?;
                    }
                    let payload = read_slice(buf, pos, total_bytes)?;
                    let mut offsets = Vec::with_capacity(row_count + 1);
                    offsets.push(0);
                    let mut cur = 0usize;
                    if let Some(ref bm) = valid_opt {
                        let mut it = lengths.into_iter();
                        for &is_valid in bm {
                            if is_valid {
                                cur += it.next().unwrap() as usize;
                            }
                            offsets.push(cur);
                        }
                    } else {
                        for raw_len in lengths {
                            cur += raw_len as usize;
                            offsets.push(cur);
                        }
                    }
                    let data_str = std::str::from_utf8(payload)
                        .map_err(|e| Error::Corruption(format!("Invalid UTF-8: {}", e)))?;
                    for &off in &offsets {
                        if !data_str.is_char_boundary(off) {
                            return Err(Error::Corruption(
                                "Invalid UTF-8 boundary in RawSplit text column".into(),
                            ));
                        }
                    }
                    Ok(ColumnVector::Text {
                        data: TextBuffer::from_raw_parts(data_str.to_owned(), offsets),
                        valid: valid_opt,
                    })
                }
                _ => Err(Error::Corruption(format!(
                    "Unknown bytes codec tag: {}",
                    tag
                ))),
            }
        }
        ColumnType::Blob => {
            let items = decode_bytes_stream(buf, pos, non_null)?;
            if valid_opt.is_none() {
                Ok(ColumnVector::Blob {
                    data: items,
                    valid: None,
                })
            } else {
                let bm = valid_opt.unwrap();
                let mut data = Vec::with_capacity(row_count);
                let mut it = items.into_iter();
                for i in 0..row_count {
                    if bm[i] {
                        data.push(it.next().unwrap());
                    } else {
                        data.push(Vec::new());
                    }
                }
                Ok(ColumnVector::Blob {
                    data,
                    valid: Some(bm),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::splitmix64;

    #[test]
    fn rounding_matches_the_library() {
        let half = |i: i64| i as f64 + 0.5;
        let mut values = vec![0.0, 0.49999999999999994, 1e300, f64::MAX, f64::INFINITY, 5e-324];
        for i in [0, 1, 2, 3, 1 << 31, (1 << 51) - 1, (1 << 52) - 2, (1 << 52) - 1, 1 << 52, (1 << 53) - 1] {
            values.extend([half(i), half(i).next_down(), half(i).next_up(), i as f64]);
        }
        values.extend((0..10_000).map(|i| (splitmix64(i) >> 20) as f64 / 1000.0));
        for v in values {
            assert_eq!(round_half_away(v), v.round(), "{v:?}");
            assert_eq!(round_half_away(-v), (-v).round(), "-{v:?}");
        }
    }

    /// The bytes of a dictionary depend on the order of its values, which is that of the first rows.
    #[test]
    fn an_integer_dictionary_keeps_the_order_of_the_rows() {
        let vals: Vec<i64> = (0..4000).map(|i| splitmix64(i) as i64 % 150 / 2 * 1_000_002 + (i % 2) as i64).collect();
        let mut dict: Vec<i64> = Vec::new();
        let ids: Vec<u64> = vals
            .iter()
            .map(|v| dict.iter().position(|d| d == v).unwrap_or_else(|| { dict.push(*v); dict.len() - 1 }) as u64)
            .collect();
        let mut want = vec![IntCodec::Dictionary as u8];
        write_uvarint(dict.len() as u64, &mut want);
        dict.iter().for_each(|&d| write_zigzag_varint(d, &mut want));
        want.push(9);
        bitpack_encode(&ids, 9, &mut want);
        let mut got = Vec::new();
        assert_eq!(encode_i64_stream(&vals, &mut got), IntCodec::Dictionary);
        assert!(got == want);
    }

    /// Writes every stream in full and keeps the shortest, like the encoder did up to v0.6.0-alpha.5.
    fn shortest_of_all(vals: &[i64]) -> Vec<u8> {
        let pack = |head: Vec<u8>, values: &[u64]| {
            let bits = bits_needed(*values.iter().max().unwrap());
            let mut out = [head, vec![bits]].concat();
            let at = out.len();
            out.resize(at + (values.len() * bits as usize).div_ceil(8), 0);
            for i in 0..values.len() * bits as usize {
                out[at + i / 8] |= ((values[i / bits as usize] >> (i % bits as usize) & 1) as u8) << (i % 8);
            }
            out
        };
        let varints = |values: &[i64]| {
            let mut out = Vec::new();
            values.iter().for_each(|&v| write_zigzag_varint(v, &mut out));
            out
        };
        let counted = |count: usize, rest: Vec<u8>| {
            let mut out = Vec::new();
            write_uvarint(count as u64, &mut out);
            [out, rest].concat()
        };
        let n = vals.len();
        if n > 0 && vals.iter().all(|v| *v == vals[0]) {
            return [vec![0], varints(&vals[..1])].concat();
        }
        let mut best = (6, vals.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>());
        if n == 0 {
            return vec![6];
        }
        let min = *vals.iter().min().unwrap();
        let deltas: Vec<i64> = vals.windows(2).map(|w| w[1].wrapping_sub(w[0])).collect();
        let zigzags: Vec<u64> = deltas.iter().map(|&d| zigzag_encode(d)).collect();
        let offsets: Vec<u64> = vals.iter().map(|v| v.wrapping_sub(min) as u64).collect();
        for (tag, first, values) in [(1, min, &offsets), (2, vals[0], &zigzags)] {
            let packed = pack(varints(&[first]), values);
            if 12 + packed.len() - 1 - varints(&[first]).len() < best.1.len() {
                best = (tag, packed);
            }
        }
        let chunks: Vec<&[i64]> = vals.chunk_by(|a, b| a == b).collect();
        let mut runs = Vec::new();
        for chunk in &chunks {
            write_zigzag_varint(chunk[0], &mut runs);
            write_uvarint(chunk.len() as u64, &mut runs);
        }
        let varint = [varints(&vals[..1]), varints(&deltas)].concat();
        if varint.len() < best.1.len() {
            best = (3, varint);
        }
        let runs = counted(chunks.len(), runs);
        if chunks.len() < n / 2 && runs.len() < best.1.len() {
            best = (4, runs);
        }
        let mut dict: Vec<i64> = Vec::new();
        let mut entry = HashMap::new();
        let ids: Vec<u64> = vals.iter().map(|&v| *entry.entry(v).or_insert_with(|| { dict.push(v); dict.len() as u64 - 1 })).collect();
        if n >= 8 && best.1.len() > n / 4 + 8 && dict.len() <= (n / 2).min(8192) {
            let packed = pack(counted(dict.len(), varints(&dict)), &ids);
            if packed.len() < best.1.len() {
                best = (5, packed);
            }
        }
        [vec![best.0], best.1].concat()
    }

    #[test]
    fn the_encoder_writes_the_shortest_stream() {
        let mut seen = [0; 7];
        for seed in 0..if cfg!(debug_assertions) { 6000u64 } else { 40_000 } {
            let random = |i: usize| splitmix64(seed << 20 | i as u64);
            let pick = |i: usize, of: &[u64]| of[(random(1 << 19 | i) % of.len() as u64) as usize];
            let n = pick(0, &[0, 1, 2, 3, 7, 8, 9, 40, 63, 64, 65, 300, 1000]) as usize;
            let n = if seed % 500 == 0 { 20_000 } else { n };
            let base = pick(1, &[0, 100, 1 << 62, i64::MIN as u64, i64::MAX as u64, (-60i64) as u64]);
            let bits = random(1 << 18) % 65;
            let (run, spread) = (pick(2, &[1, 1, 2, 3, 20]) as usize, pick(3, &[1, 1, 1_000_003, 1 << 40]));
            let (step, rare) = (pick(4, &[0, 0, 1, 1000]), pick(5, &[0, 0, 50]));
            let value = |i: usize| {
                let noise = if bits == 0 { 0 } else { random(i / run) >> (64 - bits) };
                let far = if rare > 0 && random(i) % rare == 0 { random(i + n) } else { 0 };
                base.wrapping_add(noise.wrapping_mul(spread)).wrapping_add((i / run) as u64 * step).wrapping_add(far) as i64
            };
            let vals: Vec<i64> = (0..n).map(value).collect();
            let mut out = vec![9];
            let codec = encode_i64_stream(&vals, &mut out);
            assert!(out[1..] == shortest_of_all(&vals), "seed {seed}, {n} rows, {codec:?}");
            assert_eq!(decode_i64_stream(&out, &mut 1, n).unwrap(), vals);
            seen[codec as usize] += 1;
        }
        assert!(seen.iter().all(|&count| count > 20), "{seen:?}");
    }

    #[test]
    fn the_codec_of_a_real_column_shows_a_fraction() {
        let whole: Vec<f64> = (0..100).map(|i| (i % 7) as f64).collect();
        let with = |v: f64| [&whole[..], &[v]].concat();
        let cases = [
            (whole.clone(), false),
            (vec![3.0; 100], false),
            (with(-5e6), false),
            (with(2.5), true),
            (with(0.000_001), true),
            (with(1.0 / 3.0), true),
            (with(f64::NAN), true),
        ];
        for (reals, want) in cases {
            for every in [usize::MAX, 9, 2] {
                // The first value is a NULL too, unless there are none.
                let value = |(i, &v): (usize, &f64)| if every < 100 && i % every == 0 && i < 100 { Value::Null } else { Value::Real(v) };
                let values: Vec<Value> = reals.iter().enumerate().map(value).collect();
                let mut buf = Vec::new();
                encode_column(ColumnType::Real, &values, &mut buf).unwrap();
                assert_eq!(has_fraction(&buf, values.len()), want, "{:?}, NULL every {every}", reals.last());
                for end in 0..buf.len().min(40) {
                    has_fraction(&buf[..end], values.len());
                }
            }
        }
        let mut nulls = Vec::new();
        encode_column(ColumnType::Real, &vec![Value::Null; 20], &mut nulls).unwrap();
        assert!(!has_fraction(&nulls, 20));
    }

    /// A scaled stream maps its integers while it reads them. It must give the bits that a division
    /// of the decoded integers gives, end at the same byte and fail in the same cases.
    #[test]
    fn scaled_decimals_match_divided_integers() {
        let packed = |tag: u8, head: &[i64], width: u8, count: usize, limit: u64| {
            let mut out = vec![tag];
            if tag == IntCodec::Dictionary as u8 {
                write_uvarint(head.len() as u64, &mut out);
            }
            head.iter().for_each(|&v| write_zigzag_varint(v, &mut out));
            out.push(width);
            let mask = if width == 64 { u64::MAX } else { (1 << width) - 1 };
            let offsets: Vec<u64> =
                (0..count as u64).map(|i| (i.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29) & mask) % limit).collect();
            bitpack_encode(&offsets, width, &mut out);
            out
        };
        let mut streams = Vec::new();
        for count in [1, 7, 1023, 1024, 3000] {
            for width in 0..=64 {
                for min in [0, -7, i64::MIN, i64::MAX] {
                    streams.push((packed(1, &[min], width, count, u64::MAX), count, true));
                }
            }
            for width in 1..=12 {
                let dict: Vec<i64> = (0..1i64 << (width - 1)).map(|v| v * 7919 - 1000).collect();
                streams.push((packed(5, &dict, width, count, dict.len() as u64), count, true));
                // The last entry is missing.
                let short = &dict[..dict.len() - 1];
                streams.push((packed(5, short, width, count, dict.len() as u64), count, false));
            }
            for vals in [vec![5; count], (0..count as i64).collect(), (0..count as i64).map(|v| v / 40).collect()] {
                let mut out = Vec::new();
                encode_i64_stream(&vals, &mut out);
                streams.push((out, count, true));
            }
        }
        let mut failed = 0;
        for (ints, count, valid) in streams {
            for pow in [0u8, 2, 18] {
                let mut scaled = vec![RealCodec::ScaledDecimal as u8, pow];
                scaled.extend_from_slice(&ints);
                scaled.push(0xff);
                for end in [scaled.len(), scaled.len() - 2] {
                    let (mut at, mut int_at) = (0, 2);
                    let found = decode_f64_stream(&scaled[..end], &mut at, count, &NO_BUFFERS);
                    match decode_i64_stream(&scaled[..end], &mut int_at, count) {
                        Ok(ints) => {
                            let bits = |v: &f64| v.to_bits();
                            let expected: Vec<u64> = ints.iter().map(|&v| (v as f64 / 10f64.powi(pow as i32)).to_bits()).collect();
                            assert_eq!(found.unwrap().iter().map(bits).collect::<Vec<_>>(), expected);
                            assert_eq!(at, int_at);
                        }
                        Err(e) => {
                            assert!(!valid || end < scaled.len(), "{e}");
                            assert_eq!(found.unwrap_err().to_string(), e.to_string());
                            failed += 1;
                        }
                    }
                }
            }
        }
        assert!(failed > 1000, "{failed}");
    }

    /// Differences of 1 to 10 bytes in any order, streams that end too early and damaged bytes.
    #[test]
    fn differences_of_any_length_keep_their_values() {
        let mut seed = 7u64;
        let mut random = |below: u64| {
            seed = splitmix64(seed);
            seed % below
        };
        let reference = |buf: &[u8], pos: &mut usize, count: usize| -> Result<Vec<i64>> {
            let mut values = vec![read_zigzag_varint(buf, pos)?];
            while values.len() < count {
                values.push(values[values.len() - 1].wrapping_add(read_zigzag_varint(buf, pos)?));
            }
            Ok(values)
        };
        let mut failed = 0;
        for case in 0..3000 {
            let count = 1 + random(if case % 10 == 0 { 700 } else { 30 }) as usize;
            // From no longer values to only longer ones.
            let long = [0, 1, 10, 50, 100][case % 5];
            let mut stream = vec![IntCodec::DeltaVarint as u8];
            for _ in 0..count {
                let bytes = if random(100) < long { 1 + random(10) } else { 1 + random(2) };
                let bits = (7 * bytes).min(64) as u32;
                write_uvarint(splitmix64(random(u64::MAX)) >> (64 - bits), &mut stream);
            }
            let end = stream.len();
            stream.extend((0..random(12)).map(|i| 0x80 | i as u8));
            let whole = stream.len();
            for (cut, damage) in [(whole, 0), (end, 0), (end - 1, 0), (end - random(end as u64 - 1) as usize, 0), (end, 1), (end, 255)] {
                if damage > 0 {
                    stream[1 + random(end as u64 - 1) as usize] ^= 1 + random(damage) as u8;
                }
                let (mut at, mut want_at) = (0, 1);
                match (decode_i64_stream(&stream[..cut], &mut at, count), reference(&stream[..cut], &mut want_at, count)) {
                    (Ok(found), Ok(want)) => assert_eq!((found, at), (want, want_at)),
                    (Err(found), Err(want)) => {
                        assert_eq!(found.to_string(), want.to_string());
                        failed += 1;
                    }
                    (found, want) => panic!("{found:?} {want:?}"),
                }
            }
        }
        assert!(failed > 1000, "{failed}");
    }

    #[test]
    fn differences_with_nulls_and_extreme_values_round_trip() {
        for (every, null) in [(0, 0), (0, 3), (50, 0), (50, 3), (17, 1000), (9, 2)] {
            for rows in [2, 9, 10, 700, 5000] {
                let value = |i: i64| match i {
                    _ if null > 0 && i % null == 1 => Value::Null,
                    _ if every > 0 && i % every == 5 => Value::Integer(if i % 2 == 0 { i64::MIN } else { i64::MAX }),
                    _ => Value::Integer(i64::MAX / 2 + i * 7919 % 100 + i * 31 % 13 / 12 * 2000),
                };
                let values: Vec<Value> = (0..rows).map(value).collect();
                let mut buf = Vec::new();
                encode_column(ColumnType::Integer, &values, &mut buf).unwrap();
                // The encoder may choose another codec, so write the one of this test.
                let ints: Vec<i64> = values.iter().filter_map(|v| if let Value::Integer(v) = v { Some(*v) } else { None }).collect();
                buf.truncate(if null > 0 { 1 + (rows as usize).div_ceil(8) } else { 1 });
                buf.push(IntCodec::DeltaVarint as u8);
                let mut last = 0i64;
                for v in ints {
                    write_zigzag_varint(v.wrapping_sub(last), &mut buf);
                    last = v;
                }
                let mut pos = 0;
                let column = decode_column_vector(ColumnType::Integer, &buf, &mut pos, rows as usize).unwrap();
                let found: Vec<Value> = (0..rows as usize).map(|row| column.get_value(row)).collect();
                assert!(found.iter().zip(&values).all(|(a, b)| a.exact_eq(b)) && pos == buf.len(), "every {every} null {null} rows {rows}");
                assert!(decode_column_vector(ColumnType::Integer, &buf[..buf.len() - 1], &mut 0, rows as usize).is_err());
            }
        }
    }

    #[test]
    fn packed_integers_keep_their_values() {
        for width in 0..=64u32 {
            let mask = if width == 64 { u64::MAX } else { (1 << width) - 1 };
            let offsets: Vec<u64> = (0..1500u64).map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15) & mask).collect();
            let mut stream = vec![IntCodec::ForBitpack as u8];
            write_zigzag_varint(-3, &mut stream);
            stream.push(width as u8);
            bitpack_encode(&offsets, width as u8, &mut stream);
            let expected: Vec<i64> = offsets.iter().map(|&o| (o as i64).wrapping_sub(3)).collect();
            assert_eq!(decode_i64_stream(&stream, &mut 0, 1500).unwrap(), expected, "width {width}");
        }
        let n = 0..1500i64;
        let columns: [Vec<i64>; 7] = [
            vec![-9; 1500],
            n.clone().map(|i| i * 7919 % 1000).collect(),
            n.clone().map(|i| i * 3 + i % 2).collect(),
            n.clone().map(|i| if i % 97 == 0 { i << 40 } else { i }).collect(),
            n.clone().map(|i| i / 300 * 1_000_003).collect(),
            n.clone().map(|i| (i * 7919 % 5) << 50).collect(),
            n.map(|i| (i * i).wrapping_mul(0x1e37_79b9_7f4a_7c15)).collect(),
        ];
        let codecs = columns.map(|vals| {
            let mut stream = Vec::new();
            let codec = encode_i64_stream(&vals, &mut stream);
            assert_eq!(decode_i64_stream(&stream, &mut 0, vals.len()).unwrap(), vals, "{codec:?}");
            codec as u8
        });
        assert_eq!(codecs, [0, 1, 2, 3, 4, 5, 6]);
        // Index 2 of a dictionary with two entries.
        let mut stream = vec![IntCodec::Dictionary as u8];
        write_uvarint(2, &mut stream);
        write_zigzag_varint(10, &mut stream);
        write_zigzag_varint(-20, &mut stream);
        stream.push(2);
        let packed = stream.len();
        bitpack_encode(&[0, 1, 1, 0], 2, &mut stream);
        assert_eq!(decode_i64_stream(&stream, &mut 0, 4).unwrap(), [10, -20, -20, 10]);
        stream.truncate(packed);
        bitpack_encode(&[0, 2, 3, 1], 2, &mut stream);
        let error = decode_i64_stream(&stream, &mut 0, 4).unwrap_err().to_string();
        assert!(error.contains("out of bounds: 2"), "{error}");
        assert!(decode_i64_stream(&[IntCodec::Dictionary as u8, 0, 1, 0], &mut 0, 4).is_err());
    }

    /// Columns that take over the buffers of others have the same values, and zeros in NULL slots.
    #[test]
    fn reused_buffers_do_not_change_a_column() {
        let buffers = Buffers::new(1 << 20);
        let n = 5000usize;
        let value: [(ColumnType, fn(usize) -> Value); 8] = [
            (ColumnType::Integer, |i| Value::Integer(i as i64 * 7919 % 1000 + 5)),
            (ColumnType::Integer, |_| Value::Integer(9)),
            (ColumnType::Integer, |i| Value::Integer(i as i64 * 3 + i as i64 % 2)),
            (ColumnType::Integer, |i| Value::Integer((i as i64).wrapping_mul(0x1e37_79b9_7f4a_7c15))),
            (ColumnType::Real, |i| Value::Real((i * 7919 % 1000) as f64 / 100.0)),
            (ColumnType::Real, |i| Value::Real(if i % 9 == 0 { f64::NAN } else { -1.0 / i as f64 })),
            (ColumnType::Real, |_| Value::Real(-0.0)),
            (ColumnType::Text, |i| Value::Text(format!("t{}", i * i % 7))),
        ];
        let null: [fn(usize) -> bool; 5] =
            [|_| false, |i| i % 3 == 1, |i| i < 4990, |i| i > 0, |_| true];
        for round in 0..3 {
            for (k, (col_type, value)) in value.into_iter().enumerate() {
                for (m, null) in null.into_iter().enumerate() {
                    let len = if (k + m + round) % 4 == 0 { n / 3 } else { n };
                    let values: Vec<Value> = (0..len).map(|i| if null(i) { Value::Null } else { value(i) }).collect();
                    let mut stream = Vec::new();
                    encode_column(col_type, &values, &mut stream).unwrap();
                    let column = decode_column_with(col_type, &stream, &mut 0, len, &buffers).unwrap();
                    for (row, value) in values.iter().enumerate() {
                        assert_eq!(format!("{:?}", column.get_value(row)), format!("{value:?}"), "column {k}, NULLs {m}, row {row}");
                        if matches!(value, Value::Null) {
                            match &column {
                                ColumnVector::Int64 { data, .. } => assert_eq!(data[row], 0),
                                ColumnVector::Float64 { data, .. } => assert_eq!(data[row].to_bits(), 0),
                                ColumnVector::DictText { codes, .. } => assert_eq!(codes[row], 0),
                                _ => {}
                            }
                        }
                    }
                    buffers.give_columns([Some(column)]);
                }
            }
        }

        // Three texts need two bits, so an index of 3 fits and has no text.
        let values: Vec<Value> = (0..n).map(|i| Value::Text(format!("text {}", i * 7919 % 3))).collect();
        let mut stream = Vec::new();
        encode_column(ColumnType::Text, &values, &mut stream).unwrap();
        assert!(matches!(decode_column_vector(ColumnType::Text, &stream, &mut 0, n), Ok(ColumnVector::DictText { .. })));
        *stream.last_mut().unwrap() = 0xff;
        let error = decode_column_with(ColumnType::Text, &stream, &mut 0, n, &buffers).err().expect("a wrong index");
        assert!(error.to_string().contains("Dict idx out of bounds"), "{error}");
    }

    #[test]
    fn a_wrong_dictionary_index_is_an_error_at_every_row() {
        let decode = |codes: &[i64]| {
            // Every row has a value, front-coded dictionary, the three texts "a", "b" and "c".
            let mut stream = vec![0, 1, 3, 0, 1, b'a', 0, 1, b'b', 0, 1, b'c'];
            encode_i64_stream(codes, &mut stream);
            decode_column_vector(ColumnType::Text, &stream, &mut 0, codes.len())
        };
        for len in [1, 2, 7, 8, 9, 15, 16, 17, 31, 32, 33, 50] {
            let right: Vec<i64> = (0..len).map(|i| i * 7 % 3).collect();
            let column = decode(&right).unwrap();
            for (row, &code) in right.iter().enumerate() {
                assert!(matches!(column.get_value(row), Value::Text(t) if t == ["a", "b", "c"][code as usize]), "row {row}");
            }
            for at in 0..right.len() {
                for wrong in [3, 4, u32::MAX as i64, 1 << 32, 1 << 40, i64::MAX, -1, i64::MIN] {
                    let mut codes = right.clone();
                    codes[at] = wrong;
                    let error = decode(&codes).err().expect("a wrong index").to_string();
                    assert!(error.contains("Dict idx out of bounds"), "{wrong} at {at} of {len}: {error}");
                }
            }
        }
    }
}
