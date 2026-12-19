use std::fs::File;
use std::path::{Path, PathBuf};

use squishdb::storage::{read_pax_batch_from_file, StorageFile};
use squishdb::types::Value;
use squishdb::vector::ColumnVector;
use squishdb::{Database, DbOptions, QueryResult};

fn temp_db(name: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "squishdb_cast_gb_{}_{}.sqdb",
        name,
        std::process::id()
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

fn rows_of(results: &[QueryResult]) -> &[Vec<Value>] {
    for r in results.iter().rev() {
        if let QueryResult::Rows { rows, .. } = r {
            return rows;
        }
    }
    panic!("No QueryResult::Rows in {:?}", results);
}

fn explain_text(results: &[QueryResult]) -> String {
    for r in results {
        if let QueryResult::Message(s) = r {
            return s.clone();
        }
    }
    panic!("No EXPLAIN message in {:?}", results);
}

fn assert_val_eq(actual: &Value, expected: &Value, ctx: &str) {
    match (actual, expected) {
        (Value::Real(a), Value::Real(b)) if a.is_nan() && b.is_nan() => {}
        (Value::Real(a), Value::Real(b)) if a.is_infinite() && b.is_infinite() => {
            assert_eq!(
                a.is_sign_positive(),
                b.is_sign_positive(),
                "{}: actual={:?} expected={:?}",
                ctx,
                actual,
                expected
            );
        }
        (Value::Real(a), Value::Real(b)) => {
            let diff = (a - b).abs();
            assert!(
                diff <= 1e-9 * a.abs().max(b.abs()).max(1.0),
                "{}: actual={:?} expected={:?} (diff={})",
                ctx,
                actual,
                expected,
                diff
            );
        }
        _ => assert!(
            actual.exact_eq(expected),
            "{}: actual={:?} expected={:?}",
            ctx,
            actual,
            expected
        ),
    }
}

// ============================================================================
// Part 1: CAST(expr AS INTEGER | REAL | TEXT | BLOB)
// ============================================================================

#[test]
fn test_cast_null_and_primitives_all_target_types() {
    let path = temp_db("cast_primitives");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute(
            "CREATE TABLE vals (
                id INTEGER PRIMARY KEY,
                i INTEGER,
                r REAL,
                t TEXT,
                b BLOB
            )",
        )
        .unwrap();

        db.insert_batch(
            "vals",
            vec![
                vec![
                    Value::Integer(1),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ],
                vec![
                    Value::Integer(2),
                    Value::Integer(42),
                    Value::Real(3.9),
                    Value::Text("42".into()),
                    Value::Blob(b"42".to_vec()),
                ],
                vec![
                    Value::Integer(3),
                    Value::Integer(-17),
                    Value::Real(-3.9),
                    Value::Text(" -17abc".into()),
                    Value::Blob(b" -3.5e1tail".to_vec()),
                ],
                vec![
                    Value::Integer(4),
                    Value::Integer(0),
                    Value::Real(-0.0),
                    Value::Text("+5".into()),
                    Value::Blob(vec![b'4', b'2', 0xff]),
                ],
                vec![
                    Value::Integer(5),
                    Value::Integer(i64::MAX),
                    Value::Real(f64::NAN),
                    Value::Text("3.14xyz".into()),
                    Value::Blob(vec![0xff, b'4', b'2']),
                ],
                vec![
                    Value::Integer(6),
                    Value::Integer(i64::MIN),
                    Value::Real(f64::INFINITY),
                    Value::Text("1e3".into()),
                    Value::Blob(b"".to_vec()),
                ],
                vec![
                    Value::Integer(7),
                    Value::Integer(7),
                    Value::Real(f64::NEG_INFINITY),
                    Value::Text(".5".into()),
                    Value::Blob(b"   +99".to_vec()),
                ],
                vec![
                    Value::Integer(8),
                    Value::Integer(8),
                    Value::Real(1e30),
                    Value::Text("99999999999999999999999".into()),
                    Value::Blob(b"99999999999999999999999".to_vec()),
                ],
                vec![
                    Value::Integer(9),
                    Value::Integer(9),
                    Value::Real(-1e30),
                    Value::Text("-99999999999999999999999".into()),
                    Value::Blob(b"-99999999999999999999999".to_vec()),
                ],
                vec![
                    Value::Integer(10),
                    Value::Integer(10),
                    Value::Real(3.0),
                    Value::Text("abc".into()),
                    Value::Blob(b"abc".to_vec()),
                ],
                vec![
                    Value::Integer(11),
                    Value::Integer(11),
                    Value::Real(0.0),
                    Value::Text("".into()),
                    Value::Blob(b"12exyz".to_vec()),
                ],
                vec![
                    Value::Integer(12),
                    Value::Integer(12),
                    Value::Real(3.14),
                    Value::Text("   ".into()),
                    Value::Blob(b"1e400".to_vec()),
                ],
            ],
        )
        .unwrap();

        // NULL -> NULL for all 4 types
        let res = db
            .execute(
                "SELECT CAST(i AS INTEGER), CAST(i AS REAL), CAST(i AS TEXT), CAST(i AS BLOB),
                        CAST(r AS INT), CAST(t AS FLOAT), CAST(b AS DOUBLE)
                 FROM vals WHERE id = 1",
            )
            .unwrap();
        let row = &rows_of(&res)[0];
        for (idx, v) in row.iter().enumerate() {
            assert!(v.is_null(), "col {} should be NULL, got {:?}", idx, v);
        }

        // AS INTEGER from Integer, Real, Text, Blob
        let res = db
            .execute(
                "SELECT id, CAST(i AS INTEGER), CAST(r AS INTEGER), CAST(t AS INTEGER), CAST(b AS INTEGER)
                 FROM vals WHERE id >= 2 ORDER BY id",
            )
            .unwrap();
        let rows = rows_of(&res);
        let expected_int: Vec<(i64, i64, i64, i64, i64)> = vec![
            (2, 42, 3, 42, 42),
            (3, -17, -3, -17, -3),
            (4, 0, 0, 5, 42),
            (5, i64::MAX, 0, 3, 0),
            (6, i64::MIN, i64::MAX, 1, 0),
            (7, 7, i64::MIN, 0, 99),
            (8, 8, i64::MAX, i64::MAX, i64::MAX),
            (9, 9, i64::MIN, i64::MIN, i64::MIN),
            (10, 10, 3, 0, 0),
            (11, 11, 0, 0, 12),
            (12, 12, 3, 0, 1),
        ];
        assert_eq!(rows.len(), expected_int.len());
        for (row, (id, ei, er, et, eb)) in rows.iter().zip(expected_int) {
            assert_eq!(row[0].exact_eq(&Value::Integer(id)), true);
            assert_val_eq(&row[1], &Value::Integer(ei), &format!("id={} i->int", id));
            assert_val_eq(&row[2], &Value::Integer(er), &format!("id={} r->int", id));
            assert_val_eq(&row[3], &Value::Integer(et), &format!("id={} t->int", id));
            assert_val_eq(&row[4], &Value::Integer(eb), &format!("id={} b->int", id));
        }

        // AS REAL from Integer, Real, Text, Blob
        let res = db
            .execute(
                "SELECT id, CAST(i AS REAL), CAST(r AS REAL), CAST(t AS REAL), CAST(b AS REAL)
                 FROM vals WHERE id >= 2 ORDER BY id",
            )
            .unwrap();
        let rows = rows_of(&res);
        let expected_real: Vec<(i64, f64, f64, f64, f64)> = vec![
            (2, 42.0, 3.9, 42.0, 42.0),
            (3, -17.0, -3.9, -17.0, -35.0),
            (4, 0.0, -0.0, 5.0, 42.0),
            (5, i64::MAX as f64, f64::NAN, 3.14, 0.0),
            (6, i64::MIN as f64, f64::INFINITY, 1000.0, 0.0),
            (7, 7.0, f64::NEG_INFINITY, 0.5, 99.0),
            (8, 8.0, 1e30, 1e23, 1e23),
            (9, 9.0, -1e30, -1e23, -1e23),
            (10, 10.0, 3.0, 0.0, 0.0),
            (11, 11.0, 0.0, 0.0, 12.0),
            (12, 12.0, 3.14, 0.0, f64::INFINITY),
        ];
        for (row, (id, ei, er, et, eb)) in rows.iter().zip(expected_real) {
            assert_val_eq(&row[1], &Value::Real(ei), &format!("id={} i->real", id));
            assert_val_eq(&row[2], &Value::Real(er), &format!("id={} r->real", id));
            assert_val_eq(&row[3], &Value::Real(et), &format!("id={} t->real", id));
            assert_val_eq(&row[4], &Value::Real(eb), &format!("id={} b->real", id));
        }

        // AS TEXT & AS BLOB formatting
        let res = db
            .execute(
                "SELECT id, CAST(i AS TEXT), CAST(r AS TEXT), CAST(t AS TEXT), CAST(b AS TEXT),
                        CAST(i AS BLOB), CAST(r AS BLOB), CAST(t AS BLOB), CAST(b AS BLOB)
                 FROM vals WHERE id IN (2, 4, 5, 6, 7, 10, 12) ORDER BY id",
            )
            .unwrap();
        let rows = rows_of(&res);
        // id=2: i=42, r=3.9, t="42", b=b"42"
        assert_val_eq(&rows[0][1], &Value::Text("42".into()), "id=2 i->text");
        assert_val_eq(&rows[0][2], &Value::Text("3.9".into()), "id=2 r->text");
        assert_val_eq(&rows[0][3], &Value::Text("42".into()), "id=2 t->text");
        assert_val_eq(&rows[0][4], &Value::Text("42".into()), "id=2 b->text");
        assert_val_eq(&rows[0][5], &Value::Blob(b"42".to_vec()), "id=2 i->blob");
        assert_val_eq(&rows[0][6], &Value::Blob(b"3.9".to_vec()), "id=2 r->blob");
        assert_val_eq(&rows[0][7], &Value::Blob(b"42".to_vec()), "id=2 t->blob");
        assert_val_eq(&rows[0][8], &Value::Blob(b"42".to_vec()), "id=2 b->blob");

        // id=4: r=-0.0 -> "0.0", b=b"42\xff" -> lossy UTF-8 "42\u{FFFD}"
        assert_val_eq(&rows[1][2], &Value::Text("0.0".into()), "id=4 -0.0->text");
        assert_val_eq(
            &rows[1][4],
            &Value::Text("42\u{FFFD}".into()),
            "id=4 lossy blob->text",
        );
        assert_val_eq(
            &rows[1][8],
            &Value::Blob(vec![b'4', b'2', 0xff]),
            "id=4 blob->blob",
        );

        // id=5: r=NaN -> "NaN"
        assert_val_eq(&rows[2][2], &Value::Text("NaN".into()), "id=5 NaN->text");
        // id=6: r=+Inf -> "Inf"
        assert_val_eq(&rows[3][2], &Value::Text("Inf".into()), "id=6 +Inf->text");
        // id=7: r=-Inf -> "-Inf"
        assert_val_eq(&rows[4][2], &Value::Text("-Inf".into()), "id=7 -Inf->text");
        // id=10: r=3.0 -> "3.0" (and blob b"3.0")
        assert_val_eq(&rows[5][2], &Value::Text("3.0".into()), "id=10 3.0->text");
        assert_val_eq(
            &rows[5][6],
            &Value::Blob(b"3.0".to_vec()),
            "id=10 3.0->blob",
        );
        // id=12: r=3.14 -> "3.14"
        assert_val_eq(&rows[6][2], &Value::Text("3.14".into()), "id=12 3.14->text");
    }
    cleanup(&path);
}

#[test]
fn test_cast_int64_boundaries_and_text_edge_cases() {
    let path = temp_db("cast_boundaries");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT)")
            .unwrap();
        db.insert_batch(
            "t",
            vec![
                vec![Value::Integer(1), Value::Text("9223372036854775807".into())],
                vec![Value::Integer(2), Value::Text("9223372036854775808".into())],
                vec![Value::Integer(3), Value::Text("-9223372036854775808".into())],
                vec![Value::Integer(4), Value::Text("-9223372036854775809".into())],
                vec![
                    Value::Integer(5),
                    Value::Text("0000000000000000000000000042".into()),
                ],
                vec![Value::Integer(6), Value::Text("-0".into())],
                vec![Value::Integer(7), Value::Text("+".into())],
                vec![Value::Integer(8), Value::Text("-".into())],
                vec![Value::Integer(9), Value::Text(".".into())],
                vec![Value::Integer(10), Value::Text(" -1e400".into())],
                vec![Value::Integer(11), Value::Text("\t\n +2.5e-1rest".into())],
            ],
        )
        .unwrap();

        let res = db
            .execute("SELECT id, CAST(s AS INTEGER), CAST(s AS REAL) FROM t ORDER BY id")
            .unwrap();
        let rows = rows_of(&res);
        assert_val_eq(&rows[0][1], &Value::Integer(i64::MAX), "i64::MAX");
        assert_val_eq(&rows[1][1], &Value::Integer(i64::MAX), "i64::MAX+1 sat");
        assert_val_eq(&rows[2][1], &Value::Integer(i64::MIN), "i64::MIN");
        assert_val_eq(&rows[3][1], &Value::Integer(i64::MIN), "i64::MIN-1 sat");
        assert_val_eq(&rows[4][1], &Value::Integer(42), "leading zeros");
        assert_val_eq(&rows[5][1], &Value::Integer(0), "-0");
        assert_val_eq(&rows[6][1], &Value::Integer(0), "+");
        assert_val_eq(&rows[7][1], &Value::Integer(0), "-");
        assert_val_eq(&rows[8][1], &Value::Integer(0), ".");
        assert_val_eq(&rows[8][2], &Value::Real(0.0), ". as real");
        assert_val_eq(&rows[9][1], &Value::Integer(-1), "-1e400 as int");
        assert_val_eq(
            &rows[9][2],
            &Value::Real(f64::NEG_INFINITY),
            "-1e400 as real",
        );
        assert_val_eq(&rows[10][1], &Value::Integer(2), "ws +2.5e-1 as int");
        assert_val_eq(&rows[10][2], &Value::Real(0.25), "ws +2.5e-1 as real");
    }
    cleanup(&path);
}

#[test]
fn test_cast_in_clauses_check_reopen_rename_and_drop_column() {
    let path = temp_db("cast_ddl_clauses");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute(
            "CREATE TABLE items (
                id INTEGER PRIMARY KEY,
                raw_qty TEXT CHECK (CAST(raw_qty AS INTEGER) > 0),
                price TEXT
            )",
        )
        .unwrap();

        // Valid inserts pass CHECK
        db.execute(
            "INSERT INTO items VALUES (1, '10', '2.50'), (2, '20', '1.25'), (3, '10abc', '3.00'), (4, '5', '4.00')",
        )
        .unwrap();

        // Violating CHECK fails
        let err = db.execute("INSERT INTO items VALUES (5, '0', '1.00')");
        assert!(err.is_err(), "CAST('0' AS INTEGER) > 0 must fail CHECK");
        let err = db.execute("INSERT INTO items VALUES (6, 'not_a_number', '1.00')");
        assert!(
            err.is_err(),
            "CAST('not_a_number' AS INTEGER) == 0 must fail CHECK"
        );

        // SELECT, WHERE, GROUP BY, ORDER BY, aggregate + CAST
        let res = db
            .execute(
                "SELECT CAST(raw_qty AS INTEGER) AS qty, COUNT(*) AS cnt, CAST(SUM(CAST(price AS REAL)) AS TEXT) AS total_txt
                 FROM items
                 WHERE CAST(price AS REAL) >= 1.25
                 GROUP BY CAST(raw_qty AS INTEGER)
                 ORDER BY CAST(raw_qty AS INTEGER) DESC",
            )
            .unwrap();
        let rows = rows_of(&res);
        assert_eq!(rows.len(), 3);
        assert_val_eq(&rows[0][0], &Value::Integer(20), "group 20");
        assert_val_eq(&rows[0][1], &Value::Integer(1), "cnt 20");
        assert_val_eq(&rows[0][2], &Value::Text("1.25".into()), "sum 20");

        assert_val_eq(&rows[1][0], &Value::Integer(10), "group 10");
        assert_val_eq(&rows[1][1], &Value::Integer(2), "cnt 10");
        assert_val_eq(&rows[1][2], &Value::Text("5.5".into()), "sum 10");

        assert_val_eq(&rows[2][0], &Value::Integer(5), "group 5");
        assert_val_eq(&rows[2][1], &Value::Integer(1), "cnt 5");
        assert_val_eq(&rows[2][2], &Value::Text("4.0".into()), "sum 5");

        let err = db
            .execute("SELECT raw_qty AS q, price AS q FROM items GROUP BY CAST(q AS INTEGER)")
            .unwrap_err();
        assert!(err.to_string().contains("Ambiguous column alias 'q'"), "{err}");

        // DROP COLUMN referenced in CHECK(CAST(...)) must be rejected
        let drop_err = db.execute("ALTER TABLE items DROP COLUMN raw_qty");
        assert!(
            drop_err.is_err(),
            "DROP COLUMN must reject column used inside CHECK(CAST(...))"
        );

        // RENAME COLUMN rewrites CHECK(CAST(...))
        db.execute("ALTER TABLE items RENAME COLUMN raw_qty TO qty_str")
            .unwrap();

        // Still enforced immediately after rename
        assert!(db
            .execute("INSERT INTO items VALUES (7, '-3', '1.00')")
            .is_err());
        db.execute("INSERT INTO items VALUES (7, '15', '2.00')")
            .unwrap();
        db.checkpoint().unwrap();
    }

    // Reopen from disk and confirm CHECK(CAST(qty_str AS INTEGER) > 0) round-tripped cleanly
    {
        let mut db = Database::open(&path).unwrap();
        assert!(db
            .execute("INSERT INTO items VALUES (8, '0', '1.00')")
            .is_err());
        db.execute("INSERT INTO items VALUES (8, '30', '1.00')")
            .unwrap();
        let res = db
            .execute("SELECT CAST(qty_str AS INTEGER) FROM items WHERE id = 8")
            .unwrap();
        assert_val_eq(&rows_of(&res)[0][0], &Value::Integer(30), "reopen cast");

        // DROP COLUMN on renamed column still rejected because CHECK references it
        assert!(db.execute("ALTER TABLE items DROP COLUMN qty_str").is_err());

        // Column literally named `cast` still parses as a column identifier
        db.execute("CREATE TABLE kw_test (id INTEGER PRIMARY KEY, cast TEXT)")
            .unwrap();
        db.execute("INSERT INTO kw_test VALUES (1, '99')").unwrap();
        let res = db
            .execute("SELECT cast, CAST(cast AS INTEGER) FROM kw_test")
            .unwrap();
        let r = &rows_of(&res)[0];
        assert_val_eq(&r[0], &Value::Text("99".into()), "col named cast");
        assert_val_eq(&r[1], &Value::Integer(99), "CAST(cast AS INTEGER)");

        // CAST inside JOIN + WHERE + UPDATE
        db.execute(
            "CREATE TABLE j_left (id INTEGER PRIMARY KEY, code TEXT);
             CREATE TABLE j_right (id INTEGER PRIMARY KEY, num INTEGER, label TEXT);
             INSERT INTO j_left VALUES (1, '10'), (2, '20'), (3, '30');
             INSERT INTO j_right VALUES (1, 10, 'ten'), (2, 20, 'twenty');",
        )
        .unwrap();
        let jres = db
            .execute(
                "SELECT j_left.id, j_right.label
                 FROM j_left
                 LEFT JOIN j_right ON CAST(j_left.code AS INTEGER) = j_right.num
                 WHERE CAST(j_left.code AS INTEGER) >= 10
                 ORDER BY j_left.id",
            )
            .unwrap();
        let jrows = rows_of(&jres);
        assert_eq!(jrows.len(), 3);
        assert_val_eq(&jrows[0][1], &Value::Text("ten".into()), "join row 0");
        assert_val_eq(&jrows[1][1], &Value::Text("twenty".into()), "join row 1");
        assert!(jrows[2][1].is_null(), "left join unmatched row 2");

        db.execute("UPDATE j_left SET code = CAST(CAST(code AS INTEGER) + 5 AS TEXT) WHERE id = 1")
            .unwrap();
        let ures = db.execute("SELECT code FROM j_left WHERE id = 1").unwrap();
        assert_val_eq(&rows_of(&ures)[0][0], &Value::Text("15".into()), "update cast");
    }
    cleanup(&path);
}

// ============================================================================
// Part 2: High-Cardinality Vectorized GROUP BY on DictText and Raw Text
// ============================================================================

fn compare_row_sets(vec_rows: &[Vec<Value>], ref_rows: &[Vec<Value>], label: &str) {
    assert_eq!(
        vec_rows.len(),
        ref_rows.len(),
        "{}: row count mismatch (vec={} vs ref={})",
        label,
        vec_rows.len(),
        ref_rows.len()
    );
    for (i, (vr, rr)) in vec_rows.iter().zip(ref_rows.iter()).enumerate() {
        assert_eq!(vr.len(), rr.len(), "{} row {}: col len mismatch", label, i);
        for (c, (vv, rv)) in vr.iter().zip(rr.iter()).enumerate() {
            assert_val_eq(vv, rv, &format!("{} row={} col={}", label, i, c));
        }
    }
}

#[test]
fn test_high_cardinality_text_groupby_dict_and_raw_matches_fallback() {
    let path = temp_db("high_card_text_groupby");
    {
        // The text encodings depend on the fraction of distinct keys per page.
        let opts = DbOptions {
            page_rows: 4096,
            parallel_workers: 2,
            ..Default::default()
        };
        let mut db = Database::open_with_options(&path, opts).unwrap();
        db.execute(
            "CREATE TABLE flights (
                id INTEGER PRIMARY KEY,
                dict_key TEXT,
                raw_key TEXT,
                delay REAL,
                dist INTEGER,
                tag TEXT
            )",
        )
        .unwrap();

        // 28,672 rows = 7 full 4096-row PAX pages (>= 4 pages triggers parallel multi-worker scan!)
        // + 50 unflushed hot-buffer rows after checkpoint!
        // dict_key: 5,200 distinct values (~2,600 unique per page < 3072 -> DictText on every page!)
        // raw_key:  15,000 distinct values (~3,600 unique per page > 3072 -> RawSplit Text!)
        // Both include NULL keys and empty string "" keys!
        let mut rng: u64 = 0xfeed_face_cafe_beef;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let dict_vocab: Vec<String> = (0..5200)
            .map(|i| {
                if i == 0 {
                    String::new() // empty string key
                } else {
                    format!("N{:04}X", i)
                }
            })
            .collect();
        let raw_vocab: Vec<String> = (0..15000)
            .map(|i| {
                if i == 0 {
                    String::new() // empty string key
                } else {
                    format!("RAW_{:05}", i)
                }
            })
            .collect();

        let total_flushed = 28_672usize; // 7 pages of 4096
        let mut inserted = 0usize;
        while inserted < total_flushed {
            let n = (total_flushed - inserted).min(4096);
            let mut batch = Vec::with_capacity(n);
            for j in 0..n {
                let id = (inserted + j + 1) as i64;
                let r1 = next_u64();
                let r2 = next_u64();
                // Restrict dict_key within each page to a sliding window of 2,200 keys across 5,200 total
                // so EVERY page uses DictionaryFrontCoded (DictText) while total cardinality > 5,000!
                let page_base = ((inserted / 4096) * 500) % 5200;
                let dict_key = if (r1 % 97) == 0 {
                    Value::Null
                } else if (r1 % 199) == 0 {
                    Value::Text(String::new())
                } else {
                    let idx = (page_base + ((r1 >> 8) as usize % 2200)) % dict_vocab.len();
                    Value::Text(dict_vocab[idx].clone())
                };
                // Uniformly pick from 15,000 keys so every 4096-row page has ~3,570 unique -> RawSplit Text!
                let raw_key = if (r2 % 89) == 0 {
                    Value::Null
                } else if (r2 % 211) == 0 {
                    Value::Text(String::new())
                } else {
                    let idx = ((r2 >> 8) as usize) % raw_vocab.len();
                    Value::Text(raw_vocab[idx].clone())
                };
                let delay = if (r1 % 31) == 0 {
                    Value::Null
                } else {
                    Value::Real(((r1 >> 20) % 400) as f64 - 50.0)
                };
                let dist = if (r2 % 53) == 0 {
                    Value::Null
                } else {
                    Value::Integer(100 + ((r2 >> 20) % 2500) as i64)
                };
                let tag = if (r1 % 23) == 0 {
                    Value::Null
                } else {
                    Value::Text(format!("T{}", (r1 >> 40) % 64))
                };
                batch.push(vec![
                    Value::Integer(id),
                    dict_key,
                    raw_key,
                    delay,
                    dist,
                    tag,
                ]);
            }
            db.insert_batch("flights", batch).unwrap();
            inserted += n;
        }
        db.checkpoint().unwrap();

        // Confirm on-disk encoding actually uses DictText for dict_key and RawSplit Text for raw_key
        {
            let (_sf, catalog) = StorageFile::open(&path).unwrap();
            let tbl = catalog
                .tables
                .iter()
                .find(|t| t.schema.name == "flights")
                .unwrap();
            assert_eq!(tbl.pages.len(), 7);
            let mut f = File::open(&path).unwrap();
            let needed = vec![false, true, true, false, false, false];
            let batch0 =
                read_pax_batch_from_file(&mut f, &tbl.schema, &tbl.pages[0], &needed, false)
                    .unwrap();
            assert!(
                matches!(batch0.columns[1], Some(ColumnVector::DictText { .. })),
                "dict_key page 0 should be DictText"
            );
            assert!(
                matches!(batch0.columns[2], Some(ColumnVector::Text { .. })),
                "raw_key page 0 should be RawSplit Text"
            );
        }

        // Delete a handful of rows across pages to exercise deleted_slots handling
        db.execute("DELETE FROM flights WHERE id = 10 OR id = 5000 OR id = 12345 OR id = 25000")
            .unwrap();

        // Also insert 50 hot-buffer rows (not checkpointed) including NULL, "", new keys, existing keys
        let mut hot = Vec::new();
        for j in 0..50usize {
            let id = (total_flushed + j + 1) as i64;
            let dk = match j % 5 {
                0 => Value::Null,
                1 => Value::Text(String::new()),
                2 => Value::Text(dict_vocab[1].clone()),
                _ => Value::Text(format!("HOT_D_{}", j)),
            };
            let rk = match j % 5 {
                0 => Value::Null,
                1 => Value::Text(String::new()),
                2 => Value::Text(raw_vocab[1].clone()),
                _ => Value::Text(format!("HOT_R_{}", j)),
            };
            hot.push(vec![
                Value::Integer(id),
                dk,
                rk,
                Value::Real(j as f64),
                Value::Integer(1500 + j as i64),
                Value::Text(format!("H{}", j)),
            ]);
        }
        db.insert_batch("flights", hot).unwrap();

        // Confirm EXPLAIN uses VECTORIZED COLUMNAR SCAN + PARALLEL
        for col in ["dict_key", "raw_key"] {
            let plan = explain_text(
                &db.execute(&format!(
                    "EXPLAIN SELECT {c}, COUNT(*), SUM(dist), AVG(delay), MIN(delay), MAX(delay)
                     FROM flights GROUP BY {c}",
                    c = col
                ))
                .unwrap(),
            );
            assert!(
                plan.contains("VECTORIZED COLUMNAR SCAN"),
                "{} plan missing VECTORIZED COLUMNAR SCAN: {}",
                col,
                plan
            );
            assert!(
                plan.contains("PARALLEL"),
                "{} plan missing PARALLEL: {}",
                col,
                plan
            );
        }

        // Verify both DictText and RawSplit Text columns against the non-vectorized fallback path
        // (GROUP BY CAST(col AS TEXT) forces the general row-wise fallback while producing identical keys).
        for (label, col) in [("DictText", "dict_key"), ("RawText", "raw_key")] {
            // 1. Unfiltered multi-aggregate (COUNT*, COUNT(col), SUM(int), SUM(real), AVG, MIN/MAX int/real/text)
            let vec_sql = format!(
                "SELECT {c}, COUNT(*), COUNT(delay), SUM(dist), SUM(delay), AVG(delay),
                        MIN(dist), MAX(dist), MIN(delay), MAX(delay), MIN(tag), MAX(tag)
                 FROM flights
                 GROUP BY {c}
                 ORDER BY {c}",
                c = col
            );
            let ref_sql = format!(
                "SELECT CAST({c} AS TEXT) AS k, COUNT(*), COUNT(delay), SUM(dist), SUM(delay), AVG(delay),
                        MIN(dist), MAX(dist), MIN(delay), MAX(delay), MIN(tag), MAX(tag)
                 FROM flights
                 GROUP BY CAST({c} AS TEXT)
                 ORDER BY k",
                c = col
            );
            let vec_res = db.execute(&vec_sql).unwrap();
            let ref_res = db.execute(&ref_sql).unwrap();
            let vec_rows = rows_of(&vec_res);
            let ref_rows = rows_of(&ref_res);
            assert!(
                vec_rows.len() > 5000,
                "{}: expected >5000 distinct groups, got {}",
                label,
                vec_rows.len()
            );
            // Verify NULL group and empty string "" group are both present and distinct
            assert!(vec_rows.iter().any(|r| r[0].is_null()), "{}: missing NULL group", label);
            assert!(
                vec_rows.iter().any(|r| r[0].exact_eq(&Value::Text(String::new()))),
                "{}: missing empty string group",
                label
            );
            compare_row_sets(vec_rows, ref_rows, &format!("{} unfiltered", label));

            // Match FIRST and LAST across text encodings, worker shards and buffered rows.
            let timed = format!(
                "SELECT {col}, FIRST(tag, dist), LAST(tag, dist)
                 FROM flights WHERE tag BETWEEN 'T1' AND 'T8'
                 GROUP BY {col} ORDER BY {col}"
            );
            let reference = timed.replace(
                &format!("GROUP BY {col}"),
                &format!("GROUP BY CAST({col} AS TEXT)"),
            );
            let plan = explain_text(&db.execute(&format!("EXPLAIN {timed}")).unwrap());
            assert!(plan.contains("VECTORIZED COLUMNAR SCAN"), "{plan}");
            let actual = db.execute(&timed).unwrap();
            let expected = db.execute(&reference).unwrap();
            compare_row_sets(rows_of(&actual), rows_of(&expected), label);

            // 2. Filtered vectorized GROUP BY
            let filt_vec_sql = format!(
                "SELECT {c}, COUNT(*), SUM(dist), AVG(delay), MIN(delay), MAX(delay)
                 FROM flights
                 WHERE dist > 1200
                 GROUP BY {c}
                 ORDER BY {c}",
                c = col
            );
            let filt_ref_sql = format!(
                "SELECT CAST({c} AS TEXT) AS k, COUNT(*), SUM(dist), AVG(delay), MIN(delay), MAX(delay)
                 FROM flights
                 WHERE dist > 1200
                 GROUP BY CAST({c} AS TEXT)
                 ORDER BY k",
                c = col
            );
            let filt_plan = explain_text(&db.execute(&format!("EXPLAIN {}", filt_vec_sql)).unwrap());
            assert!(
                filt_plan.contains("VECTORIZED COLUMNAR SCAN"),
                "{} filtered plan: {}",
                label,
                filt_plan
            );
            let fvec = db.execute(&filt_vec_sql).unwrap();
            let fref = db.execute(&filt_ref_sql).unwrap();
            compare_row_sets(
                rows_of(&fvec),
                rows_of(&fref),
                &format!("{} filtered", label),
            );
        }
    }
    cleanup(&path);
}

#[test]
fn test_vectorized_text_groupby_nan_and_neg_zero_minmax() {
    let path = temp_db("groupby_nan_negzero");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE m (id INTEGER PRIMARY KEY, k TEXT, v REAL)")
            .unwrap();
        db.insert_batch(
            "m",
            vec![
                vec![Value::Integer(1), Value::Text("a".into()), Value::Real(f64::NAN)],
                vec![Value::Integer(2), Value::Text("a".into()), Value::Real(2.5)],
                vec![Value::Integer(3), Value::Text("a".into()), Value::Real(-1.0)],
                vec![Value::Integer(4), Value::Text("b".into()), Value::Real(-0.0)],
                vec![Value::Integer(5), Value::Text("b".into()), Value::Real(0.0)],
                vec![Value::Integer(6), Value::Text("c".into()), Value::Real(f64::NAN)],
                vec![Value::Integer(7), Value::Null, Value::Real(f64::NAN)],
                vec![Value::Integer(8), Value::Null, Value::Real(1.0)],
            ],
        )
        .unwrap();
        db.checkpoint().unwrap();

        let vec_res = db
            .execute("SELECT k, MIN(v), MAX(v), COUNT(*) FROM m GROUP BY k ORDER BY k")
            .unwrap();
        let ref_res = db
            .execute(
                "SELECT CAST(k AS TEXT) AS gk, MIN(v), MAX(v), COUNT(*)
                 FROM m GROUP BY CAST(k AS TEXT) ORDER BY gk",
            )
            .unwrap();
        compare_row_sets(rows_of(&vec_res), rows_of(&ref_res), "nan_negzero");
    }
    cleanup(&path);
}
