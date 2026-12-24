# Experiment 31: delta-of-delta for timestamps

Issue: [#31](https://github.com/F1nnD3v/squishdb/issues/31). Measured on 2026-12-24 at commit `15e3cb9` plus this experiment, on Windows 11 (x86-64). An earlier run at commit `f8b09b0` gave the same byte counts in every table.

## Decision

SquishDB does not get a delta-of-delta tag. The shipped encoder stays as it is.

- Fixed intervals do not need it. The raw stream shrinks from 4.38 to 0.001 bytes per value in nanoseconds, but Brotli already stores the current stream in 0.0044. A whole database file gets 0.6 to 0.8% smaller.
- Jittered intervals do gain. With Balanced compression, delta-of-delta cuts ms, us and ns timestamps by 8 to 41% against the current encoder. Against the better of the two shipped delta codecs, the cut is 8 to 32%.
- A simpler layout gains more on the same data. Storing each delta minus one base delta per page is another 2 to 17% smaller than delta-of-delta. A change of a delta contains the noise of two deltas, so delta-of-delta amplifies jitter. When the encoder chooses by stored size, delta-of-delta wins only where the difference is below 0.002 bytes per value.

A new tag stays in every future decoder, so it should be the base-delta layout and not this one. [What to do instead](#what-to-do-instead) has the order and the format change.

## Layouts

All of them store the first value as `zigzag`. The code is in `tests/experiment_31_delta_of_delta.rs`.

| Name | After the first value |
|---|---|
| delta bits, delta varint | The shipped codecs 2 and 3, forced |
| DoD bits | First delta, a bit width, then the bit-packed `zigzag` change of each delta |
| DoD varint | First delta, then the change of each delta as `zigzag` |
| DoD zero runs | First delta, then pairs of a zero count and a nonzero change |
| min-delta bits | Smallest delta, a bit width, then each delta minus the smallest one, bit-packed |
| median varint | Median delta, then each delta minus the median as `zigzag` |

"Current" is `encode_i64_stream`. "Current + DoD" and "current + base delta" add the new layouts to its choice, which goes by raw length. The three "best" columns keep the smallest chunk after compression instead. "Best shipped delta" chooses among the current encoder's result and the two shipped delta codecs, so it needs no new tag.

Differences are computed in `i128`. If a delta, a change of a delta or a distance to the median does not fit in an `i64`, the layout refuses the page and the current encoder stores it. The decoder adds with overflow checks and returns `Error::Corruption` if a value leaves the `i64` range. Every length above includes the tag, the header fields and the validity byte.

## Data

Each data set has 262,144 values in 16 pages of 16,384 rows. One sample arrives every 10 s, built in nanoseconds and rounded down to the unit.

- Jitter moves each sample around its slot by a uniform amount of up to 2 or 500 ms. A stall delays 1% of the samples by up to 500 ms more.
- The drifting clock adds up to 2 ms of error to every interval, and the errors add up.
- At 1% of the samples, a gap skips 1 to 99 further intervals.
- "16 devices per tick" repeats every timestamp 16 times.
- "Late within 64 rows" shuffles each group of 64 rows. "Shuffled" shuffles the whole data set.

The data is synthetic. Real clocks can have other noise, so check the base-delta layout on recorded timestamps before it ships.

## Bytes per value before secondary compression

| Data | current | delta bits | delta varint | DoD bits | DoD varint | DoD zero runs | min-delta bits | median varint |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| fixed interval, s | 0.6255 | 0.6255 | 1.0004 | 0.0005 | 1.0004 | 0.0006 | 0.0005 | 1.0004 |
| fixed interval, ms | 1.8755 | 1.8755 | 3.0003 | 0.0007 | 1.0005 | 0.0008 | 0.0007 | 1.0006 |
| fixed interval, us | 3.1255 | 3.1255 | 4.0004 | 0.0009 | 1.0007 | 0.0010 | 0.0009 | 1.0008 |
| fixed interval, ns | 4.3755 | 4.3755 | 5.0004 | 0.0010 | 1.0009 | 0.0011 | 0.0010 | 1.0009 |
| jitter 2 ms, s | 0.6255 | 0.6255 | 1.0004 | 0.0005 | 1.0004 | 0.0006 | 0.0005 | 1.0004 |
| jitter 2 ms, ms | 1.8755 | 1.8755 | 3.0003 | 0.5007 | 1.0005 | 1.7510 | 0.3757 | 1.0006 |
| jitter 2 ms, us | 3.1255 | 3.1255 | 4.0004 | 1.7507 | 1.9845 | 2.9841 | 1.6259 | 1.9693 |
| jitter 2 ms, ns | 4.3755 | 4.3755 | 5.0004 | 3.0007 | 3.7387 | 4.7386 | 2.8759 | 3.5409 |
| jitter 500 ms, s | 0.6255 | 0.6255 | 1.0004 | 0.0005 | 1.0004 | 0.0006 | 0.0005 | 1.0004 |
| jitter 500 ms, ms | 1.8755 | 1.8755 | 3.0003 | 1.5005 | 1.9365 | 2.9354 | 1.3757 | 1.8764 |
| jitter 500 ms, us | 3.1255 | 3.1255 | 4.0004 | 2.7506 | 3.1352 | 4.1350 | 2.6258 | 2.9840 |
| jitter 500 ms, ns | 4.3755 | 4.3755 | 5.0004 | 4.0005 | 4.8654 | 5.8653 | 3.8759 | 4.7474 |
| jitter 2 ms, 1% stalls, s | 0.6255 | 0.6255 | 1.0004 | 0.0162 | 1.0004 | 0.0006 | 0.0162 | 1.0004 |
| jitter 2 ms, 1% stalls, ms | 1.8755 | 1.8755 | 3.0003 | 1.3756 | 1.0265 | 1.7834 | 1.2507 | 1.0176 |
| jitter 2 ms, 1% stalls, us | 3.1255 | 3.1255 | 4.0004 | 2.6256 | 2.0136 | 3.0131 | 2.5008 | 1.9886 |
| jitter 2 ms, 1% stalls, ns | 4.3755 | 4.3755 | 5.0004 | 3.8756 | 3.7686 | 4.7685 | 3.7509 | 3.5637 |
| drifting clock 2 ms, s | 0.6255 | 0.6255 | 1.0004 | 0.0240 | 1.0004 | 0.0010 | 0.0162 | 1.0004 |
| drifting clock 2 ms, ms | 1.8755 | 1.8755 | 3.0003 | 0.5007 | 1.0005 | 1.5837 | 0.3757 | 1.0006 |
| drifting clock 2 ms, us | 3.1255 | 3.1255 | 4.0004 | 1.6257 | 1.9692 | 2.9686 | 1.5009 | 1.9689 |
| drifting clock 2 ms, ns | 4.3755 | 4.3755 | 5.0004 | 2.8757 | 3.5409 | 4.5408 | 2.7509 | 3.4730 |
| 1% gaps, s | 1.0098 | 1.3754 | 1.0098 | 1.3754 | 1.0190 | 0.0615 | 1.2505 | 1.0098 |
| 1% gaps, ms | 2.6254 | 2.6254 | 3.0003 | 2.6254 | 1.0402 | 0.0828 | 2.5006 | 1.0205 |
| 1% gaps, us | 3.8755 | 3.8755 | 4.0090 | 3.8755 | 1.0773 | 0.1198 | 3.7507 | 1.0393 |
| 1% gaps, ns | 5.0103 | 5.1254 | 5.0103 | 5.1254 | 1.0999 | 0.1424 | 5.0007 | 1.0507 |
| 16 devices per tick, s | 0.3752 | 0.6255 | 1.0004 | 0.6255 | 1.0004 | 0.2503 | 0.5005 | 1.0004 |
| 16 devices per tick, ms | 0.4377 | 1.8755 | 1.1253 | 1.8754 | 1.2502 | 0.5001 | 1.7505 | 1.1254 |
| 16 devices per tick, us | 0.5627 | 3.1255 | 1.1879 | 3.1254 | 1.3752 | 0.6251 | 3.0005 | 1.1879 |
| 16 devices per tick, ns | 0.6252 | 4.3755 | 1.2504 | 4.3753 | 1.5001 | 0.7501 | 4.2505 | 1.2504 |
| late within 64 rows, s | 1.5004 | 1.5004 | 1.8221 | 1.5004 | 1.9027 | 2.8867 | 1.3755 | 1.8226 |
| late within 64 rows, ms | 2.7504 | 2.7504 | 3.0013 | 2.7504 | 2.9989 | 3.9829 | 2.6256 | 2.9705 |
| late within 64 rows, us | 4.0004 | 4.0004 | 4.6381 | 4.0005 | 4.7757 | 5.7597 | 3.8758 | 4.5927 |
| late within 64 rows, ns | 5.2504 | 5.2504 | 5.9695 | 5.2505 | 5.9453 | 6.9293 | 5.1258 | 5.9083 |
| shuffled, s | 2.7505 | 2.8754 | 3.3549 | 3.0003 | 3.6069 | 4.6068 | 2.8756 | 3.3548 |
| shuffled, ms | 4.0005 | 4.1253 | 4.8992 | 4.2504 | 4.9489 | 5.9488 | 4.1256 | 4.8993 |
| shuffled, us | 5.2507 | 5.3754 | 6.0131 | 5.5004 | 6.2526 | 7.2525 | 5.3758 | 6.0133 |
| shuffled, ns | 6.5007 | 6.6254 | 7.7951 | 6.7504 | 7.8924 | 8.8923 | 6.6259 | 7.7951 |

## Bytes per value after Balanced compression

| Data | current | delta bits | delta varint | DoD bits | DoD varint | DoD zero runs | min-delta bits | median varint | current + DoD | current + base delta | best shipped delta | best + DoD | best + base delta |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| fixed interval, s | 0.0021 | 0.0021 | 0.0015 | 0.0005 | 0.0015 | 0.0006 | 0.0005 | 0.0015 | 0.0005 | 0.0005 | 0.0015 | 0.0005 | 0.0005 |
| fixed interval, ms | 0.0032 | 0.0032 | 0.0017 | 0.0007 | 0.0018 | 0.0008 | 0.0007 | 0.0018 | 0.0007 | 0.0007 | 0.0017 | 0.0007 | 0.0007 |
| fixed interval, us | 0.0038 | 0.0038 | 0.0021 | 0.0009 | 0.0020 | 0.0010 | 0.0009 | 0.0020 | 0.0009 | 0.0009 | 0.0021 | 0.0009 | 0.0009 |
| fixed interval, ns | 0.0044 | 0.0044 | 0.0022 | 0.0010 | 0.0022 | 0.0011 | 0.0010 | 0.0021 | 0.0010 | 0.0010 | 0.0022 | 0.0010 | 0.0010 |
| jitter 2 ms, s | 0.0021 | 0.0021 | 0.0015 | 0.0005 | 0.0015 | 0.0006 | 0.0005 | 0.0015 | 0.0005 | 0.0005 | 0.0015 | 0.0005 | 0.0005 |
| jitter 2 ms, ms | 0.5979 | 0.5979 | 0.5392 | 0.4092 | 0.4217 | 0.5258 | 0.3590 | 0.3573 | 0.4092 | 0.3590 | 0.5392 | 0.4092 | 0.3573 |
| jitter 2 ms, us | 2.7633 | 2.7633 | 2.2152 | 1.7476 | 1.9266 | 2.2907 | 1.6259 | 1.8246 | 1.7476 | 1.6259 | 2.2152 | 1.7476 | 1.6259 |
| jitter 2 ms, ns | 4.1497 | 4.1497 | 3.7430 | 2.9985 | 3.3400 | 3.7684 | 2.8759 | 3.2284 | 2.9985 | 2.8759 | 3.7430 | 2.9985 | 2.8759 |
| jitter 500 ms, s | 0.0021 | 0.0021 | 0.0015 | 0.0005 | 0.0015 | 0.0006 | 0.0005 | 0.0015 | 0.0005 | 0.0005 | 0.0015 | 0.0005 | 0.0005 |
| jitter 500 ms, ms | 1.8092 | 1.8092 | 1.8432 | 1.4880 | 1.6714 | 2.0246 | 1.3757 | 1.5645 | 1.4880 | 1.3757 | 1.8092 | 1.4880 | 1.3757 |
| jitter 500 ms, us | 3.0933 | 3.0933 | 3.1462 | 2.7506 | 3.0564 | 3.4530 | 2.6258 | 2.9329 | 2.7506 | 2.6258 | 3.0933 | 2.7506 | 2.6258 |
| jitter 500 ms, ns | 4.3592 | 4.3592 | 4.3983 | 4.0005 | 4.3994 | 4.8945 | 3.8759 | 4.2918 | 4.0005 | 3.8759 | 4.3592 | 4.0005 | 3.8759 |
| jitter 2 ms, 1% stalls, s | 0.0022 | 0.0022 | 0.0015 | 0.0006 | 0.0015 | 0.0006 | 0.0007 | 0.0015 | 0.0006 | 0.0007 | 0.0015 | 0.0006 | 0.0006 |
| jitter 2 ms, 1% stalls, ms | 0.6494 | 0.6494 | 0.5925 | 0.6755 | 0.4748 | 0.5852 | 0.5240 | 0.3952 | 0.4748 | 0.3952 | 0.5925 | 0.4748 | 0.3952 |
| jitter 2 ms, 1% stalls, us | 2.7715 | 2.7715 | 2.2439 | 2.2444 | 1.9563 | 2.3216 | 2.1247 | 1.8452 | 1.9563 | 1.8452 | 2.2439 | 1.9563 | 1.8452 |
| jitter 2 ms, 1% stalls, ns | 4.1566 | 4.1566 | 3.7724 | 3.5790 | 3.3680 | 3.7978 | 3.5667 | 3.2484 | 3.3680 | 3.2484 | 3.7724 | 3.3680 | 3.2484 |
| drifting clock 2 ms, s | 0.0024 | 0.0024 | 0.0017 | 0.0009 | 0.0018 | 0.0009 | 0.0008 | 0.0017 | 0.0008 | 0.0008 | 0.0017 | 0.0008 | 0.0008 |
| drifting clock 2 ms, ms | 0.5736 | 0.5736 | 0.5102 | 0.3484 | 0.3891 | 0.4774 | 0.3398 | 0.3503 | 0.3484 | 0.3398 | 0.5102 | 0.3484 | 0.3398 |
| drifting clock 2 ms, us | 2.7324 | 2.7324 | 2.0267 | 1.6249 | 1.8243 | 2.1855 | 1.5009 | 1.7392 | 1.6249 | 1.5009 | 2.0267 | 1.6249 | 1.5009 |
| drifting clock 2 ms, ns | 4.1312 | 4.1312 | 3.6938 | 2.8757 | 3.2284 | 3.6471 | 2.7509 | 3.1410 | 2.8757 | 2.7509 | 3.6938 | 2.8757 | 2.7509 |
| 1% gaps, s | 0.0421 | 0.0524 | 0.0421 | 0.0571 | 0.0512 | 0.0446 | 0.0431 | 0.0420 | 0.0446 | 0.0421 | 0.0421 | 0.0421 | 0.0418 |
| 1% gaps, ms | 0.0630 | 0.0630 | 0.0541 | 0.0783 | 0.0601 | 0.0564 | 0.0510 | 0.0457 | 0.0564 | 0.0457 | 0.0541 | 0.0539 | 0.0457 |
| 1% gaps, us | 0.0704 | 0.0704 | 0.0592 | 0.0967 | 0.0748 | 0.0706 | 0.0617 | 0.0541 | 0.0706 | 0.0541 | 0.0592 | 0.0592 | 0.0541 |
| 1% gaps, ns | 0.0670 | 0.0824 | 0.0670 | 0.1154 | 0.0861 | 0.0830 | 0.0579 | 0.0593 | 0.0830 | 0.0593 | 0.0670 | 0.0670 | 0.0579 |
| 16 devices per tick, s | 0.0653 | 0.0021 | 0.0017 | 0.0020 | 0.0019 | 0.0018 | 0.0020 | 0.0019 | 0.0018 | 0.0653 | 0.0017 | 0.0017 | 0.0017 |
| 16 devices per tick, ms | 0.1234 | 0.0023 | 0.0021 | 0.0025 | 0.0022 | 0.0021 | 0.0024 | 0.0022 | 0.1234 | 0.1234 | 0.0021 | 0.0021 | 0.0021 |
| 16 devices per tick, us | 0.1806 | 0.0023 | 0.0024 | 0.0027 | 0.0026 | 0.0024 | 0.0024 | 0.0023 | 0.1806 | 0.1806 | 0.0023 | 0.0023 | 0.0023 |
| 16 devices per tick, ns | 0.2571 | 0.0025 | 0.0025 | 0.0032 | 0.0029 | 0.0026 | 0.0026 | 0.0025 | 0.2571 | 0.2571 | 0.0025 | 0.0025 | 0.0025 |
| late within 64 rows, s | 1.3333 | 1.3333 | 1.3159 | 1.4039 | 1.4571 | 1.4490 | 1.3451 | 1.3162 | 1.3377 | 1.3451 | 1.3159 | 1.3159 | 1.3154 |
| late within 64 rows, ms | 2.2071 | 2.2071 | 1.6004 | 2.5465 | 2.0457 | 1.7855 | 2.3937 | 1.6058 | 2.2071 | 2.3937 | 1.6004 | 1.6004 | 1.5950 |
| late within 64 rows, us | 1.6872 | 1.6872 | 1.7093 | 2.0104 | 1.8958 | 1.8979 | 2.4927 | 1.7099 | 1.6872 | 2.4927 | 1.6872 | 1.6872 | 1.6872 |
| late within 64 rows, ns | 2.0624 | 2.0624 | 1.8114 | 2.2371 | 1.9399 | 1.9618 | 2.0355 | 1.8087 | 2.0624 | 2.0355 | 1.8114 | 1.8114 | 1.8085 |
| shuffled, s | 2.7399 | 2.8691 | 3.0908 | 2.9348 | 3.2052 | 3.6601 | 2.8736 | 3.0911 | 2.7399 | 2.7399 | 2.7399 | 2.7399 | 2.7399 |
| shuffled, ms | 3.8006 | 4.0646 | 4.2660 | 4.1649 | 4.3727 | 4.8550 | 4.0496 | 4.2661 | 3.8006 | 3.8006 | 3.8006 | 3.8006 | 3.8006 |
| shuffled, us | 5.0098 | 5.2082 | 5.4318 | 5.2417 | 5.5551 | 6.0644 | 5.1634 | 5.4319 | 5.0098 | 5.0098 | 5.0098 | 5.0098 | 5.0098 |
| shuffled, ns | 6.1040 | 6.3165 | 6.6369 | 6.4141 | 6.7480 | 7.2252 | 6.2387 | 6.6374 | 6.1040 | 6.1040 | 6.1040 | 6.1040 | 6.1040 |

The Fast and Max profiles lead to the same decision. The largest win of "best + DoD" over "best + base delta" in all three profiles is 0.0018 bytes per value, for 16 devices per tick with Fast.

Raw length is a poor way to choose. For 16 devices per tick in nanoseconds the current encoder picks run length, which compresses to 0.2571 bytes per value. The shipped delta codecs reach 0.0025. The same flaw makes "current + DoD" 24% larger than the current encoder for 1% gaps in nanoseconds, and "current + base delta" 48% larger for late rows in microseconds.

## Database file size

A table with `ts INTEGER, device INTEGER, value REAL` and 262,144 rows, written by SquishDB with the Balanced profile. The first two numeric columns are measured. The test finds every page in that file byte for byte, replaces the timestamp chunk, rebuilds the page header and adds up the new sizes. It does not write a file with the new layouts. The catalog stays as it was, so its page offsets and lengths could change the total by a few bytes.

| Data | current file | timestamp chunks | current + DoD | current + base delta | best shipped delta | best + DoD | best + base delta |
|---|---:|---:|---:|---:|---:|---:|---:|
| fixed interval, ms | 118408 | 828 | 117740 (-0.6%) | 117740 (-0.6%) | 118029 (-0.3%) | 117740 (-0.6%) | 117740 (-0.6%) |
| fixed interval, ns | 118798 | 1166 | 117872 (-0.8%) | 117872 (-0.8%) | 118200 (-0.5%) | 117872 (-0.8%) | 117872 (-0.8%) |
| jitter 2 ms, ms | 274371 | 156725 | 224911 (-18.0%) | 211747 (-22.8%) | 258997 (-5.6%) | 224911 (-18.0%) | 211303 (-23.0%) |
| jitter 2 ms, us | 842096 | 724387 | 575828 (-31.6%) | 543917 (-35.4%) | 698402 (-17.1%) | 575828 (-31.6%) | 543917 (-35.4%) |
| jitter 2 ms, ns | 1205585 | 1087819 | 903811 (-25.0%) | 871670 (-27.7%) | 1098984 (-8.8%) | 903811 (-25.0%) | 871670 (-27.7%) |
| jitter 2 ms, 1% stalls, ms | 287888 | 170241 | 242121 (-15.9%) | 221245 (-23.1%) | 272978 (-5.2%) | 242121 (-15.9%) | 221245 (-23.1%) |
| 1% gaps, ms | 134189 | 16514 | 132434 (-1.3%) | 129652 (-3.4%) | 131855 (-1.7%) | 131813 (-1.8%) | 129652 (-3.4%) |
| 16 devices per tick, ms | 149903 | 32356 | 149903 (0.0%) | 149903 (0.0%) | 118107 (-21.2%) | 118069 (-21.2%) | 118107 (-21.2%) |
| late within 64 rows, ms | 696216 | 578589 | 696216 (0.0%) | 745132 (+7.0%) | 537170 (-22.8%) | 537170 (-22.8%) | 535738 (-23.1%) |
| shuffled, ms | 1113932 | 996310 | 1113932 (0.0%) | 1113932 (0.0%) | 1113932 (0.0%) | 1113932 (0.0%) | 1113932 (0.0%) |

## CPU cost

Ratios below 1 are faster. Each cell is the median of 41 interleaved rounds, with the 10th and 90th percentile. Other builds used the CPU at the same time, so the spreads are wide and small differences mean nothing.

Encoding without secondary compression, relative to the current encoder:

| Data | current | delta bits | delta varint | DoD bits | DoD varint | DoD zero runs | min-delta bits | median varint | current + DoD | current + base delta |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| fixed interval, ms | 1.00 (1.00-1.00) | 0.17 (0.06-0.24) | 0.04 (0.03-0.06) | 0.06 (0.05-0.08) | 0.05 (0.04-0.08) | 0.07 (0.05-0.09) | 0.04 (0.03-0.07) | 0.07 (0.06-0.10) | 1.18 (0.94-1.51) | 1.15 (0.86-1.49) |
| jitter 2 ms, ms | 1.00 (1.00-1.00) | 0.15 (0.06-0.21) | 0.04 (0.02-0.07) | 0.12 (0.05-0.22) | 0.05 (0.02-0.14) | 0.08 (0.06-0.13) | 0.11 (0.06-0.20) | 0.06 (0.04-0.18) | 1.31 (0.97-2.34) | 1.23 (0.86-1.95) |
| 1% gaps, ms | 1.00 (1.00-1.00) | 0.21 (0.11-0.45) | 0.03 (0.02-0.10) | 0.25 (0.11-0.68) | 0.05 (0.02-0.13) | 0.05 (0.03-0.13) | 0.22 (0.10-0.42) | 0.06 (0.03-0.13) | 1.40 (0.81-2.16) | 1.29 (0.94-1.72) |
| shuffled, ms | 1.00 (1.00-1.00) | 0.32 (0.12-0.41) | 0.08 (0.04-0.15) | 0.34 (0.16-0.53) | 0.11 (0.07-0.19) | 0.12 (0.08-0.16) | 0.40 (0.17-0.68) | 0.15 (0.08-0.29) | 1.69 (0.99-5.71) | 1.48 (0.98-2.04) |
| fixed interval, ns | 1.00 (1.00-1.00) | 0.23 (0.12-0.40) | 0.05 (0.03-0.07) | 0.04 (0.03-0.08) | 0.04 (0.03-0.06) | 0.05 (0.03-0.07) | 0.03 (0.02-0.04) | 0.05 (0.03-0.07) | 1.18 (0.69-2.18) | 1.11 (0.85-1.88) |
| jitter 2 ms, ns | 1.00 (1.00-1.00) | 0.22 (0.11-0.37) | 0.05 (0.03-0.19) | 0.20 (0.09-0.46) | 0.11 (0.07-0.26) | 0.10 (0.07-0.22) | 0.20 (0.10-0.44) | 0.14 (0.08-0.35) | 1.53 (0.80-3.15) | 1.50 (1.07-2.09) |

Encoding with Balanced compression, relative to the current encoder:

| Data | current | delta bits | delta varint | DoD bits | DoD varint | DoD zero runs | min-delta bits | median varint | current + DoD | current + base delta |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| fixed interval, ms | 1.00 (1.00-1.00) | 0.41 (0.26-0.53) | 0.44 (0.38-0.59) | 0.04 (0.03-0.06) | 0.20 (0.14-0.28) | 0.05 (0.04-0.06) | 0.03 (0.02-0.05) | 0.21 (0.15-0.26) | 0.82 (0.61-1.15) | 0.80 (0.62-1.07) |
| jitter 2 ms, ms | 1.00 (1.00-1.00) | 0.60 (0.44-0.97) | 0.55 (0.39-1.08) | 0.16 (0.10-0.24) | 0.30 (0.15-0.81) | 0.50 (0.32-0.91) | 0.15 (0.10-0.33) | 0.31 (0.20-0.75) | 0.83 (0.49-1.27) | 0.78 (0.60-1.11) |
| 1% gaps, ms | 1.00 (1.00-1.00) | 0.47 (0.23-0.78) | 0.40 (0.13-0.74) | 0.56 (0.29-1.41) | 0.14 (0.08-0.26) | 0.08 (0.04-0.15) | 0.39 (0.19-0.87) | 0.13 (0.07-0.23) | 0.91 (0.67-1.43) | 0.91 (0.59-1.38) |
| shuffled, ms | 1.00 (1.00-1.00) | 0.61 (0.34-0.97) | 0.60 (0.36-0.94) | 0.69 (0.49-0.89) | 0.63 (0.37-0.87) | 0.71 (0.42-1.13) | 0.65 (0.43-1.47) | 0.61 (0.35-1.44) | 1.42 (0.83-3.84) | 1.28 (0.85-1.65) |
| fixed interval, ns | 1.00 (1.00-1.00) | 0.35 (0.24-0.53) | 0.20 (0.13-0.34) | 0.04 (0.03-0.07) | 0.09 (0.06-0.14) | 0.04 (0.03-0.06) | 0.02 (0.02-0.03) | 0.08 (0.06-0.13) | 1.02 (0.61-1.56) | 0.96 (0.67-1.52) |
| jitter 2 ms, ns | 1.00 (1.00-1.00) | 0.53 (0.41-0.90) | 0.50 (0.38-0.96) | 0.38 (0.23-0.80) | 0.40 (0.28-0.80) | 0.48 (0.33-1.41) | 0.20 (0.11-0.37) | 0.38 (0.27-0.84) | 1.18 (0.93-2.04) | 0.89 (0.73-1.37) |

Decoding without decompression, relative to the codec that the current encoder picks:

| Data | current | delta bits | delta varint | DoD bits | DoD varint | DoD zero runs | min-delta bits | median varint | current + DoD | current + base delta |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| fixed interval, ms | 1.00 (1.00-1.00) | 1.04 (0.39-2.59) | 0.31 (0.20-0.84) | 0.17 (0.13-0.48) | 0.39 (0.29-0.99) | 0.16 (0.13-0.49) | 0.09 (0.08-0.29) | 0.31 (0.24-0.90) | 0.15 (0.08-0.45) | 0.09 (0.07-0.26) |
| jitter 2 ms, ms | 1.00 (1.00-1.00) | 0.98 (0.40-1.73) | 0.26 (0.11-0.74) | 0.71 (0.42-2.65) | 0.40 (0.18-1.31) | 0.58 (0.30-2.76) | 0.65 (0.37-1.96) | 0.28 (0.15-1.35) | 0.71 (0.42-2.32) | 0.64 (0.34-1.38) |
| 1% gaps, ms | 1.00 (1.00-1.00) | 1.02 (0.58-1.73) | 0.20 (0.09-0.46) | 1.11 (0.51-4.30) | 0.32 (0.13-0.74) | 0.16 (0.08-0.51) | 1.02 (0.56-2.66) | 0.24 (0.09-0.33) | 0.15 (0.08-0.42) | 0.25 (0.10-0.51) |
| shuffled, ms | 1.00 (1.00-1.00) | 1.08 (0.50-2.61) | 0.24 (0.16-0.72) | 1.17 (0.50-2.17) | 0.38 (0.25-1.40) | 0.43 (0.28-1.76) | 1.07 (0.31-1.97) | 0.31 (0.16-1.39) | 1.03 (0.43-3.16) | 1.01 (0.56-1.65) |
| fixed interval, ns | 1.00 (1.00-1.00) | 1.00 (0.56-1.52) | 0.18 (0.12-0.37) | 0.09 (0.05-0.13) | 0.22 (0.18-0.72) | 0.09 (0.06-0.15) | 0.05 (0.04-0.09) | 0.16 (0.13-0.30) | 0.09 (0.04-0.12) | 0.05 (0.04-0.09) |
| jitter 2 ms, ns | 1.00 (1.00-1.00) | 1.21 (0.89-3.70) | 0.19 (0.15-0.65) | 0.81 (0.61-2.73) | 0.42 (0.36-1.49) | 0.68 (0.36-1.97) | 0.75 (0.24-2.71) | 0.57 (0.40-2.06) | 0.86 (0.57-2.88) | 0.76 (0.35-1.88) |

The time-range scan is `ts BETWEEN lo AND hi` over the middle half of the time range. It skips pages by minimum and maximum, checks the CRC32, decompresses, decodes and counts. SQL parsing and other columns are not part of it. Relative to delta and bit-packing:

| Data | current | delta bits | delta varint | DoD bits | DoD varint | DoD zero runs | min-delta bits | median varint | current + DoD | current + base delta |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| fixed interval, ms | 0.98 (0.45-1.52) | 1.00 (1.00-1.00) | 0.51 (0.39-0.93) | 0.16 (0.13-0.30) | 0.43 (0.37-0.88) | 0.16 (0.11-0.32) | 0.10 (0.08-0.18) | 0.37 (0.30-0.74) | 0.16 (0.09-0.25) | 0.10 (0.08-0.18) |
| jitter 2 ms, ms | 1.00 (0.57-2.16) | 1.00 (1.00-1.00) | 0.71 (0.40-1.52) | 0.59 (0.29-1.48) | 0.58 (0.27-1.08) | 0.93 (0.38-2.02) | 0.50 (0.23-1.06) | 0.56 (0.33-0.94) | 0.59 (0.27-1.18) | 0.59 (0.27-0.95) |
| 1% gaps, ms | 0.99 (0.47-2.35) | 1.00 (1.00-1.00) | 0.36 (0.13-0.66) | 1.01 (0.39-3.04) | 0.34 (0.13-0.86) | 0.19 (0.12-0.32) | 0.92 (0.35-2.19) | 0.33 (0.24-0.85) | 0.21 (0.13-0.58) | 0.31 (0.16-0.59) |
| shuffled, ms | 0.97 (0.69-2.45) | 1.00 (1.00-1.00) | 0.52 (0.40-0.78) | 1.08 (0.72-1.76) | 0.61 (0.40-1.56) | 0.70 (0.52-1.24) | 1.10 (0.65-2.04) | 0.61 (0.41-1.20) | 0.95 (0.58-1.77) | 0.94 (0.62-1.79) |
| fixed interval, ns | 1.01 (0.48-1.59) | 1.00 (1.00-1.00) | 0.37 (0.28-0.93) | 0.09 (0.05-0.21) | 0.25 (0.17-0.65) | 0.09 (0.05-0.17) | 0.06 (0.04-0.15) | 0.21 (0.13-0.52) | 0.09 (0.03-0.23) | 0.06 (0.03-0.15) |
| jitter 2 ms, ns | 1.02 (0.56-1.41) | 1.00 (1.00-1.00) | 0.48 (0.34-0.83) | 0.58 (0.33-1.08) | 0.50 (0.31-1.15) | 0.57 (0.37-1.89) | 0.24 (0.10-0.42) | 0.52 (0.30-0.85) | 0.52 (0.30-0.83) | 0.23 (0.08-0.37) |

Relative to delta and varint:

| Data | current | delta bits | delta varint | DoD bits | DoD varint | DoD zero runs | min-delta bits | median varint | current + DoD | current + base delta |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| fixed interval, ms | 1.72 (0.86-2.37) | 1.96 (1.07-2.56) | 1.00 (1.00-1.00) | 0.32 (0.19-0.42) | 0.90 (0.72-1.24) | 0.33 (0.19-0.45) | 0.20 (0.14-0.28) | 0.75 (0.52-1.15) | 0.28 (0.15-0.45) | 0.20 (0.14-0.27) |
| jitter 2 ms, ms | 1.63 (0.78-2.47) | 1.41 (0.66-2.50) | 1.00 (1.00-1.00) | 0.86 (0.32-2.20) | 0.90 (0.40-1.75) | 1.18 (0.69-2.59) | 0.79 (0.30-1.26) | 0.73 (0.40-1.30) | 0.86 (0.41-1.41) | 0.84 (0.35-1.29) |
| 1% gaps, ms | 2.77 (1.22-4.90) | 2.82 (1.52-7.68) | 1.00 (1.00-1.00) | 2.93 (1.41-7.92) | 1.03 (0.51-1.95) | 0.59 (0.26-0.77) | 2.64 (1.41-4.53) | 0.91 (0.58-2.17) | 0.59 (0.27-1.06) | 0.91 (0.38-1.58) |
| shuffled, ms | 1.78 (1.36-3.40) | 1.91 (1.29-2.50) | 1.00 (1.00-1.00) | 1.93 (1.19-3.01) | 1.11 (0.85-1.47) | 1.27 (1.01-1.84) | 2.04 (1.19-3.49) | 1.09 (0.75-2.26) | 1.76 (1.10-2.57) | 1.70 (1.08-3.05) |
| fixed interval, ns | 2.73 (1.16-3.80) | 2.74 (1.08-3.63) | 1.00 (1.00-1.00) | 0.25 (0.16-0.35) | 0.68 (0.57-0.94) | 0.25 (0.16-0.33) | 0.16 (0.10-0.23) | 0.56 (0.43-0.74) | 0.24 (0.10-0.31) | 0.16 (0.11-0.23) |
| jitter 2 ms, ns | 1.91 (0.99-2.76) | 2.06 (1.21-2.96) | 1.00 (1.00-1.00) | 1.12 (0.62-2.16) | 0.98 (0.70-1.90) | 1.09 (0.88-3.65) | 0.57 (0.18-0.78) | 1.04 (0.61-1.52) | 1.12 (0.47-1.50) | 0.50 (0.16-0.69) |

Speed does not argue against either new layout. Trying the three delta-of-delta layouts makes the integer encoder 1.2 to 1.7 times as slow at the median, and the smaller output saves part of that time in Brotli.

## Correctness

The tests run in debug and release. They cover empty, one-value and two-value sequences, negative epochs, duplicates, reversals, gaps, resets, alternating `i64` extremes, random values and every data set above. Each layout is tested alone, not only when it is the shortest.

- The validity byte and bitmap need no change. The test keeps the prefix that `encode_column` wrote, decodes the prototype stream behind it, and passes the values to the shipped `decode_column` and `decode_column_vector`.
- Every truncation of every stream returns `Error::Corruption`. So do an unknown tag, a bit width above 64, a zero run past the end, a zero change outside a run and a sum outside the `i64` range.
- Random byte damage never panics. It can decode to wrong values, as with the shipped codecs. The CRC32 of the chunk catches that before the decoder runs.

`encode_i64_stream` also encodes rowids, scaled decimals, text dictionary codes and text lengths. They all decode through `decode_i64_stream`, so a new integer tag would appear in those streams too and needs one decoder.

## What to do instead

1. Choose among the shipped codecs by stored size. It needs no format change. In the file table it saves 21% for repeated ticks, 23% for late rows and 5 to 17% for 2 ms jitter. It has to compress more candidates. From the medians above, two more delta candidates add 0.6 to 1.2 times the current encoding time.
2. Then add the base-delta layouts. On top of step 1, they cut the file by a further 18 to 22% for 2 ms jitter.

Step 2 needs file format version 6 with the magic `SQSHDB06` and two integer codec tags:

- Tag 7, minimum delta and bit-packing. First value as `zigzag`, smallest delta as `zigzag`, one width byte from 0 to 64, then `count - 1` offsets packed like codec 2.
- Tag 8, median delta and varint. First value as `zigzag`, base delta as `zigzag`, then `count - 1` distances as `zigzag`.

Both need at least two values, and the decoder must reject a sum outside the `i64` range. The rest of the procedure is in "Adding a codec or tag" in [FILE_FORMAT.md](../FILE_FORMAT.md). If step 2 ships without step 1, late rows get larger.

## Reproduce

```text
cargo test --release --test experiment_31_delta_of_delta -- --ignored --nocapture --test-threads=1
```
