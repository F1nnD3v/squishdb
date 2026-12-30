//! The binary stream of `squishdb import-bin`.

use std::io::{BufReader, Read};
use std::sync::mpsc;
use std::thread;

use crate::memory::LOAD_BATCH_BYTES;
use crate::pax::DEFAULT_PAGE_ROWS;
use crate::types::{ColumnDef, ColumnType, Error, Result, Value};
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
                    let len = read_u32_le(reader)?;
                    let kind = if tag == 3 { "text" } else { "blob" };
                    if len as usize > MAX_STREAM_ITEM_BYTES {
                        return Err(Error::InvalidData(format!(
                            "Stream {kind} length {len} exceeds safety cap"
                        )));
                    }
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
                _ => return Err(Error::InvalidData(format!("Unknown stream tag: {}", tag))),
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
            // macOS keeps large blocks that a thread frees. There the memory of two batches takes turns, and the
            // peak of the ClickBench load is 503 MiB instead of 1,132. On Linux it would be 460 instead of 418.
            let (used_tx, used) = mpsc::channel();
            let store = |db: &mut Database, raw: RawBatch| {
                let batch = raw_batch_values(&raw, num_cols, build_threads())?;
                if cfg!(target_os = "macos") && !raw.has_huge_item(num_cols) {
                    let _ = used_tx.send(raw); // Frees it if no batch follows.
                } else {
                    drop(raw);
                }
                db.bulk_insert(&table_name, batch)
            };
            let first = read_raw_batch(&mut reader, num_cols, num_rows, RawBatch::default())?;
            let mut left = num_rows - first.rows.len() as u64;
            if left == 0 {
                drop(used);
                store(db, first)?;
                return Ok(());
            }

            // One batch waits here while the workers encode the one before it. An error in the input ends
            // the batches, so it comes after the errors of the rows before it.
            let (tx, rx) = mpsc::sync_channel(0);
            let input = thread::Builder::new().name("squishdb-input".into()).spawn(move || -> Result<()> {
                while left > 0 {
                    let raw = read_raw_batch(&mut reader, num_cols, left, used.try_recv().unwrap_or_default())?;
                    left -= raw.rows.len() as u64;
                    if tx.send(raw).is_err() {
                        break; // The load failed and has its own error.
                    }
                }
                Ok(())
            })?;
            // On an error nobody waits for the input thread, which may be waiting for more input.
            store(db, first)?;
            for raw in rx {
                store(db, raw)?;
            }
            input.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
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
            for value in want.iter().flatten() {
                match value {
                    Value::Null => stream.push(0),
                    Value::Integer(i) => { stream.push(1); stream.extend(i.to_le_bytes()) }
                    Value::Real(r) => { stream.push(2); stream.extend(r.to_le_bytes()) }
                    Value::Text(s) => { stream.push(3); stream.extend((s.len() as u32).to_le_bytes()); stream.extend(s.bytes()) }
                    Value::Blob(b) => { stream.push(4); stream.extend((b.len() as u32).to_le_bytes()); stream.extend(b) }
                }
            }
            raw = read_raw_batch(&mut &stream[..], 4, rows as u64, raw).unwrap();
            assert_eq!(raw.bytes, stream);
            for threads in [1, 3, 8] {
                let got = raw_batch_values(&raw, 4, threads).unwrap();
                assert_eq!(format!("{got:?}"), format!("{want:?}"), "{rows} rows, {threads} threads");
            }
        }
    }
}
