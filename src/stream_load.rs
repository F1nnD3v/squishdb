//! The binary stream of `squishdb import-bin`.

use std::io::{BufRead, BufReader, Read};
use std::sync::mpsc;
use std::thread;

use crate::memory::{value_heap_bytes, ALLOC_BYTES, LOAD_BATCH_BYTES, PAGE_BYTES};
use crate::pax::{ColumnPage, PageColumn, PageValues, DEFAULT_PAGE_ROWS};
use crate::stored_size::ColumnTries;
use crate::types::{ColumnDef, ColumnType, Error, Result, Row, Value};
use crate::Database;

const MAX_STREAM_ITEM_BYTES: usize = 256 * 1024 * 1024; // 256 MiB safety cap
const MAX_STREAM_IDENT_BYTES: usize = 65_536;
const MAX_STREAM_COLS: usize = 65_536;

fn read_u32_le<R: Read>(r: &mut R) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64_le<R: Read>(r: &mut R) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn read_u8_one<R: Read>(r: &mut R) -> Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

/// The rows of one `bulk_insert` as they are in the stream. They take less memory than `Value`s.
#[derive(Default)]
struct RawBatch {
    bytes: Vec<u8>,
    /// Where each row starts in `bytes`.
    rows: Vec<usize>,
}

impl RawBatch {
    /// Whether one very large text or blob takes most of the memory. A batch ends at
    /// `LOAD_BATCH_BYTES` of them, so only its last one can take it far beyond that.
    fn has_huge_item(&self, num_cols: usize) -> bool {
        self.bytes.len() > self.rows.len() * num_cols * 9 + 2 * LOAD_BATCH_BYTES
    }
}

fn unknown_tag(tag: u8) -> Error {
    Error::InvalidData(format!("Unknown stream tag: {}", tag))
}

/// The length of the text (tag 3) or blob (tag 4) that follows.
fn read_item_len<R: Read>(reader: &mut R, tag: u8) -> Result<u32> {
    let len = read_u32_le(reader)?;
    let kind = if tag == 3 { "text" } else { "blob" };
    if len as usize > MAX_STREAM_ITEM_BYTES {
        return Err(Error::InvalidData(format!("Stream {kind} length {len} exceeds safety cap")));
    }
    Ok(len)
}

/// Reads and checks one value.
fn read_value<R: Read>(reader: &mut R) -> Result<Value> {
    Ok(match read_u8_one(reader)? {
        0 => Value::Null,
        1 => Value::Integer(read_u64_le(reader)? as i64),
        2 => Value::Real(f64::from_bits(read_u64_le(reader)?)),
        tag @ (3 | 4) => {
            let mut item = vec![0; read_item_len(reader, tag)? as usize];
            reader.read_exact(&mut item)?;
            if tag == 4 {
                return Ok(Value::Blob(item));
            }
            Value::Text(String::from_utf8(item).map_err(|e| Error::InvalidData(format!("Invalid UTF-8: {}", e)))?)
        }
        tag => return Err(unknown_tag(tag)),
    })
}

/// Reads and checks the next rows of a stream, at most `max_rows`. They replace those in `raw`.
fn read_raw_batch<R: Read>(reader: &mut R, num_cols: usize, max_rows: u64, mut raw: RawBatch) -> Result<RawBatch> {
    let chunk_size = DEFAULT_PAGE_ROWS * 4;
    raw.bytes.clear();
    raw.rows.clear();
    let mut batch_bytes = 0;
    while (raw.rows.len() as u64) < max_rows && raw.rows.len() < chunk_size && batch_bytes < LOAD_BATCH_BYTES {
        raw.rows.push(raw.bytes.len());
        for _ in 0..num_cols {
            let tag = read_u8_one(reader)?;
            raw.bytes.push(tag);
            match tag {
                0 => {}
                1 | 2 => raw.bytes.extend_from_slice(&read_u64_le(reader)?.to_le_bytes()),
                3 | 4 => {
                    let len = read_item_len(reader, tag)?;
                    batch_bytes += len as usize;
                    raw.bytes.extend_from_slice(&len.to_le_bytes());
                    let start = raw.bytes.len();
                    raw.bytes.resize(start + len as usize, 0);
                    reader.read_exact(&mut raw.bytes[start..])?;
                    if tag == 3 {
                        std::str::from_utf8(&raw.bytes[start..])
                            .map_err(|e| Error::InvalidData(format!("Invalid UTF-8: {}", e)))?;
                    }
                }
                _ => return Err(unknown_tag(tag)),
            }
        }
    }
    Ok(raw)
}

/// The threads that build the values of a batch. On Linux 4 of them save 4% of a load at most, but the
/// peak of the ClickBench load is 586 MiB with them and 403 MiB with one.
fn build_threads() -> usize {
    if cfg!(target_os = "linux") { 1 } else { thread::available_parallelism().map_or(1, |n| n.get().min(8)) }
}

/// Builds the values of a batch on `threads` threads.
fn raw_batch_values(raw: &RawBatch, num_cols: usize, threads: usize) -> Result<Vec<Vec<Value>>> {
    let build = |starts: &[usize]| -> Result<Vec<Vec<Value>>> {
        let row = |&start: &usize| {
            let r = &mut &raw.bytes[start..];
            let mut row = Vec::with_capacity(num_cols);
            for _ in 0..num_cols {
                row.push(match read_u8_one(r)? {
                    0 => Value::Null,
                    1 => Value::Integer(read_u64_le(r)? as i64),
                    2 => Value::Real(f64::from_bits(read_u64_le(r)?)),
                    tag => {
                        let len = read_u32_le(r)? as usize;
                        let (item, rest) = r.split_at(len);
                        *r = rest;
                        let buf = item.to_vec();
                        if tag == 3 {
                            Value::Text(String::from_utf8(buf).map_err(|e| {
                                Error::InvalidData(format!("Invalid UTF-8: {}", e))
                            })?)
                        } else {
                            Value::Blob(buf)
                        }
                    }
                });
            }
            Ok(row)
        };
        starts.iter().map(row).collect()
    };
    // Starting the threads takes longer than building fewer rows.
    if threads == 1 || raw.rows.len() < 4096 {
        return build(&raw.rows);
    }
    let part = raw.rows.len().div_ceil(threads);
    let mut rows = Vec::with_capacity(raw.rows.len());
    thread::scope(|scope| {
        let parts: Vec<_> = raw.rows.chunks(part).map(|starts| scope.spawn(|| build(starts))).collect();
        for part in parts {
            rows.append(&mut part.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))?);
        }
        Ok(rows)
    })
}

/// Reads batches until no row is left, and stores them in their order. `read` takes the rows of its
/// batch off the number that it gets.
fn load_batches<B: Send + 'static>(
    mut left: u64,
    mut read: impl FnMut(&mut u64) -> Result<B> + Send + 'static,
    mut store: impl FnMut(B) -> Result<()>,
) -> Result<()> {
    let first = read(&mut left)?;
    if left == 0 {
        drop(read);
        return store(first);
    }

    // One batch waits here while the workers encode the one before it. An error in the input ends
    // the batches, so it comes after the errors of the rows before it.
    let (tx, rx) = mpsc::sync_channel(0);
    let input = thread::Builder::new().name("squishdb-input".into()).spawn(move || -> Result<()> {
        while left > 0 {
            if tx.send(read(&mut left)?).is_err() {
                break; // The load failed and has its own error.
            }
        }
        Ok(())
    })?;
    // On an error nobody waits for the input thread, which may be waiting for more input.
    store(first)?;
    for batch in rx {
        store(batch)?;
    }
    input.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

pub(crate) fn load_rows(
    db: &mut Database,
    table: &str,
    mut reader: BufReader<impl Read + Send + 'static>,
    num_cols: usize,
    num_rows: u64,
) -> Result<()> {
    // macOS keeps large blocks that a thread frees. There the memory of two batches takes turns, and the
    // peak of the ClickBench load is 503 MiB instead of 1,132. On Linux it would be 460 instead of 418.
    let (used_tx, used) = mpsc::channel();
    let read = move |left: &mut u64| {
        let raw = read_raw_batch(&mut reader, num_cols, *left, used.try_recv().unwrap_or_default())?;
        *left -= raw.rows.len() as u64;
        Ok(raw)
    };
    load_batches(num_rows, read, |raw: RawBatch| {
        let batch = raw_batch_values(&raw, num_cols, build_threads())?;
        if cfg!(target_os = "macos") && !raw.has_huge_item(num_cols) {
            let _ = used_tx.send(raw); // Frees it if no batch follows.
        } else {
            drop(raw);
        }
        db.bulk_insert(table, batch).map(|_| ())
    })
}

/// Reads one value into its column. A text adds to `bytes` what it takes in a row.
fn read_column_value(
    reader: &mut BufReader<impl Read>,
    col_type: ColumnType,
    column: &mut PageColumn,
    bytes: &mut usize,
) -> Result<()> {
    fn number(ahead: &[u8]) -> Option<u64> {
        ahead.get(1..9).map(|n| u64::from_le_bytes(n.try_into().unwrap()))
    }
    fn text(ahead: &[u8]) -> Option<&str> {
        let len = u32::from_le_bytes(ahead.get(1..5)?.try_into().unwrap()) as usize;
        std::str::from_utf8(ahead[5..].get(..len)?).ok()
    }
    let ahead = reader.buffer();
    let read = match (ahead.first(), &mut column.values) {
        (Some(0), _) => {
            reader.consume(1);
            column.valid.push(false);
            return Ok(());
        }
        (Some(1), PageValues::Ints(ints)) => number(ahead).map(|n| {
            ints.push(n as i64);
            9
        }),
        (Some(1), PageValues::Reals(reals)) => number(ahead).map(|n| {
            reals.push(n as i64 as f64);
            9
        }),
        (Some(2), PageValues::Reals(reals)) => number(ahead).map(|n| {
            reals.push(f64::from_bits(n));
            9
        }),
        (Some(3), PageValues::Texts(blocks)) => text(ahead).map(|text| {
            PageValues::push_text(blocks, text);
            *bytes += text.len() + ALLOC_BYTES;
            5 + text.len()
        }),
        _ => None,
    };
    if let Some(read) = read {
        reader.consume(read);
        column.valid.push(true);
        return Ok(());
    }
    // The value is not whole in the buffer, or it is bad.
    let value = read_value(reader)?.into_column_type(col_type)?;
    column.valid.push(!value.is_null());
    *bytes += value_heap_bytes(&value);
    match (value, &mut column.values) {
        (Value::Integer(i), PageValues::Ints(ints)) => ints.push(i),
        (Value::Real(r), PageValues::Reals(reals)) => reals.push(r),
        (Value::Text(text), PageValues::Texts(blocks)) => PageValues::push_owned_text(blocks, text),
        (value, _) => debug_assert!(value.is_null()),
    }
    Ok(())
}

/// Reads the next page and the bytes that its rows would take. It ends where `memory::page_chunks`
/// would end it.
fn read_column_page(
    reader: &mut BufReader<impl Read>,
    types: &[ColumnType],
    max_rows: usize,
    page_bytes: usize,
) -> Result<(ColumnPage, usize)> {
    let row_bytes = std::mem::size_of::<Row>() + std::mem::size_of::<Value>() * types.len() + ALLOC_BYTES;
    let capacity = max_rows.min(page_bytes / row_bytes + 1);
    let column = |col_type: &ColumnType| PageColumn {
        valid: Vec::with_capacity(capacity),
        values: match col_type {
            ColumnType::Integer => PageValues::Ints(Vec::with_capacity(capacity)),
            ColumnType::Real => PageValues::Reals(Vec::with_capacity(capacity)),
            ColumnType::Text | ColumnType::Blob => PageValues::Texts(Vec::new()),
        },
    };
    let mut page = ColumnPage { rows: 0, columns: types.iter().map(column).collect() };
    let mut bytes = 0;
    while page.rows < max_rows && bytes < page_bytes {
        for (col_type, column) in types.iter().zip(&mut page.columns) {
            read_column_value(reader, *col_type, column, &mut bytes)?;
        }
        page.rows += 1;
        bytes += row_bytes;
    }
    Ok((page, bytes))
}

/// `load_rows` for a table that `takes_columns`. It builds no `Value` for each field and no row.
pub(crate) fn load_columns(
    db: &mut Database,
    table: &str,
    mut reader: BufReader<impl Read + Send + 'static>,
    num_rows: u64,
) -> Result<()> {
    const BATCH_PAGES: usize = 4;
    let types: Vec<ColumnType> = db.table_schema(table).iter().flat_map(|s| &s.columns).map(|c| c.col_type).collect();
    let mut tries: Vec<ColumnTries> = types.iter().map(|_| ColumnTries::default()).collect();
    let (page_rows, page_bytes) = (db.options.page_rows, db.memory.share(PAGE_BYTES));
    // 400,000 texts of 1 KB peak at 122 MiB with this and at 160 with all of `page_bytes`. A load of the
    // TPC-H tables takes 24% longer with a quarter of it.
    let batch_bytes = page_bytes / 4 * 3;
    let read = move |left: &mut u64| {
        let (mut pages, mut bytes) = (Vec::new(), 0);
        // Another page like those so far must fit, so a page of large rows goes on alone.
        while *left > 0 && pages.len() < BATCH_PAGES && bytes + bytes / pages.len().max(1) <= batch_bytes {
            let max_rows = page_rows.min(usize::try_from(*left).unwrap_or(usize::MAX));
            let (page, page_size) = read_column_page(&mut reader, &types, max_rows, page_bytes)?;
            *left -= page.rows as u64;
            bytes += page_size;
            pages.push(page);
        }
        Ok((pages, bytes))
    };
    load_batches(num_rows, read, |(pages, bytes)| db.append_column_pages(table, pages, bytes, &mut tries))
}

impl Database {
    /// Loads the table of a stream, all of it or nothing. `cluster_by` is for a new table, which the
    /// import then sorts with a `VACUUM`. If only that one fails, its error is next to the result.
    #[doc(hidden)]
    pub fn import_stream(
        &mut self,
        input: impl Read + Send + 'static,
        cluster_by: Vec<String>,
    ) -> Result<Option<Error>> {
        let mut reader = BufReader::with_capacity(1 << 20, input);
        let name_len = read_u32_le(&mut reader)? as usize;
        if name_len == 0 || name_len > MAX_STREAM_IDENT_BYTES {
            return Err(Error::InvalidData(format!(
                "Invalid stream table name length: {}",
                name_len
            )));
        }
        let mut name_buf = vec![0u8; name_len];
        reader.read_exact(&mut name_buf)?;
        let table_name = String::from_utf8(name_buf)
            .map_err(|e| Error::InvalidData(format!("Invalid table name UTF-8: {}", e)))?;

        let num_cols = read_u32_le(&mut reader)? as usize;
        if num_cols == 0 || num_cols > MAX_STREAM_COLS {
            return Err(Error::InvalidData(format!(
                "Invalid stream column count: {}",
                num_cols
            )));
        }
        let mut cols = Vec::with_capacity(num_cols);
        for _ in 0..num_cols {
            let clen = read_u32_le(&mut reader)? as usize;
            if clen == 0 || clen > MAX_STREAM_IDENT_BYTES {
                return Err(Error::InvalidData(format!(
                    "Invalid stream column name length: {}",
                    clen
                )));
            }
            let mut cbuf = vec![0u8; clen];
            reader.read_exact(&mut cbuf)?;
            let cname = String::from_utf8(cbuf)
                .map_err(|e| Error::InvalidData(format!("Invalid col name UTF-8: {}", e)))?;
            let ctype = ColumnType::from_u8(read_u8_one(&mut reader)?)?;
            let flags = read_u8_one(&mut reader)?;
            cols.push(ColumnDef {
                name: cname,
                col_type: ctype,
                primary_key: (flags & 1) != 0,
                not_null: (flags & 2) != 0,
                unique: (flags & 4) != 0,
                default_value: None,
            });
        }

        let compact = !cluster_by.is_empty();
        let load = |db: &mut Database| {
            if db.table_schema(&table_name).is_none() {
                db.create_table_clustered(&table_name, cols, cluster_by)?;
            }

            let num_rows = read_u64_le(&mut reader)?;
            if db.takes_columns(&table_name, num_cols, num_rows) {
                load_columns(db, &table_name, reader, num_rows)
            } else {
                load_rows(db, &table_name, reader, num_cols, num_rows)
            }
        };
        if compact {
            Ok(self.import_atomically_compacted(load)?.1)
        } else {
            self.import_atomically(load)?;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::splitmix64;
    use crate::pax::CompressionProfile;
    use crate::DbOptions;

    #[test]
    fn only_a_huge_item_frees_the_memory_of_a_batch() {
        let batch = |texts: &[usize]| {
            let mut stream = Vec::new();
            for &len in texts {
                stream.push(3);
                stream.extend((len as u32).to_le_bytes());
                stream.resize(stream.len() + len, b'x');
            }
            read_raw_batch(&mut &stream[..], 1, texts.len() as u64, RawBatch::default()).unwrap()
        };
        let mib = 1 << 20;
        assert!(!batch(&[1; 65_536]).has_huge_item(1));
        assert!(!batch(&[mib; 16]).has_huge_item(1));
        assert!(!batch(&[15 * mib, 16 * mib]).has_huge_item(1));
        assert!(batch(&[1, 40 * mib]).has_huge_item(1));
    }

    fn push_value(stream: &mut Vec<u8>, value: &Value) {
        let mut item = |tag: u8, bytes: &[u8]| {
            stream.push(tag);
            stream.extend((bytes.len() as u32).to_le_bytes());
            stream.extend(bytes);
        };
        match value {
            Value::Text(s) => item(3, s.as_bytes()),
            Value::Blob(b) => item(4, b),
            Value::Null => stream.push(0),
            Value::Integer(i) => { stream.push(1); stream.extend(i.to_le_bytes()) }
            Value::Real(r) => { stream.push(2); stream.extend(r.to_le_bytes()) }
        }
    }

    const COLUMNS: &str = "i INTEGER, r REAL, s TEXT, u TEXT, n INTEGER";

    fn row(i: usize) -> Vec<Value> {
        let mix = (i as i64).wrapping_mul(0x5851_F42D_4C95_7F2D);
        let null = |nth: usize, v: Value| if i % nth == 3 { Value::Null } else { v };
        let ints = [i as i64, i64::MAX, i64::MIN, mix, mix >> 50, -(i as i64)];
        let reals = [0.0, -0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, f64::MIN_POSITIVE, i as f64 / 4.0, mix as f64];
        let real = if i % 11 == 0 { Value::Integer(mix) } else { Value::Real(reals[i / 3 % 8]) };
        let text = ["", "a", "\u{e9}\0\u{1F980}", "same"][i / 5 % 4].repeat(i % 9 * (i % 7));
        vec![
            null(7, Value::Integer(ints[i % 6])),
            null(5, real),
            null(4, Value::Text(text)),
            Value::Text(format!("k{}", mix as u64 % 5000)),
            if i / 40 % 3 == 0 { Value::Null } else { Value::Integer(i as i64 / 9) },
        ]
    }

    struct Loaded {
        result: std::result::Result<(), String>,
        /// All rows and the results of some queries.
        answers: String,
        file: Vec<u8>,
        pages: usize,
    }

    /// Loads the rows of `stream` with `load_columns` or `load_rows`, behind the `old` rows of a table.
    /// The reader gets `buffer` bytes at a time.
    fn load(name: &str, opts: &DbOptions, old: usize, stream: &[u8], rows: u64, buffer: usize, columns: bool) -> Loaded {
        let path = std::env::temp_dir().join(format!("squishdb_stream_{name}_{}.sqdb", std::process::id()));
        let clean = || {
            for suffix in ["", "-wal", ".lock"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
            }
        };
        clean();
        let mut db = Database::open_with_options(&path, opts.clone()).unwrap();
        db.execute(&format!("CREATE TABLE t ({COLUMNS});")).unwrap();
        db.import_atomically(|db| db.bulk_insert("t", (0..old).map(row).collect())).unwrap();
        let input = BufReader::with_capacity(buffer, std::io::Cursor::new(stream.to_vec()));
        let result = db.import_atomically(|db| {
            let page = opts.page_rows;
            let joins = (1..page / 2).contains(&(old % page)) && rows < page as u64;
            assert_eq!(db.takes_columns("t", 5, rows), !joins);
            if columns && !joins { load_columns(db, "t", input, rows) } else { load_rows(db, "t", input, 5, rows) }
        });
        // The next rowid is right too.
        db.execute("INSERT INTO t VALUES (-7, 7.5, 'after', 'k', NULL);").unwrap();
        drop(db);
        let file = std::fs::read(&path).unwrap();
        // The queries must not be the ones that hit a memory limit.
        let mut db = Database::open_with_options(&path, DbOptions { memory_limit: None, ..opts.clone() }).unwrap();
        let mut answers = String::new();
        for sql in [
            "SELECT rowid, * FROM t;",
            "SELECT COUNT(*), COUNT(i), COUNT(r), COUNT(s), COUNT(u), COUNT(n), SUM(n), MIN(i), MAX(i), MIN(s), MAX(s) FROM t;",
            "SELECT u, COUNT(*), MIN(n), MAX(n) FROM t GROUP BY u ORDER BY u;",
            "SELECT COUNT(*) FROM t WHERE u = 'k77';",
            "SELECT i, s FROM t WHERE i = 9223372036854775807 OR n = 300;",
            "SELECT COUNT(*) FROM t WHERE r > 100 AND s IS NOT NULL;",
        ] {
            answers += &format!("{:?}\n", db.execute(sql).unwrap());
        }
        let pages = db.catalog.tables[0].pages.len();
        drop(db);
        clean();
        Loaded { result: result.map_err(|e| e.to_string()), answers, file, pages }
    }

    fn stream_of(rows: impl Iterator<Item = Vec<Value>>) -> Vec<u8> {
        let mut stream = Vec::new();
        rows.flatten().for_each(|v| push_value(&mut stream, &v));
        stream
    }

    #[test]
    fn columns_load_what_rows_load() {
        let small = DbOptions { page_rows: 100, ..DbOptions::default() };
        let full = DbOptions { page_rows: 16_384, ..DbOptions::default() };
        let cases = [
            (&small, 0, vec![0, 1, 99, 100, 101, 400, 401, 1234]),
            (&small, 230, vec![0, 1, 99, 100, 150, 777]),
            (&small, 250, vec![0, 1, 150, 777]),
            (&small, 299, vec![1, 300]),
            (&full, 0, vec![16_383, 16_384, 16_385, 70_000]),
            (&full, 20_000, vec![16_385]),
        ];
        for (opts, old, sizes) in cases {
            for rows in sizes {
                let stream = stream_of((old..old + rows).map(row));
                let load = |buffer, columns| load("same", opts, old, &stream, rows as u64, buffer, columns);
                let want = load(1 << 20, false);
                assert_eq!(want.result, Ok(()));
                // A small buffer cuts most values.
                for buffer in [1 << 20, 13] {
                    let got = load(buffer, true);
                    assert_eq!(got.result, Ok(()));
                    assert!(got.answers == want.answers, "{rows} rows after {old}, buffer {buffer}");
                    assert!(got.file == want.file, "the file of {rows} rows after {old}, buffer {buffer}");
                }
            }
        }
    }

    /// The rows of many small loads share pages.
    #[test]
    fn small_loads_join_the_last_page() {
        let opts = DbOptions { page_rows: 100, ..DbOptions::default() };
        for size in [1, 10, 49, 50, 70, 130] {
            let files = [false, true].map(|columns| {
                let path = std::env::temp_dir().join(format!("squishdb_stream_many_{columns}_{}.sqdb", std::process::id()));
                let files = ["", "-wal", ".lock"].map(|suffix| format!("{}{suffix}", path.display()));
                files.iter().for_each(|f| drop(std::fs::remove_file(f)));
                let mut taken = 0;
                for i in 0..40 {
                    let mut db = Database::open_with_options(&path, opts.clone()).unwrap();
                    if i == 0 {
                        db.execute(&format!("CREATE TABLE t ({COLUMNS});")).unwrap();
                    }
                    let input = BufReader::new(std::io::Cursor::new(stream_of((i * size..(i + 1) * size).map(row))));
                    db.import_atomically(|db| {
                        if columns && db.takes_columns("t", 5, size as u64) {
                            taken += 1;
                            return load_columns(db, "t", input, size as u64);
                        }
                        load_rows(db, "t", input, 5, size as u64)
                    })
                    .unwrap();
                }
                assert_eq!(taken > 0, columns);
                let db = Database::open_with_options(&path, opts.clone()).unwrap();
                let pages = db.catalog.tables[0].pages.len();
                drop(db);
                let file = std::fs::read(&path).unwrap();
                files.iter().for_each(|f| drop(std::fs::remove_file(f)));
                (pages, file)
            });
            let [(rows_pages, rows_file), (pages, file)] = files;
            assert_eq!(pages, rows_pages, "loads of {size} rows");
            assert!(file == rows_file, "the file of loads of {size} rows");
        }
    }

    /// The column changes every 12 pages between values that no other stream makes smaller and repeats
    /// that the first stream hides.
    #[test]
    fn paused_streams_do_not_depend_on_the_threads() {
        const PAGE: usize = 4096;
        const ROWS: usize = 40 * PAGE;
        let value = |i: usize, repeats: bool| {
            let from = if !repeats && i / PAGE / 12 % 2 == 0 { i } else { splitmix64(i as u64 / 3) as usize % 1000 * 3 + i % 3 };
            vec![Value::Integer((splitmix64(from as u64) % 8192) as i64)]
        };
        let load = |workers, compression, columns, repeats| {
            let opts = DbOptions { page_rows: PAGE, parallel_workers: workers, compression, ..DbOptions::default() };
            let path = std::env::temp_dir().join(format!("squishdb_stream_pause_{}.sqdb", std::process::id()));
            let files = ["", "-wal", ".lock"].map(|suffix| format!("{}{suffix}", path.display()));
            files.iter().for_each(|f| drop(std::fs::remove_file(f)));
            let mut db = Database::open_with_options(&path, opts).unwrap();
            db.execute("CREATE TABLE t (a INTEGER);").unwrap();
            let input = BufReader::new(std::io::Cursor::new(stream_of((0..ROWS).map(|i| value(i, repeats)))));
            db.import_atomically(|db| match columns {
                true => load_columns(db, "t", input, ROWS as u64),
                false => load_rows(db, "t", input, 1, ROWS as u64),
            })
            .unwrap();
            let rows = db.scan_all("t").unwrap();
            assert!(rows.len() == ROWS && rows.iter().enumerate().all(|(i, r)| format!("{:?}", r.values) == format!("{:?}", value(i, repeats))));
            drop(db);
            let file = std::fs::read(&path).unwrap();
            files.iter().for_each(|f| drop(std::fs::remove_file(f)));
            file
        };
        let balanced = CompressionProfile::Balanced;
        let one = load(1, balanced, true, false);
        for workers in [2, 3, 8, 16] {
            assert!(load(workers, balanced, true, false) == one, "{workers} threads");
        }
        let all = load(1, balanced, false, false);
        assert!(one.len() > all.len() && one.len() < all.len() / 10 * 11, "{} and {} bytes", one.len(), all.len());
        assert!(load(1, CompressionProfile::Max, true, false) == load(1, CompressionProfile::Max, false, false), "Max never pauses");
        assert!(load(1, balanced, true, true) == load(1, balanced, false, true), "a stream that wins never pauses");
    }

    /// Both paths refuse the same streams and leave nothing of them.
    #[test]
    fn columns_refuse_what_rows_refuse() {
        let opts = DbOptions { page_rows: 50, ..DbOptions::default() };
        let rows = 330;
        let good = stream_of((0..rows).map(row));
        let check = |stream: &[u8], count: u64, ctx: &str| {
            let want = load("bad", &opts, 70, stream, count, 64, false);
            let got = load("bad", &opts, 70, stream, count, 64, true);
            assert!(got.answers == want.answers, "{ctx}");
            assert_eq!(got.result.is_ok(), want.result.is_ok(), "{ctx}");
            (got.result, want.result)
        };
        // One fault: the same message.
        let with = |at: usize, col: usize, bytes: &[u8]| {
            let mut stream = stream_of((0..at).map(row).chain([row(at)[..col].to_vec()]));
            stream.extend(bytes);
            stream.extend(stream_of([row(at)[col + 1..].to_vec()].into_iter().chain((at + 1..rows).map(row))));
            stream
        };
        let faults: [(usize, &[u8], &str); 10] = [
            (0, b"\x02\0\0\0\0\0\0\x04\x40", "Type mismatch: cannot store Real(2.5) into INTEGER"),
            (0, b"\x03\x01\0\0\0x", "Type mismatch: cannot store Text(\"x\") into INTEGER"),
            (1, b"\x03\x01\0\0\0x", "Type mismatch: cannot store Text(\"x\") into REAL"),
            (1, b"\x04\x01\0\0\0x", "Type mismatch: cannot store Blob([120]) into REAL"),
            (2, b"\x01\x05\0\0\0\0\0\0\0", "Type mismatch: cannot store Integer(5) into TEXT"),
            (2, b"\x04\x01\0\0\0x", "Type mismatch: cannot store Blob([120]) into TEXT"),
            (2, b"\x03\x02\0\0\0\xc3x", "Invalid UTF-8: invalid utf-8 sequence of 1 bytes from index 0"),
            (2, b"\x03\x01\0\0\0\xc3", "Invalid UTF-8: incomplete utf-8 byte sequence from index 0"),
            (3, b"\x03\xff\xff\xff\xff", "Stream text length 4294967295 exceeds safety cap"),
            (4, b"\x09", "Unknown stream tag: 9"),
        ];
        for (col, bytes, message) in faults {
            for at in [0, 49, 50, 329] {
                let (got, want) = check(&with(at, col, bytes), rows as u64, message);
                assert!(got.as_ref().unwrap_err().contains(message), "{got:?}");
                assert_eq!(got, want);
            }
        }
        // Without its end, and with a count that is too large.
        for cut in (1..80).chain([good.len() / 2, good.len() - 1, good.len()]) {
            let (got, want) = check(&good[..good.len() - cut], rows as u64, "cut");
            assert!(got.is_err());
            assert_eq!(got, want, "without {cut} bytes");
        }
        for count in [rows as u64 + 1, 1 << 40, i64::MAX as u64 / 2] {
            let (got, want) = check(&good, count, "count");
            assert!(got.is_err());
            assert_eq!(got, want);
        }
        // Random damage can be more than one fault. Then a wrong type may hide a later one.
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut random = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize % below
        };
        let (mut refused, mut loaded) = (0, 0);
        for round in 0..300 {
            let mut stream = good.clone();
            for _ in 0..1 + round % 3 {
                let at = random(stream.len());
                stream[at] ^= 1 << random(8);
            }
            let (got, want) = check(&stream, rows as u64, &format!("round {round}"));
            match got {
                Ok(()) => loaded += 1,
                Err(e) => {
                    refused += 1;
                    assert!(e.contains("Type mismatch") || Err(&e) == want.as_ref().map_err(|e| e), "{e}, {want:?}");
                }
            }
        }
        assert!(refused > 50 && loaded > 50, "{refused} refused, {loaded} loaded");
    }

    #[test]
    fn large_texts_end_a_page_of_columns() {
        const KIB: usize = 1 << 10;
        let text = |i: usize, len: usize| Value::Text(format!("{i:07} ").repeat(len / 8 + 1)[..len].into());
        let big = |i: usize, len: usize| vec![Value::Integer(i as i64), Value::Null, text(i, len), text(i, 9), Value::Null];
        let limit = |mib: usize| DbOptions { page_rows: 1000, memory_limit: Some(mib << 20), ..DbOptions::default() };
        // Rows, the size of a text, the limit, and whether a value is too large for it.
        let cases = [(3000, 20 * KIB, 64, false), (40, 2048 * KIB, 128, false), (900, 10, 32, false), (2, 24 << 20, 32, true)];
        for (rows, len, mib, too_large) in cases {
            let stream = stream_of((0..rows).map(|i| big(i, len)));
            let got = load("large", &limit(mib), 0, &stream, rows as u64, 1 << 20, true);
            let want = load("large", &limit(if too_large { mib } else { 4096 }), 0, &stream, rows as u64, 1 << 20, false);
            assert!(got.answers == want.answers, "{rows} rows of {len}");
            assert_eq!(got.result, want.result);
            assert_eq!(got.result.is_err(), too_large, "{:?}", got.result);
            if !too_large {
                // A page ends once it reaches an eighth of the limit.
                let page_rows = ((mib << 20) / 8).div_ceil(len + 300).min(1000);
                let least = rows / page_rows;
                assert!((least..=least + 3).contains(&got.pages), "{} pages, not {least}", got.pages);
            }
        }
    }

    #[test]
    fn keys_indexes_and_constraints_take_rows() {
        let path = std::env::temp_dir().join(format!("squishdb_stream_takes_{}.sqdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut db = Database::open(&path).unwrap();
        db.execute(
            "CREATE TABLE plain (a INTEGER, b TEXT); CREATE TABLE waits (a INTEGER, b TEXT); INSERT INTO waits VALUES (1, 'x');
             CREATE TABLE indexed (a INTEGER, b TEXT); CREATE INDEX ix ON indexed (a);
             CREATE TABLE pk (a INTEGER PRIMARY KEY, b TEXT); CREATE TABLE uniq (a INTEGER, b TEXT UNIQUE);
             CREATE TABLE nn (a INTEGER NOT NULL, b TEXT); CREATE TABLE chk (a INTEGER CHECK (a > 0), b TEXT);
             CREATE TABLE fk (a INTEGER, b TEXT, FOREIGN KEY (a) REFERENCES pk (a));
             CREATE TABLE blob (a INTEGER, b BLOB); CREATE TABLE sorted (a INTEGER, b TEXT) CLUSTER BY (a);",
        )
        .unwrap();
        assert!(!db.takes_columns("plain", 2, 10), "outside an import");
        db.import_atomically(|db| {
            assert!(db.takes_columns("plain", 2, 10) && db.takes_columns("PLAIN", 2, 0));
            assert!(!db.takes_columns("plain", 3, 10) && !db.takes_columns("plain", 2, u64::MAX));
            for table in ["waits", "indexed", "pk", "uniq", "nn", "chk", "fk", "blob", "sorted", "missing"] {
                assert!(!db.takes_columns(table, 2, 10), "{table}");
            }
            Ok(())
        })
        .unwrap();
        drop(db);
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    /// Linux uses one thread and other systems use more, so each of them tests both.
    #[test]
    fn any_number_of_threads_builds_the_same_values() {
        let row = |i: i64| {
            let text = if i % 7 == 0 { Value::Null } else { Value::Text(format!("t\u{e9}xt {i}")) };
            vec![Value::Integer(i - 3000), Value::Real(i as f64 / 8.0), text, Value::Blob(vec![i as u8; i as usize % 5])]
        };
        // Each batch goes into the memory of the one before.
        let mut raw = RawBatch::default();
        for rows in [9001, 0, 1, 4096, 4095] {
            let want: Vec<Vec<Value>> = (0..rows).map(row).collect();
            let mut stream = Vec::new();
            want.iter().flatten().for_each(|value| push_value(&mut stream, value));
            raw = read_raw_batch(&mut &stream[..], 4, rows as u64, raw).unwrap();
            assert_eq!(raw.bytes, stream);
            for threads in [1, 3, 8] {
                let got = raw_batch_values(&raw, 4, threads).unwrap();
                assert_eq!(format!("{got:?}"), format!("{want:?}"), "{rows} rows, {threads} threads");
            }
        }
    }
}
