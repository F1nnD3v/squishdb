# Experiment 36: page size by row width

Issue: [#36](https://github.com/F1nnD3v/squishdb/issues/36). Measured on 2026-12-24 at commit `a935c9b` plus this experiment, on Windows 11 (x86-64).

## Decision

The default stays at 16,384 rows per page for every table. SquishDB does not get a byte-target rule, neither as the default nor as an opt-in. `DbOptions.page_rows` remains the way to choose another size.

- Page size barely changes the file. Between 4,096 and 65,536 rows, the largest difference from the default is 3.31%.
- Page size changes the cost of reading one row, because SquishDB decodes whole pages or whole column chunks. By primary key, 4,096-row pages take 0.21 to 0.29 times the time of the default, and 65,536-row pages take 3.4 to 4.8 times.
- The rule adds little to an explicit 4,096. With a 4 MiB target, it writes wide text at the same size and peak memory as 4,096. With a 1 MiB target, lookups on wide text use 2.6 MB instead of 9.9 MB, but the file grows by 8.05%.
- The rule is not stable. Two batches of the same wide text got 2,048 and 4,096 rows, because the average width sits near a power of two.
- 4,096 does not become the default. It makes the telemetry file 3.31% and the flights file 2.56% larger, triples the telemetry catalog, and [#18](https://github.com/F1nnD3v/squishdb/issues/18) chose 16,384 to avoid that.

For wide rows with many single-row reads or updates, set `page_rows: 4_096`. On the three wide tables here, that changes the file by at most 0.07% and cuts the peak memory of a primary key lookup by 72 to 78%.

## The rule

The prototype is `pick_page_rows` in `tests/experiment_36_page_size.rs`. For each `bulk_insert` batch it does this:

1. If the caller gives a size, use it.
2. Read at most 1,024 evenly spaced rows and add up their value bytes. Numbers count 8 bytes, text and BLOBs their length, NULL counts 0.
3. Divide the byte target by the average, limit the result to 1,024 to 65,536 rows, and round down to a power of two.

It has no random or time input. The tests build each table twice from the same batches and compare the file bytes. Different batches of the same rows can give different sizes.

The bounded sample can miss large BLOBs. A test hides one 64 MiB BLOB between two sampled rows, and the rule still picks 16,384. A rule that ships should add up exact lengths while it cuts each page. The lengths are already in memory.

## Data

All rows are synthetic, and row `i` depends only on `i`. The files use Balanced compression and one worker. Rows load in batches of 65,536.

| Table | Rows | Contents |
|---|---:|---|
| narrow telemetry | 262,144 | id, time, device, temperature, status. 35 value bytes per row. |
| wide text | 131,072 | id, integer, title, body of 600 to 1,300 bytes |
| mixed blobs | 131,072 | id, integer, kind, BLOB. 10% NULL, 1% from 8 to 64 KiB, the rest below 200 bytes. |
| changing widths | 131,072 | id, integer, note. 8-byte notes in the first half, 1,200 to 1,800 bytes in the second half. |
| flights, 21 columns | 262,144 | The columns of the flights table in `tests/catalog_and_page_size.rs`, plus id and an integer |

## File size and catalog share

A rule that picks the sizes of a fixed variant writes the same file, so it has no row of its own. That happens on telemetry (16,384 at 1 MiB, 65,536 at 4 MiB) and on flights (4,096 at 1 MiB, 16,384 at 4 MiB).

| Table | Variant | Pages | File bytes | Against 16,384 | Catalog bytes | Catalog share |
|---|---|---:|---:|---:|---:|---:|
| narrow telemetry | 4,096 | 64 | 520,353 | +3.31% | 2,335 | 0.449% |
| narrow telemetry | 16,384 | 16 | 503,657 | 0.00% | 731 | 0.145% |
| narrow telemetry | 65,536 | 4 | 500,247 | -0.68% | 288 | 0.058% |
| wide text | 4,096 | 32 | 37,044,716 | -0.07% | 961 | 0.003% |
| wide text | 16,384 | 8 | 37,068,928 | 0.00% | 307 | 0.001% |
| wide text | 65,536 | 2 | 36,873,158 | -0.53% | 137 | 0.000% |
| wide text | rule 1 MiB | 128 | 40,051,598 | +8.05% | 36,425 | 0.091% |
| wide text | rule 4 MiB | 48 | 37,041,784 | -0.07% | 1,426 | 0.004% |
| mixed blobs | 4,096 | 32 | 62,813,673 | 0.00% | 1,110 | 0.002% |
| mixed blobs | 16,384 | 8 | 62,815,144 | 0.00% | 345 | 0.001% |
| mixed blobs | 65,536 | 2 | 62,826,756 | +0.02% | 151 | 0.000% |
| mixed blobs | rule 1 MiB | 96 | 62,863,823 | +0.08% | 19,738 | 0.031% |
| mixed blobs | rule 4 MiB | 24 | 62,816,489 | 0.00% | 867 | 0.001% |
| changing widths | 4,096 | 32 | 27,486,356 | +0.03% | 12,362 | 0.045% |
| changing widths | 16,384 | 8 | 27,478,880 | 0.00% | 9,684 | 0.035% |
| changing widths | 65,536 | 2 | 27,544,978 | +0.24% | 8,193 | 0.030% |
| changing widths | rule 1 MiB | 66 | 27,590,024 | +0.40% | 27,117 | 0.098% |
| changing widths | rule 4 MiB | 33 | 27,549,365 | +0.26% | 9,161 | 0.033% |
| flights, 21 columns | 4,096 | 64 | 4,583,281 | +2.56% | 8,857 | 0.193% |
| flights, 21 columns | 16,384 | 16 | 4,468,976 | 0.00% | 6,464 | 0.145% |
| flights, 21 columns | 65,536 | 4 | 4,399,419 | -1.56% | 1,830 | 0.042% |

At 1,024 rows, the catalog grows because the 256-byte minimum budget is enough for a Bloom filter on the integer column. At 4,096 rows, that filter does not fit its budget on wide text, so the catalog stays small.

## Time

The 16,384 column is the median in milliseconds. The other columns are ratios to it within the same round, as median (minimum to maximum), over 7 rounds and 3 for encode. Other builds ran on the machine at the same time, so read ratios near 1 as no difference.

Each query opens the file again, so no page is in the SquishDB cache. The file is in the operating system cache. "Scan narrow" sums one integer column. "Scan payload" reads the wide column, or groups by a key on telemetry and flights. "Range 1000" reads all columns of 1,000 consecutive ids. "Point index" reads one column through a B-tree. "Update" is one `UPDATE` by id, and "checkpoint" is the `CHECKPOINT` after it. "Encode" encodes the first batch at the size of that batch.

| Table | Operation | 16,384 | 4,096 | 65,536 | Rule 1 MiB | Rule 4 MiB |
|---|---|---:|---:|---:|---:|---:|
| narrow telemetry | scan narrow | 4.05 ms | 1.39x (1.04-2.21) | 1.06x (0.73-1.52) | as 16,384 | as 65,536 |
| narrow telemetry | scan payload | 4.29 ms | 1.25x (1.13-1.82) | 0.99x (0.81-1.26) | as 16,384 | as 65,536 |
| narrow telemetry | range 1000 | 8.07 ms | 0.32x (0.25-0.44) | 4.74x (4.31-5.32) | as 16,384 | as 65,536 |
| narrow telemetry | point pk | 6.80 ms | 0.23x (0.15-0.33) | 4.82x (3.67-6.13) | as 16,384 | as 65,536 |
| narrow telemetry | point index | 0.62 ms | 0.78x (0.36-4.66) | 1.39x (0.99-2.59) | as 16,384 | as 65,536 |
| narrow telemetry | update | 11.96 ms | 0.20x (0.16-0.30) | 4.36x (3.70-5.40) | as 16,384 | as 65,536 |
| narrow telemetry | checkpoint | 10.97 ms | 1.05x (1.00-1.72) | 1.02x (0.87-1.18) | as 16,384 | as 65,536 |
| narrow telemetry | encode | 47.16 ms | 0.95x (0.83-0.96) | 1.06x (1.01-1.09) | as 16,384 | as 65,536 |
| wide text | scan narrow | 2.16 ms | 1.23x (0.28-1.71) | 0.73x (0.39-1.05) | 1.63x (1.15-3.70) | 1.23x (0.44-2.23) |
| wide text | scan payload | 986.22 ms | 0.96x (0.87-1.20) | 1.25x (0.84-1.53) | 0.91x (0.83-1.13) | 0.87x (0.74-1.19) |
| wide text | range 1000 | 91.64 ms | 0.25x (0.16-0.63) | 4.18x (1.97-6.29) | 0.13x (0.08-0.18) | 0.21x (0.13-0.60) |
| wide text | point pk | 93.06 ms | 0.29x (0.19-0.36) | 3.41x (2.65-6.58) | 0.07x (0.05-0.26) | 0.21x (0.12-0.32) |
| wide text | point index | 65.79 ms | 0.34x (0.23-0.54) | 3.95x (2.96-7.00) | 0.08x (0.06-0.23) | 0.23x (0.15-0.37) |
| wide text | update | 84.66 ms | 0.32x (0.25-0.51) | 4.97x (3.80-7.86) | 0.08x (0.05-0.10) | 0.22x (0.13-0.40) |
| wide text | checkpoint | 17.20 ms | 0.73x (0.32-1.36) | 0.80x (0.38-1.77) | 0.78x (0.36-5.01) | 0.87x (0.29-2.95) |
| wide text | encode | 1495.84 ms | 1.30x (1.21-1.49) | 0.94x (0.86-1.37) | 0.91x (0.84-1.07) | 1.46x (1.18-1.58) |
| mixed blobs | scan narrow | 2.08 ms | 0.95x (0.77-1.43) | 1.06x (0.64-1.52) | 1.53x (1.11-1.96) | 1.51x (0.96-2.07) |
| mixed blobs | scan payload | 113.57 ms | 0.97x (0.56-1.44) | 1.50x (1.35-2.17) | 0.79x (0.46-0.86) | 0.92x (0.65-1.56) |
| mixed blobs | range 1000 | 21.35 ms | 0.22x (0.19-0.39) | 4.05x (2.70-5.89) | 0.11x (0.08-0.32) | 0.30x (0.15-0.51) |
| mixed blobs | point pk | 20.92 ms | 0.21x (0.16-0.26) | 3.66x (2.95-5.64) | 0.06x (0.03-0.08) | 0.24x (0.11-0.49) |
| mixed blobs | point index | 8.50 ms | 0.29x (0.24-0.39) | 3.43x (2.59-4.66) | 0.09x (0.06-0.21) | 0.30x (0.14-0.64) |
| mixed blobs | update | 45.86 ms | 0.34x (0.21-1.71) | 3.11x (1.53-4.29) | 0.14x (0.04-0.50) | 0.25x (0.10-0.97) |
| mixed blobs | checkpoint | 103.05 ms | 1.04x (0.17-4.85) | 0.86x (0.42-2.54) | 0.98x (0.57-2.02) | 1.05x (0.57-5.83) |
| mixed blobs | encode | 323.86 ms | 2.17x (1.16-2.27) | 0.62x (0.36-0.67) | 1.18x (0.85-1.59) | 1.21x (0.93-1.36) |
| changing widths | scan narrow | 1.60 ms | 1.21x (0.99-1.29) | 1.00x (0.60-1.66) | 1.61x (0.75-3.56) | 1.25x (0.71-1.71) |
| changing widths | scan payload | 658.56 ms | 1.00x (0.89-1.08) | 1.18x (0.95-1.75) | 1.01x (0.74-1.08) | 1.02x (0.81-1.11) |
| changing widths | range 1000 | 103.49 ms | 0.22x (0.17-0.59) | 3.57x (3.20-4.75) | 0.12x (0.09-1.60) | 0.21x (0.09-3.48) |
| changing widths | point pk | 103.08 ms | 0.25x (0.16-0.40) | 4.07x (3.21-5.37) | 0.06x (0.03-1.58) | 0.13x (0.09-6.61) |
| changing widths | point index | 81.96 ms | 0.26x (0.16-0.86) | 3.95x (3.56-5.23) | 0.07x (0.06-1.80) | 0.13x (0.11-5.70) |
| changing widths | update | 102.17 ms | 0.24x (0.14-0.33) | 4.18x (3.14-5.23) | 0.06x (0.04-1.51) | 0.13x (0.10-5.39) |
| changing widths | checkpoint | 17.69 ms | 1.04x (0.61-7.12) | 1.02x (0.72-4.48) | 1.19x (0.77-9.62) | 1.12x (0.62-8.05) |
| changing widths | encode | 35.56 ms | 1.01x (0.87-1.49) | 1.30x (1.05-1.61) | 1.16x (1.00-1.22) | 1.10x (1.02-1.34) |
| flights, 21 columns | scan narrow | 3.48 ms | 1.37x (1.14-3.48) | 0.93x (0.30-1.97) | as 4,096 | as 16,384 |
| flights, 21 columns | scan payload | 6.63 ms | 1.18x (0.49-1.79) | 0.97x (0.57-1.41) | as 4,096 | as 16,384 |
| flights, 21 columns | range 1000 | 21.27 ms | 0.25x (0.22-0.69) | 4.32x (4.25-4.99) | as 4,096 | as 16,384 |
| flights, 21 columns | point pk | 18.61 ms | 0.28x (0.18-0.32) | 4.69x (3.88-5.20) | as 4,096 | as 16,384 |
| flights, 21 columns | point index | 0.75 ms | 0.77x (0.55-0.95) | 1.70x (1.58-2.64) | as 4,096 | as 16,384 |
| flights, 21 columns | update | 28.07 ms | 0.26x (0.22-0.32) | 4.32x (3.98-4.97) | as 4,096 | as 16,384 |
| flights, 21 columns | checkpoint | 14.71 ms | 1.16x (0.85-8.21) | 0.98x (0.77-4.67) | as 4,096 | as 16,384 |
| flights, 21 columns | encode | 175.26 ms | 0.98x (0.87-1.15) | 1.35x (1.21-1.43) | as 4,096 | as 16,384 |

Four fixed-size scans were slower than the default in every round. At 4,096, both telemetry scans (1.39 and 1.25 times) and the narrow flights scan (1.37 times) took longer. At 65,536, the payload scan of mixed blobs took 1.50 times as long. The ranges of all other fixed-size scans include 1. With the 1 MiB rule, the median scan of one narrow column takes 1.5 to 1.6 times as long.

## Peak memory

Megabytes of heap that the operation adds at its peak, counted by the allocator. These numbers do not depend on machine load. "Bytes appended" is the median growth of the file by one update and its checkpoint. It contains the small last page, which the checkpoint writes again, and the whole catalog. The checkpoint itself peaks at 34 to 35 MB in every variant.

| Table | Operation | 4,096 | 16,384 | 65,536 | Rule 1 MiB | Rule 4 MiB |
|---|---|---:|---:|---:|---:|---:|
| narrow telemetry | scan payload | 0.13 | 0.38 | 1.44 | as 16,384 | as 65,536 |
| narrow telemetry | range 1000 | 2.58 | 6.38 | 25.51 | as 16,384 | as 65,536 |
| narrow telemetry | point pk | 1.60 | 6.38 | 25.51 | as 16,384 | as 65,536 |
| narrow telemetry | point index | 0.36 | 0.46 | 0.93 | as 16,384 | as 65,536 |
| narrow telemetry | update | 1.76 | 7.03 | 28.11 | as 16,384 | as 65,536 |
| narrow telemetry | Bytes appended | 2518 | 919 | 469 | as 16,384 | as 65,536 |
| wide text | scan payload | 10.72 | 38.33 | 240.83 | 3.96 | 10.72 |
| wide text | range 1000 | 15.72 | 39.68 | 163.17 | 4.80 | 15.72 |
| wide text | point pk | 9.92 | 39.68 | 163.17 | 2.62 | 9.92 |
| wide text | point index | 9.21 | 35.95 | 147.46 | 2.72 | 9.21 |
| wide text | update | 9.92 | 39.68 | 163.17 | 2.62 | 9.92 |
| wide text | Bytes appended | 2421 | 1741 | 1553 | 37905 | 2883 |
| mixed blobs | scan payload | 7.27 | 20.66 | 126.28 | 4.00 | 11.69 |
| mixed blobs | range 1000 | 9.13 | 21.37 | 85.38 | 3.48 | 9.86 |
| mixed blobs | point pk | 5.87 | 21.37 | 85.38 | 2.24 | 9.86 |
| mixed blobs | point index | 5.01 | 17.05 | 67.22 | 1.96 | 7.84 |
| mixed blobs | update | 6.04 | 22.02 | 87.97 | 2.32 | 10.18 |
| mixed blobs | Bytes appended | 1870 | 1095 | 898 | 20501 | 1610 |
| changing widths | scan payload | 15.96 | 67.46 | 277.87 | 6.07 | 12.14 |
| changing widths | range 1000 | 22.61 | 67.21 | 268.77 | 9.10 | 18.19 |
| changing widths | point pk | 14.59 | 67.21 | 268.77 | 9.10 | 18.19 |
| changing widths | point index | 14.35 | 65.35 | 260.43 | 3.83 | 7.32 |
| changing widths | update | 14.59 | 67.21 | 268.77 | 10.26 | 20.52 |
| changing widths | Bytes appended | 14374 | 11698 | 10209 | 29149 | 11160 |
| flights, 21 columns | scan payload | 0.12 | 0.43 | 1.67 | as 4,096 | as 16,384 |
| flights, 21 columns | range 1000 | 9.74 | 24.16 | 96.60 | as 4,096 | as 16,384 |
| flights, 21 columns | point pk | 6.05 | 24.16 | 96.60 | as 4,096 | as 16,384 |
| flights, 21 columns | point index | 0.40 | 0.61 | 1.40 | as 4,096 | as 16,384 |
| flights, 21 columns | update | 6.15 | 24.56 | 98.19 | as 4,096 | as 16,384 |
| flights, 21 columns | Bytes appended | 9447 | 7049 | 2399 | as 4,096 | as 16,384 |

With 65,536-row pages, one lookup on the table with changing widths needs 269 MB. The page cache holds 64 pages, whatever their size, so its worst case grows with the page size too.

## Code that assumes one row count

| Place | Behavior | With other page sizes |
|---|---|---|
| Logged inserts, `auto_checkpoint_rows` | Fixed at 32,768 rows for all tables together. It does not follow `page_rows`. | With `page_rows` at 65,536, 262,144 inserted rows gave 8 pages of 32,768 rows instead of 4. |
| `bulk_insert` flush | Flushes at `page_rows`, or at 16 times that with `CLUSTER BY` | A clustered table buffers up to 1,048,576 rows at 65,536. |
| Checkpoint tail | Rewrites the last page if it has fewer than `page_rows / 2` live rows | One new row on wide text appended 0.6 MB at 4,096, 2.3 MB at 16,384 and 9.2 MB at 65,536. A per-table rule must compare with the size of that table. |
| Bloom filters | At most 8,192 bytes and at least 2 bits per distinct value, so none above 32,768 distinct values | On a unique text column without an index, 20 lookups read 207 of 1,280 pages at 4,096, 82 of 320 at 16,384, and 80 of 80 at 65,536. |
| Dictionary codecs | At most 8,192 distinct values per page for integers and for text and BLOBs | A column with more distinct values in a larger page falls back to another codec. |
| Deleted slots | A sorted `u32` list per page, and each delete reads the rowids of every page in its rowid range | Correct at any size. Larger pages decode more rowids per delete. |
| Indexes | Entries hold a page id and a `u32` slot. Blocks hold 4,096 entries. | Correct at any size. |
| Parallel scans | Start at 4 pages, or at 2 pages with 16,384 rows. One page is the smallest unit of work. | A table of 262,144 rows at 65,536 has 4 pages, so at most 4 workers. |
| Page cache | `cache_pages` counts pages, not bytes | Memory grows with the page size. |
| `VACUUM` | Uses the `page_rows` of the current connection for all tables | A size from an earlier connection is lost. |
| `optimize` plans | A plan stores `page_rows`, and `apply_optimize` rejects it on a connection with another value | Plan and apply with the same `page_rows`. |
| Column chunks | Raw length is a `u32` | A column that averages 64 KiB per row reaches the 4 GiB limit at 65,536 rows, and `encode_pax_page` returns an error. This comes from the code, not from a run. |

## Overriding the page size

An explicit `page_rows` is exact. `bulk_insert` and `VACUUM` write pages of that many rows, and only the last page is shorter. Logged inserts also stop at `auto_checkpoint_rows`. The [guide](../GUIDE.md#choosing-the-page-size) has an example.

The value belongs to the connection and the file does not store it. Set it on each writable open, or the next `VACUUM` returns the tables to 16,384 rows. The C and Python bindings take the same option. A value of 0 means the default in all three. The command line has no option for it.

## Compatibility

The row count is a field in each page, so pages of several sizes can share a file without a format change. The tests cover this:

- One file with pages of 125, 500 and 2,000 rows, for all five tables. The tests roll back a delete and an update across all sizes, delete a whole page, update through each size, reopen with sizes 64 and 5,000, query an index and run `VACUUM` at two sizes. Every step compares all rows.
- Five files from the 0.4.0 and 0.5.0 alpha releases, four of them with a WAL, with sizes 3 and 65,536. The tests insert, delete, reopen and run `VACUUM`.

## When to look again

The larger cost is in the reader. `WHERE id = ?` decodes every column of the page and copies all its rows into the cache, even if the query needs one column. A lookup through an index decodes only the columns it needs. On telemetry, one column through the index took 0.62 ms, and all five columns by primary key took 6.80 ms. Give primary key lookups the indexed path first, then measure this again.

A per-table size would also need a stored table option, so that `VACUUM` and later connections keep it. That is a catalog change and needs a new format version under [the format policy](../FILE_FORMAT.md#adding-a-codec-or-tag).

## Reproduce

```bash
cargo test --release --test experiment_36_page_size
cargo test --release --test experiment_36_page_size -- --ignored --nocapture --test-threads=1
```

The second command took 4 minutes.
