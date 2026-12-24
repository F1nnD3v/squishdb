# Experiment 36: page size by row width

Issue: [#36](https://github.com/F1nnD3v/squishdb/issues/36). Measured on 2026-12-24 at commit `96c6e71` plus this experiment, on Windows 11 (x86-64).

## Decision

The default stays at 16,384 rows per page for every table. SquishDB does not get a byte-target rule, neither as the default nor as an opt-in. `DbOptions.page_rows` remains the way to choose another size. The writer also ends a page once its rows take 64 MiB in memory. That is a memory limit, and at the default size only rows above about 4 KB reach it.

- Page size changes the file less than it changes reads. Between 4,096 and 65,536 rows, the largest difference from the default is 6.39%, on narrow telemetry. On the three wide tables it is 0.46%.
- Page size changes the cost of reading one row, because SquishDB decodes whole pages or whole column chunks. By primary key, 4,096-row pages take 0.21 to 0.27 times the time of the default, and 65,536-row pages take 2.6 to 4.8 times.
- The rule adds little to an explicit 4,096. With a 4 MiB target, it writes wide text at the same size and peak memory as 4,096. With a 1 MiB target, lookups on wide text use 2.6 MB instead of 9.9 MB, but the file grows by 8.13%.
- The rule is not stable. Two batches of the same wide text got 2,048 and 4,096 rows, because the average width sits near a power of two.
- 65,536 does not become the default. On wide text and changing widths the 64 MiB limit leaves a short last page, and each checkpoint after an update writes that page again. One update then appends 3.0 MB and 10.4 MB instead of 1.7 KB and 11.7 KB.
- 4,096 does not become the default. It makes the telemetry file 6.39% and the flights file 4.39% larger, triples the telemetry catalog, and [#18](https://github.com/F1nnD3v/squishdb/issues/18) chose 16,384 to avoid that.

For wide rows with many single-row reads or updates, set `page_rows: 4_096`. On the three wide tables here, that changes the file by at most 0.06% and cuts the peak memory of a primary key lookup by 72 to 78%.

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
| narrow telemetry | 4,096 | 64 | 508,255 | +6.39% | 2,328 | 0.458% |
| narrow telemetry | 16,384 | 16 | 477,724 | 0.00% | 739 | 0.155% |
| narrow telemetry | 65,536 | 4 | 467,578 | -2.12% | 286 | 0.061% |
| wide text | 4,096 | 32 | 36,720,340 | -0.06% | 978 | 0.003% |
| wide text | 16,384 | 8 | 36,743,706 | 0.00% | 310 | 0.001% |
| wide text | 65,536 | 4 | 36,575,734 | -0.46% | 209 | 0.001% |
| wide text | rule 1 MiB | 128 | 39,731,043 | +8.13% | 36,406 | 0.092% |
| wide text | rule 4 MiB | 48 | 36,718,069 | -0.07% | 1,436 | 0.004% |
| mixed blobs | 4,096 | 32 | 62,489,285 | 0.00% | 1,115 | 0.002% |
| mixed blobs | 16,384 | 8 | 62,489,912 | 0.00% | 338 | 0.001% |
| mixed blobs | 65,536 | 2 | 62,501,274 | +0.02% | 154 | 0.000% |
| mixed blobs | rule 1 MiB | 96 | 62,542,067 | +0.08% | 19,784 | 0.032% |
| mixed blobs | rule 4 MiB | 24 | 62,491,976 | 0.00% | 870 | 0.001% |
| changing widths | 4,096 | 32 | 27,161,970 | +0.03% | 12,369 | 0.046% |
| changing widths | 16,384 | 8 | 27,153,652 | 0.00% | 9,681 | 0.036% |
| changing widths | 65,536 | 3 | 27,219,173 | +0.24% | 8,247 | 0.030% |
| changing widths | rule 1 MiB | 66 | 27,267,038 | +0.42% | 27,095 | 0.099% |
| changing widths | rule 4 MiB | 33 | 27,225,150 | +0.26% | 9,202 | 0.034% |
| flights, 21 columns | 4,096 | 64 | 3,731,708 | +4.39% | 8,812 | 0.236% |
| flights, 21 columns | 16,384 | 16 | 3,574,897 | 0.00% | 6,450 | 0.180% |
| flights, 21 columns | 65,536 | 4 | 3,517,588 | -1.60% | 1,829 | 0.052% |

At 1,024 rows, the catalog grows because the 256-byte minimum budget is enough for a Bloom filter on the integer column. At 4,096 rows, that filter does not fit its budget on wide text, so the catalog stays small.

## Time

The 16,384 column is the median in milliseconds. The other columns are ratios to it within the same round, as median (minimum to maximum), over 7 rounds and 3 for encode. Other builds ran on the machine at the same time, so read ratios near 1 as no difference.

Each query opens the file again, so no page is in the SquishDB cache. The file is in the operating system cache. "Scan narrow" sums one integer column. "Scan payload" reads the wide column, or groups by a key on telemetry and flights. "Range 1000" reads all columns of 1,000 consecutive ids. "Point index" reads one column through a B-tree. "Update" is one `UPDATE` by id, and "checkpoint" is the `CHECKPOINT` after it. "Encode" encodes the first batch at the size of that batch.

| Table | Operation | 16,384 | 4,096 | 65,536 | Rule 1 MiB | Rule 4 MiB |
|---|---|---:|---:|---:|---:|---:|
| narrow telemetry | scan narrow | 4.01 ms | 1.11x (0.88-1.89) | 0.88x (0.59-1.42) | as 16,384 | as 65,536 |
| narrow telemetry | scan payload | 4.68 ms | 1.44x (0.64-2.25) | 0.95x (0.75-1.19) | as 16,384 | as 65,536 |
| narrow telemetry | range 1000 | 13.51 ms | 0.20x (0.13-0.63) | 3.86x (3.27-6.83) | as 16,384 | as 65,536 |
| narrow telemetry | point pk | 10.58 ms | 0.21x (0.11-0.43) | 4.55x (3.13-6.77) | as 16,384 | as 65,536 |
| narrow telemetry | point index | 1.10 ms | 0.49x (0.30-1.38) | 1.27x (0.57-1.76) | as 16,384 | as 65,536 |
| narrow telemetry | update | 14.63 ms | 0.21x (0.15-0.52) | 4.12x (3.02-6.59) | as 16,384 | as 65,536 |
| narrow telemetry | checkpoint | 20.53 ms | 0.93x (0.76-1.26) | 1.07x (0.67-1.47) | as 16,384 | as 65,536 |
| narrow telemetry | encode | 73.71 ms | 0.82x (0.82-0.85) | 1.11x (1.04-1.16) | as 16,384 | as 65,536 |
| wide text | scan narrow | 0.82 ms | 1.87x (0.48-13.84) | 1.08x (0.37-1.66) | 4.56x (4.05-12.53) | 2.33x (1.16-5.31) |
| wide text | scan payload | 1108.26 ms | 1.06x (0.86-1.15) | 1.19x (1.09-1.75) | 1.05x (0.85-1.31) | 0.99x (0.83-1.45) |
| wide text | range 1000 | 86.33 ms | 0.30x (0.22-0.48) | 3.78x (0.89-4.99) | 0.14x (0.10-0.17) | 0.26x (0.22-0.62) |
| wide text | point pk | 86.95 ms | 0.26x (0.17-0.33) | 3.73x (0.94-4.60) | 0.06x (0.05-0.11) | 0.24x (0.10-0.48) |
| wide text | point index | 73.10 ms | 0.27x (0.21-0.72) | 3.85x (1.13-4.51) | 0.07x (0.06-0.28) | 0.24x (0.10-0.52) |
| wide text | update | 104.23 ms | 0.27x (0.21-0.87) | 3.86x (0.10-5.02) | 0.06x (0.01-0.29) | 0.23x (0.09-0.39) |
| wide text | checkpoint | 23.93 ms | 0.97x (0.22-1.33) | 17.53x (1.18-35.94) | 0.54x (0.05-6.90) | 0.79x (0.06-1.42) |
| wide text | encode | 2223.25 ms | 1.06x (0.99-1.10) | 1.07x (0.95-1.12) | 0.91x (0.77-1.01) | 1.43x (1.14-1.81) |
| mixed blobs | scan narrow | 0.85 ms | 1.30x (0.70-2.12) | 0.80x (0.49-2.65) | 3.68x (1.13-4.67) | 1.43x (0.45-2.04) |
| mixed blobs | scan payload | 96.56 ms | 0.94x (0.64-1.53) | 1.55x (1.37-1.96) | 0.78x (0.51-0.88) | 0.90x (0.56-1.40) |
| mixed blobs | range 1000 | 16.26 ms | 0.24x (0.07-0.46) | 4.60x (1.75-5.72) | 0.11x (0.04-0.23) | 0.28x (0.13-0.50) |
| mixed blobs | point pk | 15.99 ms | 0.21x (0.14-0.43) | 4.00x (2.53-5.76) | 0.07x (0.04-0.11) | 0.22x (0.13-0.47) |
| mixed blobs | point index | 7.24 ms | 0.33x (0.23-0.59) | 3.83x (2.82-5.95) | 0.11x (0.08-0.29) | 0.34x (0.27-0.66) |
| mixed blobs | update | 25.09 ms | 0.22x (0.20-0.31) | 4.10x (3.38-5.00) | 0.05x (0.02-0.07) | 0.26x (0.14-0.41) |
| mixed blobs | checkpoint | 10.16 ms | 0.91x (0.63-1.14) | 0.96x (0.92-1.24) | 1.03x (0.76-4.08) | 0.98x (0.68-12.19) |
| mixed blobs | encode | 484.00 ms | 1.55x (1.00-1.77) | 0.67x (0.47-0.74) | 0.87x (0.74-1.16) | 1.14x (1.01-1.38) |
| changing widths | scan narrow | 0.72 ms | 1.65x (1.35-2.74) | 1.00x (0.82-1.19) | 2.71x (2.36-3.67) | 1.75x (1.53-2.70) |
| changing widths | scan payload | 589.47 ms | 0.99x (0.90-1.01) | 1.11x (1.06-1.23) | 1.02x (0.95-1.08) | 1.01x (0.92-1.05) |
| changing widths | range 1000 | 83.74 ms | 0.24x (0.22-0.47) | 2.44x (1.53-4.70) | 0.13x (0.12-2.10) | 0.24x (0.11-5.09) |
| changing widths | point pk | 81.20 ms | 0.24x (0.22-0.28) | 2.57x (1.58-4.74) | 0.06x (0.06-2.25) | 0.12x (0.11-4.82) |
| changing widths | point index | 68.44 ms | 0.25x (0.20-0.73) | 2.33x (1.59-3.81) | 0.07x (0.06-2.02) | 0.13x (0.11-3.95) |
| changing widths | update | 88.01 ms | 0.23x (0.22-0.27) | 2.58x (1.56-4.98) | 0.06x (0.05-2.25) | 0.12x (0.11-5.04) |
| changing widths | checkpoint | 10.83 ms | 0.95x (0.36-1.32) | 69.96x (9.25-83.99) | 1.05x (0.16-1.32) | 0.93x (0.39-1.07) |
| changing widths | encode | 39.29 ms | 1.01x (0.80-1.41) | 1.11x (1.10-1.33) | 1.06x (0.92-1.24) | 1.06x (1.05-1.35) |
| flights, 21 columns | scan narrow | 1.47 ms | 1.54x (1.26-1.81) | 0.83x (0.67-0.92) | as 4,096 | as 16,384 |
| flights, 21 columns | scan payload | 3.72 ms | 1.32x (0.97-1.39) | 0.93x (0.75-1.05) | as 4,096 | as 16,384 |
| flights, 21 columns | range 1000 | 16.31 ms | 0.27x (0.17-0.51) | 4.69x (2.96-5.19) | as 4,096 | as 16,384 |
| flights, 21 columns | point pk | 16.09 ms | 0.27x (0.25-0.32) | 4.83x (4.58-5.10) | as 4,096 | as 16,384 |
| flights, 21 columns | point index | 0.61 ms | 0.80x (0.74-1.11) | 1.70x (1.34-1.78) | as 4,096 | as 16,384 |
| flights, 21 columns | update | 20.41 ms | 0.25x (0.23-0.27) | 4.77x (4.25-5.05) | as 4,096 | as 16,384 |
| flights, 21 columns | checkpoint | 9.42 ms | 1.04x (0.94-1.19) | 0.97x (0.90-1.08) | as 4,096 | as 16,384 |
| flights, 21 columns | encode | 196.04 ms | 1.01x (0.97-1.09) | 1.16x (1.12-1.29) | as 4,096 | as 16,384 |

At 4,096, the median sum of one integer column takes 1.1 to 1.9 times as long as at the default. Only the ranges of changing widths and flights exclude 1. At 65,536, the payload scans of wide text, mixed blobs and changing widths take 1.19, 1.55 and 1.11 times as long, and the sum on flights takes 0.83 times. The ranges of all other fixed-size scans include 1. With the 1 MiB rule, the median sum takes 2.7 to 4.6 times as long. These sums take 0.7 to 4.0 ms at the default.

## Peak memory

Megabytes of heap that the operation adds at its peak, counted by the allocator. These numbers do not depend on machine load. "Bytes appended" is the median growth of the file by one update and its checkpoint. It contains the small last page, which the checkpoint writes again, and the whole catalog. The checkpoint itself peaks at 34 to 35 MB, except at 65,536 on wide text (46 MB) and changing widths (119 MB), where it writes the short last page again.

| Table | Operation | 4,096 | 16,384 | 65,536 | Rule 1 MiB | Rule 4 MiB |
|---|---|---:|---:|---:|---:|---:|
| narrow telemetry | scan payload | 0.13 | 0.38 | 1.44 | as 16,384 | as 65,536 |
| narrow telemetry | range 1000 | 2.58 | 6.38 | 25.51 | as 16,384 | as 65,536 |
| narrow telemetry | point pk | 1.60 | 6.38 | 25.51 | as 16,384 | as 65,536 |
| narrow telemetry | point index | 0.36 | 0.46 | 0.93 | as 16,384 | as 65,536 |
| narrow telemetry | update | 1.76 | 7.03 | 28.10 | as 16,384 | as 65,536 |
| narrow telemetry | Bytes appended | 2527 | 916 | 465 | as 16,384 | as 65,536 |
| wide text | scan payload | 10.71 | 38.29 | 225.18 | 3.96 | 10.71 |
| wide text | range 1000 | 15.71 | 39.64 | 147.41 | 4.80 | 15.71 |
| wide text | point pk | 9.91 | 39.64 | 147.41 | 2.61 | 9.91 |
| wide text | point index | 9.21 | 35.95 | 134.44 | 2.72 | 9.21 |
| wide text | update | 9.91 | 39.64 | 147.41 | 2.61 | 9.91 |
| wide text | Bytes appended | 2434 | 1738 | 2967733 | 37903 | 2902 |
| mixed blobs | scan payload | 7.26 | 20.62 | 126.28 | 3.99 | 11.67 |
| mixed blobs | range 1000 | 9.13 | 21.37 | 85.38 | 3.48 | 9.86 |
| mixed blobs | point pk | 5.87 | 21.37 | 85.38 | 2.24 | 9.86 |
| mixed blobs | point index | 5.01 | 17.05 | 67.22 | 1.96 | 7.84 |
| mixed blobs | update | 6.02 | 21.98 | 87.81 | 2.32 | 10.16 |
| mixed blobs | Bytes appended | 1871 | 1096 | 902 | 20543 | 1613 |
| changing widths | scan payload | 15.95 | 67.42 | 194.69 | 5.99 | 11.97 |
| changing widths | range 1000 | 22.60 | 67.17 | 149.93 | 9.10 | 18.19 |
| changing widths | point pk | 14.58 | 67.17 | 149.93 | 9.10 | 18.19 |
| changing widths | point index | 14.35 | 65.35 | 145.00 | 3.83 | 7.32 |
| changing widths | update | 14.58 | 67.17 | 184.53 | 10.18 | 20.36 |
| changing widths | Bytes appended | 14309 | 11699 | 10360111 | 29127 | 11204 |
| flights, 21 columns | scan payload | 0.12 | 0.43 | 1.67 | as 4,096 | as 16,384 |
| flights, 21 columns | range 1000 | 9.74 | 24.16 | 96.60 | as 4,096 | as 16,384 |
| flights, 21 columns | point pk | 6.05 | 24.16 | 96.60 | as 4,096 | as 16,384 |
| flights, 21 columns | point index | 0.40 | 0.61 | 1.40 | as 4,096 | as 16,384 |
| flights, 21 columns | update | 6.14 | 24.51 | 97.97 | as 4,096 | as 16,384 |
| flights, 21 columns | Bytes appended | 9411 | 7044 | 2404 | as 4,096 | as 16,384 |

With 65,536-row pages, one lookup on the table with changing widths needs 150 MB. Without a `memory_limit`, the page cache holds 64 pages, whatever their size, so its worst case grows with the page size too.

## Code that assumes one row count

| Place | Behavior | With other page sizes |
|---|---|---|
| Logged inserts, `auto_checkpoint_rows` | Fixed at 32,768 rows for all tables together. It does not follow `page_rows`. | With `page_rows` at 65,536, 262,144 inserted rows gave 8 pages of 32,768 rows instead of 4. |
| Page byte limit | A page ends once its rows take 64 MiB in memory, or an eighth of `memory_limit` if that is less | At 65,536, wide text has 4 pages instead of 2 and changing widths 3 instead of 2. |
| `bulk_insert` flush | Flushes at `page_rows`, or at 16 times that with `CLUSTER BY`, and earlier once 64 MiB of rows wait | A clustered table buffers up to 1,048,576 narrow rows at 65,536. |
| Checkpoint tail | Rewrites the last page if it has fewer than `page_rows / 2` live rows | One new row on wide text appended 0.6 MB at 4,096, 2.3 MB at 16,384 and 9.1 MB at 65,536. A per-table rule must compare with the size of that table. A page that ended at the byte limit can also stay below half. At the default size that happens with rows above about 8 KB, which comes from the code, not from a run. |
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

The larger cost is in the reader. `WHERE id = ?` decodes every column of the page and copies all its rows into the cache, even if the query needs one column. A lookup through an index decodes only the columns it needs. On telemetry, one column through the index took 1.10 ms, and all five columns by primary key took 10.58 ms. Give primary key lookups the indexed path first, then measure this again.

A per-table size would also need a stored table option, so that `VACUUM` and later connections keep it. That is a catalog change and needs a new format version under [the format policy](../FILE_FORMAT.md#adding-a-codec-or-tag).

## Reproduce

```bash
cargo test --release --test experiment_36_page_size
cargo test --release --test experiment_36_page_size -- --ignored --nocapture --test-threads=1
```

The second command took 5 minutes.
