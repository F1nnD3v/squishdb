# SquishDB

[![CI](https://github.com/F1nnD3v/squishdb/actions/workflows/ci.yml/badge.svg)](https://github.com/F1nnD3v/squishdb/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/squishdb?include_prereleases)](https://crates.io/crates/squishdb)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

SquishDB is a single-file embedded SQL database written in Rust. It stores rows in 16,384-row columnar pages and picks the smallest lossless codec for each column on each page. On our five synthetic relational datasets, in original row order with the balanced profile, files come out 7.3x smaller overall than vacuumed SQLite files. Four datasets shrink by 5.4x to 18.7x and the UUID dataset by 1.96x. Each file is also smaller than Parquet at Zstd level 9 in the same row order, by 0.2% for article text and 1.3x to 3.8x for the rest. SquishDB has bit-exact round-trips for integers, IEEE-754 floats, text, and blobs.

This release is `v0.6.0-alpha.6` (`SQSHDB05`). Existing `SQSHDB04` databases migrate forward automatically on open. Keep separate backups if you put production data in an alpha release. Read the [documentation](https://f1nnd3v.github.io/squishdb/) and [CHANGELOG.md](CHANGELOG.md).

For full CLI flags, Rust API examples, SQL syntax, and tuning notes, read [docs/GUIDE.md](docs/GUIDE.md). For Python, TypeScript/JavaScript, Java/Kotlin, C#/.NET, Go, C, and C++ bindings, read [docs/BINDINGS.md](docs/BINDINGS.md).

## Quick start

### Prebuilt binaries (install or upgrade)

Install or upgrade the latest CLI release with SHA-256 verification. Re-run the same command anytime to update:

```bash
# Linux and macOS
curl -fsSL https://f1nnd3v.github.io/squishdb/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://f1nnd3v.github.io/squishdb/install.ps1 | iex
```

You can also download release archives and binding packages (Python `.whl`, npm `.tgz`, NuGet `.nupkg`, and Java `.jar`) from [GitHub Releases](https://github.com/F1nnD3v/squishdb/releases) with `SHA256SUMS.txt`. Each platform archive holds the `squishdb` CLI, the `libsquishdb` libraries, the C and C++ headers, the README, and the license. Release builds use the default Cargo features, so they have no Parquet or Arrow IPC support.

### Install with Cargo

Build the released version from its Git tag. crates.io does not have `0.6.0-alpha.6`.

```bash
cargo install --git https://github.com/F1nnD3v/squishdb --tag v0.6.0-alpha.6 squishdb
```

### Run the released CLI

These commands work in `v0.6.0-alpha.6`. The migration example expects your own SQLite file at `legacy.sqlite` with a `readings` table.

<!-- smoke: released -->
```bash
squishdb sensors.sqdb -c "
  CREATE TABLE devices (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
  CREATE TABLE readings (
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    ts INTEGER NOT NULL,
    temp REAL CHECK (temp > -273.15)
  ) CLUSTER BY (device_id, ts);
  CREATE INDEX idx_dev_ts ON readings (device_id, ts);
  INSERT INTO devices VALUES (1, 'dev-01');
  INSERT INTO readings VALUES (1, 1, 1700000000, 21.5), (2, 1, 1700000060, 21.7);
  SELECT device_id, COUNT(*), AVG(temp) FROM readings GROUP BY device_id;
"

# Migrate an existing SQLite 3 database directly to .sqdb (pure Rust, no libsqlite3)
squishdb migrate legacy.sqlite migrated.sqdb --cluster readings:device_id,ts

# Open the interactive REPL
squishdb sensors.sqdb

# Print storage, compression ratio, index, and cache stats
squishdb stats sensors.sqdb
```

### Import, check, and analyze files

These commands are new in `v0.6.0-alpha.1`. The examples use the path of a source build, so that your shell does not run an older `squishdb` from your `PATH`. With an installed release, type `squishdb` instead:

```bash
git clone https://github.com/F1nnD3v/squishdb.git
cd squishdb
cargo build --release
```

Cargo writes the CLI to `./target/release/squishdb`, or `.\target\release\squishdb.exe` on Windows. The default build reads and writes CSV and TSV:

<!-- smoke: main -->
```bash
printf 'ts,symbol,price\n1700000000,AAPL,189.5\n1700000060,AAPL,190.25\n' > ticks.csv
./target/release/squishdb import ticks.sqdb ticks.csv --table ticks --cluster ts
./target/release/squishdb export ticks.sqdb ticks ticks-copy.csv

printf '1\tAAPL\t100\n2\tMSFT\t50\n' > fills.tsv
./target/release/squishdb import ticks.sqdb fills.tsv --table fills --no-header
./target/release/squishdb export ticks.sqdb fills fills-copy.tsv --no-header

./target/release/squishdb ticks.sqdb -c "
  SELECT TIME_BUCKET('1h', ts) AS hour, FIRST(price, ts) AS open, LAST(price, ts) AS close
  FROM ticks GROUP BY hour;
"

# Verify every chunk, index block, and WAL frame without changing the file
./target/release/squishdb check ticks.sqdb --full

# Show which columns and indexes take the space, and decode 4 pages per table for codecs
./target/release/squishdb analyze ticks.sqdb --sample 4

# Estimate which CLUSTER BY key makes a table smaller, for tables with at least 65,536 rows
./target/release/squishdb analyze ticks.sqdb --table ticks --advise

# Plan a smaller layout without changing the file. --out saves the plan, --apply rewrites the file
./target/release/squishdb optimize ticks.sqdb --target size
```

[docs/GUIDE.md](docs/GUIDE.md#storage-per-column) explains every figure in the `analyze` report, with a measured example. The [`--advise` section](docs/GUIDE.md#choosing-a-cluster-by-key) shows a plan next to a real rewrite. [Change a table's layout](docs/GUIDE.md#change-a-tables-layout) covers the targets of `optimize`, a measured telemetry example, and recovery.

Parquet and Arrow IPC need an optional Cargo feature, so the default binary keeps its 13-crate dependency tree. Rebuild with `--features parquet` for both formats in pure Rust, or `--features parquet-zstd` to add Zstd Parquet pages with a C compiler:

```bash
cargo build --release --features parquet
./target/release/squishdb export ticks.sqdb ticks ticks.parquet
./target/release/squishdb import market.sqdb ticks.parquet --table quotes --cluster symbol,ts
./target/release/squishdb export market.sqdb quotes quotes.arrow
```

The file extension picks the format. Pass `--format csv|tsv|parquet|arrow` to override it.

Import into a new table infers INTEGER, REAL, or TEXT for each CSV column and keeps zero-padded codes such as `01234` as TEXT. Create the table first to fix the types yourself. An empty unquoted CSV field is NULL and `""` is an empty string. BLOB values use the `\x` hex form. Parquet and Arrow columns map by type, and timestamps and dates load as their raw stored integer. [src/arrow_io.rs](src/arrow_io.rs) lists the full type mapping. Nested Arrow types (lists, structs, maps) are not supported.

### Verify a SQLite migration

`squishdb migrate --verify` writes to a temporary file, reopens it, compares every row and index entry with the SQLite source, and only then replaces the destination. This example creates a source file with 100,000 rows:

```bash
python3 - <<'EOF'
import sqlite3
c = sqlite3.connect("legacy.sqlite")
c.execute("CREATE TABLE readings (id INTEGER PRIMARY KEY, device_id INTEGER, ts INTEGER, temp REAL)")
c.execute("CREATE INDEX by_device ON readings (device_id, ts)")
c.executemany("INSERT INTO readings VALUES (?, ?, ?, ?)",
              ((i, i % 50, 1700000000 + i, 20 + i % 90 / 10) for i in range(100000)))
c.commit()
EOF
./target/release/squishdb migrate legacy.sqlite archive.sqdb --verify
./target/release/squishdb archive.sqdb -c "SELECT COUNT(*) FROM readings WHERE device_id = 7"
```

The migration prints the size change and the row counts it verified:

```text
Migrated 1 tables, 1 indexes, 100000 rows in 0.19s: 4009984 bytes -> 152451 bytes (26.30x smaller)
  readings: verified, 100000 source rows, 100000 destination rows
Source 4009984 bytes, source WAL 0 bytes, destination 152451 bytes, verification 0.07s
Verified: every row and index entry matches
```

The query on the reopened file returns 2000. A mismatch exits with 2 and keeps any previous `archive.sqdb`. Exit code 3 means that all rows match but SquishDB does not support some source objects, such as views and triggers. [docs/GUIDE.md](docs/GUIDE.md#migrating-from-sqlite) lists the checks, type conversions, and limits.

### Rust library

Add the released crate to `Cargo.toml` from its Git tag:

```toml
[dependencies]
squishdb = { git = "https://github.com/F1nnD3v/squishdb", tag = "v0.6.0-alpha.6" }
```

Single-handle usage:

```rust
use squishdb::{Database, QueryResult};

fn main() -> squishdb::types::Result<()> {
    let mut db = Database::open("app.sqdb")?;
    db.execute(
        "CREATE TABLE IF NOT EXISTS events (
            id INTEGER PRIMARY KEY,
            kind TEXT NOT NULL,
            amount REAL CHECK (amount >= 0.0)
         ) CLUSTER BY (kind);
         INSERT INTO events VALUES (1, 'signup', 0.0), (2, 'purchase', 49.99);",
    )?;

    for res in db.execute("SELECT kind, COUNT(*), SUM(amount) FROM events GROUP BY kind;")? {
        if let QueryResult::Rows { columns, rows } = res {
            println!("{:?} -> {:?}", columns, rows);
        }
    }

    db.backup_to("app-backup.sqdb")?;
    Ok(())
}
```

Multi-threaded multi-writer MVCC usage with `SharedDatabase`:

```rust
use std::thread;
use squishdb::SharedDatabase;

fn main() -> squishdb::types::Result<()> {
    let shared = SharedDatabase::open("concurrent.sqdb")?;
    shared.connect().execute(
        "CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER CHECK (balance >= 0));
         INSERT INTO accounts VALUES (1, 100), (2, 200);",
    )?;

    let s1 = shared.clone();
    let s2 = shared.clone();
    let t1 = thread::spawn(move || -> squishdb::types::Result<()> {
        let mut c = s1.connect();
        c.execute("BEGIN; UPDATE accounts SET balance = balance + 25 WHERE id = 1; COMMIT;")?;
        Ok(())
    });
    let t2 = thread::spawn(move || -> squishdb::types::Result<()> {
        let mut c = s2.connect();
        c.execute("BEGIN; UPDATE accounts SET balance = balance + 50 WHERE id = 2; COMMIT;")?;
        Ok(())
    });
    t1.join().unwrap()?;
    t2.join().unwrap()?;
    Ok(())
}
```

### Other languages (Python, TypeScript/JS, Java/Kotlin, C#, Go, C/C++)

`cargo build --release` builds both the CLI binary and the native C ABI library (`squishdb.dll`, `libsquishdb.so`, `libsquishdb.dylib`) with parameterized SQL (`?` and `$1`) and bulk PAX ingestion. Language bindings live under `include/` and `bindings/`:

- **Python** (`bindings/python/`). Zero-dependency `ctypes` package with PEP 249 DB-API 2.0 (`connect`, `cursor`, `execute`, `bulk_insert`). CI-verified on Linux, Windows, and macOS.
- **TypeScript / JavaScript** (`bindings/typescript/`). Zero-dependency client with `.d.ts` types over persistent `squishdb rpc`. CI-verified on Node.js 22 (Linux, Windows, macOS). Bun and Deno are experimental.
- **Java** (`bindings/java/`). Zero-dependency Java 22+ Foreign Function & Memory (`java.lang.foreign`) binding. CI-verified on Linux (JDK 25). Windows, macOS, and Kotlin are experimental.
- **C# / .NET** (`bindings/csharp/`). Zero-dependency P/Invoke library targeting `.NET 8+`. CI-verified on Linux (.NET 8). Windows and macOS are experimental.
- **Go** (`bindings/go/`). `cgo` package linking directly against `include/squishdb.h`. CI-verified on Linux (Go 1.23). Windows and macOS are experimental.
- **C & C++17** (`include/squishdb.h`, `include/squishdb.hpp`). C99 API and header-only RAII C++17 wrapper. CI-verified on Linux. Windows and macOS are experimental.
- **WebAssembly** (`demo/wasm/`). The library builds for `wasm32-wasip1` and runs in the browser with an in-memory file system. The demo page loads a CSV and compares file sizes. Experimental.
- **Other languages** (PHP, Ruby, Swift, Dart, Zig). Experimental. Call `libsquishdb` via FFI or connect to `squishdb rpc <file.sqdb>` over newline-delimited JSON-RPC stdio.

See [docs/BINDINGS.md](docs/BINDINGS.md) for install commands, full CI status matrix, and examples in each language.

## How SquishDB compares to SQLite and DuckDB

| Dimension | SQLite | DuckDB | SquishDB |
|---|---|---|---|
| Typical library size | ~1 MB C library | ~40 to 60 MB C++ library | ~4.6 to 5.3 MB pure-Rust library (~2 MB compressed download, no C toolchain) |
| Storage layout | 4 KB row-oriented B-tree pages | Columnar row groups (~122,880 rows) | Hybrid 16,384-row PAX-v4 columnar pages + compressed B-tree secondary indexes |
| Disk footprint on structured data | Baseline (uncompressed pages) | Compact columnar files | 1.96x to 18.7x smaller than vacuumed SQLite on our five relational datasets (7.3x overall) |
| Direct SQLite migration | Native | Via SQLite scanner extension | Built-in `squishdb migrate` in pure Rust (no `libsqlite3`) |
| Best fit | Heavy OLTP, random point updates, production reliability | Multi-GB OLAP, Parquet/CSV federation, complex analytical SQL | Embedded single-file archives, telemetry, market data, and local analytics where disk size and binary size matter |

SQLite remains the better choice when your workload is heavy random-update OLTP or when you need decades of battle-tested production durability and SQLite ecosystem extensions. DuckDB remains the better choice for heavy analytical pipelines, full SQL window frames, out-of-core joins, and direct Parquet or object-store querying. SquishDB targets the gap between them for embedded Rust and polyglot applications that want a small pure-Rust binary, direct `.sqlite` migration without `libsqlite3`, much smaller files on disk, and fast vectorized scans over compressed columns.

## Current limitations (Alpha)

- **Write amplification on point updates and deletes.** Persisted PAX-v4 pages store up to 16,384 rows per page by default (configurable via `DbOptions.page_rows`). Updating or deleting a single row marks its slot deleted in catalog metadata and appends the replacement row to the hot buffer. Dead slots occupy space until a page becomes empty or you run `VACUUM`. High-churn random-update OLTP workloads are better served by SQLite.
- **Local filesystem locking only.** Cross-process coordination uses `flock` on Unix and `LockFileEx` on Windows in [src/lock.rs](src/lock.rs). These advisory locks require a local disk and are not safe over NFS, SMB, or cloud-synced directories.
- **Crash recovery and fuzzing maturity.** The test suite covers byte-by-byte WAL truncation, every-byte WAL bit-flips, A/B superblock failover on torn checkpoints, atomic `VACUUM` with stale WAL recovery, PAX page CRC32 verification, a 2,000-vector randomized codec test, and a 350-step OLTP oracle test. Injected write, fsync, and rename failures cover each WAL, checkpoint, `VACUUM`, and MVCC log boundary, see [docs/DURABILITY.md](docs/DURABILITY.md). A [scheduled workflow](fuzz/README.md) runs seven libFuzzer targets for 30 minutes each, twice a week. SquishDB has not yet undergone multi-day coverage-guided fuzzing. [scripts/storage_faults_linux.sh](scripts/storage_faults_linux.sh) has a `dm-flakey` mode, but no result is recorded yet.
- **SQL dialect scope.** SquishDB implements a practical subset of SQLite-style SQL, not complete SQLite compatibility. Triggers, views, virtual tables, FTS, JSON SQL functions, recursive CTEs, and `PRAGMA` statements are not implemented.
- **Cross-platform binding coverage.** The Rust core, Python binding, and Node.js binding are CI-verified on Linux, Windows, and macOS. C, C++17, Java (JDK 25), C#/.NET 8, and Go bindings are currently CI-verified on Linux only. Bun, Deno, and Kotlin remain experimental.

## How it works

A database lives in one `.sqdb` file with double-buffered A/B CRC32 superblocks, a CRC32-framed `.sqdb-wal` write-ahead log, and OS file locking (`LockFileEx` on Windows, `flock` on Unix) in [src/lock.rs](src/lock.rs).

**PAX-v4 columnar pages and forward format migration.** Each 16,384-row page stores a CRC32-verified chunk offset table followed by independently compressed column chunks in [src/pax.rs](src/pax.rs) and [src/storage.rs](src/storage.rs). Queries only read, verify, and decompress the columns they touch. Format `SQSHDB05` reads `SQSHDB04` files directly and upgrades them atomically through the inactive A/B superblock slot. [docs/FILE_FORMAT.md](docs/FILE_FORMAT.md) has the byte layout and the compatibility policy.

**Per-column lossless codecs.** The encoder in [src/encoding.rs](src/encoding.rs) tries codecs per column and keeps the smallest output. For `INTEGER` and `REAL`, [src/stored_size.rs](src/stored_size.rs) then compresses up to two other codecs and keeps the smallest stored chunk. Integers use Constant, FOR + Bitpack, Delta + ZigZag + Bitpack, Delta + Varint, RLE, Dictionary + Bitpack, or Raw, and `INTEGER PRIMARY KEY` aliases `rowid` for zero duplicate bytes. Floats use Constant, ScaledDecimal verified bit-for-bit via `.to_bits()`, 8-lane ByteShuffle, or Raw. Text and blobs use Constant, lexicographically sorted front-coded dictionaries, or split-length Raw.

**Parallel query execution and compression.** [src/parallel.rs](src/parallel.rs) runs a reusable worker pool for single-column and multi-column vectorized `GROUP BY` partial hash aggregation, parallel sequential scans, parallel PAX page compression during `bulk_insert`, `checkpoint`, and `VACUUM`, and parallel index builds. Configure worker count with `DbOptions.parallel_workers` or `SET max_parallel_workers = N;`.

**Cross-process multi-writer MVCC and nested savepoints.** [src/mvcc.rs](src/mvcc.rs) provides `SharedDatabase` and `MvccConnection` with Snapshot Isolation across threads and across separate OS processes. Readers never block writers and writers never block readers. A snapshot shares the catalog and buffered rows with the committed state, and a write copies only the 64-row chunks it changes. Disjoint row or table writes commit concurrently using incremental WAL sync and a CRC32-framed MVCC commit log, while overlapping writes enforce First-Committer-Wins conflict detection. Both `Database` and `MvccConnection` support nested `SAVEPOINT`, `RELEASE SAVEPOINT`, and `ROLLBACK TO SAVEPOINT`.

**Composite and range B-tree secondary indexes.** [src/index.rs](src/index.rs) writes 4,096-entry front-coded compressed B-tree leaf blocks (and optional `USING HASH` blocks) with a sparse directory in the catalog, an LRU block cache in [src/cache.rs](src/cache.rs), and adaptive budgeted per-page Bloom filters. B-tree indexes handle equality, `<`, `<=`, `>`, `>=`, `BETWEEN`, `UNIQUE`, `ASC`/`DESC`, and leftmost composite prefixes.

**Direct SQLite 3 migration.** [src/sqlite_import.rs](src/sqlite_import.rs) parses SQLite 3 table and `WITHOUT ROWID` index B-tree pages, overflow chains, record serial types, and `-wal` files in pure Rust without linking `libsqlite3`, copying tables, constraints, and indexes straight into compressed PAX pages.

**SQL engine.** [src/sql.rs](src/sql.rs) implements `WITH` CTEs, `FROM` and `IN` subqueries, window functions (`ROW_NUMBER()`, `RANK()`, `SUM`/`AVG`/`COUNT` `OVER`), cost-based join reordering with predicate pushdown and multi-column hash `INNER` and `LEFT JOIN`, single-column and multi-column vectorized `GROUP BY`/`HAVING`, time-series `TIME_BUCKET`, `FIRST`, `LAST`, and `NOW`, `INSERT ... SELECT`, `FOREIGN KEY` (`RESTRICT`, `CASCADE`, `SET NULL`, `SET DEFAULT`), `CHECK`, `UNIQUE`, `DEFAULT`, nested `SAVEPOINT`s, `ALTER TABLE ADD COLUMN`, `DROP COLUMN`, and `RENAME COLUMN`, `CLUSTER BY`, `VACUUM [SORT BY ...]`, `BACKUP TO`, and `EXPLAIN`.

## Benchmarks

All datasets up to [Real workloads](#real-workloads) are synthetic. [benchmarks/bench_v2.py](benchmarks/bench_v2.py) and [benchmarks/compare_industry.py](benchmarks/compare_industry.py) generate them from fixed seeds and compare SquishDB with vacuumed SQLite C and Apache Parquet at Zstd level 9. The numbers come from one run on a GitHub Actions runner with Linux, 4 logical cores of an AMD EPYC 7763 and 16 GiB of RAM, at commit [04f6ffa](https://github.com/F1nnD3v/squishdb/tree/04f6ffab832b3785ae23f737ceabc61b9a9b6ce9). `v0.6.0-alpha.6` is older and does not have the later query changes, so its query times differ. [docs/benchmarks](docs/benchmarks) has the raw reports. The third chart covers the 74 queries of the [real workloads](#real-workloads), whose five runs used the same commit:

![Disk size comparison on identical rows](docs/charts/storage-comparison.svg)

![Query latency and insert throughput comparison](docs/charts/speed-comparison.svg)

![Time of 74 queries in SQLite and DuckDB relative to SquishDB](docs/charts/real-workloads.svg)

<!-- headline-table:start -->
| Benchmark | SQLite C | Parquet (Zstd L9) | SquishDB | Comparison |
|---|---:|---:|---:|---:|
| GROUP BY + SUM/AVG/COUNT, median (100k rows) | 22.74 ms, 9.21 MB | n/a | 0.519 ms, 1.15 MB | 43.84x faster, 8.02x smaller |
| UUID lookup, median (40k rows, B-tree) | 0.015 ms, 4.64 MB | n/a | 0.011 ms, 2.41 MB | 1.40x faster, 1.93x smaller |
| UUID B-tree index disk overhead (40k rows) | +1,752 KB | n/a | +932 KB | 1.88x smaller B-tree index |
| Random 4 KB blobs (incompressible) | 8.80 MB | 7.85 MB | 7.81 MB | +0.58 B/row overhead |
<!-- headline-table:end -->

### File size by row order

`benchmarks/bench_v2.py` writes each dataset to Parquet and SquishDB twice, once in original order and once in clustered order. Clustered order is ascending by the listed keys with NULLs first, then by rowid.

<!-- row-order-tables:start -->
File sizes in bytes:

| Dataset | Row order | SQLite C | Parquet (Zstd L9) | SquishDB (balanced) | SquishDB vs SQLite | SquishDB vs Parquet |
|---|---|---:|---:|---:|---:|---:|
| Multi-Device IoT (150k) | original | 8,204,288 | 1,577,696 | 817,779 | 10.03x smaller | 1.93x smaller |
| Multi-Device IoT (150k) | clustered by `device_id, ts_sec` | 8,204,288 | 1,643,102 | 335,967 | 24.42x smaller | 4.89x smaller |
| JSON Logs (80k) | original | 15,532,032 | 1,541,297 | 1,077,512 | 14.41x smaller | 1.43x smaller |
| JSON Logs (80k) | clustered by `service, endpoint, level, ts_ms` | 15,532,032 | 1,515,805 | 1,125,304 | 13.80x smaller | 1.35x smaller |
| E-Commerce (100k) | original | 9,658,368 | 1,989,778 | 1,204,094 | 8.02x smaller | 1.65x smaller |
| E-Commerce (100k) | clustered by `country, status, category, created_ts` | 9,658,368 | 2,084,757 | 1,380,711 | 7.00x smaller | 1.51x smaller |

Load time, median of 3 runs:

| Dataset | Parquet write | Parquet sort and write | SquishDB load | SquishDB load with clustering |
|---|---:|---:|---:|---:|
| Multi-Device IoT (150k) | 88 ms | 112 ms | 127 ms | 230 ms |
| JSON Logs (80k) | 165 ms | 173 ms | 181 ms | 322 ms |
| E-Commerce (100k) | 129 ms | 177 ms | 179 ms | 367 ms |
<!-- row-order-tables:end -->

Clustering cut the SquishDB IoT file by 59%. It made the SquishDB files for logs and orders 4% and 15% larger, because those rows arrive in ID and timestamp order and another sort order breaks up both columns.

The script reads every Parquet and SquishDB file back and requires the same rows, bit for bit, in the expected order. All files hold the same columns. These tables have no secondary index, so the sizes compare storage only. The UUID row above includes an index in both files. SQLite stores rows by primary key, so it has one size per dataset.

The two formats still differ in layout. SquishDB compresses 16,384-row pages with the balanced profile and adds zone maps and Bloom filters. PyArrow 27.0.0 writes one row group per file with dictionary encoding, Zstd level 9, and its default page size. SquishDB load times include process startup and parsing the input stream, and clustering adds a sort and a `VACUUM`. Parquet times start from an Arrow table in memory, so compare the cost of clustering within each format.

### Query latency

<!-- latency-table:start -->
| Query | Engine | Samples | Median | p95 | p99 | Open and first query, new process | Peak process memory |
|---|---|---:|---:|---:|---:|---:|---:|
| GROUP BY + SUM/AVG/COUNT (100k rows) | SQLite C | 200 | 22.74 ms | 23.21 ms | n/a | 25.02 ms | 25.9 MiB |
| GROUP BY + SUM/AVG/COUNT (100k rows) | SquishDB | 200 | 0.519 ms | 0.540 ms | n/a | 2.08 ms | 30.4 MiB |
| UUID lookup (40k rows, B-tree) | SQLite C | 1,000 | 0.015 ms | 0.020 ms | 0.062 ms | 0.329 ms | 23.5 MiB |
| UUID lookup (40k rows, B-tree) | SquishDB | 1,000 | 0.011 ms | 0.014 ms | 0.163 ms | 2.76 ms | 35.1 MiB |

Measured on AMD EPYC 7763 64-Core Processor, 4 logical cores, 16 GiB RAM, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43. [The raw report](docs/benchmarks/v2_results.json) has every sample.
<!-- latency-table:end -->

`benchmarks/bench_v2.py` starts a new process per engine and round and keeps every sample. It reports p95 from 200 samples and p99 from 1,000. [docs/BENCHMARKS.md](docs/BENCHMARKS.md) lists what each time includes, the cache conditions, and how to repeat a short or full run.

### Query checks

After timing, `benchmarks/bench_v2.py` runs the same SQL on the same files and compares every value with SQLite. UUID lookups, group keys, and counts must be equal. `SUM` and `AVG` may differ by a relative 1e-9 or an absolute 1e-6, because the engines add floats in different orders. A mismatch exits nonzero and writes no results, and `benchmarks/update_charts.py` refuses results without this check.

### Insert throughput

<!-- throughput-list:start -->
Medians of 5 runs in release mode on AMD EPYC 7763 64-Core Processor, 4 logical cores, 16 GiB RAM, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43:

- Single-row auto-commit with `sync_wal = true` (fsync per row) measured 4,014 rows/sec.
- Single-row auto-commit with `sync_wal = false` (buffered WAL) measured 402,535 rows/sec.
- Batched WAL transaction at 1,000 rows per `COMMIT` with `sync_wal = true` measured 1,076,821 rows/sec.
- Direct bulk PAX-v4 load plus parallel Brotli checkpoint over 50,000 rows measured 2,618,538 rows/sec.
<!-- throughput-list:end -->

The disk was a virtual disk with ext4 mounted as `nobarrier`, so an fsync did not wait for a disk cache flush. Expect lower fsync rates on a disk that flushes. Single-row fsynced writes are bound by disk fsync latency, so wrap bulk writes in `BEGIN` / `COMMIT` or call `insert_batch` or `bulk_insert`.

### Real-world market dataset (OHLCV / ticks)

Run [benchmarks/verify_real_dataset.py](benchmarks/verify_real_dataset.py) against a real `.sqdb` file and its original CSV or vacuumed SQLite source to verify `COUNT(*)`, check a 1,000-row random bit-exact sample, and print measured sizes and query latencies:

```bash
python3 benchmarks/verify_real_dataset.py \
  --sqdb market.sqdb \
  --source market.sqlite \
  --table ohlcv \
  --sample-size 1000
```

Use your own CSV or SQLite dataset with the verifier. It checks the row count and a random bit-exact sample, then reports file sizes and query latencies. For a CSV source, add `--build-sqlite` to create a temporary vacuumed SQLite comparison file.

### Real workloads

[benchmarks/real_world.py](benchmarks/real_world.py) loads the same rows into SquishDB, SQLite and DuckDB and into a Parquet file (Zstd level 9), which DuckDB queries. Flights, taxi trips, GitHub events and web page views are real data. The TPC-H tables are generated. The ClickBench and TPC-H runs use a part of the data or the queries, so they are not official results of those benchmarks.

<!-- real-table:start -->
| Preset | Data | Rows | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | Faster than SQLite | Faster than DuckDB | Faster than Parquet (DuckDB) | Unsupported queries | Code and raw output |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| [flights](docs/benchmarks/REAL_WORKLOADS.md#flights) | real | 336,776 | 21.13 MB | 8.51 MB | 4.88 MB | 4.40 MB | 7 of 7 | 4 of 7 | 7 of 7 | 0 | [04f6ffa](https://github.com/F1nnD3v/squishdb/tree/04f6ffab832b3785ae23f737ceabc61b9a9b6ce9), [raw](docs/benchmarks/real_flights_results.json) |
| [nyc-taxi](docs/benchmarks/REAL_WORKLOADS.md#nyc-taxi) | real | 2,964,624 | 246.16 MB | 66.26 MB | 36.07 MB | 32.20 MB | 7 of 7 | 5 of 7 | 7 of 7 | 0 | [04f6ffa](https://github.com/F1nnD3v/squishdb/tree/04f6ffab832b3785ae23f737ceabc61b9a9b6ce9), [raw](docs/benchmarks/real_nyc-taxi_results.json) |
| [gharchive](docs/benchmarks/REAL_WORKLOADS.md#gharchive) | real | 286,864 | 19.95 MB | 7.51 MB | 4.92 MB | 4.81 MB | 8 of 8 | 6 of 8 | 8 of 8 | 0 | [04f6ffa](https://github.com/F1nnD3v/squishdb/tree/04f6ffab832b3785ae23f737ceabc61b9a9b6ce9), [raw](docs/benchmarks/real_gharchive_results.json) |
| [clickbench](docs/benchmarks/REAL_WORKLOADS.md#clickbench) | real | 1,000,000 | 615.55 MB | 146.76 MB | 70.22 MB | 59.76 MB | 41 of 41 | 26 of 41 | 40 of 41 | 2 | [04f6ffa](https://github.com/F1nnD3v/squishdb/tree/04f6ffab832b3785ae23f737ceabc61b9a9b6ce9), [raw](docs/benchmarks/real_clickbench_results.json) |
| [tpch](docs/benchmarks/REAL_WORKLOADS.md#tpch) | generated | 866,602 | 92.81 MB | 27.51 MB | 22.47 MB | 21.14 MB | 11 of 11 | 8 of 11 | 11 of 11 | 11 | [04f6ffa](https://github.com/F1nnD3v/squishdb/tree/04f6ffab832b3785ae23f737ceabc61b9a9b6ce9), [raw](docs/benchmarks/real_tpch_results.json) |
<!-- real-table:end -->

SquishDB has no `EXISTS`, no scalar subqueries, and no string or date functions apart from `TIME_BUCKET` and `NOW`, so it cannot run 2 of the 43 ClickBench queries and 11 of the 22 TPC-H queries. `update_charts.py` fills the table above and writes `docs/benchmarks/REAL_WORKLOADS.md`, which lists every query, including the ones SquishDB loses, does not finish or cannot run. SquishDB has the smallest file on all five presets. It is faster than SQLite on all 74 queries that ran. With its own file format, SquishDB is faster than DuckDB on 49 of them, and DuckDB on 25, including 15 of the 41 ClickBench queries. Thirteen of the 74 are within 10% of each other. By the geometric mean of the 74 ratios, DuckDB takes 1.29x as long as SquishDB. The widest gap in favor of DuckDB is ClickBench Q33, which takes SquishDB 1.8x as long. For the load times, DuckDB reads a Parquet file and SquishDB reads its own stream of packed rows. SquishDB loads GitHub events and flights 1.4x and taxi trips 1.1x faster than DuckDB. DuckDB loads TPC-H 1.1x faster than SquishDB, and the two load ClickBench within 1% of each other. SquishDB loads all five presets faster than SQLite, from 2.4x on GitHub events to 7.8x on taxi trips. Loading ClickBench took up to 92 MiB of memory in SquishDB, 1,386 MiB in DuckDB and 459 MiB in SQLite. No query took more than 186 MiB in SquishDB, and DuckDB used more memory than SquishDB on every query. These results are also from commit 04f6ffa. GitHub Actions ran each preset on its own shared Linux runner, so compare the engines within a preset and not the times of two presets.

```bash
cargo build --release
python3 -m pip install duckdb pyarrow
python3 benchmarks/real_world.py --preset flights     # or nyc-taxi, gharchive, clickbench, tpch
python3 benchmarks/real_world.py --preset ticks --file XAUUSD_ticks.csv --ts-col time --ts-unit ms
```

Each command downloads its pinned source, checks every result against SQLite and writes one JSON report. [docs/BENCHMARKS.md](docs/BENCHMARKS.md#real-workloads) has the sources, licences and disk space.

## Backups

Run an online atomic backup from SQL:

```sql
BACKUP TO 'backup.sqdb';
```

This checkpoints the WAL, writes and syncs a temporary copy, and atomically replaces the target file. It returns an error if a transaction is active, or if a read-only handle sees rows that are only in the WAL. The [guide](docs/GUIDE.md#backups-and-recovery) lists each case and how to retry. You can also run `CHECKPOINT;`, close the writer, and copy the `.sqdb` file directly.

With a build of `main`, verify a backup before you rely on it:

```bash
./target/release/squishdb check backup.sqdb --full
```

The command exits with 0 only if it read and verified every reachable column chunk, rowid chunk, and index block. [docs/GUIDE.md](docs/GUIDE.md#checking-a-file) lists what each mode covers and every exit code.

## Running tests and benchmarks

```bash
cargo test --release

# Head-to-head SQLite and Parquet benchmarks (Python 3; optional pyarrow for Parquet)
python3 benchmarks/compare_sqlite.py balanced
python3 benchmarks/compare_industry.py
python3 benchmarks/bench_v2.py          # --smoke for a short run that is never published

# Check that bench_v2.py rejects wrong results (needs pyarrow)
python3 benchmarks/test_bench_verification.py
python3 benchmarks/test_latency.py
python3 benchmarks/test_real_world.py    # also needs duckdb

# Regenerate the SVG charts and README numbers from the JSON reports, and copy the reports to docs/benchmarks
python3 benchmarks/update_charts.py --measure-throughput
```

## License

MIT. See [LICENSE](LICENSE).
