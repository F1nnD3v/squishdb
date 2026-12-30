use std::collections::HashMap;
use std::env;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use squishdb::pax::CompressionProfile;
use squishdb::types::{ColumnDef, ColumnType, Error, Result, Value};
use squishdb::{
    migrate_sqlite, migrate_sqlite_verified, Database, DbOptions, MigrateOptions, MigrationReport,
    QueryResult,
};

const MAX_STREAM_ITEM_BYTES: usize = 256 * 1024 * 1024; // 256 MiB safety cap
const IMPORT_BATCH_BYTES: usize = 16 * 1024 * 1024; // text and blob bytes per bulk_insert
const MAX_STREAM_IDENT_BYTES: usize = 65_536;
const MAX_STREAM_COLS: usize = 65_536;

fn print_usage() {
    eprintln!(
        "SquishDB v{}, a compressed single-file SQL database.",
        env!("CARGO_PKG_VERSION")
    );
    eprintln!();
    eprintln!("Usage:");
    eprintln!("  squishdb <file.sqdb>                                  Interactive SQL REPL");
    eprintln!("  squishdb <file.sqdb> -c \"<SQL>\"                       Execute SQL statement(s)");
    eprintln!("  squishdb stats <file.sqdb>                            Show storage, index & cache stats");
    eprintln!("  squishdb check <file.sqdb> [--full] [--json]          Verify a database or backup without changing it");
    eprintln!("  squishdb analyze <file.sqdb> [--table T] [--sample N] [--json]");
    eprintln!("                   [--advise [--seed N] [--where EXPR]] Suggest a CLUSTER BY key");
    eprintln!("                                                        Report storage bytes per column without changing the file");
    eprintln!("  squishdb optimize <file.sqdb> --target size|speed|balanced [--table T] [--query SQL]");
    eprintln!("                    [--sample N] [--seed N] [--out PLAN] [--json]");
    eprintln!("                                                        Plan a smaller or faster layout, change nothing");
    eprintln!("  squishdb optimize <file.sqdb> --apply PLAN [--json]   Rewrite the file as the reviewed plan says");
    eprintln!("  squishdb migrate <src.sqlite> <dst.sqdb> [--profile P] [--cluster tbl:c1,c2] [--threads N]");
    eprintln!("                   [--verify]                           Migrate SQLite 3 file directly to .sqdb");
    eprintln!("  squishdb import <file.sqdb> <src> --table T [--format F] [--delimiter C] [--no-header]");
    eprintln!("                  [--cluster c1,c2] [--profile P]       Import CSV, TSV, Parquet or Arrow IPC");
    eprintln!("  squishdb export <file.sqdb> <table> <dst> [--format F] [--delimiter C] [--no-header]");
    eprintln!("                                                        Export a table to CSV, TSV, Parquet or Arrow IPC");
    eprintln!("  squishdb import-bin <file.sqdb> [profile] [col1,col2] Bulk import (+ optional cluster keys)");
    eprintln!("  squishdb export-bin <file.sqdb> <table>               Exact lossless binary export");
    eprintln!("  squishdb bench-lookup <file.sqdb> < queries.sql       Measure query latency from stdin");
    eprintln!("  squishdb rpc <file.sqdb> [--readonly] [--profile P] [--sync-wal]");
    eprintln!("                                                        Persistent JSON-RPC over stdio");
    eprintln!();
    eprintln!("Profiles: fast | balanced (default) | max | none");
    eprintln!("Formats: csv | tsv | parquet | arrow (picked from the file extension unless --format is set)");
}

#[derive(Clone, Copy, PartialEq)]
enum FileFormat {
    Csv,
    Tsv,
    Parquet,
    Arrow,
}

fn parse_format(s: &str) -> Result<FileFormat> {
    match s.to_ascii_lowercase().as_str() {
        "csv" => Ok(FileFormat::Csv),
        "tsv" | "tab" => Ok(FileFormat::Tsv),
        "parquet" | "pq" => Ok(FileFormat::Parquet),
        "arrow" | "ipc" | "feather" | "arrows" => Ok(FileFormat::Arrow),
        other => Err(Error::InvalidData(format!(
            "Unknown format '{}' (expected: csv, tsv, parquet, arrow)",
            other
        ))),
    }
}

fn format_from_path(path: &Path) -> Result<FileFormat> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    parse_format(ext).map_err(|_| {
        Error::InvalidData(format!(
            "Cannot tell the format of '{}' from its extension, pass --format",
            path.display()
        ))
    })
}

fn parse_delimiter(s: &str) -> Result<u8> {
    match s {
        "\\t" | "tab" => Ok(b'\t'),
        _ if s.len() == 1 && s.is_ascii() => Ok(s.as_bytes()[0]),
        _ => Err(Error::InvalidData(format!(
            "Invalid --delimiter '{}' (expected one ASCII character or 'tab')",
            s
        ))),
    }
}

#[allow(dead_code)] // unused when every optional format is built in
fn feature_missing(name: &str) -> Error {
    Error::InvalidData(format!(
        "This squishdb build has no {} support, rebuild with `cargo build --release --features {}`",
        name,
        name.to_ascii_lowercase()
    ))
}

/// Options shared by `import` and `export`, parsed from `args[start..]`.
struct FileOpts {
    table: Option<String>,
    format: Option<FileFormat>,
    csv: squishdb::CsvOptions,
    delimiter_set: bool,
    profile: CompressionProfile,
}

fn parse_file_opts(args: &[String], allow_import_only: bool) -> Result<FileOpts> {
    let mut o = FileOpts {
        table: None,
        format: None,
        csv: squishdb::CsvOptions::default(),
        delimiter_set: false,
        profile: CompressionProfile::Balanced,
    };
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let takes_value = matches!(
            flag,
            "--table" | "--format" | "--delimiter" | "--cluster" | "--profile"
        );
        let value = if takes_value {
            i += 1;
            Some(args.get(i).ok_or_else(|| {
                Error::InvalidData(format!("Missing value for {}", flag))
            })?)
        } else {
            None
        };
        let import_only = matches!(flag, "--table" | "--cluster" | "--profile");
        if import_only && !allow_import_only {
            return Err(Error::InvalidData(format!("Unknown export option: '{}'", flag)));
        }
        match (flag, value) {
            ("--table", Some(v)) => o.table = Some(v.clone()),
            ("--format", Some(v)) => o.format = Some(parse_format(v)?),
            ("--delimiter", Some(v)) => {
                o.csv.delimiter = parse_delimiter(v)?;
                o.delimiter_set = true;
            }
            ("--cluster", Some(v)) => {
                o.csv.cluster_by = v
                    .split(',')
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty())
                    .collect()
            }
            ("--profile", Some(v)) => o.profile = parse_profile(v)?,
            ("--no-header", None) => o.csv.has_header = false,
            _ => {
                return Err(Error::InvalidData(format!(
                    "Unknown {} option: '{}'",
                    if allow_import_only { "import" } else { "export" },
                    flag
                )))
            }
        }
        i += 1;
    }
    Ok(o)
}

fn resolve_format(o: &mut FileOpts, path: &Path) -> Result<FileFormat> {
    let fmt = match o.format {
        Some(f) => f,
        None => format_from_path(path)?,
    };
    if fmt == FileFormat::Tsv && !o.delimiter_set {
        o.csv.delimiter = b'\t';
    }
    Ok(fmt)
}

fn check_format_support(fmt: FileFormat) -> Result<()> {
    match fmt {
        FileFormat::Csv | FileFormat::Tsv => Ok(()),
        #[cfg(feature = "arrow")]
        FileFormat::Arrow => Ok(()),
        #[cfg(not(feature = "arrow"))]
        FileFormat::Arrow => Err(feature_missing("Arrow")),
        #[cfg(feature = "parquet")]
        FileFormat::Parquet => Ok(()),
        #[cfg(not(feature = "parquet"))]
        FileFormat::Parquet => Err(feature_missing("Parquet")),
    }
}

/// The import is already committed, so a failed `VACUUM` must not look like a failed import.
fn warn_vacuum_failed(e: Error) {
    eprintln!("Warning: the import is committed, but VACUUM failed: {}", e);
}

fn run_import(db_path: &Path, src: &Path, args: &[String]) -> Result<()> {
    let mut o = parse_file_opts(args, true)?;
    let table = o
        .table
        .clone()
        .ok_or_else(|| Error::InvalidData("import needs --table <name>".into()))?;
    if table.trim().is_empty() {
        return Err(Error::InvalidData("Table name cannot be empty".into()));
    }
    let fmt = resolve_format(&mut o, src)?;
    check_format_support(fmt)?;
    let opts = DbOptions {
        compression: o.profile,
        ..DbOptions::default()
    };
    let mut db = Database::open_with_options(db_path, opts)?;
    let t0 = Instant::now();
    let report = match fmt {
        FileFormat::Csv | FileFormat::Tsv => squishdb::import_csv(&mut db, src, &table, &o.csv)?,
        #[cfg(feature = "arrow")]
        FileFormat::Arrow => squishdb::arrow_io::import_arrow(&mut db, src, &table, &o.csv.cluster_by)?,
        #[cfg(not(feature = "arrow"))]
        FileFormat::Arrow => return Err(feature_missing("Arrow")),
        #[cfg(feature = "parquet")]
        FileFormat::Parquet => {
            squishdb::arrow_io::import_parquet(&mut db, src, &table, &o.csv.cluster_by)?
        }
        #[cfg(not(feature = "parquet"))]
        FileFormat::Parquet => return Err(feature_missing("Parquet")),
    };
    if !o.csv.cluster_by.is_empty() && report.created_table {
        if let Err(e) = db.vacuum() {
            warn_vacuum_failed(e);
        }
    }
    let src_bytes = std::fs::metadata(src)?.len();
    let db_bytes = db.stats()?.db_file_bytes;
    let cols: Vec<String> = report
        .columns
        .iter()
        .map(|c| format!("{} {}", c.name, c.col_type.as_str()))
        .collect();
    println!(
        "Imported {} rows into '{}' ({}) in {:.2}s: source {} bytes, database {} bytes",
        report.rows,
        table,
        if report.created_table { "new table" } else { "existing table" },
        t0.elapsed().as_secs_f64(),
        src_bytes,
        db_bytes
    );
    println!("Columns: {}", cols.join(", "));
    Ok(())
}

fn run_export(db_path: &Path, table: &str, dst: &Path, args: &[String]) -> Result<()> {
    let mut o = parse_file_opts(args, false)?;
    if table.trim().is_empty() {
        return Err(Error::InvalidData("Table name cannot be empty".into()));
    }
    let fmt = resolve_format(&mut o, dst)?;
    check_format_support(fmt)?;
    let mut db = Database::open_readonly(db_path)?;
    if db.table_schema(table).is_none() {
        return Err(Error::Schema(format!("No such table: '{}'", table)));
    }
    let t0 = Instant::now();
    let rows = match fmt {
        FileFormat::Csv | FileFormat::Tsv => squishdb::export_csv_file(&mut db, table, dst, &o.csv)?,
        #[cfg(feature = "arrow")]
        FileFormat::Arrow => {
            squishdb::arrow_io::export_arrow_file(&mut db, table, dst)?
        }
        #[cfg(not(feature = "arrow"))]
        FileFormat::Arrow => return Err(feature_missing("Arrow")),
        #[cfg(feature = "parquet")]
        FileFormat::Parquet => {
            squishdb::arrow_io::export_parquet_file(&mut db, table, dst)?
        }
        #[cfg(not(feature = "parquet"))]
        FileFormat::Parquet => return Err(feature_missing("Parquet")),
    };
    println!(
        "Exported {} rows from '{}' to '{}' in {:.2}s ({} bytes)",
        rows,
        table,
        dst.display(),
        t0.elapsed().as_secs_f64(),
        std::fs::metadata(dst)?.len()
    );
    Ok(())
}

/// Exits with 2 on corruption and 3 on an incomplete check. An `Err` becomes exit code 1.
fn run_check(path: &Path, args: &[String]) -> Result<()> {
    let (mut full, mut json) = (false, false);
    for a in args {
        match a.as_str() {
            "--full" => full = true,
            "--json" => json = true,
            _ => return Err(Error::InvalidData(format!("Unknown check option: '{}'", a))),
        }
    }
    let report = squishdb::check_database(path, full)?;
    if json {
        println!("{}", report.to_json());
    } else {
        println!("{}", report);
    }
    match report.outcome().exit_code() {
        0 => Ok(()),
        code => std::process::exit(code),
    }
}

/// Exits with 2 if a page, chunk, or extent is damaged. An `Err` becomes exit code 1.
fn run_analyze(path: &Path, args: &[String]) -> Result<()> {
    let (mut table, mut sample, mut json) = (None, None, false);
    let (mut advise, mut advice) = (false, squishdb::advise::AdviseOptions::default());
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| Error::InvalidData(format!("Missing value for {}", flag)))
        };
        match flag.as_str() {
            "--table" => table = Some(value()?.as_str()),
            "--sample" => {
                let v = value()?;
                sample = Some(v.parse::<NonZeroUsize>().map_err(|_| {
                    Error::InvalidData(format!(
                        "Invalid --sample value: '{}' (expected a page count of 1 or more)",
                        v
                    ))
                })?);
            }
            "--advise" => advise = true,
            "--seed" => {
                let v = value()?;
                advice.seed = v
                    .parse()
                    .map_err(|_| Error::InvalidData(format!("Invalid --seed value: '{}'", v)))?;
            }
            "--where" => advice.predicates.push(value()?.clone()),
            "--json" => json = true,
            _ => return Err(Error::InvalidData(format!("Unknown analyze option: '{}'", flag))),
        }
    }
    if !advise && (advice.seed != 0 || !advice.predicates.is_empty()) {
        return Err(Error::InvalidData("--seed and --where need --advise".into()));
    }
    if table.is_none() && !advice.predicates.is_empty() {
        return Err(Error::InvalidData("--where needs --table".into()));
    }
    let report = if advise {
        advice.sample_pages = sample.map_or(0, NonZeroUsize::get);
        squishdb::analyze_database_with_advice(path, table, sample, &advice)?
    } else {
        squishdb::analyze_database(path, table, sample)?
    };
    if json {
        println!("{}", report.to_json());
    } else {
        println!("{}", report);
    }
    if !report.problems.is_empty() {
        std::process::exit(2);
    }
    Ok(())
}

/// Without `--apply` this only plans. `--apply` takes nothing but a plan file, so the rewrite is the
/// one that the user reviewed.
fn run_optimize(path: &Path, args: &[String]) -> Result<()> {
    use squishdb::optimize::{apply_to_database, plan_database, OptimizeOptions, OptimizePlan, Target};

    let (mut target, mut table, mut out, mut apply) = (None, None, None, None);
    let (mut queries, mut sample_pages, mut seed, mut json) = (Vec::new(), None, None, false);
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| Error::InvalidData(format!("Missing value for {}", flag)))
        };
        let number = |v: &String| {
            v.parse::<u64>()
                .map_err(|_| Error::InvalidData(format!("Invalid {} value: '{}'", flag, v)))
        };
        match flag.as_str() {
            "--target" => target = Some(Target::parse(value()?)?),
            "--table" => table = Some(value()?.clone()),
            "--query" => queries.push(value()?.clone()),
            "--sample" => {
                let v = value()?;
                let pages = v.parse::<NonZeroUsize>().map_err(|_| {
                    Error::InvalidData(format!("Invalid --sample value: '{}'", v))
                })?;
                sample_pages = Some(pages.get());
            }
            "--seed" => seed = Some(number(value()?)?),
            "--out" => out = Some(value()?),
            "--apply" => apply = Some(value()?),
            "--json" => json = true,
            _ => return Err(Error::InvalidData(format!("Unknown optimize option: '{}'", flag))),
        }
    }
    if let Some(file) = apply {
        let planning = target.is_some() || table.is_some() || out.is_some() || !queries.is_empty();
        if planning || sample_pages.is_some() || seed.is_some() {
            return Err(Error::InvalidData("--apply takes no option except --json".into()));
        }
        let plan = OptimizePlan::from_json(&std::fs::read_to_string(file)?)?;
        let report = apply_to_database(path, &plan)?;
        if json {
            println!("{}", report.to_json());
        } else {
            println!("{}", report);
        }
        return Ok(());
    }
    let options = OptimizeOptions {
        target: target.ok_or_else(|| {
            Error::InvalidData("optimize needs --target size|speed|balanced or --apply PLAN".into())
        })?,
        table,
        queries,
        sample_pages: sample_pages.unwrap_or(0),
        seed: seed.unwrap_or(0),
    };
    let plan = plan_database(path, &options)?;
    if let Some(file) = out {
        // `create_new` cannot overwrite a database or an earlier plan.
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(file)?;
        f.write_all(plan.to_json().as_bytes())?;
    }
    if json {
        println!("{}", plan.to_json());
        return Ok(());
    }
    println!("{}", plan);
    if plan.changes_layout() {
        match out {
            Some(file) => println!("To apply it: squishdb optimize {} --apply {}", path.display(), file),
            None => println!("To apply a plan, save it with --out PLAN and run optimize with --apply PLAN."),
        }
    }
    Ok(())
}

/// Returns true if `sql` has a top-level terminating `;` outside quotes and `--` / `/* ... */` comments.
fn has_complete_statement(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_block_comment = false;
    let mut last_non_ws = b'\0';
    while i < bytes.len() {
        let b = bytes[i];
        if in_block_comment {
            if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            last_non_ws = b;
        } else if b == b'"' {
            in_double = true;
            last_non_ws = b;
        } else if !b.is_ascii_whitespace() {
            last_non_ws = b;
        }
        i += 1;
    }
    !in_single && !in_double && !in_block_comment && last_non_ws == b';'
}

fn parse_profile(s: &str) -> Result<CompressionProfile> {
    match s.to_ascii_lowercase().as_str() {
        "fast" => Ok(CompressionProfile::Fast),
        "balanced" => Ok(CompressionProfile::Balanced),
        "max" => Ok(CompressionProfile::Max),
        "none" => Ok(CompressionProfile::None),
        other => Err(Error::InvalidData(format!(
            "Invalid compression profile '{}' (expected: fast, balanced, max, none)",
            other
        ))),
    }
}

fn print_query_results(results: &[QueryResult]) {
    for res in results {
        match res {
            QueryResult::Rows { columns, rows } => {
                println!("{}", columns.join(" | "));
                println!("{}", "-".repeat((columns.len() * 14).max(12)));
                for r in rows {
                    let line: Vec<String> = r.iter().map(|v| v.to_string()).collect();
                    println!("{}", line.join(" | "));
                }
                println!("({} rows)", rows.len());
            }
            QueryResult::Affected(n) => println!("OK ({} rows affected)", n),
            QueryResult::Message(m) => println!("{}", m),
        }
    }
}

fn run_repl(db_path: &Path) -> Result<()> {
    let mut db = Database::open(db_path)?;
    println!("SquishDB opened: {}", db_path.display());
    println!("Type SQL ending with ';', or '.stats', '.vacuum', '.tables', '.indexes', '.quit'");

    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut buffer = String::new();

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if buffer.is_empty() {
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.eq_ignore_ascii_case(".quit") || trimmed.eq_ignore_ascii_case(".exit") {
                break;
            }
            if trimmed.eq_ignore_ascii_case(".stats") {
                match db.stats() {
                    Ok(s) => println!("{}", s.format_report()),
                    Err(e) => eprintln!("Error: {}", e),
                }
                continue;
            }
            if trimmed.eq_ignore_ascii_case(".vacuum") {
                match db.vacuum() {
                    Ok(()) => println!("VACUUM complete."),
                    Err(e) => eprintln!("Error: {}", e),
                }
                continue;
            }
            if trimmed.eq_ignore_ascii_case(".tables") {
                println!("{}", db.table_names().join(", "));
                continue;
            }
            if trimmed.eq_ignore_ascii_case(".indexes") {
                println!("{}", db.index_names().join(", "));
                continue;
            }
        }
        buffer.push_str(&line);
        buffer.push('\n');
        if has_complete_statement(&buffer) {
            match db.execute(&buffer) {
                Ok(res) => print_query_results(&res),
                Err(e) => eprintln!("Error: {}", e),
            }
            buffer.clear();
            let _ = stdout.flush();
        }
    }
    if !buffer.trim().is_empty() {
        match db.execute(&buffer) {
            Ok(res) => print_query_results(&res),
            Err(e) => eprintln!("Error: {}", e),
        }
        let _ = stdout.flush();
    }
    if db.is_dirty() && !db.in_transaction() {
        db.checkpoint()?;
    }
    Ok(())
}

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
    /// `IMPORT_BATCH_BYTES` of them, so only its last one can take it far beyond that.
    fn has_huge_item(&self, num_cols: usize) -> bool {
        self.bytes.len() > self.rows.len() * num_cols * 9 + 2 * IMPORT_BATCH_BYTES
    }
}

/// Reads and checks the next rows of a stream, at most `max_rows`. They replace those in `raw`.
fn read_raw_batch<R: Read>(reader: &mut R, num_cols: usize, max_rows: u64, mut raw: RawBatch) -> Result<RawBatch> {
    let chunk_size = squishdb::pax::DEFAULT_PAGE_ROWS * 4;
    raw.bytes.clear();
    raw.rows.clear();
    let mut batch_bytes = 0;
    while (raw.rows.len() as u64) < max_rows && raw.rows.len() < chunk_size && batch_bytes < IMPORT_BATCH_BYTES {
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

fn run_import_bin(
    db_path: &Path,
    profile: CompressionProfile,
    cluster_by: Vec<String>,
) -> Result<()> {
    let mut opts = DbOptions::default();
    opts.compression = profile;
    let mut db = Database::open_with_options(db_path, opts)?;

    let mut reader = BufReader::with_capacity(1 << 20, io::stdin());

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

    let do_cluster = !cluster_by.is_empty();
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
    if do_cluster {
        if let ((), Some(e)) = db.import_atomically_compacted(load)? {
            warn_vacuum_failed(e);
        }
    } else {
        db.import_atomically(load)?;
    }
    Ok(())
}

fn run_export_bin(db_path: &Path, table_name: &str) -> Result<()> {
    let db = Database::open_readonly(db_path)?;
    let rows = db.count_rows(table_name)?;

    let stdout = io::stdout();
    let mut w = BufWriter::with_capacity(1 << 20, stdout.lock());
    w.write_all(&rows.to_le_bytes())?;
    let mut written = 0;
    db.scan_batches(table_name, |batch| {
        written += batch.len() as u64;
        for r in batch {
            for v in &r.values {
                match v {
                    Value::Null => w.write_all(&[0u8])?,
                    Value::Integer(i) => {
                        w.write_all(&[1u8])?;
                        w.write_all(&(*i as u64).to_le_bytes())?;
                    }
                    Value::Real(f) => {
                        w.write_all(&[2u8])?;
                        w.write_all(&f.to_bits().to_le_bytes())?;
                    }
                    Value::Text(s) => {
                        let len = u32::try_from(s.len()).map_err(|_| {
                            Error::InvalidData("Exported text value exceeds 4 GiB binary limit".into())
                        })?;
                        w.write_all(&[3u8])?;
                        w.write_all(&len.to_le_bytes())?;
                        w.write_all(s.as_bytes())?;
                    }
                    Value::Blob(b) => {
                        let len = u32::try_from(b.len()).map_err(|_| {
                            Error::InvalidData("Exported blob value exceeds 4 GiB binary limit".into())
                        })?;
                        w.write_all(&[4u8])?;
                        w.write_all(&len.to_le_bytes())?;
                        w.write_all(b)?;
                    }
                }
            }
        }
        Ok(())
    })?;
    if written != rows {
        return Err(Error::Corruption(format!(
            "Table '{}' has {} rows, but its catalog says {}",
            table_name, written, rows
        )));
    }
    w.flush()?;
    Ok(())
}

fn run_bench_lookup(db_path: &Path) -> Result<()> {
    let mut db = Database::open(db_path)?;
    let stdin = io::stdin();
    let mut queries = Vec::new();
    for line_res in stdin.lock().lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            queries.push(trimmed.to_string());
        }
    }

    let t0 = Instant::now();
    let mut total_rows = 0usize;
    for q in &queries {
        let res = db.execute(q)?;
        for r in res {
            if let QueryResult::Rows { rows, .. } = r {
                total_rows += rows.len();
            }
        }
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let stats = db.stats()?;
    println!(
        "{{\"queries\":{},\"matched_rows\":{},\"elapsed_ms\":{:.3},\"avg_ms\":{:.4},\"cache_hits\":{},\"cache_misses\":{}}}",
        queries.len(),
        total_rows,
        elapsed_ms,
        if queries.is_empty() {
            0.0
        } else {
            elapsed_ms / (queries.len() as f64)
        },
        stats.cache_hits,
        stats.cache_misses
    );
    Ok(())
}

fn print_migration(rep: &MigrationReport, t0: Instant) {
    let ratio = if rep.sqdb_bytes > 0 {
        (rep.sqlite_bytes as f64) / (rep.sqdb_bytes as f64)
    } else {
        1.0
    };
    println!(
        "Migrated {} tables, {} indexes, {} rows in {:.2}s: {} bytes -> {} bytes ({:.2}x smaller)",
        rep.tables_migrated,
        rep.indexes_migrated,
        rep.total_rows,
        t0.elapsed().as_secs_f64(),
        rep.sqlite_bytes,
        rep.sqdb_bytes,
        ratio
    );
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_usage();
        std::process::exit(1);
    }

    let res = match args[1].as_str() {
        "stats" => {
            if args.len() != 3 {
                print_usage();
                std::process::exit(1);
            }
            Database::open_readonly(&args[2]).and_then(|db| {
                println!("{}", db.stats()?.format_report());
                Ok(())
            })
        }
        "check" => {
            if args.len() < 3 {
                print_usage();
                std::process::exit(1);
            }
            run_check(Path::new(&args[2]), &args[3..])
        }
        "optimize" => {
            if args.len() < 3 {
                print_usage();
                std::process::exit(1);
            }
            run_optimize(Path::new(&args[2]), &args[3..])
        }
        "analyze" => {
            if args.len() < 3 {
                print_usage();
                std::process::exit(1);
            }
            run_analyze(Path::new(&args[2]), &args[3..])
        }
        "migrate" | "import-sqlite" => {
            if args.len() < 4 {
                print_usage();
                std::process::exit(1);
            }
            let src = Path::new(&args[2]);
            let dst = Path::new(&args[3]);
            let mut mopts = MigrateOptions::default();
            let mut cluster_map: HashMap<String, Vec<String>> = HashMap::new();
            let mut verify = false;
            let mut parse_err: Option<Error> = None;
            let mut i = 4;
            while i < args.len() {
                match args[i].as_str() {
                    "--profile" => {
                        if i + 1 >= args.len() {
                            parse_err = Some(Error::InvalidData("Missing value for --profile".into()));
                            break;
                        }
                        match parse_profile(&args[i + 1]) {
                            Ok(p) => mopts.compression = p,
                            Err(e) => {
                                parse_err = Some(e);
                                break;
                            }
                        }
                        i += 1;
                    }
                    "--verify" => verify = true,
                    "--threads" => {
                        if i + 1 >= args.len() {
                            parse_err = Some(Error::InvalidData("Missing value for --threads".into()));
                            break;
                        }
                        match args[i + 1].parse::<usize>() {
                            Ok(n) => mopts.parallel_workers = n,
                            Err(_) => {
                                parse_err = Some(Error::InvalidData(format!(
                                    "Invalid --threads value: '{}'",
                                    args[i + 1]
                                )));
                                break;
                            }
                        }
                        i += 1;
                    }
                    "--cluster" => {
                        if i + 1 >= args.len() {
                            parse_err = Some(Error::InvalidData("Missing value for --cluster".into()));
                            break;
                        }
                        if let Some((tbl, cols)) = args[i + 1].split_once(':') {
                            let list: Vec<String> = cols
                                .split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect();
                            if tbl.trim().is_empty() || list.is_empty() {
                                parse_err = Some(Error::InvalidData(format!(
                                    "Invalid --cluster spec '{}' (expected table:col1,col2)",
                                    args[i + 1]
                                )));
                                break;
                            }
                            cluster_map.insert(tbl.trim().to_ascii_lowercase(), list);
                        } else {
                            parse_err = Some(Error::InvalidData(format!(
                                "Invalid --cluster spec '{}' (expected table:col1,col2)",
                                args[i + 1]
                            )));
                            break;
                        }
                        i += 1;
                    }
                    unknown => {
                        parse_err = Some(Error::InvalidData(format!(
                            "Unknown migrate option: '{}'",
                            unknown
                        )));
                        break;
                    }
                }
                i += 1;
            }
            if let Some(e) = parse_err {
                Err(e)
            } else {
                mopts.cluster_by = cluster_map;
                let t0 = Instant::now();
                if verify {
                    migrate_sqlite_verified(src, dst, mopts).map(|rep| {
                        print_migration(&rep.migration, t0);
                        println!("{}", rep);
                        match rep.outcome().exit_code() {
                            0 => {}
                            code => std::process::exit(code),
                        }
                    })
                } else {
                    migrate_sqlite(src, dst, mopts).map(|rep| print_migration(&rep, t0))
                }
            }
        }
        "import" => {
            if args.len() < 4 {
                print_usage();
                std::process::exit(1);
            }
            run_import(Path::new(&args[2]), Path::new(&args[3]), &args[4..])
        }
        "export" => {
            if args.len() < 5 {
                print_usage();
                std::process::exit(1);
            }
            run_export(Path::new(&args[2]), &args[3], Path::new(&args[4]), &args[5..])
        }
        "import-bin" => {
            if args.len() < 3 || args.len() > 5 {
                print_usage();
                std::process::exit(1);
            }
            let profile_res = match args.get(3) {
                Some(s) => parse_profile(s),
                None => Ok(CompressionProfile::Balanced),
            };
            let cluster_by = args
                .get(4)
                .map(|s| {
                    s.split(',')
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            profile_res.and_then(|profile| run_import_bin(Path::new(&args[2]), profile, cluster_by))
        }
        "export-bin" => {
            if args.len() != 4 {
                print_usage();
                std::process::exit(1);
            }
            run_export_bin(Path::new(&args[2]), &args[3])
        }
        "bench-lookup" => {
            if args.len() != 3 {
                print_usage();
                std::process::exit(1);
            }
            run_bench_lookup(Path::new(&args[2]))
        }
        "rpc" => {
            if args.len() < 3 {
                print_usage();
                std::process::exit(1);
            }
            let db_path = &args[2];
            let mut readonly = false;
            let mut opts = DbOptions::default();
            let mut parse_err: Option<Error> = None;
            let mut i = 3;
            while i < args.len() {
                match args[i].as_str() {
                    "--readonly" => readonly = true,
                    "--sync-wal" => opts.sync_wal = true,
                    "--profile" => {
                        if i + 1 >= args.len() {
                            parse_err = Some(Error::InvalidData("Missing value for --profile".into()));
                            break;
                        }
                        match parse_profile(&args[i + 1]) {
                            Ok(p) => opts.compression = p,
                            Err(e) => {
                                parse_err = Some(e);
                                break;
                            }
                        }
                        i += 1;
                    }
                    unknown => {
                        parse_err = Some(Error::InvalidData(format!(
                            "Unknown rpc option: '{}'",
                            unknown
                        )));
                        break;
                    }
                }
                i += 1;
            }
            if let Some(e) = parse_err {
                Err(e)
            } else {
                let db_res = if readonly {
                    Database::open_readonly(db_path)
                } else {
                    Database::open_with_options(db_path, opts)
                };
                db_res.and_then(squishdb::rpc::run_rpc_loop)
            }
        }
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        "-V" | "--version" | "version" => {
            println!("squishdb {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        db_file => {
            if args.get(2).map(|s| s.as_str()) == Some("-c") {
                if args.len() < 4 {
                    print_usage();
                    std::process::exit(1);
                }
                Database::open(db_file).and_then(|mut db| {
                    let out = db.execute(&args[3])?;
                    print_query_results(&out);
                    if db.is_dirty() && !db.in_transaction() {
                        db.checkpoint()?;
                    }
                    Ok(())
                })
            } else {
                run_repl(Path::new(db_file))
            }
        }
    };

    if let Err(e) = res {
        eprintln!("Error: {}", e);
        std::process::exit(1);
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
