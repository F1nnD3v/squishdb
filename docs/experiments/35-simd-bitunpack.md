# Bit-unpacking: word loads instead of SIMD (#35)

Decision: `bitpack_decode` reads one unaligned 64-bit word per value, in safe Rust, for every width from 1 to 63. We do not ship AVX2 code. The packed layout and the file format stay the same.

The old decoder moved one byte at a time into a 128-bit accumulator. On one kind of CPU core it took a third to a half of the time of most cold queries. The new one makes those queries 11 to 48 percent cheaper at the default compression level. An AVX2 prototype would take off at most another 7 percent.

## How we measured

We took the measurements at commit `8f858b7` on 2026-12-22, except for the section "Repeat on a newer base".

- Intel Core Ultra 7 265K, Windows 11, rustc 1.88.0, release profile. Other jobs kept the CPU saturated.
- The test table has 524,288 telemetry rows in pages of 16,384. Its columns are a device id, a timestamp in milliseconds with jitter, a decimal temperature, a battery level, a status code with 8 values and a firmware string.
- Each query run opened a new `Database` with one worker thread, so nothing came from the cache. The old, new and AVX2 decoders took turns in the same process for 25 rounds.
- Query cost is CPU cycles of the query thread (`QueryThreadCycleTime`), so time spent waiting for a core does not count.
- Every ratio is a median, with the 10th to 90th percentile in brackets.
- This processor has two kinds of core. The old decoder's time per value is about 4 times higher on one kind at wide widths, so we pinned the thread. Core 0 is the kind where the old decoder was faster, core 3 the other kind.

A temporary patch to `bitpack_decode` switched decoders and counted cycles. It is not in the repository. `tests/experiment_35_simd_bitunpack.rs` keeps the old decoder, the AVX2 prototype and the per-width measurement:

`cargo test --release --test experiment_35_simd_bitunpack -- --ignored --nocapture`

## Whole queries

Default compression (`Balanced`). "Share" is the part of the query the old decoder spent unpacking. A ratio below 1 is cheaper.

| Query | Widths | Share, core 0 | New / old, core 0 | Share, core 3 | New / old, core 3 |
|---|---|---|---|---|---|
| Filter on battery | 10 | 14.3% | 0.891 (0.872 to 0.914) | 33.9% | 0.684 (0.663 to 0.734) |
| Filter on status code | 3 | 27.2% | 0.808 (0.789 to 0.838) | 49.3% | 0.554 (0.539 to 0.573) |
| Timestamp range | 14 | 14.3% | 0.889 (0.856 to 0.941) | 33.6% | 0.681 (0.626 to 0.742) |
| `SUM(battery)` | 10 | 26.1% | 0.803 (0.774 to 0.828) | 49.3% | 0.521 (0.481 to 0.565) |
| `AVG(temp)` | 9 to 12 | 19.7% | 0.858 (0.829 to 0.865) | 40.6% | 0.621 (0.602 to 0.653) |
| `GROUP BY device_id` | 6, 10 | 23.3% | 0.829 (0.821 to 0.845) | 45.8% | 0.567 (0.556 to 0.586) |
| `GROUP BY` firmware text | 3, 10 | 26.6% | 0.813 (0.794 to 0.843) | 49.7% | 0.542 (0.523 to 0.561) |
| `GROUP BY TIME_BUCKET` | 9 to 12, 14 | 19.3% | 0.848 (0.823 to 0.874) | 42.9% | 0.596 (0.586 to 0.620) |

The other storage settings, as the range of medians over the same eight queries:

| Storage | New / old, core 0 | New / old, core 3 |
|---|---|---|
| `Balanced`, clustered by device and time | 0.799 to 0.997 | 0.523 to 0.997 |
| `Fast` | 0.763 to 0.883 | 0.469 to 0.656 |
| `None` | 0.505 to 0.836 | 0.254 to 0.592 |

In the clustered table the timestamps use no packed codec, so the timestamp range query does not change. That is the 0.997.

## Repeat on a newer base

On 2026-12-24 we ported the change to `dc6a388` and compared the old and new decoders again. We generated a new table of the same shape, with 524,288 rows in pages of 16,384, default compression and one worker thread. The two decoders took turns for 25 rounds and returned the same rows. The ratios compare CPU cycles. The times are medians of wall time on a busy machine, so read the ratios first.

| Query | New / old, core 0 | Old to new, core 0 | New / old, core 3 | Old to new, core 3 |
|---|---|---|---|---|
| Filter on battery | 0.842 (0.747 to 0.908) | 6.72 to 4.60 ms | 0.470 (0.457 to 0.504) | 6.94 to 3.11 ms |
| Filter on status code | 0.872 (0.825 to 1.032) | 5.58 to 8.40 ms | 0.584 (0.555 to 0.631) | 9.19 to 3.80 ms |
| Timestamp range | 0.942 (0.751 to 1.135) | 0.35 to 0.32 ms | 0.735 (0.701 to 0.856) | 0.40 to 0.30 ms |
| `SUM(battery)` | 0.614 (0.539 to 0.680) | 2.02 to 1.24 ms | 0.276 (0.266 to 0.298) | 4.76 to 1.29 ms |
| `AVG(temp)` | 0.668 (0.635 to 0.792) | 2.18 to 1.56 ms | 0.377 (0.358 to 0.394) | 6.03 to 2.14 ms |
| `GROUP BY device_id` | 0.836 (0.756 to 0.938) | 13.13 to 9.02 ms | 0.579 (0.558 to 0.605) | 18.88 to 9.69 ms |
| `GROUP BY` firmware text | 0.775 (0.735 to 0.848) | 8.50 to 4.85 ms | 0.437 (0.404 to 0.489) | 13.79 to 5.11 ms |
| `GROUP BY TIME_BUCKET` | 0.862 (0.741 to 0.991) | 19.50 to 17.62 ms | 0.602 (0.559 to 0.631) | 30.28 to 16.72 ms |

The status code filter on core 0 used fewer cycles but had a longer median wall time in this run. We did not repeat the AVX2 comparison inside whole queries.

## Every width

A second table held one random column of each width from 1 to 63, 131,072 rows, default compression, 21 rounds. The table shows the range of medians inside each group of widths, new / old.

| Widths | `MAX(x)`, core 0 | Filter, core 0 | `MAX(x)`, core 3 | Filter, core 3 |
|---|---|---|---|---|
| 1 to 8 | 0.525 to 0.817 | 0.814 to 1.000 | 0.291 to 0.422 | 0.624 to 1.000 |
| 9 to 16 | 0.469 to 0.521 | 0.813 to 0.843 | 0.224 to 0.272 | 0.527 to 0.614 |
| 17 to 32 | 0.346 to 0.461 | 0.703 to 0.798 | 0.149 to 0.222 | 0.399 to 0.510 |
| 33 to 48 | 0.275 to 0.347 | 0.623 to 0.716 | 0.138 to 0.168 | 0.339 to 0.404 |
| 49 to 57 | 0.256 to 0.293 | 0.583 to 0.626 | 0.113 to 0.147 | 0.292 to 0.339 |
| 58 to 63 | 0.291 to 0.305 | 0.594 to 0.617 | 0.107 to 0.163 | 0.289 to 0.308 |

Every width gains, so the new loop replaces the old one for all of them. The 1.000 is the filter at width 1. No row can match it, so the zone maps skip every page and nothing is unpacked. Widths 0 and 64 keep their own code. The encoder never picks a 64-bit packed stream, because raw storage is smaller.

## The decoder alone

16,384 values per call. Speed ratios above 1 are faster.

| Width | New, million values/s, core 0 | New / old, core 0 | AVX2 / new, core 0 | New / old, core 3 | AVX2 / new, core 3 |
|---|---|---|---|---|---|
| 1 | 2,260 | 4.39 (3.11 to 4.72) | 2.58 (2.35 to 2.85) | 9.52 (8.24 to 10.52) | 2.90 (2.78 to 3.00) |
| 3 | 923 | 1.82 (1.41 to 2.01) | 6.59 (1.48 to 9.57) | 4.05 (2.96 to 4.72) | 7.21 (1.62 to 10.45) |
| 6 | 1,042 | 2.14 (1.49 to 3.75) | 1.29 (0.39 to 8.86) | 5.02 (4.29 to 9.12) | 1.32 (0.43 to 7.56) |
| 10 | 2,260 | 3.70 (1.60 to 5.05) | 4.06 (0.54 to 9.14) | 12.89 (5.09 to 14.15) | 3.23 (0.50 to 8.32) |
| 14 | 2,283 | 4.06 (3.94 to 4.30) | 3.89 (3.55 to 4.48) | 15.79 (10.20 to 28.57) | 3.18 (2.94 to 5.51) |
| 20 | 2,149 | 4.81 (4.68 to 4.92) | 4.55 (3.91 to 4.78) | 19.79 (19.48 to 20.09) | 3.18 (3.08 to 3.28) |
| 32 | 2,316 | 7.32 (7.14 to 7.55) | 3.80 (3.48 to 4.03) | 28.42 (27.99 to 33.63) | 3.26 (3.05 to 3.38) |
| 48 | 2,291 | 10.22 (10.02 to 11.44) | 2.90 (2.75 to 2.97) | 42.11 (37.51 to 67.27) | 2.87 (2.70 to 3.69) |
| 57 | 2,260 | 11.34 (11.06 to 13.94) | 2.74 (2.64 to 2.80) | 53.90 (36.52 to 109.42) | 2.86 (2.67 to 6.58) |
| 58 | 1,514 | 7.53 (7.15 to 7.67) | 1.00 (0.99 to 1.04) | 36.64 (28.18 to 78.71) | 1.03 (0.42 to 1.11) |
| 63 | 1,510 | 8.06 (7.99 to 8.81) | 1.00 (0.99 to 1.01) | 34.43 (30.15 to 68.57) | 1.05 (0.68 to 1.25) |

The noisy rows at widths 3 to 10 are the first ones each run measures. The test prints all 64 widths.

Short chunks matter less, but they must not get slower. At 64 values per call the new decoder is 1.28 to 3.76 times as fast on core 0 and 3.45 to 14.96 times on core 3, for widths 3, 10, 14 and 32. At 8 values per call the ratio is 0.97 to 1.06 on core 0 and 1.05 to 1.48 on core 3. The 0.97 has a spread of 0.79 to 1.14.

## Why not AVX2

The prototype checks for AVX2 at run time, unpacks groups of eight values for widths 1 to 57, and gives the rest to the scalar loop.

- At 16,384 values per call it is 1.3 to 7 times as fast as the new scalar loop in the table above, and mostly 2.5 to 4.5 times. Whole queries gain far less, because unpacking is now a small part of them. AVX2 / new is 0.93 to 1.00 at the default compression and 0.81 to 0.97 with no compression.
- `MAX(x)` got slower at width 2 (1.48 on core 0, 1.71 on core 3) and at width 3 (1.16 and 1.13). We did not look for the cause.
- At 8 values per call it runs at 0.86 to 0.92 of the scalar speed, which is the cost of the CPU check and setup. At 64 values it runs at 0.26 to 0.98, because its setup and its separate tail buffer cost more than the few groups it unpacks.
- The release binary was 3,644,416 bytes before this change and 3,644,928 bytes after it. At `dc6a388` both are 4,189,184 bytes. AVX2 added 1,536 bytes to an earlier version of the scalar decoder.
- It needs `unsafe` code for one architecture, and ARM and WebAssembly would still run the scalar loop.

Look at this again if queries over uncompressed files become the common case. That is where AVX2 saved the most, 19 percent of `SUM(battery)`.

## Checks

The tests compare the shipped decoder and the prototype with the old decoder. They compare values, final position and error text for every width from 0 to 64, for 0 to 70 values and for five longer counts, at random offsets, with random bytes after the stream. A second test cuts every stream at each byte and tries invalid widths and counts that overflow. Three deliberate bugs in the decoder made both tests fail.

The shipped decoder has no code for a specific architecture. The same tests pass as a `wasm32-wasip1` build under Node 22, where the prototype is not compiled.
