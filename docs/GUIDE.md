# SquishDB installation and usage guide

This guide covers `v0.6.0-alpha.6`. The examples use `./target/release/squishdb`, the path of a [source build](#build-from-source). With an installed release, type `squishdb` instead. SquishDB uses the `SQSHDB05` PAX-v4 format with automatic forward migration from `SQSHDB04`.

## Prerequisites and installation

SquishDB compiles as pure Rust with three crate dependencies (`brotli`, `flate2`, `crc32fast`) and no C toolchain. Install Rust 1.83 or newer from [rustup.rs](https://rustup.rs).

### Install the released CLI with Cargo

```bash
cargo install --git https://github.com/F1nnD3v/squishdb --tag v0.6.0-alpha.6 squishdb
```

Run `squishdb --version` to confirm the binary is on your `PATH`. The [README](../README.md#prebuilt-binaries-install-or-upgrade) has the prebuilt binary installers.

### Build from source

```bash
git clone https://github.com/F1nnD3v/squishdb.git
cd squishdb
cargo build --release
```

Cargo writes the release binary to `./target/release/squishdb` on Linux and macOS, or `.\target\release\squishdb.exe` on Windows. Use that path so your shell does not pick an older `squishdb` from your `PATH`.

### Use as a Rust dependency

Add this line to `Cargo.toml`:

```toml
[dependencies]
squishdb = { git = "https://github.com/F1nnD3v/squishdb", tag = "v0.6.0-alpha.6" }
```

Remove `tag` to build against `main`.

## CLI and REPL

```text
squishdb <file.sqdb>                                  Interactive SQL REPL
squishdb <file.sqdb> -c "<SQL>"                       Execute SQL statement(s)
squishdb stats <file.sqdb>                            Show storage, index & cache stats
squishdb check <file.sqdb> [--full] [--json]          Verify a database or backup without changing it
squishdb analyze <file.sqdb> [--table T] [--sample N] [--json]
                 [--advise [--seed N] [--where EXPR]] Suggest a CLUSTER BY key
                                                      Report storage bytes per column without changing the file
squishdb optimize <file.sqdb> --target size|speed|balanced [--table T] [--query SQL]
                  [--sample N] [--seed N] [--out PLAN] [--json]
                                                      Plan a smaller or faster layout, change nothing
squishdb optimize <file.sqdb> --apply PLAN [--json]   Rewrite the file as the reviewed plan says
squishdb migrate <src.sqlite> <dst.sqdb> [--profile P] [--cluster tbl:c1,c2] [--threads N]
                 [--verify]                           Migrate SQLite 3 database directly to .sqdb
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

`import`, `export`, `check`, `analyze`, `optimize`, and `migrate --verify` are new in `v0.6.0-alpha.1`. Older releases treat the first five words as database file names and open the REPL.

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

New in `v0.6.0-alpha.1`.

`squishdb analyze` shows which columns, indexes, and overhead take the space:

```bash
./target/release/squishdb analyze market.sqdb                              # page headers only
./target/release/squishdb analyze market.sqdb --table ticks --sample 4     # decode 4 pages for codecs and text sizes
./target/release/squishdb analyze market.sqdb --table ticks --json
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

### Choosing a CLUSTER BY key

New in `v0.6.0-alpha.1`.

`squishdb analyze --advise` estimates how much smaller each table gets if `VACUUM` sorts it by another key. This script writes 200,000 readings from 50 interleaved devices:

```python
import random

rng = random.Random(1)
temp = [rng.uniform(10, 30) for _ in range(50)]
hum = [rng.uniform(30, 70) for _ in range(50)]
with open("readings.csv", "w", newline="\n") as f:
    f.write("ts,device,temp,humidity,battery_mv\n")
    for i in range(200000):
        d = rng.randrange(50)
        temp[d] += rng.uniform(-0.05, 0.05)
        hum[d] += rng.uniform(-0.05, 0.05)
        f.write(f"{1700000000 + i},dev-{d:02},{temp[d]:.2f},{hum[d]:.2f},{3600 + d * 7}\n")
```

```bash
./target/release/squishdb import plant.sqdb readings.csv --table readings
./target/release/squishdb analyze plant.sqdb --table readings --advise --where "device = 'dev-07'" --where "ts >= 1700150000"
```

The advice follows the storage report:

```text
CLUSTER BY advice for readings: change the key
(device) saves bytes: 35.0% estimated, 32.9% to 37.3%.
To apply it: ALTER TABLE "readings" CLUSTER BY ("device"); VACUUM;
Sample: 196608 of 200000 live rows, 49152 to pick from 13 keys and 147456 to measure. Seed 0. 1243 ms.
  order                 total         pages      rowids     catalog     indexes  saving (range)
  current order        904545        903844         302         701           0  baseline
  rowid order          904545        903844         302         701           0  0.0% (-1.0% to 1.0%)
  (device)             587519        586780      201762         739           0  35.0% (32.9% to 37.3%), picked
  (device, ts)         587518        586780      201762         738           0  35.0% (32.9% to 37.3%)
  (battery_mv)         587521        586780      201762         741           0  35.0% (32.9% to 37.3%)
  (ts)                 904543        903844         302         699           0  0.0% (-1.0% to 1.0%)
Rows read for device = 'dev-07':
  current order   100.0%
  rowid order     100.0%
  (device)         11.1%
  (device, ts)     11.1%
  (battery_mv)     11.1%
  (ts)            100.0%
Rows read for ts >= 1700150000:
  current order    22.2%
  rowid order      22.2%
  (device)        100.0%
  (device, ts)    100.0%
  (battery_mv)    100.0%
  (ts)             22.2%
VACUUM writes a second file of about 589214 bytes before it replaces the first.
VACUUM applies the key with 16384 rows per page and the balanced profile.
Rows outside the sample compress like the sampled ones.
Savings leave out what VACUUM alone reclaims from deleted rows and small pages.
Reads count zone map and Bloom filter pruning in the sample, not index use or time.
```

After the `ALTER TABLE` and `VACUUM` lines from the plan, the file went from 905,082 to 587,286 bytes, 35.1% less. The `ts` filter shows the price. In time order it reads 22.2% of the rows, and by device it reads all of them.

- **Sample.** The command reads at most 24 pages' worth of rows per table, from early, middle and recent parts, and includes buffered rows. It picks the key on one quarter of them and measures it on the rest. `--sample PAGES` changes the limit, `--seed N` moves the sampled rows, and the same seed on the same data gives the same plan. `keys_tried` and `columns_skipped` in the JSON plan say what the search covered.
- **Bytes.** `total` is the pages with rowids, plus the table's catalog entries and index blocks, scaled from the sample to all rows. Compare orders by the saving, because the scaled byte counts can be off by more.
- **Range.** The range covers the spread between three separate parts of the sample and the change in saving as the sample grows. It is a guide and not a guarantee. The command recommends a key only if the low end is at least 2%.
- **No recommendation.** The command also stops if the table has fewer than 65,536 live rows. If the range is wide, a larger `--sample` can settle it, mostly on tables with thousands of interleaved keys.
- **Rows read.** Each `--where` shows the share of rows in pages that zone maps and Bloom filters cannot skip. It needs `--table`. It does not count indexes, and the command does not use it to pick a key. Without `--where` the plan says nothing about query speed.

`--json` adds the same plan as `cluster_plan` to each table, or `null` without `--advise`. If the command cannot read a sampled page, the table gets no plan, `problems` names the page, and the exit code is 2. `source` has the generation, WAL size and live rows that the plan was made from, so run the command again if one of them has changed. `recommended_key` is `null` unless `decision` is `recommend`. The other decisions are `not_enough_rows`, `no_candidate`, `current_key_is_best`, `saving_too_small` and `saving_uncertain`. `baseline` and `selected` are positions in `layouts`. `vacuum_temp_bytes` is the estimated size of the second file that `VACUUM` writes with the selected key.

Planning writes no temporary files and does not change the database. On a table with 1,000,000 rows it took a median of 2.7 seconds and at most 144 MiB of memory on a busy desktop, or 6.9 seconds and 324 MiB with `--sample 64`. The [comparison with real rewrites](experiments/42-cluster-advice.md) lists the errors, including the poor predictions.

### Change a table's layout

New in `v0.6.0-alpha.1`.

`squishdb optimize` picks a `CLUSTER BY` key and a compression profile for each table. It plans first and changes nothing. `--out` saves the plan, and only `--apply` with that file rewrites the database. This example uses `plant.sqdb` from the previous section:

```bash
./target/release/squishdb optimize plant.sqdb --target size --table readings --out plan.json \
  --query "SELECT AVG(temp) FROM readings WHERE device = 'dev-07'" \
  --query "SELECT device, MAX(humidity) FROM readings WHERE ts >= 1700150000 GROUP BY device"
./target/release/squishdb optimize plant.sqdb --apply plan.json
```

| Target | Picks | Rewrites only if |
|---|---|---|
| `size` | The fewest bytes of pages and index blocks | The table gets at least 2% smaller |
| `speed` | The shortest total time of the `--query` workload, and the smallest layout within 5% of it | The workload takes at least 10% less time |
| `balanced` | With a workload, the fewest bytes among layouts that take at most 10% more time. Without one, the fewest bytes with the `balanced` profile | The table gets at least 2% smaller |

`speed` needs at least one `--query`. A query must be a single `SELECT` that reads only the `--table` table. The time of a workload is the sum over its queries, so repeat a query to give it weight. `size` reports the times but does not use them.

The planner encodes up to 24 pages' worth of rows per table in temporary databases in the system's temporary directory, and `--sample PAGES` changes that limit. It tries the current key, the key from `analyze --advise`, and for `speed` and `balanced` also the filtered columns of the queries. It compares the keys with one profile and then tries other profiles with the best key. Every time is the median of 5 runs that start with empty page caches.

#### Measured example

These are the results for the 200,000 readings, one run per target on a busy desktop. The first query filters by device, the second by time.

| Target | Layout | Table bytes before | Predicted | Achieved | First query, before and after | Second query, before and after |
|---|---|---|---|---|---|---|
| `size` | `(device)`, `balanced` | 903,384 | 585,456 | 585,456 | 1.97 ms, 0.28 ms | 1.35 ms, 2.26 ms |
| `speed` | `(device)`, `none` | 903,384 | 910,248 | 910,249 | 2.13 ms, 0.22 ms | 1.40 ms, 1.44 ms |
| `balanced` | `(device)`, `balanced` | 903,384 | 585,456 | 585,456 | 2.13 ms, 0.26 ms | 1.48 ms, 1.92 ms |

The rows were in time order. Sorting by device makes the first query faster and the second one slower. The predictions for the second query were too low, 0.74 to 1.62 ms, and times this short vary between runs. Planning took 19 to 35 seconds and each rewrite less than a second. `max` was not the smallest profile here. It took 592,008 bytes.

This planner encoded the whole table, so its byte predictions match. On 1,000,000 rows of the same kind it sampled 393,216, predicted 2,932,503 bytes and got 2,940,125.

#### What a rewrite does

1. It opens the database with the exclusive lock. Any other connection or snapshot makes it stop with `Database busy`.
2. It stops if a table already has its planned layout, because there is nothing to do. It refuses the plan if the generation, the catalog checksum or the WAL size changed since planning, if the plan has an unknown column, profile or version, or if the volume has less free space than the plan needs. Linux, macOS and Windows on 64-bit processors report free space. On other platforms a full disk stops the rewrite later, with the same result for your data.
3. It runs a checkpoint and writes a second file through the same path as [`VACUUM`](#vacuum-memory-and-disk-space). Only the planned tables are encoded again. The pages and index blocks of all other tables are copied byte for byte.
4. It syncs the second file, reads it back with a full `check`, and compares the schemas, the indexes, and the rowid and values of every row in the rewritten tables with the original.
5. It replaces the original file and reports predicted and achieved bytes and times.

The file does not store a profile. Rows that you insert later use the profile of their own connection, and `VACUUM` encodes every table with the profile of the connection that runs it.

#### If a rewrite fails or you want the old layout

- After an error or a killed process, the database has either its old layout or the complete new one. Open it as usual. `squishdb check <file> --full` confirms that every object is readable.
- A killed process can leave `mydb.sqdb.vacuum` and `mydb.sqdb.vacuum-sort-<n>` behind. The next rewrite or `VACUUM` removes them.
- If the error says that the plan is stale, make a new plan.
- To go back, run `VACUUM readings SORT BY old_key;`. SQL has no statement that removes a key. In Rust, call `db.set_cluster_by("readings", vec![])` and then `db.vacuum()`. A backup from `BACKUP TO 'before.sqdb'` keeps the old file exactly.

### Query latency

Benchmark newline-delimited queries in a single process without startup overhead:

```bash
squishdb bench-lookup demo.sqdb < queries.sql
```

### Importing and exporting files

New in `v0.6.0-alpha.1`.

Load a CSV or TSV file into a new or existing table with `import`, and write any table back out with `export`:

```bash
./target/release/squishdb import market.sqdb quotes.csv --table quotes --cluster symbol,ts
./target/release/squishdb import market.sqdb fills.tsv --table fills --no-header --profile max
./target/release/squishdb export market.sqdb quotes quotes-copy.csv
```

SquishDB picks the format from the file extension (`.csv`, `.tsv`, `.parquet`, `.pq`, `.arrow`, `.feather`, `.ipc`). Pass `--format csv|tsv|parquet|arrow` to override the extension. Use `--delimiter <char>` (or `--delimiter tab`) to set a custom field separator and `--no-header` for headerless CSV or TSV files.

When importing into a new table from CSV or TSV, SquishDB infers `INTEGER`, `REAL`, or `TEXT` per column and keeps zero-padded strings (`01234`) and leading-plus strings (`+14155550199`) as `TEXT`. Create the table first to enforce your own schema. Empty unquoted fields import as `NULL`, quoted empty strings (`""`) import as empty `TEXT`, and `BLOB` values use the `\x` hex form.

An import is one unit. If it returns an error, the table keeps its previous rows, indexes, and next generated key, and an import that would have created a table leaves none. Run the corrected file again without cleaning up first. A process that dies during an import leaves the complete old or the complete new state.

Outside a transaction, SquishDB writes the imported pages to the main file and publishes them with one checkpoint at the end, so only page metadata and new index entries stay in memory. If you call `import_csv`, `import_arrow`, or `import_parquet` between `db.begin()` and `db.commit()`, a failed import rolls back only its own rows, and the outer transaction decides whether a successful one stays. The rows then stay in memory until the commit. In our test, 1,000,000 four-column CSV rows peaked at 650 MB inside a transaction and 21 MB outside one.

With `--cluster`, `squishdb import` runs `VACUUM` after the import commits. If only that step fails, the command prints a warning and exits with 0. Do not import the file again.

Export writes to a temporary `.squishdb-export-N.tmp` file in the destination directory, syncs it, and renames it over the destination. A failed export keeps the previous file. The destination directory must allow new files, and a killed process can leave the temporary file behind. Export rejects the source database, its sidecar files such as `-wal` and `.lock`, and links to them. Pipes and devices such as `/dev/stdout` get the bytes directly, so a failed export can leave partial output there.

In Rust, `export_csv_file`, `arrow_io::export_arrow_file`, and `arrow_io::export_parquet_file` follow these rules. `export_csv`, `export_arrow`, and `export_parquet` accept any writer, and the caller must discard partial output after an error.

Imports outside a transaction pass rows on in batches of about 16 MiB, and write pages once about 64 MiB of rows wait. This also holds for `import-bin` and the SQLite migration. `import-bin` reads the next batch while the workers encode the current one, so it holds both. It loads a table without keys, indexes, constraints, `CLUSTER BY` and `BLOB` columns as columns instead of rows, up to four pages in a batch. In such a load an INTEGER codec that has not made the last eight pages smaller is tried on one page in four, unless the size of the column changes. This can make a file larger than `VACUUM` or the `max` profile would, which always try every codec. An indexed table still collects its new index entries in memory until the checkpoint at the end.

Exports, `export-bin` included, read the table page by page, so memory use does not grow with the row count. These buffers set the limit:

- Decoded pages. Workers read ahead up to one page each while the estimated decoded size stays within 32 MiB. A page above that is decoded alone. New pages end once their rows take 64 MiB in memory. Files from older versions can hold larger pages, which `VACUUM` splits. The estimate counts a `TEXT` value repeated within a page once.
- Arrow and Parquet record batches of at most 65,536 rows and 16 MiB. A row above 16 MiB gets its own batch. A single value above 2 GiB fails with an error.
- The Parquet row group. It stays in memory until it reaches 1,048,576 rows or about 64 MiB encoded.

Page metadata loads when the database opens and still grows with the file.

CSV and TSV work in the default build with no extra crates. Parquet and Arrow IPC require optional Cargo features and Rust 1.88 or newer:

```bash
cargo build --release --features arrow         # Arrow IPC only
cargo build --release --features parquet       # Parquet and Arrow IPC
cargo build --release --features parquet-zstd  # adds Zstd Parquet pages (needs a C compiler)
```

With the `parquet` feature, the same commands take Parquet and Arrow IPC files:

```bash
./target/release/squishdb export market.sqdb quotes quotes.parquet
./target/release/squishdb export market.sqdb quotes quotes.arrow
```

### Migrating from SQLite

The `--verify` flag is new in `v0.6.0-alpha.1`.

```bash
./target/release/squishdb migrate legacy.sqlite archive.sqdb --verify
```

Without `--verify`, `migrate` writes the destination directly and prints row and index counts. With `--verify`, it does the following:

1. It hashes the SQLite file and its `-wal` file.
2. It migrates into `archive.sqdb.verify_tmp`, closes that file, and reopens it read-only.
3. It reads the source again and compares each table's row count, values, columns, defaults, constraints, `CLUSTER BY` columns, and indexes. Row order does not matter. Repeated rows count.
4. It hashes the source again and stops with an error if a byte changed.
5. It replaces `archive.sqdb`.

If any step fails, the source and the previous `archive.sqdb` keep their contents. `archive.sqdb` stays locked during the run, so the command returns an error if another handle has it open.

| Exit code | Meaning | Destination |
|---|---|---|
| 0 | Every row and index entry matches, and nothing was left out | Replaced |
| 1 | An error stopped the run, for example because the source changed | Kept |
| 2 | The migrated data differs from the source | Kept |
| 3 | Every row and index entry matches, but the source has objects or properties that SquishDB does not support. The report lists them as `not migrated` | Replaced |

The report names tables, columns, and indexes, and never prints row values. There is no sampling mode, because a comparison that ignores row order has to read every row.

**Source snapshot.** `migrate` includes committed frames from the `-wal` file and ignores uncommitted ones. `--verify` does not lock the SQLite file. If a writer changes it during the run, or an interrupted transaction left a `-journal` file, stop the writers or migrate a copy made with `sqlite3 legacy.sqlite ".backup copy.sqlite"`.

**Type conversions.** SQLite can store any type in any column, and SquishDB columns have one type. Verification accepts a conversion only if it can be reversed, and reports the number of values that changed type:

| Source value | Column type in SquishDB | Accepted |
|---|---|---|
| INTEGER | REAL | If the REAL is exact. These are not counted, because SQLite also stores whole REAL values as integers |
| REAL | INTEGER | If the value is whole and fits |
| INTEGER or REAL | TEXT or BLOB | Finite values, as decimal text |
| TEXT | INTEGER or REAL | If the number prints as the same text, so `12` but not `012` |
| TEXT | BLOB | Yes, as UTF-8 bytes |
| BLOB | TEXT | If the bytes are valid UTF-8 |
| TEXT with invalid UTF-8 or UTF-16 | any | No |

Anything else, such as `'abc'` in an `INTEGER` column, exits with 2. A plain `migrate` stores NULL or a rounded value there. Columns without a declared type and date columns become TEXT, and `NUMERIC` and `DECIMAL` columns become REAL.

**Not migrated.** The report lists views, triggers, virtual tables, partial and expression indexes, multi-column `UNIQUE` constraints, collations other than `BINARY`, generated column expressions, `ON CONFLICT` clauses, `CHECK`, `DEFAULT`, and foreign key clauses that SquishDB cannot parse, and `AUTOINCREMENT` counters that are ahead of the largest id. It does not list `sqlite_stat` tables, `STRICT`, or `WITHOUT ROWID`. Tables without an `INTEGER PRIMARY KEY` get new rowids, and verification does not compare them.

**Limits.** Verification compares sums of 128-bit hashes with random keys, so its memory use does not grow with the number of rows. It holds one destination page or index block at a time, plus the committed pages of the SQLite WAL. Migration and verification share the same SQLite file parser, so verification cannot find a mistake in that parser.

In Rust, `squishdb::migrate_sqlite_verified` returns a `VerifiedMigration`. Check its `outcome()`, because a mismatch is a report and not an `Err`.

## Using SquishDB in Rust

### Opening a database

```rust
use squishdb::{Database, DbOptions};
use squishdb::pax::CompressionProfile;

// Default: Balanced compression, 16,384 rows per page (4,096 before v0.6), buffered WAL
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
    memory_limit: Some(256 << 20), // None by default, see "Working memory"
};
let mut durable_db = Database::open_with_options("durable.sqdb", opts)?;

// Shared read-only connection (multiple readers can open the same file at once)
let mut ro_db = Database::open_readonly("data.sqdb")?;

// Multi-threaded and cross-process multi-writer MVCC engine
let shared = squishdb::SharedDatabase::open("concurrent.sqdb")?;
let mut conn = shared.connect();
```

### Choosing the page size

SquishDB writes 16,384 rows per page by default. A read of one row decodes the selected columns of a whole page, so `SELECT *` costs more per lookup on tables with wide rows. If your rows are wider than about 500 bytes and you mostly read or update single rows, open the database with 4,096-row pages:

```rust
let opts = DbOptions { page_rows: 4_096, ..DbOptions::default() };
let mut db = Database::open_with_options("documents.sqdb", opts)?;
```

On a table with 1 KB of text per row, this cut the memory of a primary key lookup from 39.6 MB to 9.9 MB and changed the file size by 0.06%. On a narrow telemetry table, the file grew by 6%. [Experiment 36](experiments/36-page-size.md) has the measurements.

The file does not store this setting. Pass the same value on each writable open, because `VACUUM` rewrites all tables with the page size of the current connection.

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

let plan = db.advise_cluster("metrics", &squishdb::advise::AdviseOptions::default())?;
if let Some(key) = &plan.recommended_key {
    println!("{}: {}", key.join(", "), plan.reason);
}

db.backup_to("metrics-backup.sqdb")?;

let report = squishdb::check_database("metrics-backup.sqdb", true)?; // true = full mode
assert_eq!(report.outcome(), squishdb::CheckOutcome::Verified);
```

## SQL reference

### Data types

| SQL type names | Internal type | Notes |
|---|---|---|
| `INTEGER`, `INT`, `BIGINT`, `SMALLINT`, `TINYINT`, `BOOLEAN`, `BOOL` | `i64` | `TRUE` is `1`, `FALSE` is `0` |
| `REAL`, `FLOAT`, `DOUBLE`, `NUMERIC`, `DECIMAL` | `f64` | Bit-exact round-trip |
| `TEXT`, `VARCHAR`, `CHAR`, `STRING`, `CLOB` | UTF-8 `String` | Escape single quotes as `''` |
| `BLOB`, `BYTES`, `BINARY`, `VARBINARY` | `Vec<u8>` | Hex literals like `X'DEADBEEF'` |

#### Integer overflow

INTEGER arithmetic never wraps. `+`, `-`, `*`, `/` and unary minus fail with an `integer overflow` error if the result does not fit in 64 bits. SQLite returns a rounded REAL there. For a rounded result in SquishDB, make one side a REAL, as in `CAST(a AS REAL) * b`.

- `SUM` over integers fails only if the exact total does not fit. Partial sums may leave the range and come back, so row order does not matter. A running `SUM(...) OVER (ORDER BY ...)` fails if one of its rows has a total that does not fit.
- `AVG` adds REAL values, so it rounds and never overflows. An expression inside it can, as in `AVG(a + 1)`.
- The last digits of `AVG`, and of `SUM` over REAL values, can change when pages end at other rows, for example after `VACUUM`.
- An expression in the `SELECT` list, `GROUP BY`, `ORDER BY` or an aggregate fails only for rows that `WHERE` keeps. NULL operands give NULL, and a `CASE` branch that is not taken is not computed.
- In `WHERE`, a condition that fails does not matter for a row that another condition joined with `AND` removes, in either order. The same holds for `OR` if another condition is true.
- An `UPDATE`, `INSERT` or `DELETE` that fails changes no rows. An open transaction stays open and keeps its earlier changes.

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
- `WHERE` with 3-valued `NULL` logic: `AND`, `OR`, `NOT`, `IS [NOT] NULL`, `[NOT] BETWEEN`, `[NOT] IN (...)`, `[NOT] IN (SELECT ...)`, `[NOT] LIKE`, and `CASE WHEN ... THEN ... ELSE ... END`. `LIKE` ignores the case of ASCII letters only, as in SQLite, so `'É' LIKE 'é'` is false. `_` matches one character.
- Single-column and multi-column vectorized `GROUP BY`, `HAVING`, `COUNT(*)`, `COUNT([DISTINCT] expr)`, `SUM`, `AVG`, `MIN`, and `MAX`. `GROUP BY` also takes expressions, `SELECT` aliases, and the numbers of result columns, as in `GROUP BY 1`.
- Time-series functions `TIME_BUCKET`, `NOW`, `FIRST`, and `LAST`. See [Time series](#time-series).
- `INSERT INTO t [(cols)] SELECT ...`.
- Window functions: `ROW_NUMBER()`, `RANK()`, `COUNT(*) OVER (...)`, `SUM(...) OVER (...)`, and `AVG(...) OVER (...)` with SQL `RANGE` peer-tie semantics when `ORDER BY` is present.
- `ORDER BY ... [ASC|DESC]`, `LIMIT`, and `OFFSET`. `ORDER BY 2` sorts by the second column of the result. A parameter, as in `ORDER BY ?`, is a value and not a column number.
- `EXPLAIN <SELECT>` to print the execution plan and pruning counts.
- `PRAGMA STATS;` to print the storage and cache report.

### Time series

New in `v0.6.0-alpha.1`.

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

`GROUP BY` accepts a `SELECT` alias such as `bucket`. A real column with the same name takes precedence over the alias. In `ORDER BY`, a name that several result columns have means the first one with an alias or from a `*`, as in SQLite. In `HAVING` and in `ORDER BY` expressions, a `GROUP BY` column takes precedence over an alias with its name. `INSERT INTO t [(cols)] SELECT ...` runs the `SELECT` to completion before the first insert, so it can read from its own target table.

Grouping by `TIME_BUCKET` uses the hash aggregate path, not the vectorized `GROUP BY`. Empty buckets do not appear in the output.

#### Retention deletes

`DELETE FROM t WHERE ts < <constant>` compares the cutoff with the minimum and maximum of `ts` on each page. `<=`, `>`, and `>=` work the same way, and the constant can be an expression such as `NOW('ms') - 30 * 86400000`, which SquishDB evaluates once per statement.

| Page | What the delete reads |
|---|---|
| No row matches | Nothing |
| Every row matches and `ts` has no `NULL` | Rowids |
| Some rows match, or the page has no exact bounds | `ts` and rowids |

Rows with a `NULL` timestamp stay. Other predicates, including two conditions joined with `AND`, read every column of each page that may match. So does a delete from a table that a foreign key references. Load rows in time order, or use `CLUSTER BY (ts)`, so that most pages are entirely expired or entirely kept.

A delete does not shrink the file. It appends the deleted rowids to the WAL. The next checkpoint drops fully deleted pages from the catalog, and `VACUUM` rewrites the file without them and returns the space.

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
SET memory_limit = '256MB';        -- working memory per statement, 0 for no limit (the default)
PRAGMA foreign_keys = ON;          -- toggle foreign key enforcement (ON by default)
PRAGMA format_version;             -- inspect on-disk format version (5)

CHECKPOINT;                        -- flush WAL and hot buffers into PAX-v4 pages
VACUUM;                            -- reclaim deleted slots and re-cluster all tables
VACUUM readings SORT BY device, ts; -- update CLUSTER BY and vacuum in one step
BACKUP TO 'snapshot.sqdb';         -- atomic online backup
```

### Working memory

By default a statement uses as much memory as it needs. `SET memory_limit = '256MB'`, `Database::set_memory_limit` or `DbOptions.memory_limit` set a limit in bytes. Units are B, KB, MB and GB in powers of 1024. A statement that needs more ends with `Error::MemoryLimit`, code 9 in the C API. It returns no partial result, and a failed write changes nothing. Inside a transaction the earlier statements stay, so you can still commit or roll back.

The limit counts estimated bytes of live data, not the process. Resident memory is higher because of the items under "Outside the limit" and the free memory that the allocator keeps. To keep a process below 512 MiB, start with 256 MB and measure with your own data. The command `squishdb optimize` has no option for the limit. Each connection of a `SharedDatabase` has its own limit.

| Operation | With a limit | Without a limit |
|---|---|---|
| `scan_batches`, exports | Reads ahead less. Error if one page is above the limit | About 32 MiB of pages |
| Imports, `bulk_insert` | Writes shorter pages. Error if the index entries do not fit | 64 MiB of rows, plus index entries |
| `VACUUM`, `Database::apply_optimize` | Smaller sort buffers and more sort files. Error if one page is above the limit | [64 MiB per sort](#vacuum-memory-and-disk-space) |
| `GROUP BY` and aggregates on one table | Error if the groups or the values of `COUNT(DISTINCT)` do not fit | Grows with the groups and those values |
| `ORDER BY` with `LIMIT` on one table | Error if the first rows do not fit | Grows with `LIMIT` plus `OFFSET` |
| Joins, other `ORDER BY` queries, `SELECT DISTINCT`, aggregates over a join, `COUNT(DISTINCT)` of a BLOB, windows, CTEs, subqueries | Error if their rows do not fit | Grows with the rows |
| `UPDATE`, `DELETE` | Error if the changed rows do not fit | Grows with the changed rows |
| Transactions, savepoints | Error in the statement that passes the limit | Grows with the written rows |
| `CREATE INDEX` | Error if the entries do not fit | Grows with the rows |

Queries do not spill to disk. `LIMIT` cuts the result after the scan, so it does not reduce the memory of the scan. `ORDER BY` with `LIMIT` on one table is an exception if `EXPLAIN` shows `TOP`. It keeps the sort keys of at most twice as many rows as `LIMIT` plus `OFFSET`, or 64, for each worker, and reads the other columns for the rows of the result. An inner join reads the join keys of a table with four or more pages first. It then counts only the rows that have a partner, if the other side is smaller. A range in `WHERE` does if the table is sorted by that column, such as a `CLUSTER BY` column or a timestamp in insert order, because SquishDB then skips the pages outside the range.

Outside the limit:

- Rows after the call returns them. `query` and `execute` build the complete result, which counts until they return, and then your program owns it. Rows you pass to `insert_batch` or `bulk_insert` are yours too.
- The page cache, the column cache, the cache of decompressed column chunks and the index block cache. The chunks take up to 1 MiB per page of `cache_pages`, which is 64 MiB by default. Scans also keep up to 16 MiB of unused column buffers for the next page. With a limit, each of them gets at most a sixteenth of it, or one entry.
- The table catalog, with the metadata of every page and index. It grows with the file.
- The WAL replay when a database opens, and rows that another connection committed. A lower limit never hides committed rows.
- The compressor. With the `max` profile each worker takes 32 MiB or more, because Brotli allocates a table of that size for a column chunk of 64 KiB or less. Every checkpoint does this once, for the catalog, in the `balanced` profile as well. Set fewer workers if you use `max` on a small machine.

To read more rows than fit in memory, use one of these instead of `SELECT *`:

- In Rust, `Database::scan_batches(table, |rows| ...)` calls your closure with one decoded page of rows at a time.
- From the command line, `squishdb export` writes the table to a file and `squishdb export-bin` writes it to standard output.
- From SQL and the bindings, read one key range per query, such as `WHERE ts >= ? AND ts < ?` on a column the table is sorted by. Each result is still complete in memory, so choose ranges that fit.

[MEMORY.md](MEMORY.md) has measured process sizes per operation.

## Compression tips

SquishDB picks the smallest lossless codec per column per 16,384-row page, so default tables compress well already. Clustering took the IoT file in our [benchmark](../README.md#file-size-by-row-order) from 10.0x to 24.4x smaller than SQLite. Four choices make files smaller:

1. **Cluster on low-cardinality columns first, then timestamp.** For example, `CLUSTER BY (device_id, ts)` or `CLUSTER BY (service, level, ts)`. Grouping identical prefixes together improves Delta, RLE, front-coded dictionaries, and zone-map page pruning at the same time. Run `VACUUM;` after loading unsorted data.
2. **Use `INTEGER PRIMARY KEY`.** SquishDB maps it directly onto the page's internal delta-encoded `rowid` stream, so that column takes zero extra bytes on disk.
3. **Pick the compression profile for your workload.**
   - `CompressionProfile::Balanced` (default): adaptive Brotli, Zlib, or Raw per chunk. Best default.
   - `CompressionProfile::Max`: strongest compression for archival tables, roughly 5% to 15% smaller on text and JSON at higher write CPU cost.
   - `CompressionProfile::Fast`: Zlib fast mode for write-heavy workloads. It compares fewer codecs by stored size than the other two.
   - `CompressionProfile::None`: columnar encodings only (Delta, FOR, RLE, Dictionary) with no general-purpose compressor.
4. **Run `CHECKPOINT;` after bulk writes.** Uncheckpointed rows sit uncompressed in `.sqdb-wal` until `auto_checkpoint_rows` (default 32,768) or an explicit `CHECKPOINT;`.

## VACUUM memory and disk space

`VACUUM` reads each table a few pages at a time and writes the new file as it goes. The row sort holds up to 64 MiB of decoded rows, and all index sorts together hold another 64 MiB. With a [`memory_limit`](#working-memory), each of the two gets at most an eighth of it. Beyond that, `VACUUM` writes sorted runs to disk and merges them. A table without `CLUSTER BY` skips the row sort if its pages do not overlap in rowid. Updates of older rows and `INTEGER PRIMARY KEY` values inserted out of order cause such overlaps.

Two things can push memory above these limits. `VACUUM` decodes whole pages, so an existing page of large text or BLOB values must fit in memory. New pages end once their rows take 64 MiB in memory. The page and index directory in the catalog also stays in memory, as it does for any open database.

`VACUUM` needs free disk space next to the database for these files:

| File | Size |
|---|---|
| `mydb.sqdb.vacuum` | The compacted database, which replaces `mydb.sqdb` at the end |
| `mydb.sqdb.vacuum-sort-<n>` | Uncompressed rows of one table at a time if the row sort spills, plus the uncompressed index entries. A sort that needs an extra merge pass takes twice its size |

`VACUUM` deletes both kinds of file if it fails, for example on a full disk, and the old database stays in place. A killed process can leave them behind. The next `VACUUM` removes them, or you can delete them while no process has the database open.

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

A commit that returns an error did not persist, unless `Error::is_commit_outcome_unknown` returns true. [DURABILITY.md](DURABILITY.md) defines each result and lists the failures the tests cover.

[FILE_FORMAT.md](FILE_FORMAT.md) describes the byte layout, which releases read which files, and how upgrades work.

Opening a `SQSHDB04` file for writing upgrades it at the first checkpoint or on close, and older releases cannot read it afterwards. Back it up with the old release first. A read-only open leaves it unchanged.

## Backups and recovery

Run `BACKUP TO` while the database is open:

```sql
BACKUP TO '/path/to/backup-2026-11-21.sqdb';
```

Or from Rust:

```rust
db.backup_to("/path/to/backup-2026-11-21.sqdb")?;
```

A successful backup holds every committed row the caller can see, and the file opens without a WAL or any other sidecar. SquishDB checkpoints the WAL and copies the database to a temporary file with a unique name next to the destination. It syncs that file, then replaces the destination atomically (`MoveFileExW` on Windows, `rename` on Unix).

Some states return an error instead of an older snapshot:

| State | Result | How to retry |
|---|---|---|
| `Database` with an active transaction | Error | `COMMIT` or `ROLLBACK`, then back up |
| `SharedDatabase` session, with or without a transaction | Copies the latest committed state, without the session's own uncommitted rows | Not needed |
| Read-only `SharedDatabase` session | Error | Use a read-write session |
| `Database::open_readonly`, and the WAL held committed rows at open | Error | Run `CHECKPOINT` on a writable handle, reopen the read-only handle |
| `Database::open_readonly`, and another process checkpointed since | `Error::Busy` | Reopen the read-only handle |

If the copy, the flush, the file sync, or the replacement fails, the call returns that error, removes its temporary file, and leaves the previous backup untouched. On Unix, SquishDB also syncs the directory after the rename. If only that sync fails, the error says that the new backup is already visible, because a power loss may still undo the rename. Run the backup again. On Windows, `MOVEFILE_WRITE_THROUGH` covers this step.

A process killed during a backup can leave a `<destination>.<pid>-<n>.backup_tmp` file. Delete it once no backup is running.

For offline copies, run `CHECKPOINT;`, close the writer, and copy the single `.sqdb` file with `cp`, `rsync`, or `aws s3 cp`.

### Checking a file

New in `v0.6.0-alpha.1`.

```bash
./target/release/squishdb check archive.sqdb                # structural checks
./target/release/squishdb check archive.sqdb --full --json  # read everything, print one JSON object
```

`check` never repairs a file and never writes to the main file or the WAL. It creates the same lock sidecars as a read-only open. On read-only media it runs without them.

The default mode reads both superblocks, the catalog, the WAL, and every page header. It checks checksums, bounds, overlaps, row counts, deleted slots, and the table and columns behind each index. It lists the column chunks, rowid chunks, and index blocks that it did not read under `skipped`.

`--full` also reads those, one page or index block at a time. It checks each column against its zone map and Bloom filter, and compares every index with the live rows of its table.

| Exit code | JSON `result` | Meaning |
|---|---|---|
| 0 | `verified` | Full mode read and verified every reachable object |
| 0 | `structure_ok` | The default checks passed. Damage in column data or index blocks can still exist |
| 1 | none, the error goes to stderr | The check did not run: wrong arguments, missing file, unsupported format, or a writer holds the lock |
| 2 | `corrupt` | `problems` names each damaged table, page, column, index block, or WAL byte offset. Row values are never printed |
| 3 | `incomplete` | No damage was found, but the database changed while the check ran without its lock files. Run it again |

Crash leftovers appear under `notes` and do not fail the check:

- An unfinished last WAL frame, or WAL frames that a checkpoint already wrote to the main file.
- A damaged superblock slot when the other slot holds the newest commit, or when the WAL can replay the interrupted checkpoint.
- Bytes after the end of the committed data.

These cases are corruption, because opening the file would drop committed data:

- The newest catalog is damaged, even if the older superblock still opens.
- A superblock slot is damaged, data follows the surviving generation, and no WAL can replay it.
- A WAL frame is complete but fails its CRC32, or a damaged frame comes before a valid one. With `sync_wal = false`, a power loss can also leave a last frame like this.

`check` reads WAL frames and their operations but does not apply them. Index comparisons cover the last checkpoint. A `SharedDatabase` can keep committing during a check. The result then covers the generation that the check started with, and `changed_during_check` is true. `VACUUM` and `Database::open` return `Error::Busy` until the check ends.

## Tests and benchmarks

```bash
cargo test --release

# Run a single test binary
cargo test --release --test integration
cargo test --release --test fuzz_and_crash
cargo test --release --test adversarial_bugs
cargo test --release --test audit_regressions

# Injected storage failures at each persistence boundary
cargo test --release --lib fault_tests
```

Benchmark scripts require Python 3, plus `pyarrow` 25 or newer if you want the Apache Parquet comparison:

```bash
# Peak RSS, temporary bytes, and time of VACUUM
python3 benchmarks/vacuum_memory.py

python3 benchmarks/compare_sqlite.py balanced
python3 benchmarks/compare_industry.py
python3 benchmarks/bench_v2.py          # add --smoke for a short run
python3 benchmarks/test_bench_verification.py
python3 benchmarks/test_latency.py
```

`bench_v2.py` compares every query value with SQLite after the timed runs. It exits nonzero on a mismatch and names the query, key, column, and both values. It also writes Parquet and SquishDB files in original and clustered row order, and exits nonzero if a file holds different rows or a different order. [BENCHMARKS.md](BENCHMARKS.md) explains the smoke run, the full comparison and the report format.

`python3 benchmarks/memory_budget.py` measures the peak memory of large operations. [MEMORY.md](MEMORY.md) has the results and the report format.

## Troubleshooting

**`Error::Busy` on open.** Another process, or another `Database` handle in the same process, holds the exclusive write lock on that `.sqdb` file. Close the writer or open extra handles with `Database::open_read_only`.

**`Memory limit exceeded`.** The message names the step and its size. Raise `memory_limit`, read fewer rows or columns, or use a method from [Working memory](#working-memory) that streams.

**File size did not drop after `DELETE`.** Deletes write slot tombstones instead of rewriting compressed pages. Run `VACUUM;` to rebuild pages and reclaim space.

**Slow single-row `INSERT` loop.** With `sync_wal = true`, each auto-commit insert waits for a disk fsync (a median of 5,008 rows/sec in our [throughput report](benchmarks/throughput_results.json), on a volume that skips disk cache flushes). Wrap loops in `BEGIN; ... COMMIT;`, or call `insert_batch` or `bulk_insert`.

**Verifying index or vectorized execution.** Prefix any `SELECT` with `EXPLAIN` to see whether SquishDB used the metadata `COUNT(*)` path, vectorized `GROUP BY`, a columnar hash aggregate, paged secondary index lookup, zone-map pruning, or Bloom pruning.
