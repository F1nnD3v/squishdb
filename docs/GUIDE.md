# SquishDB installation and usage guide

Version `v0.5.0-alpha.3` (`SQSHDB05` PAX-v4 format with automatic forward migration from `SQSHDB04`).

## Prerequisites and installation

SquishDB compiles as pure Rust with three crate dependencies (`brotli`, `flate2`, `crc32fast`) and no C toolchain. Install Rust 1.75 or newer from [rustup.rs](https://rustup.rs).

### Install the CLI with Cargo

```bash
cargo install --git https://github.com/F1nnD3v/squishdb
```

Run `squishdb` with no arguments to confirm the binary is on your `PATH`.

### Build from source

```bash
git clone https://github.com/F1nnD3v/squishdb.git
cd squishdb
cargo build --release
```

Cargo writes the release binary to `./target/release/squishdb` on Linux and macOS, or `.\target\release\squishdb.exe` on Windows.

### Use as a Rust dependency

Add this line to `Cargo.toml`:

```toml
[dependencies]
squishdb = { git = "https://github.com/F1nnD3v/squishdb" }
```

## CLI and REPL

```text
squishdb <file.sqdb>                                  Interactive SQL REPL
squishdb <file.sqdb> -c "<SQL>"                       Execute SQL statement(s)
squishdb stats <file.sqdb>                            Show storage, index & cache stats
squishdb analyze <file.sqdb> [--table T] [--sample N] [--json]
                                                      Report storage bytes per column without changing the file
squishdb migrate <src.sqlite> <dst.sqdb> [--profile P] [--cluster tbl:c1,c2] [--threads N]
                                                      Migrate SQLite 3 database directly to .sqdb
squishdb import <file.sqdb> <src> --table T [--format F] [--delimiter C] [--no-header]
                [--cluster c1,c2] [--profile P]       Import CSV, TSV, Parquet or Arrow IPC
squishdb export <file.sqdb> <table> <dst> [--format F] [--delimiter C] [--no-header]
                                                      Export a table to CSV, TSV, Parquet or Arrow IPC
squishdb import-bin <file.sqdb> [profile] [col1,col2] Bulk import (+ optional cluster keys)
squishdb export-bin <file.sqdb> <table>               Exact lossless binary export
squishdb bench-lookup <file.sqdb> < queries.sql       Measure query latency from stdin
squishdb rpc <file.sqdb> [--readonly] [--profile P] [--sync-wal]
                                                      Persistent JSON-RPC over stdio
```

Compression profiles are `fast`, `balanced` (default), `max`, and `none`.

### Interactive REPL

Open or create a database file:

```bash
squishdb demo.sqdb
```

The REPL accumulates multi-line input until it sees a top-level semicolon `;`. Semicolons inside single-quoted strings, double-quoted identifiers, or `--` comments do not trigger execution.

```sql
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    email TEXT UNIQUE NOT NULL,
    plan TEXT DEFAULT 'free',
    created_at INTEGER NOT NULL
) CLUSTER BY (plan, created_at);

INSERT INTO users (id, email, created_at) VALUES (1, 'alice@example.com', 1700000000);
INSERT INTO users VALUES (2, 'bob@example.com', 'pro', 1700000100);

SELECT id, email, plan FROM users ORDER BY id;
```

Dot commands inside the REPL:

| Command | Action |
|---|---|
| `.tables` | List tables, columns, row counts, and `CLUSTER BY` keys |
| `.indexes` | List secondary indexes and their on-disk sizes |
| `.stats` | Print storage, compression ratio, WAL, index, and cache stats |
| `.vacuum` | Rebuild pages to reclaim deleted slots and re-cluster rows |
| `.quit`, `.exit` | Checkpoint dirty changes outside an open transaction, then exit |

### One-shot SQL and diagnostics

Pass one or more semicolon-separated statements with `-c`:

```bash
squishdb demo.sqdb -c "SELECT plan, COUNT(*) AS n FROM users GROUP BY plan ORDER BY n DESC;"
```

Inspect file size, WAL size, per-table compression ratio, index size, and cache hit rate:

```bash
squishdb stats demo.sqdb
```

### Storage per column

`squishdb analyze` shows which columns, indexes, and overhead take the space:

```bash
squishdb analyze market.sqdb                              # page headers only
squishdb analyze market.sqdb --table ticks --sample 4     # decode 4 pages for codecs and text sizes
squishdb analyze market.sqdb --table ticks --json
```

This is the output of the second command on a synthetic file with 1,000,000 ticks, clustered by `symbol, ts`:

```text
Result: complete
Format: v5, generation 4
File: 14428008 bytes
  superblocks                     1024
  catalog                       352247
  table pages                  9345864
  index blocks                 4381681
  free until VACUUM             347192
  after last checkpoint              0
  unattributed                       0
Catalog before compression: 358643 bytes
WAL: 0 bytes in a separate file, 0 bytes unread

Table 'ticks': 1000000 live rows (0 buffered), 0 deleted slots, 62 pages
  Sample: 4 of 62 pages decoded, ~ marks an estimate
  bytes per column             logical       encoded        stored
  rowid INTEGER                8000000        881380        591665  brotli 62, codec 2=delta_bitpack 3, codec 3=delta_varint 1
  ts INTEGER                   8000000       1869257       1726167  brotli 62, codec 2=delta_bitpack 3, codec 3=delta_varint 1
  symbol TEXT                 ~6000000           612           612  none 62, codec 0=constant 3, codec 1=dictionary_front_coded 1
  bid REAL                     8000000        643853        422289  brotli 62, codec 1=scaled_decimal 4
  volume INTEGER               8000000       1125248       1125248  none 62, codec 1=for_bitpack 4
  note TEXT                  ~14886596      15219168       5475544  brotli 62, codec 2=raw_split 4
  page headers                                                4339
  unreadable pages                                               0
  unattributed                                                   0
  total page bytes                                         9345864
  Index 'ticks_ts' (btree): 5991452 encoded bytes, 4381681 stored bytes, 245 blocks, 1000000 entries, 0 buffered entries
```

The `note` column and the index on `ts` take 9.86 MB of this 14.43 MB file.

The report has three sizes per column:

- `logical` is the size of the stored values. INTEGER and REAL count 8 bytes, TEXT and BLOB their byte length, and NULL 0 bytes.
- `encoded` is the size after the column codec.
- `stored` is the size in the file, after Brotli or Deflate. The words after it count chunks per secondary compression and, with `--sample`, sampled chunks per inner codec with its on-disk ID.

All three include deleted slots, because their values stay in the page until it is rewritten.

These rules separate a measured zero from a missing figure:

- Encoded and stored sizes, page headers, and all file totals are exact. The parts of the file add up to the measured file size, and any difference is under `unattributed`.
- Page headers do not record TEXT and BLOB lengths. Without a sample their logical size is `unknown` (JSON `null`). With a sample it is an estimate, marked `~` in text and `"logical_basis":"estimated"` in JSON. It is exact if the sample decodes every page.
- Codec counts cover the sampled chunks only. Without a sample, JSON has `"sampled_codecs":null`.
- An `INTEGER PRIMARY KEY` column shows `in_rowids`, because the `rowid` chunks hold its values.
- Pages written before `ALTER TABLE ... ADD COLUMN` have no chunk for the new column. The report counts them as `absent from N older pages`.
- An unreadable page appears under `Problem` and in `unreadable pages`. Its table is marked `PARTIAL` (`"column_figures":"partial"`). If no page is readable, the column sizes are `unknown`.

`free until VACUUM` holds superseded pages, index blocks, and catalogs. Rows that are only in the WAL count as `buffered` and have no page bytes yet. `unread` WAL bytes come after the last valid frame, and no figure includes their rows. The `-mvcc.log` and lock sidecars are not part of the report. With `--table`, the file totals still cover the whole database.

The JSON object starts with `"analyze_version":1`. The number goes up when a field changes meaning or goes away.

| Exit code | JSON `result` | Meaning |
|---|---|---|
| 0 | `complete` | No damage found in the data that the report read |
| 1 | none, the error goes to stderr | No report: wrong arguments, missing file or table, a damaged newest catalog, or a writer holds the lock |
| 2 | `corrupt` | The report is printed, and `problems` names each damaged page, column, or overlap |

`analyze` opens the file read-only. It never checkpoints, never upgrades an older format, and creates the same lock sidecars as `stats`. A `SharedDatabase` can keep committing while it runs.

The default mode reads one header per page, so its runtime grows with the page count and not with the row count. `--sample N` also decodes up to N evenly spaced pages per table. Memory holds the catalog, the replayed WAL, and one column chunk at a time. On the file above, with a warm file cache in a 4-core Linux container:

| Command | Time | Peak memory |
|---|---:|---:|
| `analyze` | 5 ms | 5.7 MB |
| `analyze --sample 4` | 13 ms | 6.7 MB |
| `analyze --sample 1000` (all 62 pages) | 110 ms | 6.5 MB |

A large WAL needs more of both, because the report replays it in memory as every open does.

### Query latency

Benchmark newline-delimited queries in a single process without startup overhead:

```bash
squishdb bench-lookup demo.sqdb < queries.sql
```

### Importing and exporting files

Load CSV, TSV, Parquet, or Arrow IPC files into a new or existing table with `squishdb import`, and write any table back out with `squishdb export`:

```bash
squishdb import market.sqdb quotes.csv --table quotes --cluster symbol,ts
squishdb import market.sqdb fills.tsv --table fills --no-header --profile max
squishdb export market.sqdb quotes quotes-copy.csv
squishdb export market.sqdb quotes quotes.parquet
```

SquishDB picks the format from the file extension (`.csv`, `.tsv`, `.parquet`, `.pq`, `.arrow`, `.feather`, `.ipc`). Pass `--format csv|tsv|parquet|arrow` to override the extension. Use `--delimiter <char>` (or `--delimiter tab`) to set a custom field separator and `--no-header` for headerless CSV or TSV files.

When importing into a new table from CSV or TSV, SquishDB infers `INTEGER`, `REAL`, or `TEXT` per column and keeps zero-padded strings (`01234`) and leading-plus strings (`+14155550199`) as `TEXT`. Create the table first to enforce your own schema. Empty unquoted fields import as `NULL`, quoted empty strings (`""`) import as empty `TEXT`, and `BLOB` values use the `\x` hex form.

CSV and TSV work in the default build with no extra crates. Parquet and Arrow IPC require optional Cargo features:

```bash
cargo build --release --features arrow         # Arrow IPC only
cargo build --release --features parquet       # Parquet and Arrow IPC
cargo build --release --features parquet-zstd  # adds Zstd Parquet pages (needs a C compiler)
```

## Using SquishDB in Rust

### Opening a database

```rust
use squishdb::{Database, DbOptions};
use squishdb::pax::CompressionProfile;

// Default: Balanced compression, 16,384 rows per page, buffered WAL
let mut db = Database::open("data.sqdb")?;

// Strict durability, higher compression, and 4 parallel query workers
let opts = DbOptions {
    page_rows: 16_384,
    compression: CompressionProfile::Max,
    sync_wal: true,
    auto_checkpoint_rows: 32_768,
    cache_pages: 64,
    index_cache_blocks: 64,
    parallel_workers: 4,
};
let mut durable_db = Database::open_with_options("durable.sqdb", opts)?;

// Shared read-only connection (multiple readers can open the same file at once)
let mut ro_db = Database::open_readonly("data.sqdb")?;

// Multi-threaded and cross-process multi-writer MVCC engine
let shared = squishdb::SharedDatabase::open("concurrent.sqdb")?;
let mut conn = shared.connect();
```

### Running queries

```rust
use squishdb::{Database, QueryResult};
use squishdb::types::Value;

let mut db = Database::open("shop.sqdb")?;

db.execute(
    "CREATE TABLE orders (
        id INTEGER PRIMARY KEY,
        customer TEXT NOT NULL,
        total REAL NOT NULL
     );
     CREATE INDEX idx_customer ON orders(customer);
     INSERT INTO orders VALUES (1, 'alice', 29.50), (2, 'bob', 120.00), (3, 'alice', 15.25);",
)?;

let results = db.execute(
    "SELECT customer, COUNT(*) AS cnt, SUM(total) AS spent
     FROM orders
     GROUP BY customer
     ORDER BY spent DESC;",
)?;

for res in results {
    match res {
        QueryResult::Rows { columns, rows } => {
            println!("Columns: {:?}", columns);
            for row in rows {
                if let [Value::Text(cust), Value::Integer(cnt), Value::Real(spent)] = row.as_slice() {
                    println!("{cust}: {cnt} orders, ${spent:.2}");
                }
            }
        }
        QueryResult::Affected(n) => println!("{n} rows affected"),
        QueryResult::Message(msg) => println!("{msg}"),
    }
}
```

### Bulk inserts

Single-row `INSERT` statements with `sync_wal = true` hit disk on every call. For large loads, batch rows inside a transaction or call `bulk_insert` to stream straight into compressed PAX-v4 pages:

```rust
use squishdb::Database;
use squishdb::types::Value;

let mut db = Database::open("metrics.sqdb")?;
db.execute("CREATE TABLE metrics (ts INTEGER, host TEXT, cpu REAL) CLUSTER BY (host, ts);")?;

// Crash-safe batched WAL write
db.begin()?;
let batch: Vec<Vec<Value>> = (0..10_000)
    .map(|i| vec![Value::Integer(1700000000 + i), Value::Text("web-01".into()), Value::Real(0.42)])
    .collect();
db.insert_batch("metrics", batch)?;
db.commit()?;
db.checkpoint()?;

// Direct PAX-v4 bulk load (fastest for initial ingestion)
let bulk: Vec<Vec<Value>> = (10_000..50_000)
    .map(|i| vec![Value::Integer(1700000000 + i), Value::Text("web-02".into()), Value::Real(0.35)])
    .collect();
db.bulk_insert("metrics", bulk)?;
```

### Stats and backups in Rust

```rust
let stats = db.stats()?;
println!("{}", stats.format_report());

let sample = std::num::NonZeroUsize::new(4); // decode up to 4 pages per table, or None
let report = squishdb::analyze_database("metrics.sqdb", Some("metrics"), sample)?;
println!("{}", report); // or report.to_json()

db.backup_to("metrics-backup.sqdb")?;
```

## SQL reference

### Data types

| SQL type names | Internal type | Notes |
|---|---|---|
| `INTEGER`, `INT`, `BIGINT`, `SMALLINT`, `TINYINT`, `BOOLEAN`, `BOOL` | `i64` | `TRUE` is `1`, `FALSE` is `0` |
| `REAL`, `FLOAT`, `DOUBLE`, `NUMERIC`, `DECIMAL` | `f64` | Bit-exact round-trip |
| `TEXT`, `VARCHAR`, `CHAR`, `STRING`, `CLOB` | UTF-8 `String` | Escape single quotes as `''` |
| `BLOB`, `BYTES`, `BINARY`, `VARBINARY` | `Vec<u8>` | Hex literals like `X'DEADBEEF'` |

### DDL

```sql
CREATE TABLE [IF NOT EXISTS] name (
    id INTEGER PRIMARY KEY [AUTOINCREMENT],
    parent_id INTEGER REFERENCES parents(id) ON DELETE CASCADE ON UPDATE RESTRICT,
    code TEXT UNIQUE NOT NULL,
    status TEXT DEFAULT 'active',
    score REAL CHECK (score >= 0.0),
    CONSTRAINT chk_score CHECK (score <= 100.0),
    FOREIGN KEY (parent_id) REFERENCES parents(id) ON DELETE SET NULL
) [CLUSTER BY (col1, col2)];

-- Metadata-only column add; older pages fill the default or NULL lazily on read
ALTER TABLE name ADD [COLUMN] extra_col INTEGER DEFAULT 0 CHECK (extra_col >= 0);

-- Drop or rename columns (updates CHECK, FOREIGN KEY, CLUSTER BY, and index metadata)
ALTER TABLE name DROP [COLUMN] [IF EXISTS] extra_col;
ALTER TABLE name RENAME [COLUMN] old_col TO new_col;

-- Change clustering keys for the next VACUUM
ALTER TABLE name CLUSTER BY (status, id);

-- Single-column or composite B-tree (default) and optional HASH indexes
CREATE [UNIQUE] INDEX [IF NOT EXISTS] idx_name ON table_name [USING BTREE|HASH] (col1 [ASC|DESC], col2 [ASC|DESC]);
DROP INDEX [IF EXISTS] idx_name;
DROP TABLE [IF EXISTS] table_name;
```

### Queries

```sql
WITH active_orders AS (
    SELECT user_id, amount
    FROM orders
    WHERE status = 'paid'
)
SELECT
    u.country,
    u.name,
    o.amount,
    ROW_NUMBER() OVER (PARTITION BY u.country ORDER BY o.amount DESC) AS rnk,
    SUM(o.amount) OVER (PARTITION BY u.country ORDER BY o.amount DESC) AS running_total
FROM users AS u
LEFT JOIN active_orders AS o ON u.id = o.user_id
WHERE u.id IN (SELECT user_id FROM active_orders)
ORDER BY u.country ASC, o.amount DESC
LIMIT 50 OFFSET 0;
```

Supported query syntax:

- `SELECT [DISTINCT]`, column and table aliases, qualified wildcards (`t.*`), and quoted identifiers (`"a""b"`).
- `INNER JOIN` and `LEFT [OUTER] JOIN` with cost-based join reordering, single-table predicate pushdown, multi-column smaller-side hash join, and nested-loop fallback. `RIGHT`, `FULL`, `CROSS`, and `NATURAL` joins return an explicit error.
- `WHERE` with 3-valued `NULL` logic: `AND`, `OR`, `NOT`, `IS [NOT] NULL`, `[NOT] BETWEEN`, `[NOT] IN (...)`, `[NOT] IN (SELECT ...)`, `[NOT] LIKE`, and `CASE WHEN ... THEN ... ELSE ... END`.
- Single-column and multi-column vectorized `GROUP BY`, `HAVING`, `COUNT(*)`, `COUNT([DISTINCT] expr)`, `SUM`, `AVG`, `MIN`, and `MAX`. `GROUP BY` also takes expressions and `SELECT` aliases.
- Time-series functions `TIME_BUCKET`, `NOW`, `FIRST`, and `LAST`. See [Time series](#time-series).
- `INSERT INTO t [(cols)] SELECT ...`.
- Window functions: `ROW_NUMBER()`, `RANK()`, `COUNT(*) OVER (...)`, `SUM(...) OVER (...)`, and `AVG(...) OVER (...)` with SQL `RANGE` peer-tie semantics when `ORDER BY` is present.
- `ORDER BY ... [ASC|DESC]`, `LIMIT`, and `OFFSET`.
- `EXPLAIN <SELECT>` to print the execution plan and pruning counts.
- `PRAGMA STATS;` to print the storage and cache report.

### Time series

SquishDB stores timestamps as `INTEGER` Unix time. Pick one unit per column (seconds, milliseconds, microseconds, or nanoseconds) and pass it to the functions below. Seconds is the default.

```sql
CREATE TABLE ticks (ts INTEGER NOT NULL, price REAL, volume INTEGER) CLUSTER BY (ts);

-- 1-minute OHLC candles from millisecond ticks
SELECT TIME_BUCKET('1m', ts, 'ms') AS bucket,
       FIRST(price, ts) AS open,
       MAX(price)       AS high,
       MIN(price)       AS low,
       LAST(price, ts)  AS close,
       SUM(volume)      AS volume
FROM ticks
GROUP BY bucket
ORDER BY bucket;

-- Store the rollup in its own table
CREATE TABLE candles_1m (bucket INTEGER PRIMARY KEY, open REAL, high REAL, low REAL, close REAL, volume INTEGER);
INSERT INTO candles_1m
SELECT TIME_BUCKET('1m', ts, 'ms') AS b, FIRST(price, ts), MAX(price), MIN(price), LAST(price, ts), SUM(volume)
FROM ticks WHERE ts >= ? GROUP BY b;

-- Keep 30 days of raw ticks
DELETE FROM ticks WHERE ts < NOW('ms') - 30 * 86400000;
```

| Function | Result |
|---|---|
| `TIME_BUCKET(width, ts [, unit])` | Start of the bucket that holds `ts`, as an `INTEGER` in the same unit. `width` is an integer in `ts` units or a duration string. Buckets align to 1970-01-01 and round toward negative infinity. |
| `NOW([unit])` | Current Unix time as an `INTEGER`. |
| `FIRST(value, ts)` | `value` from the row with the smallest non-`NULL` `ts`. On a tie, the first row in scan order wins. |
| `LAST(value, ts)` | `value` from the row with the largest non-`NULL` `ts`. On a tie, the last row in scan order wins. |

Scan order is insertion order while rows remain in the hot buffer. Page flushes during `bulk_insert` and `CHECKPOINT` sort each flushed batch by the table's `CLUSTER BY` keys, and `VACUUM` re-sorts the entire table by those keys.

Units are `'s'`, `'ms'`, `'us'`, and `'ns'`. Duration strings take a whole number and a unit: `ns`, `us`, `ms`, `s`, `m`, `h`, `d`, or `w`, and the long forms `seconds`, `minutes`, `hours`, `days`, and `weeks`. `'5m'`, `'15 minutes'`, and `'1 hour'` all work. Months and years return an error because their length varies.

`GROUP BY` accepts a `SELECT` alias such as `bucket`. A real column with the same name takes precedence over the alias. `INSERT INTO t [(cols)] SELECT ...` runs the `SELECT` to completion before the first insert, so it can read from its own target table.

Grouping by `TIME_BUCKET` uses the hash aggregate path, not the vectorized `GROUP BY`. Empty buckets do not appear in the output.

### Transactions and maintenance

```sql
BEGIN [TRANSACTION];
UPDATE users SET plan = 'pro' WHERE id IN (SELECT user_id FROM upgrades);
SAVEPOINT sp1;
DELETE FROM logs WHERE ts < 1700000000;
ROLLBACK [TRANSACTION] TO [SAVEPOINT] sp1;
RELEASE [SAVEPOINT] sp1;
COMMIT [TRANSACTION];   -- or ROLLBACK [TRANSACTION];

SET max_parallel_workers = 4;      -- configure parallel scan / GROUP BY workers
PRAGMA foreign_keys = ON;          -- toggle foreign key enforcement (ON by default)
PRAGMA format_version;             -- inspect on-disk format version (5)

CHECKPOINT;                        -- flush WAL and hot buffers into PAX-v4 pages
VACUUM;                            -- reclaim deleted slots and re-cluster all tables
VACUUM readings SORT BY device, ts; -- update CLUSTER BY and vacuum in one step
BACKUP TO 'snapshot.sqdb';         -- atomic online backup
```

## Compression tips

SquishDB picks the smallest lossless codec per column per 16,384-row page, so default tables compress well already. Four choices push files from 6x smaller into the 10x to 20x range:

1. **Cluster on low-cardinality columns first, then timestamp.** For example, `CLUSTER BY (device_id, ts)` or `CLUSTER BY (service, level, ts)`. Grouping identical prefixes together improves Delta, RLE, front-coded dictionaries, and zone-map page pruning at the same time. Run `VACUUM;` after loading unsorted data.
2. **Use `INTEGER PRIMARY KEY`.** SquishDB maps it directly onto the page's internal delta-encoded `rowid` stream, so that column takes zero extra bytes on disk.
3. **Pick the compression profile for your workload.**
   - `CompressionProfile::Balanced` (default): adaptive Brotli, Zlib, or Raw per chunk. Best default.
   - `CompressionProfile::Max`: strongest compression for archival tables, roughly 5% to 15% smaller on text and JSON at higher write CPU cost.
   - `CompressionProfile::Fast`: Zlib fast mode for write-heavy workloads.
   - `CompressionProfile::None`: columnar encodings only (Delta, FOR, RLE, Dictionary) with no general-purpose compressor.
4. **Run `CHECKPOINT;` after bulk writes.** Uncheckpointed rows sit uncompressed in `.sqdb-wal` until `auto_checkpoint_rows` (default 32,768) or an explicit `CHECKPOINT;`.

## Files, locking, and durability

| File | Purpose |
|---|---|
| `mydb.sqdb` | Main database file: double-buffered A/B CRC32 superblocks, PAX-v4 pages, paged indexes, and catalog |
| `mydb.sqdb-wal` | Write-ahead log for uncheckpointed mutations, truncated to 0 bytes on `CHECKPOINT` |
| `mydb.sqdb.lock` | Cross-process OS lock sidecar (`LockFileEx` on Windows, `flock` on Unix) |
| `mydb.sqdb-mvcc.log` | CRC32-framed cross-process MVCC commit log (created when using `SharedDatabase`) |
| `mydb.sqdb-mvcc.commit.lock`, `mydb.sqdb-mvcc.snap.lock` | Cross-process MVCC commit and snapshot OS lock sidecars |

Multiple processes can open a database concurrently with `Database::open_readonly`, or open concurrent read-write MVCC sessions across processes with `SharedDatabase::open`. A legacy single-writer `Database::open` takes an exclusive OS lock, and any second writer gets `Error::Busy` right away instead of racing on the file.

Set `DbOptions { sync_wal: true, .. }` to fsync the WAL on every commit. Every superblock, PAX-v4 page, column chunk, and WAL frame carries a CRC32 checksum. After a crash, SquishDB replays every valid WAL frame and drops any torn tail frame.

## Backups and recovery

Run `BACKUP TO` while the database is open:

```sql
BACKUP TO '/path/to/backup-2026-11-21.sqdb';
```

Or from Rust:

```rust
db.backup_to("/path/to/backup-2026-11-21.sqdb")?;
```

SquishDB checkpoints the WAL, writes a temporary file next to the destination, calls `sync_all`, and replaces the target atomically (`MoveFileExW` on Windows, `rename` on Unix). If copying fails halfway through, any existing backup at the destination stays untouched.

For offline copies, run `CHECKPOINT;`, close the writer, and copy the single `.sqdb` file with `cp`, `rsync`, or `aws s3 cp`.

## Tests and benchmarks

```bash
cargo test --release

# Run a single test binary
cargo test --release --test integration
cargo test --release --test fuzz_and_crash
cargo test --release --test adversarial_bugs
cargo test --release --test audit_regressions
```

Benchmark scripts require Python 3, plus `pyarrow` if you want the Apache Parquet comparison:

```bash
python3 benchmarks/compare_sqlite.py balanced
python3 benchmarks/compare_industry.py
python3 benchmarks/bench_v2.py
```

## Troubleshooting

**`Error::Busy` on open.** Another process, or another `Database` handle in the same process, holds the exclusive write lock on that `.sqdb` file. Close the writer or open extra handles with `Database::open_read_only`.

**File size did not drop after `DELETE`.** Deletes write slot tombstones instead of rewriting compressed pages. Run `VACUUM;` to rebuild pages and reclaim space.

**Slow single-row `INSERT` loop.** With `sync_wal = true`, each auto-commit insert waits for a disk fsync (~973 rows/sec). Wrap loops in `BEGIN; ... COMMIT;`, or call `insert_batch` or `bulk_insert`.

**Verifying index or vectorized execution.** Prefix any `SELECT` with `EXPLAIN` to see whether SquishDB used the metadata `COUNT(*)` path, vectorized `GROUP BY`, paged secondary index lookup, zone-map pruning, or Bloom pruning.
