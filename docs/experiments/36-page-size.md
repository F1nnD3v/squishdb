# Experiment 36: page size by row width

Issue: [#36](https://github.com/F1nnD3v/squishdb/issues/36). Measured on 2026-12-24 at commit `d328ee9` plus this experiment, on Windows 11 (x86-64).

## Decision

The default stays at 16,384 rows per page for every table. SquishDB does not get a byte-target rule, neither as the default nor as an opt-in. `DbOptions.page_rows` remains the way to choose another size. The writer also ends a page once its rows take 64 MiB in memory. That is a memory limit, and at the default size only rows above about 4 KB reach it.

- Page size barely changes the file. Between 4,096 and 65,536 rows, the largest difference from the default is 3.31%.
- Page size changes the cost of reading one row, because SquishDB decodes whole pages or whole column chunks. By primary key, 4,096-row pages take 0.22 to 0.27 times the time of the default, and 65,536-row pages take 2.6 to 5.3 times.
- The rule adds little to an explicit 4,096. With a 4 MiB target, it writes wide text at the same size and peak memory as 4,096. With a 1 MiB target, lookups on wide text use 2.6 MB instead of 9.9 MB, but the file grows by 8.05%.
- The rule is not stable. Two batches of the same wide text got 2,048 and 4,096 rows, because the average width sits near a power of two.
- 65,536 does not become the default. On wide text and changing widths the 64 MiB limit leaves a short last page, and each checkpoint after an update writes that page again. One update then appends 3.0 MB and 10.4 MB instead of 1.7 KB and 11.7 KB.
- 4,096 does not become the default. A sum over one integer column takes 1.4 to 1.7 times as long. It makes the telemetry file 3.31% and the flights file 2.56% larger, triples the telemetry catalog, and [#18](https://github.com/F1nnD3v/squishdb/issues/18) chose 16,384 to avoid that.

For wide rows with many single-row reads or updates, set `page_rows: 4_096`. On the three wide tables here, that changes the file by at most 0.07% and cuts the peak memory of a primary key lookup by 72 to 78%.

## The rule

The prototype is `pick_page_rows` in `tests/experiment_36_page_size.rs`. For each `bulk_insert` batch it does this:

1. If the caller gives a size, use it.
2. Read at most 1,024 evenly spaced rows and add up their value bytes. Numbers count 8 bytes, text and BLOBs their length, NULL counts 0.
3. Divide the byte target by the average, limit the result to 1,024 to 65,536 rows, and round down to a power of two.

It has no random or time input. The tests build each table twice from the same batches and compare the file bytes. Different batches of the same rows can give different sizes.

The bounded sample can miss large BLOBs. A test hides one 64 MiB BLOB between two sampled rows, and the rule still picks 16,384. A rule that ships should add up exact lengths while it cuts each page. `page_chunks` in `src/memory.rs` already does that for the 64 MiB limit.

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
| wide text | 65,536 | 4 | 36,901,061 | -0.45% | 211 | 0.001% |
| wide text | rule 1 MiB | 128 | 40,051,598 | +8.05% | 36,425 | 0.091% |
| wide text | rule 4 MiB | 48 | 37,041,784 | -0.07% | 1,426 | 0.004% |
| mixed blobs | 4,096 | 32 | 62,813,673 | 0.00% | 1,110 | 0.002% |
| mixed blobs | 16,384 | 8 | 62,815,144 | 0.00% | 345 | 0.001% |
| mixed blobs | 65,536 | 2 | 62,826,756 | +0.02% | 151 | 0.000% |
| mixed blobs | rule 1 MiB | 96 | 62,863,823 | +0.08% | 19,738 | 0.031% |
| mixed blobs | rule 4 MiB | 24 | 62,816,489 | 0.00% | 867 | 0.001% |
| changing widths | 4,096 | 32 | 27,486,356 | +0.03% | 12,362 | 0.045% |
| changing widths | 16,384 | 8 | 27,478,880 | 0.00% | 9,684 | 0.035% |
| changing widths | 65,536 | 3 | 27,544,649 | +0.24% | 8,247 | 0.030% |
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
| narrow telemetry | scan narrow | 1.65 ms | 1.53x (1.30-1.72) | 1.06x (0.91-1.26) | as 16,384 | as 65,536 |
| narrow telemetry | scan payload | 2.85 ms | 1.40x (1.14-1.84) | 0.96x (0.82-1.23) | as 16,384 | as 65,536 |
| narrow telemetry | range 1000 | 6.03 ms | 0.25x (0.21-0.49) | 4.88x (3.69-5.48) | as 16,384 | as 65,536 |
| narrow telemetry | point pk | 4.89 ms | 0.25x (0.17-0.32) | 5.32x (4.37-6.43) | as 16,384 | as 65,536 |
| narrow telemetry | point index | 0.52 ms | 0.82x (0.61-0.96) | 1.79x (1.30-2.03) | as 16,384 | as 65,536 |
| narrow telemetry | update | 8.11 ms | 0.19x (0.17-0.23) | 5.47x (4.21-6.31) | as 16,384 | as 65,536 |
| narrow telemetry | checkpoint | 10.17 ms | 1.06x (0.99-1.14) | 1.02x (0.88-1.08) | as 16,384 | as 65,536 |
| narrow telemetry | encode | 16.30 ms | 0.98x (0.96-1.01) | 1.57x (1.36-1.65) | as 16,384 | as 65,536 |
| wide text | scan narrow | 0.35 ms | 1.38x (0.62-2.46) | 1.75x (0.65-2.12) | 4.70x (1.34-8.25) | 2.40x (1.09-3.29) |
| wide text | scan payload | 703.65 ms | 1.05x (0.97-1.11) | 1.27x (0.98-1.41) | 1.03x (0.87-1.26) | 1.04x (0.81-1.19) |
| wide text | range 1000 | 62.67 ms | 0.28x (0.19-0.39) | 3.56x (0.74-4.13) | 0.12x (0.09-0.21) | 0.24x (0.19-0.37) |
| wide text | point pk | 57.73 ms | 0.25x (0.17-0.53) | 3.98x (0.74-4.88) | 0.06x (0.05-0.10) | 0.23x (0.12-0.26) |
| wide text | point index | 42.78 ms | 0.29x (0.19-0.31) | 3.61x (0.71-5.42) | 0.07x (0.06-0.16) | 0.24x (0.14-0.28) |
| wide text | update | 63.04 ms | 0.24x (0.18-0.27) | 4.03x (0.62-4.64) | 0.06x (0.05-0.09) | 0.23x (0.11-0.25) |
| wide text | checkpoint | 12.51 ms | 1.13x (0.93-1.85) | 19.42x (8.17-25.03) | 1.25x (0.66-2.23) | 0.97x (0.73-1.24) |
| wide text | encode | 1075.24 ms | 1.32x (0.93-1.39) | 0.85x (0.81-1.50) | 1.14x (0.74-1.15) | 1.68x (1.12-1.77) |
| mixed blobs | scan narrow | 0.30 ms | 1.62x (1.50-2.55) | 0.92x (0.71-1.09) | 3.51x (2.99-4.15) | 3.31x (2.46-8.45) |
| mixed blobs | scan payload | 80.99 ms | 0.87x (0.72-1.02) | 1.79x (1.67-1.89) | 0.66x (0.63-0.77) | 0.87x (0.79-1.02) |
| mixed blobs | range 1000 | 13.49 ms | 0.22x (0.20-0.55) | 4.76x (4.18-5.86) | 0.11x (0.09-0.15) | 0.27x (0.23-0.48) |
| mixed blobs | point pk | 13.57 ms | 0.22x (0.19-0.27) | 4.77x (3.96-5.55) | 0.06x (0.05-0.09) | 0.21x (0.17-0.51) |
| mixed blobs | point index | 5.53 ms | 0.26x (0.24-0.35) | 4.16x (3.41-4.70) | 0.12x (0.10-0.15) | 0.29x (0.25-0.47) |
| mixed blobs | update | 19.22 ms | 0.22x (0.20-0.26) | 4.60x (4.15-5.22) | 0.06x (0.05-0.10) | 0.24x (0.18-0.53) |
| mixed blobs | checkpoint | 48.63 ms | 0.95x (0.57-1.10) | 0.93x (0.12-1.30) | 0.99x (0.56-1.19) | 1.04x (0.66-1.12) |
| mixed blobs | encode | 226.78 ms | 2.00x (1.91-2.17) | 0.66x (0.64-0.67) | 1.24x (1.22-1.39) | 1.37x (1.32-1.48) |
| changing widths | scan narrow | 0.39 ms | 1.70x (1.03-2.06) | 0.96x (0.53-1.03) | 3.01x (2.01-4.76) | 1.89x (1.22-2.21) |
| changing widths | scan payload | 613.96 ms | 0.98x (0.93-1.04) | 1.08x (0.98-1.13) | 1.02x (0.93-1.28) | 1.02x (0.91-1.09) |
| changing widths | range 1000 | 88.80 ms | 0.24x (0.22-0.55) | 2.43x (1.61-4.05) | 0.13x (0.09-2.00) | 0.25x (0.14-4.36) |
| changing widths | point pk | 84.60 ms | 0.27x (0.21-0.31) | 2.57x (1.80-3.75) | 0.06x (0.05-1.82) | 0.15x (0.12-3.99) |
| changing widths | point index | 70.32 ms | 0.27x (0.22-0.65) | 2.66x (1.73-3.18) | 0.07x (0.07-1.95) | 0.14x (0.11-3.97) |
| changing widths | update | 97.54 ms | 0.23x (0.20-0.28) | 2.72x (1.56-4.04) | 0.06x (0.05-2.06) | 0.13x (0.10-4.14) |
| changing widths | checkpoint | 11.14 ms | 0.98x (0.81-1.18) | 74.45x (44.60-96.96) | 0.93x (0.88-1.25) | 0.93x (0.81-0.99) |
| changing widths | encode | 39.92 ms | 0.82x (0.74-1.51) | 1.35x (1.09-1.82) | 0.94x (0.89-1.52) | 1.16x (0.89-1.84) |
| flights, 21 columns | scan narrow | 0.73 ms | 1.72x (1.48-2.28) | 0.77x (0.68-1.04) | as 4,096 | as 16,384 |
| flights, 21 columns | scan payload | 3.89 ms | 1.25x (1.05-1.59) | 0.92x (0.87-0.99) | as 4,096 | as 16,384 |
| flights, 21 columns | range 1000 | 16.64 ms | 0.30x (0.27-0.60) | 4.80x (4.49-6.02) | as 4,096 | as 16,384 |
| flights, 21 columns | point pk | 16.01 ms | 0.27x (0.26-0.29) | 5.10x (4.89-5.39) | as 4,096 | as 16,384 |
| flights, 21 columns | point index | 0.61 ms | 0.84x (0.74-1.11) | 1.71x (1.37-2.00) | as 4,096 | as 16,384 |
| flights, 21 columns | update | 20.74 ms | 0.26x (0.22-0.28) | 4.91x (4.05-5.65) | as 4,096 | as 16,384 |
| flights, 21 columns | checkpoint | 54.50 ms | 1.09x (0.44-1.41) | 1.09x (0.33-1.40) | as 4,096 | as 16,384 |
| flights, 21 columns | encode | 170.67 ms | 0.93x (0.92-0.98) | 1.16x (1.14-1.27) | as 4,096 | as 16,384 |

At 4,096, the sum of one integer column takes 1.4 to 1.7 times as long as at the default, and the `GROUP BY` scans of telemetry and flights take 1.40 and 1.25 times. The range of the wide text sum includes 1. At 65,536, the payload scan of mixed blobs takes 1.79 times as long and the one of flights 0.92 times. The ranges of all other fixed-size scans include 1. With the 1 MiB rule, the median sum takes 3.0 to 4.7 times as long. These sums take 0.3 to 1.7 ms at the default.

## Peak memory

Megabytes of heap that the operation adds at its peak, counted by the allocator. These numbers do not depend on machine load. "Bytes appended" is the median growth of the file by one update and its checkpoint. It contains the small last page, which the checkpoint writes again, and the whole catalog. The checkpoint itself peaks at 34 to 35 MB, except at 65,536 on wide text (46 MB) and changing widths (119 MB), where it writes the short last page again.

| Table | Operation | 4,096 | 16,384 | 65,536 | Rule 1 MiB | Rule 4 MiB |
|---|---|---:|---:|---:|---:|---:|
| narrow telemetry | scan payload | 0.13 | 0.38 | 1.44 | as 16,384 | as 65,536 |
| narrow telemetry | range 1000 | 2.58 | 6.38 | 25.51 | as 16,384 | as 65,536 |
| narrow telemetry | point pk | 1.60 | 6.38 | 25.51 | as 16,384 | as 65,536 |
| narrow telemetry | point index | 0.36 | 0.46 | 0.93 | as 16,384 | as 65,536 |
| narrow telemetry | update | 1.76 | 7.03 | 28.11 | as 16,384 | as 65,536 |
| narrow telemetry | Bytes appended | 2518 | 919 | 469 | as 16,384 | as 65,536 |
| wide text | scan payload | 10.72 | 38.33 | 225.32 | 3.96 | 10.72 |
| wide text | range 1000 | 15.72 | 39.68 | 147.54 | 4.80 | 15.72 |
| wide text | point pk | 9.92 | 39.68 | 147.54 | 2.62 | 9.92 |
| wide text | point index | 9.21 | 35.95 | 134.44 | 2.72 | 9.21 |
| wide text | update | 9.92 | 39.68 | 147.54 | 2.62 | 9.92 |
| wide text | Bytes appended | 2421 | 1741 | 2994048 | 37905 | 2883 |
| mixed blobs | scan payload | 7.27 | 20.66 | 126.28 | 4.00 | 11.69 |
| mixed blobs | range 1000 | 9.13 | 21.37 | 85.38 | 3.48 | 9.86 |
| mixed blobs | point pk | 5.87 | 21.37 | 85.38 | 2.24 | 9.86 |
| mixed blobs | point index | 5.01 | 17.05 | 67.22 | 1.96 | 7.84 |
| mixed blobs | update | 6.04 | 22.02 | 87.97 | 2.32 | 10.18 |
| mixed blobs | Bytes appended | 1870 | 1095 | 898 | 20501 | 1610 |
| changing widths | scan payload | 15.96 | 67.46 | 194.75 | 6.07 | 12.14 |
| changing widths | range 1000 | 22.61 | 67.21 | 150.03 | 9.10 | 18.19 |
| changing widths | point pk | 14.59 | 67.21 | 150.03 | 9.10 | 18.19 |
| changing widths | point index | 14.35 | 65.35 | 145.00 | 3.83 | 7.32 |
| changing widths | update | 14.59 | 67.21 | 184.59 | 10.26 | 20.52 |
| changing widths | Bytes appended | 14374 | 11698 | 10422513 | 29149 | 11160 |
| flights, 21 columns | scan payload | 0.12 | 0.43 | 1.67 | as 4,096 | as 16,384 |
| flights, 21 columns | range 1000 | 9.74 | 24.16 | 96.60 | as 4,096 | as 16,384 |
| flights, 21 columns | point pk | 6.05 | 24.16 | 96.60 | as 4,096 | as 16,384 |
| flights, 21 columns | point index | 0.40 | 0.61 | 1.40 | as 4,096 | as 16,384 |
| flights, 21 columns | update | 6.15 | 24.56 | 98.19 | as 4,096 | as 16,384 |
| flights, 21 columns | Bytes appended | 9447 | 7049 | 2399 | as 4,096 | as 16,384 |

With 65,536-row pages, one lookup on the table with changing widths needs 150 MB. Without a `memory_limit`, the page cache holds 64 pages, whatever their size, so its worst case grows with the page size too.

## Code that assumes one row count

| Place | Behavior | With other page sizes |
|---|---|---|
| Logged inserts, `auto_checkpoint_rows` | Fixed at 32,768 rows for all tables together. It does not follow `page_rows`. | With `page_rows` at 65,536, 262,144 inserted rows gave 8 pages of 32,768 rows instead of 4. |
| Page byte limit | A page ends once its rows take 64 MiB in memory, or an eighth of `memory_limit` if that is less | At 65,536, wide text has 4 pages instead of 2 and changing widths 3 instead of 2. |
| `bulk_insert` flush | Flushes at `page_rows`, or at 16 times that with `CLUSTER BY`, and earlier once 64 MiB of rows wait | A clustered table buffers up to 1,048,576 narrow rows at 65,536. |
| Checkpoint tail | Rewrites the last page if it has fewer than `page_rows / 2` live rows | One new row on wide text appended 0.6 MB at 4,096, 2.3 MB at 16,384 and 9.2 MB at 65,536. A per-table rule must compare with the size of that table. A page that ended at the byte limit can also stay below half. At the default size that happens with rows above about 8 KB, which comes from the code, not from a run. |
| Bloom filters | At most 8,192 bytes and at least 2 bits per distinct value, so none above 32,768 distinct values | On a unique text column without an index, 20 lookups read 207 of 1,280 pages at 4,096, 82 of 320 at 16,384, and 80 of 80 at 65,536. |
| Dictionary codecs | At most 8,192 distinct values per page for integers and for text and BLOBs | A column with more distinct values in a larger page falls back to another codec. |
| Deleted slots | A sorted `u32` list per page, and each delete reads the rowids of every page in its rowid range | Correct at any size. Larger pages decode more rowids per delete. |
| Indexes | Entries hold a page id and a `u32` slot. Blocks hold 4,096 entries. | Correct at any size. |
| Parallel scans | Start at 4 pages, or at 2 pages with 16,384 rows. One page is the smallest unit of work. | A table of 262,144 rows at 65,536 has 4 pages, so at most 4 workers. |
| Page cache | `cache_pages` counts pages. Only a `memory_limit` adds a limit in bytes. | Without that limit, memory grows with the page size. |
| `VACUUM` | Uses the `page_rows` of the current connection for all tables | A size from an earlier connection is lost. |
| `optimize` plans | A plan stores `page_rows`, and `apply_optimize` rejects it on a connection with another value | Plan and apply with the same `page_rows`. |
| Column chunks | Raw length is a `u32` | The page byte limit keeps chunks far below 4 GiB, unless a single value is that large. |

## Overriding the page size

An explicit `page_rows` is exact until the rows of a page take 64 MiB in memory. `bulk_insert` and `VACUUM` write pages of that many rows. Only the last page and pages that reach the byte limit are shorter. Logged inserts also stop at `auto_checkpoint_rows`. The [guide](../GUIDE.md#choosing-the-page-size) has an example.

The value belongs to the connection and the file does not store it. Set it on each writable open, or the next `VACUUM` returns the tables to 16,384 rows. The C and Python bindings take the same option. A value of 0 means the default in all three. The command line has no option for it.

## Compatibility

The row count is a field in each page, so pages of several sizes can share a file without a format change. The tests cover this:

- One file with pages of 125, 500 and 2,000 rows, for all five tables. The tests roll back a delete and an update across all sizes, delete a whole page, update through each size, reopen with sizes 64 and 5,000, query an index and run `VACUUM` at two sizes. Every step compares all rows.
- Five files from the 0.4.0 and 0.5.0 alpha releases, four of them with a WAL, with sizes 3 and 65,536. The tests insert, delete, reopen and run `VACUUM`.

## When to look again

The larger cost is in the reader. `WHERE id = ?` decodes every column of the page and copies all its rows into the cache, even if the query needs one column. A lookup through an index decodes only the columns it needs. On telemetry, one column through the index took 0.52 ms, and all five columns by primary key took 4.89 ms. Give primary key lookups the indexed path first, then measure this again.

A per-table size would also need a stored table option, so that `VACUUM` and later connections keep it. That is a catalog change and needs a new format version under [the format policy](../FILE_FORMAT.md#adding-a-codec-or-tag).

## Reproduce

```bash
cargo test --release --test experiment_36_page_size
cargo test --release --test experiment_36_page_size -- --ignored --nocapture --test-threads=1
```

The second command took 3 minutes.
