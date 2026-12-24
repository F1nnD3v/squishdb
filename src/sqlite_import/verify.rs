//! `squishdb migrate --verify`: migrates into a temporary file, reopens it, compares every row and
//! index entry with a second read of the SQLite source, and only then replaces the destination.

use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher};
use std::time::{Duration, Instant};

use super::*;
use crate::lock::{atomic_replace_file, OsFileLock};
use crate::storage::TableEntry;

/// What a verified migration proved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// Every row, table schema, and index matches, and nothing was left out.
    Verified,
    /// Every row matches, but `VerifiedMigration::skipped` lists what the import does not support.
    VerifiedWithSkippedObjects,
    /// The migrated file differs from the source. The destination was not replaced.
    Mismatch,
}

impl VerifyOutcome {
    /// Exit code of `squishdb migrate --verify`. Code 1 means that an error stopped the run.
    pub fn exit_code(self) -> i32 {
        match self {
            VerifyOutcome::Verified => 0,
            VerifyOutcome::Mismatch => 2,
            VerifyOutcome::VerifiedWithSkippedObjects => 3,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TableVerification {
    pub name: String,
    pub source_rows: u64,
    pub destination_rows: u64,
    /// Values stored with another type that still convert back to the source value.
    pub converted_values: u64,
    /// Differences by column or index. They never contain row values.
    pub problems: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct VerifiedMigration {
    pub migration: MigrationReport,
    pub wal_bytes: u64,
    pub tables: Vec<TableVerification>,
    /// SQLite objects and column properties that the destination does not have.
    pub skipped: Vec<String>,
    /// Time spent on verification, without the migration itself.
    pub verify_time: Duration,
}

impl VerifiedMigration {
    pub fn outcome(&self) -> VerifyOutcome {
        if self.tables.iter().any(|t| !t.problems.is_empty()) {
            VerifyOutcome::Mismatch
        } else if !self.skipped.is_empty() {
            VerifyOutcome::VerifiedWithSkippedObjects
        } else {
            VerifyOutcome::Verified
        }
    }
}

impl fmt::Display for VerifiedMigration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for t in &self.tables {
            let status = if t.problems.is_empty() { "verified" } else { "MISMATCH" };
            write!(
                f,
                "  {}: {}, {} source rows, {} destination rows",
                t.name, status, t.source_rows, t.destination_rows
            )?;
            if t.converted_values > 0 {
                write!(f, ", {} values changed type", t.converted_values)?;
            }
            writeln!(f)?;
            for p in &t.problems {
                writeln!(f, "    {}", p)?;
            }
        }
        for s in &self.skipped {
            writeln!(f, "  not migrated: {}", s)?;
        }
        writeln!(
            f,
            "Source {} bytes, source WAL {} bytes, destination {} bytes, verification {:.2}s",
            self.migration.sqlite_bytes,
            self.wal_bytes,
            self.migration.sqdb_bytes,
            self.verify_time.as_secs_f64()
        )?;
        match self.outcome() {
            VerifyOutcome::Verified => write!(f, "Verified: every row and index entry matches"),
            VerifyOutcome::VerifiedWithSkippedObjects => write!(
                f,
                "Verified with exceptions: every row and index entry matches, but {} source objects or properties were not migrated",
                self.skipped.len()
            ),
            VerifyOutcome::Mismatch => {
                write!(f, "Verification failed: the destination was not written")
            }
        }
    }
}

/// Migrates like [`migrate_sqlite`](super::migrate_sqlite), then reopens the result and compares
/// it with the source. The destination is replaced only if every row, schema, and index matches.
///
/// Check [`VerifiedMigration::outcome`]: a mismatch is an `Ok` report, not an `Err`. An `Err` means
/// that no comparison finished, for example because the source changed during the run. In both
/// cases the source and any previous destination keep their contents.
pub fn migrate_sqlite_verified<P1: AsRef<Path>, P2: AsRef<Path>>(
    sqlite_path: P1,
    sqdb_path: P2,
    migrate_opts: MigrateOptions,
) -> Result<VerifiedMigration> {
    run(sqlite_path.as_ref(), sqdb_path.as_ref(), &migrate_opts, |_| Ok(()))
}

/// `after_write` runs on the closed temporary file before verification. Tests use it to interfere.
fn run(
    src: &Path,
    dst: &Path,
    opts: &MigrateOptions,
    after_write: impl FnOnce(&Path) -> Result<()>,
) -> Result<VerifiedMigration> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        check_distinct_paths(&with_suffix(src, suffix), dst)?;
    }
    let started = Instant::now();
    let hashes = RowHasher::default();
    let before = SourceFingerprint::read(src, &hashes)?;
    // Held until the destination is replaced, so no other handle can write to the old file.
    let dst_lock = OsFileLock::try_acquire(dst, true)?;
    let tmp = with_suffix(dst, ".verify_tmp");

    let mut migrate_time = Duration::ZERO;
    let result = (|| {
        let compared = (|| {
            let t0 = Instant::now();
            let mut reader = SqliteReader::open(src)?;
            let source = read_source_schema(&mut reader)?;
            let migration = write_sqdb(&mut reader, &source, &tmp, opts, before.db_bytes)?;
            migrate_time = t0.elapsed();
            after_write(&tmp)?;

            let mut reader = SqliteReader::open(src)?;
            reader.strict_text = true;
            let (tables, skipped) = compare(&mut reader, &source, opts, &tmp, &hashes)?;
            Ok::<_, Error>((migration, tables, skipped))
        })();
        // Checked before any error is returned, because a changing source also causes read errors.
        if SourceFingerprint::read(src, &hashes)? != before {
            return Err(Error::Busy(format!(
                "'{}' or its -wal file changed during the migration. {}",
                src.display(),
                STABLE_COPY_HINT
            )));
        }
        let (migration, tables, skipped) = compared?;
        let report = VerifiedMigration {
            migration,
            wal_bytes: before.wal_bytes,
            tables,
            skipped,
            verify_time: started.elapsed().saturating_sub(migrate_time),
        };
        if report.outcome() != VerifyOutcome::Mismatch {
            publish(&tmp, dst)?;
        }
        Ok(report)
    })();
    remove_sqdb_files(&tmp);
    if !dst.exists() {
        let _ = std::fs::remove_file(OsFileLock::lock_path_for(dst));
    }
    drop(dst_lock);
    result
}

/// Replaces `dst` with the checkpointed file `tmp`. The log files of the old destination move aside
/// first, because the new file must not replay them, and move back if the replacement fails.
fn publish(tmp: &Path, dst: &Path) -> Result<()> {
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let result = (|| {
        for suffix in ["-wal", "-mvcc.log", "-mvcc.meta"] {
            let (from, to) = (with_suffix(dst, suffix), with_suffix(dst, &format!("{suffix}.old")));
            if from.exists() {
                std::fs::rename(&from, &to)?;
                moved.push((from, to));
            }
        }
        atomic_replace_file(tmp, dst)
    })();
    for (from, to) in &moved {
        if result.is_ok() {
            let _ = std::fs::remove_file(to);
        } else {
            let _ = std::fs::rename(to, from);
        }
    }
    Ok(result?)
}

// ============================================================================
// Source snapshot
// ============================================================================

const STABLE_COPY_HINT: &str = "Stop the writers, or migrate a copy made with \
    `sqlite3 source.sqlite \".backup copy.sqlite\"`";

/// Hash and size of the SQLite file and its WAL. The run is valid only if both reads agree.
#[derive(PartialEq)]
struct SourceFingerprint {
    db_bytes: u64,
    wal_bytes: u64,
    hash: u128,
}

impl SourceFingerprint {
    fn read(src: &Path, hashes: &RowHasher) -> Result<Self> {
        // A rollback journal with a valid header means that the main file may hold half a commit.
        let mut magic = [0u8; 8];
        let journal = File::open(with_suffix(src, "-journal"));
        if journal.and_then(|mut f| f.read_exact(&mut magic)).is_ok()
            && magic == [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]
        {
            return Err(Error::Busy(format!(
                "'{}' has an active or interrupted transaction in its -journal file. {}",
                src.display(),
                STABLE_COPY_HINT
            )));
        }
        let mut state = hashes.start();
        let db_bytes = hash_file(File::open(src)?, &mut state)?;
        let wal_bytes = match File::open(with_suffix(src, "-wal")) {
            Ok(f) => hash_file(f, &mut state)?,
            Err(e) if e.kind() == ErrorKind::NotFound => 0,
            Err(e) => return Err(e.into()),
        };
        Ok(SourceFingerprint {
            db_bytes,
            wal_bytes,
            hash: state.finish128(),
        })
    }
}

fn hash_file(mut f: File, state: &mut Hasher128) -> Result<u64> {
    let mut buf = vec![0u8; 1 << 16];
    let mut total = 0u64;
    loop {
        match f.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => {
                state.write(&buf[..n]);
                total += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
}

// ============================================================================
// Order-independent digests
// ============================================================================

/// 128-bit hashes with random keys, so no fixed input can collide on every run.
#[derive(Default)]
struct RowHasher(RandomState, RandomState);

struct Hasher128(std::hash::DefaultHasher, std::hash::DefaultHasher);

impl RowHasher {
    fn start(&self) -> Hasher128 {
        Hasher128(self.0.build_hasher(), self.1.build_hasher())
    }

    fn value(&self, v: &Value) -> u128 {
        let mut h = self.start();
        match v {
            Value::Null => h.write_u8(0),
            Value::Integer(i) => (1u8, i).hash(&mut h),
            Value::Real(f) => (2u8, f.to_bits()).hash(&mut h),
            Value::Text(s) => (3u8, s.as_bytes()).hash(&mut h),
            Value::Blob(b) => (4u8, b.as_slice()).hash(&mut h),
        }
        h.finish128()
    }

    fn index_entry(&self, key: impl Iterator<Item = u128>, page_id: u64, slot: u32) -> u128 {
        let mut h = self.start();
        key.for_each(|k| h.write_u128(k));
        (page_id, slot).hash(&mut h);
        h.finish128()
    }
}

impl Hasher128 {
    fn finish128(&self) -> u128 {
        ((self.0.finish() as u128) << 64) | self.1.finish() as u128
    }
}

impl Hasher for Hasher128 {
    fn write(&mut self, bytes: &[u8]) {
        self.0.write(bytes);
        self.1.write(bytes);
    }

    fn finish(&self) -> u64 {
        self.0.finish()
    }
}

/// Sums of row and column hashes. Equal multisets of rows give equal sums in any order, and a
/// sum counts duplicates. Memory use does not depend on the number of rows.
#[derive(PartialEq)]
struct TableDigest {
    rows: u64,
    row_sum: u128,
    col_sums: Vec<u128>,
}

impl TableDigest {
    fn new(cols: usize) -> Self {
        TableDigest {
            rows: 0,
            row_sum: 0,
            col_sums: vec![0; cols],
        }
    }

    /// Adds one row and leaves the hash of each value in `value_hashes`.
    fn add(&mut self, hashes: &RowHasher, row: &[Value], value_hashes: &mut Vec<u128>) {
        value_hashes.clear();
        let mut row_hash = hashes.start();
        for (v, sum) in row.iter().zip(&mut self.col_sums) {
            let h = hashes.value(v);
            row_hash.write_u128(h);
            *sum = sum.wrapping_add(h);
            value_hashes.push(h);
        }
        self.row_sum = self.row_sum.wrapping_add(row_hash.finish128());
        self.rows += 1;
    }
}

// ============================================================================
// Comparison
// ============================================================================

struct SourceScan {
    digest: TableDigest,
    converted: u64,
    /// Values per column that the conversion to the column type cannot keep.
    lossy: Vec<u64>,
    /// Rows with more fields than the table has columns.
    long_records: u64,
}

fn scan_source(
    reader: &mut SqliteReader,
    tbl: &ParsedSqliteTable,
    hashes: &RowHasher,
) -> Result<SourceScan> {
    let num_cols = tbl.columns.len();
    let record_order = tbl.record_column_order();
    let mut scan = SourceScan {
        digest: TableDigest::new(num_cols),
        converted: 0,
        lossy: vec![0; num_cols],
        long_records: 0,
    };
    let mut value_hashes = Vec::with_capacity(num_cols);
    reader.stream_table_rows(tbl, |mut vals, stored| {
        scan.long_records += u64::from(stored > num_cols);
        for &c in record_order.iter().skip(stored) {
            scan.lossy[c] += u64::from(tbl.inexact_defaults.contains(&c));
        }
        for (c, v) in vals.iter_mut().enumerate() {
            let col_type = tbl.columns[c].col_type;
            if v.is_null() || value_type(v) == Some(col_type) {
                continue;
            }
            let out = coerce_sqlite_value(v.clone(), col_type);
            if !converts_back(v, &out) {
                scan.lossy[c] += 1;
            } else if !matches!((&*v, &out), (Value::Integer(_), Value::Real(_))) {
                // SQLite itself stores whole REAL values as integers, so those are not counted.
                scan.converted += 1;
            }
            *v = out;
        }
        scan.digest.add(hashes, &vals, &mut value_hashes);
        Ok(())
    })?;
    Ok(scan)
}

fn value_type(v: &Value) -> Option<ColumnType> {
    match v {
        Value::Null => None,
        Value::Integer(_) => Some(ColumnType::Integer),
        Value::Real(_) => Some(ColumnType::Real),
        Value::Text(_) => Some(ColumnType::Text),
        Value::Blob(_) => Some(ColumnType::Blob),
    }
}

/// True if `out`, the converted form of `v`, still determines `v`.
fn converts_back(v: &Value, out: &Value) -> bool {
    match (v, out) {
        // Compared as i128, because `f64 as i64` saturates and hides the loss near i64::MAX.
        (Value::Integer(i), Value::Real(f)) => *f as i128 == *i as i128,
        (Value::Real(f), Value::Integer(i)) => {
            (*i as f64).to_bits() == f.to_bits() && *f as i128 == *i as i128
        }
        _ => value_type(v).map_or(true, |ty| coerce_sqlite_value(out.clone(), ty).exact_eq(v)),
    }
}

/// Reopens `sqdb_path` and compares it with the source. Returns one entry per source table and
/// the list of objects that the destination does not have.
fn compare(
    reader: &mut SqliteReader,
    source: &SourceSchema,
    opts: &MigrateOptions,
    sqdb_path: &Path,
    hashes: &RowHasher,
) -> Result<(Vec<TableVerification>, Vec<String>)> {
    let mut db = Database::open_readonly(sqdb_path)?;
    let mut skipped = source.skipped.clone();
    let mut tables = Vec::with_capacity(source.tables.len());
    for tbl in &source.tables {
        let src = scan_source(reader, tbl, hashes)?;
        let mut report = TableVerification {
            name: tbl.name.clone(),
            source_rows: src.digest.rows,
            destination_rows: 0,
            converted_values: src.converted,
            problems: Vec::new(),
        };
        for (n, col) in src.lossy.iter().zip(&tbl.columns) {
            if *n > 0 {
                report.problems.push(format!(
                    "column \"{}\": {} source values do not fit type {} and changed",
                    col.name,
                    n,
                    col.col_type.as_str()
                ));
            }
        }
        if src.long_records > 0 {
            report.problems.push(format!(
                "{} source rows have more fields than the table has columns",
                src.long_records
            ));
        }
        let entry = db
            .find_table_idx(&tbl.name)
            .map(|i| db.catalog.tables[i].clone());
        match entry {
            Some(entry) => {
                compare_schema(tbl, &cluster_columns(opts, &tbl.name), &entry, &mut report);
                if entry.schema.columns.len() == tbl.columns.len() {
                    compare_rows(&mut db, &entry, &src.digest, hashes, &mut report)?;
                }
                compare_index_definitions(&db, source, tbl, &mut report, &mut skipped);
            }
            None => report.problems.push("table is missing".into()),
        }
        tables.push(report);
    }

    if let Some(root) = source.sequence_root {
        for (_, vals) in reader.read_table_btree(root)? {
            if let [Value::Text(name), Value::Integer(seq), ..] = vals.as_slice() {
                // The import continues after the largest existing id and may reuse deleted ones.
                if db.table_schema(name).is_some_and(|s| s.next_rowid <= *seq) {
                    skipped.push(format!("AUTOINCREMENT counter of table \"{}\"", name));
                }
            }
        }
    }
    Ok((tables, skipped))
}

fn compare_schema(
    tbl: &ParsedSqliteTable,
    cluster_by: &[String],
    entry: &TableEntry,
    report: &mut TableVerification,
) {
    let got = &entry.schema;
    if got.columns.len() != tbl.columns.len() {
        report.problems.push(format!(
            "{} source columns, {} destination columns",
            tbl.columns.len(),
            got.columns.len()
        ));
    }
    for (want, got) in tbl.columns.iter().zip(&got.columns) {
        let mut want = want.clone();
        if let Some(d) = &want.default_value {
            want.default_value = d.coerce_for_column(want.col_type).ok();
        }
        if want != *got {
            report
                .problems
                .push(format!("column \"{}\": definition differs", want.name));
        }
    }
    if got.cluster_by != cluster_by {
        report.problems.push("CLUSTER BY columns differ".into());
    }
    if got.check_constraints != tbl.checks {
        report.problems.push("CHECK constraints differ".into());
    }
    let same_fks = got.foreign_keys.len() == tbl.foreign_keys.len()
        && got.foreign_keys.iter().zip(&tbl.foreign_keys).all(|(g, w)| {
            // `create_table_full` fills in the parent columns if the source omits them.
            let mut w = w.clone();
            if w.ref_columns.is_empty() {
                w.ref_columns = g.ref_columns.clone();
            }
            *g == w
        });
    if !same_fks {
        report.problems.push("foreign keys differ".into());
    }
}

/// Reads the destination table one page at a time, then every index on it one block at a time.
fn compare_rows(
    db: &mut Database,
    entry: &TableEntry,
    want: &TableDigest,
    hashes: &RowHasher,
    report: &mut TableVerification,
) -> Result<()> {
    let schema = &entry.schema;
    let indexes: Vec<_> = db
        .catalog
        .indexes
        .iter()
        .filter(|ix| ix.table_name.eq_ignore_ascii_case(&schema.name))
        .cloned()
        .collect();
    let index_cols: Vec<Vec<usize>> = indexes
        .iter()
        .map(|ix| ix.columns.iter().filter_map(|c| schema.col_index(c)).collect())
        .collect();
    let mut index_sums = vec![0u128; indexes.len()];
    let mut got = TableDigest::new(schema.columns.len());
    let mut value_hashes = Vec::with_capacity(schema.columns.len());
    for page in &entry.pages {
        for (slot, row) in db.storage.read_pax_page(schema, page, None)?.iter().enumerate() {
            let slot = slot as u32;
            if page.is_deleted(slot) {
                continue;
            }
            got.add(hashes, &row.values, &mut value_hashes);
            for (cols, sum) in index_cols.iter().zip(&mut index_sums) {
                let key = cols.iter().map(|&c| value_hashes[c]);
                *sum = sum.wrapping_add(hashes.index_entry(key, page.page_id, slot));
            }
        }
    }

    report.destination_rows = got.rows;
    if got.rows != want.rows {
        report.problems.push("row counts differ".into());
    } else if got != *want {
        let before = report.problems.len();
        for ((w, g), col) in want.col_sums.iter().zip(&got.col_sums).zip(&schema.columns) {
            if w != g {
                report
                    .problems
                    .push(format!("column \"{}\": values differ", col.name));
            }
        }
        if report.problems.len() == before {
            report
                .problems
                .push("columns match, but rows combine their values differently".into());
        }
    }

    for (ix, want) in indexes.iter().zip(index_sums) {
        let mut sum = 0u128;
        for block in &ix.btree_blocks {
            for (key, page_id, slot) in db.storage.read_btree_index_block(block)? {
                let key = key.iter().map(|v| hashes.value(v));
                sum = sum.wrapping_add(hashes.index_entry(key, page_id, slot));
            }
        }
        if sum != want {
            report
                .problems
                .push(format!("index \"{}\": entries do not match the rows", ix.name));
        }
    }
    Ok(())
}

fn compare_index_definitions(
    db: &Database,
    source: &SourceSchema,
    tbl: &ParsedSqliteTable,
    report: &mut TableVerification,
    skipped: &mut Vec<String>,
) {
    let mut check = |name: &str, columns: &[String], desc: &[bool], unique: bool| {
        let found = db.catalog.indexes.iter().find(|ix| ix.name.eq_ignore_ascii_case(name));
        let Some(ix) = found else {
            skipped.push(format!("index \"{}\" on table \"{}\"", name, tbl.name));
            return;
        };
        let same_columns = ix.columns.len() == columns.len()
            && ix.columns.iter().zip(columns).all(|(a, b)| a.eq_ignore_ascii_case(b));
        if !ix.table_name.eq_ignore_ascii_case(&tbl.name)
            || !same_columns
            || ix.desc != desc
            || ix.unique != unique
        {
            report.problems.push(format!("index \"{}\": definition differs", name));
        }
    };
    if tbl.pk_columns.len() > 1 {
        let desc = vec![false; tbl.pk_columns.len()];
        check(&pk_index_name(&tbl.name), &tbl.pk_columns, &desc, true);
    }
    for ix in &source.indexes {
        if ix.table_name.eq_ignore_ascii_case(&tbl.name) {
            check(&ix.name, &ix.columns, &ix.desc, ix.unique);
        }
    }
}

// ============================================================================
// Source DDL that the import does not carry over
// ============================================================================

/// Lists the parts of a CREATE TABLE statement that the parsed table lost, and records in
/// `tbl.inexact_defaults` the columns whose DEFAULT differs from SQLite's.
pub(super) fn note_ddl_losses(tbl: &mut ParsedSqliteTable, raw_sql: &str) -> Vec<String> {
    let sql = strip_sql_comments(&normalize_sqlite_ident_quotes(raw_sql));
    let Some((open, close)) = find_create_table_body_parens(&sql) else {
        return Vec::new();
    };
    let mut lost = Vec::new();
    let (mut checks, mut foreign_keys) = (0, 0);
    for item in split_top_level_commas(&sql[open + 1..close]) {
        let (_, rest) = strip_leading_constraint(&item);
        let flags = collapse_ws_upper(&strip_parens_and_strings(rest));
        checks += flags.split(' ').filter(|w| *w == "CHECK").count();
        foreign_keys += flags.split(' ').filter(|w| *w == "REFERENCES").count();
        if contains_kw_seq(&flags, "ON CONFLICT") {
            lost.push(format!("ON CONFLICT clause in table \"{}\"", tbl.name));
        }

        if starts_with_kw_seq(rest, &["UNIQUE"]) {
            let Some((p0, p1)) = find_create_table_body_parens(rest) else {
                continue;
            };
            let cols: Vec<String> = split_top_level_commas(&rest[p0 + 1..p1])
                .iter()
                .map(|c| split_first_ident(c).0)
                .collect();
            let kept = cols.len() == 1
                && tbl.columns.iter().any(|c| {
                    c.name.eq_ignore_ascii_case(&cols[0]) && (c.unique || c.primary_key)
                });
            if !kept {
                lost.push(format!("UNIQUE ({}) on table \"{}\"", cols.join(", "), tbl.name));
            }
            continue;
        }
        if ["PRIMARY", "CHECK", "FOREIGN"].iter().any(|kw| starts_with_kw_seq(rest, &[kw])) {
            continue;
        }

        let (col_name, after_name) = split_first_ident(rest);
        let full_name = format!("\"{}\".\"{}\"", tbl.name, col_name);
        let flags = collapse_ws_upper(&strip_parens_and_strings(after_name));
        if contains_kw_seq(&flags, "AS") {
            lost.push(format!("generated column {}", full_name));
        }
        if has_collation(after_name) {
            lost.push(format!("collation of column {}", full_name));
        }
        if let Some(pos) = find_top_level_kw(after_name, "DEFAULT") {
            let col = tbl
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(&col_name));
            if let Some(c) = col.filter(|&c| !keeps_default(&tbl.columns[c], &after_name[pos..])) {
                lost.push(format!("DEFAULT of column {}", full_name));
                tbl.inexact_defaults.push(c);
            }
        }
    }
    if checks != tbl.checks.len() {
        lost.push(format!("CHECK constraint on table \"{}\"", tbl.name));
    }
    if foreign_keys != tbl.foreign_keys.len() {
        lost.push(format!("foreign key on table \"{}\"", tbl.name));
    }
    lost
}

/// True if the DDL names a collation other than SQLite's default, `BINARY`.
pub(super) fn has_collation(sql: &str) -> bool {
    let words = collapse_ws_upper(&normalize_sqlite_ident_quotes(sql).replace(['(', ')', ','], " "));
    let words: Vec<&str> = words.split(' ').collect();
    words
        .windows(2)
        .any(|w| w[0] == "COLLATE" && w[1].trim_matches('"') != "BINARY")
}

/// Compares the imported default with the text of the DEFAULT clause.
fn keeps_default(col: &ColumnDef, clause: &str) -> bool {
    let Some(want) = parse_lenient_default_value(clause, ColumnType::Text) else {
        return false;
    };
    let got = coerce_sqlite_value(
        col.default_value.clone().unwrap_or(Value::Null),
        ColumnType::Text,
    );
    let (Value::Text(want), Value::Text(got)) = (&want, &got) else {
        return want.is_null() && got.is_null();
    };
    let number = |s: &str| s.trim().parse::<f64>().ok();
    match col.col_type {
        ColumnType::Integer | ColumnType::Real => {
            want == got || (number(want).is_some() && number(want) == number(got))
        }
        _ if clause.contains('\'') || number(got).is_none() => want == got,
        // SQLite keeps the spelling of a number in a TEXT column, so `DEFAULT 1.0` is '1.0'.
        _ => {
            let literal = clause["DEFAULT".len()..].trim_start_matches([' ', '(']);
            split_first_word(literal).0.trim_end_matches(')') == got
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Creates `<name>.sqlite` in a new directory from a SQL script, using the real SQLite.
    fn fixture(name: &str, sql: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("squishdb_verify_{}_{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.sqlite");
        run_sqlite(&src, sql);
        let dst = dir.join("dst.sqdb");
        (dir, src, dst)
    }

    fn run_sqlite(path: &Path, sql: &str) {
        let script = "import sqlite3, sys\nc = sqlite3.connect(sys.argv[1])\nc.executescript(sys.argv[2])\nc.close()";
        let run = |py: &str| Command::new(py).args(["-c", script]).arg(path).arg(sql).status();
        let status = run("python").or_else(|_| run("python3"));
        assert!(status.expect("Python with sqlite3 is required").success());
    }

    fn tamper(path: &Path, sql: &str) -> Result<()> {
        let mut db = Database::open(path)?;
        db.execute(sql)?;
        db.checkpoint()
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    const PEOPLE: &str = "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT, city TEXT);
        INSERT INTO people VALUES (1, 'secret-ada', 'x'), (2, 'secret-bob', 'y'), (3, 'secret-bob', 'y');
        CREATE INDEX by_name ON people (name);";

    #[test]
    fn altered_value_with_equal_row_count_fails_and_keeps_both_files() {
        let (dir, src, dst) = fixture("altered", PEOPLE);
        std::fs::write(&dst, b"previous destination").unwrap();
        let src_bytes = std::fs::read(&src).unwrap();
        for (sql, expected) in [
            ("UPDATE people SET name = 'secret-eve' WHERE id = 2", "column \"name\": values differ"),
            // Same values per column, but on other rows.
            (
                "UPDATE people SET city = 'y' WHERE id = 1; UPDATE people SET city = 'x' WHERE id = 2",
                "rows combine their values differently",
            ),
            ("DELETE FROM people WHERE id = 3", "row counts differ"),
        ] {
            let rep = run(&src, &dst, &MigrateOptions::default(), |tmp| tamper(tmp, sql)).unwrap();
            assert_eq!(rep.outcome(), VerifyOutcome::Mismatch, "{sql}");
            let text = rep.to_string();
            assert!(text.contains(expected), "{sql}: {text}");
            assert!(!text.contains("secret"), "report leaks row values: {text}");
            assert_eq!(std::fs::read(&dst).unwrap(), b"previous destination");
            assert_eq!(std::fs::read(&src).unwrap(), src_bytes);
        }
        assert_eq!(file_names(&dir), ["dst.sqdb", "dst.sqdb.lock", "src.sqlite"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn altered_schema_and_indexes_are_reported() {
        let (dir, src, dst) = fixture("indexes", PEOPLE);
        let opts = MigrateOptions::default();
        let rep = run(&src, &dst, &opts, |tmp| tamper(tmp, "DROP INDEX by_name")).unwrap();
        assert_eq!(rep.outcome(), VerifyOutcome::VerifiedWithSkippedObjects);
        assert_eq!(rep.skipped, ["index \"by_name\" on table \"people\""]);
        std::fs::remove_file(&dst).unwrap();

        let rep = run(&src, &dst, &opts, |tmp| {
            tamper(tmp, "DROP INDEX by_name; CREATE INDEX by_name ON people (city)")
        })
        .unwrap();
        assert_eq!(rep.tables[0].problems, ["index \"by_name\": definition differs"]);

        let rep = run(&src, &dst, &opts, |tmp| {
            let mut db = Database::open(tmp)?;
            db.catalog.indexes[0].btree_blocks.clear();
            db.checkpoint()
        })
        .unwrap();
        assert_eq!(rep.tables[0].problems, ["index \"by_name\": entries do not match the rows"]);

        let rep = run(&src, &dst, &opts, |tmp| tamper(tmp, "DROP TABLE people")).unwrap();
        assert_eq!(rep.tables[0].problems, ["table is missing"]);
        assert_eq!(file_names(&dir), ["src.sqlite"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn source_change_during_the_run_is_an_error() {
        let (dir, src, dst) = fixture("changed", PEOPLE);
        std::fs::write(&dst, b"previous destination").unwrap();
        let opts = MigrateOptions::default();
        let changes: [&dyn Fn(); 2] = [
            &|| run_sqlite(&src, "UPDATE people SET city = 'z' WHERE id = 1"),
            &|| std::fs::write(with_suffix(&src, "-wal"), [0u8; 40]).unwrap(),
        ];
        for change in changes {
            let err = run(&src, &dst, &opts, |_| {
                change();
                Ok(())
            })
            .unwrap_err()
            .to_string();
            assert!(err.contains("changed during the migration"), "{err}");
            assert!(err.contains(".backup"), "{err}");
            assert_eq!(std::fs::read(&dst).unwrap(), b"previous destination");
            assert!(!with_suffix(&dst, ".verify_tmp").exists());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn publishing_ignores_the_wal_of_the_previous_destination() {
        let (dir, src, dst) = fixture("old_wal", PEOPLE);
        tamper(&dst, "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT, city TEXT)").unwrap();
        let old = std::fs::read(&dst).unwrap();
        let wal = {
            let mut db = Database::open(&dst).unwrap();
            db.execute("INSERT INTO people VALUES (99, 'old', 'old')").unwrap();
            std::fs::read(with_suffix(&dst, "-wal")).unwrap()
        };
        // Restore the state of a process that died before its checkpoint.
        std::fs::write(&dst, &old).unwrap();
        std::fs::write(with_suffix(&dst, "-wal"), &wal).unwrap();
        assert_eq!(Database::open_readonly(&dst).unwrap().count_rows("people").unwrap(), 1);

        let rep = run(&src, &dst, &MigrateOptions::default(), |_| Ok(())).unwrap();
        assert_eq!(rep.outcome(), VerifyOutcome::Verified);
        assert_eq!(Database::open_readonly(&dst).unwrap().count_rows("people").unwrap(), 3);
        assert!(!file_names(&dir).iter().any(|n| n.ends_with("-wal") || n.ends_with(".old")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_publish_restores_the_previous_wal() {
        let (dir, _, dst) = fixture("publish", PEOPLE);
        let wal = with_suffix(&dst, "-wal");
        std::fs::write(&dst, b"db").unwrap();
        std::fs::write(&wal, b"wal").unwrap();
        assert!(publish(&dir.join("missing"), &dst).is_err());
        assert_eq!(std::fs::read(&dst).unwrap(), b"db");
        assert_eq!(std::fs::read(&wal).unwrap(), b"wal");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn conversions_must_be_reversible() {
        let ok = |v: Value, ty| converts_back(&v, &coerce_sqlite_value(v.clone(), ty));
        let text = |s: &str| Value::Text(s.into());
        assert!(ok(Value::Integer(1 << 53), ColumnType::Real));
        assert!(!ok(Value::Integer((1 << 53) + 1), ColumnType::Real));
        assert!(!ok(Value::Integer(i64::MAX), ColumnType::Real));
        assert!(ok(Value::Integer(i64::MIN), ColumnType::Real));
        assert!(ok(Value::Integer(-7), ColumnType::Text));
        assert!(ok(Value::Real(0.1), ColumnType::Text));
        assert!(!ok(Value::Real(1.5), ColumnType::Integer));
        assert!(!ok(Value::Real(-0.0), ColumnType::Integer));
        assert!(!ok(Value::Real(9223372036854775808.0), ColumnType::Integer));
        assert!(!ok(Value::Real(f64::INFINITY), ColumnType::Integer));
        assert!(ok(text("12"), ColumnType::Integer));
        assert!(!ok(text("012"), ColumnType::Integer));
        assert!(!ok(text("abc"), ColumnType::Real));
        assert!(ok(text("\u{e9}"), ColumnType::Blob));
        assert!(!ok(Value::Blob(vec![0xff]), ColumnType::Text));
    }

    #[test]
    fn utf16_validity() {
        assert!(is_valid_sqlite_text(&[0x3d, 0xd8, 0x00, 0xde], 2));
        assert!(!is_valid_sqlite_text(&[0x3d, 0xd8, 0x41, 0x00], 2));
        assert!(!is_valid_sqlite_text(&[0x41, 0x00, 0x41], 2));
        assert!(is_valid_sqlite_text(&[0xd8, 0x3d, 0xde, 0x00], 3));
    }
}
