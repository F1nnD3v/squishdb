# Sparse validity for NULL-heavy columns (issue #34)

Decision: keep the bitmap. A position list makes files smaller, but the three real tables shrink by at most 0.62% in the default profile. That does not justify a new format version. If another codec raises the format to version 6, add the varint list below to the same version.

Prototype, tests and measurements are in [`tests/experiment_34_sparse_validity.rs`](../../tests/experiment_34_sparse_validity.rs). No database file contains the new layouts.

The numbers were first measured on 2026-12-22. A second run on 2026-12-24, on `main` at `da41718`, gave the same byte counts in every table.

## What was compared

A mixed page stores one of these after its mode byte. All-valid and all-NULL pages keep their one-byte modes.

| Form | Bytes for a 16,384-row page, before compression |
|---|---|
| Bitmap, the shipped mode 2 | 2,048 |
| Varint list | Row count of the rarer kind, its first position, then the distance to each next position |
| Packed list | The same count, then the positions as a shipped integer stream |

A list names the rows with a value if they are at most half of the page, otherwise the NULL rows.

The raw size rule picks the varint list if it has fewer raw bytes than the bitmap. Mode, count and payload are part of that comparison. The best case compresses the chunk with all three forms and keeps the smallest result. It is the lower bound for any rule.

The packed list has no advantage worth a second layout. With random positions it stores between 11 and 88 bytes per page more than the varint list from 93% to 99% NULL in the three compressed profiles, and it is within 5 bytes above that.

## File size

Bytes after `VACUUM`, 16,384 rows per page. The bitmap column is the size of a real database file. The other two replace the affected column chunks and chunk headers in that size. The measurement checks that the bitmap prototype reproduces every stored chunk length.

| Data | Profile | Bitmap | Raw size rule | Best case |
|---|---|---|---|---|
| flights.csv, 336,776 rows, at most 2.8% NULL | None | 6,186,921 | 5,984,108 (-3.28%) | 5,984,108 (-3.28%) |
| | Fast | 4,777,125 | 4,767,405 (-0.20%) | 4,767,377 (-0.20%) |
| | Balanced | 4,749,127 | 4,742,532 (-0.14%) | 4,740,675 (-0.18%) |
| | Max | 4,732,489 | 4,727,474 (-0.11%) | 4,726,650 (-0.12%) |
| weather.csv, 26,115 rows, `wind_gust` 79.6% NULL | None | 981,848 | 970,428 (-1.16%) | 970,428 (-1.16%) |
| | Fast | 306,153 | 305,147 (-0.33%) | 305,147 (-0.33%) |
| | Balanced | 253,092 | 252,715 (-0.15%) | 252,530 (-0.22%) |
| | Max | 249,963 | 249,555 (-0.16%) | 249,462 (-0.20%) |
| planes.csv, 3,322 rows, `speed` 99.3% NULL | None | 36,436 | 35,712 (-1.99%) | 35,712 (-1.99%) |
| | Fast | 18,401 | 18,300 (-0.55%) | 18,300 (-0.55%) |
| | Balanced | 18,385 | 18,271 (-0.62%) | 18,271 (-0.62%) |
| | Max | 17,144 | 17,060 (-0.49%) | 16,997 (-0.86%) |
| Synthetic events, 8 columns, 0% to 99.9% NULL | None | 242,376 | 217,878 (-10.11%) | 213,810 (-11.79%) |
| | Fast | 183,709 | 182,763 (-0.51%) | 182,756 (-0.52%) |
| | Balanced | 182,379 | 181,515 (-0.47%) | 181,510 (-0.48%) |
| | Max | 182,091 | 181,474 (-0.34%) | 181,455 (-0.35%) |
| Synthetic, 12 columns, 90% NULL, random | None | 193,686 | 174,102 (-10.11%) | 172,486 (-10.95%) |
| | Fast | 142,885 | 138,556 (-3.03%) | 138,556 (-3.03%) |
| | Balanced | 133,188 | 126,939 (-4.69%) | 126,939 (-4.69%) |
| | Max | 135,514 | 127,009 (-6.28%) | 127,009 (-6.28%) |
| Synthetic, 12 columns, 99% NULL, random | None | 125,878 | 37,733 (-70.02%) | 37,673 (-70.07%) |
| | Fast | 28,430 | 20,650 (-27.37%) | 20,590 (-27.58%) |
| | Balanced | 27,480 | 20,248 (-26.32%) | 20,240 (-26.35%) |
| | Max | 25,092 | 20,247 (-19.31%) | 20,239 (-19.34%) |
| Synthetic, 12 columns, 99.9% NULL, random | None | 119,033 | 22,181 (-81.37%) | 22,181 (-81.37%) |
| | Fast | 7,410 | 5,229 (-29.43%) | 5,229 (-29.43%) |
| | Balanced | 7,536 | 5,152 (-31.63%) | 5,152 (-31.63%) |
| | Max | 7,263 | 5,151 (-29.08%) | 5,151 (-29.08%) |
| Synthetic, 12 columns, 99% NULL, runs of 64 | None | 125,878 | 35,680 (-71.66%) | 35,680 (-71.66%) |
| | Fast | 13,740 | 12,921 (-5.96%) | 12,918 (-5.98%) |
| | Balanced | 12,611 | 11,722 (-7.05%) | 11,722 (-7.05%) |
| | Max | 12,433 | 11,744 (-5.54%) | 11,742 (-5.56%) |

The synthetic tables have 65,536 rows. The large percentages come from small files. The 27,480-byte file loses 7,232 bytes, which is 151 bytes per column and page, or 0.11 bytes per row.

The three CSV files are from the `nycflights13` 0.0.3 package on PyPI, with `NA` replaced by an empty field.

## Stored cost of the bitmap

The 2,048 raw bytes are not what a file stores. This table has the Balanced profile and small repeating values, as the mean of six pages. Validity is the chunk size minus the size of the same values stored without NULLs.

| NULLs | Positions | Chunk with bitmap | Validity, bitmap | Validity, raw size rule | Chunk change |
|---|---|---|---|---|---|
| 1% | random | 14,380 | 395 | 222 | -1.2% |
| 50% | random | 9,304 | 2,096 | 2,096 | 0% |
| 90% | random | 2,732 | 1,170 | 1,044 | -4.6% |
| 90% | runs of 64 | 1,671 | 108 | 102 | -0.4% |
| 99% | random | 524 | 347 | 203 | -27.4% |
| 99% | runs of 64 | 223 | 46 | 26 | -8.6% |
| 99% | one run at the end | 198 | 20 | 18 | -1.3% |
| 99% | every 100th row | 228 | 50 | 27 | -10.3% |
| 99.9% | random | 112 | 79 | 32 | -42.1% |
| 99.9% | one run at the end | 52 | 20 | 17 | -5.5% |

The raw size rule is not safe in every case. In 11 of 120 combinations of NULL rate, positions, values and compressed profile it made the chunk larger, by at most 78 bytes. Most of those pages have runs, which Brotli already compresses to a few dozen bytes.

## Break-even

Random positions and incompressible integers. The cells show the bytes that the varint list saves per page, as the mean of 8 pages with the minimum and maximum. A negative number means the bitmap is smaller.

| NULLs | None | Fast | Balanced | Max |
|---|---|---|---|---|
| 80% | -1,231 | -531 (-544 to -521) | -40 (-154 to 1) | -116 (-144 to -77) |
| 85% | -412 | -218 (-239 to -203) | 60 (56 to 68) | 81 (25 to 144) |
| 90% | 408 | 71 (58 to 90) | 143 (85 to 181) | 175 (160 to 201) |
| 95% | 1,225 | 278 (258 to 287) | 229 (209 to 244) | 173 (153 to 189) |
| 97% | 1,544 | 324 (316 to 336) | 243 (236 to 258) | 204 (191 to 216) |
| 99% | 1,837 | 223 (217 to 240) | 162 (151 to 175) | 111 (103 to 116) |
| 99.9% | 2,017 | 69 (64 to 76) | 61 (56 to 65) | 53 (50 to 56) |
| 5% | 1,225 | 484 (467 to 495) | 97 (88 to 108) | 39 (23 to 62) |
| 1% | 1,836 | 347 (338 to 358) | 167 (156 to 184) | 140 (126 to 154) |

The varint list breaks even between 85% and 90% NULL in the None and Fast profiles, and between 80% and 85% in Balanced and Max. The raw size rule switches at 87.5%, because a list entry takes one byte and a bitmap spends one bit per row. For nearly full pages the lists of NULLs already win at 5% NULL.

## CPU

Integer columns with random positions, medians of 60 interleaved rounds with p10 to p90. The machine was running other builds, so only the ratios mean something. A read decompresses one column chunk, decodes it and computes `SUM`. The time of the shipped reader is 1.00. The measurement also prints 50% and 99.9% NULL.

| NULLs | Profile | Bitmap read by words, full vector | List, full vector | Bitmap read by words, values only | List, values only |
|---|---|---|---|---|---|
| 1% | None | 0.86 (0.67 to 1.22) | 0.86 (0.63 to 1.26) | 0.51 (0.40 to 0.71) | 0.52 (0.38 to 0.80) |
| 1% | Fast | 0.94 (0.68 to 1.21) | 0.59 (0.33 to 0.73) | 0.81 (0.60 to 1.07) | 0.45 (0.21 to 0.59) |
| 1% | Balanced | 0.90 (0.63 to 1.11) | 0.39 (0.27 to 0.53) | 0.77 (0.53 to 0.91) | 0.23 (0.15 to 0.29) |
| 1% | Max | 0.91 (0.75 to 1.16) | 0.59 (0.38 to 0.73) | 0.81 (0.69 to 0.96) | 0.45 (0.24 to 0.54) |
| 90% | None | 0.68 (0.54 to 1.10) | 0.65 (0.52 to 1.13) | 0.10 (0.08 to 0.16) | 0.09 (0.06 to 0.14) |
| 90% | Fast | 0.79 (0.65 to 1.12) | 0.72 (0.48 to 0.94) | 0.30 (0.21 to 0.46) | 0.26 (0.18 to 0.37) |
| 90% | Balanced | 0.76 (0.60 to 1.22) | 0.75 (0.45 to 1.13) | 0.34 (0.23 to 0.79) | 0.29 (0.19 to 0.50) |
| 90% | Max | 0.80 (0.45 to 1.23) | 0.71 (0.46 to 1.11) | 0.36 (0.22 to 0.56) | 0.29 (0.17 to 0.43) |
| 99% | None | 0.74 (0.57 to 0.99) | 0.73 (0.62 to 0.88) | 0.06 (0.05 to 0.08) | 0.04 (0.02 to 0.04) |
| 99% | Fast | 0.76 (0.58 to 1.17) | 0.55 (0.39 to 0.75) | 0.20 (0.16 to 0.28) | 0.02 (0.02 to 0.02) |
| 99% | Balanced | 0.78 (0.56 to 1.42) | 0.52 (0.35 to 0.74) | 0.24 (0.18 to 0.32) | 0.02 (0.01 to 0.02) |
| 99% | Max | 0.78 (0.54 to 1.10) | 0.53 (0.35 to 0.68) | 0.24 (0.17 to 0.31) | 0.02 (0.01 to 0.02) |

Expanding the list does erase most of the benefit. At 99% NULL in Balanced, a list that feeds the operator directly takes 0.02 of the shipped time. The same list expanded into today's `ColumnVector` takes 0.52. The engine has no vector type that leaves out the NULL rows, so it would get the second number. Only `SUM` was timed. Filters and the other aggregates were checked for equal results.

Two gains need no format change:

- A reader that takes the existing bitmap 64 rows at a time has a median between 0.68 and 0.94. The spread crosses 1.00 in most rows, so measure it on an idle machine before changing `src/encoding.rs`.
- The same reader with a values-only vector has a median of 0.24 at 99% NULL in Balanced. That needs a new `ColumnVector` variant in every filter and aggregate.

Writing with the raw size rule had medians between 0.71 and 1.42 of the shipped encode time, with one exception. At 1% NULL in Max it took 6.48 times as long (5.54 to 7.71). I did not look for the cause, and a version that ships must. Compressing all three forms took 1.16 to 3.39 times as long, and 12.86 times in that same case.

The tables and medians above are from the first run. The second run, on a machine that was again running other builds, supports the same conclusions. At 99% NULL in Balanced, the list took 0.04 of the shipped time fed directly and 0.62 expanded. The bitmap read by words had medians between 0.73 and 0.95 with a full vector, and 0.20 at 99% NULL in Balanced with values only. Writing with the raw size rule had medians between 0.68 and 1.63, and 5.68 at 1% NULL in Max.

## What the tests check

- Every form round-trips through the row path and the vector path at 0%, 1%, 50%, 90%, 99%, 99.9% and 100% NULL, with random positions, runs and one tail run, for all four column types and pages of 1, 7, 8, 9, 63, 65, 1,003 and 16,381 rows.
- The decoded vector is identical to the one from `decode_column_vector`, with the same bytes in the NULL rows. `COUNT(column)`, `MIN`, `MAX`, `SUM`, `AVG`, a filter and projection match a row-at-a-time reference.
- SQL on real database files gives the same results on the vector path and the row path for the same NULL rates.
- The decoder rejects repeated, descending, negative and out-of-range positions, a count of zero or of the whole page, and cut-off input. 50,000 random inputs do not panic.
- The owned and borrowed shipped encoders write the same bytes. The prototype has one decision function for both.

## Format change if this ships later

Released readers fail on an unknown validity mode at query time, after the open succeeded. So the new modes need a new format version, as [the policy](../FILE_FORMAT.md#unknown-versions-and-tags) says. They can share it with other codecs.

- Validity mode 3 lists the rows with a value. Validity mode 4 lists the NULL rows.
- The payload is a `uvarint` count and that many `uvarint` numbers. The first is a position and each later one is the distance to the previous position.
- The count is at least 1 and less than the row count. Each distance after the first is at least 1, and each position is less than the row count. Anything else is `Error::Corruption`.
- The writer uses a list only if mode, count and payload take fewer raw bytes than the bitmap. Both encoders call one function.
- `decode_validity` and the copy of it in `decode_column_vector` both need the new modes.

Reconsider this if a new format version is planned anyway, or if real tables with many columns above 95% NULL and scattered values appear.
