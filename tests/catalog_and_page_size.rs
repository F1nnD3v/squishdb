use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use squishdb::index::BloomFilter;
use squishdb::pax::{CompressionProfile, DEFAULT_PAGE_ROWS};
use squishdb::storage::StorageFile;
use squishdb::types::{ColumnDef, ColumnType, Error, Value};
use squishdb::{Database, DbOptions, QueryResult};

fn temp_db(name: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "squishdb_issue3_{}_{}.sqdb",
        name,
        std::process::id()
    ));
    cleanup(&p);
    p
}

fn cleanup(p: &PathBuf) {
    let _ = std::fs::remove_file(p);
    let _ = std::fs::remove_file(format!("{}-wal", p.display()));
    let _ = std::fs::remove_file(format!("{}.lock", p.display()));
    let _ = std::fs::remove_file(format!("{}.vacuum", p.display()));
}

fn flights_schema() -> Vec<ColumnDef> {
    let mk = |name: &str, col_type: ColumnType, not_null: bool| ColumnDef {
        name: name.to_string(),
        col_type,
        primary_key: false,
        not_null,
        unique: false,
        default_value: None,
    };
    vec![
        mk("year", ColumnType::Integer, true),
        mk("month", ColumnType::Integer, true),
        mk("day", ColumnType::Integer, true),
        mk("dep_time", ColumnType::Integer, false),
        mk("sched_dep_time", ColumnType::Integer, true),
        mk("dep_delay", ColumnType::Real, false),
        mk("arr_time", ColumnType::Integer, false),
        mk("sched_arr_time", ColumnType::Integer, true),
        mk("arr_delay", ColumnType::Real, false),
        mk("carrier", ColumnType::Text, true),
        mk("flight", ColumnType::Integer, true),
        mk("tailnum", ColumnType::Text, false),
        mk("origin", ColumnType::Text, true),
        mk("dest", ColumnType::Text, true),
        mk("air_time", ColumnType::Real, false),
        mk("distance", ColumnType::Real, true),
        mk("hour", ColumnType::Integer, true),
        mk("minute", ColumnType::Integer, true),
        mk("time_hour", ColumnType::Text, true),
    ]
}

fn build_flights_rows(n: usize) -> Vec<Vec<Value>> {
    let carriers = [
        "UA", "B6", "EV", "DL", "AA", "MQ", "US", "9E", "WN", "VX", "FL", "AS", "F9", "YV", "HA",
        "OO",
    ];
    let origins = ["EWR", "JFK", "LGA"];
    let dests: Vec<String> = (0..105).map(|i| format!("A{:02}", i)).collect();
    let mut rows = Vec::with_capacity(n);
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next_u64 = || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        state
    };

    for i in 0..n {
        let month = ((i * 12) / n).min(11) as i64 + 1;
        let day = ((i / 100) % 28) as i64 + 1;
        let hour = ((i % 19) + 5) as i64;
        let minute = (next_u64() % 60) as i64;
        let sched_dep = hour * 100 + minute;
        let cancelled = (next_u64() % 40) == 0;
        let dep_time = if cancelled {
            Value::Null
        } else {
            let m = ((hour * 60 + minute + (next_u64() % 45) as i64) % 1440).max(1);
            Value::Integer((m / 60) * 100 + (m % 60))
        };
        let dep_delay = if cancelled {
            Value::Null
        } else {
            Value::Real(((next_u64() % 80) as i64 - 10) as f64)
        };
        let sched_arr = (((hour + 2) % 24) * 100 + minute).max(1);
        let arr_time = if cancelled {
            Value::Null
        } else {
            Value::Integer((((hour + 2) % 24) * 100 + (next_u64() % 60) as i64).max(1))
        };
        let arr_delay = if cancelled {
            Value::Null
        } else {
            Value::Real(((next_u64() % 90) as i64 - 15) as f64)
        };
        let carrier = carriers[(next_u64() as usize) % carriers.len()].to_string();
        let flight = (next_u64() % 5000) as i64 + 1;
        // Mix of ~2,500 regular tailnums plus a rare tailnum inside ["N10000", "N12499"] on page 0
        // so zone maps cannot prune pages 1..2 and Bloom filters must prune them.
        let tailnum = if i == 500 || i == 1500 {
            Value::Text("N11234Z".to_string())
        } else if (next_u64() % 100) == 0 {
            Value::Null
        } else {
            Value::Text(format!("N{:05}", 10000 + (next_u64() % 2500)))
        };
        let origin = origins[(next_u64() as usize) % origins.len()].to_string();
        let dest = dests[(next_u64() as usize) % dests.len()].clone();
        let air_time = if cancelled {
            Value::Null
        } else {
            Value::Real((40 + (next_u64() % 300)) as f64)
        };
        let distance = (200 + ((next_u64() % 200) * 12)) as f64;
        let time_hour = format!("2013-{:02}-{:02} {:02}:00:00", month, day, hour);

        rows.push(vec![
            Value::Integer(2013),
            Value::Integer(month),
            Value::Integer(day),
            dep_time,
            Value::Integer(sched_dep),
            dep_delay,
            arr_time,
            Value::Integer(sched_arr),
            arr_delay,
            Value::Text(carrier),
            Value::Integer(flight),
            tailnum,
            Value::Text(origin),
            Value::Text(dest),
            air_time,
            Value::Real(distance),
            Value::Integer(hour),
            Value::Integer(minute),
            Value::Text(time_hour),
        ]);
    }
    rows
}

#[test]
fn test_bloom_filter_eligibility_sizing_and_zero_false_negatives() {
    // 1. Dense integer domain (0..500, 100% fill) must be skipped.
    let dense_ints: Vec<Value> = (0..500i64).map(Value::Integer).collect();
    assert!(
        BloomFilter::build_for_column(&dense_ints).is_none(),
        "Dense integer range should skip Bloom filter"
    );

    // 2. HHMM-like dense integers (1..2400 with ~1200 distinct values -> 50% fill) must be skipped.
    let mut hhmm = Vec::with_capacity(4096);
    for i in 0..4096i64 {
        let h = (i * 7) % 24;
        let m = (i * 13) % 60;
        hhmm.push(Value::Integer(h * 100 + m + 1));
    }
    assert!(
        BloomFilter::build_for_column(&hhmm).is_none(),
        "Dense HHMM integer domain should skip Bloom filter"
    );

    // 3. Heavily repeated low-cardinality text (16 distinct over 1,024 rows) must be skipped.
    let low_card: Vec<Value> = (0..1024)
        .map(|i| Value::Text(format!("C{:02}", i % 16)))
        .collect();
    assert!(
        BloomFilter::build_for_column(&low_card).is_none(),
        "Low-cardinality heavily repeated text should skip Bloom filter"
    );

    // 4. Long text (> 64 bytes, JSON payload) must be skipped.
    let long_json: Vec<Value> = (0..256)
        .map(|i| {
            Value::Text(format!(
                "{{\"req_id\":\"req-{:08x}\",\"user_id\":{},\"endpoint\":\"/api/v2/orders/create\",\"ok\":true}}",
                i, i * 17
            ))
        })
        .collect();
    assert!(
        BloomFilter::build_for_column(&long_json).is_none(),
        "Long text payloads > 64 bytes should skip Bloom filter"
    );

    // 5. Sparse integer keys (span >> 8 * uniq) keep Bloom filter with zero false negatives.
    let sparse_ints: Vec<Value> = (0..256i64)
        .map(|i| {
            let h = ((i as u64).wrapping_mul(2654435761) % 10_000_000) as i64;
            Value::Integer(h)
        })
        .collect();
    let bf_int = BloomFilter::build_for_column(&sparse_ints)
        .expect("Sparse integer keys should build Bloom filter");
    for v in &sparse_ints {
        assert!(bf_int.might_contain(v), "Zero false negatives violated for {:?}", v);
    }
    let mut false_positives = 0usize;
    for probe in 20_000_000..20_001_000i64 {
        if bf_int.might_contain(&Value::Integer(probe)) {
            false_positives += 1;
        }
    }
    assert!(
        false_positives < 150,
        "Expected < 15% false positive rate on sparse ints, got {}/1000",
        false_positives
    );

    // 6. Extreme i64::MIN..=i64::MAX bounds must not overflow.
    let mut extreme_ints: Vec<Value> = (0..30i64).map(|i| Value::Integer(i * 1000)).collect();
    extreme_ints.push(Value::Integer(i64::MIN));
    extreme_ints.push(Value::Integer(i64::MAX));
    let bf_ext = BloomFilter::build_for_column(&extreme_ints)
        .expect("Extreme i64 bounds should build Bloom filter without overflow");
    assert!(bf_ext.might_contain(&Value::Integer(i64::MIN)));
    assert!(bf_ext.might_contain(&Value::Integer(i64::MAX)));

    // 7. Budgeted medium/high-cardinality text obeys byte budget with zero false negatives.
    let tailnums: Vec<Value> = (0..3000)
        .map(|i| Value::Text(format!("N{:05}", 10000 + i)))
        .collect();
    let refs: Vec<&Value> = tailnums.iter().collect();
    let bf_budgeted = BloomFilter::build_for_column_refs_budgeted(&refs, Some(1500))
        .expect("3,000 distinct strings with 1,500-byte budget (4 bpk) should build Bloom filter");
    assert!(
        bf_budgeted.bits.len() <= 1500,
        "Bloom filter {} B exceeded 1500 B budget",
        bf_budgeted.bits.len()
    );
    for v in &tailnums {
        assert!(
            bf_budgeted.might_contain(v),
            "Zero false negatives violated for {:?}",
            v
        );
    }
    let mut text_fp = 0usize;
    for i in 0..1000 {
        if bf_budgeted.might_contain(&Value::Text(format!("UNSEEN_{:05}", i))) {
            text_fp += 1;
        }
    }
    assert!(
        text_fp < 250,
        "Expected < 25% false positive rate at 4 bpk, got {}/1000",
        text_fp
    );

    // 8. Budget too tight for >= 2 bits/key (3,000 keys with 512-byte budget = 1.36 bpk) skips Bloom.
    assert!(
        BloomFilter::build_for_column_refs_budgeted(&refs, Some(512)).is_none(),
        "Budget below 2 bits/key should skip Bloom filter"
    );
}

#[test]
fn test_bounded_catalog_overhead_on_wide_multipage_table() {
    let schema = flights_schema();

    // Case A: explicit 4,096-row pages (8 pages = 32,768 rows)
    let path_4k = temp_db("wide_4k");
    {
        let mut opts = DbOptions::default();
        opts.page_rows = 4096;
        let mut db = Database::open_with_options(&path_4k, opts).unwrap();
        db.create_table("flights", schema.clone()).unwrap();
        db.bulk_insert("flights", build_flights_rows(32_768))
            .unwrap();
        db.checkpoint().unwrap();

        let stats = db.stats().unwrap();
        assert_eq!(stats.tables[0].page_count, 8);
        let bytes_per_page = stats.catalog_stored_bytes as f64 / stats.tables[0].page_count as f64;
        assert!(
            bytes_per_page < 1200.0,
            "Expected compact catalog < 1,200 B/page at 4,096 rows/page, got {:.1} B/page (total {} B)",
            bytes_per_page,
            stats.catalog_stored_bytes
        );
        assert!(
            (stats.catalog_stored_bytes as f64) / (stats.db_file_bytes as f64) < 0.02,
            "Catalog should be < 2% of DB file, got {} / {} bytes",
            stats.catalog_stored_bytes,
            stats.db_file_bytes
        );
    }
    cleanup(&path_4k);

    // Case B: default 16,384-row pages (3 pages = 40,000 rows) + Bloom filter pruning check
    let path_16k = temp_db("wide_16k");
    {
        assert_eq!(DEFAULT_PAGE_ROWS, 16_384);
        let mut db = Database::open(&path_16k).unwrap();
        db.create_table("flights", schema).unwrap();
        db.bulk_insert("flights", build_flights_rows(40_000))
            .unwrap();
        db.checkpoint().unwrap();

        let stats = db.stats().unwrap();
        assert_eq!(stats.tables[0].page_count, 3);
        let bytes_per_page = stats.catalog_stored_bytes as f64 / stats.tables[0].page_count as f64;
        assert!(
            bytes_per_page < 2000.0,
            "Expected compact catalog < 2,000 B/page at 16,384 rows/page, got {:.1} B/page (total {} B)",
            bytes_per_page,
            stats.catalog_stored_bytes
        );
        assert!(
            (stats.catalog_stored_bytes as f64) / (stats.db_file_bytes as f64) < 0.015,
            "Catalog should be < 1.5% of DB file, got {} / {} bytes",
            stats.catalog_stored_bytes,
            stats.db_file_bytes
        );

        // Rare tailnum 'N11234Z' sits inside every page's [min, max] zone map but exists only on page 0:
        // Bloom filter must prune the other pages and return the exact count of 2!
        let exp = db
            .execute("EXPLAIN SELECT COUNT(*) FROM flights WHERE tailnum = 'N11234Z';")
            .unwrap();
        let plan = match &exp[0] {
            QueryResult::Message(m) => m.clone(),
            other => panic!("Unexpected EXPLAIN result: {:?}", other),
        };
        assert!(
            plan.contains("bloom=") && !plan.contains("bloom=0"),
            "Expected Bloom filter pruning on tailnum equality, got:\n{}",
            plan
        );

        let res = db
            .execute("SELECT COUNT(*) FROM flights WHERE tailnum = 'N11234Z';")
            .unwrap();
        match &res[0] {
            QueryResult::Rows { rows, .. } => assert!(rows[0][0].exact_eq(&Value::Integer(2))),
            other => panic!("Unexpected COUNT result: {:?}", other),
        }
    }
    cleanup(&path_16k);
}

#[test]
fn test_catalog_roundtrip_checkpoint_vacuum_and_corruption_safety() {
    let path = temp_db("cat_roundtrip");
    let schema = flights_schema();
    let rows = build_flights_rows(40_000);

    // 1. Write 40,000 rows, CHECKPOINT (generation 2), then write 500 more and CHECKPOINT (generation 3)
    //    so both A and B superblocks hold valid committed catalogs.
    {
        let mut db = Database::open(&path).unwrap();
        db.create_table("flights", schema).unwrap();
        db.bulk_insert("flights", rows[..39_500].to_vec()).unwrap();
        db.checkpoint().unwrap();

        db.bulk_insert("flights", rows[39_500..].to_vec()).unwrap();
        db.checkpoint().unwrap();
    }

    // 2. Reopen and verify exact row count and VACUUM round-trip.
    {
        let mut db = Database::open(&path).unwrap();
        assert_eq!(db.count_rows("flights").unwrap(), 40_000);
        db.vacuum().unwrap();
    }
    {
        let mut db = Database::open(&path).unwrap();
        assert_eq!(db.count_rows("flights").unwrap(), 40_000);
        // Perform a second checkpoint so both A/B superblocks point to two distinct catalog blocks.
        db.execute("DELETE FROM flights WHERE rowid = 1;").unwrap();
        db.checkpoint().unwrap();
        assert_eq!(db.count_rows("flights").unwrap(), 39_999);
    }

    // 3. Corrupt ONLY the newest catalog block -> A/B superblock failover must recover previous valid generation!
    let (latest_off, prev_off) = {
        let mut f = OpenOptions::new().read(true).open(&path).unwrap();
        let mut a = [0u8; 512];
        let mut b = [0u8; 512];
        f.read_exact(&mut a).unwrap();
        f.read_exact(&mut b).unwrap();
        let sba = squishdb::storage::Superblock::deserialize(&a).unwrap();
        let sbb = squishdb::storage::Superblock::deserialize(&b).unwrap();
        if sba.generation > sbb.generation {
            (sba.catalog_offset, sbb.catalog_offset)
        } else {
            (sbb.catalog_offset, sba.catalog_offset)
        }
    };
    assert_ne!(latest_off, prev_off);

    {
        let mut f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(latest_off)).unwrap();
        let mut byte = [0u8; 1];
        f.read_exact(&mut byte).unwrap();
        byte[0] ^= 0xFF;
        f.seek(SeekFrom::Start(latest_off)).unwrap();
        f.write_all(&byte).unwrap();
        f.sync_data().unwrap();
    }
    {
        // Failover recovers prior generation (40,000 rows before DELETE).
        let db = Database::open_readonly(&path).unwrap();
        assert_eq!(db.count_rows("flights").unwrap(), 40_000);
    }

    // 4. Corrupt the fallback catalog block too -> open MUST fail with Corruption (CRC32 mismatch).
    {
        let mut f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(prev_off)).unwrap();
        let mut byte = [0u8; 1];
        f.read_exact(&mut byte).unwrap();
        byte[0] ^= 0xFF;
        f.seek(SeekFrom::Start(prev_off)).unwrap();
        f.write_all(&byte).unwrap();
        f.sync_data().unwrap();
    }
    match StorageFile::open_readonly(&path) {
        Err(Error::Corruption(msg)) => {
            assert!(
                msg.contains("CRC32"),
                "Expected CRC32 corruption error, got: {}",
                msg
            );
        }
        Ok(_) => panic!("Expected Corruption error when both catalog payloads are corrupted"),
        Err(other) => panic!("Expected Corruption error, got {:?}", other),
    }

    cleanup(&path);
}

#[test]
fn test_default_16k_page_updates_deletes_zonemap_and_vectorized_scans() {
    let path = temp_db("page16k_ops");
    let schema = flights_schema();

    {
        let mut db = Database::open(&path).unwrap();
        db.create_table("flights", schema).unwrap();
        db.bulk_insert("flights", build_flights_rows(40_000))
            .unwrap();
        db.checkpoint().unwrap();

        let stats = db.stats().unwrap();
        assert_eq!(stats.tables[0].page_count, 3);

        // 1. Zone map pruning on monotonic month column (month = 11 only in page 2).
        let exp = db
            .execute("EXPLAIN SELECT COUNT(*) FROM flights WHERE month = 11;")
            .unwrap();
        let plan = match &exp[0] {
            QueryResult::Message(m) => m.clone(),
            _ => panic!("Expected plan"),
        };
        assert!(
            plan.contains("zonemap=2") && plan.contains("scanned=1"),
            "Expected zone map pruning to skip 2 of 3 pages, got:\n{}",
            plan
        );

        // 2. Vectorized GROUP BY across multiple 16,384-row pages matches row-scan oracle.
        let vec_res = db
            .execute(
                "SELECT origin, COUNT(*), SUM(distance)
                 FROM flights
                 GROUP BY origin
                 ORDER BY origin ASC;",
            )
            .unwrap();
        let ref_res = db
            .execute(
                "SELECT origin, COUNT(*), SUM(distance)
                 FROM flights
                 WHERE year + 0 = 2013
                 GROUP BY origin
                 ORDER BY origin ASC;",
            )
            .unwrap();
        let rows_of = |res: &[QueryResult]| match &res[0] {
            QueryResult::Rows { rows, .. } => rows.clone(),
            _ => panic!("Expected rows"),
        };
        let vrows = rows_of(&vec_res);
        let rrows = rows_of(&ref_res);
        assert_eq!(vrows.len(), rrows.len());
        for (vr, rr) in vrows.iter().zip(rrows.iter()) {
            assert_eq!(vr.len(), rr.len());
            for (a, b) in vr.iter().zip(rr.iter()) {
                assert!(a.exact_eq(b), "Row mismatch: {:?} vs {:?}", a, b);
            }
        }

        // 3. Point UPDATE and point DELETE spanning across page boundaries (rowids 1, 16384, 16385, 40000).
        let upd = db
            .execute(
                "UPDATE flights SET dep_delay = 123.5 WHERE rowid = 16384 OR rowid = 16385;",
            )
            .unwrap();
        match upd[0] {
            QueryResult::Affected(n) => assert_eq!(n, 2),
            _ => panic!("Expected Affected(2)"),
        }

        let del = db
            .execute("DELETE FROM flights WHERE rowid = 1 OR rowid = 40000;")
            .unwrap();
        match del[0] {
            QueryResult::Affected(n) => assert_eq!(n, 2),
            _ => panic!("Expected Affected(2)"),
        }
    }

    // 4. Reopen (WAL replay), verify updates and deletes survived, then CHECKPOINT and VACUUM.
    {
        let mut db = Database::open(&path).unwrap();
        assert_eq!(db.count_rows("flights").unwrap(), 39_998);
        let chk = db
            .execute("SELECT COUNT(*) FROM flights WHERE dep_delay = 123.5;")
            .unwrap();
        match &chk[0] {
            QueryResult::Rows { rows, .. } => assert!(rows[0][0].exact_eq(&Value::Integer(2))),
            _ => panic!("Expected COUNT=2"),
        }
        db.checkpoint().unwrap();
        db.vacuum().unwrap();
    }

    // 5. Final reopen after VACUUM: verify exact count, updated rows, and intact catalog.
    {
        let mut db = Database::open(&path).unwrap();
        assert_eq!(db.count_rows("flights").unwrap(), 39_998);
        let chk = db
            .execute("SELECT COUNT(*) FROM flights WHERE dep_delay = 123.5;")
            .unwrap();
        match &chk[0] {
            QueryResult::Rows { rows, .. } => assert!(rows[0][0].exact_eq(&Value::Integer(2))),
            _ => panic!("Expected COUNT=2"),
        }
    }

    // 6. Fast profile catalog round-trip check (Deflate catalog path).
    let path_fast = temp_db("page16k_fast");
    {
        let mut opts = DbOptions::default();
        opts.compression = CompressionProfile::Fast;
        let mut db = Database::open_with_options(&path_fast, opts).unwrap();
        db.create_table("flights", flights_schema()).unwrap();
        db.bulk_insert("flights", build_flights_rows(20_000))
            .unwrap();
        db.checkpoint().unwrap();
    }
    {
        let db = Database::open_readonly(&path_fast).unwrap();
        assert_eq!(db.count_rows("flights").unwrap(), 20_000);
    }

    cleanup(&path);
    cleanup(&path_fast);
}
