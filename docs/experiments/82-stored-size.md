# Experiment 82: choose integer and REAL codecs by stored size

Issue: [#82](https://github.com/F1nnD3v/squishdb/issues/82). Measured on 2026-12-24 on Windows 11 (x86-64), on commit `a935c9b` with and without this change.

## Decision

The column encoder picks the shortest stream before Brotli or Deflate. The page writer now compresses at most two other streams of the same values and stores the smallest result. The code is in [src/stored_size.rs](../../src/stored_size.rs).

| Column | Fast | Balanced and Max | None |
|---|---|---|---|
| REAL in `ByteShuffle` | also try `Raw` | also try `Raw` | no change |
| INTEGER | no change | also try whole-byte offsets and varint deltas | no change |
| REAL as scaled decimals, rowids, TEXT | no change | no change | no change |

"Whole-byte offsets" is codec 1, frame of reference, with the bit width rounded up to 8, 16, 24 and so on. The width is part of the stream, so released readers accept it. Bit-packed values that cross byte borders hide repeats from Brotli and Deflate.

Two limits skip attempts:

- The first choice stores fewer than 1,024 bytes. This skips 19% of the attempts and gives up 0.02% of the size.
- The other stream is more than 3 times as long as the first one before compression. For the integer and `Raw` attempts of Balanced together, this lowers the extra time from 111% to 79% and the saving from 7.81% to 7.65%. Both figures include scaled decimals, which the final rule skips because they give 0.14% for 11% of the time.

There is no new codec tag and no format change.

## Stored bytes per codec

[tests/experiment_82_stored_size.rs](../../tests/experiment_82_stored_size.rs) compresses up to 16 pages of every numeric column in each shipped codec. The data is the `bench_v2.py` datasets and the real or generated tables of the `real_world.py` presets, 184 columns in total. "Any codec" keeps the smallest of all 11 candidates. "Rule" is the table above. The bytes cover numeric chunks only, not whole files.

| Data | Balanced now | Any codec | Rule | Fast now | Any codec | Rule | Max now | Any codec | Rule |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| ClickBench | 8,073,305 | -7.9% | -7.0% | 8,034,906 | -6.2% | 0% | 8,021,192 | -8.7% | -7.8% |
| Flights | 2,911,339 | -6.9% | -6.9% | 2,891,871 | -5.2% | 0% | 2,880,940 | -6.4% | -6.4% |
| GitHub Archive | 2,021,425 | -7.8% | -6.3% | 1,966,245 | -12.1% | 0% | 2,017,386 | -16.3% | -15.3% |
| NYC taxi | 3,013,007 | -2.3% | -0.5% | 3,050,630 | -2.1% | 0% | 3,003,819 | -2.5% | -0.6% |
| TPC-H (generated) | 5,670,788 | -12.3% | -12.1% | 5,891,459 | -14.4% | -12.5% | 5,680,020 | -14.0% | -13.8% |
| IoT | 994,854 | -18.4% | -18.1% | 1,014,208 | -24.3% | -24.2% | 967,302 | -29.7% | -21.8% |
| IoT, clustered | 507,998 | -34.8% | -34.6% | 556,559 | -39.7% | -39.6% | 511,160 | -39.5% | -39.2% |
| Logs | 240,631 | -4.2% | -4.2% | 241,251 | -3.9% | 0% | 240,639 | -4.2% | -4.2% |
| Logs, clustered | 411,976 | 0% | 0% | 414,599 | 0% | 0% | 411,418 | 0% | 0% |
| Orders | 630,221 | -1.3% | -1.3% | 630,317 | -0.6% | 0% | 630,221 | -1.3% | -1.2% |
| Orders, clustered | 910,377 | 0% | 0% | 914,155 | 0% | 0% | 909,093 | 0% | 0% |
| UUIDs and floats | 762,830 | 0% | 0% | 773,375 | 0% | 0% | 761,108 | 0% | 0% |
| All | 26,148,751 | -8.2% | -7.5% | 26,379,575 | -8.6% | -4.6% | 26,034,298 | -9.9% | -9.0% |

With Balanced, trying every codec takes 6.9 times the encode and compression time of these columns. The rule takes 1.7 times, or 1.07 times with Fast and 2.25 times with Max. These ratios come from one run on a busy PC, so read them as rough factors.

The `Raw` attempt for REAL costs about 5% of the time and gives almost half of the Balanced saving. That is why Fast keeps it and skips the integer attempts.

## File size and load CPU time

Each row loads a whole dataset with `import-bin`, with the old and the new binary in turn. Text columns and parsing are part of it. Other builds shared the PC, so the table has process CPU time and not wall time. The ratio is the median, with the lowest and highest round in parentheses. Balanced and Fast ran 5 rounds and Max ran 3.

| Data | Balanced file | CPU ratio | Fast file | CPU ratio | Max file | CPU ratio |
|---|---:|---:|---:|---:|---:|---:|
| ClickBench, 250,000 rows | -4.2% | 1.02 (0.99 to 1.11) | 0% | 0.96 (0.88 to 1.07) | -5.1% | 1.32 (1.24 to 1.37) |
| Flights, 336,776 rows | -5.2% | 1.28 (1.13 to 1.35) | 0% | 1.07 (0.87 to 1.40) | -4.9% | 2.28 (2.15 to 2.43) |
| GitHub Archive, 1 hour | -2.8% | 1.32 (1.03 to 1.44) | 0% | 0.98 (0.72 to 1.03) | -6.8% | 1.57 (1.36 to 1.63) |
| NYC taxi, 1,000,000 rows | -0.4% | 1.15 (1.03 to 1.35) | 0% | 1.01 (0.94 to 1.12) | -0.5% | 1.71 (1.67 to 1.72) |
| TPC-H, scale factor 0.1 | -4.4% | 1.12 (1.03 to 1.21) | -5.0% | 1.02 (0.91 to 1.22) | -5.5% | 1.69 (1.63 to 1.70) |
| IoT, 150,000 rows | -18.1% | 0.91 (0.88 to 1.17) | -24.1% | 1.04 (0.64 to 1.33) | -21.6% | 1.24 (1.22 to 1.35) |
| Logs, 80,000 rows | -0.9% | 1.00 (0.68 to 1.19) | 0% | 1.14 (0.83 to 1.24) | -1.0% | 0.92 (0.92 to 1.22) |
| Orders, 100,000 rows | -0.6% | 0.97 (0.72 to 1.13) | 0% | 1.06 (1.00 to 1.53) | -0.6% | 1.31 (1.29 to 1.48) |
| UUIDs and floats, 40,000 rows | 0% | 1.31 (0.80 to 1.45) | 0% | 1.07 (0.75 to 1.36) | 0% | 1.40 (1.28 to 1.73) |

NYC taxi pays 15% more load CPU for 0.4% with Balanced. The encoder cannot know that before it compresses. Users who prefer load time can pick Fast.

## Read time

`MAX` and `AVG` over the columns that changed codec, 20 queries per process and 9 interleaved rounds with Balanced. Median CPU ratios of the new file to the old one are 0.91 for flights, 0.97 for GitHub Archive, 0.95 for ClickBench, 1.02 for TPC-H, 1.07 for NYC taxi and 1.10 for IoT. Every range includes 1, so this run shows no clear change.

## Compatibility

The published Windows binary of `v0.5.0-alpha.3` exported all 16 tables from the new Balanced files and all 16 from the new Fast files. Each export has the same SHA-256 as the export of the old file by the old build.

## Left out

- Scaled decimals and the integer streams inside TEXT chunks keep the first choice.
- Whole-byte widths for packed deltas and dictionaries win on some pages. Adding the dictionary to the two integer attempts raises the saving from 7.8% to 7.9%, for 1.25 times the time.
- `VACUUM` copies pages that do not need a rewrite, so an old file shrinks only where pages are encoded again.
- Per-page Bloom filters may use 1/16 of the stored column. A smaller column has a smaller limit.

## Reproduce

```
python3 benchmarks/export_columns.py columns synthetic flights nyc-taxi gharchive tpch clickbench
SQUISH_COLUMNS=columns cargo test --release --test experiment_82_stored_size -- --ignored --nocapture
```

`SQUISH_PROFILE` can be `fast` or `max`. Each line is one page, with `name=stored/raw/encode microseconds/compression microseconds` per codec. The downloads take 0.3 GB in `benchmarks/data`.
