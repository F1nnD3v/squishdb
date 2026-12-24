//! Issue #35: checks the word-at-a-time `bitpack_decode` against the bit accumulator it replaced,
//! and keeps the AVX2 prototype that `docs/experiments/35-simd-bitunpack.md` decided not to ship.

use squishdb::encoding::{bitpack_decode, bitpack_encode};
use squishdb::types::{read_slice, Error, Result};

type Decoder = fn(&[u8], &mut usize, usize, u8) -> Result<Vec<u64>>;

/// The decoder released up to 0.5.0-alpha.3.
fn accumulator_decode(buf: &[u8], pos: &mut usize, count: usize, bit_width: u8) -> Result<Vec<u64>> {
    if bit_width > 64 {
        return Err(Error::Corruption(format!("Invalid bitpack width: {}", bit_width)));
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    if bit_width == 0 {
        return Ok(vec![0u64; count]);
    }
    if bit_width == 64 {
        let total_bytes = count
            .checked_mul(8)
            .ok_or_else(|| Error::Corruption("Bitpack 64-bit byte count overflow".into()))?;
        let raw = read_slice(buf, pos, total_bytes)?;
        let mut out = Vec::with_capacity(count);
        for chunk in raw.chunks_exact(8) {
            out.push(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        return Ok(out);
    }
    let bw = bit_width as u32;
    let total_bits = count
        .checked_mul(bit_width as usize)
        .ok_or_else(|| Error::Corruption("Bitpack bit count overflow".into()))?;
    let raw = read_slice(buf, pos, total_bits.div_ceil(8))?;
    let mut out = Vec::with_capacity(count);
    let mut acc: u128 = 0;
    let mut acc_bits: u32 = 0;
    let mut byte_idx = 0usize;
    let mask: u128 = (1u128 << bw) - 1;
    for _ in 0..count {
        while acc_bits < bw && byte_idx < raw.len() {
            acc |= (raw[byte_idx] as u128) << acc_bits;
            acc_bits += 8;
            byte_idx += 1;
        }
        out.push((acc & mask) as u64);
        acc >>= bw;
        acc_bits -= bw;
    }
    Ok(out)
}

/// Runtime dispatch: AVX2 for whole groups of eight values, `bitpack_decode` for everything else.
#[cfg(target_arch = "x86_64")]
fn avx2_decode(buf: &[u8], pos: &mut usize, count: usize, bit_width: u8) -> Result<Vec<u64>> {
    let bw = bit_width as usize;
    if !(1..=57).contains(&bw) || count < 8 || !is_x86_feature_detected!("avx2") {
        return bitpack_decode(buf, pos, count, bit_width);
    }
    let total_bits = count
        .checked_mul(bw)
        .ok_or_else(|| Error::Corruption("Bitpack bit count overflow".into()))?;
    let raw = read_slice(buf, pos, total_bits.div_ceil(8))?;
    let mut out = Vec::with_capacity(count);
    // Eight values fill exactly `bw` bytes. The last load of a group starts at byte `6 * bw / 8`
    // and reads 16 bytes, so a group is safe while that load ends inside `raw`.
    let last_load_end = 6 * bw / 8 + 16;
    let groups = match raw.len().checked_sub(last_load_end) {
        Some(room) => (room / bw + 1).min(count / 8),
        None => 0,
    };
    // SAFETY: AVX2 was detected above. `groups * 8 <= count`, the capacity of `out`, and the last
    // group's final load ends at or before `raw.len()`.
    unsafe {
        unpack_groups_avx2(raw.as_ptr(), groups, bw, out.as_mut_ptr());
        out.set_len(groups * 8);
    }
    let mut tail_pos = groups * bw;
    out.extend(bitpack_decode(raw, &mut tail_pos, count - groups * 8, bit_width)?);
    Ok(out)
}

/// # Safety
/// Needs AVX2 and `1 <= bw <= 57`. `src` must be readable for `(groups - 1) * bw + 6 * bw / 8 + 16`
/// bytes and `dst` writable for `groups * 8` values. All loads and stores are unaligned.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn unpack_groups_avx2(src: *const u8, groups: usize, bw: usize, dst: *mut u64) {
    use std::arch::x86_64::*;
    // Each 128-bit half holds two values. The shuffle moves the eight bytes that contain a value
    // into its lane, then the shift drops the bits in front of it.
    let mut shuffle = [[0u8; 32]; 2];
    let mut shift = [[0u64; 4]; 2];
    for k in 0..8 {
        let from = k * bw / 8 - (k & !1) * bw / 8;
        for b in 0..8 {
            shuffle[k / 4][(k % 4) * 8 + b] = (from + b) as u8;
        }
        shift[k / 4][k % 4] = (k * bw % 8) as u64;
    }
    let mask = _mm256_set1_epi64x(((1u64 << bw) - 1) as i64);
    let shuffle = shuffle.map(|s| _mm256_loadu_si256(s.as_ptr().cast()));
    let shift = shift.map(|s| _mm256_loadu_si256(s.as_ptr().cast()));
    let offsets = [0, 2 * bw / 8, 4 * bw / 8, 6 * bw / 8];
    for g in 0..groups {
        let base = src.add(g * bw);
        for half in 0..2 {
            let lo = _mm_loadu_si128(base.add(offsets[half * 2]).cast());
            let hi = _mm_loadu_si128(base.add(offsets[half * 2 + 1]).cast());
            let bytes = _mm256_shuffle_epi8(_mm256_set_m128i(hi, lo), shuffle[half]);
            let values = _mm256_and_si256(_mm256_srlv_epi64(bytes, shift[half]), mask);
            _mm256_storeu_si256(dst.add(g * 8 + half * 4).cast(), values);
        }
    }
}

fn decoders() -> Vec<(&'static str, Decoder)> {
    vec![
        ("word", bitpack_decode),
        #[cfg(target_arch = "x86_64")]
        ("avx2", avx2_decode),
    ]
}

fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn random_values(state: &mut u64, count: usize, bw: u8) -> Vec<u64> {
    let mask = if bw == 0 { 0 } else { u64::MAX >> (64 - bw) };
    (0..count).map(|_| next(state) & mask).collect()
}

/// Values or error text, and the position afterwards.
fn run(decode: Decoder, buf: &[u8], start: usize, count: usize, bw: u8) -> (std::result::Result<Vec<u64>, String>, usize) {
    let mut pos = start;
    let out = decode(buf, &mut pos, count, bw).map_err(|e| e.to_string());
    (out, pos)
}

#[test]
fn every_width_matches_the_accumulator_decoder() {
    let mut state = 0x9E37_79B9_7F4A_7C15;
    let counts = (0..=70).chain([127, 128, 129, 1000, 4097]);
    for count in counts {
        for bw in 0..=64u8 {
            let start = (next(&mut state) % 33) as usize;
            let vals = random_values(&mut state, count, bw);
            // Random bytes on both sides show a decoder that reads outside its slice.
            let mut buf: Vec<u8> = (0..start).map(|_| next(&mut state) as u8).collect();
            bitpack_encode(&vals, bw, &mut buf);
            let end = buf.len();
            for trailing in [0, 1, 40] {
                buf.truncate(end);
                buf.extend((0..trailing).map(|_| next(&mut state) as u8));
                let expected = run(accumulator_decode, &buf, start, count, bw);
                assert_eq!(expected, (Ok(vals.clone()), end));
                for (name, decode) in decoders() {
                    assert_eq!(run(decode, &buf, start, count, bw), expected, "{name} bw={bw} count={count}");
                }
            }
        }
    }
}

#[test]
fn truncated_streams_and_bad_widths_give_the_same_errors() {
    let mut state = 7;
    for bw in 0..=64u8 {
        for count in [1usize, 7, 8, 9, 33, 100] {
            let vals = random_values(&mut state, count, bw);
            let mut buf = vec![0xAA; 3];
            bitpack_encode(&vals, bw, &mut buf);
            for len in 0..=buf.len() {
                // `start` past the end covers a position that is already out of range.
                let expected = run(accumulator_decode, &buf[..len], 3, count, bw);
                assert_eq!(expected.0.is_err(), len < buf.len() && bw > 0);
                for (name, decode) in decoders() {
                    assert_eq!(run(decode, &buf[..len], 3, count, bw), expected, "{name} bw={bw} count={count} len={len}");
                }
            }
        }
    }
    for (count, bw) in [(0, 65), (5, 65), (5, 255), (usize::MAX, 64), (usize::MAX, 57), (usize::MAX, 63), (usize::MAX / 2, 3)] {
        let expected = run(accumulator_decode, &[1, 2, 3], 1, count, bw);
        assert!(expected.0.is_err());
        for (name, decode) in decoders() {
            assert_eq!(run(decode, &[1, 2, 3], 1, count, bw), expected, "{name} bw={bw} count={count}");
        }
    }
}

/// `cargo test --release --test experiment_35_simd_bitunpack -- --ignored --nocapture`
#[test]
#[ignore = "measurement"]
fn throughput_by_width() {
    use std::time::Instant;
    fn spread(mut v: Vec<f64>) -> String {
        v.sort_by(f64::total_cmp);
        format!("{:.2} ({:.2} to {:.2})", v[v.len() / 2], v[v.len() / 10], v[v.len() * 9 / 10])
    }
    let mut state = 88_172_645_463_325_252;
    for (count, repeats, widths) in [
        (16_384usize, 4usize, (1..=64u8).collect::<Vec<_>>()),
        (8, 4096, vec![3, 10, 14, 32]),
        (64, 1024, vec![3, 10, 14, 32]),
    ] {
        println!("{count} values per call: width, word Mvalues/s, then speed ratios word/accumulator and avx2/word, median (p10 to p90)");
        for bw in widths {
            let mut buf = Vec::new();
            bitpack_encode(&random_values(&mut state, count, bw), bw, &mut buf);
            let time = |decode: Decoder| {
                let t = Instant::now();
                for _ in 0..repeats {
                    std::hint::black_box(decode(&buf, &mut 0, count, bw).unwrap());
                }
                t.elapsed().as_nanos() as f64 / (count * repeats) as f64
            };
            let mut rounds = Vec::new();
            for _ in 0..61 {
                let old = time(accumulator_decode);
                rounds.push((old, decoders().iter().map(|d| time(d.1)).collect::<Vec<_>>()));
            }
            print!("{bw:2} | {}", spread(rounds.iter().map(|r| 1e3 / r.1[0]).collect()));
            print!(" | {}", spread(rounds.iter().map(|r| r.0 / r.1[0]).collect()));
            if decoders().len() > 1 {
                print!(" | {}", spread(rounds.iter().map(|r| r.1[0] / r.1[1]).collect()));
            }
            println!();
        }
    }
}
