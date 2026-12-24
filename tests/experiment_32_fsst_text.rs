//! Experiment for issue #32: a page-local FSST-style symbol table for text.
//!
//! The codec lives only in this file and never reaches a database. The decision and the measured
//! numbers are in `docs/experiments/32-fsst-text.md`. Reproduce them with:
//!
//! `cargo test --release --test experiment_32_fsst_text -- --ignored --nocapture --test-threads=1`
//!
//! The algorithm follows Boncz, Neumann and Leis, "FSST: Fast Random Access String Compression",
//! PVLDB 13(11), 2020. This is an independent implementation in safe Rust.

use std::alloc::{GlobalAlloc, Layout as MemLayout, System};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::hint::black_box;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use squishdb::encoding::{decode_i64_stream, encode_column, encode_i64_stream};
use squishdb::pax::{
    compress_bytes, decode_column_chunk_vector, decompress_bytes_cow, encode_pax_page,
    ColumnChunkMeta, CompressionProfile, EncodedPaxPage, PaxHeader,
    DEFAULT_PAGE_ROWS,
};
use squishdb::types::{
    read_slice, read_u8, read_uvarint, write_uvarint, ColumnType, Error, Result, Value,
};
use squishdb::vector::{ColumnVector, TextBuffer};
use squishdb::{Database, DbOptions, QueryResult};

// ============================================================================
// Symbol table
// ============================================================================

const ESCAPE: u8 = 255;
const MAX_SYMBOLS: usize = 255;
const SAMPLE_BYTES: usize = 16 * 1024;
const SAMPLE_WINDOW: usize = 512;
const ROUNDS: usize = 5;
const NO_CODE: u16 = u16::MAX;
/// Training ids: 0 to 254 are symbols, `LITERAL + byte` is a byte without a symbol.
const LITERAL: u16 = 256;

/// Up to 8 bytes, little-endian in `val`, with zeros above `len`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Symbol {
    len: u8,
    val: u64,
}

impl Symbol {
    fn literal(byte: u8) -> Self {
        Symbol {
            len: 1,
            val: byte as u64,
        }
    }

    fn concat(self, next: Symbol) -> Self {
        let len = (self.len + next.len).min(8);
        let val = self.val | next.val << (8 * self.len as u32);
        Symbol {
            len,
            val: val & mask(len),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        self.val.to_le_bytes()[..self.len as usize].to_vec()
    }
}

fn mask(len: u8) -> u64 {
    u64::MAX >> (64 - 8 * len as u32)
}

fn load(bytes: &[u8]) -> u64 {
    if let Some(word) = bytes.first_chunk::<8>() {
        return u64::from_le_bytes(*word);
    }
    let mut word = [0u8; 8];
    word[..bytes.len()].copy_from_slice(bytes);
    u64::from_le_bytes(word)
}

/// Finds the symbol at a position with one probe for 3 to 8 bytes, one for 2 bytes and one for
/// 1 byte. Two long symbols with the same slot cannot both be in a table.
struct Matcher {
    symbols: Vec<Symbol>,
    one: [u16; 256],
    two: Vec<u16>,
    long: Vec<(Symbol, u16)>,
}

impl Matcher {
    fn new() -> Self {
        Matcher {
            symbols: Vec::new(),
            one: [NO_CODE; 256],
            two: vec![NO_CODE; 1 << 16],
            long: vec![(Symbol { len: 0, val: 0 }, NO_CODE); 1024],
        }
    }

    fn from_symbols(symbols: &[Symbol]) -> Self {
        let mut m = Matcher::new();
        for &s in symbols {
            m.insert(s);
        }
        m
    }

    fn slot(word: u64) -> usize {
        ((word & 0xFF_FFFF).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54) as usize
    }

    fn insert(&mut self, s: Symbol) {
        let entry = match s.len {
            1 => &mut self.one[s.val as usize],
            2 => &mut self.two[s.val as usize],
            _ => {
                let (symbol, code) = &mut self.long[Self::slot(s.val)];
                if *code == NO_CODE {
                    *symbol = s;
                }
                code
            }
        };
        if *entry == NO_CODE {
            *entry = self.symbols.len() as u16;
            self.symbols.push(s);
        }
    }

    /// Returns the code and length of the longest match, or `None` for a literal byte.
    #[inline]
    fn find(&self, rest: &[u8]) -> Option<(u16, usize)> {
        let word = load(rest);
        let (s, code) = self.long[Self::slot(word)];
        if code != NO_CODE && s.len as usize <= rest.len() && word & mask(s.len) == s.val {
            return Some((code, s.len as usize));
        }
        let code = self.two[(word & 0xFFFF) as usize];
        if code != NO_CODE && rest.len() >= 2 {
            return Some((code, 2));
        }
        let code = self.one[(word & 0xFF) as usize];
        (code != NO_CODE).then_some((code, 1))
    }

    fn encode(&self, value: &[u8], out: &mut Vec<u8>) {
        let mut pos = 0;
        while pos < value.len() {
            match self.find(&value[pos..]) {
                Some((code, len)) => {
                    out.push(code as u8);
                    pos += len;
                }
                None => {
                    out.extend_from_slice(&[ESCAPE, value[pos]]);
                    pos += 1;
                }
            }
        }
    }

    fn symbol_of(&self, id: u16) -> Symbol {
        if id >= LITERAL {
            Symbol::literal((id - LITERAL) as u8)
        } else {
            self.symbols[id as usize]
        }
    }
}

/// Evenly spaced windows, at most `SAMPLE_BYTES` in total. No window crosses a segment end.
fn sample(payload: &[u8], ends: &[usize]) -> Vec<Range<usize>> {
    let windows: Vec<Range<usize>> = if payload.len() <= SAMPLE_BYTES {
        std::iter::once(0..payload.len()).collect()
    } else {
        let n = SAMPLE_BYTES / SAMPLE_WINDOW;
        (0..n)
            .map(|i| i * (payload.len() - SAMPLE_WINDOW) / (n - 1))
            .map(|start| start..start + SAMPLE_WINDOW)
            .collect()
    };
    let mut parts = Vec::new();
    for w in windows {
        let mut start = w.start;
        let first = ends.partition_point(|&e| e <= start);
        for &end in &ends[first..] {
            parts.push(start..end.min(w.end));
            start = end;
            if end >= w.end {
                break;
            }
        }
    }
    parts
}

/// Trains on the segments that end at `ends`. The result depends only on the input bytes.
fn train(payload: &[u8], ends: &[usize]) -> Matcher {
    let parts = sample(payload, ends);
    let mut table = Matcher::new();
    for round in 0..ROUNDS {
        let last = round + 1 == ROUNDS;
        let mut counts = [0u32; 512];
        let mut pairs: Vec<u32> = Vec::new();
        for part in &parts {
            let bytes = &payload[part.clone()];
            let mut pos = 0;
            let mut prev: Option<u16> = None;
            while pos < bytes.len() {
                let literal = LITERAL + bytes[pos] as u16;
                let (id, len) = table.find(&bytes[pos..]).unwrap_or((literal, 1));
                counts[id as usize] += 1;
                if len > 1 {
                    counts[literal as usize] += 1;
                }
                if let (false, Some(p)) = (last, prev) {
                    pairs.push((p as u32) << 16 | id as u32);
                    if len > 1 {
                        pairs.push((p as u32) << 16 | literal as u32);
                    }
                }
                prev = Some(id);
                pos += len;
            }
        }

        let min_count = if last { 5 } else { 2 };
        let mut candidates: Vec<(Symbol, u64)> = Vec::new();
        for (id, &n) in counts.iter().enumerate() {
            if n >= min_count {
                let s = table.symbol_of(id as u16);
                // A missing single byte costs two bytes per use, so single bytes rank higher.
                let weight = if s.len == 1 { 8 } else { s.len as u64 };
                candidates.push((s, n as u64 * weight));
            }
        }
        pairs.sort_unstable();
        for run in pairs.chunk_by(|a, b| a == b) {
            let first = table.symbol_of((run[0] >> 16) as u16);
            if run.len() >= min_count as usize && first.len < 8 {
                let s = first.concat(table.symbol_of(run[0] as u16));
                candidates.push((s, run.len() as u64 * s.len as u64));
            }
        }
        candidates.sort_unstable();
        candidates.dedup_by(|next, kept| {
            let same = next.0 == kept.0;
            if same {
                kept.1 += next.1;
            }
            same
        });
        candidates.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

        table = Matcher::new();
        for (s, _) in candidates {
            if table.symbols.len() == MAX_SYMBOLS {
                break;
            }
            table.insert(s);
        }
    }
    // Sorted by length, the table needs 8 counts and no length per symbol.
    let mut symbols = table.symbols;
    symbols.sort_unstable();
    Matcher::from_symbols(&symbols)
}

// ============================================================================
// Column codec
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Layout {
    /// The lengths count value bytes, as in `RawSplit`.
    ByteLengths = 0,
    /// The lengths count codes, so a filter can find a value without decoding the ones before it.
    CodeLengths = 1,
}

/// Symbols never cross a value end. The stream is a layout byte, 8 counts of symbols per length, symbol bytes, lengths, code byte count, codes.
fn encode_stream(vals: &[&[u8]], layout: Layout, out: &mut Vec<u8>) {
    let payload = vals.concat();
    let mut end = 0;
    let ends: Vec<usize> = vals
        .iter()
        .map(|v| {
            end += v.len();
            end
        })
        .collect();
    let table = train(&payload, &ends);

    out.push(layout as u8);
    let mut histogram = [0u8; 8];
    for s in &table.symbols {
        histogram[s.len as usize - 1] += 1;
    }
    out.extend_from_slice(&histogram);
    for s in &table.symbols {
        out.extend_from_slice(&s.bytes());
    }

    let mut codes = Vec::with_capacity(payload.len() / 2);
    let lengths: Vec<i64> = vals
        .iter()
        .map(|v| {
            let start = codes.len();
            table.encode(v, &mut codes);
            match layout {
                Layout::ByteLengths => v.len() as i64,
                Layout::CodeLengths => (codes.len() - start) as i64,
            }
        })
        .collect();
    encode_i64_stream(&lengths, out);
    write_uvarint(codes.len() as u64, out);
    out.extend_from_slice(&codes);
}

struct Stream<'a> {
    layout: Layout,
    symbols: Vec<Symbol>,
    lengths: Vec<usize>,
    codes: &'a [u8],
}

fn corrupt<T>(msg: &str) -> Result<T> {
    Err(Error::Corruption(format!("FSST {msg}")))
}

fn parse_stream<'a>(buf: &'a [u8], pos: &mut usize, count: usize) -> Result<Stream<'a>> {
    let layout = match read_u8(buf, pos)? {
        0 => Layout::ByteLengths,
        1 => Layout::CodeLengths,
        _ => return corrupt("layout is unknown"),
    };
    let histogram = read_slice(buf, pos, 8)?;
    if histogram.iter().map(|&n| n as usize).sum::<usize>() > MAX_SYMBOLS {
        return corrupt("table has more than 255 symbols");
    }
    let mut symbols = Vec::with_capacity(MAX_SYMBOLS);
    for (i, &n) in histogram.iter().enumerate() {
        for _ in 0..n {
            symbols.push(Symbol {
                len: i as u8 + 1,
                val: load(read_slice(buf, pos, i + 1)?),
            });
        }
    }
    let lengths = decode_i64_stream(buf, pos, count)?
        .into_iter()
        .map(|n| usize::try_from(n).or_else(|_| corrupt("length is negative")))
        .collect::<Result<Vec<usize>>>()?;
    let code_len = usize::try_from(read_uvarint(buf, pos)?).or_else(|_| corrupt("code length"))?;
    let codes = read_slice(buf, pos, code_len)?;

    let total = lengths
        .iter()
        .try_fold(0usize, |sum, &n| sum.checked_add(n))
        .map_or_else(|| corrupt("lengths overflow"), Ok)?;
    // A code yields at most 8 bytes, so this bounds the output before anything allocates it.
    let fits = match layout {
        Layout::ByteLengths => total <= codes.len().saturating_mul(8),
        Layout::CodeLengths => total == codes.len(),
    };
    if !fits {
        return corrupt("lengths do not match the codes");
    }
    Ok(Stream {
        layout,
        symbols,
        lengths,
        codes,
    })
}

/// Returns the value bytes and the end of each value.
fn decode_stream(s: &Stream) -> Result<(Vec<u8>, Vec<usize>)> {
    let mut vals = [0u64; 256];
    let mut lens = [0u8; 256];
    for (code, sym) in s.symbols.iter().enumerate() {
        vals[code] = sym.val;
        lens[code] = sym.len;
    }
    let decode = |codes: &[u8], out: &mut Vec<u8>, at: &mut usize| -> Result<()> {
        let mut i = 0;
        while i < codes.len() {
            let code = codes[i] as usize;
            i += 1;
            if code == ESCAPE as usize {
                let Some(&byte) = codes.get(i) else {
                    return corrupt("escape has no literal byte");
                };
                i += 1;
                out[*at] = byte;
                *at += 1;
            } else if lens[code] == 0 {
                return corrupt("code has no symbol");
            } else {
                out[*at..*at + 8].copy_from_slice(&vals[code].to_le_bytes());
                *at += lens[code] as usize;
            }
        }
        Ok(())
    };

    // Every code can write 8 bytes, so one exact pass sizes the buffer first.
    let mut size = 0usize;
    let mut i = 0;
    while i < s.codes.len() {
        let code = s.codes[i];
        i += 1 + (code == ESCAPE) as usize;
        size += if code == ESCAPE { 1 } else { lens[code as usize] as usize };
    }
    let mut out = vec![0u8; size + 8];
    let mut at = 0;
    let mut ends = Vec::with_capacity(s.lengths.len());
    match s.layout {
        Layout::ByteLengths => {
            decode(s.codes, &mut out, &mut at)?;
            let mut end = 0;
            for &n in &s.lengths {
                end += n;
                ends.push(end);
            }
            if end != at {
                return corrupt("lengths do not match the decoded bytes");
            }
        }
        Layout::CodeLengths => {
            let mut start = 0;
            for &n in &s.lengths {
                decode(&s.codes[start..start + n], &mut out, &mut at)?;
                start += n;
                ends.push(at);
            }
        }
    }
    out.truncate(at);
    Ok((out, ends))
}

fn encode_fsst_column(values: &[Value], layout: Layout) -> Vec<u8> {
    let slices: Vec<&[u8]> = values
        .iter()
        .filter_map(|v| match v {
            Value::Text(s) => Some(s.as_bytes()),
            Value::Blob(b) => Some(b.as_slice()),
            _ => None,
        })
        .collect();
    let mut out = Vec::new();
    if slices.is_empty() {
        out.push(1);
    } else if slices.len() == values.len() {
        out.push(0);
    } else {
        out.push(2);
        out.resize(1 + values.len().div_ceil(8), 0);
        for (i, v) in values.iter().enumerate() {
            out[1 + (i >> 3)] |= (!v.is_null() as u8) << (i & 7);
        }
    }
    if !slices.is_empty() {
        encode_stream(&slices, layout, &mut out);
    }
    out
}

fn read_validity(buf: &[u8], pos: &mut usize, rows: usize) -> Result<(Option<Vec<bool>>, usize)> {
    Ok(match read_u8(buf, pos)? {
        0 => (None, rows),
        1 => (Some(vec![false; rows]), 0),
        2 => {
            let bits = read_slice(buf, pos, rows.div_ceil(8))?;
            let valid: Vec<bool> = (0..rows).map(|i| bits[i >> 3] >> (i & 7) & 1 == 1).collect();
            let count = valid.iter().filter(|&&v| v).count();
            (Some(valid), count)
        }
        _ => return corrupt("validity mode is unknown"),
    })
}

fn decode_fsst_column(col_type: ColumnType, buf: &[u8], rows: usize) -> Result<ColumnVector> {
    let mut pos = 0;
    let (valid, count) = read_validity(buf, &mut pos, rows)?;
    let (bytes, ends) = if count == 0 {
        (Vec::new(), Vec::new())
    } else {
        decode_stream(&parse_stream(buf, &mut pos, count)?)?
    };
    if pos != buf.len() {
        return corrupt("column has trailing bytes");
    }
    let mut offsets = Vec::with_capacity(rows + 1);
    offsets.push(0);
    if let Some(valid) = &valid {
        let mut ends = ends.into_iter();
        for &v in valid {
            let previous = offsets[offsets.len() - 1];
            offsets.push(if v { ends.next().unwrap() } else { previous });
        }
    } else {
        offsets.extend(ends);
    }
    if col_type == ColumnType::Blob {
        let data = offsets.windows(2).map(|w| bytes[w[0]..w[1]].to_vec()).collect();
        return Ok(ColumnVector::Blob { data, valid });
    }
    let text = String::from_utf8(bytes).or_else(|_| corrupt("text is not UTF-8"))?;
    if offsets.iter().any(|&o| !text.is_char_boundary(o)) {
        return corrupt("value ends inside a code point");
    }
    Ok(ColumnVector::Text {
        data: TextBuffer::from_raw_parts(text, offsets),
        valid,
    })
}

/// Counts equal values without decoding them. The encoder is deterministic, so equal values of a
/// page have equal codes. A real decoder would have to reject codes from another encoder.
fn count_equal_codes(buf: &[u8], rows: usize, needle: &str) -> Result<usize> {
    let mut pos = 0;
    let (_, count) = read_validity(buf, &mut pos, rows)?;
    let s = parse_stream(buf, &mut pos, count)?;
    assert_eq!(s.layout, Layout::CodeLengths);
    let mut wanted = Vec::new();
    Matcher::from_symbols(&s.symbols).encode(needle.as_bytes(), &mut wanted);
    let mut start = 0;
    let mut hits = 0;
    for &n in &s.lengths {
        hits += (s.codes[start..start + n] == wanted[..]) as usize;
        start += n;
    }
    Ok(hits)
}

// ============================================================================
// Round-trip and corruption tests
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

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

fn texts(vals: &[&str]) -> Vec<Value> {
    vals.iter().map(|s| Value::Text(s.to_string())).collect()
}

/// `Value` has no `PartialEq`. Its tagged bytes are exact.
fn same(a: &Value, b: &Value) -> bool {
    let bytes = |v: &Value| {
        let mut out = Vec::new();
        v.write_binary(&mut out);
        out
    };
    bytes(a) == bytes(b)
}

fn assert_round_trip(col_type: ColumnType, values: &[Value]) {
    for layout in [Layout::ByteLengths, Layout::CodeLengths] {
        let encoded = encode_fsst_column(values, layout);
        assert_eq!(encoded, encode_fsst_column(values, layout), "training is deterministic");
        let decoded = decode_fsst_column(col_type, &encoded, values.len()).unwrap();
        assert_eq!(decoded.len(), values.len());
        for (i, v) in values.iter().enumerate() {
            assert!(same(&decoded.get_value(i), v), "{layout:?} row {i}");
        }
    }
}

#[test]
fn round_trips_multilingual_empty_nul_null_and_long_values() {
    let mut rng = Rng(32);
    let pieces = [
        "olá, coração ", "naïve façade ", "Привет, мир ", "日本語のテキスト", "中文字符 ", "한국어 ",
        "العربية ", "हिन्दी ", "👩‍👩‍👧‍👦🏽", "e\u{301}", "\0", "\0\0a\0", "plain ascii ", "\u{10FFFF}", "",
    ];
    let mut values: Vec<Value> = Vec::new();
    for i in 0..3000 {
        values.push(match i % 7 {
            0 => Value::Null,
            1 => Value::Text(String::new()),
            _ => {
                let n = rng.below(12);
                Value::Text((0..n).map(|_| rng.pick(&pieces)).collect())
            }
        });
    }
    values.push(Value::Text("ação/日本/".repeat(150_000)));
    values.push(Value::Text("\0".repeat(70_000)));
    assert_round_trip(ColumnType::Text, &values);

    for edge in [
        vec![Value::Null; 9],
        texts(&["", "", ""]),
        texts(&["\0"]),
        texts(&["x"]),
        vec![Value::Null, Value::Text(String::new()), Value::Null],
        vec![Value::Text("ab".repeat(20_000))],
    ] {
        assert_round_trip(ColumnType::Text, &edge);
    }
}

#[test]
fn round_trips_code_points_split_across_symbols() {
    // All of these share the lead bytes E3 81, so training cuts code points.
    let mut rng = Rng(7);
    let values: Vec<Value> = (0..2000)
        .map(|_| {
            let s = (0..9).map(|_| char::from_u32(0x3041 + rng.below(63) as u32).unwrap());
            Value::Text(s.collect())
        })
        .collect();
    for layout in [Layout::ByteLengths, Layout::CodeLengths] {
        let encoded = encode_fsst_column(&values, layout);
        let stream = parse_stream(&encoded, &mut 1, values.len()).unwrap();
        let split = |s: &&Symbol| std::str::from_utf8(&s.bytes()).is_err();
        assert!(stream.symbols.iter().filter(split).count() > 10);
    }
    assert_round_trip(ColumnType::Text, &values);
}

#[test]
fn round_trips_blobs_with_any_bytes() {
    let mut rng = Rng(9);
    let mut values: Vec<Value> = (0..500)
        .map(|_| Value::Blob((0..rng.below(80)).map(|_| rng.next() as u8).collect()))
        .collect();
    values.push(Value::Null);
    values.push(Value::Blob(vec![ESCAPE; 5000]));
    values.push(Value::Blob((0..=255).cycle().take(40_000).collect()));
    assert_round_trip(ColumnType::Blob, &values);
}

#[test]
fn equal_codes_match_equal_values() {
    let values: Vec<Value> = (0..4000)
        .map(|i| Value::Text(format!("/api/v1/orders/{}", i % 1000)))
        .collect();
    let encoded = encode_fsst_column(&values, Layout::CodeLengths);
    assert_eq!(count_equal_codes(&encoded, 4000, "/api/v1/orders/77").unwrap(), 4);
    assert_eq!(count_equal_codes(&encoded, 4000, "/api/v1/orders/x").unwrap(), 0);
}

/// One all-valid column with the symbols "ab" and 0xC3.
fn crafted(layout: u8, lengths: &[i64], codes: &[u8]) -> Vec<u8> {
    let mut out = vec![0, layout, 1, 1, 0, 0, 0, 0, 0, 0, 0xC3, b'a', b'b'];
    encode_i64_stream(lengths, &mut out);
    write_uvarint(codes.len() as u64, &mut out);
    out.extend_from_slice(codes);
    out
}

#[test]
fn rejects_malformed_streams() {
    let text = |buf: &[u8], rows| decode_fsst_column(ColumnType::Text, buf, rows);
    let good = text(&crafted(0, &[2, 3], &[1, 1, ESCAPE, b'z']), 2).unwrap();
    assert!(same(&good.get_value(1), &Value::Text("abz".into())));

    let cases: Vec<(&str, Vec<u8>, usize)> = vec![
        ("unknown symbol", crafted(0, &[2], &[2]), 1),
        ("truncated escape", crafted(0, &[2], &[1, ESCAPE]), 1),
        ("escape cut by a value end", crafted(1, &[1, 1], &[ESCAPE, 1]), 2),
        ("negative length", crafted(0, &[-2, 4], &[1]), 2),
        ("length overflow", crafted(0, &[i64::MAX, i64::MAX, 4], &[1]), 3),
        ("lengths beyond the codes", crafted(0, &[1 << 40], &[1]), 1),
        ("lengths beyond the output", crafted(0, &[3], &[1]), 1),
        ("lengths below the output", crafted(0, &[1], &[1]), 1),
        ("code lengths beyond the codes", crafted(1, &[2], &[1]), 1),
        ("invalid UTF-8", crafted(0, &[1], &[0]), 1),
        ("value end inside a code point", crafted(0, &[1, 1], &[0, ESCAPE, 0xA9]), 2),
        ("unknown layout", crafted(2, &[2], &[1]), 1),
        ("trailing byte", [crafted(0, &[2], &[1]), vec![0]].concat(), 1),
    ];
    for (name, buf, rows) in cases {
        assert!(matches!(text(&buf, rows), Err(Error::Corruption(_))), "{name}");
    }
    let mut too_many = crafted(0, &[2], &[1]);
    too_many[2..4].fill(200);
    assert!(matches!(text(&too_many, 1), Err(Error::Corruption(_))));
    let blob = decode_fsst_column(ColumnType::Blob, &crafted(0, &[1], &[0]), 1).unwrap();
    assert!(same(&blob.get_value(0), &Value::Blob(vec![0xC3])), "a blob keeps any bytes");
}

#[test]
fn damaged_streams_never_panic() {
    let mut rng = Rng(1);
    let mut values: Vec<Value> = (0..200)
        .map(|i| Value::Text(format!("héllo/{i}/日本/{}", i * 31)))
        .collect();
    values[5] = Value::Null;
    for layout in [Layout::ByteLengths, Layout::CodeLengths] {
        let good = encode_fsst_column(&values, layout);
        for cut in 0..good.len() {
            assert!(decode_fsst_column(ColumnType::Text, &good[..cut], 200).is_err());
        }
        for _ in 0..20_000 {
            let mut bad = good.clone();
            for _ in 0..1 + rng.below(4) {
                let at = rng.below(bad.len());
                bad[at] = rng.next() as u8;
            }
            let _ = decode_fsst_column(ColumnType::Text, &bad, 200);
            let _ = decode_fsst_column(ColumnType::Blob, &bad, 200);
        }
    }
}

// ============================================================================
// Measurement
// ============================================================================

struct CountingAlloc;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes to `System` unchanged. The counters do not affect the memory.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, l: MemLayout) -> *mut u8 {
        PEAK.fetch_max(LIVE.fetch_add(l.size(), Relaxed) + l.size(), Relaxed);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: MemLayout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        System.dealloc(p, l)
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

/// Peak heap bytes that `f` adds. Valid only while no other test runs.
fn peak_heap<T>(f: impl FnOnce() -> T) -> usize {
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    black_box(f());
    PEAK.load(Relaxed) - before
}

const ROWS: usize = DEFAULT_PAGE_ROWS * 4;
const WORDS: [&str; 40] = [
    "summer", "garden", "wireless", "kitchen", "leather", "running", "classic", "vintage", "metal",
    "portable", "guide", "review", "travel", "winter", "camera", "budget", "wooden", "ceramic",
    "organic", "outdoor", "battery", "charger", "lamp", "table", "chair", "jacket", "shoes",
    "bottle", "coffee", "bicycle", "monitor", "keyboard", "speaker", "blanket", "backpack",
    "mirror", "folding", "electric", "cotton", "adjustable",
];

fn url(r: &mut Rng) -> String {
    let host = format!("{}{}", r.pick(&WORDS), r.pick(&["-shop", "store", "", "hub", "-online"]));
    let sub = r.pick(&["www.", "shop.", "m.", "api.", ""]);
    let tld = r.pick(&["com", "net", "org", "io", "co.uk", "pt"]);
    let section = r.pick(&["products", "blog", "category/home", "search", "user/reviews", "help"]);
    let slug = [r.pick(&WORDS), r.pick(&WORDS), r.pick(&WORDS)].join("-");
    let id = r.below(10_000_000);
    let mut s = format!("https://{sub}{host}.{tld}/{section}/{slug}-{id}");
    if r.below(2) == 0 {
        let source = r.pick(&["newsletter", "google", "social", "partner"]);
        let _ = write!(s, "?utm_source={source}&utm_medium=email&session={:016x}", r.next());
    }
    s
}

fn log_line(r: &mut Rng, ms: &mut u64) -> String {
    *ms += r.below(900) as u64;
    let (h, m, s, frac) = (*ms / 3_600_000 % 24, *ms / 60_000 % 60, *ms / 1000 % 60, *ms % 1000);
    let day = 1 + *ms / 86_400_000;
    let mut line = format!("2026-12-{day:02}T{h:02}:{m:02}:{s:02}.{frac:03}Z ");
    let worker = r.below(16);
    let id = r.next();
    let _ = match r.below(4) {
        0 | 1 => write!(
            line,
            "INFO  [worker-{worker}] http.server: request completed method={} path=/api/v1/{}/{} \
             status={} duration_ms={}.{} request_id={id:016x}",
            r.pick(&["GET", "POST", "PUT"]),
            r.pick(&["orders", "users", "invoices", "sessions"]),
            r.below(100_000),
            r.pick(&["200", "200", "201", "404", "500"]),
            r.below(800),
            r.below(10),
        ),
        2 => write!(
            line,
            "DEBUG [worker-{worker}] db.pool: acquired connection id={} wait_us={} active={} idle={}",
            r.below(64),
            r.below(5000),
            r.below(32),
            r.below(32),
        ),
        _ => write!(
            line,
            "WARN  [worker-{worker}] cache.redis: key user:{}:profile expired, reloading from \
             primary trace={id:016x} attempt={}",
            r.below(1_000_000),
            1 + r.below(3),
        ),
    };
    line
}

fn uuid(r: &mut Rng) -> String {
    let (a, b) = (r.next(), r.next());
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        a >> 32,
        a >> 16 & 0xFFFF,
        a & 0xFFF,
        0x8000 | b >> 48 & 0x3FFF,
        b & 0xFFFF_FFFF_FFFF
    )
}

fn random_string(r: &mut Rng) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    (0..16 + r.below(49)).map(|_| CHARS[r.below(62)] as char).collect()
}

/// Unique lines of this crate's sources, the one real text here.
fn source_lines() -> Vec<String> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.retain(|f| f.extension().is_some_and(|e| e == "rs"));
    files.sort();
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    for f in files {
        for line in std::fs::read_to_string(f).unwrap().lines() {
            if seen.insert(line.to_string()) {
                lines.push(line.to_string());
            }
        }
    }
    lines
}

/// The first unique lines of each file in `EXP32_FILES`, separated by `;`, to measure real data.
fn external_files() -> Vec<(String, Vec<String>)> {
    let paths = std::env::var("EXP32_FILES").unwrap_or_default();
    paths
        .split(';')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let text = String::from_utf8_lossy(&std::fs::read(p).unwrap()).into_owned();
            let mut seen = HashSet::new();
            let lines = text.lines().filter(|l| seen.insert(*l)).take(ROWS);
            let name = std::path::Path::new(p).file_stem().unwrap().to_string_lossy();
            (name.into_owned(), lines.map(str::to_string).collect())
        })
        .collect()
}

fn datasets() -> Vec<(String, Vec<String>)> {
    let mut r = Rng(2026);
    let mut ms = 0;
    let labels: Vec<String> = (0..500)
        .map(|i| format!("{} / {} / {i}", r.pick(&WORDS), r.pick(&WORDS)))
        .collect();
    let mut sets = vec![
        ("unique URLs".to_string(), (0..ROWS).map(|_| url(&mut r)).collect()),
        ("log lines".to_string(), (0..ROWS).map(|_| log_line(&mut r, &mut ms)).collect()),
        ("source lines".to_string(), source_lines()),
        ("categories".to_string(), (0..ROWS).map(|_| labels[r.below(500)].clone()).collect()),
        ("UUIDs".to_string(), (0..ROWS).map(|_| uuid(&mut r)).collect()),
        ("random strings".to_string(), (0..ROWS).map(|_| random_string(&mut r)).collect()),
    ];
    sets.extend(external_files());
    sets
}

const PROFILES: [(&str, CompressionProfile); 4] = [
    ("Fast", CompressionProfile::Fast),
    ("Balanced", CompressionProfile::Balanced),
    ("Max", CompressionProfile::Max),
    ("None", CompressionProfile::None),
];

fn chunk_of(raw: &[u8], profile: CompressionProfile) -> (ColumnChunkMeta, Vec<u8>) {
    let (algo, stored) = compress_bytes(raw, profile).unwrap();
    let meta = ColumnChunkMeta {
        algo,
        raw_len: raw.len() as u32,
        stored_len: stored.len() as u32,
        crc32: crc32fast::hash(&stored),
        rel_offset: 0,
    };
    (meta, stored)
}

fn encode_current(values: &[Value], profile: CompressionProfile) -> (ColumnChunkMeta, Vec<u8>) {
    let mut raw = Vec::new();
    encode_column(ColumnType::Text, values, &mut raw).unwrap();
    chunk_of(&raw, profile)
}

fn encode_fsst(
    values: &[Value],
    layout: Layout,
    profile: CompressionProfile,
) -> (ColumnChunkMeta, Vec<u8>) {
    chunk_of(&encode_fsst_column(values, layout), profile)
}

fn fsst_raw<'a>(chunk: &'a (ColumnChunkMeta, Vec<u8>)) -> std::borrow::Cow<'a, [u8]> {
    assert_eq!(crc32fast::hash(&chunk.1), chunk.0.crc32);
    decompress_bytes_cow(&chunk.1, chunk.0.algo, chunk.0.raw_len as usize).unwrap()
}

/// Length of the page with its text chunk replaced, header varints included.
fn page_len_with(page: &EncodedPaxPage, text: &ColumnChunkMeta) -> usize {
    let header_len = u32::from_le_bytes(page.stored_bytes[..4].try_into().unwrap()) as usize;
    let mut header = PaxHeader::parse_bytes(&page.stored_bytes[8..8 + header_len]).unwrap();
    let old = header.col_chunks[0].stored_len as usize;
    header.col_chunks[0] = *text;
    let mut new_header = Vec::new();
    header.write_bytes(&mut new_header);
    page.stored_bytes.len() - header_len - old + new_header.len() + text.stored_len as usize
}

fn text_db(path: &std::path::Path, profile: CompressionProfile, rows: &[String]) -> Database {
    let options = DbOptions {
        compression: profile,
        page_rows: DEFAULT_PAGE_ROWS,
        parallel_workers: 1,
        ..Default::default()
    };
    let mut db = Database::open_with_options(path, options).unwrap();
    if !rows.is_empty() {
        db.execute("CREATE TABLE t (v TEXT)").unwrap();
        let batch = rows.iter().map(|s| vec![Value::Text(s.clone())]).collect();
        db.bulk_insert("t", batch).unwrap();
        db.vacuum().unwrap();
    }
    db
}

/// Measured size of a vacuumed one-column database, then the same file with every text chunk
/// swapped for each FSST layout and for the smaller of current and FSST per page.
fn file_sizes(dir: &std::path::Path, profile: CompressionProfile, rows: &[String]) -> [usize; 4] {
    let path = dir.join("sizes.sqdb");
    let mut db = text_db(&path, profile, rows);
    let live = db.scan_all("t").unwrap();
    let schema = db.table_schema("t").unwrap().clone();
    drop(db);
    let file = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let mut sizes = [file.len(); 4];
    let mut at = 1024;
    for rows in live.chunks(DEFAULT_PAGE_ROWS) {
        let page = encode_pax_page(&schema, rows, profile).unwrap();
        let len = page.stored_bytes.len();
        assert!(file[at..at + len] == page.stored_bytes, "page differs from the file");
        at += len;
        let values: Vec<Value> = rows.iter().map(|r| r.values[0].clone()).collect();
        let bytes = page_len_with(&page, &encode_fsst(&values, Layout::ByteLengths, profile).0);
        let codes = page_len_with(&page, &encode_fsst(&values, Layout::CodeLengths, profile).0);
        for (size, new) in sizes[1..].iter_mut().zip([bytes, codes, bytes.min(codes).min(len)]) {
            *size = *size - len + new;
        }
    }
    sizes
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

/// CPU cycles of this thread, so time that other processes take does not count.
#[cfg(windows)]
fn cycles() -> u64 {
    extern "system" {
        fn GetCurrentThread() -> isize;
        fn QueryThreadCycleTime(thread: isize, cycles: *mut u64) -> i32;
    }
    let mut n = 0;
    // SAFETY: the pseudo handle is always valid and `n` outlives the call.
    assert_ne!(unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut n) }, 0);
    n
}

#[cfg(not(windows))]
fn cycles() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// The highest rate over short spins is the one without preemption.
fn cycles_per_ms() -> f64 {
    static RATE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *RATE.get_or_init(|| {
        let spin = |_| {
            let (c, t) = (cycles(), Instant::now());
            while t.elapsed().as_micros() < 2000 {}
            (cycles() - c) as f64 / (t.elapsed().as_secs_f64() * 1e3)
        };
        (0..50).map(spin).fold(0.0, f64::max)
    })
}

/// Runs all variants in turn, `reps` times. Returns the median milliseconds of the first and
/// "median [p10-p90]" of the per-round ratio to it for the others.
fn interleaved(reps: usize, variants: &mut [&mut dyn FnMut()]) -> (f64, Vec<String>) {
    let rate = cycles_per_ms();
    let mut times = vec![Vec::with_capacity(reps); variants.len()];
    for rep in 0..reps + 1 {
        for i in 0..variants.len() {
            let i = (i + rep) % variants.len();
            let start = cycles();
            variants[i]();
            let ms = (cycles() - start) as f64 / rate;
            if rep > 0 {
                times[i].push(ms);
            }
        }
    }
    let ratios = times[1..]
        .iter()
        .map(|t| {
            let mut r: Vec<f64> = t.iter().zip(&times[0]).map(|(a, b)| a / b).collect();
            r.sort_by(f64::total_cmp);
            let (mid, lo, hi) = (percentile(&r, 0.5), percentile(&r, 0.1), percentile(&r, 0.9));
            format!("{mid:.2}x [{lo:.2}-{hi:.2}]")
        })
        .collect();
    times[0].sort_by(f64::total_cmp);
    (percentile(&times[0], 0.5), ratios)
}

fn count_matching(v: &ColumnVector, test: impl Fn(&str) -> bool) -> usize {
    match v {
        ColumnVector::Text { data, .. } => {
            (0..data.len()).filter(|&i| test(data.as_str_at(i))).count()
        }
        ColumnVector::DictText { dict, codes, .. } => {
            let hit: Vec<bool> = (0..dict.len()).map(|i| test(dict.as_str_at(i))).collect();
            codes.iter().filter(|&&c| hit[c as usize]).count()
        }
        _ => unreachable!(),
    }
}

#[test]
#[ignore = "measurement, run alone in release mode"]
fn measure_final_file_sizes() {
    let dir = std::env::temp_dir().join(format!("squishdb-exp32-sizes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    println!("| Data | Order | Profile | Text bytes | Current file | FSST, byte lengths | FSST, code lengths | Smallest per page |");
    println!("|---|---|---|---:|---:|---:|---:|---:|");
    for (name, original) in datasets() {
        let mut clustered = original.clone();
        clustered.sort_unstable();
        for (order, rows) in [("original", &original), ("clustered", &clustered)] {
            let payload: usize = rows.iter().map(String::len).sum();
            for (profile_name, profile) in PROFILES {
                let [current, bytes, codes, best] = file_sizes(&dir, profile, rows);
                let cell = |n: usize| {
                    format!("{n} ({:+.1}%)", (n as f64 / current as f64 - 1.0) * 100.0)
                };
                println!(
                    "| {name} | {order} | {profile_name} | {payload} | {current} | {} | {} | {} |",
                    cell(bytes),
                    cell(codes),
                    cell(best)
                );
            }
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore = "measurement, run alone in release mode"]
fn measure_break_even_payload() {
    println!("| Data | Profile | Break-even payload | Rows | Change per page of 16, 64, 256, 1024, 4096, 16384 rows |");
    println!("|---|---|---:|---:|---|");
    for (name, rows) in datasets() {
        let values: Vec<Value> = rows.into_iter().map(Value::Text).collect();
        for (profile_name, profile) in PROFILES {
            let mut break_even = None;
            let mut trend = Vec::new();
            for shift in 2..=14 {
                let n = 1usize << shift;
                // Up to eight pages from the start, middle and end smooth out single pages.
                let pages: Vec<&[Value]> = values.chunks_exact(n).collect();
                let step = pages.len().div_ceil(8);
                let (mut current, mut fsst, mut payload, mut count) = (0, 0, 0, 0);
                for page in pages.into_iter().step_by(step) {
                    current += encode_current(page, profile).1.len();
                    fsst += encode_fsst(page, Layout::ByteLengths, profile).1.len();
                    payload += page
                        .iter()
                        .map(|v| if let Value::Text(s) = v { s.len() } else { 0 })
                        .sum::<usize>();
                    count += 1;
                }
                if fsst >= current {
                    break_even = None;
                } else if break_even.is_none() {
                    break_even = Some((payload / count, n));
                }
                if shift >= 4 && shift % 2 == 0 {
                    trend.push(format!("{:+.1}%", (fsst as f64 / current as f64 - 1.0) * 100.0));
                }
            }
            let (bytes, n) = break_even
                .map_or(("never".into(), "-".into()), |(b, n)| (b.to_string(), n.to_string()));
            println!("| {name} | {profile_name} | {bytes} | {n} | {} |", trend.join(", "));
        }
    }
}

#[test]
#[ignore = "measurement, run alone in release mode"]
fn measure_speed_and_memory() {
    const REPS: usize = 21;
    let mb = |bytes: usize, ms: f64| bytes as f64 / 1e3 / ms;
    let sets = datasets();

    println!("One page of {DEFAULT_PAGE_ROWS} rows, {REPS} rounds, thread CPU time. Ratios are FSST / current.");
    println!("| Data | Profile | Encode now MB/s | FSST encode | Decode now MB/s | FSST decode | `=` now ms | FSST `=` | FSST `=` on codes | `LIKE '%x%'` now ms | FSST `LIKE` |");
    println!("|---|---|---:|---|---:|---|---:|---|---|---:|---|");
    for (name, rows) in &sets {
        let page = &rows[..DEFAULT_PAGE_ROWS.min(rows.len())];
        let values: Vec<Value> = page.iter().cloned().map(Value::Text).collect();
        let n = values.len();
        let payload: usize = page.iter().map(String::len).sum();
        let needle = page[n / 2].as_str();
        // Eight characters from the middle of a value, moved to a character boundary.
        let mut chars = needle.chars().skip(needle.chars().count() / 2);
        let part: String = chars.by_ref().take(8).collect();
        for (profile_name, profile) in PROFILES {
            let now = encode_current(&values, profile);
            let by_byte = encode_fsst(&values, Layout::ByteLengths, profile);
            let by_code = encode_fsst(&values, Layout::CodeLengths, profile);
            let decode_now =
                || decode_column_chunk_vector(ColumnType::Text, &now.1, &now.0, n).unwrap();
            let decode_fsst =
                || decode_fsst_column(ColumnType::Text, &fsst_raw(&by_byte), n).unwrap();

            let equal = count_matching(&decode_now(), |s| s == needle);
            assert_eq!(count_matching(&decode_fsst(), |s| s == needle), equal);
            assert_eq!(count_equal_codes(&fsst_raw(&by_code), n, needle).unwrap(), equal);
            let like = count_matching(&decode_now(), |s| s.contains(&part));
            assert_eq!(count_matching(&decode_fsst(), |s| s.contains(&part)), like);

            let (enc_ms, enc) = interleaved(
                REPS,
                &mut [
                    &mut || drop(black_box(encode_current(&values, profile))),
                    &mut || drop(black_box(encode_fsst(&values, Layout::ByteLengths, profile))),
                ],
            );
            let (dec_ms, dec) = interleaved(
                REPS,
                &mut [
                    &mut || drop(black_box(decode_now())),
                    &mut || drop(black_box(decode_fsst())),
                ],
            );
            let (eq_ms, eq) = interleaved(
                REPS,
                &mut [
                    &mut || _ = black_box(count_matching(&decode_now(), |s| s == needle)),
                    &mut || _ = black_box(count_matching(&decode_fsst(), |s| s == needle)),
                    &mut || _ = black_box(count_equal_codes(&fsst_raw(&by_code), n, needle)),
                ],
            );
            let (like_ms, lk) = interleaved(
                REPS,
                &mut [
                    &mut || _ = black_box(count_matching(&decode_now(), |s| s.contains(&part))),
                    &mut || _ = black_box(count_matching(&decode_fsst(), |s| s.contains(&part))),
                ],
            );
            println!(
                "| {name} | {profile_name} | {:.0} | {} | {:.0} | {} | {eq_ms:.2} | {} | {} | {like_ms:.2} | {} |",
                mb(payload, enc_ms), enc[0], mb(payload, dec_ms), dec[0], eq[0], eq[1], lk[0]
            );
        }
    }

    println!("\n| Data | Page text bytes | Training ms | Training peak heap | FSST encode peak heap | Current encode peak heap | Symbols | Table bytes | Length bytes | Code bytes | Escaped literals |");
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for (name, rows) in &sets {
        let page = &rows[..DEFAULT_PAGE_ROWS.min(rows.len())];
        let values: Vec<Value> = page.iter().cloned().map(Value::Text).collect();
        let payload = page.concat().into_bytes();
        let mut end = 0;
        let ends: Vec<usize> = page
            .iter()
            .map(|s| {
                end += s.len();
                end
            })
            .collect();
        let (train_ms, _) =
            interleaved(REPS, &mut [&mut || drop(black_box(train(&payload, &ends)))]);
        let train_heap = peak_heap(|| train(&payload, &ends));
        let fsst_heap = peak_heap(|| encode_fsst_column(&values, Layout::ByteLengths));
        let now_heap = peak_heap(|| {
            let mut raw = Vec::new();
            encode_column(ColumnType::Text, &values, &mut raw).unwrap();
            raw
        });
        let column = encode_fsst_column(&values, Layout::ByteLengths);
        let stream = parse_stream(&column, &mut 1, values.len()).unwrap();
        let table = 8 + stream.symbols.iter().map(|s| s.len as usize).sum::<usize>();
        let codes = stream.codes.len();
        // The other bytes are the validity mode, the layout and a 3-byte code count.
        let lengths = column.len() - table - codes - 5;
        let mut escapes = 0;
        let mut i = 0;
        while i < codes {
            let escaped = (stream.codes[i] == ESCAPE) as usize;
            escapes += escaped;
            i += 1 + escaped;
        }
        println!(
            "| {name} | {} | {train_ms:.2} | {train_heap} | {fsst_heap} | {now_heap} | {} | {table} | {lengths} | {codes} | {escapes} |",
            payload.len(),
            stream.symbols.len()
        );
    }

    println!("\nSQL on the current codec, Balanced, {ROWS} rows, one worker, cold page cache:");
    let dir = std::env::temp_dir().join(format!("squishdb-exp32-speed-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("speed.sqdb");
    let urls = &sets[0].1;
    drop(text_db(&path, CompressionProfile::Balanced, urls));
    for sql in [
        format!("SELECT COUNT(*) FROM t WHERE v = '{}'", urls[40_000]),
        "SELECT COUNT(*) FROM t WHERE v LIKE '%garden-lamp%'".to_string(),
    ] {
        let mut ms: Vec<f64> = (0..REPS)
            .map(|_| {
                let mut db = text_db(&path, CompressionProfile::Balanced, &[]);
                let start = Instant::now();
                let result = db.execute(&sql).unwrap();
                let ms = start.elapsed().as_secs_f64() * 1e3;
                assert!(matches!(&result[0], QueryResult::Rows { rows, .. } if rows.len() == 1));
                ms
            })
            .collect();
        ms.sort_by(f64::total_cmp);
        println!("- `{sql}`: {:.2} ms [{:.2}-{:.2}]", percentile(&ms, 0.5), percentile(&ms, 0.1), percentile(&ms, 0.9));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore = "measurement, run alone in release mode"]
fn measure_against_brotli_quality() {
    let brotli = |raw: &[u8], quality: i32| {
        let params = brotli::enc::BrotliEncoderParams {
            quality,
            lgwin: 22,
            size_hint: raw.len(),
            ..Default::default()
        };
        let mut out = Vec::new();
        brotli::BrotliCompress(&mut &raw[..], &mut out, &params).unwrap();
        out.len()
    };
    const VARIANTS: [(bool, i32); 7] =
        [(false, 4), (false, 5), (false, 6), (false, 9), (true, 4), (true, 5), (true, 6)];
    println!("Text chunk bytes of the first page, and encode CPU time relative to quality 4 now.");
    println!("| Data | Now q4 | Now q5 | Now q6 | Now q9 | FSST q4 | FSST q5 | FSST q6 |");
    println!("|---|---:|---:|---:|---:|---:|---:|---:|");
    for (name, rows) in datasets() {
        let page = &rows[..DEFAULT_PAGE_ROWS.min(rows.len())];
        let values: Vec<Value> = page.iter().cloned().map(Value::Text).collect();
        let sizes = std::cell::Cell::new([0usize; VARIANTS.len()]);
        let run = |i: usize| {
            let (fsst, quality) = VARIANTS[i];
            let raw = if fsst {
                encode_fsst_column(&values, Layout::ByteLengths)
            } else {
                let mut raw = Vec::new();
                encode_column(ColumnType::Text, &values, &mut raw).unwrap();
                raw
            };
            let mut all = sizes.get();
            all[i] = brotli(&raw, quality);
            sizes.set(all);
        };
        let mut runs: Vec<_> = (0..VARIANTS.len()).map(|i| move || run(i)).collect();
        let mut refs: Vec<&mut dyn FnMut()> = runs.iter_mut().map(|f| f as _).collect();
        let (_, ratios) = interleaved(5, &mut refs);
        let sizes = sizes.get();
        print!("| {name} | {}", sizes[0]);
        for (size, ratio) in sizes[1..].iter().zip(ratios) {
            let change = (*size as f64 / sizes[0] as f64 - 1.0) * 100.0;
            print!(" | {change:+.1}%, {}", ratio.split(' ').next().unwrap());
        }
        println!(" |");
    }
}
