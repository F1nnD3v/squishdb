//! CSV, Arrow IPC and Parquet import and export.

use std::path::{Path, PathBuf};
use std::process::Command;

use squishdb::types::{ColumnType, Error, Value};
use squishdb::{export_csv, export_csv_file, import_csv, CsvOptions, Database, DbOptions, QueryResult};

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

/// Opens with small pages, so an import of a few thousand rows flushes many of them.
fn open_small_pages(path: &Path) -> Database {
    let opts = DbOptions {
        page_rows: 512,
        parallel_workers: 2,
        ..DbOptions::default()
    };
    Database::open_with_options(path, opts).unwrap()
}

/// `dst` with every constraint kind. 1,000 rows sit in pages and 10 more only in the WAL.
fn constrained_db(path: &Path) -> Database {
    let mut db = open_small_pages(path);
    db.execute(
        "CREATE TABLE parent (id INTEGER PRIMARY KEY);
         INSERT INTO parent VALUES (1), (2);
         CREATE TABLE dst (id INTEGER PRIMARY KEY, code INTEGER UNIQUE, k INTEGER,
             qty INTEGER CHECK (qty >= 0), name TEXT NOT NULL,
             pid INTEGER REFERENCES parent (id));
         CREATE UNIQUE INDEX ux_k ON dst (k);
         CREATE INDEX ix_name ON dst (name);",
    )
    .unwrap();
    let rows = (1..=1000i64).map(|i| {
        vec![
            Value::Integer(i),
            Value::Integer(-i),
            Value::Integer(-i),
            Value::Integer(0),
            Value::Text(format!("old{}", i % 10)),
            Value::Integer(1),
        ]
    });
    db.bulk_insert("dst", rows.collect()).unwrap();
    db.checkpoint().unwrap();
    for i in 1001..=1010 {
        db.execute(&format!("INSERT INTO dst VALUES ({i}, -{i}, -{i}, 0, 'hot', 2);"))
            .unwrap();
    }
    db
}

/// Rows, indexed lookups, and the next generated key of `dst`.
fn dst_state(db: &mut Database) -> (Vec<String>, i64) {
    let rows = query(db, "SELECT * FROM dst ORDER BY id;");
    let mut names: Vec<String> = rows.iter().map(|r| format!("{:?}", r[4])).collect();
    names.sort();
    names.dedup();
    for name in names.iter().map(|n| n.split('"').nth(1).unwrap()) {
        let indexed = query(db, &format!("SELECT id FROM dst WHERE name = '{}' ORDER BY id;", name));
        let scanned = rows
            .iter()
            .filter(|r| matches!(&r[4], Value::Text(t) if t == name))
            .map(|r| vec![r[0].clone()])
            .collect::<Vec<_>>();
        assert_rows_eq(&indexed, &scanned);
    }
    // No trace of the rejected rows in an index.
    for sql in ["name = 'new'", "k = 1", "code = 1"] {
        assert!(query(db, &format!("SELECT id FROM dst WHERE {};", sql)).is_empty());
    }
    (
        rows.iter().map(|r| format!("{:?}", r)).collect(),
        db.table_schema("dst").unwrap().next_rowid,
    )
}

/// 4,096 valid records, which fill the first import batch, then `last`.
fn late_record(sep: char, last: &str) -> String {
    let mut body = String::from("id,code,k,qty,name,pid\n");
    for i in 1..=4096 {
        body.push_str(&format!("{},{i},{i},1,new,2\n", 5000 + i));
    }
    body.push_str(last);
    body.push('\n');
    body.replace(',', &sep.to_string())
}

const LATE_ERRORS: [(&str, &str); 7] = [
    ("9999,1,9999,1,new,2", "UNIQUE"),
    ("9999,-5,9999,1,new,2", "UNIQUE"),
    ("5001,9999,9999,1,new,2", "UNIQUE"),
    ("9999,9999,1,1,new,2", "UNIQUE index"),
    ("9999,9999,9999,-1,new,2", "CHECK"),
    ("9999,9999,9999,1,,2", "NOT NULL"),
    ("9999,9999,9999,1,new,77", "FOREIGN KEY"),
];

#[test]
fn late_constraint_error_leaves_existing_table_unchanged() {
    for (sep, ext) in [(',', "csv"), ('\t', "tsv")] {
        let db_path = temp_path("late", "sqdb");
        let src = temp_path("late", ext);
        let opts = CsvOptions {
            delimiter: sep as u8,
            ..CsvOptions::default()
        };
        let mut db = constrained_db(&db_path);
        let before = dst_state(&mut db);
        for (last, want) in LATE_ERRORS {
            write(&src, &late_record(sep, last));
            let err = import_csv(&mut db, &src, "dst", &opts).unwrap_err();
            assert!(err.to_string().contains(want), "{} for {}", err, last);
            assert!(!db.in_transaction());
            assert_eq!(dst_state(&mut db), before, "{} {}", ext, last);
            drop(db);
            db = open_small_pages(&db_path);
            assert_eq!(dst_state(&mut db), before, "{} {} after reopen", ext, last);
        }

        // The corrected file loads once, and generated keys continue after it.
        write(&src, &late_record(sep, "9999,9999,9999,1,new,2"));
        assert_eq!(import_csv(&mut db, &src, "dst", &opts).unwrap().rows, 4097);
        drop(db);
        let mut db = open_small_pages(&db_path);
        assert_eq!(db.count_rows("dst").unwrap(), 1010 + 4097);
        assert_eq!(query(&mut db, "SELECT id FROM dst WHERE name = 'new';").len(), 4097);
        db.execute("INSERT INTO dst (name) VALUES ('gen');").unwrap();
        let id = query(&mut db, "SELECT id FROM dst WHERE name = 'gen';");
        assert!(id[0][0].exact_eq(&Value::Integer(10_000)));
        drop(db);
        cleanup(&db_path);
        let _ = std::fs::remove_file(&src);
    }
}

#[test]
fn failed_import_inside_transaction_keeps_earlier_writes() {
    let db_path = temp_path("late_tx", "sqdb");
    let csv = temp_path("late_tx", "csv");
    let opts = CsvOptions::default();
    let mut db = constrained_db(&db_path);
    let base = dst_state(&mut db);
    let bad = late_record(',', LATE_ERRORS[0].0);
    let good = late_record(',', "9999,9999,9999,1,new,2");

    for begin in ["BEGIN;", "SAVEPOINT user_sp;"] {
        db.execute(begin).unwrap();
        db.execute("INSERT INTO dst VALUES (2000, -2000, -2000, 0, 'mine', 1);")
            .unwrap();
        let mine = dst_state(&mut db);
        write(&csv, &bad);
        import_csv(&mut db, &csv, "dst", &opts).unwrap_err();
        assert!(db.in_transaction());
        assert_eq!(dst_state(&mut db), mine);
        write(&csv, &good);
        import_csv(&mut db, &csv, "dst", &opts).unwrap();
        assert_eq!(db.count_rows("dst").unwrap(), 1011 + 4097);
        db.execute("ROLLBACK;").unwrap();
        assert_eq!(dst_state(&mut db), base);
    }

    // Commit after a failed import keeps only the caller's row, also in the WAL.
    db.execute("BEGIN; INSERT INTO dst VALUES (2000, -2000, -2000, 0, 'mine', 1);")
        .unwrap();
    write(&csv, &bad);
    import_csv(&mut db, &csv, "dst", &opts).unwrap_err();
    db.execute("COMMIT;").unwrap();
    let committed = dst_state(&mut db);
    assert_eq!(committed.0.len(), 1011);
    drop(db);
    let mut db = open_small_pages(&db_path);
    assert_eq!(dst_state(&mut db), committed);
    drop(db);
    cleanup(&db_path);
    let _ = std::fs::remove_file(&csv);
}

#[test]
fn cli_import_bin_error_leaves_existing_table_unchanged() {
    use std::io::Write;
    let db_path = temp_path("bin_late", "sqdb");
    let mut db = Database::open(&db_path).unwrap();
    db.execute("CREATE TABLE b (id INTEGER PRIMARY KEY); INSERT INTO b VALUES (-1);")
        .unwrap();
    drop(db);

    // Stream one full chunk (65,536 rows) and then a duplicate key.
    for table in ["b", "fresh"] {
        let mut stream = Vec::new();
        stream.extend((table.len() as u32).to_le_bytes());
        stream.extend(table.as_bytes());
        stream.extend(1u32.to_le_bytes());
        stream.extend(2u32.to_le_bytes());
        stream.extend(b"id");
        stream.extend([ColumnType::Integer as u8, 1]);
        stream.extend(65_537u64.to_le_bytes());
        for i in (0..65_536i64).chain([0]) {
            stream.push(1);
            stream.extend(i.to_le_bytes());
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_squishdb"))
            .arg("import-bin")
            .arg(&db_path)
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&stream).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("UNIQUE"));
    }
    let mut db = Database::open(&db_path).unwrap();
    assert_rows_eq(&query(&mut db, "SELECT id FROM b;"), &[vec![Value::Integer(-1)]]);
    assert!(db.table_schema("fresh").is_none());
    drop(db);
    cleanup(&db_path);
}

/// The next batch of a stream is read while the one before it is stored. The first bad row still
/// decides the message, a failed load leaves nothing, and it ends although more input may come.
#[test]
fn import_reports_the_first_bad_row_of_a_stream() {
    use std::io::{Read, Write};
    use std::process::Stdio;
    const BATCH: usize = 65_536;
    let db_path = temp_path("import_first_error", "sqdb");
    let mut db = Database::open(&db_path).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT); INSERT INTO t VALUES (-1, 'old');
         CREATE TABLE u (id INTEGER, s TEXT); INSERT INTO u VALUES (-1, 'old');")
        .unwrap();
    drop(db);

    #[derive(Clone, Copy)]
    enum Bad {
        /// Table `u` has no key and is loaded as columns. There it is a value of another type.
        DuplicateKey,
        Utf8,
        Tag,
    }
    use Bad::*;
    // Rows that are bad, the message, and whether the stream says that it has more rows.
    let cases: [(&[(usize, Bad)], &str, bool); 11] = [
        (&[(BATCH - 1, DuplicateKey), (BATCH + 5, Tag)], "UNIQUE", true),
        (&[(100, DuplicateKey)], "UNIQUE", true),
        (&[(BATCH + 100, DuplicateKey)], "UNIQUE", true),
        (&[(BATCH + 5, DuplicateKey), (2 * BATCH, Utf8)], "UNIQUE", true),
        (&[(2 * BATCH + 9, DuplicateKey)], "UNIQUE", false),
        // The third batch waits, on macOS in the memory of the first one, when the second one fails.
        (&[(BATCH + 100, DuplicateKey)], "UNIQUE", false),
        (&[(2 * BATCH + 3, Utf8)], "Invalid UTF-8", true),
        (&[(BATCH + 5, Utf8), (BATCH + 9, Tag)], "Invalid UTF-8", true),
        (&[(BATCH + 5, Tag), (BATCH + 6, DuplicateKey)], "Unknown stream tag", true),
        (&[(10, Tag)], "Unknown stream tag", true),
        (&[], "failed to fill whole buffer", true),
    ];
    for (table, (bad, message, more)) in cases.iter().map(|c| ("t", *c)).chain(cases.iter().map(|c| ("u", *c))) {
        let message = if table == "u" { message.replace("UNIQUE", "Type mismatch") } else { message.into() };
        let rows = 2 * BATCH + 10;
        let mut stream = Vec::new();
        stream.extend(1u32.to_le_bytes());
        stream.extend(table.as_bytes());
        stream.extend(2u32.to_le_bytes());
        for (name, col_type) in [("id", ColumnType::Integer), ("s", ColumnType::Text)] {
            stream.extend((name.len() as u32).to_le_bytes());
            stream.extend(name.as_bytes());
            stream.extend([col_type as u8, 0]);
        }
        stream.extend((if more { 3 * BATCH } else { rows } as u64).to_le_bytes());
        for i in 0..rows {
            let bad = bad.iter().find(|(row, _)| *row == i).map(|(_, bad)| *bad);
            let duplicate = matches!(bad, Some(DuplicateKey));
            let id = if duplicate { -1 } else { i as i64 };
            stream.push(if duplicate && table == "u" { 2 } else { 1 });
            stream.extend(id.to_le_bytes());
            stream.push(if matches!(bad, Some(Tag)) { 9 } else { 3 });
            stream.extend(1u32.to_le_bytes());
            stream.push(if matches!(bad, Some(Utf8)) { 0xff } else { b'x' });
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_squishdb"))
            .arg("import-bin")
            .arg(&db_path)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        // The import may end before it has read everything.
        let _ = stdin.write_all(&stream);
        // With a bad row the input stays open, and the import must not wait for the rest.
        let open = (!bad.is_empty()).then_some(stdin);
        let start = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if start.elapsed().as_secs() > 30 {
                child.kill().unwrap();
                panic!("the import with '{message}' did not end");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        drop(open);
        let mut stderr = String::new();
        child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
        assert!(!status.success());
        assert!(stderr.contains(&message), "'{message}' expected: {stderr}");
        let mut db = Database::open(&db_path).unwrap();
        assert_rows_eq(
            &query(&mut db, &format!("SELECT id, s FROM {table};")),
            &[vec![Value::Integer(-1), Value::Text("old".into())]],
        );
    }
    cleanup(&db_path);
}

const KILL_ROWS: i64 = 20_000;

/// Not a real test: `killed_import_recovers_old_or_new_state` runs this in a child process.
/// Each step k adds `KILL_ROWS` rows with batch = k to `log` and creates table `n{k}`.
#[test]
fn import_kill_child_entry() {
    let Ok(db_path) = std::env::var("SQUISHDB_IMPORT_CHILD") else {
        return;
    };
    let csv = PathBuf::from(std::env::var("SQUISHDB_IMPORT_CSV").unwrap());
    let mut db = open_small_pages(Path::new(&db_path));
    for k in db.count_rows("log").unwrap() as i64 / KILL_ROWS.. {
        let mut body = String::from("batch,v\n");
        for i in 0..KILL_ROWS {
            body.push_str(&format!("{},{}\n", k, i));
        }
        write(&csv, &body);
        if db.table_schema(&format!("n{}", k)).is_none() {
            import_csv(&mut db, &csv, &format!("n{}", k), &CsvOptions::default()).unwrap();
        }
        import_csv(&mut db, &csv, "log", &CsvOptions::default()).unwrap();
    }
}

#[test]
fn killed_import_recovers_old_or_new_state() {
    if std::env::var("SQUISHDB_IMPORT_CHILD").is_ok() {
        return;
    }
    let db_path = temp_path("kill", "sqdb");
    let csv = temp_path("kill", "csv");
    let mut db = open_small_pages(&db_path);
    db.execute("CREATE TABLE log (batch INTEGER, v INTEGER); CREATE INDEX ix_b ON log (batch);")
        .unwrap();
    drop(db);

    for round in 0..15u64 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "import_kill_child_entry", "--test-threads=1"])
            .env("SQUISHDB_IMPORT_CHILD", &db_path)
            .env("SQUISHDB_IMPORT_CSV", &csv)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(40 + round * 53 % 400));
        assert!(child.try_wait().unwrap().is_none(), "child stopped on its own");
        child.kill().unwrap();
        child.wait().unwrap();

        let mut db = open_small_pages(&db_path);
        let n = db.count_rows("log").unwrap() as i64;
        assert_eq!(n % KILL_ROWS, 0, "round {}: partial import", round);
        let want: Vec<Vec<Value>> = (0..n / KILL_ROWS)
            .map(|k| {
                let sum = KILL_ROWS * (KILL_ROWS - 1) / 2;
                vec![Value::Integer(k), Value::Integer(KILL_ROWS), Value::Integer(sum)]
            })
            .collect();
        let got = query(
            &mut db,
            "SELECT batch, COUNT(*), SUM(v) FROM log GROUP BY batch ORDER BY batch;",
        );
        assert_rows_eq(&got, &want);
        for t in db.table_names().iter().filter(|t| *t != "log") {
            assert_eq!(db.count_rows(t).unwrap() as i64, KILL_ROWS, "round {}: {}", round, t);
        }
    }
    cleanup(&db_path);
    let _ = std::fs::remove_file(&csv);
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

    /// Batches for `dst` with 1,000 rows each. The last row of the last batch has `last_code`.
    fn dst_batches(n: i64, last_code: i64) -> Vec<RecordBatch> {
        (0..n)
            .map(|b| {
                let ids: Vec<i64> = (0..1000).map(|i| 5000 + b * 1000 + i).collect();
                let mut codes = ids.clone();
                if b == n - 1 {
                    codes[999] = last_code;
                }
                RecordBatch::try_new(
                    Arc::new(Schema::new(vec![
                        Field::new("id", DataType::Int64, true),
                        Field::new("code", DataType::Int64, true),
                        Field::new("name", DataType::Utf8, true),
                    ])),
                    vec![
                        Arc::new(Int64Array::from(ids)),
                        Arc::new(Int64Array::from(codes)),
                        Arc::new(StringArray::from(vec!["new"; 1000])),
                    ],
                )
                .unwrap()
            })
            .collect()
    }

    /// Each import must fail, in and out of a transaction, and change nothing.
    fn check_rejected(tag: &str, import: impl Fn(&mut Database, &str) -> Result<(), Error>) {
        let db_path = temp_path(tag, "sqdb");
        let mut db = constrained_db(&db_path);
        let before = dst_state(&mut db);
        import(&mut db, "dst").unwrap_err();
        assert_eq!(dst_state(&mut db), before);

        db.execute("BEGIN; INSERT INTO parent VALUES (3);").unwrap();
        import(&mut db, "dst").unwrap_err();
        assert_eq!(dst_state(&mut db), before);
        db.execute("COMMIT;").unwrap();
        drop(db);
        let mut db = open_small_pages(&db_path);
        assert_eq!(dst_state(&mut db), before);
        assert_eq!(db.count_rows("parent").unwrap(), 3);
        drop(db);
        cleanup(&db_path);
    }

    /// Damaged files must not create a table either.
    fn check_damaged(tag: &str, import: impl Fn(&mut Database, &str) -> Result<(), Error>) {
        check_rejected(tag, &import);
        let db_path = temp_path(tag, "sqdb");
        let mut db = open_small_pages(&db_path);
        import(&mut db, "fresh").unwrap_err();
        assert!(db.table_schema("fresh").is_none());
        db.execute("BEGIN; CREATE TABLE mine (x INTEGER);").unwrap();
        import(&mut db, "fresh").unwrap_err();
        db.execute("COMMIT;").unwrap();
        drop(db);
        let db = open_small_pages(&db_path);
        assert_eq!(db.table_names(), vec!["mine".to_string()]);
        drop(db);
        cleanup(&db_path);
    }

    #[test]
    fn failed_arrow_import_changes_nothing() {
        let file = temp_path("ipc_late", "arrow");
        let import = |db: &mut Database, t: &str| import_arrow(db, &file, t, &[]).map(|_| ());

        // The last of five batches repeats a key from the first.
        let write_stream = |batches: &[RecordBatch]| {
            let f = std::fs::File::create(&file).unwrap();
            let mut w =
                arrow_ipc::writer::StreamWriter::try_new(f, &batches[0].schema()).unwrap();
            for b in batches {
                w.write(b).unwrap();
            }
            w.finish().unwrap();
        };
        write_stream(&dst_batches(5, 5000));
        check_rejected("ipc_late_dup", import);

        // The stream ends inside its last batch.
        write_stream(&dst_batches(5, 99_999));
        let len = std::fs::metadata(&file).unwrap().len();
        let f = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        f.set_len(len - 5000).unwrap();
        drop(f);
        check_damaged("ipc_late_cut", import);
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
        fn failed_parquet_import_changes_nothing() {
            let file = temp_path("pq_late", "parquet");
            let import = |db: &mut Database, t: &str| import_parquet(db, &file, t, &[]).map(|_| ());
            let write_groups = |batches: &[RecordBatch]| {
                let f = std::fs::File::create(&file).unwrap();
                let mut w = ArrowWriter::try_new(f, batches[0].schema(), None).unwrap();
                for b in batches {
                    w.write(b).unwrap();
                    w.flush().unwrap(); // one row group per batch
                }
                w.close().unwrap()
            };
            // More than one 8,192-row read batch, with the duplicate in the last one.
            write_groups(&dst_batches(17, 5000));
            check_rejected("pq_late_dup", import);

            // A damaged page in the last row group fails after the first batches loaded.
            let meta = write_groups(&dst_batches(17, 99_999));
            let bytes = std::fs::read(&file).unwrap();
            let (start, len) = meta.row_group(16).column(0).byte_range();
            let mut damaged = bytes.clone();
            damaged[start as usize..(start + len) as usize].fill(0xFF);
            std::fs::write(&file, &damaged).unwrap();
            check_damaged("pq_late_page", import);

            std::fs::write(&file, &bytes[..bytes.len() / 2]).unwrap();
            check_damaged("pq_late_cut", import);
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
