//! Experiment for issue #30: Gorilla-style XOR encoding for REAL columns.
//!
//! The prototype lives only in this file. No database file can contain its chunks.
//! Results and the decision are in `docs/experiments/30-xor-floats.md`. Reproduce them with
//! `cargo test --release --test experiment_30_xor_floats -- --ignored --nocapture --test-threads=1`.
//!
//! A prototype chunk is the normal validity prefix, one marker byte and one stream:
//!
//! - `REUSE` and `FRESH`: the first value as 64 bits, then one LSB-first bit record per value.
//!   `0` repeats the previous value. `1` starts a new XOR. In `REUSE` the next bit selects the
//!   previous window (0) or a new one (1). A new window is 5 bits of leading zeros and 6 bits
//!   of length minus 1. The XOR bits inside the window follow. Zero bits pad the last byte.
//! - `SHUFFLE`: the XORs as eight byte lanes, the same layout as the `ByteShuffle` codec.
//!
//! No state crosses a chunk, so every page decodes alone.

use std::hint::black_box;
use std::time::Instant;

use squishdb::encoding::{decode_column, decode_column_vector, encode_column};
use squishdb::pax::{compress_bytes, decompress_bytes_cow, CompressionProfile, DEFAULT_PAGE_ROWS};
use squishdb::types::{ColumnType, Error, Result, Value};
use squishdb::vector::ColumnVector;
use squishdb::{Database, DbOptions};

// Placeholders at the far end of the tag byte. They are not reserved format tags.
const REUSE: u8 = 0xFD;
const FRESH: u8 = 0xFE;
const SHUFFLE: u8 = 0xFF;

const LEAD_BITS: u32 = 5;
const LEN_BITS: u32 = 6;

// ---------------------------------------------------------------------------
// Prototype codec
// ---------------------------------------------------------------------------

/// Where the bits of a bit-packed stream go.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct BitCount {
    first: usize,
    control: usize,
    window: usize,
    xor: usize,
    padding: usize,
}

struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    acc: u128,
    bits: u32,
}

impl BitWriter<'_> {
    /// `value` must fit in `width` bits, and `width` is at most 64.
    fn put(&mut self, value: u64, width: u32) {
        self.acc |= (value as u128) << self.bits;
        self.bits += width;
        if self.bits >= 64 {
            self.out.extend_from_slice(&(self.acc as u64).to_le_bytes());
            self.acc >>= 64;
            self.bits -= 64;
        }
    }

    fn finish(self) -> usize {
        let bytes = self.bits.div_ceil(8);
        self.out.extend_from_slice(&self.acc.to_le_bytes()[..bytes as usize]);
        (bytes * 8 - self.bits) as usize
    }
}

struct BitReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl BitReader<'_> {
    fn get(&mut self, width: u32) -> Result<u64> {
        let end = self.pos + width as usize;
        if end > self.buf.len() * 8 {
            return Err(corrupt("truncated XOR stream"));
        }
        let at = self.pos >> 3;
        let word = match self.buf.get(at..at + 16) {
            Some(b) => u128::from_le_bytes(b.try_into().unwrap()),
            None => {
                let mut b = [0u8; 16];
                b[..self.buf.len() - at].copy_from_slice(&self.buf[at..]);
                u128::from_le_bytes(b)
            }
        };
        let value = (word >> (self.pos & 7)) as u64;
        self.pos = end;
        Ok(if width == 64 { value } else { value & ((1 << width) - 1) })
    }
}

fn corrupt(msg: &str) -> Error {
    Error::Corruption(msg.into())
}

fn encode_xor(vals: &[f64], mode: u8, out: &mut Vec<u8>) -> BitCount {
    let mut n = BitCount { first: 64, ..Default::default() };
    let mut prev = vals[0].to_bits();
    let mut w = BitWriter { out, acc: 0, bits: 0 };
    w.put(prev, 64);
    let mut last: Option<(u32, u32)> = None; // leading and trailing zeros of the window
    for v in &vals[1..] {
        let bits = v.to_bits();
        let xor = bits ^ prev;
        prev = bits;
        if xor == 0 {
            w.put(0, 1);
            n.control += 1;
            continue;
        }
        w.put(1, 1);
        n.control += 1;
        let lead = xor.leading_zeros().min((1 << LEAD_BITS) - 1);
        let trail = xor.trailing_zeros();
        let len = 64 - lead - trail;
        if mode == REUSE {
            n.control += 1;
            if let Some((l, t)) = last {
                let old_len = 64 - l - t;
                if lead >= l && trail >= t && old_len <= LEAD_BITS + LEN_BITS + len {
                    w.put(0, 1);
                    w.put(xor >> t, old_len);
                    n.xor += old_len as usize;
                    continue;
                }
            }
            w.put(1, 1);
            last = Some((lead, trail));
        }
        w.put(lead as u64, LEAD_BITS);
        w.put(len as u64 - 1, LEN_BITS);
        w.put(xor >> trail, len);
        n.window += (LEAD_BITS + LEN_BITS) as usize;
        n.xor += len as usize;
    }
    n.padding = w.finish();
    n
}

/// Decodes a whole stream. Truncated, oversized and malformed streams are errors.
fn decode_xor(buf: &[u8], count: usize, mode: u8) -> Result<Vec<f64>> {
    // Every value after the first takes at least one bit, so this bounds the allocation.
    if count == 0 || buf.len() < 8 || count - 1 > (buf.len() - 8) * 8 {
        return Err(corrupt("XOR value count does not fit the stream"));
    }
    let mut r = BitReader { buf, pos: 0 };
    let mut prev = r.get(64)?;
    let mut out = Vec::with_capacity(count);
    out.push(f64::from_bits(prev));
    let mut last: Option<(u32, u32)> = None; // trailing zeros and length of the window
    for _ in 1..count {
        if r.get(1)? == 1 {
            let (trail, len) = if mode == REUSE && r.get(1)? == 0 {
                last.ok_or_else(|| corrupt("XOR window reused before one was set"))?
            } else {
                let lead = r.get(LEAD_BITS)? as u32;
                let len = r.get(LEN_BITS)? as u32 + 1;
                if lead + len > 64 {
                    return Err(corrupt("invalid XOR window width"));
                }
                (64 - lead - len, len)
            };
            last = Some((trail, len));
            let xor = r.get(len)? << trail;
            if xor == 0 {
                return Err(corrupt("empty XOR window"));
            }
            prev ^= xor;
        }
        out.push(f64::from_bits(prev));
    }
    let padding = buf.len() * 8 - r.pos;
    if padding >= 8 || r.get(padding as u32)? != 0 {
        return Err(corrupt("unexpected data after the XOR stream"));
    }
    Ok(out)
}

fn encode_xor_shuffle(vals: &[f64], out: &mut Vec<u8>) {
    let n = vals.len();
    let start = out.len();
    out.resize(start + n * 8, 0);
    let mut prev = 0;
    for (i, v) in vals.iter().enumerate() {
        let b = (v.to_bits() ^ prev).to_le_bytes();
        prev = v.to_bits();
        for lane in 0..8 {
            out[start + lane * n + i] = b[lane];
        }
    }
}

fn decode_xor_shuffle(buf: &[u8], count: usize) -> Result<Vec<f64>> {
    if count.checked_mul(8) != Some(buf.len()) {
        return Err(corrupt("XOR shuffle length mismatch"));
    }
    let mut prev = 0;
    Ok((0..count)
        .map(|i| {
            let mut b = [0u8; 8];
            for lane in 0..8 {
                b[lane] = buf[lane * count + i];
            }
            prev ^= u64::from_le_bytes(b);
            f64::from_bits(prev)
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Column chunks
// ---------------------------------------------------------------------------

fn current_chunk(values: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_column(ColumnType::Real, values, &mut out).unwrap();
    out
}

fn reals(values: &[Value]) -> Vec<f64> {
    values
        .iter()
        .filter_map(|v| match v {
            Value::Null => None,
            Value::Real(r) => Some(*r),
            other => panic!("not a REAL: {other:?}"),
        })
        .collect()
}

/// Length of the validity byte and optional bitmap, and the number of non-NULL values.
fn validity(chunk: &[u8], rows: usize) -> Result<(usize, usize)> {
    match chunk.first() {
        Some(0) => Ok((1, rows)),
        Some(1) => Ok((1, 0)),
        Some(2) => {
            let map = chunk.get(1..1 + rows.div_ceil(8)).ok_or_else(|| corrupt("truncated bitmap"))?;
            let valid = (0..rows).filter(|i| map[i >> 3] & (1 << (i & 7)) != 0).count();
            Ok((1 + map.len(), valid))
        }
        _ => Err(corrupt("bad validity mode")),
    }
}

/// The current chunk with its stream replaced. All-NULL columns have no stream to replace.
fn xor_chunk(values: &[Value], current: &[u8], mode: u8) -> Vec<u8> {
    let vals = reals(values);
    if vals.is_empty() {
        return current.to_vec();
    }
    let (prefix, _) = validity(current, values.len()).unwrap();
    let mut out = current[..prefix].to_vec();
    out.push(mode);
    if mode == SHUFFLE {
        encode_xor_shuffle(&vals, &mut out);
    } else {
        encode_xor(&vals, mode, &mut out);
    }
    out
}

/// Turns a prototype chunk into a `Raw` chunk, so the real scalar and vector decoders place the
/// values and NULLs. Both call one f64 stream decoder, which is where a shipped codec would go.
/// Chunks with a released tag pass through.
fn to_released_chunk(chunk: &[u8], rows: usize) -> Result<Vec<u8>> {
    let (prefix, count) = validity(chunk, rows)?;
    let vals = match chunk.get(prefix) {
        Some(&mode @ (REUSE | FRESH)) => decode_xor(&chunk[prefix + 1..], count, mode)?,
        Some(&SHUFFLE) => decode_xor_shuffle(&chunk[prefix + 1..], count)?,
        _ => return Ok(chunk.to_vec()),
    };
    let mut out = chunk[..prefix].to_vec();
    out.push(3);
    for v in vals {
        out.extend_from_slice(&v.to_bits().to_le_bytes());
    }
    Ok(out)
}

fn stored(chunk: &[u8], profile: CompressionProfile) -> usize {
    compress_bytes(chunk, profile).unwrap().1.len()
}

/// Encoder choice by final size. Ties keep the released codec.
fn pick(values: &[Value], profile: CompressionProfile) -> Vec<u8> {
    let current = current_chunk(values);
    let xor = xor_chunk(values, &current, REUSE);
    if stored(&xor, profile) < stored(&current, profile) {
        xor
    } else {
        current
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

const PROFILES: [(&str, CompressionProfile); 4] = [
    ("none", CompressionProfile::None),
    ("fast", CompressionProfile::Fast),
    ("balanced", CompressionProfile::Balanced),
    ("max", CompressionProfile::Max),
];

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform in -1.0..1.0.
    fn noise(&mut self) -> f64 {
        self.unit() * 2.0 - 1.0
    }
}

fn bits(v: &Value) -> Option<u64> {
    match v {
        Value::Null => None,
        Value::Real(r) => Some(r.to_bits()),
        other => panic!("not a REAL: {other:?}"),
    }
}

fn assert_round_trip(values: &[Value]) {
    let want: Vec<_> = values.iter().map(bits).collect();
    let current = current_chunk(values);
    let mut chunks: Vec<_> =
        [REUSE, FRESH, SHUFFLE].iter().map(|&m| xor_chunk(values, &current, m)).collect();
    chunks.extend(PROFILES.iter().map(|&(_, p)| pick(values, p)));
    for chunk in chunks {
        let released = to_released_chunk(&chunk, values.len()).unwrap();

        let scalar = decode_column(ColumnType::Real, &released, &mut 0, values.len()).unwrap();
        assert_eq!(scalar.iter().map(bits).collect::<Vec<_>>(), want);

        let vector = decode_column_vector(ColumnType::Real, &released, &mut 0, values.len()).unwrap();
        let ColumnVector::Float64 { data, valid } = vector else { panic!("not Float64") };
        let got: Vec<_> = (0..data.len())
            .map(|i| valid.as_ref().map_or(true, |v| v[i]).then(|| data[i].to_bits()))
            .collect();
        assert_eq!(got, want);
    }
}

#[test]
fn round_trips_every_bit_pattern() {
    let special: Vec<f64> = [
        0x0000_0000_0000_0000, // 0.0
        0x8000_0000_0000_0000, // -0.0
        0x7ff0_0000_0000_0000, // infinity
        0xfff0_0000_0000_0000, // -infinity
        0x7ff8_0000_0000_0000, // quiet NaN
        0x7ff8_0000_0000_0001, // quiet NaN with a payload
        0xfff8_dead_beef_cafe, // negative NaN with a payload
        0x7ff0_0000_0000_0001, // signaling NaN
        0x0000_0000_0000_0001, // smallest subnormal
        0x800f_ffff_ffff_ffff, // largest negative subnormal
        0x0010_0000_0000_0000, // smallest normal
        0x7fef_ffff_ffff_ffff, // largest finite
        0xffff_ffff_ffff_ffff,
        0x5555_5555_5555_5555,
        0xaaaa_aaaa_aaaa_aaaa,
    ]
    .map(f64::from_bits)
    .to_vec();

    // Every ordered pair, so each special value follows each other one, itself included.
    let mut pairs = Vec::new();
    for &a in &special {
        for &b in &special {
            pairs.extend([a, b, b]);
        }
    }
    let mut rng = Rng(30);
    let mut cases = vec![special.clone(), pairs, vec![1.5; 1000], vec![f64::NAN]];
    for n in [1, 2, 3, 4, 7, 8, 9, 63, 64, 65, 1000] {
        cases.push((0..n).map(|_| f64::from_bits(rng.next())).collect());
        // XORs of every width and position.
        let mut b = rng.next();
        cases.push(
            (0..n)
                .map(|_| {
                    b ^= rng.next() >> (rng.next() % 64) << (rng.next() % 64);
                    f64::from_bits(b)
                })
                .collect(),
        );
    }
    for vals in cases {
        let mut values: Vec<_> = vals.into_iter().map(Value::Real).collect();
        assert_round_trip(&values);
        for v in &mut values {
            if rng.next() % 3 == 0 {
                *v = Value::Null;
            }
        }
        assert_round_trip(&values);
    }
    assert_round_trip(&vec![Value::Null; 9]);
}

#[test]
fn every_dataset_round_trips() {
    for (name, vals) in datasets(5000) {
        println!("{name}");
        // The hand-built baselines must be real chunks of the released codecs.
        for chunk in shuffle_and_raw(&vals) {
            let decoded = decode_column(ColumnType::Real, &chunk, &mut 0, vals.len()).unwrap();
            assert!(reals(&decoded).iter().map(|v| v.to_bits()).eq(vals.iter().map(|v| v.to_bits())));
        }
        assert_round_trip(&vals.into_iter().map(Value::Real).collect::<Vec<_>>());
    }
}

#[test]
fn bit_count_covers_the_whole_stream() {
    for (name, vals) in datasets(5000) {
        for mode in [REUSE, FRESH] {
            let mut out = Vec::new();
            let n = encode_xor(&vals, mode, &mut out);
            assert_eq!(n.first + n.control + n.window + n.xor + n.padding, out.len() * 8, "{name}");
            assert!(n.padding < 8);
        }
    }
}

/// A hand-built stream: the value 1.0, then `(value, width)` bit fields.
fn stream(fields: &[(u64, u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut w = BitWriter { out: &mut out, acc: 0, bits: 0 };
    w.put(1.0f64.to_bits(), 64);
    for &(value, width) in fields {
        w.put(value, width);
    }
    w.finish();
    out
}

#[test]
fn rejects_malformed_streams() {
    let bad = |buf: &[u8], count, mode| {
        assert!(matches!(decode_xor(buf, count, mode), Err(Error::Corruption(_))));
    };
    // The widest legal window, then one bit too many.
    assert!(decode_xor(&stream(&[(1, 1), (0, 5), (63, 6), (1, 64)]), 2, FRESH).is_ok());
    assert!(decode_xor(&stream(&[(1, 1), (31, 5), (32, 6), (1, 33)]), 2, FRESH).is_ok());
    bad(&stream(&[(1, 1), (1, 5), (63, 6), (1, 64)]), 2, FRESH);
    bad(&stream(&[(1, 1), (31, 5), (33, 6), (1, 34)]), 2, FRESH);
    bad(&stream(&[(1, 1), (1, 1), (31, 5), (63, 6), (1, 64)]), 2, REUSE);
    // Reuse without a window, a window without bits, set padding, trailing bytes, bad counts.
    bad(&stream(&[(1, 1), (0, 1), (1, 8)]), 2, REUSE);
    bad(&stream(&[(1, 1), (0, 5), (3, 6), (0, 4)]), 2, FRESH);
    assert!(decode_xor(&stream(&[(0, 1)]), 2, FRESH).is_ok());
    bad(&stream(&[(0, 1), (1, 7)]), 2, FRESH);
    bad(&stream(&[(0, 9)]), 2, FRESH);
    bad(&stream(&[(0, 8)]), usize::MAX, REUSE);
    bad(&stream(&[]), 0, REUSE);
    bad(&[], 1, REUSE);
    assert!(decode_xor_shuffle(&[0; 15], 2).is_err());
    assert!(decode_xor_shuffle(&[], usize::MAX).is_err());
}

#[test]
fn rejects_every_truncation_and_survives_damage() {
    let mut rng = Rng(7);
    for (name, vals) in datasets(300) {
        for mode in [REUSE, FRESH] {
            let mut good = Vec::new();
            encode_xor(&vals, mode, &mut good);
            for cut in 0..good.len() {
                assert!(decode_xor(&good[..cut], vals.len(), mode).is_err(), "{name} cut at {cut}");
            }
            for _ in 0..200 {
                let mut damaged = good.clone();
                let at = rng.next() as usize % damaged.len();
                damaged[at] ^= 1 << (rng.next() % 8);
                // The page CRC32 catches damage. The decoder only must not panic or overrun.
                if let Ok(out) = decode_xor(&damaged, vals.len(), mode) {
                    assert_eq!(out.len(), vals.len());
                }
            }
        }
    }
}

#[test]
fn falls_back_to_the_released_codec() {
    let mut rng = Rng(99);
    let patterns = (0..5000).map(|_| Value::Real(f64::from_bits(rng.next()))).collect::<Vec<_>>();
    let constant = vec![Value::Real(0.1); 5000];
    let cents = (0..5000).map(|_| Value::Real((rng.next() % 9973) as f64 / 100.0)).collect::<Vec<_>>();
    for values in [patterns, constant, cents] {
        for (name, profile) in PROFILES {
            let chunk = pick(&values, profile);
            assert!(chunk == current_chunk(&values), "{name}");
        }
    }
    for (data, vals) in datasets(5000) {
        let values = vals.into_iter().map(Value::Real).collect::<Vec<_>>();
        for (name, profile) in PROFILES {
            let chunk = pick(&values, profile);
            assert!(chunk == pick(&values, profile), "{data}, {name}");
            assert!(stored(&chunk, profile) <= stored(&current_chunk(&values), profile), "{data}, {name}");
        }
    }
}

// ---------------------------------------------------------------------------
// Measurement
// ---------------------------------------------------------------------------

fn datasets(n: usize) -> Vec<(&'static str, Vec<f64>)> {
    let mut rng = Rng(2026);
    let smooth: Vec<f64> = (0..n)
        .map(|i| {
            let t = i as f64;
            21.0 + 4.0 * (t / 5000.0).sin() + 0.3 * (t / 130.0).cos()
        })
        .collect();
    let noisy: Vec<f64> = smooth.iter().map(|v| v + 0.02 * rng.noise()).collect();
    // A sensor that reports a new full-precision value about once in 20 samples.
    let mut held = Vec::with_capacity(n);
    for (i, &v) in noisy.iter().enumerate() {
        let hold = i > 0 && rng.next() % 20 != 0;
        held.push(if hold { held[i - 1] } else { v });
    }
    let walk = |rng: &mut Rng, start: f64, step: f64| -> Vec<f64> {
        let mut p = start;
        (0..n)
            .map(|_| {
                p += (step * rng.noise()).round();
                p
            })
            .collect()
    };
    let cents = walk(&mut rng, 185_000.0, 6.0);
    let degrees = walk(&mut rng, 387_223_000.0, 90.0);
    let (mut paid, mut volume) = (0.0, 0.0);
    let vwap = cents
        .iter()
        .map(|c| {
            let q = (1 + rng.next() % 500) as f64;
            paid += c / 100.0 * q;
            volume += q;
            paid / volume
        })
        .collect();
    vec![
        ("sensor, smooth f64", smooth.clone()),
        ("sensor, noisy f64", noisy.clone()),
        ("sensor, noisy f32 widened", noisy.iter().map(|&v| v as f32 as f64).collect()),
        ("sensor, 12-bit ADC in volts", noisy.iter().map(|v| (v * 100.0).round() * 3.3 / 4096.0).collect()),
        ("sensor, held f64", held),
        ("price, cents", cents.iter().map(|c| c / 100.0).collect()),
        ("price, split-adjusted", cents.iter().map(|c| c / 100.0 * 0.987_654_3).collect()),
        ("price, running VWAP", vwap),
        ("decimal, 3 digits", (0..n).map(|_| (rng.next() % 1_000_000) as f64 / 1e3).collect()),
        ("decimal, 7-digit GPS track", degrees.iter().map(|d| d / 1e7).collect()),
        ("constant", vec![0.1; n]),
        ("random, 0 to 1", (0..n).map(|_| rng.unit()).collect()),
        ("random, 64-bit patterns", (0..n).map(|_| f64::from_bits(rng.next())).collect()),
    ]
}

/// Raw and byte-shuffle chunks, for the codecs that the current encoder did not choose.
fn shuffle_and_raw(vals: &[f64]) -> [Vec<u8>; 2] {
    let le: Vec<[u8; 8]> = vals.iter().map(|v| v.to_bits().to_le_bytes()).collect();
    let mut shuffle = vec![0, 2];
    for lane in 0..8 {
        shuffle.extend(le.iter().map(|b| b[lane]));
    }
    let mut raw = vec![0, 3];
    raw.extend(le.iter().flatten());
    [shuffle, raw]
}

/// Size of a vacuumed database with one REAL column, after checking that it holds `chunks`.
fn database_size(values: &[Value], profile: CompressionProfile, chunks: &[Vec<u8>]) -> u64 {
    let path = std::env::temp_dir().join(format!("squishdb_exp30_{}.sqdb", std::process::id()));
    let options = DbOptions { page_rows: DEFAULT_PAGE_ROWS, compression: profile, ..Default::default() };
    let mut db = Database::open_with_options(&path, options).unwrap();
    db.execute("CREATE TABLE t (v REAL)").unwrap();
    db.bulk_insert("t", values.iter().map(|v| vec![v.clone()]).collect()).unwrap();
    db.execute("VACUUM").unwrap();
    drop(db);
    let file = std::fs::read(&path).unwrap();
    for ext in ["", "-wal", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
    }
    let mut at = 0;
    for chunk in chunks {
        let found = file[at..].windows(chunk.len()).position(|w| w == &chunk[..]);
        at += found.expect("the database does not hold this chunk") + chunk.len();
    }
    file.len() as u64
}

/// Median, 10th and 90th percentile.
fn spread(mut v: Vec<f64>) -> String {
    v.sort_by(f64::total_cmp);
    let q = |p: usize| v[(v.len() - 1) * p / 100];
    format!("{:.2} ({:.2} to {:.2})", q(50), q(10), q(90))
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

#[test]
#[ignore = "measurement, run in release mode"]
fn measure_sizes() {
    const PAGES: usize = 8;
    let data = datasets(DEFAULT_PAGE_ROWS * PAGES);
    println!("{} rows, {PAGES} pages of {DEFAULT_PAGE_ROWS}", data[0].1.len());

    println!("\n| Data | Mode | Control | Window | XOR | Total bits per value |");
    for (name, vals) in &data {
        for (label, mode) in [("reuse", REUSE), ("fresh", FRESH)] {
            let mut sum = BitCount::default();
            let mut bytes = 0;
            for page in vals.chunks(DEFAULT_PAGE_ROWS) {
                let mut out = Vec::new();
                let n = encode_xor(page, mode, &mut out);
                sum.control += n.control;
                sum.window += n.window;
                sum.xor += n.xor;
                bytes += out.len();
            }
            let per = |bits: usize| bits as f64 / vals.len() as f64;
            println!(
                "| {name} | {label} | {:.2} | {:.2} | {:.2} | {:.2} |",
                per(sum.control), per(sum.window), per(sum.xor), per(bytes * 8)
            );
        }
    }

    for (pname, profile) in PROFILES {
        println!("\n{pname}\n| Data | Current codec | Raw | Shuffle | Current | XOR reuse | XOR fresh | XOR shuffle |");
        let mut files = String::new();
        for (name, vals) in &data {
            let values: Vec<_> = vals.iter().map(|&v| Value::Real(v)).collect();
            let mut size = [0usize; 6];
            let mut best = [0usize; 4];
            let mut codec = 0;
            let mut in_file = Vec::new();
            for (page, vals) in values.chunks(DEFAULT_PAGE_ROWS).zip(vals.chunks(DEFAULT_PAGE_ROWS)) {
                let current = current_chunk(page);
                codec = current[1];
                let [shuffle, raw] = shuffle_and_raw(vals);
                let xor = |m| xor_chunk(page, &current, m);
                let all = [raw, shuffle, current.clone(), xor(REUSE), xor(FRESH), xor(SHUFFLE)];
                let page_size = all.map(|chunk| stored(&chunk, profile));
                for (s, n) in size.iter_mut().zip(page_size) {
                    *s += n;
                }
                let [raw, _, now, reuse, _, xor_shuffle] = page_size;
                let released = now.min(raw);
                for (b, n) in best.iter_mut().zip([now, released, released.min(reuse), released.min(xor_shuffle)]) {
                    *b += n;
                }
                in_file.push(compress_bytes(&current, profile).unwrap().1);
            }
            let file = database_size(&values, profile, &in_file);
            println!(
                "| {name} | {} | {} | {} | {} | {} | {} | {} |",
                ["constant", "decimal", "shuffle", "raw"][codec as usize],
                size[0], size[1], size[2], size[3], size[4], size[5]
            );
            // A changed length may also change a varint in the page header by one byte.
            let [now, released, xor, xor_shuffle] = best.map(|b| file - (best[0] - b) as u64);
            let pct = |a: u64, b: u64| (a as f64 / b as f64 - 1.0) * 100.0;
            files += &format!(
                "| {name} | {now} | {released} ({:+.1}%) | {xor} ({:+.1}%) | {xor_shuffle} ({:+.1}%) |\n",
                pct(released, now), pct(xor, released), pct(xor_shuffle, released)
            );
        }
        println!("\n| Data | File now | Raw allowed, vs now | and XOR, vs raw allowed | and XOR shuffle, vs raw allowed |\n{files}");
    }
}

#[test]
#[ignore = "measurement, run in release mode"]
fn measure_speed() {
    const ROUNDS: usize = 25;
    let mb = (DEFAULT_PAGE_ROWS * 8) as f64 / 1e6;
    for (pname, profile) in PROFILES {
        println!("\n{pname}\n| Data | Encode ms now | XOR / now | Now and XOR, smaller kept / now | Now and raw, smaller kept / now | Decode MB/s now | XOR MB/s | XOR time / now | Raw time / now |");
        for (name, vals) in datasets(DEFAULT_PAGE_ROWS) {
            let values: Vec<_> = vals.iter().map(|&v| Value::Real(v)).collect();
            let current = current_chunk(&values);
            let (algo, now) = compress_bytes(&current, profile).unwrap();
            let xor = xor_chunk(&values, &current, REUSE);
            let (xor_algo, xor_stored) = compress_bytes(&xor, profile).unwrap();

            let encode_now = || {
                compress_bytes(&current_chunk(&values), profile).unwrap().1.len()
            };
            let encode_xor_only = || {
                let mut out = vec![0, REUSE];
                encode_xor(&reals(&values), REUSE, &mut out);
                compress_bytes(&out, profile).unwrap().1.len()
            };
            let encode_pick = || pick(&values, profile).len();
            let [_, raw] = shuffle_and_raw(&vals);
            let (raw_algo, raw_stored) = compress_bytes(&raw, profile).unwrap();
            let encode_raw_pick = || {
                let [_, raw] = shuffle_and_raw(&vals);
                stored(&raw, profile).min(stored(&current_chunk(&values), profile))
            };
            let decode_released = |data: &[u8], algo, len| {
                let chunk = decompress_bytes_cow(data, algo, len).unwrap();
                match decode_column_vector(ColumnType::Real, &chunk, &mut 0, values.len()).unwrap() {
                    ColumnVector::Float64 { data, .. } => data.len(),
                    _ => unreachable!(),
                }
            };
            let decode_now = || decode_released(&now, algo, current.len());
            let decode_raw = || decode_released(&raw_stored, raw_algo, raw.len());
            let decode_xor_only = || {
                let raw = decompress_bytes_cow(&xor_stored, xor_algo, xor.len()).unwrap();
                decode_xor(&raw[2..], values.len(), REUSE).unwrap().len()
            };
            let steps: [&dyn Fn() -> usize; 7] = [
                &encode_now, &encode_xor_only, &encode_pick, &encode_raw_pick,
                &decode_now, &decode_xor_only, &decode_raw,
            ];
            let mut ms = vec![Vec::new(); steps.len()];
            for round in 0..ROUNDS + 1 {
                for (step, times) in steps.iter().zip(&mut ms) {
                    let start = Instant::now();
                    for _ in 0..4 {
                        black_box(step());
                    }
                    if round > 0 {
                        times.push(start.elapsed().as_secs_f64() * 250.0);
                    }
                }
            }
            let ratio = |a: usize, b: usize| {
                spread(ms[a].iter().zip(&ms[b]).map(|(x, y)| x / y).collect())
            };
            println!(
                "| {name} | {:.2} | {} | {} | {} | {:.0} | {:.0} | {} | {} |",
                median(ms[0].clone()), ratio(1, 0), ratio(2, 0), ratio(3, 0),
                mb / median(ms[4].clone()) * 1e3, mb / median(ms[5].clone()) * 1e3, ratio(5, 4), ratio(6, 4)
            );
        }
    }
}
