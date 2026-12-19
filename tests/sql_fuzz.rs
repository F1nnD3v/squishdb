//! Grammar-based and mutation SQL fuzzer with differential checks.
//!
//! Each case opens a fresh database, generates statements from a seed, and
//! checks after every step that no statement panics, that data survives a
//! close and reopen, that CHECKPOINT and VACUUM keep table contents, and that
//! indexed lookups return the same rows as the equivalent full scan.
//!
//! Defaults keep CI fast. Long runs:
//!   SQUISHDB_FUZZ_CASES=200000 SQUISHDB_FUZZ_SEED=7 \
//!     cargo test --release --test sql_fuzz -- --nocapture
//! Replay one finding:
//!   SQUISHDB_FUZZ_REPLAY=target/fuzz-findings/<file>.sql \
//!     cargo test --release --test sql_fuzz -- --nocapture

use std::collections::BTreeSet;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use squishdb::types::Value;
use squishdb::{Database, DbOptions, QueryResult};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn chance(&mut self, pct: usize) -> bool {
        self.below(100) < pct
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len())]
    }
}

// ---------------------------------------------------------------- generator

#[derive(Clone)]
struct Col {
    name: String,
    ty: &'static str,
}

#[derive(Clone)]
struct Table {
    name: String,
    cols: Vec<Col>,
    next_id: i64,
}

#[derive(Default)]
struct Model {
    tables: Vec<Table>,
    indexes: Vec<(String, String, String)>, // (index, table, column)
    seq: usize,
}

const TYPES: &[&str] = &["INTEGER", "REAL", "TEXT", "BLOB"];

fn lit(rng: &mut Rng, ty: &str) -> String {
    lit_mix(rng, ty, 10)
}

fn lit_mix(rng: &mut Rng, ty: &str, mix_pct: usize) -> String {
    if rng.chance(8) {
        return "NULL".into();
    }
    let ty = if rng.chance(mix_pct) { *rng.pick(TYPES) } else { ty };
    match ty {
        "INTEGER" => match rng.below(10) {
            0 => rng.pick(&["0", "-1", "1", "9223372036854775807", "-9223372036854775808", "-9223372036854775807", "4294967296", "-2147483648"]).to_string(),
            1..=4 => format!("{}", rng.below(20) as i64 - 5),
            _ => format!("{}", (rng.next() % 2_000_001) as i64 - 1_000_000),
        },
        "REAL" => match rng.below(8) {
            0 => rng.pick(&["0.0", "-0.0", "1e308", "-1e308", "1e-320", "2.2250738585072014e-308", "0.1", "123456789.123456789"]).to_string(),
            _ => format!("{:.3}", (rng.next() % 200_000) as f64 / 7.0 - 10_000.0),
        },
        "TEXT" => {
            let s: String = match rng.below(9) {
                0 => String::new(),
                1 => "it''s".into(),
                2 => "ünïcødé 日本 🦀".into(),
                3 => "x".repeat(1 + rng.below(6000)),
                4 => "%_\\".into(),
                5 => "NULL".into(),
                _ => format!("v{}", rng.below(40)),
            };
            format!("'{}'", s)
        }
        _ => {
            let n = rng.below(12);
            let hex: String = (0..n).map(|_| format!("{:02x}", rng.below(256))).collect();
            format!("X'{}'", hex)
        }
    }
}

fn col_ref(rng: &mut Rng, t: &Table) -> String {
    let c = rng.pick(&t.cols).name.clone();
    if rng.chance(15) {
        format!("{}.{}", t.name, c)
    } else {
        c
    }
}

fn expr(rng: &mut Rng, t: &Table, depth: usize) -> String {
    if depth == 0 || rng.chance(35) {
        return if rng.chance(55) {
            col_ref(rng, t)
        } else {
            let ty = rng.pick(&t.cols).ty;
            lit(rng, ty)
        };
    }
    let a = expr(rng, t, depth - 1);
    let b = expr(rng, t, depth - 1);
    match rng.below(13) {
        0 => format!("({} {} {})", a, rng.pick(&["+", "-", "*", "/"]), b),
        1 => format!("-({})", a),
        2 => format!("NOT ({})", a),
        3 => format!("({} IS {}NULL)", a, if rng.chance(50) { "NOT " } else { "" }),
        4 => format!("({} BETWEEN {} AND {})", a, b, expr(rng, t, 0)),
        5 => format!("({} IN ({}, {}))", a, b, expr(rng, t, 0)),
        6 => format!("CASE WHEN {} THEN {} ELSE {} END", cond(rng, t, depth - 1), a, b),
        7 => format!("({} LIKE {})", a, rng.pick(&["'%'", "'v1%'", "'_'", "'%x%'", "''"])),
        8 => {
            let other = t.cols.iter().map(|c| c.name.clone()).next().unwrap();
            format!("({} IN (SELECT {} FROM {} LIMIT {}))", a, other, t.name, rng.below(5))
        }
        _ => format!("({} {} {})", a, rng.pick(&["=", "<>", "!=", "<", "<=", ">", ">=", "AND", "OR"]), b),
    }
}

fn cond(rng: &mut Rng, t: &Table, depth: usize) -> String {
    let c = col_ref(rng, t);
    let ty = rng.pick(&t.cols).ty;
    match rng.below(6) {
        0 => expr(rng, t, depth),
        1 => format!("{} BETWEEN {} AND {}", c, lit(rng, ty), lit(rng, ty)),
        _ => format!("{} {} {}", c, rng.pick(&["=", "<", ">=", "<>"]), lit(rng, ty)),
    }
}

fn values_row(rng: &mut Rng, t: &mut Table) -> String {
    let mut parts = Vec::new();
    for (i, c) in t.cols.iter().enumerate() {
        if i == 0 {
            // INTEGER PRIMARY KEY: mostly fresh, sometimes a duplicate or out-of-range id.
            let id = if rng.chance(90) {
                t.next_id += 1;
                t.next_id.to_string()
            } else {
                lit(rng, "INTEGER")
            };
            parts.push(id);
        } else {
            parts.push(lit_mix(rng, c.ty, 1));
        }
    }
    format!("({})", parts.join(", "))
}

fn select(rng: &mut Rng, m: &Model) -> String {
    let t = rng.pick(&m.tables).clone();
    let mut s = String::new();
    if rng.chance(10) {
        s.push_str(&format!("WITH cte AS (SELECT * FROM {} WHERE {}) ", t.name, cond(rng, &t, 1)));
    }
    s.push_str("SELECT ");
    if rng.chance(10) {
        s.push_str("DISTINCT ");
    }
    let grouped = rng.chance(25);
    let gcol = col_ref(rng, &t);
    if grouped {
        let agg = rng.pick(&["COUNT(*)", "SUM", "AVG", "MIN", "MAX", "COUNT"]);
        let a = if agg.starts_with("COUNT(*") { agg.to_string() } else { format!("{}({})", agg, col_ref(rng, &t)) };
        s.push_str(&format!("{}, {}", gcol, a));
    } else if rng.chance(15) {
        s.push_str(&format!(
            "{}, {} OVER (PARTITION BY {} ORDER BY {})",
            col_ref(rng, &t),
            rng.pick(&["ROW_NUMBER()", "RANK()", "COUNT(*)", "SUM(1)"]),
            col_ref(rng, &t),
            col_ref(rng, &t)
        ));
    } else if rng.chance(30) {
        s.push('*');
    } else {
        let n = 1 + rng.below(3);
        let items: Vec<String> = (0..n).map(|_| expr(rng, &t, 2)).collect();
        s.push_str(&items.join(", "));
    }
    s.push_str(&format!(" FROM {}", t.name));
    if m.tables.len() > 1 && rng.chance(15) {
        let u = rng.pick(&m.tables).clone();
        if u.name != t.name {
            s.push_str(&format!(
                " {}JOIN {} ON {}.{} = {}.{}",
                if rng.chance(50) { "LEFT " } else { "" },
                u.name,
                t.name,
                rng.pick(&t.cols).name,
                u.name,
                rng.pick(&u.cols).name
            ));
        }
    }
    if rng.chance(60) {
        s.push_str(&format!(" WHERE {}", cond(rng, &t, 2)));
    }
    if grouped {
        s.push_str(&format!(" GROUP BY {}", gcol));
        if rng.chance(30) {
            s.push_str(" HAVING COUNT(*) > 1");
        }
    }
    if rng.chance(30) {
        s.push_str(&format!(" ORDER BY {} {}", if grouped { gcol.clone() } else { col_ref(rng, &t) }, rng.pick(&["ASC", "DESC"])));
    }
    if rng.chance(25) {
        s.push_str(&format!(" LIMIT {}", rng.below(20)));
        if rng.chance(30) {
            s.push_str(&format!(" OFFSET {}", rng.below(20)));
        }
    }
    s
}

/// Generates one statement and an optional model update applied only if it succeeds.
fn gen_stmt(rng: &mut Rng, m: &mut Model) -> (String, Option<Box<dyn FnOnce(&mut Model)>>) {
    if m.tables.is_empty() || (m.tables.len() < 3 && rng.chance(3)) {
        m.seq += 1;
        let name = format!("t{}", m.seq);
        let mut cols = vec![Col { name: "id".into(), ty: "INTEGER" }];
        for i in 0..1 + rng.below(4) {
            cols.push(Col { name: format!("c{}", i), ty: *rng.pick(TYPES) });
        }
        let mut defs: Vec<String> = vec!["id INTEGER PRIMARY KEY".into()];
        for c in &cols[1..] {
            let mut d = format!("{} {}", c.name, c.ty);
            if rng.chance(10) {
                d.push_str(" UNIQUE");
            }
            if rng.chance(10) {
                d.push_str(&format!(" DEFAULT {}", lit(rng, c.ty)));
            }
            if rng.chance(5) {
                d.push_str(&format!(" CHECK ({} IS NOT NULL OR {} IS NULL)", c.name, c.name));
            }
            defs.push(d);
        }
        let mut sql = format!("CREATE TABLE {} ({})", name, defs.join(", "));
        if rng.chance(25) {
            sql.push_str(&format!(" CLUSTER BY ({})", rng.pick(&cols).name));
        }
        let t = Table { name, cols, next_id: 0 };
        return (sql, Some(Box::new(move |m: &mut Model| m.tables.push(t))));
    }
    let ti = rng.below(m.tables.len());
    let tname = m.tables[ti].name.clone();
    match rng.below(100) {
        0..=29 => {
            let mut t = m.tables[ti].clone();
            let n = 1 + if rng.chance(10) { rng.below(300) } else { rng.below(4) };
            let rows: Vec<String> = (0..n).map(|_| values_row(rng, &mut t)).collect();
            let next = t.next_id;
            (
                format!("INSERT INTO {} VALUES {}", tname, rows.join(", ")),
                Some(Box::new(move |m: &mut Model| {
                    if let Some(x) = m.tables.iter_mut().find(|x| x.name == tname) {
                        x.next_id = x.next_id.max(next);
                    }
                })),
            )
        }
        30..=39 => {
            let t = m.tables[ti].clone();
            let c = rng.pick(&t.cols[1..].to_vec()).clone();
            let v = if rng.chance(50) { lit(rng, c.ty) } else { expr(rng, &t, 2) };
            let w = if rng.chance(85) { format!(" WHERE {}", cond(rng, &t, 2)) } else { String::new() };
            (format!("UPDATE {} SET {} = {}{}", tname, c.name, v, w), None)
        }
        40..=45 => {
            let t = m.tables[ti].clone();
            let w = if rng.chance(90) { format!(" WHERE {}", cond(rng, &t, 2)) } else { String::new() };
            (format!("DELETE FROM {}{}", tname, w), None)
        }
        46..=69 => (select(rng, m), None),
        70..=74 => {
            let t = m.tables[ti].clone();
            let c = rng.pick(&t.cols).name.clone();
            m.seq += 1;
            let iname = format!("ix{}", m.seq);
            let kind = rng.pick(&["", "", " USING HASH"]);
            let sql = format!("CREATE {}INDEX {} ON {}{} ({})", if rng.chance(10) { "UNIQUE " } else { "" }, iname, tname, kind, c);
            (sql, Some(Box::new(move |m: &mut Model| m.indexes.push((iname, tname, c)))))
        }
        75..=76 if !m.indexes.is_empty() => {
            let i = rng.below(m.indexes.len());
            let name = m.indexes[i].0.clone();
            (
                format!("DROP INDEX {}", name),
                Some(Box::new(move |m: &mut Model| m.indexes.retain(|x| x.0 != name))),
            )
        }
        77..=79 => {
            let t = m.tables[ti].clone();
            match rng.below(3) {
                0 => {
                    m.seq += 1;
                    let c = Col { name: format!("a{}", m.seq), ty: *rng.pick(TYPES) };
                    let d = if rng.chance(50) { format!(" DEFAULT {}", lit(rng, c.ty)) } else { String::new() };
                    let sql = format!("ALTER TABLE {} ADD COLUMN {} {}{}", tname, c.name, c.ty, d);
                    (sql, Some(Box::new(move |m: &mut Model| {
                        if let Some(x) = m.tables.iter_mut().find(|x| x.name == tname) {
                            x.cols.push(c);
                        }
                    })))
                }
                1 if t.cols.len() > 2 => {
                    let c = t.cols[1 + rng.below(t.cols.len() - 1)].name.clone();
                    let sql = format!("ALTER TABLE {} DROP COLUMN {}", tname, c);
                    (sql, Some(Box::new(move |m: &mut Model| {
                        if let Some(x) = m.tables.iter_mut().find(|x| x.name == tname) {
                            x.cols.retain(|k| k.name != c);
                        }
                        m.indexes.retain(|i| !(i.1 == tname && i.2 == c));
                    })))
                }
                _ => {
                    let c = t.cols[1 + rng.below(t.cols.len() - 1)].name.clone();
                    m.seq += 1;
                    let n = format!("r{}", m.seq);
                    let sql = format!("ALTER TABLE {} RENAME COLUMN {} TO {}", tname, c, n);
                    (sql, Some(Box::new(move |m: &mut Model| {
                        if let Some(x) = m.tables.iter_mut().find(|x| x.name == tname) {
                            for k in x.cols.iter_mut() {
                                if k.name == c {
                                    k.name = n.clone();
                                }
                            }
                        }
                        for i in m.indexes.iter_mut() {
                            if i.1 == tname && i.2 == c {
                                i.2 = n.clone();
                            }
                        }
                    })))
                }
            }
        }
        80..=86 => (
            rng.pick(&["BEGIN", "COMMIT", "ROLLBACK", "SAVEPOINT sp1", "RELEASE SAVEPOINT sp1", "ROLLBACK TO SAVEPOINT sp1", "SAVEPOINT sp2"]).to_string(),
            None,
        ),
        87..=89 => ("CHECKPOINT".into(), None),
        90..=91 => {
            if rng.chance(50) {
                ("VACUUM".into(), None)
            } else {
                let t = m.tables[ti].clone();
                (format!("VACUUM {} SORT BY {}", tname, rng.pick(&t.cols).name), None)
            }
        }
        92 if m.tables.len() > 1 => {
            let name = tname.clone();
            (
                format!("DROP TABLE {}", name),
                Some(Box::new(move |m: &mut Model| {
                    m.tables.retain(|x| x.name != name);
                    m.indexes.retain(|i| i.1 != name);
                })),
            )
        }
        93..=94 => (format!("EXPLAIN {}", select(rng, m)), None),
        95 => (rng.pick(&["PRAGMA stats", "SET max_parallel_workers = 1", "SET max_parallel_workers = 4", "PRAGMA foreign_keys = ON"]).to_string(), None),
        _ => {
            // Mutated statement: syntax errors are fine, panics are not.
            let (s, _) = gen_stmt(rng, m);
            (mutate(rng, &s), None)
        }
    }
}

const KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "(", ")", ",", ";", "'", "\"", "*", "-", "--", "/*", "NULL", "NOT", "IN",
    "BETWEEN", "AND", "OVER", "PARTITION BY", "GROUP BY", "ORDER BY", "LIMIT", "OFFSET", "JOIN", "ON",
    "CASE", "WHEN", "END", "X'", "?", "$1", "9223372036854775808", "-9223372036854775809", "1e999",
    ".", "..", "COUNT(*)", "AS", "WITH", "DISTINCT", "VALUES", "\u{0}", "\u{feff}", "é", "🦀",
];

fn mutate(rng: &mut Rng, s: &str) -> String {
    let mut chars: Vec<char> = s.chars().collect();
    for _ in 0..1 + rng.below(4) {
        if chars.is_empty() {
            break;
        }
        let pos = rng.below(chars.len() + 1).min(chars.len());
        match rng.below(6) {
            0 => {
                let end = (pos + 1 + rng.below(8)).min(chars.len());
                chars.drain(pos..end);
            }
            1 | 2 => {
                let kw: Vec<char> = format!(" {} ", rng.pick(KEYWORDS)).chars().collect();
                chars.splice(pos..pos, kw);
            }
            3 => {
                let end = (pos + 1 + rng.below(12)).min(chars.len());
                let dup: Vec<char> = chars[pos..end].to_vec();
                chars.splice(pos..pos, dup);
            }
            4 if pos < chars.len() => chars[pos] = char::from_u32(rng.below(0x80) as u32).unwrap_or('x'),
            _ => chars.truncate(pos),
        }
    }
    chars.into_iter().collect()
}

// ---------------------------------------------------------------- execution

static PANIC_MSG: Mutex<Option<String>> = Mutex::new(None);
static LAST_PROGRESS: AtomicU64 = AtomicU64::new(0);
static CURRENT: Mutex<String> = Mutex::new(String::new());

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn install_hooks() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        panic::set_hook(Box::new(|info| {
            let msg = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_default();
            let loc = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
            *PANIC_MSG.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{} at {}", msg, loc));
        }));
        let timeout: u64 = std::env::var("SQUISHDB_FUZZ_TIMEOUT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
        LAST_PROGRESS.store(now_ms(), Ordering::SeqCst);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let last = LAST_PROGRESS.load(Ordering::SeqCst);
            if now_ms().saturating_sub(last) > timeout * 1000 {
                let cur = CURRENT.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let dir = findings_dir();
                let f = dir.join(format!("hang-{}.sql", now_ms()));
                let _ = std::fs::write(&f, &cur);
                eprintln!("HANG: no progress for {}s, case saved to {}", timeout, f.display());
                std::process::abort();
            }
        });
    });
}

fn findings_dir() -> PathBuf {
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join("fuzz-findings");
    let _ = std::fs::create_dir_all(&d);
    d
}

fn temp_path(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("squishdb_sqlfuzz_{}_{}.sqdb", tag, std::process::id()));
    cleanup(&p);
    p
}

fn cleanup(p: &Path) {
    let _ = std::fs::remove_file(p);
    for suffix in ["-wal", ".lock", ".vacuum", ".mvcc", ".tmp"] {
        let mut s = p.as_os_str().to_os_string();
        s.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Finding {
    Panic(String),
    Invariant(String),
}

impl Finding {
    /// Key used by the minimizer: the same bug must keep the same key.
    fn key(&self) -> String {
        match self {
            Finding::Panic(m) => format!("panic {}", m.rsplit(" at ").next().unwrap_or(m)),
            Finding::Invariant(m) => format!("invariant {}", m.split(':').next().unwrap_or(m)),
        }
    }
}

fn opts() -> DbOptions {
    let mut o = DbOptions::default();
    o.page_rows = 64;
    o.auto_checkpoint_rows = 200;
    o.parallel_workers = 1;
    o
}

fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, Finding> {
    *PANIC_MSG.lock().unwrap_or_else(|e| e.into_inner()) = None;
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => Ok(v),
        Err(_) => {
            let msg = PANIC_MSG.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
            Err(Finding::Panic(msg))
        }
    }
}

fn render(v: &Value) -> String {
    match v {
        Value::Real(f) => format!("R{:016x}", f.to_bits()),
        other => format!("{:?}", other),
    }
}

/// Sorted multiset of every row in every table.
fn snapshot(db: &mut Database) -> Result<Vec<(String, Vec<String>)>, Finding> {
    let mut out = Vec::new();
    for t in db.table_names() {
        let rows = guarded(|| db.scan_all(&t))?
            .map_err(|e| Finding::Invariant(format!("scan_all failed: {} on {}", e, t)))?;
        let mut r: Vec<String> = rows
            .iter()
            .map(|row| row.values.iter().map(render).collect::<Vec<_>>().join("|"))
            .collect();
        r.sort();
        out.push((t, r));
    }
    out.sort();
    Ok(out)
}

fn first_rows(res: &[QueryResult]) -> Option<Vec<String>> {
    for r in res {
        if let QueryResult::Rows { rows, .. } = r {
            let mut v: Vec<String> = rows.iter().map(|row| row.iter().map(render).collect::<Vec<_>>().join("|")).collect();
            v.sort();
            return Some(v);
        }
    }
    None
}

fn diff_snap(a: &[(String, Vec<String>)], b: &[(String, Vec<String>)]) -> String {
    for (x, y) in a.iter().zip(b.iter()) {
        if x != y {
            return format!("table {} had {} rows, now {}", x.0, x.1.len(), y.1.len());
        }
    }
    format!("table set {} vs {}", a.len(), b.len())
}

/// Runs ops in a fresh database. Ops are SQL or "@REOPEN" / "@CHECK".
fn run_ops(ops: &[String], path: &Path) -> Result<(), (usize, Finding)> {
    cleanup(path);
    let mut db = Some(
        guarded(|| Database::open_with_options(path, opts()))
            .map_err(|f| (0, f))?
            .map_err(|e| (0, Finding::Invariant(format!("open failed: {}", e))))?,
    );
    let result = (|| {
        for (i, op) in ops.iter().enumerate() {
            LAST_PROGRESS.store(now_ms(), Ordering::SeqCst);
            let d = db.as_mut().unwrap();
            if op == "@REOPEN" {
                if d.in_transaction() {
                    let _ = guarded(|| d.rollback()).map_err(|f| (i, f))?;
                }
                let before = snapshot(d).map_err(|f| (i, f))?;
                guarded(|| drop(db.take())).map_err(|f| (i, f))?;
                let reopened = guarded(|| Database::open_with_options(path, opts()))
                    .map_err(|f| (i, f))?
                    .map_err(|e| (i, Finding::Invariant(format!("reopen failed: {}", e))))?;
                db = Some(reopened);
                let after = snapshot(db.as_mut().unwrap()).map_err(|f| (i, f))?;
                if before != after {
                    return Err((i, Finding::Invariant(format!("reopen changed data: {}", diff_snap(&before, &after)))));
                }
                continue;
            }
            if let Some(rest) = op.strip_prefix("@CHECK ") {
                // rest = "table column literal"
                let mut it = rest.splitn(3, ' ');
                let (t, c, v) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
                for cmp in ["=", "<", ">="] {
                    let fast = format!("SELECT * FROM {} WHERE {} {} {}", t, c, cmp, v);
                    let plain = format!("SELECT * FROM {} WHERE ({} {} {}) OR (0 = 1)", t, c, cmp, v);
                    let a = guarded(|| d.execute(&fast)).map_err(|f| (i, f))?;
                    let b = guarded(|| d.execute(&plain)).map_err(|f| (i, f))?;
                    if let (Ok(a), Ok(b)) = (a, b) {
                        let (ra, rb) = (first_rows(&a), first_rows(&b));
                        if ra != rb {
                            return Err((i, Finding::Invariant(format!(
                                "index scan differs from full scan: {} gave {} rows, {} gave {} rows",
                                fast, ra.map(|r| r.len()).unwrap_or(0), plain, rb.map(|r| r.len()).unwrap_or(0)
                            ))));
                        }
                    }
                }
                let n = guarded(|| d.count_rows(t)).map_err(|f| (i, f))?;
                let q = guarded(|| d.execute(&format!("SELECT COUNT(*) FROM {}", t))).map_err(|f| (i, f))?;
                let s = guarded(|| d.scan_all(t)).map_err(|f| (i, f))?;
                if let (Ok(n), Ok(q), Ok(s)) = (n, q, s) {
                    let qn = match q.first() {
                        Some(QueryResult::Rows { rows, .. }) => match rows.first().and_then(|r| r.first()) {
                            Some(Value::Integer(x)) => *x as u64,
                            _ => u64::MAX,
                        },
                        _ => u64::MAX,
                    };
                    if n != qn || n != s.len() as u64 {
                        return Err((i, Finding::Invariant(format!("row counts disagree: count_rows={} COUNT(*)={} scan_all={}", n, qn, s.len()))));
                    }
                }
                continue;
            }
            let upper = op.trim_start().to_ascii_uppercase();
            let preserving = (upper.starts_with("CHECKPOINT") || upper.starts_with("VACUUM")) && !d.in_transaction();
            let before = if preserving { Some(snapshot(d).map_err(|f| (i, f))?) } else { None };
            let _ = guarded(|| d.execute(op)).map_err(|f| (i, f))?;
            if let Some(before) = before {
                let after = snapshot(d).map_err(|f| (i, f))?;
                if before != after {
                    return Err((i, Finding::Invariant(format!("{} changed data: {}", upper.split_whitespace().next().unwrap(), diff_snap(&before, &after)))));
                }
            }
        }
        Ok(())
    })();
    let _ = guarded(|| drop(db.take()));
    cleanup(path);
    result
}

/// Generates and runs one case online, so the model only learns from statements that succeeded.
fn generate_and_run(seed: u64, steps: usize, path: &Path) -> (Vec<String>, Result<(), (usize, Finding)>) {
    let mut rng = Rng(seed);
    let mut model = Model::default();
    let mut ops: Vec<String> = Vec::new();
    cleanup(path);
    let mut db = match guarded(|| Database::open_with_options(path, opts())) {
        Ok(Ok(d)) => Some(d),
        Ok(Err(e)) => return (ops, Err((0, Finding::Invariant(format!("open failed: {}", e))))),
        Err(f) => return (ops, Err((0, f))),
    };
    for _ in 0..steps {
        let roll = rng.below(100);
        if roll < 4 {
            ops.push("@REOPEN".into());
        } else if roll < 10 && !model.tables.is_empty() {
            let t = rng.pick(&model.tables).clone();
            let c = rng.pick(&t.cols).clone();
            let v = lit(&mut rng, c.ty);
            ops.push(format!("@CHECK {} {} {}", t.name, c.name, v));
        } else {
            let (sql, apply) = gen_stmt(&mut rng, &mut model);
            // Probe on the live db to learn whether the model should change.
            *CURRENT.lock().unwrap() = sql.clone();
            LAST_PROGRESS.store(now_ms(), Ordering::SeqCst);
            let res = guarded(|| db.as_mut().unwrap().execute(&sql));
            let ok = matches!(res, Ok(Ok(_)));
            if std::env::var("SQUISHDB_FUZZ_VERBOSE").is_ok() {
                match &res {
                    Ok(Ok(_)) => eprintln!("OK   {}", &sql[..sql.len().min(160)]),
                    Ok(Err(e)) => eprintln!("ERR  {} => {}", &sql[..sql.len().min(160)], e),
                    Err(f) => eprintln!("PANIC {} => {:?}", &sql[..sql.len().min(160)], f),
                }
            }
            if ok {
                if let Some(f) = apply {
                    f(&mut model);
                }
            }
            // Keep the model honest: tables or columns may have been dropped by ROLLBACK.
            let names: BTreeSet<String> = db.as_ref().unwrap().table_names().into_iter().collect();
            model.tables.retain(|t| names.contains(&t.name));
            for t in model.tables.iter_mut() {
                if let Some(s) = db.as_ref().unwrap().table_schema(&t.name) {
                    let live: Vec<String> = s.columns.iter().map(|c| c.name.clone()).collect();
                    t.cols.retain(|c| live.contains(&c.name));
                }
            }
            model.tables.retain(|t| t.cols.len() >= 2);
            ops.push(sql);
        }
    }
    let _ = guarded(|| drop(db.take()));
    cleanup(path);
    // Replay the recorded ops with full checking.
    *CURRENT.lock().unwrap() = ops.join(";\n");
    let r = run_ops(&ops, path);
    (ops, r)
}

/// Delta debugging over the op list, keeping the same finding key.
fn minimize(ops: Vec<String>, key: &str, path: &Path) -> Vec<String> {
    let same = |o: &[String]| matches!(run_ops(o, path), Err((_, f)) if f.key() == key);
    let mut cur = ops;
    let mut chunk = (cur.len() / 2).max(1);
    let deadline = Instant::now() + Duration::from_secs(180);
    while chunk >= 1 && Instant::now() < deadline {
        let mut i = 0;
        let mut progressed = false;
        while i < cur.len() && Instant::now() < deadline {
            let end = (i + chunk).min(cur.len());
            let mut cand = cur.clone();
            cand.drain(i..end);
            if !cand.is_empty() && same(&cand) {
                cur = cand;
                progressed = true;
            } else {
                i += chunk;
            }
        }
        if !progressed {
            if chunk == 1 {
                break;
            }
            chunk /= 2;
        }
    }
    // Shrink long literals inside the remaining statements.
    for i in 0..cur.len() {
        loop {
            let s = &cur[i];
            let shorter = shrink_once(s);
            match shorter {
                Some(sh) => {
                    let mut cand = cur.clone();
                    cand[i] = sh;
                    if same(&cand) {
                        cur = cand;
                    } else {
                        break;
                    }
                }
                None => break,
            }
            if Instant::now() > deadline {
                break;
            }
        }
    }
    cur
}

fn shrink_once(s: &str) -> Option<String> {
    // Halve the longest run of a repeated character, for example 'xxxx...'.
    let chars: Vec<char> = s.chars().collect();
    let (mut best, mut best_len, mut i) = (0, 0, 0);
    while i < chars.len() {
        let mut j = i;
        while j < chars.len() && chars[j] == chars[i] {
            j += 1;
        }
        if j - i > best_len {
            best = i;
            best_len = j - i;
        }
        i = j;
    }
    if best_len < 4 {
        return None;
    }
    let mut out: Vec<char> = chars[..best + best_len / 2].to_vec();
    out.extend_from_slice(&chars[best + best_len..]);
    Some(out.into_iter().collect())
}

fn save_finding(seed: u64, f: &Finding, ops: &[String]) -> PathBuf {
    let mut h: u64 = 1469598103934665603;
    for b in f.key().bytes() {
        h = (h ^ b as u64).wrapping_mul(1099511628211);
    }
    let file = findings_dir().join(format!("{:016x}.sql", h));
    let mut body = format!("-- seed {}\n-- {:?}\n", seed, f);
    for o in ops {
        body.push_str(o);
        body.push_str(";\n");
    }
    let _ = std::fs::write(&file, body);
    file
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

#[test]
fn sql_fuzz_no_panics_and_consistent_state() {
    install_hooks();
    let path = temp_path("main");

    if let Ok(replay) = std::env::var("SQUISHDB_FUZZ_REPLAY") {
        let text = std::fs::read_to_string(replay).unwrap();
        let ops = split_ops(&text);
        let r = run_ops(&ops, &path);
        println!("replay result: {:?}", r);
        assert!(r.is_ok(), "replay reproduced: {:?}", r);
        return;
    }

    let cases = env_u64("SQUISHDB_FUZZ_CASES", 60);
    let base = env_u64("SQUISHDB_FUZZ_SEED", 0x5EED);
    let steps = env_u64("SQUISHDB_FUZZ_STEPS", 60) as usize;
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut failures = Vec::new();
    let started = Instant::now();
    for c in 0..cases {
        let seed = base.wrapping_mul(1_000_003).wrapping_add(c);
        let (ops, r) = generate_and_run(seed, steps, &path);
        if let Err((at, f)) = r {
            let key = f.key();
            if seen.insert(key.clone()) {
                let small = minimize(ops[..=at.min(ops.len() - 1)].to_vec(), &key, &path);
                let file = save_finding(seed, &f, &small);
                eprintln!("FINDING {:?}\n  minimized to {} ops in {}", f, small.len(), file.display());
                failures.push(format!("{:?}", f));
            }
        }
        if c % 500 == 0 && c > 0 {
            eprintln!("{} cases in {:?}, {} distinct findings", c, started.elapsed(), seen.len());
        }
    }
    assert!(failures.is_empty(), "{} distinct findings:\n{}", failures.len(), failures.join("\n"));
}

fn split_ops(text: &str) -> Vec<String> {
    let mut ops = Vec::new();
    let mut cur = String::new();
    for line in text.lines() {
        if line.starts_with("-- ") && cur.is_empty() {
            continue;
        }
        cur.push_str(line);
        if line.ends_with(';') {
            cur.pop();
            ops.push(std::mem::take(&mut cur));
        } else {
            cur.push('\n');
        }
    }
    ops
}

/// Deeply nested input must return an error instead of overflowing the stack.
/// Runs in a child process because a stack overflow aborts the whole process.
/// Run with `cargo test --test sql_fuzz -- --ignored` until the parser limits depth.
#[test]
#[ignore = "known bug: about 800 nested parentheses overflow a 2 MiB thread stack"]
fn deeply_nested_sql_does_not_overflow_stack() {
    if let Ok(depth) = std::env::var("SQUISHDB_NEST_CHILD") {
        let depth: usize = depth.parse().unwrap();
        let path = temp_path("nest");
        let mut db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, x INTEGER); INSERT INTO t VALUES (1, 1);").unwrap();
        let shapes = [
            format!("SELECT {}1{} FROM t", "(".repeat(depth), ")".repeat(depth)),
            format!("SELECT {}x FROM t", "-".repeat(depth)),
            format!("SELECT x FROM t WHERE {}x = 1", "NOT ".repeat(depth)),
            format!("SELECT {}1{} FROM t", "CASE WHEN 1 THEN ".repeat(depth), " END".repeat(depth)),
            format!("SELECT x FROM t WHERE x IN {}SELECT x FROM t{}", "(SELECT x FROM t WHERE x IN (".repeat(depth / 8), "))".repeat(depth / 8)),
        ];
        let only: Option<usize> = std::env::var("SQUISHDB_NEST_SHAPE").ok().and_then(|v| v.parse().ok());
        for (i, s) in shapes.iter().enumerate() {
            if only.map_or(true, |o| o == i) {
                let _ = db.execute(s);
            }
        }
        drop(db);
        cleanup(&path);
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for depth in [1_000usize, 10_000, 100_000] {
        let out = std::process::Command::new(&exe)
            .args(["--exact", "deeply_nested_sql_does_not_overflow_stack", "--nocapture", "--test-threads=1", "--include-ignored"])
            .env("SQUISHDB_NEST_CHILD", depth.to_string())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "nesting depth {} crashed the process: {:?}\n{}",
            depth,
            out.status,
            String::from_utf8_lossy(&out.stderr).lines().filter(|l| l.contains("overflow") || l.contains("panicked")).collect::<Vec<_>>().join("\n")
        );
    }
}
