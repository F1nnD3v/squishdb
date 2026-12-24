# Changelog

All notable changes to SquishDB are listed here. The format follows Keep a Changelog, and versions follow Semantic Versioning with alpha pre-release tags. The file format is `SQSHDB05`. Databases in `SQSHDB04` migrate forward on open.

## [Unreleased]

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
- `docs/FILE_FORMAT.md` with the byte layout and the proposed 1.0 compatibility policy, and `docs/RELEASE_CHECKLIST.md`.
- Upgrade tests on files written by each earlier release, and a CI job that runs the published releases against new files.

### Changed

- File locks on targets without `flock` or `LockFileEx` use a path-keyed table inside the process, so the library compiles for wasm.

- Upgrading a `SQSHDB04` file replaces its old superblock, so `v0.4` reports an error instead of opening the state before the upgrade.
- `WalFile::read_frames` and `read_frames_from` take the superblock instead of its generation.

### Fixed

- Fixed lost commits when opening a `SQSHDB04` file with a WAL. The reader rejected `v0.4` frames, and a writable open then deleted them.
- Fixed the first checkpoint of a `SQSHDB04` file, which overwrote the old catalog before the new one was active. A crash at that point made the file unreadable.
- An unknown tag in the newest superblock or catalog is now an error. Before, the open could use the previous generation and hide the last checkpoint.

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
