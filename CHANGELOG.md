# Changelog

All notable changes to SquishDB are listed here. The format follows Keep a Changelog, and versions follow Semantic Versioning with alpha pre-release tags. The file format is `SQSHDB05`. Databases in `SQSHDB04` migrate forward on open.

## [Unreleased]

## [0.6.0-alpha.7] - 2027-01-01

This release makes joins on Windows, text searches and some filters faster. It does not change the file format or the results of queries. It writes format 5 (`SQSHDB05`), as every release since `v0.5.0-alpha.1` does, and those releases can open its files. It upgrades `SQSHDB04` files when it opens them for writing. That upgrade cannot be reversed, so copy such a file first.

### Changed

- Over the 74 real workload queries, a query takes 4 to 5% less time than in `v0.6.0-alpha.6` on average, on the same four Linux and three Windows runners ([run](https://github.com/F1nnD3v/squishdb/actions/runs/53203566773)). The next four entries come from the same run.
- On Windows, queries with joins take less time, because a join keeps its buffers for the next query. TPC-H Q3, Q5, Q14 and Q19 take 22 to 31% less. Linux does not gain from this. An idle connection can hold about 6 MiB more (#267).
- `LIKE '%text%'` takes less time on texts longer than 16 bytes. ClickBench Q21 and Q22 take 30 to 33% less on Linux and 16 to 23% less on Windows (#269).
- `MIN` and `MAX` of integer columns without NULLs take less time. ClickBench Q7 takes 28 to 36% less on Linux and 15 to 28% less on Windows. A separate test on an Apple M1 found no change (#269).
- Queries that read TEXT columns with a dictionary take less time. An equality filter on such a column of the taxi data takes 11 to 23% less (#269).
- Some queries can take longer, depending on the CPU and the build. Grouping the taxi data by hour took 5% longer on a Linux AMD EPYC 7763. A full scan of the taxi data took 10% longer on a Windows AMD EPYC 7763, in an earlier test of the `MIN` and `MAX` change alone.
- Building SquishDB needs Rust 1.83, or 1.88 with the `arrow` or `parquet` feature. The guide said 1.75, which no longer worked (#273).
- The README, guide and site have benchmark results measured at commit 04f6ffa. SquishDB beats SQLite on all 74 real workload queries that ran and DuckDB on 49 of them. It cannot run 13 other queries (#275).

## [0.6.0-alpha.6] - 2026-12-31

This release makes `import-bin` faster and use less memory. It writes format 5 (`SQSHDB05`), as every release since `v0.5.0-alpha.1` does, and those releases can open its files. It upgrades `SQSHDB04` files when it opens them for writing. That upgrade cannot be reversed, so copy such a file first.

Loaded files can now cut their pages at other rows than before. The last digits of `AVG` and of `SUM` over REAL values can differ for that reason.

### Changed

- `import-bin` loads tables without keys, indexes, constraints, `CLUSTER BY` or `BLOB` columns as columns instead of rows. For the five real workload presets it takes 37 to 59% less time than in `v0.6.0-alpha.5` on the same Linux runners with 4 CPUs. The peak of the ClickBench load went from 412 to 92 MiB (#256).
- These loads pause INTEGER codecs that do not make a column smaller. Files of columns that change often can be a few percent larger than after `VACUUM`. The largest growth in a test made to provoke it was 7.9%, and the files of the five presets did not grow (#258).
- Loads encode integers and texts with less work, because they write only the shortest integer stream and reuse the distinct values of a dictionary (#251, #261).
- On Windows, loads take up to 20% less time, because each thread keeps the hash table of Brotli between chunks (#262).
- On macOS, `import-bin` needs less memory. The peak of the taxi data load had gone up to about 560 MiB in `v0.6.0-alpha.5` and is now about 70 MiB (#252, #256).
- Loads with large texts can use more memory on Windows and macOS. A load of 200 texts of 2 MB went from 161 to 204 MiB on Windows and from 276 to 294 MiB on macOS (#256).
- A few queries take longer. Grouping the taxi data by payment type takes up to 2% longer. On some CPUs, ClickBench Q37 takes up to 3 ms longer in the first runs of a connection, and Q25 up to 0.6 ms longer, because the ClickBench file has fuller pages.
- If a batch of `import-bin` has a value of the wrong type and damage after it, the error now names the wrong type.
- The README, guide and site have benchmark results measured at commit 03d243e. SquishDB beats SQLite on all 74 real workload queries that ran and DuckDB on 45 of them.

## [0.6.0-alpha.5] - 2026-12-30

This release makes loading and some aggregates faster and does not change query results. It writes format 5 (`SQSHDB05`), as every release since `v0.5.0-alpha.1` does, and those releases can open its files. It upgrades `SQSHDB04` files when it opens them for writing. That upgrade cannot be reversed, so copy such a file first.

### Changed

- For the five real workload presets, `import-bin` takes 25 to 42% less time on Linux with 4 CPUs and 47 to 73% less on Windows with 8 workers. The workers encode the columns of a page in parallel, check and free the rows of a bulk load, and encode numbers with shorter loops. A second thread reads the next batch in the meantime. The files keep the same bytes (#229, #230, #231, #232).
- `import-bin` uses more memory, because one more batch waits while the workers encode. The peak of the ClickBench load went from 308 to 406 MiB on Linux and from 641 to 1,239 MiB on macOS. The peak of the taxi data load on macOS went from 137 to 567 MiB (#241, #244).
- On Linux, bulk loads of 5,000 to 16,000 rows take 0.3 to 0.6 ms longer.
- A load of one column with long texts does not get faster.
- Aggregates share their pages better between the workers, and sums of whole REAL numbers run on all of them. With 4 workers, TPC-H Q18 takes 33% less time and ClickBench Q21 38% less. The first read of a REAL column with a fraction in an early page can take up to 19% longer, and a sum over many groups can use more memory (#219, #220, #221).
- The README, guide and site have benchmark results measured at commit fae3ed6. SquishDB beats SQLite on all 74 real workload queries that ran and DuckDB on 45 of them.

## [0.6.0-alpha.4] - 2026-12-29

This release makes queries faster and does not change their results. It writes format 5 (`SQSHDB05`), as every release since `v0.5.0-alpha.1` does, and those releases can open its files. It upgrades `SQSHDB04` files when it opens them for writing. That upgrade cannot be reversed, so copy such a file first.

### Changed

- Joins with aggregates over INTEGER keys are faster. TPC-H Q5 takes 40% less time on one CPU (#215, #216, #217).
- Filters on INTEGER columns and on texts with few different values test whole columns, and integers stored as differences take less than half the time to read. TPC-H Q12 takes 42% less time on one CPU (#204, #205).
- `GROUP BY` one integer column with few different values looks up a small table instead of the hash map, and `COUNT` and `AVG` count the rows of large groups faster. Grouping the taxi data by payment type takes 22% less time on one CPU (#207).
- `GROUP BY` several texts with few different values takes about a third less time in TPC-H Q1 on one CPU (#196).
- `GROUP BY` several columns no longer hashes the later columns if the first ones decide the group, and `ORDER BY` with `LIMIT` picks its groups faster. ClickBench Q33 takes 20% less time on one CPU (#209, #210).
- The workers share what they have found for an `ORDER BY` with `LIMIT` over many groups. ClickBench Q40 takes 14% less time on one CPU (#213).
- The README, guide and site have benchmark results measured at commit bc5a0ea. SquishDB beats SQLite on all 74 real workload queries that ran and DuckDB on 36 of them.

## [0.6.0-alpha.3] - 2026-12-27

This release makes queries faster and use less memory. It writes format 5 (`SQSHDB05`), as every release since `v0.5.0-alpha.1` does, and those releases can open its files. It upgrades `SQSHDB04` files when it opens them for writing. That upgrade cannot be reversed, so copy such a file first.

Two changes can affect existing queries. `GROUP BY` without `ORDER BY` can return its groups in another order. `HAVING` and `ORDER BY` in a grouped query now read a `GROUP BY` column before an alias with the same name. See "Changed" and "Fixed".

### Changed

- `GROUP BY` without `ORDER BY` can return its groups in another order than before.
- Aggregates over inner joins, and over one `LEFT JOIN` with integer keys, run on columns. TPC-H Q3 takes 8.5 ms instead of 21.9 ms and Q13 17.7 ms instead of 111.5 ms.
- `SUM(CASE WHEN ... THEN real ELSE 0 END)` runs on columns. TPC-H Q14 takes 3.8 ms instead of 17.6 ms.
- `GROUP BY` with many groups merges, filters and sorts them on all workers. The memory peak of ClickBench Q40 went from 285 to 167 MiB and that of Q34 from 273 to 182 MiB.
- `GROUP BY` with REAL keys, many different texts, `AVG` of integers, `CASE` with text results and keys such as `k, k - 1` take less time.
- `GROUP BY` a time bucket or a column plus a constant with `WHERE` takes about a quarter less time, and much less with many groups.
- `COUNT(DISTINCT)` counts values on all workers without copying them. `GROUP BY` and `COUNT(DISTINCT)` look up a repeated key once.
- Aggregates with a filter and no `GROUP BY` test and add whole columns instead of single rows. A time range over the taxi data takes a third of the time.
- Filters take less time in aggregates and in `ORDER BY` with `LIMIT`, above all on text with a dictionary and when `WHERE` compares two numeric columns.
- `ORDER BY` an integer or dictionary text column with `LIMIT` compares a page at once. For an integer column without a filter that takes a third of the time.
- Aggregates on small tables and with one worker read their pages from the cache.
- The README, guide and site have benchmark results measured at commit 37627c0. SquishDB beats SQLite on all 74 real workload queries that ran and DuckDB on 28 of them.

### Fixed

- `ORDER BY` with a name that several result columns have no longer fails. It takes the same column as SQLite.
- In grouped queries, `HAVING` and `ORDER BY` expressions read a `GROUP BY` column before an alias with its name. `HAVING` could return wrong rows.

## [0.6.0-alpha.2] - 2026-12-26

This release writes format 5 (`SQSHDB05`), as every release since `v0.5.0-alpha.1` does, and those releases can open its files. It upgrades `SQSHDB04` files when it opens them for writing. That upgrade cannot be reversed, so copy such a file first.

Four changes can affect existing queries. A number in `ORDER BY` or `GROUP BY` now names a result column. Integer overflow is now an error. `GROUP BY` without `ORDER BY` can return its groups in another order. Scans keep up to 80 MiB more in memory by default. See "Changed" and "Fixed".

### Added

- C function `squishdb_results_next_pickle`, which returns results as pickle data for the Python binding.

### Changed

- Integer `+`, `-`, `*`, unary minus and `SUM` return an `integer overflow` error instead of a wrapped number. Statements that returned a wrong number before now fail. Use `CAST(a AS REAL)` on one operand for a rounded result.
- `GROUP BY` without `ORDER BY` can return its groups in another order than before.
- Scans keep decompressed column chunks in memory for the next query, up to 1 MiB per page of `cache_pages`, which is 64 MiB by default. They also keep up to 16 MiB of column buffers. `memory_limit` lowers both. Repeated scans and aggregates take a quarter to two thirds of the time.
- Aggregates over one table with expressions, `COUNT(DISTINCT)`, `<>`, `IN`, `OR` or `LIKE` run over decoded columns and keep only the groups in memory. ClickBench Q5 takes 9 ms instead of 2.6 s, and 30 MiB instead of 3.4 GiB.
- `GROUP BY` with several keys and many groups keeps its groups in columns, and all workers merge them. ClickBench Q33 takes 85% less time and 83% less memory from the first of these changes. 600,000 groups over two integer keys take 29 ms instead of 71 ms from the second.
- `GROUP BY` after a join or over a subquery copies no key. 500,000 groups take half the time.
- Aggregates over computed decimals use all workers. TPC-H Q1 takes about half the time and returns the same digits.
- Many sums of one column plus different constants share one pass. ClickBench Q30 takes 3 ms instead of 174 ms.
- `ORDER BY` with `LIMIT` over one table keeps only the first rows while it scans, and `GROUP BY` with `LIMIT` builds only the rows that it returns. On 1% of ClickBench, Q25 to Q27 run about 20 times as fast and use a tenth of the memory.
- Scans read the columns of the filter first and test them column by column. They read the other columns only for pages with a match. ClickBench Q20 takes 0.3 ms instead of 8.4 ms.
- Joins read only the columns that the query names. An inner join reads the other columns of a large table only for rows that have a partner, and leaves out rows that the next join removes. TPC-H Q3 and Q18 run about four times as fast and use at most a quarter of the memory.
- An inner join filters both tables by what an `OR` over the two implies for each, and a `LEFT JOIN` filters its right table before the join if a condition of the `ON` clause only reads that table. TPC-H Q19 takes half the time and Q13 a third less.
- A hash join looks up partners on all workers. TPC-H Q13 takes another quarter less time.
- Decimal columns and columns with a dictionary decode in one pass. A full scan over decimal columns takes about half the time.
- Scans use the memory of one page again for the next. On Windows, TPC-H Q1 takes about half the time.
- The Python binding reads results in parts of about 1 MiB instead of value by value. In a local test a UUID lookup went from about 14.7 to 10.9 microseconds, and a fetch of 40,000 rows with 6 columns from 336 to 52 ms.
- Opening a database no longer starts the worker threads, and the first indexed lookup decodes only part of an index block. Open and first query went from 3.1 to 2.5 ms in a local test.
- Random `SELECT *` lookups on wide tables with small pages keep all columns in the cache. With 21 columns and 64 pages, a lookup takes about 0.07 ms instead of 0.6 ms.
- Rust: `PageCache::get_btree` and `insert_btree` in `squishdb::cache` work with a partly decoded `BTreeBlock` instead of a list of entries.
- The README, guide and site have benchmark results measured at commit 923fb1f, with a chart that includes DuckDB. SquishDB beats SQLite on all 74 real workload queries that ran and DuckDB on 18 of them.
- `benchmarks/real_world.py` tries a download again after a server error or a timeout.

### Fixed

- A number in `ORDER BY` or `GROUP BY` names a result column, as in SQLite. Before, it was a constant and the rows came back unsorted. A number outside the result is an error.
- A `LEFT JOIN` no longer fails because of a row that `WHERE` removes, and a condition in `WHERE` or `ON` that fails no longer makes the statement fail for a row that another condition removes.
- A damaged Brotli chunk is reported as corruption instead of an I/O error.
- `docs/FILE_FORMAT.md` explains how to back up a format 4 database and go back to it.

## [0.6.0-alpha.1] - 2026-12-25

This release writes format 5 (`SQSHDB05`), as `v0.5.0-alpha.1` to `v0.5.0-alpha.3` do, and those releases can open its files. It upgrades `SQSHDB04` files when it opens them for writing. That upgrade cannot be reversed, so copy such a file first.

Rust code that builds `DbOptions` or `TableEntry` values, or matches every `Error` variant, may need changes. `LIKE` returns other rows for some text with accented letters. See "Changed" and "Fixed".

### Added

- `squishdb import` and `squishdb export` CLI commands for CSV, TSV, Parquet, and Arrow IPC files.
- `import_csv`, `export_csv`, and `export_csv_file` in the library. CSV support uses `std` only. Import checks the whole file before it writes a row, and infers INTEGER, REAL, or TEXT for new tables.
- Optional `arrow` and `parquet` Cargo features with `squishdb::arrow_io::{import_arrow, export_arrow, import_parquet, export_parquet}`. Parquet reads Snappy, LZ4, gzip, and Brotli pages in pure Rust. The `parquet-zstd` feature adds Zstd pages and needs a C compiler.
- `TIME_BUCKET(width, ts [, unit])` rounds an `INTEGER` Unix timestamp down to the start of its bucket. `width` is an integer or a duration string such as `'5m'` or `'1 hour'`, and `unit` is `'s'`, `'ms'`, `'us'`, or `'ns'`.
- `NOW([unit])` returns the current Unix time for retention deletes such as `DELETE FROM t WHERE ts < NOW('ms') - 30 * 86400000`.
- `FIRST(value, ts)` and `LAST(value, ts)` aggregates for open and close prices in OHLC rollups.
- `INSERT INTO t [(cols)] SELECT ...` to store downsampled rollups in a table.
- `GROUP BY` resolves `SELECT` aliases when no real column has that name.
- WebAssembly build for `wasm32-wasip1` and a browser demo in `demo/wasm/` that loads a CSV into a `.sqdb` file and compares its size with the CSV, the gzipped CSV, and SQLite.
- `squishdb_wasm_alloc` and `squishdb_wasm_free` in the C ABI on wasm targets.
- CI job that builds the wasm module, checks `wasm32-unknown-unknown`, and runs the Node smoke test.
- Storage fault tests that fail or interrupt each WAL, checkpoint, `VACUUM`, and MVCC log step, an optional Linux run on a disposable filesystem in `scripts/storage_faults_linux.sh`, and `docs/DURABILITY.md` with the commit contract and test matrix.
- `Error::is_commit_outcome_unknown` for a commit that failed and could not be removed from the WAL.
- `docs/FILE_FORMAT.md` with the byte layout and the proposed 1.0 compatibility policy, and `docs/RELEASE_CHECKLIST.md`.
- Upgrade tests on files written by each earlier release, and a CI job that runs the published releases against new files.
- `squishdb check <file.sqdb> [--full] [--json]` and `check_database` in the library verify a database or backup without writing to the main file or WAL. The default mode checks superblocks, catalog, WAL, and page headers. `--full` reads every column chunk, rowid chunk, and index block, and compares index entries with live rows. Exit codes are 0 for a pass, 1 if the check could not run, 2 for corruption, and 3 for an incomplete check.
- `arrow_io::export_arrow_file` and `arrow_io::export_parquet_file` write a table to a path.
- `squishdb analyze <file.sqdb> [--table T] [--sample N] [--json]` and `analyze_database` in the library report storage bytes per column, page headers, indexes, catalog, free space, and WAL without writing to the database or its WAL. `--sample` decodes up to N pages per table to find inner codecs and TEXT and BLOB sizes. Exit codes are 0 for a complete report, 1 if no report exists, and 2 if the report found damage.
- `squishdb migrate --verify` and `migrate_sqlite_verified` compare every row and index entry of the reopened destination with the SQLite source, and replace the destination only if they match. The report lists lossy conversions and source objects that were not migrated.
- `scripts/quickstart_smoke.sh` runs the README quick start against one CLI binary. CI runs it on each build, and the release workflow runs it on each packaged archive it can execute.
- Scheduled and manual fuzz workflow, `fuzz/campaign.py`, versioned seeds, and a stable-Rust replay test for saved fuzz inputs.
- `squishdb analyze --advise [--seed N] [--where EXPR]`, `Database::advise_cluster`, and `analyze_database_with_advice` estimate from a held-out sample which `CLUSTER BY` key makes a table smaller. They give no recommendation if the low end of the predicted saving is below 2%.
- `squishdb optimize --target size|speed|balanced` plans a smaller or faster layout without changing the file. `--apply PLAN` rewrites the planned tables after it checks that the plan is current. In Rust, use `squishdb::optimize`.
- `memory_limit` in `DbOptions` and `SET memory_limit` end a statement with `Error::MemoryLimit` instead of using more working memory. `Database::scan_batches` is public.
- Published benchmark results for flights, NYC taxi, GitHub Archive, ClickBench, and TPC-H data in `docs/benchmarks/`, and a GitHub Actions workflow that measures them again.

### Changed

- File locks on targets without `flock` or `LockFileEx` use a path-keyed table inside the process, so the library compiles for wasm.
- `benchmarks/update_charts.py` and `benchmarks/generate_social_assets.py` refuse a `v2_results.json` that `bench_v2.py` did not verify, and the speed chart prints "slower" when SquishDB loses.
- `benchmarks/bench_v2.py` measures Parquet and SquishDB in both original and clustered row order, checks the rows and their order in all four files, and reports load time with and without clustering. It used to compare clustered SquishDB files with Parquet files in original order.
- `benchmarks/update_charts.py` writes the row order tables in `README.md` and refuses a `v2_results.json` without all four measurements for each dataset.
- `SharedDatabase` writes the MVCC log record before the WAL frame.
- A failed automatic checkpoint no longer fails the commit that triggered it.
- Upgrading a `SQSHDB04` file replaces its old superblock, so `v0.4` reports an error instead of opening the state before the upgrade.
- `WalFile::read_frames` and `read_frames_from` take the superblock instead of its generation.
- MVCC snapshots, transactions, and savepoints share the catalog and the buffered rows with the committed state instead of copying them. A write copies the 64-row chunks and the table metadata that it changes. `TableEntry.pages`, `Catalog.tables`, and `Catalog.indexes` in `squishdb::storage` now hold `Shared<T>` values, which dereference to the old types.
- `VACUUM`, and the clustered `squishdb import` that calls it, sorts rows and index entries in at most 64 MiB each and spills the rest to `.vacuum-sort-<n>` files next to the database. It used to hold every decoded row of a table in memory. `benchmarks/vacuum_memory.py` measures peak RSS and temporary bytes.
- `DELETE` with a single `<`, `<=`, `>`, or `>=` against a constant uses page zone maps. Pages where every row matches decode only their rowids, and mixed pages decode only the compared column and their rowids. Tables that foreign keys reference keep the full-row path.
- `squishdb migrate` returns an error for a table whose root is an index page. It used to import the table without rows.
- CSV, TSV, Arrow, and Parquet exports read the table page by page, so memory use no longer grows with the row count. Parquet row groups also close at about 64 MiB.
- Imports and `export-bin` no longer hold whole tables of wide rows in memory.
- INTEGER and REAL columns choose their codec by size after Brotli or Deflate. In the measured datasets, files with the Balanced profile are up to 18% smaller in original row order. Released v0.5 builds can read them. Loads can use more CPU time.
- INTEGER, TIMESTAMP, DECIMAL, and dictionary columns unpack faster. Eight uncached telemetry queries used 6% to 72% fewer CPU cycles at the default compression, depending on the query and the CPU core. The file format is unchanged.
- Lookups by `INTEGER PRIMARY KEY` decode only the selected columns. They used to decode every column of the page.
- `import-bin` with cluster keys encodes buffered rows once instead of twice. Median load times drop by 22% to 25% on the three benchmark datasets.
- The guide explains when to set `DbOptions.page_rows`. Measurements on five tables keep the default of 16,384 rows.
- `benchmarks/bench_v2.py` runs each engine in its own process and records raw latency samples, percentiles, peak memory, durable insert and checkpoint times, and the run settings. `benchmarks/update_charts.py` publishes the raw reports in `docs/benchmarks/`.
- `benchmarks/real_world.py` downloads its pinned sources and compares SquishDB with SQLite, DuckDB, and Parquet on flights, NYC taxi, GitHub Archive, ClickBench, and TPC-H data. It checks every result against SQLite.

### Fixed

- `benchmarks/bench_v2.py` compares every UUID lookup and `GROUP BY` value with SQLite in an untimed pass. It used to compare row counts only and print `exact match!`.
- `Database::backup_to` and `BACKUP TO` return an error inside an active transaction, and on a read-only handle whose committed rows are only in the WAL. Both cases used to succeed with a backup that lacked those rows.
- `BACKUP TO` on a `SharedDatabase` session includes deletes and schema changes that another handle committed to the WAL.
- A read-only backup returns `Error::Busy` if another process checkpointed after the handle opened.
- Backups return copy, flush, file sync, and directory sync errors. The destination changes only after the temporary file is synced, and an error after the rename says that the new backup is visible.
- Each backup creates its own temporary file, so simultaneous backups to one destination no longer overwrite or delete each other's copy.
- Fixed commits that recovery skipped after a checkpoint failed at the superblock fsync or the WAL truncate.
- Fixed statements outside a transaction that failed at the WAL append but stayed in memory and reached disk at the next checkpoint.
- Fixed commits that landed behind the bytes of a failed WAL append.
- Fixed MVCC commits that failed at the MVCC log but persisted, applied their rows twice in memory, and hid from conflict detection.
- Fixed missed MVCC conflicts after another process ran `VACUUM` and its new log grew past the old one.
- Fixed lost MVCC commits after a process died between a checkpoint and its WAL truncate, or inside a WAL append.
- Fixed a `Database` handle that kept the old catalog after `VACUUM` replaced the file and the reopen failed.
- Fixed a leftover `.vacuum` file after a failed `VACUUM`.
- Fixed a new database that could not open after an interrupted creation.
- Fixed a failed `bulk_insert` on a clustered table that dropped earlier unflushed rows and kept rejected ones.
- Fixed lost commits when opening a `SQSHDB04` file with a WAL. The reader rejected `v0.4` frames, and a writable open then deleted them.
- Fixed the first checkpoint of a `SQSHDB04` file, which overwrote the old catalog before the new one was active. A crash at that point made the file unreadable.
- An unknown tag in the newest superblock or catalog is now an error. Before, the open could use the previous generation and hide the last checkpoint.
- `squishdb export` and `export_csv_file` replace the destination only after the whole export succeeds. A failed export used to truncate the previous file.
- File exports reject the source database, its sidecar files, and symlinks or hard links to them.
- CSV, TSV, Arrow, and Parquet imports and `squishdb import-bin` keep all of their rows or none. A late UNIQUE, CHECK, NOT NULL, or FOREIGN KEY error, or a damaged later batch, used to leave earlier batches in an existing table.
- A process that dies during an import into a new table no longer leaves an empty table.
- An import that fails inside a transaction rolls back only its own rows.
- A checkpoint that reached the main file no longer returns an error when the WAL truncate after it fails.
- The README, guide, and website separate commands in `v0.5.0-alpha.3` from commands that need a build of `main`, and install the release from its Git tag because crates.io does not have it.
- `LIKE` ignores the case of ASCII letters only, as in SQLite, and `_` matches exactly one character. This changes query results for text with accented or other non-ASCII letters: `'Émile' LIKE 'é%'` was true and is now false.
- `LIKE` missed rows when the text contained a literal `%`, such as a URL-encoded string.
- The join planner estimates row counts from the distinct join keys, so joins on keys with few values no longer exhaust memory.
- A user column named `rowid` returned NULL after a checkpoint, and filters on it could miss rows.
- `DbOptions.page_rows = 0` panicked in `bulk_insert`. It now means the default.

## [0.5.0-alpha.3] - 2026-12-17

### Added

- CLI `-V` / `--version` flag printing `squishdb <version>`.
- One-line SHA-256 verified install and upgrade scripts (`site/install.sh` and `site/install.ps1`) plus `cargo-binstall` metadata in `Cargo.toml`.
- Prebuilt native shared libraries (`libsquishdb.so`, `libsquishdb.dylib`, `squishdb.dll`) and C/C++ headers (`include/squishdb.h`, `include/squishdb.hpp`) inside GitHub Release archives.
- Standalone PEP 427 Python wheel builder (`scripts/build_python_wheel.py`) bundling `libsquishdb` for Linux, macOS, and Windows.
- Zero-dependency npm postinstall downloader (`bindings/typescript/scripts/postinstall.mjs`) with SHA-256 verification and bundled `bin/` lookup.
- Multi-RID NuGet packaging (`runtimes/{linux-x64,win-x64,osx-arm64,osx-x64}/native/`), Java JAR artifact, and automated registry publish jobs in `.github/workflows/release.yml` for crates.io, PyPI, npm, and NuGet.
- Exported `squishdb.__version__` in the Python package.

## [0.5.0-alpha.2] - 2026-12-17

### Fixed

- Fixed `IN` lists with more than 256 entries on an indexed column, which dropped the entries past 256.
- Fixed foreign key cascades on `INTEGER PRIMARY KEY` parents.
- Fixed the duplicate check for a primary key of `i64::MAX`.
- Fixed MVCC foreign key rechecks when two transactions update the same parent row, and added read-only guards on MVCC handles.
- Fixed `CHECK` constraint text for unary negation.
- Fixed integer overflow in `LIMIT` plus `OFFSET`.
- Fixed vectorized comparisons between `REAL` columns and `i64` values.
- Replaced the O(N^2) JSON string parser in JSON-RPC mode. The parser now rejects numbers, nesting depth, and lines beyond fixed limits.
- Wrapped each `SquishDb` handle in a `Mutex` so concurrent FFI calls no longer race.

### Changed

- Storage now keeps two superblocks (A and B) and fails over to the other when it finds a corrupt catalog.
- `VACUUM` on Windows replaces the database file atomically.
- Opening a database falls back to read-only when the lock file cannot be written.
- SQLite import streams WAL frames and B-tree rows, applies `DEFAULT` backfill, and enforces size bounds on untrusted input.
- Varint, RLE, and bit-pack decoders validate their lengths before allocating.
- The page cache uses an O(1) slab-backed LRU. PAX decompression and column encoding borrow buffers instead of copying them. Bulk index builds sort in a single pass.
- Hardened the C, C++, C#, Go, Java, Python, and TypeScript bindings and the C headers.
- Regenerated the README benchmark charts and numbers from release builds.
- The C# package version now matches the other bindings. It was still `0.4.0-alpha.1`.

### Added

- `tests/audit_round4_regressions.rs` covers the fixes above.
- Static landing page, storage format article (`site/`), and GitHub Pages deploy workflow (`.github/workflows/pages.yml`).
- Reproducible PNG social preview and 2x chart generator (`benchmarks/generate_social_assets.py`).

## [0.5.0-alpha.1] - 2026-11-27

### Added

- Foreign keys with cascades, `CHECK` constraints, and savepoints.
- MVCC across processes.
- Parallel workers.
- B-tree indexes.
- Cost-based joins.
- Multi-column `GROUP BY`.
- `ALTER TABLE ... DROP COLUMN` and `RENAME COLUMN`.
- `WITHOUT ROWID` tables.
- SQLite import and migration (`SQSHDB05` format, with forward migration from `SQSHDB04`).
- C ABI (`libsquishdb`), JSON-RPC stdio mode (`squishdb rpc`), and parameterized SQL.
- Bindings for C, C++, C#, Go, Java, Python (DB-API 2.0), and TypeScript (Node.js, Bun, and Deno).
- CI that tests the Python and Node.js bindings on Linux, Windows, and macOS.
- Tagged release archives for Linux, Windows, and macOS with a `SHA256SUMS.txt` file.
- `benchmarks/verify_real_dataset.py` and crash durability tests.
- Storage and speed comparison charts in the README.

### Fixed

- Fixed a second round of audit bugs in MVCC, SQLite import, storage, and constraints.

## [0.4.0-alpha.1] - 2026-11-21

### Added

- First public commit. Single-file embedded SQL database with PAX-v4 columnar pages, per-column lossless compression, and a write-ahead log.

[0.5.0-alpha.3]: https://github.com/F1nnD3v/squishdb/compare/v0.5.0-alpha.2...v0.5.0-alpha.3
[0.5.0-alpha.2]: https://github.com/F1nnD3v/squishdb/compare/v0.5.0-alpha.1...v0.5.0-alpha.2
[0.5.0-alpha.1]: https://github.com/F1nnD3v/squishdb/releases/tag/v0.5.0-alpha.1
