# SquishDB in the browser

This page loads a CSV into a SquishDB file inside the browser tab and compares the file size with the CSV, the gzipped CSV, and a vacuumed SQLite file. The engine is the same Rust code as the native library, compiled to WebAssembly. Nothing leaves the tab.

## Run it locally

```bash
./demo/wasm/build.sh                       # needs rustup, builds demo/wasm/squishdb.wasm
python3 -m http.server -d demo/wasm 8000   # any static server works
```

Open http://localhost:8000. Browsers block ES modules on `file://` URLs, so the page needs a server. Click "Use sample data" or drop a CSV file.

Run the Node smoke test after a build:

```bash
node demo/wasm/test.mjs
```

## How it works

- `build.sh` builds the library for `wasm32-wasip1`. The module exports the C ABI from `src/ffi.rs` (`squishdb_open_with_options`, `squishdb_execute`, `squishdb_bulk_insert`, and the rest) plus `squishdb_wasm_alloc` and `squishdb_wasm_free`, which let JavaScript copy strings into wasm memory.
- `squishdb.js` gives the module a WASI host with an in-memory file system (`MemFS`). The engine opens, writes, renames, and truncates its `.sqdb`, WAL, and lock files through `std::fs`, and each file is a byte array in JavaScript. The host defines 31 `wasi_snapshot_preview1` functions (27 implemented calls and 4 `ENOSYS` stubs).
- `csv.js` parses the CSV, picks the delimiter, and infers `INTEGER`, `REAL`, or `TEXT` per column. Values with leading zeros, such as zip codes, stay `TEXT`.
- `app.js` creates the table, loads rows through `squishdb_bulk_insert` in chunks of 50,000, runs a checkpoint, and reads the file size from `MemFS`. "Compare with SQLite" loads sql.js 1.17.0 from cdn.jsdelivr.net with a subresource integrity hash, inserts the same rows, runs `VACUUM`, and measures `db.export()`.

## What blocked the build and what changed

| Blocker | Change |
| --- | --- |
| `src/lock.rs` only had `flock` (Unix) and `LockFileEx` (Windows) backends, so neither wasm target compiled. | Targets without either now use a path-keyed lock table inside the process. A second writer on the same path still gets `Busy`. A blocking lock that would wait returns `WouldBlock`, because wasm runs on one thread and the wait would never end. |
| `std::fs` returns `Unsupported` on `wasm32-unknown-unknown`. | The demo uses `wasm32-wasip1` and supplies file calls from JavaScript. `wasm32-unknown-unknown` compiles, and CI checks it, but opening a database there fails at runtime. |
| Threads. | No change needed. `ParallelPool` falls back to one thread when `thread::Builder::spawn` fails, which it always does on wasip1. |
| Memory mapping. | No change needed. The engine reads and writes through `std::fs::File` and does not use mmap. |

## Limits

- The lock table covers one wasm instance. Two tabs or two workers that share a file system would not see each other's locks.
- A Rust panic aborts the wasm instance. Reload the page to recover.
- The page parses the whole CSV in JavaScript before loading it. A 33 MB, 1,000,000-row CSV loads in about 3 seconds in Node 22. Much larger files may run out of tab memory.
- `squishdb.wasm` is 2.3 MB, or 0.87 MB gzipped.

## Measured in Node 22 on the sample data

The sample generator in `app.js` makes 100,000 sensor rows (3.15 MB of CSV).

| Format | Size |
| --- | --- |
| CSV | 3.15 MB |
| CSV gzip | 648 KB |
| SQLite after VACUUM (sql.js 1.17.0) | 3.45 MB |
| SquishDB, balanced profile | 134 KB |

Generated data repeats more than real data. Treat these numbers as a check that the demo works, not as a benchmark.
