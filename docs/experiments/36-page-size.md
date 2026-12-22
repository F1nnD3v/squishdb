# Experiment 36: page size by row width

Issue: [#36](https://github.com/F1nnD3v/squishdb/issues/36). Measured on 2026-12-22 at commit `f8b09b0` plus this experiment, on Windows 11 (x86-64).

## Decision

The default stays at 16,384 rows per page for every table. SquishDB does not get a byte-target rule, neither as the default nor as an opt-in. `DbOptions.page_rows` remains the way to choose another size.

- Page size barely changes the file. Between 4,096 and 65,536 rows, the largest difference from the default is 3.31%.
- Page size changes the cost of reading one row, because SquishDB decodes whole pages or whole column chunks. By primary key, 4,096-row pages take 0.17 to 0.22 times the time of the default, and 65,536-row pages take 3.3 to 11 times.
- The rule adds little to an explicit 4,096. With a 4 MiB target, it writes wide text at the same size and peak memory as 4,096. With a 1 MiB target, lookups on wide text use 2.7 MB instead of 9.9 MB, but the file grows by 8.05%.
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

The 16,384 column is the median in milliseconds. The other columns are ratios to it within the same round, as median (minimum to maximum), over 7 rounds and 3 for encode. The machine ran other builds at about 94% CPU load, so read ratios near 1 as no difference.

Each query opens the file again, so no page is in the SquishDB cache. The file is in the operating system cache. "Scan narrow" sums one integer column. "Scan payload" reads the wide column, or groups by a key on telemetry and flights. "Range 1000" reads all columns of 1,000 consecutive ids. "Point index" reads one column through a B-tree. "Update" is one `UPDATE` by id, and "checkpoint" is the `CHECKPOINT` after it. "Encode" encodes the first batch at the size of that batch.

| Table | Operation | 16,384 | 4,096 | 65,536 | Rule 1 MiB | Rule 4 MiB |
|---|---|---:|---:|---:|---:|---:|
| narrow telemetry | scan narrow | 4.70 ms | 1.06x (0.62-1.41) | 0.84x (0.45-1.29) | as 16,384 | as 65,536 |
| narrow telemetry | scan payload | 4.15 ms | 1.44x (1.25-1.48) | 0.99x (0.83-1.82) | as 16,384 | as 65,536 |
| narrow telemetry | range 1000 | 10.83 ms | 0.31x (0.13-0.76) | 10.57x (2.63-14.48) | as 16,384 | as 65,536 |
| narrow telemetry | point pk | 9.77 ms | 0.17x (0.13-0.40) | 11.01x (8.22-16.29) | as 16,384 | as 65,536 |
| narrow telemetry | point index | 0.85 ms | 0.75x (0.36-1.43) | 2.01x (0.64-3.96) | as 16,384 | as 65,536 |
| narrow telemetry | update | 15.21 ms | 0.19x (0.06-0.25) | 9.26x (3.16-13.18) | as 16,384 | as 65,536 |
| narrow telemetry | checkpoint | 69.05 ms | 0.87x (0.43-1.61) | 0.93x (0.43-1.24) | as 16,384 | as 65,536 |
| narrow telemetry | encode | 120.91 ms | 0.77x (0.62-1.13) | 1.25x (1.17-1.29) | as 16,384 | as 65,536 |
| wide text | scan narrow | 1.88 ms | 1.17x (0.36-1.46) | 1.06x (0.30-1.93) | 2.11x (0.48-5.05) | 1.31x (0.29-1.43) |
| wide text | scan payload | 2241.15 ms | 0.75x (0.40-1.57) | 0.93x (0.43-1.53) | 0.78x (0.46-1.27) | 0.83x (0.50-1.62) |
| wide text | range 1000 | 231.22 ms | 0.20x (0.12-0.84) | 3.72x (1.93-13.32) | 0.13x (0.03-0.25) | 0.35x (0.19-0.78) |
| wide text | point pk | 231.58 ms | 0.21x (0.10-0.81) | 4.00x (2.16-6.68) | 0.02x (0.01-0.06) | 0.21x (0.02-0.58) |
| wide text | point index | 153.21 ms | 0.29x (0.16-0.48) | 3.92x (2.18-7.39) | 0.03x (0.02-0.09) | 0.15x (0.05-0.55) |
| wide text | update | 241.13 ms | 0.18x (0.16-0.42) | 2.95x (2.23-7.20) | 0.03x (0.02-0.16) | 0.24x (0.15-0.35) |
| wide text | checkpoint | 77.39 ms | 0.96x (0.29-4.08) | 1.42x (0.20-3.11) | 1.26x (0.12-9.48) | 0.40x (0.07-8.71) |
| wide text | encode | 3829.84 ms | 0.87x (0.69-3.08) | 0.67x (0.58-1.14) | 0.87x (0.75-1.27) | 1.52x (0.84-3.98) |
| mixed blobs | scan narrow | 1.70 ms | 1.18x (0.48-1.23) | 1.01x (0.16-1.43) | 1.73x (0.27-1.87) | 1.62x (0.37-2.72) |
| mixed blobs | scan payload | 161.66 ms | 0.99x (0.56-1.59) | 1.45x (0.70-2.19) | 0.63x (0.42-0.97) | 0.92x (0.45-1.66) |
| mixed blobs | range 1000 | 29.37 ms | 0.25x (0.16-0.80) | 3.59x (2.23-4.71) | 0.09x (0.05-0.34) | 0.21x (0.16-0.63) |
| mixed blobs | point pk | 23.87 ms | 0.22x (0.14-0.42) | 3.85x (2.30-11.39) | 0.05x (0.03-0.14) | 0.24x (0.16-0.43) |
| mixed blobs | point index | 8.44 ms | 0.34x (0.23-0.47) | 5.40x (3.14-8.97) | 0.10x (0.07-0.31) | 0.35x (0.25-0.99) |
| mixed blobs | update | 45.77 ms | 0.27x (0.05-1.07) | 3.26x (1.50-8.59) | 0.06x (0.01-0.58) | 0.26x (0.06-2.01) |
| mixed blobs | checkpoint | 219.66 ms | 0.76x (0.11-4.37) | 0.63x (0.09-63.48) | 1.09x (0.13-3.72) | 0.37x (0.15-2.40) |
| mixed blobs | encode | 632.56 ms | 1.31x (1.16-2.27) | 0.53x (0.34-0.94) | 1.32x (0.71-1.66) | 1.00x (0.98-1.23) |
| changing widths | scan narrow | 1.75 ms | 1.04x (0.46-1.65) | 0.96x (0.54-1.34) | 1.51x (0.89-3.70) | 1.28x (0.69-1.38) |
| changing widths | scan payload | 655.23 ms | 0.96x (0.31-1.46) | 1.32x (0.47-1.76) | 1.04x (0.34-2.37) | 1.29x (0.31-1.71) |
| changing widths | range 1000 | 99.86 ms | 0.21x (0.12-0.95) | 4.47x (1.75-5.66) | 0.14x (0.04-4.97) | 0.31x (0.10-2.70) |
| changing widths | point pk | 117.95 ms | 0.20x (0.10-0.32) | 3.34x (1.43-8.09) | 0.07x (0.03-2.82) | 0.11x (0.05-6.88) |
| changing widths | point index | 91.78 ms | 0.26x (0.15-0.60) | 3.65x (2.69-4.95) | 0.10x (0.03-3.77) | 0.15x (0.05-5.74) |
| changing widths | update | 144.89 ms | 0.15x (0.08-0.38) | 3.10x (2.58-6.88) | 0.07x (0.05-2.60) | 0.24x (0.06-4.41) |
| changing widths | checkpoint | 137.56 ms | 1.43x (0.13-3.28) | 2.23x (0.14-12.20) | 0.28x (0.06-15.14) | 0.73x (0.26-19.61) |
| changing widths | encode | 40.70 ms | 1.32x (0.76-1.84) | 1.25x (1.24-1.40) | 1.44x (1.00-2.12) | 1.28x (0.46-1.70) |
| flights, 21 columns | scan narrow | 3.63 ms | 1.27x (0.92-2.85) | 1.06x (0.84-2.84) | as 4,096 | as 16,384 |
| flights, 21 columns | scan payload | 10.08 ms | 1.15x (0.51-1.94) | 0.94x (0.51-1.64) | as 4,096 | as 16,384 |
| flights, 21 columns | range 1000 | 30.75 ms | 0.28x (0.16-0.90) | 4.41x (2.19-6.05) | as 4,096 | as 16,384 |
| flights, 21 columns | point pk | 26.93 ms | 0.22x (0.18-0.38) | 6.15x (3.21-8.10) | as 4,096 | as 16,384 |
| flights, 21 columns | point index | 1.00 ms | 0.59x (0.03-0.85) | 1.64x (0.72-2.53) | as 4,096 | as 16,384 |
| flights, 21 columns | update | 44.93 ms | 0.21x (0.17-0.92) | 4.21x (3.46-6.04) | as 4,096 | as 16,384 |
| flights, 21 columns | checkpoint | 34.78 ms | 1.62x (0.34-3.56) | 0.81x (0.54-2.11) | as 4,096 | as 16,384 |
| flights, 21 columns | encode | 248.95 ms | 1.13x (0.47-1.72) | 1.99x (0.97-2.21) | as 4,096 | as 16,384 |

Fixed sizes show one clear scan difference. The `GROUP BY` scan of telemetry takes 1.44 times as long at 4,096. The ranges of all other fixed-size scans include 1. With the 1 MiB rule, the median scan of one narrow column takes 1.5 to 2.1 times as long.

## Peak memory

Megabytes of heap that the operation adds at its peak, counted by the allocator. These numbers do not depend on machine load. "Bytes appended" is the median growth of the file by one update and its checkpoint. It contains the small last page, which the checkpoint writes again, and the whole catalog. The checkpoint itself peaks at 34 MB in every variant.

| Table | Operation | 4,096 | 16,384 | 65,536 | Rule 1 MiB | Rule 4 MiB |
|---|---|---:|---:|---:|---:|---:|
| narrow telemetry | scan payload | 0.18 | 0.39 | 1.44 | as 16,384 | as 65,536 |
| narrow telemetry | range 1000 | 2.62 | 6.39 | 25.52 | as 16,384 | as 65,536 |
| narrow telemetry | point pk | 1.64 | 6.39 | 25.52 | as 16,384 | as 65,536 |
| narrow telemetry | point index | 0.36 | 0.46 | 0.93 | as 16,384 | as 65,536 |
| narrow telemetry | update | 1.80 | 7.04 | 28.11 | as 16,384 | as 65,536 |
| narrow telemetry | Bytes appended | 2518 | 919 | 469 | as 16,384 | as 65,536 |
| wide text | scan payload | 10.74 | 38.34 | 240.83 | 4.06 | 10.75 |
| wide text | range 1000 | 15.74 | 39.68 | 163.17 | 4.90 | 15.75 |
| wide text | point pk | 9.94 | 39.68 | 163.17 | 2.72 | 9.95 |
| wide text | point index | 9.21 | 35.95 | 147.46 | 2.72 | 9.21 |
| wide text | update | 9.94 | 39.68 | 163.17 | 2.72 | 9.95 |
| wide text | Bytes appended | 2421 | 1741 | 1553 | 37905 | 2883 |
| mixed blobs | scan payload | 7.29 | 20.66 | 126.28 | 4.07 | 11.71 |
| mixed blobs | range 1000 | 9.14 | 21.37 | 85.38 | 3.55 | 9.87 |
| mixed blobs | point pk | 5.89 | 21.37 | 85.38 | 2.31 | 9.87 |
| mixed blobs | point index | 5.01 | 17.05 | 67.22 | 1.96 | 7.84 |
| mixed blobs | update | 6.05 | 22.02 | 87.97 | 2.39 | 10.20 |
| mixed blobs | Bytes appended | 1870 | 1095 | 898 | 20501 | 1610 |
| changing widths | scan payload | 15.99 | 67.47 | 277.88 | 6.13 | 12.16 |
| changing widths | range 1000 | 22.64 | 67.22 | 268.78 | 9.15 | 18.22 |
| changing widths | point pk | 14.62 | 67.22 | 268.78 | 9.15 | 18.22 |
| changing widths | point index | 14.35 | 65.35 | 260.43 | 3.83 | 7.32 |
| changing widths | update | 14.62 | 67.22 | 268.78 | 10.32 | 20.55 |
| changing widths | Bytes appended | 14374 | 11698 | 10209 | 29149 | 11160 |
| flights, 21 columns | scan payload | 0.27 | 0.48 | 1.69 | as 4,096 | as 16,384 |
| flights, 21 columns | range 1000 | 9.90 | 24.21 | 96.62 | as 4,096 | as 16,384 |
| flights, 21 columns | point pk | 6.20 | 24.21 | 96.62 | as 4,096 | as 16,384 |
| flights, 21 columns | point index | 0.40 | 0.61 | 1.40 | as 4,096 | as 16,384 |
| flights, 21 columns | update | 6.31 | 24.62 | 98.20 | as 4,096 | as 16,384 |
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
| Column chunks | Raw length is a `u32` | A column that averages 64 KiB per row reaches the 4 GiB limit at 65,536 rows, and `encode_pax_page` returns an error. This comes from the code, not from a run. |

## Overriding the page size

An explicit `page_rows` is exact. `bulk_insert` and `VACUUM` write pages of that many rows, and only the last page is shorter. Logged inserts also stop at `auto_checkpoint_rows`. The [guide](../GUIDE.md#choosing-the-page-size) has an example.

The value belongs to the connection and the file does not store it. Set it on each writable open, or the next `VACUUM` returns the tables to 16,384 rows. The C and Python bindings take the same option, and 0 means the default there. In Rust, pass at least 1, because `bulk_insert` panics on 0. The command line has no option for it.

## Compatibility

The row count is a field in each page, so pages of several sizes can share a file without a format change. The tests cover this:

- One file with pages of 125, 500 and 2,000 rows, for all five tables. The tests roll back a delete and an update across all sizes, delete a whole page, update through each size, reopen with sizes 64 and 5,000, query an index and run `VACUUM` at two sizes. Every step compares all rows.
- The four files from released versions 0.4.0 and 0.5.0, with sizes 3 and 65,536. The tests insert, delete, reopen and run `VACUUM`.

## When to look again

The larger cost is in the reader. `WHERE id = ?` decodes every column of the page and copies all its rows into the cache, even if the query needs one column. A lookup through an index decodes only the columns it needs. On telemetry, one column through the index took 0.85 ms, and all five columns by primary key took 9.77 ms. Give primary key lookups the indexed path first, then measure this again.

A per-table size would also need a stored table option, so that `VACUUM` and later connections keep it. That is a catalog change and needs a new format version under [the format policy](../FILE_FORMAT.md#adding-a-codec-or-tag).

## Reproduce

```bash
cargo test --release --test experiment_36_page_size
cargo test --release --test experiment_36_page_size -- --ignored --nocapture --test-threads=1
```

The second command took 18 minutes on the loaded machine.
