//! Experiment for issue #31: delta-of-delta encoding for regular timestamps.
//!
//! The codecs here are prototypes. No database file contains them. The decision and the
//! measured numbers are in `docs/experiments/31-delta-of-delta.md`. Reproduce them with:
//!
//! ```text
//! cargo test --release --test experiment_31_delta_of_delta -- --ignored --nocapture --test-threads=1
//! ```

use std::hint::black_box;
use std::time::Instant;

use squishdb::encoding::{
    bitpack_decode, bitpack_encode, bits_needed, decode_column, decode_column_vector,
    decode_i64_stream, encode_column, encode_i64_stream, IntCodec,
};
use squishdb::pax::{
    compress_bytes, decompress_bytes, encode_pax_page, ColumnChunkMeta, CompressionAlgo,
    CompressionProfile, PaxHeader,
};
use squishdb::types::{
    read_u8, read_uvarint, read_zigzag_varint, write_uvarint, write_zigzag_varint, zigzag_decode,
    zigzag_encode, ColumnType, Error, Result, Row, Value,
};
use squishdb::{Database, DbOptions};

const PAGE: usize = 16_384;

// ============================================================================
// Prototype codecs
// ============================================================================

/// Stream layouts that the experiment compares. `DeltaBitpack` and `DeltaVarint` write the
/// bytes of the shipped codecs 2 and 3. The other tags exist only in this file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Kind {
    DeltaBitpack = IntCodec::DeltaBitpack as u8,
    DeltaVarint = IntCodec::DeltaVarint as u8,
    /// First value, first delta, then the signed change of each delta.
    DodBitpack = 0xD0,
    DodVarint = 0xD1,
    DodZeroRun = 0xD2,
    /// Control: first value, smallest delta of the page, then each delta minus that one.
    MinDeltaBitpack = 0xD3,
    /// Control: first value, median delta of the page, then the signed distance to that one.
    MedianDeltaVarint = 0xD4,
}

use Kind::*;

const DELTA: [Kind; 2] = [DeltaBitpack, DeltaVarint];
const DOD: [Kind; 3] = [DodBitpack, DodVarint, DodZeroRun];
const BASE_DELTA: [Kind; 2] = [MinDeltaBitpack, MedianDeltaVarint];

fn all_kinds() -> impl Iterator<Item = Kind> {
    DELTA.into_iter().chain(DOD).chain(BASE_DELTA)
}

fn corrupt(msg: &str) -> Error {
    Error::Corruption(msg.into())
}

/// Encodes `vals` with one layout. Returns `None` if there is no delta, or if a delta or a
/// change of a delta does not fit in an `i64`. The caller then keeps the current encoder.
fn encode_kind(vals: &[i64], kind: Kind) -> Option<Vec<u8>> {
    if vals.len() < 2 {
        return None;
    }
    let mut out = vec![kind as u8];
    write_zigzag_varint(vals[0], &mut out);

    if DELTA.contains(&kind) {
        let zdeltas: Vec<u64> = vals
            .windows(2)
            .map(|w| zigzag_encode(w[1].wrapping_sub(w[0])))
            .collect();
        if kind == DeltaBitpack {
            write_bitpacked(&zdeltas, &mut out);
        } else {
            zdeltas.iter().for_each(|&z| write_uvarint(z, &mut out));
        }
        return Some(out);
    }

    let deltas: Vec<i64> = vals
        .windows(2)
        .map(|w| i64::try_from(w[1] as i128 - w[0] as i128).ok())
        .collect::<Option<_>>()?;
    let residuals: Vec<u64> = if DOD.contains(&kind) {
        write_zigzag_varint(deltas[0], &mut out);
        deltas
            .windows(2)
            .map(|w| i64::try_from(w[1] as i128 - w[0] as i128).ok().map(zigzag_encode))
            .collect::<Option<_>>()?
    } else if kind == MinDeltaBitpack {
        let min = *deltas.iter().min()?;
        write_zigzag_varint(min, &mut out);
        deltas.iter().map(|&d| (d as i128 - min as i128) as u64).collect()
    } else {
        let mid = deltas.len() / 2;
        let median = *deltas.clone().select_nth_unstable(mid).1;
        write_zigzag_varint(median, &mut out);
        deltas
            .iter()
            .map(|&d| i64::try_from(d as i128 - median as i128).ok().map(zigzag_encode))
            .collect::<Option<_>>()?
    };

    match kind {
        DodBitpack | MinDeltaBitpack => write_bitpacked(&residuals, &mut out),
        DodVarint | MedianDeltaVarint => residuals.iter().for_each(|&r| write_uvarint(r, &mut out)),
        // Pairs of (zero count, nonzero change). The last pair has no change if zeros end the page.
        DodZeroRun => {
            let mut zeros = 0u64;
            for &r in &residuals {
                if r == 0 {
                    zeros += 1;
                } else {
                    write_uvarint(zeros, &mut out);
                    write_uvarint(r, &mut out);
                    zeros = 0;
                }
            }
            if zeros > 0 {
                write_uvarint(zeros, &mut out);
            }
        }
        DeltaBitpack | DeltaVarint => unreachable!(),
    }
    Some(out)
}

fn write_bitpacked(vals: &[u64], out: &mut Vec<u8>) {
    let width = bits_needed(vals.iter().copied().max().unwrap_or(0));
    out.push(width);
    bitpack_encode(vals, width, out);
}

/// Writes the shortest stream among the current encoder and `extra`, as `encode_i64_stream` does.
fn encode_with(vals: &[i64], extra: &[Kind]) -> Vec<u8> {
    let mut best = Vec::new();
    encode_i64_stream(vals, &mut best);
    for &kind in extra {
        if let Some(cand) = encode_kind(vals, kind) {
            if cand.len() < best.len() {
                best = cand;
            }
        }
    }
    best
}

/// Decodes a prototype stream, or passes shipped tags to `decode_i64_stream`.
fn decode_any(buf: &[u8], pos: &mut usize, count: usize) -> Result<Vec<i64>> {
    let tag = *buf.get(*pos).ok_or_else(|| corrupt("Missing codec tag"))?;
    if tag <= IntCodec::Raw as u8 {
        return decode_i64_stream(buf, pos, count);
    }
    *pos += 1;
    let dod = DOD.iter().any(|&k| k as u8 == tag);
    if !dod && !BASE_DELTA.iter().any(|&k| k as u8 == tag) {
        return Err(corrupt("Unknown codec tag"));
    }
    if count < 2 {
        return Err(corrupt("Delta stream needs at least two values"));
    }
    let first = read_zigzag_varint(buf, pos)?;
    let base = read_zigzag_varint(buf, pos)?;
    let n = if dod { count - 2 } else { count - 1 };

    let residuals = if tag == DodBitpack as u8 || tag == MinDeltaBitpack as u8 {
        let width = read_u8(buf, pos)?;
        bitpack_decode(buf, pos, n, width)?
    } else if tag == DodZeroRun as u8 {
        let mut r = Vec::with_capacity(n);
        while r.len() < n {
            let zeros = read_uvarint(buf, pos)?;
            if zeros > (n - r.len()) as u64 {
                return Err(corrupt("Zero run exceeds the value count"));
            }
            r.resize(r.len() + zeros as usize, 0);
            if r.len() < n {
                match read_uvarint(buf, pos)? {
                    0 => return Err(corrupt("Zero change outside a zero run")),
                    z => r.push(z),
                }
            }
        }
        r
    } else {
        (0..n).map(|_| read_uvarint(buf, pos)).collect::<Result<_>>()?
    };

    let overflow = || corrupt("Delta stream leaves the i64 range");
    let mut out = Vec::with_capacity(count);
    out.push(first);
    let mut cur = first;
    if dod {
        let mut delta = base;
        cur = cur.checked_add(delta).ok_or_else(overflow)?;
        out.push(cur);
        for z in residuals {
            delta = delta.checked_add(zigzag_decode(z)).ok_or_else(overflow)?;
            cur = cur.checked_add(delta).ok_or_else(overflow)?;
            out.push(cur);
        }
    } else {
        for r in residuals {
            let delta = if tag == MinDeltaBitpack as u8 {
                base.checked_add_unsigned(r)
            } else {
                base.checked_add(zigzag_decode(r))
            };
            let delta = delta.ok_or_else(overflow)?;
            cur = cur.checked_add(delta).ok_or_else(overflow)?;
            out.push(cur);
        }
    }
    Ok(out)
}

// ============================================================================
// Test data
// ============================================================================

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// Uniform in `-r..=r`.
    fn around(&mut self, r: i64) -> i64 {
        self.below(2 * r as u64 + 1) as i64 - r
    }

    fn shuffle(&mut self, vals: &mut [i64]) {
        for i in (1..vals.len()).rev() {
            vals.swap(i, self.below(i as u64 + 1) as usize);
        }
    }
}

const SEC: i64 = 1_000_000_000;
const MS: i64 = 1_000_000;
const STEP: i64 = 10 * SEC;
const UNITS: [(&str, i64); 4] = [("s", SEC), ("ms", MS), ("us", 1_000), ("ns", 1)];
const SHAPES: [&str; 9] = [
    "fixed interval",
    "jitter 2 ms",
    "jitter 500 ms",
    "jitter 2 ms, 1% stalls",
    "drifting clock 2 ms",
    "1% gaps",
    "16 devices per tick",
    "late within 64 rows",
    "shuffled",
];

/// One sample every 10 s, built in nanoseconds and then rounded down to the unit.
fn timestamps(shape: &str, unit_ns: i64, n: usize) -> Vec<i64> {
    let mut rng = Rng(31);
    let mut t = 1_700_000_000 * SEC + SEC / 2;
    let mut vals = Vec::with_capacity(n);
    for i in 0..n {
        vals.push(match shape {
            "jitter 2 ms" => t + rng.around(2 * MS),
            "jitter 500 ms" => t + rng.around(500 * MS),
            "jitter 2 ms, 1% stalls" => {
                let stall = if rng.below(100) == 0 { rng.below(500) as i64 * MS } else { 0 };
                t + rng.around(2 * MS) + stall
            }
            _ => t,
        });
        t += match shape {
            "drifting clock 2 ms" => STEP + rng.around(2 * MS),
            "1% gaps" if rng.below(100) == 0 => STEP * (2 + rng.below(99) as i64),
            "16 devices per tick" if i % 16 != 15 => 0,
            _ => STEP,
        };
    }
    match shape {
        "late within 64 rows" => vals.chunks_mut(64).for_each(|w| rng.shuffle(w)),
        "shuffled" => rng.shuffle(&mut vals),
        _ => {}
    }
    vals.iter().map(|v| v.div_euclid(unit_ns)).collect()
}

fn edge_sequences() -> Vec<(&'static str, Vec<i64>)> {
    let mut rng = Rng(7);
    let mut seqs = vec![
        ("empty", vec![]),
        ("one value", vec![-5]),
        ("one extreme", vec![i64::MIN]),
        ("two values", vec![10, 7]),
        ("two extremes", vec![i64::MIN, i64::MAX]),
        ("three values", vec![1, 2, 4]),
        ("negative epochs", (0..500).map(|i| -2_000_000_000_000 + i * 1_000).collect()),
        ("across the epoch", (-250..250).map(|i| i * 60).collect()),
        ("duplicates", (0..500).map(|i| 1_700_000_000 + i / 7).collect()),
        ("all equal", vec![42; 300]),
        ("reversed", (0..500).rev().map(|i| i * 1_000).collect()),
        ("gaps", (0..500).map(|i| i * 10 + (i / 50) * 86_400).collect()),
        ("resets", (0..500).map(|i| (i % 100) * 10).collect()),
        (
            "alternating extremes",
            (0..500).map(|i| if i % 2 == 0 { i64::MIN } else { i64::MAX }).collect(),
        ),
        // Every delta fits in an i64, but the change between two deltas does not.
        ("change overflows", vec![0, i64::MAX, 0, i64::MAX, 0]),
        ("largest deltas", vec![i64::MIN, -1, i64::MAX - 1, i64::MAX]),
        ("smallest delta", vec![0, i64::MIN, i64::MIN + 1]),
        ("random i64", (0..500).map(|_| rng.next() as i64).collect()),
        ("random small", (0..500).map(|_| rng.around(9)).collect()),
    ];
    for shape in SHAPES {
        for (_, unit) in UNITS {
            seqs.push((shape, timestamps(shape, unit, 1_000)));
        }
    }
    seqs
}

// ============================================================================
// Lossless and corruption tests
// ============================================================================

#[test]
fn every_layout_round_trips_or_falls_back() {
    for (name, vals) in edge_sequences() {
        for kind in all_kinds() {
            // `encode_with` picks by length, so check each layout alone as well.
            if let Some(buf) = encode_kind(&vals, kind) {
                let mut pos = 0;
                assert_eq!(decode_any(&buf, &mut pos, vals.len()).unwrap(), vals, "{name} {kind:?}");
                assert_eq!(pos, buf.len(), "{name} {kind:?}");
            }
            let buf = encode_with(&vals, &[kind]);
            assert_eq!(decode_any(&buf, &mut 0, vals.len()).unwrap(), vals, "{name} {kind:?}");
        }
    }
}

#[test]
fn values_outside_the_representation_use_the_current_encoder() {
    let seqs = edge_sequences();
    for name in ["two extremes", "alternating extremes", "change overflows"] {
        let vals = &seqs.iter().find(|s| s.0 == name).unwrap().1;
        for kind in DOD {
            // Two values have one delta, so only the delta itself can overflow there.
            assert!(encode_kind(vals, kind).is_none(), "{name} {kind:?}");
        }
        let mut current = Vec::new();
        encode_i64_stream(vals, &mut current);
        assert_eq!(encode_with(vals, &DOD), current, "{name}");
    }
}

/// The measurement compares against forced delta codecs, so their bytes must be the shipped ones.
#[test]
fn forced_delta_layouts_match_the_shipped_encoder() {
    let mut seen = [false; 2];
    for (name, vals) in edge_sequences() {
        let mut current = Vec::new();
        let codec = encode_i64_stream(&vals, &mut current);
        for (i, kind) in DELTA.into_iter().enumerate() {
            if codec as u8 == kind as u8 {
                assert_eq!(encode_kind(&vals, kind).unwrap(), current, "{name}");
                seen[i] = true;
            }
        }
    }
    assert_eq!(seen, [true; 2]);
}

/// Replaces the integer stream behind the validity prefix of a real column chunk, then lets the
/// shipped row and vector decoders put the decoded values back between the NULLs.
#[test]
fn existing_validity_bytes_work_for_row_and_vector_decoding() {
    for (name, vals) in edge_sequences() {
        for nulls in ["none", "some"] {
            let rows: Vec<Value> = vals
                .iter()
                .enumerate()
                .map(|(i, &v)| match nulls {
                    "some" if i % 3 == 0 => Value::Null,
                    _ => Value::Integer(v),
                })
                .collect();
            let ints: Vec<i64> = rows
                .iter()
                .filter_map(|v| if let Value::Integer(i) = v { Some(*i) } else { None })
                .collect();
            let mut shipped = Vec::new();
            encode_column(ColumnType::Integer, &rows, &mut shipped).unwrap();
            if ints.is_empty() {
                continue; // The chunk ends after the validity byte, so there is no stream.
            }
            let prefix = if shipped[0] == 2 { 1 + rows.len().div_ceil(8) } else { 1 };

            for kind in all_kinds() {
                let mut chunk = shipped[..prefix].to_vec();
                chunk.extend(encode_with(&ints, &[kind]));
                let decoded = decode_any(&chunk, &mut prefix.clone(), ints.len()).unwrap();

                chunk.truncate(prefix);
                chunk.push(IntCodec::Raw as u8);
                decoded.iter().for_each(|v| chunk.extend(v.to_le_bytes()));
                let by_row = decode_column(ColumnType::Integer, &chunk, &mut 0, rows.len()).unwrap();
                let vector =
                    decode_column_vector(ColumnType::Integer, &chunk, &mut 0, rows.len()).unwrap();
                let by_vector: Vec<Value> = (0..rows.len()).map(|i| vector.get_value(i)).collect();
                let want = format!("{rows:?}");
                assert_eq!(format!("{by_row:?}"), want, "{name} {nulls} {kind:?}");
                assert_eq!(format!("{by_vector:?}"), want, "{name} {nulls} {kind:?}");
            }
        }
    }
}

#[test]
fn truncated_streams_return_corruption() {
    for (name, vals) in edge_sequences() {
        for kind in all_kinds() {
            let Some(buf) = encode_kind(&vals, kind) else { continue };
            for len in 0..buf.len() {
                let res = decode_any(&buf[..len], &mut 0, vals.len());
                assert!(matches!(res, Err(Error::Corruption(_))), "{name} {kind:?} {len}");
            }
        }
    }
}

#[test]
fn inconsistent_streams_return_corruption() {
    let stream = |kind: Kind, first: i64, base: i64, rest: &[u8]| {
        let mut buf = vec![kind as u8];
        write_zigzag_varint(first, &mut buf);
        write_zigzag_varint(base, &mut buf);
        buf.extend(rest);
        buf
    };
    let cases = [
        ("unknown tag", vec![0xD9, 0, 0, 0], 3),
        ("too few values", stream(DodVarint, 1, 1, &[]), 1),
        ("bit width 65", stream(DodBitpack, 1, 1, &[65; 32]), 3),
        ("zero run too long", stream(DodZeroRun, 1, 1, &[9]), 3),
        ("zero change", stream(DodZeroRun, 1, 1, &[0, 0]), 3),
        ("value overflow", stream(DodVarint, i64::MAX, 1, &[0]), 3),
        ("delta overflow", stream(DodVarint, 0, i64::MAX, &[2]), 3),
        ("minimum delta overflow", stream(MinDeltaBitpack, 0, i64::MAX, &[1, 1]), 3),
        ("median delta overflow", stream(MedianDeltaVarint, 0, i64::MAX, &[2, 0]), 3),
        ("value underflow", stream(MedianDeltaVarint, i64::MIN, -1, &[0, 0]), 3),
    ];
    for (name, buf, count) in cases {
        let res = decode_any(&buf, &mut 0, count);
        assert!(matches!(res, Err(Error::Corruption(_))), "{name}: {res:?}");
    }
}

#[test]
fn damaged_bytes_never_panic() {
    let mut rng = Rng(99);
    for (_, vals) in edge_sequences() {
        for kind in all_kinds() {
            let Some(buf) = encode_kind(&vals, kind) else { continue };
            for _ in 0..40 {
                let mut bad = buf.clone();
                let i = rng.below(bad.len() as u64) as usize;
                bad[i] ^= 1 + rng.below(255) as u8;
                if let Ok(v) = decode_any(&bad, &mut 0, vals.len()) {
                    assert_eq!(v.len(), vals.len());
                }
            }
        }
    }
}

// ============================================================================
// Measurements
// ============================================================================

/// A column chunk before secondary compression: the all-valid byte and the stream.
fn chunk(stream: &[u8]) -> Vec<u8> {
    let mut c = vec![0];
    c.extend(stream);
    c
}

/// Encoders in table order. The first is the current encoder. The last two let the encoder
/// choose by raw length between the current codecs and the new layouts.
fn columns() -> Vec<(&'static str, Box<dyn Fn(&[i64]) -> Vec<u8>>)> {
    let forced = |k: Kind| -> Box<dyn Fn(&[i64]) -> Vec<u8>> {
        Box::new(move |v| encode_kind(v, k).unwrap_or_else(|| encode_with(v, &[])))
    };
    vec![
        ("current", Box::new(|v| encode_with(v, &[]))),
        ("delta bits", forced(DeltaBitpack)),
        ("delta varint", forced(DeltaVarint)),
        ("DoD bits", forced(DodBitpack)),
        ("DoD varint", forced(DodVarint)),
        ("DoD zero runs", forced(DodZeroRun)),
        ("min-delta bits", forced(MinDeltaBitpack)),
        ("median varint", forced(MedianDeltaVarint)),
        ("current + DoD", Box::new(|v| encode_with(v, &DOD))),
        ("current + base delta", Box::new(|v| encode_with(v, &BASE_DELTA))),
    ]
}

fn table_header(lead: &str, names: impl Iterator<Item = &'static str>) {
    let names: Vec<_> = names.collect();
    println!("| {lead} | {} |", names.join(" | "));
    println!("|---|{}", "---:|".repeat(names.len()));
}

#[test]
#[ignore = "measurement for docs/experiments/31-delta-of-delta.md"]
fn measure_bytes_per_value() {
    let pages = 16;
    for (title, profile) in [
        ("Raw stream, bytes per value", CompressionProfile::None),
        ("Fast (Deflate 4), bytes per value", CompressionProfile::Fast),
        ("Balanced (Brotli 4), bytes per value", CompressionProfile::Balanced),
        ("Max (Brotli 6), bytes per value", CompressionProfile::Max),
    ] {
        println!("\n### {title}\n");
        let by_stored = ["best shipped delta", "best + DoD", "best + base delta"];
        table_header("Data", columns().iter().map(|c| c.0).chain(by_stored));
        for shape in SHAPES {
            for (unit, ns) in UNITS {
                let vals = timestamps(shape, ns, pages * PAGE);
                let mut bytes = [0usize; 13];
                for p in vals.chunks(PAGE) {
                    let mut len: Vec<usize> = columns()
                        .iter()
                        .map(|(_, enc)| compress_bytes(&chunk(&enc(p)), profile).unwrap().1.len())
                        .collect();
                    // The last three columns keep the smallest chunk after compression.
                    let shipped = len[0].min(len[1]).min(len[2]);
                    let dod = shipped.min(len[3]).min(len[4]).min(len[5]);
                    let base_delta = shipped.min(len[6]).min(len[7]);
                    len.extend([shipped, dod, base_delta]);
                    bytes.iter_mut().zip(len).for_each(|(sum, l)| *sum += l);
                }
                let cells = bytes.map(|b| format!("{:.4}", b as f64 / vals.len() as f64));
                println!("| {shape}, {unit} | {} |", cells.join(" | "));
            }
        }
    }
}

/// `median (p10-p90)` of the per-round ratios of two interleaved timings.
fn ratio(times: &[f64], base: &[f64]) -> String {
    let mut r: Vec<f64> = times.iter().zip(base).map(|(t, b)| t / b).collect();
    r.sort_by(f64::total_cmp);
    let at = |q: f64| r[((r.len() - 1) as f64 * q).round() as usize];
    format!("{:.2} ({:.2}-{:.2})", at(0.5), at(0.1), at(0.9))
}

#[test]
#[ignore = "measurement for docs/experiments/31-delta-of-delta.md"]
fn measure_cpu_and_range_scan() {
    let rounds = 41;
    let names: Vec<_> = columns().iter().map(|c| c.0).collect();
    let mut tables = vec![String::new(); 5];
    for (shape, unit, ns) in [
        ("fixed interval", "ms", MS),
        ("jitter 2 ms", "ms", MS),
        ("1% gaps", "ms", MS),
        ("shuffled", "ms", MS),
        ("fixed interval", "ns", 1),
        ("jitter 2 ms", "ns", 1),
    ] {
        let vals = timestamps(shape, ns, 16 * PAGE);
        let mut sorted = vals.clone();
        sorted.sort_unstable();
        // The middle half of the time range, as `ts BETWEEN lo AND hi`.
        let (lo, hi) = (sorted[vals.len() / 4], sorted[vals.len() * 3 / 4]);
        let want = vals.iter().filter(|v| (lo..=hi).contains(*v)).count();

        let encoders = columns();
        let streams: Vec<Vec<Vec<u8>>> =
            encoders.iter().map(|(_, e)| vals.chunks(PAGE).map(e).collect()).collect();
        let stored: Vec<Vec<(CompressionAlgo, Vec<u8>, u32, usize)>> = streams
            .iter()
            .map(|pages| {
                pages
                    .iter()
                    .zip(vals.chunks(PAGE))
                    // Zone maps skip the same pages for every codec.
                    .filter(|(_, p)| p.iter().max() >= Some(&lo) && p.iter().min() <= Some(&hi))
                    .map(|(s, _)| {
                        let raw = chunk(s);
                        let (algo, bytes) = compress_bytes(&raw, CompressionProfile::Balanced).unwrap();
                        let crc = crc32fast::hash(&bytes);
                        (algo, bytes, crc, raw.len())
                    })
                    .collect()
            })
            .collect();

        let n = encoders.len();
        let mut encode = vec![Vec::new(); n];
        let mut encode_all = vec![Vec::new(); n];
        let mut decode = vec![Vec::new(); n];
        let mut scan = vec![Vec::new(); n];
        for round in 0..=rounds {
            for step in 0..n {
                let c = (step + round) % n;
                let t = Instant::now();
                for p in vals.chunks(PAGE) {
                    black_box(encoders[c].1(p));
                }
                let e = t.elapsed().as_secs_f64();

                let t = Instant::now();
                for s in &streams[c] {
                    black_box(compress_bytes(s, CompressionProfile::Balanced).unwrap());
                }
                let z = t.elapsed().as_secs_f64();

                let t = Instant::now();
                for s in &streams[c] {
                    black_box(decode_any(s, &mut 0, PAGE).unwrap());
                }
                let d = t.elapsed().as_secs_f64();

                let t = Instant::now();
                let mut hits = 0;
                for (algo, bytes, crc, raw_len) in &stored[c] {
                    assert_eq!(crc32fast::hash(bytes), *crc);
                    let raw = decompress_bytes(bytes, *algo, *raw_len).unwrap();
                    let ts = decode_any(&raw, &mut 1, PAGE).unwrap();
                    hits += ts.iter().filter(|v| (lo..=hi).contains(*v)).count();
                }
                let s = t.elapsed().as_secs_f64();
                assert_eq!(black_box(hits), want);

                if round > 0 {
                    encode[c].push(e);
                    encode_all[c].push(e + z);
                    decode[c].push(d);
                    scan[c].push(s);
                }
            }
        }
        for (table, times, base) in [
            (0, &encode, 0),
            (1, &encode_all, 0),
            (2, &decode, 0),
            (3, &scan, 1),
            (4, &scan, 2),
        ] {
            let cells: Vec<_> = times.iter().map(|t| ratio(t, &times[base])).collect();
            tables[table] += &format!("| {shape}, {unit} | {} |\n", cells.join(" | "));
        }
        let mut abs = scan[0].clone();
        abs.sort_by(f64::total_cmp);
        println!("{shape}, {unit}: current scan median {:.3} ms", abs[abs.len() / 2] * 1e3);
    }
    for (title, rows) in [
        "Encode without secondary compression, time relative to the current encoder",
        "Encode with Balanced compression, time relative to the current encoder",
        "Decode without decompression, time relative to the codec the current encoder picks",
        "Time-range scan, time relative to delta and bit-packing",
        "Time-range scan, time relative to delta and varint",
    ]
    .iter()
    .zip(&tables)
    {
        println!("\n### {title}\n");
        table_header("Data", names.iter().copied());
        print!("{rows}");
    }
}

/// Length of `page` after its timestamp chunk is replaced by `stored`, with a rebuilt header.
fn page_len_with_ts_chunk(page: &[u8], raw_len: usize, algo: CompressionAlgo, stored: &[u8]) -> usize {
    let header_len = u32::from_le_bytes(page[..4].try_into().unwrap()) as usize;
    let mut header = PaxHeader::parse_bytes(&page[8..8 + header_len]).unwrap();
    let old = header.col_chunks[0].stored_len as usize;
    header.col_chunks[0] = ColumnChunkMeta {
        algo,
        raw_len: raw_len as u32,
        stored_len: stored.len() as u32,
        crc32: crc32fast::hash(stored),
        rel_offset: 0,
    };
    let mut bytes = Vec::new();
    header.write_bytes(&mut bytes);
    page.len() - header_len - old + bytes.len() + stored.len()
}

#[test]
#[ignore = "measurement for docs/experiments/31-delta-of-delta.md"]
fn measure_database_file_size() {
    let rows = 16 * PAGE;
    println!("\n### Database file with ts INTEGER, device INTEGER, value REAL, 262,144 rows, Balanced\n");
    let names = [
        "current file",
        "timestamp chunks",
        "current + DoD",
        "current + base delta",
        "best shipped delta",
        "best + DoD",
        "best + base delta",
    ];
    table_header("Data", names.into_iter());
    for (shape, unit, ns) in [
        ("fixed interval", "ms", MS),
        ("fixed interval", "ns", 1),
        ("jitter 2 ms", "ms", MS),
        ("jitter 2 ms", "us", 1_000),
        ("jitter 2 ms", "ns", 1),
        ("jitter 2 ms, 1% stalls", "ms", MS),
        ("1% gaps", "ms", MS),
        ("16 devices per tick", "ms", MS),
        ("late within 64 rows", "ms", MS),
        ("shuffled", "ms", MS),
    ] {
        let vals = timestamps(shape, ns, rows);
        let mut rng = Rng(5);
        let mut level = 2_000i64;
        let data: Vec<Vec<Value>> = vals
            .iter()
            .enumerate()
            .map(|(i, &ts)| {
                level += rng.around(5);
                vec![
                    Value::Integer(ts),
                    Value::Integer(i as i64 % 16),
                    Value::Real(level as f64 / 100.0),
                ]
            })
            .collect();

        let dir = std::env::temp_dir().join(format!("squishdb_exp31_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("size.sqdb");
        let options = DbOptions { page_rows: PAGE, ..Default::default() };
        let mut db = Database::open_with_options(&path, options).unwrap();
        db.execute("CREATE TABLE m (ts INTEGER, device INTEGER, value REAL)").unwrap();
        let schema = db.table_schema("m").unwrap().clone();
        db.bulk_insert("m", data.clone()).unwrap();
        drop(db);
        let file = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        // Rebuild every page, prove that the file holds those exact bytes, then swap the chunk.
        let mut ts_chunks = 0;
        let mut saved = [0i64; 5];
        let mut at = 1024;
        for (p, page_rows) in data.chunks(PAGE).enumerate() {
            let page_rows: Vec<Row> = page_rows
                .iter()
                .enumerate()
                .map(|(i, v)| Row { rowid: (p * PAGE + i + 1) as i64, values: v.clone() })
                .collect();
            let page = encode_pax_page(&schema, &page_rows, CompressionProfile::Balanced)
                .unwrap()
                .stored_bytes;
            let offset = file[at..].windows(page.len()).position(|w| w == page);
            at += offset.expect("page bytes not found in the database file") + page.len();

            let ts = &vals[p * PAGE..(p + 1) * PAGE];
            let store = |stream: Vec<u8>| {
                let raw = chunk(&stream);
                let (algo, stored) = compress_bytes(&raw, CompressionProfile::Balanced).unwrap();
                (raw.len(), algo, stored)
            };
            let smallest = |extra: &[Kind]| {
                let forced = DELTA.iter().chain(extra).filter_map(|&k| encode_kind(ts, k));
                let all = forced.chain([encode_with(ts, &[])]).map(store);
                all.min_by_key(|c| c.2.len()).unwrap()
            };
            let len = |(raw_len, algo, stored): (usize, CompressionAlgo, Vec<u8>)| {
                page_len_with_ts_chunk(&page, raw_len, algo, &stored)
            };
            let current = store(encode_with(ts, &[]));
            ts_chunks += current.2.len();
            assert_eq!(len(current), page.len());
            let candidates = [
                store(encode_with(ts, &DOD)),
                store(encode_with(ts, &BASE_DELTA)),
                smallest(&[]),
                smallest(&DOD),
                smallest(&BASE_DELTA),
            ];
            for (sum, c) in saved.iter_mut().zip(candidates) {
                *sum += page.len() as i64 - len(c) as i64;
            }
        }
        let size = file.len() as i64;
        let cell = |s: i64| format!("{} ({:+.1}%)", size - s, -100.0 * s as f64 / size as f64);
        println!("| {shape}, {unit} | {size} | {ts_chunks} | {} |", saved.map(cell).join(" | "));
    }
}
