# Shared text dictionaries across pages

Issue #33. Measured with format version 5, the Balanced profile and 16,384 rows per page unless noted. The first run was on 2026-12-22. A second run on 2026-12-24, on the `main` of that day, gave the same byte and read counts everywhere. Only the timings changed, so the timing tables show both runs.

## Decision

Defer. The current encoder stays, and no tag number is assigned.

On real data, sharing makes files 1.5% to 2.2% smaller in the mode a normal writer can use. Raising the page size from 16,384 to 65,536 rows makes the same files 3.2% and 3.6% smaller with the current format. In return, sharing needs a new format version, a second kind of block that pages depend on, and one more read for a cold lookup.

Sharing can save much more. A table whose size is mostly one text column with thousands of repeating names shrinks by 13% to 39%. Reopen this issue if a real table gets at least 5% smaller in the `Append` column below at the page size its owner needs. The prototype can test any vacuumed database that has one table and no indexes.

## What was compared

The prototype is in [tests/experiment_33_shared_dictionaries.rs](../../tests/experiment_33_shared_dictionaries.rs). It takes a vacuumed database, replaces text chunks, and writes a complete file with superblock space, pages, dictionary blocks and catalog. With no replaced chunk, that file has exactly the length `VACUUM` produced, and the test asserts it. All sizes are file lengths after Brotli, so they include references, checksums and catalog entries.

| Variant | Meaning |
|---|---|
| Local | The current encoder. |
| Raw | Lengths and bytes for every text chunk, then Brotli. |
| Forced | One dictionary per column and group of 16 pages. Every page references it. It holds the values found on two or more pages. |
| Chosen | As Forced, but a page or a group keeps its local chunks if those are smaller. This is the best case for `VACUUM`. |
| Append | The first two pages of a group fix the dictionary, because an automatic checkpoint writes two pages. Later pages store their new values as exceptions, or stay local if that is smaller. |

A page stores its exceptions in its own chunk. Its codes point either into the whole shared dictionary or into a list of the shared entries the page uses. The encoder keeps the smaller one.

The prototype covers `TEXT` only. `BLOB` uses the same encoder today and was not measured.

## Dictionary bytes today

The dictionary cost of a page is its stored chunk minus the same chunk compressed without the dictionary. The overlap is the share of a page's distinct values that the previous page also has.

Flights is the nycflights13 table, with 336,776 rows, 19 columns and 21 pages. The joined table adds airline, airport and aircraft names from the lookup tables in the same dataset, for 27 columns. The first five columns are in both tables.

| Column | Distinct values per page | Overlap | Dictionary bytes | Share of column | Bytes per page | Share of file |
|---|---:|---:|---:|---:|---:|---:|
| `carrier` | 15 | 98.7% | 1,349 | 1.0% | 56 to 95 | 0.03% |
| `tailnum` | 2,831 | 85.7% | 83,149 | 14.3% | 3,710 to 4,052 | 1.8% |
| `origin` | 3 | 100.0% | 624 | 0.9% | 28 to 32 | 0.01% |
| `dest` | 92 | 98.2% | 5,617 | 1.9% | 255 to 277 | 0.1% |
| `time_hour` | 334 | 1.6% | 3,255 | 3.3% | 124 to 207 | 0.1% |
| joined `dest_name` | 88 | 98.1% | 22,609 | 7.1% | 996 to 1,128 | 0.4% |
| joined `tailnum_model` | 87 | 87.1% | 8,326 | 3.0% | 353 to 450 | 0.1% |
| joined `tailnum_manufacturer` | 27 | 87.7% | 5,275 | 2.9% | 206 to 276 | 0.1% |
| joined `carrier_name` | 15 | 98.7% | 4,695 | 3.4% | 207 to 244 | 0.1% |

The other four joined columns cost 1,220 to 1,510 bytes each.

Overlap is high in most columns, but the dictionaries are small next to the codes. Together they are 2.0% of the flights file and 2.4% of the joined file. That is about the most sharing could save.

The synthetic tables have an integer key and one text column, with 16 pages and 5% NULLs. Six of the characters in each name are random, so the names compress poorly and favor sharing.

| Case | Distinct values per page | Overlap | Share of column |
|---|---:|---:|---:|
| 8 stable categories | 8 | 100.0% | 1.8% |
| 5,000 stable names, skewed | 2,934 | 67.3% | 35.8% |
| 5,000 stable names, uniform | 4,776 | 95.6% | 43.7% |
| Slow drift, 125 of 2,000 names replaced per page | 1,999 | 93.7% | 29.3% |
| Disjoint pages, 2,000 names each | 1,999 | 0.0% | 29.4% |
| 200 stable names, 1% of rows with a new name | 355 | 56.3% | 10.1% |
| Near-unique, 90% of rows with a new name | 14,793 | 4.3% | 0%, the encoder stores raw text |

## File sizes

| Table | Local bytes | Raw | Forced | Chosen | Append | Current encoder, 65,536 rows per page |
|---|---:|---:|---:|---:|---:|---:|
| Flights | 4,749,127 | +10.79% | -1.60% | -1.72% | -1.48% | -3.20% |
| Flights joined | 5,951,386 | +45.96% | -2.23% | -2.33% | -2.15% | -3.61% |
| 8 stable categories | 112,661 | +274.59% | -1.57% | -1.57% | -1.57% | -3.75% |
| 5,000 names, skewed | 606,718 | +102.21% | -27.60% | -27.60% | -23.13% | -17.07% |
| 5,000 names, uniform | 780,040 | +93.48% | -38.96% | -38.96% | -38.68% | -35.18% |
| Slow drift | 516,659 | +169.57% | -22.56% | -22.56% | -12.66% | -16.38% |
| Disjoint pages | 524,744 | +166.91% | -0.02% | -0.04% | +0.01% | +7.80% |
| Rare new names | 328,532 | +231.30% | -6.09% | -6.09% | -5.51% | +3.55% |
| Near-unique | 1,615,016 | 0.00% | -11.70% | -11.70% | -11.28% | -9.27% |

The larger page is not free. A lookup then reads and decodes up to four times as many rows, and disjoint or rare values get a larger file. It is only a fair comparison because it needs no new format.

Most of the near-unique gain is not from sharing. The encoder gives up on a dictionary if more than 3 of 4 values are distinct. A page dictionary without that limit, in the released tag 1 layout, already makes this file 9.32% smaller. It changes no other table here. That result has only synthetic data behind it and no speed measurement, so it needs its own check. It would not need a new format version.

For flights in groups of 16, Chosen saves 81,835 bytes. It writes 10 dictionaries with 9,383 bytes and adds 124 bytes to the compressed catalog. The saving is after those costs. The group size and the page size change the result as follows.

| Flights | Local bytes | Chosen, 4 pages | Chosen, 16 pages | Chosen, whole table | Append, 16 pages |
|---|---:|---:|---:|---:|---:|
| 4,096 rows per page | 5,120,653 | -2.27% | -3.97% | -4.36% | -2.83% |
| 16,384 rows per page | 4,749,127 | -1.24% | -1.72% | -1.85% | -1.48% |
| 65,536 rows per page | 4,597,300 | -0.46% | -0.63% | -0.63% | -0.56% |

## Reads

Both sides open the file, read the catalog and decode one text column with the same prototype reader. Each run first asks Windows to drop the file from its cache. The I/O columns exclude the catalog. A lookup hits a random page, so its byte count is one example. The scan reads the column on every page and keeps the decoded dictionaries.

In a cell with a slash, the first number is local and the second is shared. The time ratios are from the first and the second run.

| Column | Lookup reads | Lookup bytes | Lookup time ratio | Scan reads | Scan bytes | Scan time ratio |
|---|---:|---:|---:|---:|---:|---:|
| 8 stable categories | 3 / 4 | 6,951 / 6,925 | 0.93, 1.03 | 48 / 49 | 110,837 / 109,056 | 0.92, 0.94 |
| 5,000 names, skewed | 3 / 4 | 36,371 / 45,409 | 1.35, 1.25 | 48 / 49 | 580,971 / 413,534 | 0.90, 0.84 |
| 5,000 names, uniform | 3 / 4 | 46,343 / 46,999 | 1.19, 1.15 | 48 / 49 | 744,430 / 440,500 | 0.64, 0.61 |
| Slow drift | 3 / 4 | 31,582 / 38,841 | 1.34, 1.34 | 48 / 49 | 505,887 / 389,324 | 0.87, 0.98 |
| Disjoint pages | 3 / 4 | 31,610 / 31,601 | 1.04, 0.96 | 48 / 49 | 506,446 / 506,226 | 1.01, 0.97 |
| Rare new names | 3 / 4 | 20,408 / 20,241 | 1.12, 1.14 | 48 / 49 | 326,607 / 306,583 | 0.95, 0.95 |
| Near-unique | 3 / 4 | 94,934 / 88,053 | 0.99, 1.15 | 48 / 49 | 1,517,562 / 1,328,626 | 0.63, 0.84 |
| Flights `tailnum` | 3 / 4 | 28,533 / 29,171 | 1.20, 0.96 | 63 / 65 | 586,661 / 517,949 | 0.87, 0.73 |
| Flights `dest` | 3 / 4 | 14,533 / 14,386 | 1.03, 1.09 | 63 / 65 | 297,794 / 292,686 | 1.03, 0.86 |

A time ratio is shared divided by local, and below 1 means sharing is faster. It compares the fastest of 81 lookups or 21 scans per side. Other builds kept the CPU and the drive busy, so single pairs ranged from 0.03 to 52 and the medians are noisy. The same ratio moved by up to 0.24 between the runs. Only the slower lookups of skewed and drifting names and the faster scan of uniform names stayed more than 20% away from 1 both times. In a case with little sharing, some pages keep local chunks and read no dictionary.

## Memory

Decoded text columns hold their own dictionary. For all 21 pages of `tailnum` those take 832,768 bytes, and the shared dictionaries take 98,500 bytes. For `dest` it is 21,464 and 2,183 bytes. The uniform names drop from 1,986,996 to 129,998 bytes.

A release would not get this saving by changing the file alone. `ColumnVector::DictText` owns its dictionary, so the page cache would still hold one copy per page until that type can point to a shared one. The dictionary cache would then be extra memory.

## Append speed

The writer has to encode the local chunk and the shared candidates to choose between them. The prototype measured whole pages with `encode_pax_page`, then the extra candidates, on one thread and without file writes. It compresses both code layouts, so this is an upper bound for the cost.

| Table | Run | Local rows per second | With shared candidates |
|---|---|---:|---:|
| Flights | First | 174,997 | 0.85 of local, 0.77 to 0.86 in 5 runs |
| Flights | Second | 388,362 | 0.75 of local |
| Synthetic tables with one text column | First | 701,108 to 2,240,287 | 0.35 to 0.60 of local, 0.25 to 0.72 over all runs |
| Synthetic tables with one text column | Second | 1,532,917 to 3,790,920 | 0.35 to 0.51 of local |

The rows per second are up to about twice as high in the second run, so compare the ratios instead.

## Correctness checks

The tests in the prototype run with the normal suite.

- Every variant returns the exact values and NULLs of every page after a reopen, for all seven synthetic cases with 7 pages in groups of 3, so the last group has one page. An extra table covers an all-NULL page, a constant page, empty strings, a zero byte and multi-byte characters with shared prefixes.
- Each changed byte in a dictionary block fails with a CRC32 error that names the dictionary. A missing directory entry fails with `Missing shared dictionary`. An entry that points past the file fails. A valid dictionary with too few entries fails, and so does a page chunk cut at any length.
- The released decoder rejects a shared chunk with `Unknown bytes codec tag: 3`.

## How it would work

This section is a plan. None of it is implemented outside the test file.

**Locate and validate.** The catalog gets a dictionary directory per table. An entry has an id, the file offset, stored length, raw length, compression algorithm and CRC32 of the stored block. A page chunk names the dictionary id. The reader looks it up in the catalog of its own generation, checks the bounds, reads the block, checks the CRC32, decompresses it to exactly the raw length and decodes it. It checks every code against the entry count. Any failure is `Error::Corruption`. The reader never falls back to an older dictionary or returns NULL.

**Independent reads.** A page needs its catalog and at most one dictionary block per projected column. A dictionary never refers to another dictionary, and it never changes after it is written. A new value goes into the page as an exception or into a new dictionary with a new id. Ids are never reused.

**Appends.** A checkpoint writes new dictionary blocks after the end of data, before the catalog and the same sync that covers pages today. It may use the newest dictionary of the column until the group is full, then it starts a new one. A checkpoint that merges a small last page decodes the old page first and encodes it again.

**Schema changes.** `ADD COLUMN` and `RENAME COLUMN` touch no pages, so they touch no dictionary. The directory uses table ids and dictionary ids, not column names. `DROP COLUMN` rewrites every page of the table today, so the new pages get new dictionaries. After it or a `DROP TABLE`, the next catalog leaves out the entries nobody uses.

**Rollback and crashes.** Dictionaries exist only for checkpointed pages. A rolled back transaction never wrote one. If a checkpoint stops before the new superblock is durable, the old catalog does not list the new blocks, and they are dead bytes like unfinished pages.

**Snapshots and reclamation.** A checkpoint never overwrites a block, so a reader with an older catalog keeps its dictionaries. A checkpoint drops a directory entry when no page of the new catalog uses it. That needs the set of referenced ids per page in the page entry, or a full scan of page chunks. The bytes stay in the file until `VACUUM`. `VACUUM` already refuses to run while a snapshot is open in any process, and it writes a new file, so it can rebuild all groups and drop unused dictionaries there.

**Backup and repair.** A damaged dictionary makes one column unreadable in up to a whole group of pages. Today a damaged chunk loses one page. `squishdb check --full` would have to read every dictionary and check every reference.

## Format change it would need

1. A new format version with its own `SQSHDBnn` magic, as the policy proposed in `docs/FILE_FORMAT.md` requires. A released reader finds an unknown page tag only at query time.
2. The next unused text codec tag for a chunk with a dictionary id, a mode byte, exceptions, an optional list of used entries and codes.
3. The dictionary directory in the catalog, a next dictionary id, and the ids each page uses.
4. A migration step that adds an empty directory. Old pages stay valid. The new tag appears only after the newest superblock has the new version.
5. Readers for all of it, with corruption tests, before any writer uses the tag.

## Run it again

```sh
cargo test --release --test experiment_33_shared_dictionaries -- --ignored --nocapture --test-threads=1
```

Set `SQUISHDB_EXP33_FLIGHTS` to a folder with `flights.csv`, `airlines.csv`, `airports.csv` and `planes.csv` from the nycflights13 0.0.3 package on PyPI. Without it, only the synthetic cases run. Both parts took 97 seconds in the second run.
