//! Streamed exports: same output as a full scan, output before the last page read, and no
//! reads after a writer error.

use std::io::Write;
use std::path::{Path, PathBuf};

use squishdb::pax::CompressionProfile;
use squishdb::types::{Error, Value};
use squishdb::{export_csv, CsvOptions, Database, DbOptions};

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> Self {
        let t = TempDb(std::env::temp_dir().join(format!(
            "squishdb_stream_{}_{}.sqdb",
            name,
            std::process::id()
        )));
        t.remove();
        t
    }

    fn open(&self, workers: usize) -> Database {
        let opts = DbOptions {
            page_rows: 4,
            compression: CompressionProfile::None,
            parallel_workers: workers,
            ..DbOptions::default()
        };
        Database::open_with_options(&self.0, opts).unwrap()
    }

    fn remove(&self) {
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{}", self.0.display(), suffix));
        }
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Incompressible bytes, different for each seed.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// Pages with deleted slots, one page without live rows, a column added after the pages were
/// written, 100 KB BLOBs, and hot rows.
fn mixed_table(db: &mut Database) {
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, r REAL, s TEXT, b BLOB); CREATE TABLE e (a INTEGER, \"b,c\" TEXT);")
        .unwrap();
    let rows = (0..90i64)
        .map(|i| {
            vec![
                Value::Integer(i),
                if i % 5 == 0 { Value::Null } else { Value::Real(i as f64 / 3.0) },
                match i % 4 {
                    0 => Value::Null,
                    1 => Value::Text(String::new()),
                    2 => Value::Text(format!("say \"{}\",\nnow", i)),
                    _ => Value::Text(format!("s{}", i)),
                },
                match i % 9 {
                    0 => Value::Blob(noise(i as u64, 100_000)),
                    1 => Value::Blob(Vec::new()),
                    _ => Value::Null,
                },
            ]
        })
        .collect();
    db.bulk_insert("t", rows).unwrap();
    db.execute(
        "DELETE FROM t WHERE id BETWEEN 8 AND 11 OR id IN (0, 15, 16, 89);
         ALTER TABLE t ADD COLUMN extra INTEGER DEFAULT 7;
         INSERT INTO t VALUES (200, 1.5, 'hot', NULL, NULL), (201, NULL, NULL, NULL, 9);
         DELETE FROM t WHERE id = 201;
         INSERT INTO t VALUES (202, 2.5, NULL, NULL, 1);",
    )
    .unwrap();
}

fn csv_of(rows: &[Vec<Value>]) -> String {
    let mut out = String::new();
    for row in rows {
        let fields: Vec<String> = row
            .iter()
            .map(|v| match v {
                Value::Null => String::new(),
                Value::Integer(i) => i.to_string(),
                Value::Real(f) => format!("{:?}", f),
                Value::Text(s) if s.is_empty() || s.contains(['"', ',', '\n']) => {
                    format!("\"{}\"", s.replace('"', "\"\""))
                }
                Value::Text(s) => s.clone(),
                Value::Blob(b) => {
                    format!("\\x{}", b.iter().map(|x| format!("{:02x}", x)).collect::<String>())
                }
            })
            .collect();
        out += &(fields.join(",") + "\n");
    }
    out
}

fn full_scan(db: &mut Database, table: &str) -> Vec<Vec<Value>> {
    db.scan_all(table).unwrap().into_iter().map(|r| r.values).collect()
}

/// Fails with `disk full` once more than `left` bytes arrive.
struct FailingWriter {
    left: usize,
}

impl Write for FailingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.left = self
            .left
            .checked_sub(buf.len())
            .ok_or_else(|| std::io::Error::other("disk full"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn assert_disk_full(res: squishdb::types::Result<u64>) {
    let err = res.unwrap_err();
    assert!(!matches!(err, Error::Corruption(_)), "read past the writer error: {}", err);
    assert!(err.to_string().contains("disk full"), "{}", err);
}

/// Writes `pages` pages of four rows with one `blob_len` BLOB each, then damages page `bad`,
/// so any read of that page fails with `Error::Corruption`.
fn db_with_bad_page(tmp: &TempDb, pages: u64, blob_len: usize, bad: u64) {
    let mut db = tmp.open(1);
    db.execute("CREATE TABLE t (b BLOB);").unwrap();
    for p in 0..pages {
        let rows = (0..4).map(|i| vec![Value::Blob(noise(p * 4 + i, blob_len))]).collect();
        db.bulk_insert("t", rows).unwrap();
    }
    db.checkpoint().unwrap();
    drop(db);
    damage(&tmp.0, &noise(bad * 4, 32));
}

fn damage(path: &Path, marker: &[u8]) {
    let mut file = std::fs::read(path).unwrap();
    let at = file
        .windows(marker.len())
        .position(|w| w[0] == marker[0] && w == marker)
        .expect("marker is stored uncompressed");
    file[at] ^= 0xff;
    std::fs::write(path, file).unwrap();
}

#[test]
fn csv_matches_a_full_scan() {
    for workers in [1, 8] {
        let tmp = TempDb::new(&format!("csv{}", workers));
        let mut db = tmp.open(workers);
        mixed_table(&mut db);
        let rows = full_scan(&mut db, "t");
        assert_eq!(rows.len(), 84);
        let mut out = Vec::new();
        assert_eq!(export_csv(&mut db, "t", &mut out, &CsvOptions::default()).unwrap(), 84);
        let expected = format!("id,r,s,b,extra\n{}", csv_of(&rows));
        assert!(out == expected.as_bytes());

        let mut out = Vec::new();
        assert_eq!(export_csv(&mut db, "e", &mut out, &CsvOptions::default()).unwrap(), 0);
        assert_eq!(out, b"a,\"b,c\"\n");
    }
}

#[test]
fn csv_writes_earlier_pages_before_reading_the_last() {
    let tmp = TempDb::new("csv_early");
    db_with_bad_page(&tmp, 20, 10_000, 19);
    for workers in [1, 8] {
        let mut db = tmp.open(workers);
        let mut out = Vec::new();
        let res = export_csv(&mut db, "t", &mut out, &CsvOptions::default());
        assert!(matches!(res, Err(Error::Corruption(_))), "{:?}", res);
        // The header and all 76 rows of the 19 good pages are in `out`.
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 77);

        assert_disk_full(export_csv(
            &mut db,
            "t",
            FailingWriter { left: 0 },
            &CsvOptions::default(),
        ));
    }
}

#[test]
fn csv_writer_error_stops_before_the_next_page() {
    let tmp = TempDb::new("csv_stop");
    db_with_bad_page(&tmp, 3, 10_000, 1);
    let mut db = tmp.open(1);
    assert_disk_full(export_csv(
        &mut db,
        "t",
        FailingWriter { left: 0 },
        &CsvOptions::default(),
    ));
}

#[cfg(feature = "arrow")]
mod columnar {
    use super::*;
    use arrow_array::cast::AsArray;
    use arrow_array::types::{Float64Type, Int64Type};
    use arrow_array::{Array, RecordBatch};
    use arrow_schema::DataType;
    use squishdb::arrow_io::export_arrow;

    const MIB: usize = 1 << 20;

    fn values(batches: &[RecordBatch]) -> Vec<Vec<Value>> {
        let mut out = Vec::new();
        for b in batches {
            for i in 0..b.num_rows() {
                let row = b.columns().iter().map(|c| {
                    if c.is_null(i) {
                        return Value::Null;
                    }
                    match c.data_type() {
                        DataType::Int64 => Value::Integer(c.as_primitive::<Int64Type>().value(i)),
                        DataType::Float64 => Value::Real(c.as_primitive::<Float64Type>().value(i)),
                        DataType::Utf8 => Value::Text(c.as_string::<i32>().value(i).into()),
                        DataType::Binary => Value::Blob(c.as_binary::<i32>().value(i).to_vec()),
                        other => panic!("unexpected type {}", other),
                    }
                });
                out.push(row.collect());
            }
        }
        out
    }

    fn read_arrow(bytes: Vec<u8>) -> Vec<RecordBatch> {
        arrow_ipc::reader::FileReader::try_new(std::io::Cursor::new(bytes), None)
            .unwrap()
            .map(|b| b.unwrap())
            .collect()
    }

    fn assert_same(a: &[Vec<Value>], b: &[Vec<Value>]) {
        assert_eq!(a.len(), b.len());
        for (i, (x, y)) in a.iter().zip(b).enumerate() {
            assert!(x.len() == y.len() && x.iter().zip(y).all(|(x, y)| x.exact_eq(y)), "row {}", i);
        }
    }

    #[test]
    fn arrow_matches_a_full_scan() {
        let tmp = TempDb::new("arrow");
        let mut db = tmp.open(8);
        mixed_table(&mut db);
        let mut out = Vec::new();
        assert_eq!(export_arrow(&mut db, "t", &mut out).unwrap(), 84);
        assert_same(&values(&read_arrow(out)), &full_scan(&mut db, "t"));

        let mut out = Vec::new();
        assert_eq!(export_arrow(&mut db, "e", &mut out).unwrap(), 0);
        assert!(read_arrow(out).is_empty());
    }

    #[test]
    fn arrow_gives_an_oversized_row_its_own_batch() {
        let tmp = TempDb::new("arrow_wide");
        let mut db = tmp.open(1);
        db.execute("CREATE TABLE t (b BLOB);").unwrap();
        let rows = [10, 10, 17 * MIB, 10]
            .iter()
            .enumerate()
            .map(|(i, &len)| vec![Value::Blob(noise(i as u64, len))])
            .collect();
        db.bulk_insert("t", rows).unwrap();
        let mut out = Vec::new();
        export_arrow(&mut db, "t", &mut out).unwrap();
        let batches = read_arrow(out);
        assert_eq!(batches.iter().map(|b| b.num_rows()).collect::<Vec<_>>(), [2, 1, 1]);
        assert_same(&values(&batches), &full_scan(&mut db, "t"));
    }

    #[test]
    fn arrow_writes_before_reading_the_last_page() {
        let tmp = TempDb::new("arrow_early");
        db_with_bad_page(&tmp, 6, MIB, 5);
        let mut db = tmp.open(1);
        let mut out = Vec::new();
        let res = export_arrow(&mut db, "t", &mut out);
        assert!(matches!(res, Err(Error::Corruption(_))), "{:?}", res);
        assert!(out.len() > 14 * MIB, "{} bytes", out.len());
        assert_disk_full(export_arrow(&mut db, "t", FailingWriter { left: MIB }));
    }

    #[cfg(feature = "parquet")]
    mod parquet_format {
        use super::*;
        use squishdb::arrow_io::export_parquet;

        #[test]
        fn parquet_matches_a_full_scan() {
            let tmp = TempDb::new("parquet");
            let mut db = tmp.open(8);
            mixed_table(&mut db);
            for table in ["t", "e"] {
                let file = tmp.0.with_extension("parquet");
                let n = export_parquet(&mut db, table, std::fs::File::create(&file).unwrap());
                let batches: Vec<RecordBatch> =
                    parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
                        std::fs::File::open(&file).unwrap(),
                    )
                    .unwrap()
                    .build()
                    .unwrap()
                    .map(|b| b.unwrap())
                    .collect();
                std::fs::remove_file(&file).unwrap();
                let expected = full_scan(&mut db, table);
                assert_eq!(n.unwrap(), expected.len() as u64);
                assert_same(&values(&batches), &expected);
            }
        }

        /// The first row group leaves memory at 64 MiB, so this table holds 88 MiB.
        #[test]
        fn parquet_writes_a_row_group_before_reading_the_last_page() {
            let tmp = TempDb::new("parquet_early");
            db_with_bad_page(&tmp, 22, MIB, 21);
            let mut db = tmp.open(1);
            let mut out = Vec::new();
            let res = export_parquet(&mut db, "t", &mut out);
            assert!(matches!(res, Err(Error::Corruption(_))), "{:?}", res);
            assert!(out.len() > 50 * MIB, "{} bytes", out.len());
            assert_disk_full(export_parquet(&mut db, "t", FailingWriter { left: MIB }));
        }
    }
}
