//! Measurement for issue #82: which shipped codec is the smallest after secondary compression.
//! The numbers and the decision are in `docs/experiments/82-stored-size.md`, with the input format.
//!
//! ```text
//! SQUISH_COLUMNS=dir cargo test --release --test experiment_82_stored_size -- --ignored --nocapture
//! ```

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use squishdb::encoding::{bitpack_encode, bits_needed, decode_i64_stream, encode_column, encode_i64_stream};
use squishdb::pax::{compress_bytes, CompressionProfile};
use squishdb::types::{write_uvarint, write_zigzag_varint, zigzag_encode, ColumnType, Value};

const NAMES: [&str; 12] =
    ["for", "for8", "delta", "delta8", "varint", "rle", "dict", "dict8", "raw", "shuffle", "real_raw", "current"];
const CURRENT: usize = 11;

/// Bit-packed values. `aligned` rounds the width up to whole bytes, which every reader accepts.
fn packed(values: &[u64], aligned: bool, out: &mut Vec<u8>) {
    let bits = bits_needed(values.iter().copied().max().unwrap_or(0));
    let bits = if aligned { bits.next_multiple_of(8) } else { bits };
    out.push(bits);
    bitpack_encode(values, bits, out);
}

/// The stream of `vals` in one shipped integer codec, or `None` if the codec cannot help.
fn encode_as(vals: &[i64], codec: usize) -> Option<Vec<u8>> {
    let tag = [1, 1, 2, 2, 3, 4, 5, 5, 6][codec];
    let aligned = matches!(codec, 1 | 3 | 7);
    let mut out = vec![tag];
    let deltas = || vals.windows(2).map(|w| zigzag_encode(w[1].wrapping_sub(w[0])));
    match tag {
        1 => {
            let min = *vals.iter().min()?;
            write_zigzag_varint(min, &mut out);
            packed(&vals.iter().map(|v| v.wrapping_sub(min) as u64).collect::<Vec<_>>(), aligned, &mut out);
        }
        2 => {
            write_zigzag_varint(vals[0], &mut out);
            packed(&deltas().collect::<Vec<_>>(), aligned, &mut out);
        }
        3 => {
            write_zigzag_varint(vals[0], &mut out);
            deltas().for_each(|z| write_uvarint(z, &mut out));
        }
        4 => {
            let runs: Vec<_> = vals.chunk_by(|a, b| a == b).collect();
            if runs.len() * 2 > vals.len() {
                return None;
            }
            write_uvarint(runs.len() as u64, &mut out);
            for run in runs {
                write_zigzag_varint(run[0], &mut out);
                write_uvarint(run.len() as u64, &mut out);
            }
        }
        5 => {
            let mut ids = HashMap::new();
            let mut dict = Vec::new();
            let indices: Vec<u64> = vals
                .iter()
                .map(|&v| {
                    *ids.entry(v).or_insert_with(|| {
                        dict.push(v);
                        dict.len() as u64 - 1
                    })
                })
                .collect();
            if dict.len() * 2 > vals.len() {
                return None;
            }
            write_uvarint(dict.len() as u64, &mut out);
            dict.iter().for_each(|&v| write_zigzag_varint(v, &mut out));
            packed(&indices, aligned, &mut out);
        }
        _ => vals.iter().for_each(|v| out.extend_from_slice(&v.to_le_bytes())),
    }
    let mut pos = 0;
    debug_assert_eq!(decode_i64_stream(&out, &mut pos, vals.len()).unwrap(), vals);
    Some(out)
}

/// Current encoder output without the validity byte.
fn current(ty: ColumnType, page: &[[u8; 8]]) -> Vec<u8> {
    let mut out = Vec::new();
    if ty == ColumnType::Integer {
        encode_i64_stream(&page.iter().map(|b| i64::from_le_bytes(*b)).collect::<Vec<_>>(), &mut out);
        return out;
    }
    let values: Vec<Value> = page.iter().map(|b| Value::Real(f64::from_le_bytes(*b))).collect();
    encode_column(ty, &values, &mut out).unwrap();
    out.split_off(1)
}

fn candidates(ty: ColumnType, page: &[[u8; 8]], now: &[u8]) -> Vec<(usize, Vec<u8>, f64)> {
    let mut out = Vec::new();
    let mut add = |i: usize, f: &dyn Fn() -> Option<Vec<u8>>| {
        let t = Instant::now();
        if let Some(stream) = f() {
            out.push((i, stream, t.elapsed().as_secs_f64()));
        }
    };
    if ty == ColumnType::Integer {
        let vals: Vec<i64> = page.iter().map(|b| i64::from_le_bytes(*b)).collect();
        (0..9).for_each(|c| add(c, &|| encode_as(&vals, c)));
        return out;
    }
    if now[0] == 1 {
        let ints = decode_i64_stream(now, &mut 2, page.len()).unwrap();
        (0..9).for_each(|c| {
            add(c, &|| encode_as(&ints, c).map(|s| [&now[..2], &s[..]].concat()));
        });
    }
    add(9, &|| {
        Some(std::iter::once(2).chain((0..8).flat_map(|lane| page.iter().map(move |b| b[lane]))).collect())
    });
    add(10, &|| Some(std::iter::once(3).chain(page.concat()).collect()));
    out
}

/// One line per page: file, page, codec tags of the current stream, then `name=stored/raw/encode_us/compress_us`.
fn measure(path: &PathBuf, profile: CompressionProfile) -> String {
    let name = path.file_stem().unwrap().to_str().unwrap();
    let ty = if path.extension().unwrap() == "i" { ColumnType::Integer } else { ColumnType::Real };
    let bytes = std::fs::read(path).unwrap();
    let (mut pos, mut n, mut out) = (0, 0, String::new());
    while pos < bytes.len() {
        let len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        let page: Vec<[u8; 8]> = bytes[pos..pos + len * 8].chunks_exact(8).map(|c| c.try_into().unwrap()).collect();
        pos += len * 8;
        n += 1;
        let Some(first) = page.first() else { continue };
        let t = Instant::now();
        let now = current(ty, &page);
        let mut all = vec![(CURRENT, now.clone(), t.elapsed().as_secs_f64())];
        if !page.iter().all(|b| b == first) {
            all.extend(candidates(ty, &page, &now));
        }
        out += &format!("{name}\t{n}\t{}.{}", now[0], if now[0] == 1 && ty == ColumnType::Real { now[2] } else { 0 });
        for (i, stream, encode) in all {
            let t = Instant::now();
            let stored = compress_bytes(&stream, profile).unwrap().1.len();
            let us = t.elapsed().as_secs_f64() * 1e6;
            out += &format!("\t{}={stored}/{}/{:.0}/{us:.0}", NAMES[i], stream.len(), encode * 1e6);
        }
        out.push('\n');
    }
    out
}

#[test]
#[ignore = "measurement, needs SQUISH_COLUMNS"]
fn measure_columns() {
    let dir = std::env::var("SQUISH_COLUMNS").expect("directory of column files");
    let profile = match std::env::var("SQUISH_PROFILE").as_deref() {
        Ok("fast") => CompressionProfile::Fast,
        Ok("max") => CompressionProfile::Max,
        _ => CompressionProfile::Balanced,
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while let Some(f) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    print!("{}", measure(f, profile));
                }
            });
        }
    });
}
