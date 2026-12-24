//! Experiment for issue #34: position lists instead of a validity bitmap for NULL-heavy columns.
//!
//! The layouts here are prototypes. No database file contains them. The decision and the measured
//! numbers are in `docs/experiments/34-sparse-validity.md`. Reproduce them with:
//!
//! ```text
//! cargo test --release --test experiment_34_sparse_validity -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Set `SQUISHDB_EXPERIMENT_CSV` to CSV paths separated by `;` to measure them as well.

use std::hint::black_box;
use std::path::PathBuf;
use std::time::Instant;

use squishdb::encoding::{
    decode_column, decode_column_vector, decode_i64_stream, encode_column, encode_column_refs,
    encode_i64_stream,
};
use squishdb::pax::{compress_bytes, decompress_bytes_cow, encode_pax_page, CompressionProfile, PaxHeader};
use squishdb::types::{read_slice, read_u8, read_uvarint, write_uvarint, ColumnType, Error, Result, Row, Value};
use squishdb::vector::{
    ColumnBatch, ColumnVector, TextBuffer, VecAggAcc, VecAggKind, VecFilter, VectorGroupTable,
};
use squishdb::{import_csv, CsvOptions, Database, DbOptions, QueryResult};

const PAGE: usize = 16_384;
const TYPES: [ColumnType; 4] = [ColumnType::Integer, ColumnType::Real, ColumnType::Text, ColumnType::Blob];
const PROFILES: [CompressionProfile; 4] = [
    CompressionProfile::None,
    CompressionProfile::Fast,
    CompressionProfile::Balanced,
    CompressionProfile::Max,
];

// ============================================================================
// Prototype layouts
// ============================================================================

/// How a mixed page stores its validity. All-valid and all-NULL pages keep modes 0 and 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// Shipped mode 2.
    Bitmap,
    /// Row count of the rarer kind, then its first position and the distance to each next one.
    Varint,
    /// Row count of the rarer kind, then its positions as a shipped integer stream.
    Packed,
}

const FORMS: [Form; 3] = [Form::Bitmap, Form::Varint, Form::Packed];

// Experiment-only mode bytes. The low bit says that the list names the NULL rows.
const VARINT: u8 = 0xE0;
const PACKED: u8 = 0xE2;
const LISTS_NULLS: u8 = 1;

/// The rows of a page that hold a value.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Rows {
    All,
    None,
    Valid(Vec<u32>),
    Null(Vec<u32>),
}

impl Rows {
    fn non_null(&self, n: usize) -> usize {
        match self {
            Rows::All => n,
            Rows::None => 0,
            Rows::Valid(p) => p.len(),
            Rows::Null(p) => n - p.len(),
        }
    }
}

fn corrupt(msg: &str) -> Error {
    Error::Corruption(msg.into())
}

fn encode_validity(valid: &[bool], form: Form) -> Vec<u8> {
    let n = valid.len();
    let non_null = valid.iter().filter(|&&v| v).count();
    if non_null == n {
        return vec![0];
    }
    if non_null == 0 {
        return vec![1];
    }
    if form == Form::Bitmap {
        let mut out = vec![0u8; 1 + n.div_ceil(8)];
        out[0] = 2;
        for (i, _) in valid.iter().enumerate().filter(|(_, &v)| v) {
            out[1 + (i >> 3)] |= 1 << (i & 7);
        }
        return out;
    }
    let list_nulls = non_null * 2 > n;
    let positions: Vec<i64> = (0..n).filter(|&i| valid[i] != list_nulls).map(|i| i as i64).collect();
    let base = if form == Form::Varint { VARINT } else { PACKED };
    let mut out = vec![base | list_nulls as u8];
    write_uvarint(positions.len() as u64, &mut out);
    if form == Form::Varint {
        let mut prev = 0;
        for p in positions {
            write_uvarint((p - prev) as u64, &mut out);
            prev = p;
        }
    } else {
        encode_i64_stream(&positions, &mut out);
    }
    out
}

/// The one decision both column encoders would use: the varint list if it has fewer raw bytes than
/// the bitmap, with mode, count and payload included. `Packed` never earned a place in it.
fn smallest_validity(valid: &[bool]) -> Vec<u8> {
    [Form::Bitmap, Form::Varint].map(|f| encode_validity(valid, f)).into_iter().min_by_key(Vec::len).unwrap()
}

fn decode_validity(buf: &[u8], pos: &mut usize, n: usize) -> Result<Rows> {
    let mode = read_u8(buf, pos)?;
    match mode {
        0 => return Ok(Rows::All),
        1 => return Ok(Rows::None),
        2 => return bitmap_rows(read_slice(buf, pos, n.div_ceil(8))?, n),
        _ if mode & !LISTS_NULLS == VARINT || mode & !LISTS_NULLS == PACKED => {}
        _ => return Err(corrupt("invalid validity mode")),
    }
    let count = usize::try_from(read_uvarint(buf, pos)?).map_err(|_| corrupt("position count overflow"))?;
    if count == 0 || count >= n {
        return Err(corrupt("position count out of range"));
    }
    let mut out = Vec::with_capacity(count);
    let mut push = |p: u64| {
        if p >= n as u64 || out.last().is_some_and(|&last| p <= last as u64) {
            return Err(corrupt("positions must ascend and stay inside the page"));
        }
        out.push(p as u32);
        Ok(p)
    };
    if mode & !LISTS_NULLS == VARINT {
        let mut prev = 0u64;
        for _ in 0..count {
            let next = prev.checked_add(read_uvarint(buf, pos)?).ok_or_else(|| corrupt("position overflow"))?;
            prev = push(next)?;
        }
    } else {
        for p in decode_i64_stream(buf, pos, count)? {
            push(u64::try_from(p).map_err(|_| corrupt("negative position"))?)?;
        }
    }
    Ok(if mode & LISTS_NULLS == 0 { Rows::Valid(out) } else { Rows::Null(out) })
}

/// Reads the shipped bitmap 64 rows at a time and lists the rarer kind. It needs no new format,
/// so it separates the gain of a position list from the gain of a better bitmap reader.
fn bitmap_rows(bytes: &[u8], n: usize) -> Result<Rows> {
    let word = |i: usize| {
        let mut w = [0u8; 8];
        let part = &bytes[i * 8..bytes.len().min(i * 8 + 8)];
        w[..part.len()].copy_from_slice(part);
        let rows = (n - i * 64).min(64);
        (u64::from_le_bytes(w), u64::MAX >> (64 - rows))
    };
    let words = n.div_ceil(64);
    let ones: usize = (0..words).map(|i| { let (w, mask) = word(i); (w & mask).count_ones() as usize }).sum();
    let list_nulls = ones * 2 > n;
    let mut out = Vec::with_capacity(ones.min(n - ones));
    for i in 0..words {
        let (w, mask) = word(i);
        let mut rest = if list_nulls { !w & mask } else { w & mask };
        while rest != 0 {
            out.push((i * 64) as u32 + rest.trailing_zeros());
            rest &= rest - 1;
        }
    }
    Ok(if list_nulls { Rows::Null(out) } else { Rows::Valid(out) })
}

/// Spreads the stored values over the page and puts `fill` in the NULL rows.
fn scatter<T: Clone>(vals: Vec<T>, rows: &Rows, n: usize, fill: T) -> Vec<T> {
    match rows {
        Rows::All => vals,
        Rows::None => vec![fill; n],
        Rows::Valid(pos) => {
            let mut out = vec![fill; n];
            for (&p, v) in pos.iter().zip(vals) {
                out[p as usize] = v;
            }
            out
        }
        Rows::Null(pos) => {
            let mut out = Vec::with_capacity(n);
            let mut it = vals.into_iter();
            for &p in pos {
                let run = p as usize - out.len();
                out.extend(it.by_ref().take(run));
                out.push(fill.clone());
            }
            out.extend(it);
            out
        }
    }
}

fn valid_flags(rows: &Rows, n: usize) -> Option<Vec<bool>> {
    let (listed, start) = match rows {
        Rows::All => return None,
        Rows::None => return Some(vec![false; n]),
        Rows::Valid(p) => (p, false),
        Rows::Null(p) => (p, true),
    };
    let mut out = vec![start; n];
    listed.iter().for_each(|&p| out[p as usize] = !start);
    Some(out)
}

/// Decodes the stored values without room for the NULL rows. `positions[i]` is the row of value `i`.
fn decode_compact(ty: ColumnType, buf: &[u8], n: usize) -> Result<(Rows, ColumnVector)> {
    let mut pos = 0;
    let rows = decode_validity(buf, &mut pos, n)?;
    let count = rows.non_null(n);
    let vector = if ty == ColumnType::Integer && count > 0 {
        ColumnVector::Int64 { data: decode_i64_stream(buf, &mut pos, count)?, valid: None }
    } else {
        let mut stream = vec![if count == 0 { 1 } else { 0 }];
        stream.extend_from_slice(&buf[pos..]);
        decode_column_vector(ty, &stream, &mut 0, count)?
    };
    Ok((rows, vector))
}

/// Builds the `ColumnVector` that the engine works on today.
fn decode_expanded(ty: ColumnType, buf: &[u8], n: usize) -> Result<ColumnVector> {
    if buf.first().is_some_and(|&m| m < 2) {
        return decode_column_vector(ty, buf, &mut 0, n);
    }
    let (rows, compact) = decode_compact(ty, buf, n)?;
    let valid = valid_flags(&rows, n);
    Ok(match compact {
        ColumnVector::Int64 { data, .. } => ColumnVector::Int64 { data: scatter(data, &rows, n, 0), valid },
        ColumnVector::Float64 { data, .. } => ColumnVector::Float64 { data: scatter(data, &rows, n, 0.0), valid },
        ColumnVector::DictText { dict, codes, .. } => {
            ColumnVector::DictText { dict, codes: scatter(codes, &rows, n, 0), valid }
        }
        ColumnVector::Text { data, .. } => {
            let strings: Vec<&str> = (0..data.len()).map(|i| data.as_str_at(i)).collect();
            let mut out = TextBuffer::with_capacity(n, data.byte_len());
            scatter(strings, &rows, n, "").into_iter().for_each(|s| out.push(s));
            ColumnVector::Text { data: out, valid }
        }
        ColumnVector::Blob { data, .. } => ColumnVector::Blob { data: scatter(data, &rows, n, Vec::new()), valid },
    })
}

/// Row path: the counterpart of `decode_column`.
fn decode_rows(ty: ColumnType, buf: &[u8], n: usize) -> Result<Vec<Value>> {
    let mut pos = 0;
    let rows = decode_validity(buf, &mut pos, n)?;
    if rows == Rows::None {
        return Ok(vec![Value::Null; n]);
    }
    let mut stream = vec![0];
    stream.extend_from_slice(&buf[pos..]);
    let vals = decode_column(ty, &stream, &mut 0, rows.non_null(n))?;
    Ok(scatter(vals, &rows, n, Value::Null))
}

/// Swaps the validity part of a column chunk written by the shipped encoder.
fn with_validity(chunk: &[u8], n: usize, validity: &[u8]) -> Vec<u8> {
    let old = if chunk[0] == 2 { 1 + n.div_ceil(8) } else { 1 };
    [validity, &chunk[old..]].concat()
}

fn flags(vals: &[Value]) -> Vec<bool> {
    vals.iter().map(|v| !v.is_null()).collect()
}

fn encode_owned(ty: ColumnType, vals: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_column(ty, vals, &mut out).unwrap();
    out
}

fn encode_refs(ty: ColumnType, vals: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_column_refs(ty, &vals.iter().collect::<Vec<_>>(), &mut out).unwrap();
    out
}

// ============================================================================
// Data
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Random,
    /// Runs of up to 64 values, not aligned to a byte.
    Clustered,
    /// One run at the end of the page, as after `ADD COLUMN`.
    Tail,
    /// Every k-th row, as for a sensor that reports less often.
    Regular,
}

/// Exactly `round(n * null_rate)` NULLs. A rate strictly between 0 and 1 always gives a mixed page.
fn make_valid(n: usize, null_rate: f64, layout: Layout, rng: &mut Rng) -> Vec<bool> {
    let mut nulls = (n as f64 * null_rate).round() as usize;
    if null_rate > 0.0 && null_rate < 1.0 && n > 1 {
        nulls = nulls.clamp(1, n - 1);
    }
    let count = n - nulls;
    let order: Vec<usize> = match layout {
        Layout::Random => {
            let mut idx: Vec<usize> = (0..n).collect();
            for i in 0..count {
                let j = i + rng.below(n - i);
                idx.swap(i, j);
            }
            idx
        }
        Layout::Clustered => {
            let mut blocks: Vec<usize> = (0..n.div_ceil(64)).collect();
            for i in (1..blocks.len()).rev() {
                blocks.swap(i, rng.below(i + 1));
            }
            let shift = 29;
            blocks.iter().flat_map(|&b| b * 64..(b * 64 + 64).min(n)).map(|i| (i + shift) % n).collect()
        }
        Layout::Tail => (0..n).rev().collect(),
        Layout::Regular => (0..count).map(|i| i * n / count.max(1)).collect(),
    };
    let mut valid = vec![false; n];
    order[..count].iter().for_each(|&i| valid[i] = true);
    valid
}

/// `wide` gives values that do not compress. The others are small and repeat.
fn make_values(ty: ColumnType, valid: &[bool], wide: bool, rng: &mut Rng) -> Vec<Value> {
    valid
        .iter()
        .map(|&v| {
            let r = rng.next();
            match (v, ty) {
                (false, _) => Value::Null,
                (_, ColumnType::Integer) if wide => Value::Integer(r as i32 as i64),
                (_, ColumnType::Integer) => Value::Integer((r % 200) as i64 - 100),
                (_, ColumnType::Real) if wide => Value::Real((r as i32) as f64 / 1024.0),
                (_, ColumnType::Real) => Value::Real((r % 400) as f64 * 0.5 - 100.0),
                (_, ColumnType::Text) if wide => Value::Text(format!("{r:016x}")),
                (_, ColumnType::Text) => Value::Text(format!("state-{}", r % 12)),
                (_, ColumnType::Blob) => Value::Blob(r.to_le_bytes()[..if wide { 8 } else { 1 }].to_vec()),
            }
        })
        .collect()
}

// ============================================================================
// Tests
// ============================================================================

const NULL_RATES: [f64; 7] = [0.0, 0.01, 0.5, 0.9, 0.99, 0.999, 1.0];

fn assert_same_values(a: &[Value], b: &[Value], ctx: &str) {
    assert_eq!(a.len(), b.len(), "{ctx}");
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        assert!(x.exact_eq(y), "{ctx}: row {i}: {x:?} != {y:?}");
    }
}

/// Same variant, same bytes in the NULL rows, same flags. Every operator then sees the same input.
fn assert_same_vector(a: &ColumnVector, b: &ColumnVector, ctx: &str) {
    let text = |t: &TextBuffer| (0..t.len()).map(|i| t.as_str_at(i).to_owned()).collect::<Vec<_>>();
    use ColumnVector::*;
    let same = match (a, b) {
        (Int64 { data: x, valid: v }, Int64 { data: y, valid: w }) => x == y && v == w,
        (Float64 { data: x, valid: v }, Float64 { data: y, valid: w }) => {
            x.iter().map(|f| f.to_bits()).eq(y.iter().map(|f| f.to_bits())) && v == w
        }
        (DictText { dict: x, codes: c, valid: v }, DictText { dict: y, codes: d, valid: w }) => {
            text(x) == text(y) && c == d && v == w
        }
        (Text { data: x, valid: v }, Text { data: y, valid: w }) => text(x) == text(y) && v == w,
        (Blob { data: x, valid: v }, Blob { data: y, valid: w }) => x == y && v == w,
        _ => false,
    };
    assert!(same, "{ctx}: vectors differ");
}

fn aggregates(ty: ColumnType) -> Vec<VecAggKind> {
    let mut out = vec![VecAggKind::Count(0), VecAggKind::Min(0), VecAggKind::Max(0)];
    if matches!(ty, ColumnType::Integer | ColumnType::Real) {
        out.extend([VecAggKind::Sum(0), VecAggKind::Avg(0)]);
    }
    out
}

/// One filter per type that keeps some rows, as SQL and as the engine's compiled form.
fn filter(ty: ColumnType) -> Option<(&'static str, VecFilter)> {
    match ty {
        ColumnType::Integer => Some(("c > 0", VecFilter::GtInt(0, 0))),
        ColumnType::Real => Some(("c > 0.5", VecFilter::GtReal(0, 0.5))),
        ColumnType::Text => Some(("c >= 'state-3'", VecFilter::GeStr(0, "state-3".into()))),
        ColumnType::Blob => None,
    }
}

fn keeps(v: &Value, ty: ColumnType) -> bool {
    match (v, ty) {
        (Value::Integer(i), _) => *i > 0,
        (Value::Real(r), _) => *r > 0.5,
        (Value::Text(s), _) => s.as_str() >= "state-3",
        _ => false,
    }
}

fn vector_aggregates(ty: ColumnType, column: ColumnVector, filtered: Option<&VecFilter>) -> Vec<Value> {
    let row_count = column.len();
    let batch = ColumnBatch { row_count, rowids: (0..row_count as i64).collect(), columns: vec![Some(column)] };
    let mut table = VectorGroupTable::new(vec![], aggregates(ty));
    table.ingest_batch(&batch, &[], filtered).unwrap();
    table.into_groups().remove(0).1
}

/// Row-at-a-time reference. The test values are multiples of 0.5, so the sums are exact.
fn row_aggregates(ty: ColumnType, vals: &[Value]) -> Vec<Value> {
    let set: Vec<&Value> = vals.iter().filter(|v| !v.is_null()).collect();
    let pick = |v: Option<&&Value>| v.map_or(Value::Null, |v| (*v).clone());
    let mut out = vec![
        Value::Integer(set.len() as i64),
        pick(set.iter().min_by(|a, b| a.sql_cmp(b))),
        pick(set.iter().max_by(|a, b| a.sql_cmp(b))),
    ];
    if matches!(ty, ColumnType::Integer | ColumnType::Real) {
        let sum: f64 = set
            .iter()
            .map(|v| match v {
                Value::Integer(i) => *i as f64,
                Value::Real(r) => *r,
                _ => unreachable!(),
            })
            .sum();
        out.push(match ty {
            _ if set.is_empty() => Value::Null,
            ColumnType::Integer => Value::Integer(sum as i64),
            _ => Value::Real(sum),
        });
        out.push(if set.is_empty() { Value::Null } else { Value::Real(sum / set.len() as f64) });
    }
    out
}

#[test]
fn every_layout_round_trips_and_gives_the_same_query_results() {
    let mut rng = Rng(34);
    for n in [1usize, 7, 8, 9, 63, 65, 1003, 16_381] {
        for null_rate in NULL_RATES {
            for layout in [Layout::Random, Layout::Clustered, Layout::Tail] {
                for (ty, wide) in TYPES.into_iter().flat_map(|t| [(t, false), (t, true)]) {
                    let valid = make_valid(n, null_rate, layout, &mut rng);
                    let vals = make_values(ty, &valid, wide, &mut rng);
                    let shipped = encode_owned(ty, &vals);
                    assert_eq!(shipped, encode_refs(ty, &vals));
                    let old_vector = decode_column_vector(ty, &shipped, &mut 0, n).unwrap();
                    let kept: Vec<Value> = vals.iter().filter(|v| keeps(v, ty)).cloned().collect();

                    let mut candidates: Vec<Vec<u8>> = FORMS.map(|f| encode_validity(&valid, f)).into();
                    candidates.push(smallest_validity(&valid));
                    for validity in candidates {
                        let ctx = format!("n={n} nulls={null_rate} {layout:?} {ty:?} mode={}", validity[0]);
                        let chunk = with_validity(&shipped, n, &validity);
                        if validity[0] <= 2 {
                            assert_eq!(chunk, shipped, "{ctx}: the bitmap form is the shipped encoder");
                        }
                        // Projection, row path and vector path.
                        assert_same_values(&decode_rows(ty, &chunk, n).unwrap(), &vals, &ctx);
                        let vector = decode_expanded(ty, &chunk, n).unwrap();
                        assert_same_vector(&vector, &old_vector, &ctx);
                        let projected: Vec<Value> = (0..n).map(|i| vector.get_value(i)).collect();
                        assert_same_values(&projected, &vals, &ctx);

                        // COUNT, MIN, MAX, SUM and AVG, on the page and on the stored values alone.
                        let want = row_aggregates(ty, &vals);
                        let (rows, compact) = decode_compact(ty, &chunk, n).unwrap();
                        assert_eq!(rows.non_null(n), valid.iter().filter(|&&v| v).count());
                        assert_same_values(&vector_aggregates(ty, vector.clone(), None), &want, &ctx);
                        assert_same_values(&vector_aggregates(ty, compact.clone(), None), &want, &ctx);
                        if let Some((_, f)) = filter(ty) {
                            let want = row_aggregates(ty, &kept);
                            assert_same_values(&vector_aggregates(ty, vector, Some(&f)), &want, &ctx);
                            assert_same_values(&vector_aggregates(ty, compact, Some(&f)), &want, &ctx);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn sql_row_and_vector_paths_agree_on_null_heavy_columns() {
    let dir = std::env::temp_dir().join(format!("squishdb_exp34_sql_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let n = 1003;
    let mut rng = Rng(7);
    for (case, null_rate) in NULL_RATES.into_iter().enumerate() {
        for layout in [Layout::Random, Layout::Clustered] {
            let path = dir.join(format!("{case}_{layout:?}.sqdb"));
            let options = DbOptions { page_rows: 251, parallel_workers: 2, ..Default::default() };
            let mut db = Database::open_with_options(&path, options).unwrap();
            for ty in TYPES {
                let valid = make_valid(n, null_rate, layout, &mut rng);
                let vals = make_values(ty, &valid, false, &mut rng);
                db.execute(&format!("CREATE TABLE t{ty:?} (id INTEGER PRIMARY KEY, c {});", format!("{ty:?}").to_uppercase()))
                    .unwrap();
                let rows = vals.iter().enumerate().map(|(i, v)| vec![Value::Integer(i as i64), v.clone()]);
                db.insert_batch(&format!("t{ty:?}"), rows.collect()).unwrap();
                db.checkpoint().unwrap();

                let mut query = |sql: String| match db.execute(&sql).unwrap().pop() {
                    Some(QueryResult::Rows { rows, .. }) => rows,
                    Some(QueryResult::Message(plan)) => vec![vec![Value::Text(plan)]],
                    other => panic!("{sql}: {other:?}"),
                };
                let ctx = format!("nulls={null_rate} {layout:?} {ty:?}");
                let aggs = if aggregates(ty).len() == 5 {
                    "COUNT(c), MIN(c), MAX(c), SUM(c), AVG(c)"
                } else {
                    "COUNT(c), MIN(c), MAX(c)"
                };
                let kept: Vec<Value> = vals.iter().filter(|v| keeps(v, ty)).cloned().collect();
                let mut cases = vec![(String::new(), String::new(), vals.clone())];
                if let Some((sql, _)) = filter(ty) {
                    cases.push((format!("WHERE {sql}"), format!("AND {sql}"), kept));
                }
                for (vector_where, row_and, expected) in cases {
                    let want = row_aggregates(ty, &expected);
                    let vector_sql = format!("SELECT {aggs} FROM t{ty:?} {vector_where};");
                    // The vector engine does not compile `id + 0`, so this query takes the row path.
                    let row_sql = format!("SELECT {aggs} FROM t{ty:?} WHERE id + 0 >= 0 {row_and};");
                    for (sql, vectorized) in [(&vector_sql, true), (&row_sql, false)] {
                        let plan = query(format!("EXPLAIN {sql}"));
                        assert_eq!(format!("{plan:?}").contains("VECTORIZED COLUMNAR SCAN"), vectorized, "{sql}");
                    }
                    let vector = query(vector_sql);
                    let row = query(row_sql);
                    assert_same_values(&vector[0], &want, &ctx);
                    assert_same_values(&row[0], &want, &ctx);
                    let projected = query(format!("SELECT c FROM t{ty:?} {vector_where} ORDER BY id;"));
                    let projected: Vec<Value> = projected.into_iter().map(|mut r| r.remove(0)).collect();
                    assert_same_values(&projected, &expected, &ctx);
                }
            }
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn bad_position_lists_are_rejected() {
    let n = 100;
    let varint = |mode: u8, count: u64, deltas: &[u64]| {
        let mut b = vec![mode];
        write_uvarint(count, &mut b);
        deltas.iter().for_each(|&d| write_uvarint(d, &mut b));
        b
    };
    let packed = |count: u64, positions: &[i64]| {
        let mut b = vec![PACKED];
        write_uvarint(count, &mut b);
        encode_i64_stream(positions, &mut b);
        b
    };
    let decode = |b: &[u8]| decode_validity(b, &mut 0, n);

    assert_eq!(decode(&varint(VARINT, 3, &[0, 5, 94])).unwrap(), Rows::Valid(vec![0, 5, 99]));
    assert_eq!(decode(&packed(3, &[0, 5, 99])).unwrap(), Rows::Valid(vec![0, 5, 99]));
    for (what, bytes) in [
        ("repeated", varint(VARINT, 2, &[5, 0])),
        ("descending by wraparound", varint(VARINT, 2, &[5, u64::MAX])),
        ("out of range", varint(VARINT | LISTS_NULLS, 2, &[5, 95])),
        ("count 0", varint(VARINT, 0, &[])),
        ("count equal to the page", varint(VARINT, 100, &[1; 100])),
        ("huge count", varint(VARINT, u64::MAX, &[1])),
        ("fewer positions than the count", varint(VARINT, 3, &[1, 1])),
        ("packed repeated", packed(2, &[5, 5])),
        ("packed descending", packed(3, &[5, 9, 7])),
        ("packed out of range", packed(2, &[5, 100])),
        ("packed negative", packed(2, &[-1, 5])),
        ("unknown mode", varint(0xF0, 1, &[1])),
        ("empty", vec![]),
    ] {
        assert!(matches!(decode(&bytes), Err(Error::Corruption(_))), "{what}");
    }

    // No input may panic, and whatever decodes must be a valid list.
    let mut rng = Rng(99);
    for _ in 0..50_000 {
        let mut b: Vec<u8> = (0..rng.below(24)).map(|_| rng.next() as u8).collect();
        if let Some(m) = b.first_mut() {
            *m = VARINT | (*m & 3);
        }
        if let Ok(Rows::Valid(p) | Rows::Null(p)) = decode(&b) {
            assert!(!p.is_empty() && p.len() < n && (p[p.len() - 1] as usize) < n);
            assert!(p.windows(2).all(|w| w[0] < w[1]));
        }
    }
}

// ============================================================================
// Measurement
// ============================================================================

fn stored_len(raw: &[u8], profile: CompressionProfile) -> usize {
    compress_bytes(raw, profile).unwrap().1.len()
}

/// Stored bytes of one column chunk with the shipped bitmap, with the raw size rule, and with the
/// form that is smallest after compression. The last one is the lower bound for any rule.
fn chunk_sizes(shipped: &[u8], valid: &[bool], profile: CompressionProfile) -> [usize; 3] {
    let size = |v: Vec<u8>| stored_len(&with_validity(shipped, valid.len(), &v), profile);
    let bitmap = stored_len(shipped, profile);
    let all = FORMS.map(|f| size(encode_validity(valid, f)));
    assert_eq!(all[0], bitmap);
    [bitmap, size(smallest_validity(valid)), all.into_iter().min().unwrap()]
}

fn measure_columns() {
    println!("\n## Stored bytes per {PAGE}-row column chunk, mean of 6 pages");
    println!("validity = chunk minus the same values stored without NULLs. rule = varint list if its raw bytes are fewer. best = smallest stored form of the three.");
    println!("| NULLs | positions | values | profile | chunk, bitmap | validity, bitmap | validity, rule | validity, best | chunk change, rule | chunk change, best |");
    println!("|---|---|---|---|---|---|---|---|---|---|");
    let mut rng = Rng(1);
    for null_rate in [0.01, 0.5, 0.9, 0.99, 0.999] {
        for layout in [Layout::Random, Layout::Clustered, Layout::Tail, Layout::Regular] {
            for (label, columns) in [("wide", true), ("small", false)] {
                let mut sums = [[0usize; 4]; 4];
                for page in 0..6 {
                    let ty = TYPES[page % 3];
                    let valid = make_valid(PAGE, null_rate, layout, &mut rng);
                    let vals = make_values(ty, &valid, columns, &mut rng);
                    let shipped = encode_refs(ty, &vals);
                    let dense = with_validity(&shipped, PAGE, &[0]);
                    for (p, profile) in PROFILES.into_iter().enumerate() {
                        let [a, b, c] = chunk_sizes(&shipped, &valid, profile);
                        for (s, v) in sums[p].iter_mut().zip([a, b, c, stored_len(&dense, profile)]) {
                            *s += v;
                        }
                    }
                }
                for (profile, [bitmap, raw, best, dense]) in PROFILES.into_iter().zip(sums) {
                    let validity = |x: usize| (x as f64 - dense as f64) / 6.0;
                    let change = |x: usize| (x as f64 / bitmap as f64 - 1.0) * 100.0;
                    println!(
                        "| {}% | {layout:?} | {label} | {profile:?} | {:.0} | {:.0} | {:.0} | {:.0} | {:+.1}% | {:+.1}% |",
                        null_rate * 100.0, bitmap as f64 / 6.0, validity(bitmap), validity(raw), validity(best),
                        change(raw), change(best),
                    );
                }
            }
        }
    }
}

fn measure_break_even() {
    println!("\n## Break-even, random positions, wide integers, bytes saved per page (mean of 8 pages, min to max)");
    println!("| NULLs | list | None | Fast | Balanced | Max |");
    println!("|---|---|---|---|---|---|");
    let mut rng = Rng(2);
    for null_rate in [0.5, 0.8, 0.85, 0.9, 0.93, 0.95, 0.97, 0.98, 0.99, 0.995, 0.998, 0.999, 0.9995, 0.05, 0.02, 0.01, 0.001] {
        let mut saved = vec![vec![Vec::new(); 4]; 2];
        for _ in 0..8 {
            let valid = make_valid(PAGE, null_rate, Layout::Random, &mut rng);
            let vals = make_values(ColumnType::Integer, &valid, true, &mut rng);
            let shipped = encode_refs(ColumnType::Integer, &vals);
            for (row, form) in saved.iter_mut().zip([Form::Varint, Form::Packed]) {
                let list = with_validity(&shipped, PAGE, &encode_validity(&valid, form));
                for (cell, profile) in row.iter_mut().zip(PROFILES) {
                    cell.push(stored_len(&shipped, profile) as i64 - stored_len(&list, profile) as i64);
                }
            }
        }
        let show = |c: &Vec<i64>| {
            format!("{} ({} to {})", c.iter().sum::<i64>() / 8, c.iter().min().unwrap(), c.iter().max().unwrap())
        };
        for (row, form) in saved.iter().zip([Form::Varint, Form::Packed]) {
            let cells: Vec<String> = row.iter().map(show).collect();
            println!("| {}% | {form:?} | {} |", null_rate * 100.0, cells.join(" | "));
        }
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

/// Runs the variants in turn and prints each one as a ratio to the first of the same round.
fn ratios(rounds: usize, variants: &mut [&mut dyn FnMut()]) -> String {
    let mut times = vec![Vec::new(); variants.len()];
    for round in 0..rounds + 2 {
        for (v, t) in variants.iter_mut().zip(&mut times) {
            let start = Instant::now();
            v();
            if round >= 2 {
                t.push(start.elapsed().as_nanos() as f64);
            }
        }
    }
    let base = times[0].clone();
    let mut sorted = base.clone();
    sorted.sort_by(f64::total_cmp);
    let mut out = format!("{:.1}", percentile(&sorted, 0.5) / 1000.0 / 4.0);
    for t in &times[1..] {
        let mut r: Vec<f64> = t.iter().zip(&base).map(|(a, b)| a / b).collect();
        r.sort_by(f64::total_cmp);
        out += &format!(
            " | {:.2} ({:.2} to {:.2})",
            percentile(&r, 0.5), percentile(&r, 0.1), percentile(&r, 0.9)
        );
    }
    out
}

/// SUM over the vector the engine would use, so the consumer of the flags is part of the time.
fn sum(column: ColumnVector) -> Value {
    let row_count = column.len();
    let batch = ColumnBatch { row_count, rowids: Vec::new(), columns: vec![Some(column)] };
    let mut acc = VecAggAcc::new(VecAggKind::Sum(0));
    acc.update_batch_dense(VecAggKind::Sum(0), &batch);
    acc.finalize()
}

fn measure_cpu() {
    let ty = ColumnType::Integer;
    println!("\n## CPU, random positions, wide integers. Median ratio to the shipped code (p10 to p90)");
    println!("Read = decompress, decode and SUM one column chunk. List = raw size rule.");
    println!("| NULLs | profile | shipped read, us/page | bitmap by words, expanded | list, expanded | bitmap by words, values only | list, values only |");
    println!("|---|---|---|---|---|---|---|");
    let mut encode_lines = Vec::new();
    let mut rng = Rng(3);
    for null_rate in [0.01, 0.5, 0.9, 0.99, 0.999] {
        for profile in PROFILES {
            let pages: Vec<(Vec<bool>, Vec<Value>)> = (0..4)
                .map(|_| {
                    let valid = make_valid(PAGE, null_rate, Layout::Random, &mut rng);
                    let vals = make_values(ty, &valid, true, &mut rng);
                    (valid, vals)
                })
                .collect();
            let store = |raw: Vec<u8>| {
                let (algo, bytes) = compress_bytes(&raw, profile).unwrap();
                (algo, raw.len(), bytes)
            };
            let old: Vec<_> = pages.iter().map(|(_, v)| store(encode_refs(ty, v))).collect();
            let new: Vec<_> = pages
                .iter()
                .map(|(valid, v)| store(with_validity(&encode_refs(ty, v), PAGE, &smallest_validity(valid))))
                .collect();
            let run = |chunks: &[(_, usize, Vec<u8>)], decode: &dyn Fn(&[u8]) -> ColumnVector| {
                for (algo, raw_len, bytes) in chunks {
                    black_box(sum(decode(&decompress_bytes_cow(bytes, *algo, *raw_len).unwrap())));
                }
            };
            let shipped = |b: &[u8]| decode_column_vector(ty, b, &mut 0, PAGE).unwrap();
            let expanded = |b: &[u8]| decode_expanded(ty, b, PAGE).unwrap();
            let compact = |b: &[u8]| decode_compact(ty, b, PAGE).unwrap().1;
            let line = ratios(60, &mut [
                &mut || run(&old, &shipped),
                &mut || run(&old, &expanded),
                &mut || run(&new, &expanded),
                &mut || run(&old, &compact),
                &mut || run(&new, &compact),
            ]);
            println!("| {}% | {profile:?} | {line} |", null_rate * 100.0);

            let line = ratios(15, &mut [
                &mut || pages.iter().for_each(|(_, v)| { black_box(store(encode_refs(ty, v))); }),
                &mut || pages.iter().for_each(|(_, v)| {
                    black_box(store(with_validity(&encode_refs(ty, v), PAGE, &smallest_validity(&flags(v)))));
                }),
                &mut || pages.iter().for_each(|(_, v)| {
                    let chunk = encode_refs(ty, v);
                    let valid = flags(v);
                    for f in FORMS {
                        black_box(store(with_validity(&chunk, PAGE, &encode_validity(&valid, f))));
                    }
                }),
            ]);
            encode_lines.push(format!("| {}% | {profile:?} | {line} |", null_rate * 100.0));
        }
    }
    println!("\nEncode and compress one column chunk:");
    println!("| NULLs | profile | shipped, us/page | raw size rule | compress all three forms |");
    println!("|---|---|---|---|---|");
    encode_lines.iter().for_each(|l| println!("{l}"));
}

/// Bytes a page gains with another validity form, with its chunk headers. The shipped form must
/// reproduce the length that `encode_pax_page` stored.
fn page_change(schema: &squishdb::types::TableSchema, rows: &[Row], profile: CompressionProfile) -> (usize, [i64; 2]) {
    let page = encode_pax_page(schema, rows, profile).unwrap();
    let header_len = u32::from_le_bytes(page.stored_bytes[..4].try_into().unwrap()) as usize;
    let header = PaxHeader::parse_bytes(&page.stored_bytes[8..8 + header_len]).unwrap();
    let mut change = [0i64; 2];
    for (which, change) in change.iter_mut().enumerate() {
        let mut new = header.clone();
        for (c, def) in schema.columns.iter().enumerate() {
            let vals: Vec<Value> = rows.iter().map(|r| r.values[c].clone()).collect();
            let valid = flags(&vals);
            if header.col_chunks[c].stored_len == 0 || valid.iter().all(|&v| v) || valid.iter().all(|&v| !v) {
                continue;
            }
            let shipped = encode_refs(def.col_type, &vals);
            let sizes = chunk_sizes(&shipped, &valid, profile);
            assert_eq!(sizes[0], header.col_chunks[c].stored_len as usize);
            *change += sizes[1 + which] as i64 - sizes[0] as i64;
            new.col_chunks[c].stored_len = sizes[1 + which] as u32;
        }
        let mut bytes = Vec::new();
        new.write_bytes(&mut bytes);
        *change += bytes.len() as i64 - header_len as i64;
    }
    (page.stored_bytes.len(), change)
}

fn report_file(label: &str, db: &mut Database, profile: CompressionProfile) {
    db.vacuum().unwrap();
    let file = db.stats().unwrap().db_file_bytes as i64;
    let mut change = [0i64; 2];
    let mut worst = 0f64;
    for table in db.stats().unwrap().tables {
        let schema = db.table_schema(&table.name).unwrap().clone();
        let rows = db.scan_all(&table.name).unwrap();
        for c in 0..schema.columns.len() {
            let nulls = rows.iter().filter(|r| r.values[c].is_null()).count();
            if nulls < rows.len() {
                worst = worst.max(nulls as f64 / rows.len() as f64);
            }
        }
        let mut stored = 0;
        for page in rows.chunks(PAGE) {
            let (len, c) = page_change(&schema, page, profile);
            stored += len;
            change[0] += c[0];
            change[1] += c[1];
        }
        assert_eq!(stored as u64, table.stored_pax_bytes, "{label}: page boundaries differ");
    }
    println!(
        "| {label} | {:.1}% | {profile:?} | {file} | {} ({:+.2}%) | {} ({:+.2}%) |",
        worst * 100.0,
        file + change[0], change[0] as f64 / file as f64 * 100.0,
        file + change[1], change[1] as f64 / file as f64 * 100.0,
    );
}

fn measure_files() {
    println!("\n## Database file after VACUUM. The two list columns replace the chunk bytes and chunk headers of the real file");
    println!("| data | most NULLs in a column | profile | file, bitmap | file, raw size rule | file, smallest stored form |");
    println!("|---|---|---|---|---|---|");
    let dir = std::env::temp_dir().join(format!("squishdb_exp34_files_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let rows = 4 * PAGE;
    // (name, columns as (type, NULL rate, layout))
    use ColumnType::*;
    use Layout::*;
    let sparse = |rate: f64, layout: Layout| {
        TYPES[..3].iter().cycle().take(12).map(|&t| (t, rate, layout)).collect::<Vec<_>>()
    };
    let telemetry = vec![
        (Text, 0.0, Random), (Real, 0.0, Random), (Integer, 0.5, Random), (Real, 0.9, Clustered),
        (Text, 0.99, Random), (Text, 0.999, Random), (Integer, 0.99, Regular), (Real, 0.75, Tail),
    ];
    let tables = [
        ("events with 8 columns, 0% to 99.9% NULL", telemetry),
        ("12 columns, 90% NULL, random", sparse(0.9, Random)),
        ("12 columns, 99% NULL, random", sparse(0.99, Random)),
        ("12 columns, 99.9% NULL, random", sparse(0.999, Random)),
        ("12 columns, 99% NULL, clustered", sparse(0.99, Clustered)),
    ];
    for (t, (label, columns)) in tables.iter().enumerate() {
        let mut rng = Rng(40 + t as u64);
        let data: Vec<Vec<Value>> = columns
            .iter()
            .map(|&(ty, rate, layout)| {
                let valid: Vec<bool> = (0..4).flat_map(|_| make_valid(PAGE, rate, layout, &mut rng)).collect();
                make_values(ty, &valid, false, &mut rng)
            })
            .collect();
        for profile in PROFILES {
            let path = dir.join(format!("{t}_{profile:?}.sqdb"));
            let options = DbOptions { page_rows: PAGE, compression: profile, ..Default::default() };
            let mut db = Database::open_with_options(&path, options).unwrap();
            let defs: Vec<String> =
                columns.iter().enumerate().map(|(i, c)| format!("c{i} {}", format!("{:?}", c.0).to_uppercase())).collect();
            db.execute(&format!("CREATE TABLE t (id INTEGER PRIMARY KEY, {});", defs.join(", "))).unwrap();
            let batch = (0..rows)
                .map(|r| std::iter::once(Value::Integer(r as i64)).chain(data.iter().map(|c| c[r].clone())).collect());
            db.bulk_insert("t", batch.collect()).unwrap();
            report_file(label, &mut db, profile);
        }
    }
    for csv in std::env::var("SQUISHDB_EXPERIMENT_CSV").unwrap_or_default().split(';').filter(|s| !s.is_empty()) {
        let csv = PathBuf::from(csv);
        let label = csv.file_name().unwrap().to_string_lossy().into_owned();
        for profile in PROFILES {
            let path = dir.join(format!("{label}_{profile:?}.sqdb"));
            let options = DbOptions { page_rows: PAGE, compression: profile, ..Default::default() };
            let mut db = Database::open_with_options(&path, options).unwrap();
            import_csv(&mut db, &csv, "t", &CsvOptions::default()).unwrap();
            report_file(&label, &mut db, profile);
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore = "measurement, run with --release --nocapture"]
fn measure_bytes() {
    measure_columns();
    measure_break_even();
    measure_files();
}

#[test]
#[ignore = "measurement, run with --release --nocapture"]
fn measure_time() {
    measure_cpu();
}
