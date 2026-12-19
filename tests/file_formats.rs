//! CSV, Arrow IPC and Parquet import and export.

use std::path::{Path, PathBuf};
use std::process::Command;

use squishdb::types::{ColumnType, Error, Value};
use squishdb::{export_csv, export_csv_file, import_csv, CsvOptions, Database, QueryResult};

fn temp_path(name: &str, ext: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "squishdb_files_{}_{}.{}",
        name,
        std::process::id(),
        ext
    ));
    cleanup(&p);
    p
}

fn cleanup(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in [
        "-wal",
        ".lock",
        "-mvcc.commit.lock",
        "-mvcc.snap.lock",
        "-mvcc.log",
        ".vacuum",
    ] {
        let mut os = path.as_os_str().to_os_string();
        os.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(os));
    }
}

fn write(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
}

fn query(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    for r in db.execute(sql).unwrap().into_iter().rev() {
        if let QueryResult::Rows { rows, .. } = r {
            return rows;
        }
    }
    panic!("no rows for {}", sql);
}

fn col_types(db: &Database, table: &str) -> Vec<(String, ColumnType)> {
    db.table_schema(table)
        .unwrap()
        .columns
        .iter()
        .map(|c| (c.name.clone(), c.col_type))
        .collect()
}

fn assert_rows_eq(a: &[Vec<Value>], b: &[Vec<Value>]) {
    assert_eq!(a.len(), b.len(), "row count");
    for (i, (ra, rb)) in a.iter().zip(b).enumerate() {
        assert_eq!(ra.len(), rb.len(), "row {} width", i);
        for (j, (va, vb)) in ra.iter().zip(rb).enumerate() {
            assert!(va.exact_eq(vb), "row {} col {}: {:?} != {:?}", i, j, va, vb);
        }
    }
}

#[test]
fn csv_import_infers_types_and_keeps_null_vs_empty() {
    let csv = temp_path("infer", "csv");
    let db_path = temp_path("infer", "sqdb");
    write(
        &csv,
        "\u{feff}id,price,zip,name,note\r\n\
         1,1.5,01234,\"Smith, J\",\r\n\
         2,2,99999,\"say \"\"hi\"\"\",\"\"\r\n\
         3,,12345,\"two\nlines\",x\r\n",
    );
    let mut db = Database::open(&db_path).unwrap();
    let rep = import_csv(&mut db, &csv, "t", &CsvOptions::default()).unwrap();
    assert_eq!(rep.rows, 3);
    assert!(rep.created_table);
    assert_eq!(
        col_types(&db, "t"),
        vec![
            ("id".into(), ColumnType::Integer),
            ("price".into(), ColumnType::Real),
            ("zip".into(), ColumnType::Text),
            ("name".into(), ColumnType::Text),
            ("note".into(), ColumnType::Text),
        ]
    );
    let rows = query(
        &mut db,
        "SELECT id, price, zip, name, note FROM t ORDER BY id;",
    );
    assert_rows_eq(
        &rows,
        &[
            vec![
                Value::Integer(1),
                Value::Real(1.5),
                Value::Text("01234".into()),
                Value::Text("Smith, J".into()),
                Value::Null,
            ],
            vec![
                Value::Integer(2),
                Value::Real(2.0),
                Value::Text("99999".into()),
                Value::Text("say \"hi\"".into()),
                Value::Text(String::new()),
            ],
            vec![
                Value::Integer(3),
                Value::Null,
                Value::Text("12345".into()),
                Value::Text("two\nlines".into()),
                Value::Text("x".into()),
            ],
        ],
    );
    drop(db);
    cleanup(&db_path);
    let _ = std::fs::remove_file(&csv);
}

#[test]
fn csv_roundtrip_into_existing_table_is_lossless() {
    let db_path = temp_path("rt_src", "sqdb");
    let db2_path = temp_path("rt_dst", "sqdb");
    let csv = temp_path("rt", "csv");
    let ddl = "CREATE TABLE t (id INTEGER PRIMARY KEY, r REAL, s TEXT, b BLOB);";
    let mut db = Database::open(&db_path).unwrap();
    db.execute(ddl).unwrap();
    let rows = vec![
        vec![
            Value::Integer(1),
            Value::Real(0.1),
            Value::Text("007".into()),
            Value::Blob(vec![0, 255, 7]),
        ],
        vec![
            Value::Integer(2),
            Value::Real(-0.0),
            Value::Text(String::new()),
            Value::Blob(vec![]),
        ],
        vec![
            Value::Integer(3),
            Value::Real(f64::NAN),
            Value::Null,
            Value::Null,
        ],
        vec![
            Value::Integer(4),
            Value::Real(1e300),
            Value::Text("a,b\n\"c\"".into()),
            Value::Blob(b"x".to_vec()),
        ],
        vec![
            Value::Integer(5),
            Value::Real(f64::NEG_INFINITY),
            Value::Text("ünï ✓".into()),
            Value::Null,
        ],
        vec![
            Value::Integer(i64::MIN),
            Value::Real(5e-324),
            Value::Text(" pad ".into()),
            Value::Null,
        ],
    ];
    db.bulk_insert("t", rows).unwrap();
    let n = export_csv_file(&mut db, "t", &csv, &CsvOptions::default()).unwrap();
    assert_eq!(n, 6);
    let before = query(&mut db, "SELECT * FROM t ORDER BY id;");

    let mut db2 = Database::open(&db2_path).unwrap();
    db2.execute(ddl).unwrap();
    let rep = import_csv(&mut db2, &csv, "t", &CsvOptions::default()).unwrap();
    assert!(!rep.created_table);
    assert_eq!(rep.rows, 6);
    let after = query(&mut db2, "SELECT * FROM t ORDER BY id;");
    assert_eq!(before.len(), after.len());
    for (a, b) in before.iter().zip(&after) {
        for (va, vb) in a.iter().zip(b) {
            let same = match (va, vb) {
                (Value::Real(x), Value::Real(y)) if x.is_nan() => y.is_nan(),
                _ => va.exact_eq(vb),
            };
            assert!(same, "{:?} != {:?}", va, vb);
        }
    }
    drop(db);
    drop(db2);
    cleanup(&db_path);
    cleanup(&db2_path);
    let _ = std::fs::remove_file(&csv);
}

#[test]
fn csv_header_maps_by_name_and_fills_defaults() {
    let db_path = temp_path("map", "sqdb");
    let csv = temp_path("map", "csv");
    write(&csv, "NAME,id\nann,1\nbob,2\n");
    let mut db = Database::open(&db_path).unwrap();
    db.execute("CREATE TABLE p (id INTEGER, name TEXT, score REAL DEFAULT 9.5);")
        .unwrap();
    import_csv(&mut db, &csv, "p", &CsvOptions::default()).unwrap();
    let rows = query(&mut db, "SELECT id, name, score FROM p ORDER BY id;");
    assert_rows_eq(
        &rows,
        &[
            vec![
                Value::Integer(1),
                Value::Text("ann".into()),
                Value::Real(9.5),
            ],
            vec![
                Value::Integer(2),
                Value::Text("bob".into()),
                Value::Real(9.5),
            ],
        ],
    );

    write(&csv, "id,nope\n1,2\n");
    let err = import_csv(&mut db, &csv, "p", &CsvOptions::default()).unwrap_err();
    assert!(matches!(err, Error::Schema(_)), "{:?}", err);
    drop(db);
    cleanup(&db_path);
    let _ = std::fs::remove_file(&csv);
}

#[test]
fn csv_bad_input_writes_nothing() {
    let db_path = temp_path("bad", "sqdb");
    let csv = temp_path("bad", "csv");
    let mut db = Database::open(&db_path).unwrap();

    // Ragged record near the end: no table appears.
    let mut body = String::from("a,b\n");
    for i in 0..5000 {
        body.push_str(&format!("{},{}\n", i, i));
    }
    body.push_str("1,2,3\n");
    write(&csv, &body);
    let err = import_csv(&mut db, &csv, "r", &CsvOptions::default()).unwrap_err();
    assert!(format!("{}", err).contains("line 5002"), "{}", err);
    assert!(db.table_schema("r").is_none());

    // Type error into an existing INTEGER column after one full batch: zero rows land.
    db.execute("CREATE TABLE n (a INTEGER, b INTEGER);")
        .unwrap();
    let mut body = String::from("a,b\n");
    for i in 0..5000 {
        body.push_str(&format!("{},{}\n", i, i));
    }
    body.push_str("1,oops\n");
    write(&csv, &body);
    let err = import_csv(&mut db, &csv, "n", &CsvOptions::default()).unwrap_err();
    assert!(format!("{}", err).contains("expects INTEGER"), "{}", err);
    assert_eq!(db.count_rows("n").unwrap(), 0);

    for bad in ["a\n\"open", "a\n\"x\"y\n", "a,a\n1,2\n", ",b\n1,2\n"] {
        write(&csv, bad);
        assert!(
            import_csv(&mut db, &csv, "z", &CsvOptions::default()).is_err(),
            "{:?}",
            bad
        );
        assert!(db.table_schema("z").is_none());
    }
    std::fs::write(&csv, b"a\n\xff\xfe\n").unwrap();
    assert!(import_csv(&mut db, &csv, "z", &CsvOptions::default()).is_err());

    let bad_delim = CsvOptions {
        delimiter: b'"',
        ..CsvOptions::default()
    };
    assert!(import_csv(&mut db, &csv, "z", &bad_delim).is_err());
    drop(db);
    cleanup(&db_path);
    let _ = std::fs::remove_file(&csv);
}

#[test]
fn csv_no_header_tsv_and_large_clustered_import_survive_reopen() {
    let db_path = temp_path("big", "sqdb");
    let tsv = temp_path("big", "tsv");
    let mut body = String::new();
    for i in 0..20_000 {
        body.push_str(&format!("{}\t{}\t{}\n", i % 7, i, (i as f64) * 0.25));
    }
    write(&tsv, &body);
    let opts = CsvOptions {
        delimiter: b'\t',
        has_header: false,
        cluster_by: vec!["c1".into(), "c2".into()],
    };
    {
        let mut db = Database::open(&db_path).unwrap();
        let rep = import_csv(&mut db, &tsv, "ticks", &opts).unwrap();
        assert_eq!(rep.rows, 20_000);
        assert_eq!(
            col_types(&db, "ticks"),
            vec![
                ("c1".into(), ColumnType::Integer),
                ("c2".into(), ColumnType::Integer),
                ("c3".into(), ColumnType::Real),
            ]
        );
        assert_eq!(
            db.table_schema("ticks").unwrap().cluster_by,
            vec!["c1", "c2"]
        );
    }
    let mut db = Database::open(&db_path).unwrap();
    assert_eq!(db.count_rows("ticks").unwrap(), 20_000);
    let rows = query(&mut db, "SELECT SUM(c2), MAX(c3) FROM ticks;");
    assert!(rows[0][0].exact_eq(&Value::Integer(199_990_000)));
    assert!(rows[0][1].exact_eq(&Value::Real(19_999.0 * 0.25)));

    // Export with a custom delimiter and no header goes to any writer.
    let mut out = Vec::new();
    let semi = CsvOptions {
        delimiter: b';',
        has_header: false,
        cluster_by: Vec::new(),
    };
    assert_eq!(
        export_csv(&mut db, "ticks", &mut out, &semi).unwrap(),
        20_000
    );
    assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 20_000);
    assert!(out.contains(&b';'));
    drop(db);
    cleanup(&db_path);
    let _ = std::fs::remove_file(&tsv);
}

#[test]
fn csv_header_only_creates_empty_text_table() {
    let db_path = temp_path("hdr", "sqdb");
    let csv = temp_path("hdr", "csv");
    write(&csv, "a,b\n");
    let mut db = Database::open(&db_path).unwrap();
    let rep = import_csv(&mut db, &csv, "e", &CsvOptions::default()).unwrap();
    assert_eq!(rep.rows, 0);
    assert_eq!(
        col_types(&db, "e"),
        vec![
            ("a".into(), ColumnType::Text),
            ("b".into(), ColumnType::Text)
        ]
    );
    write(&csv, "");
    assert!(import_csv(&mut db, &csv, "e2", &CsvOptions::default()).is_err());
    drop(db);
    cleanup(&db_path);
    let _ = std::fs::remove_file(&csv);
}

#[test]
fn csv_one_column_roundtrip_preserves_null_and_empty_text() {
    let db_path = temp_path("onecol_src", "sqdb");
    let db2_path = temp_path("onecol_dst", "sqdb");
    let csv = temp_path("onecol", "csv");

    let mut db = Database::open(&db_path).unwrap();
    db.execute("CREATE TABLE nums (x INTEGER);").unwrap();
    db.bulk_insert(
        "nums",
        vec![
            vec![Value::Integer(1)],
            vec![Value::Null],
            vec![Value::Integer(2)],
        ],
    )
    .unwrap();
    assert_eq!(
        export_csv_file(&mut db, "nums", &csv, &CsvOptions::default()).unwrap(),
        3
    );
    assert_eq!(std::fs::read_to_string(&csv).unwrap(), "x\n1\n\n2\n");

    let mut db2 = Database::open(&db2_path).unwrap();
    let rep = import_csv(&mut db2, &csv, "nums", &CsvOptions::default()).unwrap();
    assert_eq!(rep.rows, 3);
    assert_eq!(col_types(&db2, "nums"), vec![("x".into(), ColumnType::Integer)]);
    assert_rows_eq(
        &query(&mut db2, "SELECT x FROM nums;"),
        &[
            vec![Value::Integer(1)],
            vec![Value::Null],
            vec![Value::Integer(2)],
        ],
    );

    // 1-column TEXT table distinguishing NULL (blank line) from "" (quoted empty string).
    db.execute("CREATE TABLE strs (s TEXT);").unwrap();
    db.bulk_insert(
        "strs",
        vec![
            vec![Value::Text("a".into())],
            vec![Value::Null],
            vec![Value::Text(String::new())],
            vec![Value::Text("b".into())],
        ],
    )
    .unwrap();
    assert_eq!(
        export_csv_file(&mut db, "strs", &csv, &CsvOptions::default()).unwrap(),
        4
    );
    assert_eq!(
        std::fs::read_to_string(&csv).unwrap(),
        "s\na\n\n\"\"\nb\n"
    );
    let rep = import_csv(&mut db2, &csv, "strs", &CsvOptions::default()).unwrap();
    assert_eq!(rep.rows, 4);
    assert_rows_eq(
        &query(&mut db2, "SELECT s FROM strs;"),
        &[
            vec![Value::Text("a".into())],
            vec![Value::Null],
            vec![Value::Text(String::new())],
            vec![Value::Text("b".into())],
        ],
    );

    drop(db);
    drop(db2);
    cleanup(&db_path);
    cleanup(&db2_path);
    let _ = std::fs::remove_file(&csv);
}

#[test]
fn csv_leading_plus_stays_text_on_inference_and_parses_in_real_column() {
    let db_path = temp_path("plus", "sqdb");
    let csv = temp_path("plus", "csv");
    write(
        &csv,
        "code,phone,mixed,signed_real\n\
         +5,+14155550199,1,-3.5\n\
         +10,+12125550100,+5,2.5\n",
    );
    let mut db = Database::open(&db_path).unwrap();
    let rep = import_csv(&mut db, &csv, "inferred", &CsvOptions::default()).unwrap();
    assert_eq!(rep.rows, 2);
    assert_eq!(
        col_types(&db, "inferred"),
        vec![
            ("code".into(), ColumnType::Text),
            ("phone".into(), ColumnType::Text),
            ("mixed".into(), ColumnType::Text),
            ("signed_real".into(), ColumnType::Real),
        ]
    );
    assert_rows_eq(
        &query(&mut db, "SELECT code, phone, mixed, signed_real FROM inferred;"),
        &[
            vec![
                Value::Text("+5".into()),
                Value::Text("+14155550199".into()),
                Value::Text("1".into()),
                Value::Real(-3.5),
            ],
            vec![
                Value::Text("+10".into()),
                Value::Text("+12125550100".into()),
                Value::Text("+5".into()),
                Value::Real(2.5),
            ],
        ],
    );

    // Explicit REAL column still accepts signed reals with a leading '+'.
    db.execute("CREATE TABLE explicit_real (v REAL);").unwrap();
    write(&csv, "v\n+5\n+1.5\n-2.25\n");
    import_csv(&mut db, &csv, "explicit_real", &CsvOptions::default()).unwrap();
    assert_rows_eq(
        &query(&mut db, "SELECT v FROM explicit_real;"),
        &[
            vec![Value::Real(5.0)],
            vec![Value::Real(1.5)],
            vec![Value::Real(-2.25)],
        ],
    );

    drop(db);
    cleanup(&db_path);
    let _ = std::fs::remove_file(&csv);
}

#[test]
fn csv_import_inside_transaction_commits_and_rolls_back() {
    let db_path = temp_path("tx_csv", "sqdb");
    let csv = temp_path("tx_csv", "csv");
    write(&csv, "id,name\n1,alice\n2,bob\n");
    {
        let mut db = Database::open(&db_path).unwrap();

        db.begin().unwrap();
        let rep = import_csv(&mut db, &csv, "rolled_back", &CsvOptions::default()).unwrap();
        assert_eq!(rep.rows, 2);
        assert_eq!(db.count_rows("rolled_back").unwrap(), 2);
        db.rollback().unwrap();
        assert!(db.table_schema("rolled_back").is_none());

        db.begin().unwrap();
        let rep = import_csv(&mut db, &csv, "committed", &CsvOptions::default()).unwrap();
        assert_eq!(rep.rows, 2);
        db.commit().unwrap();
        assert_eq!(db.count_rows("committed").unwrap(), 2);
    }

    // Reopen to confirm committed rows persisted in the WAL/database and rolled-back table did not.
    let mut db = Database::open(&db_path).unwrap();
    assert!(db.table_schema("rolled_back").is_none());
    assert_rows_eq(
        &query(&mut db, "SELECT id, name FROM committed ORDER BY id;"),
        &[
            vec![Value::Integer(1), Value::Text("alice".into())],
            vec![Value::Integer(2), Value::Text("bob".into())],
        ],
    );

    drop(db);
    cleanup(&db_path);
    let _ = std::fs::remove_file(&csv);
}

#[test]
fn csv_rejects_empty_table_name_and_preserves_file_on_export_error() {
    let db_path = temp_path("val_err", "sqdb");
    let csv = temp_path("val_err", "csv");
    let existing_out = temp_path("val_err_keep", "csv");
    let missing_out = temp_path("val_err_none", "csv");
    write(&csv, "a\n1\n");
    write(&existing_out, "keep me");

    let mut db = Database::open(&db_path).unwrap();
    db.execute("CREATE TABLE t (a INTEGER);").unwrap();

    for bad_table in ["", "   ", "\t\n"] {
        let err = import_csv(&mut db, &csv, bad_table, &CsvOptions::default()).unwrap_err();
        assert!(matches!(err, Error::InvalidData(_)), "{:?}", err);
    }

    let err = export_csv_file(&mut db, "no_such_table", &existing_out, &CsvOptions::default())
        .unwrap_err();
    assert!(matches!(err, Error::Schema(_)), "{:?}", err);
    assert_eq!(std::fs::read_to_string(&existing_out).unwrap(), "keep me");

    let bad_delim = CsvOptions {
        delimiter: b'"',
        ..CsvOptions::default()
    };
    let err = export_csv_file(&mut db, "t", &existing_out, &bad_delim).unwrap_err();
    assert!(matches!(err, Error::InvalidData(_)), "{:?}", err);
    assert_eq!(std::fs::read_to_string(&existing_out).unwrap(), "keep me");

    assert!(export_csv_file(&mut db, "no_such_table", &missing_out, &CsvOptions::default()).is_err());
    assert!(!missing_out.exists());

    drop(db);
    cleanup(&db_path);
    let _ = std::fs::remove_file(&csv);
    let _ = std::fs::remove_file(&existing_out);
}

#[test]
fn cli_import_and_export_csv() {
    let exe = env!("CARGO_BIN_EXE_squishdb");
    let db_path = temp_path("cli", "sqdb");
    let src = temp_path("cli_src", "csv");
    let dst = temp_path("cli_dst", "csv");
    write(&src, "ts,price\n100,1.25\n101,1.5\n");

    let out = Command::new(exe)
        .args([
            "import",
            db_path.to_str().unwrap(),
            src.to_str().unwrap(),
            "--table",
            "q",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Imported 2 rows"), "{}", text);
    assert!(text.contains("ts INTEGER, price REAL"), "{}", text);

    let out = Command::new(exe)
        .args([
            "export",
            db_path.to_str().unwrap(),
            "q",
            dst.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body = std::fs::read_to_string(&dst).unwrap();
    assert!(body.starts_with("ts,price\n"), "{}", body);
    assert!(
        body.contains("100,1.25\n") && body.contains("101,1.5\n"),
        "{}",
        body
    );

    // Missing --table, empty --table, and unknown formats fail with a message.
    let out = Command::new(exe)
        .args(["import", db_path.to_str().unwrap(), src.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success());

    let empty_tbl_db = temp_path("cli_empty_tbl", "sqdb");
    let out = Command::new(exe)
        .args([
            "import",
            empty_tbl_db.to_str().unwrap(),
            src.to_str().unwrap(),
            "--table",
            "   ",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!empty_tbl_db.exists());

    let out = Command::new(exe)
        .args(["export", db_path.to_str().unwrap(), "q", "out.xyz"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--format"));

    #[cfg(not(feature = "parquet"))]
    {
        let pq = temp_path("cli", "parquet");
        let stray_db = temp_path("cli_no_pq", "sqdb");
        let out = Command::new(exe)
            .args([
                "import",
                stray_db.to_str().unwrap(),
                pq.to_str().unwrap(),
                "--table",
                "q",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("--features parquet"));
        assert!(!stray_db.exists());

        let out = Command::new(exe)
            .args([
                "export",
                db_path.to_str().unwrap(),
                "q",
                pq.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("--features parquet"));
    }

    #[cfg(not(feature = "arrow"))]
    {
        let arr = temp_path("cli", "arrow");
        let stray_db = temp_path("cli_no_arrow", "sqdb");
        let out = Command::new(exe)
            .args([
                "import",
                stray_db.to_str().unwrap(),
                arr.to_str().unwrap(),
                "--table",
                "q",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("--features arrow"));
        assert!(!stray_db.exists());
    }

    cleanup(&db_path);
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&dst);
}

#[cfg(feature = "arrow")]
mod arrow_formats {
    use super::*;
    use std::sync::Arc;

    use arrow_array::builder::{ListBuilder, StringDictionaryBuilder};
    use arrow_array::types::Int32Type;
    use arrow_array::{
        ArrayRef, BooleanArray, Date32Array, Decimal128Array, Float32Array, Int64Array, NullArray,
        RecordBatch, StringArray, TimestampMillisecondArray, UInt64Array,
    };
    use arrow_schema::{DataType, Field, Schema, TimeUnit};
    use squishdb::arrow_io::{export_arrow, import_arrow};

    fn sample_db(path: &Path) -> Database {
        let mut db = Database::open(path).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, r REAL, s TEXT, b BLOB);")
            .unwrap();
        let mut rows = Vec::new();
        for i in 0..70_000i64 {
            rows.push(vec![
                Value::Integer(i),
                if i % 5 == 0 {
                    Value::Null
                } else {
                    Value::Real(i as f64 / 3.0)
                },
                Value::Text(format!("sym{}", i % 13)),
                if i % 2 == 0 {
                    Value::Blob(i.to_le_bytes().to_vec())
                } else {
                    Value::Null
                },
            ]);
        }
        db.bulk_insert("t", rows).unwrap();
        db.checkpoint().unwrap();
        db
    }

    /// Batch that covers the less common Arrow types the importer maps.
    fn mixed_batch() -> RecordBatch {
        let mut dict = StringDictionaryBuilder::<Int32Type>::new();
        dict.append_value("gold");
        dict.append_null();
        dict.append_value("gold");
        let cols: Vec<ArrayRef> = vec![
            Arc::new(BooleanArray::from(vec![Some(true), None, Some(false)])),
            Arc::new(Float32Array::from(vec![Some(1.5f32), None, Some(-2.0)])),
            Arc::new(Date32Array::from(vec![Some(19_000), None, Some(0)])),
            Arc::new(TimestampMillisecondArray::from(vec![
                Some(1_700_000_000_000),
                None,
                Some(-1),
            ])),
            Arc::new(
                Decimal128Array::from(vec![Some(12_345i128), None, Some(-5)])
                    .with_precision_and_scale(10, 2)
                    .unwrap(),
            ),
            Arc::new(dict.finish()),
            Arc::new(UInt64Array::from(vec![
                Some(7u64),
                None,
                Some(i64::MAX as u64),
            ])),
        ];
        let schema = Schema::new(vec![
            Field::new("flag", DataType::Boolean, true),
            Field::new("f32", DataType::Float32, true),
            Field::new("day", DataType::Date32, true),
            Field::new("ts", DataType::Timestamp(TimeUnit::Millisecond, None), true),
            Field::new("dec", DataType::Decimal128(10, 2), true),
            Field::new(
                "sym",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                true,
            ),
            Field::new("u", DataType::UInt64, true),
        ]);
        RecordBatch::try_new(Arc::new(schema), cols).unwrap()
    }

    fn check_mixed(db: &mut Database, table: &str) {
        assert_eq!(
            col_types(db, table),
            vec![
                ("flag".into(), ColumnType::Integer),
                ("f32".into(), ColumnType::Real),
                ("day".into(), ColumnType::Integer),
                ("ts".into(), ColumnType::Integer),
                ("dec".into(), ColumnType::Text),
                ("sym".into(), ColumnType::Text),
                ("u".into(), ColumnType::Integer),
            ]
        );
        let rows = query(db, &format!("SELECT * FROM {};", table));
        assert_rows_eq(
            &rows,
            &[
                vec![
                    Value::Integer(1),
                    Value::Real(1.5),
                    Value::Integer(19_000),
                    Value::Integer(1_700_000_000_000),
                    Value::Text("123.45".into()),
                    Value::Text("gold".into()),
                    Value::Integer(7),
                ],
                vec![Value::Null; 7],
                vec![
                    Value::Integer(0),
                    Value::Real(-2.0),
                    Value::Integer(0),
                    Value::Integer(-1),
                    Value::Text("-0.05".into()),
                    Value::Text("gold".into()),
                    Value::Integer(i64::MAX),
                ],
            ],
        );
    }

    fn write_ipc(path: &Path, batch: &RecordBatch) {
        let f = std::fs::File::create(path).unwrap();
        let mut w = arrow_ipc::writer::FileWriter::try_new(f, &batch.schema()).unwrap();
        w.write(batch).unwrap();
        w.finish().unwrap();
    }

    #[test]
    fn arrow_ipc_roundtrip_is_lossless() {
        let src = temp_path("ipc_src", "sqdb");
        let dst = temp_path("ipc_dst", "sqdb");
        let file = temp_path("ipc", "arrow");
        let mut db = sample_db(&src);
        let n = export_arrow(&mut db, "t", std::fs::File::create(&file).unwrap()).unwrap();
        assert_eq!(n, 70_000);
        let before = query(&mut db, "SELECT * FROM t ORDER BY id;");

        let mut db2 = Database::open(&dst).unwrap();
        let rep = import_arrow(&mut db2, &file, "t", &[]).unwrap();
        assert!(rep.created_table);
        assert_eq!(rep.rows, 70_000);
        assert_eq!(col_types(&db2, "t"), col_types(&db, "t"));
        let after = query(&mut db2, "SELECT * FROM t ORDER BY id;");
        assert_rows_eq(&before, &after);
        drop(db);
        drop(db2);
        cleanup(&src);
        cleanup(&dst);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn arrow_ipc_maps_types_streams_and_rejects_nested() {
        let db_path = temp_path("ipc_types", "sqdb");
        let file = temp_path("ipc_types", "arrow");
        let mut db = Database::open(&db_path).unwrap();
        write_ipc(&file, &mixed_batch());
        import_arrow(&mut db, &file, "m", &[]).unwrap();
        check_mixed(&mut db, "m");

        // IPC stream format (no ARROW1 magic) reads too.
        let batch = mixed_batch();
        let f = std::fs::File::create(&file).unwrap();
        let mut w = arrow_ipc::writer::StreamWriter::try_new(f, &batch.schema()).unwrap();
        w.write(&batch).unwrap();
        w.finish().unwrap();
        import_arrow(&mut db, &file, "m2", &[]).unwrap();
        check_mixed(&mut db, "m2");

        // A UInt64 above i64::MAX fails and removes the half-made table.
        let big = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new("u", DataType::UInt64, false)])),
            vec![Arc::new(UInt64Array::from(vec![1u64, u64::MAX]))],
        )
        .unwrap();
        write_ipc(&file, &big);
        let err = import_arrow(&mut db, &file, "big", &[]).unwrap_err();
        assert!(
            format!("{}", err).contains("above the INTEGER range"),
            "{}",
            err
        );
        assert!(db.table_schema("big").is_none());

        // Nested types fail before any table is created.
        let mut lb = ListBuilder::new(arrow_array::builder::Int64Builder::new());
        lb.values().append_value(1);
        lb.append(true);
        let list = lb.finish();
        let nested = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "l",
                arrow_array::Array::data_type(&list).clone(),
                true,
            )])),
            vec![Arc::new(list)],
        )
        .unwrap();
        write_ipc(&file, &nested);
        let err = import_arrow(&mut db, &file, "nested", &[]).unwrap_err();
        assert!(
            format!("{}", err).contains("unsupported Arrow type"),
            "{}",
            err
        );
        assert!(db.table_schema("nested").is_none());

        // Garbage is an error, not a panic.
        std::fs::write(&file, b"ARROW1 not really").unwrap();
        assert!(import_arrow(&mut db, &file, "junk", &[]).is_err());
        std::fs::write(&file, b"").unwrap();
        assert!(import_arrow(&mut db, &file, "junk", &[]).is_err());
        drop(db);
        cleanup(&db_path);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn arrow_import_into_existing_table_checks_types() {
        let db_path = temp_path("ipc_exist", "sqdb");
        let file = temp_path("ipc_exist", "arrow");
        let mut db = Database::open(&db_path).unwrap();
        db.execute("CREATE TABLE e (name TEXT, v REAL, extra INTEGER DEFAULT 42);")
            .unwrap();
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("V", DataType::Int64, true),
                Field::new("name", DataType::Utf8, true),
            ])),
            vec![
                Arc::new(Int64Array::from(vec![Some(3), None])),
                Arc::new(StringArray::from(vec![Some("a"), Some("b")])),
            ],
        )
        .unwrap();
        write_ipc(&file, &batch);
        let rep = import_arrow(&mut db, &file, "e", &[]).unwrap();
        assert!(!rep.created_table);
        let rows = query(&mut db, "SELECT name, v, extra FROM e ORDER BY name;");
        assert_rows_eq(
            &rows,
            &[
                vec![
                    Value::Text("a".into()),
                    Value::Real(3.0),
                    Value::Integer(42),
                ],
                vec![Value::Text("b".into()), Value::Null, Value::Integer(42)],
            ],
        );

        db.execute("CREATE TABLE i (v INTEGER);").unwrap();
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new("v", DataType::Utf8, true)])),
            vec![Arc::new(StringArray::from(vec!["x"]))],
        )
        .unwrap();
        write_ipc(&file, &batch);
        let err = import_arrow(&mut db, &file, "i", &[]).unwrap_err();
        assert!(matches!(err, Error::Schema(_)), "{:?}", err);
        assert_eq!(db.count_rows("i").unwrap(), 0);

        // DataType::Null loads NULLs into existing INTEGER, REAL, TEXT and BLOB columns.
        db.execute("CREATE TABLE nulls (i INTEGER, r REAL, s TEXT, b BLOB);")
            .unwrap();
        let null_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("i", DataType::Null, true),
                Field::new("r", DataType::Null, true),
                Field::new("s", DataType::Null, true),
                Field::new("b", DataType::Null, true),
            ])),
            vec![
                Arc::new(NullArray::new(2)),
                Arc::new(NullArray::new(2)),
                Arc::new(NullArray::new(2)),
                Arc::new(NullArray::new(2)),
            ],
        )
        .unwrap();
        write_ipc(&file, &null_batch);
        let rep = import_arrow(&mut db, &file, "nulls", &[]).unwrap();
        assert_eq!(rep.rows, 2);
        assert_rows_eq(
            &query(&mut db, "SELECT i, r, s, b FROM nulls;"),
            &[vec![Value::Null; 4], vec![Value::Null; 4]],
        );

        // Empty or whitespace-only table name fails upfront.
        assert!(matches!(
            import_arrow(&mut db, &file, "", &[]).unwrap_err(),
            Error::InvalidData(_)
        ));
        assert!(matches!(
            import_arrow(&mut db, &file, "   ", &[]).unwrap_err(),
            Error::InvalidData(_)
        ));

        // Import inside an active transaction respects ROLLBACK and COMMIT.
        db.begin().unwrap();
        import_arrow(&mut db, &file, "tx_rb", &[]).unwrap();
        assert_eq!(db.count_rows("tx_rb").unwrap(), 2);
        db.rollback().unwrap();
        assert!(db.table_schema("tx_rb").is_none());

        db.begin().unwrap();
        import_arrow(&mut db, &file, "tx_ok", &[]).unwrap();
        db.commit().unwrap();
        assert_eq!(db.count_rows("tx_ok").unwrap(), 2);

        drop(db);
        cleanup(&db_path);
        let _ = std::fs::remove_file(&file);
    }

    #[cfg(feature = "parquet")]
    mod parquet_format {
        use super::*;
        use parquet::arrow::ArrowWriter;
        use parquet::basic::Compression;
        use parquet::file::properties::WriterProperties;
        use squishdb::arrow_io::{export_parquet, import_parquet};

        #[test]
        fn parquet_roundtrip_is_lossless_and_smaller_than_csv() {
            let src = temp_path("pq_src", "sqdb");
            let dst = temp_path("pq_dst", "sqdb");
            let file = temp_path("pq", "parquet");
            let csv = temp_path("pq", "csv");
            let mut db = sample_db(&src);
            assert_eq!(
                export_parquet(&mut db, "t", std::fs::File::create(&file).unwrap()).unwrap(),
                70_000
            );
            export_csv_file(&mut db, "t", &csv, &CsvOptions::default()).unwrap();
            assert!(
                std::fs::metadata(&file).unwrap().len() < std::fs::metadata(&csv).unwrap().len()
            );
            let before = query(&mut db, "SELECT * FROM t ORDER BY id;");

            let mut db2 = Database::open(&dst).unwrap();
            let rep = import_parquet(&mut db2, &file, "t", &["s".into()]).unwrap();
            assert_eq!(rep.rows, 70_000);
            assert_eq!(db2.table_schema("t").unwrap().cluster_by, vec!["s"]);
            assert_eq!(col_types(&db2, "t"), col_types(&db, "t"));
            let after = query(&mut db2, "SELECT * FROM t ORDER BY id;");
            assert_rows_eq(&before, &after);
            drop(db);
            drop(db2);
            cleanup(&src);
            cleanup(&dst);
            let _ = std::fs::remove_file(&file);
            let _ = std::fs::remove_file(&csv);
        }

        #[test]
        fn parquet_reads_other_codecs_and_types() {
            let db_path = temp_path("pq_types", "sqdb");
            let file = temp_path("pq_types", "parquet");
            let mut db = Database::open(&db_path).unwrap();
            for (i, codec) in [
                Compression::UNCOMPRESSED,
                Compression::SNAPPY,
                Compression::LZ4_RAW,
                Compression::GZIP(Default::default()),
                Compression::BROTLI(Default::default()),
            ]
            .into_iter()
            .enumerate()
            {
                let batch = mixed_batch();
                let props = WriterProperties::builder().set_compression(codec).build();
                let f = std::fs::File::create(&file).unwrap();
                let mut w = ArrowWriter::try_new(f, batch.schema(), Some(props)).unwrap();
                w.write(&batch).unwrap();
                w.close().unwrap();
                let table = format!("m{}", i);
                import_parquet(&mut db, &file, &table, &[]).unwrap();
                check_mixed(&mut db, &table);
            }
            std::fs::write(&file, b"PAR1 truncated").unwrap();
            assert!(import_parquet(&mut db, &file, "junk", &[]).is_err());
            assert!(db.table_schema("junk").is_none());

            // Empty table name and active transaction behavior for Parquet import.
            let batch = mixed_batch();
            let f = std::fs::File::create(&file).unwrap();
            let mut w = ArrowWriter::try_new(f, batch.schema(), None).unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();

            assert!(matches!(
                import_parquet(&mut db, &file, "  ", &[]).unwrap_err(),
                Error::InvalidData(_)
            ));

            db.begin().unwrap();
            import_parquet(&mut db, &file, "pq_rb", &[]).unwrap();
            assert_eq!(db.count_rows("pq_rb").unwrap(), 3);
            db.rollback().unwrap();
            assert!(db.table_schema("pq_rb").is_none());

            db.begin().unwrap();
            import_parquet(&mut db, &file, "pq_ok", &[]).unwrap();
            db.commit().unwrap();
            assert_eq!(db.count_rows("pq_ok").unwrap(), 3);

            drop(db);
            cleanup(&db_path);
            let _ = std::fs::remove_file(&file);
        }

        #[test]
        fn cli_parquet_roundtrip() {
            let exe = env!("CARGO_BIN_EXE_squishdb");
            let src = temp_path("cli_pq_src", "sqdb");
            let dst = temp_path("cli_pq_dst", "sqdb");
            let file = temp_path("cli_pq", "parquet");
            drop(sample_db(&src));
            let out = Command::new(exe)
                .args(["export", src.to_str().unwrap(), "t", file.to_str().unwrap()])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let out = Command::new(exe)
                .args([
                    "import",
                    dst.to_str().unwrap(),
                    file.to_str().unwrap(),
                    "--table",
                    "t",
                    "--cluster",
                    "s",
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("Imported 70000 rows"));
            let db = Database::open(&dst).unwrap();
            assert_eq!(db.count_rows("t").unwrap(), 70_000);
            drop(db);
            cleanup(&src);
            cleanup(&dst);
            let _ = std::fs::remove_file(&file);
        }
    }
}
