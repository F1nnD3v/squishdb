# Gorilla-style XOR for REAL columns (#30)

Decision: defer. Keep the current encoder and assign no codec tag.

With the default `Balanced` profile, bit-packed XOR makes none of the 13 test columns smaller than the best codec that released readers already know. It also wins nothing with `Max`. With `Fast` it saves 7.1% on one column and 3.6% on another. It saves 10% to 91% on 9 of 13 columns only with `None`, where no secondary compression runs.

The measurement found a larger gain that needs no new tag. The encoder writes `ByteShuffle` for every column that is not constant or decimal, and never tries `Raw` on more than 3 values. After Brotli or Deflate, `Raw` is smaller on 4 of the 13 columns, by 20% to 65% with `Balanced`.

## Prototype

[tests/experiment_30_xor_floats.rs](../../tests/experiment_30_xor_floats.rs) has the encoder, the decoder, the tests and the measurement. The library does not contain any of it, so no database file can hold an XOR chunk.

The stream has the first value as 64 bits and then one record per non-NULL value. A 0 bit repeats the previous value. A 1 bit starts an XOR, followed by a 0 to reuse the previous bit window or a 1 to set a new one. A new window takes 5 bits for the leading zeros and 6 bits for the length. The encoder reuses a window if the XOR fits and the reused window takes no more bits than a new one. The "fresh" variant always sets a new window and drops the reuse bit.

"XOR shuffle" is a second variant. It stores the XORs in the byte lanes of the `ByteShuffle` codec, which leaves the packing to Brotli or Deflate.

Each page restarts with 64 bits for its first value and no window, 8 bytes per page. Padding is at most 7 bits per page. The sizes below include both.

## Method

Each column has 131,072 values in 8 pages of 16,384 rows, the default page size. All codecs get the same pages, and `compress_bytes` compresses each chunk with the profile that the database would use. All columns are synthetic. A fixed seed generates them:

- The sensor columns follow a sum of a slow and a fast wave around 21. The noisy ones add 0.02 of uniform noise. The held one reports a new value about once in 20 samples.
- The price columns follow a random walk in cents. "Split-adjusted" multiplies it by 0.9876543. "Running VWAP" is the volume-weighted average since the first row.
- The GPS track is a random walk with 7 decimal digits, one more than `ScaledDecimal` tries.

"File now" is the measured size of a vacuumed database with one REAL column. The measurement checks that this file holds exactly the current chunks. The other file columns subtract the measured chunk savings from that size. They can be off by a few bytes per page, because a shorter length can take one byte less in the page header.

`Raw allowed` keeps the smaller of `Raw` and the current choice for each page. The last two columns add one XOR variant to that and show the change against `Raw allowed`.

## Encoded size

Bits per value of the two bit-packed variants, before secondary compression. Reusing the window is smaller than a fresh window on every column except the constant one, where both are equal.

| Data | Mode | Control | Window | XOR | Total bits per value |
|---|---:|---:|---:|---:|---:|
| sensor, smooth f64 | reuse | 2.00 | 2.46 | 42.98 | 47.45 |
| sensor, smooth f64 | fresh | 1.00 | 11.00 | 39.18 | 51.18 |
| sensor, noisy f64 | reuse | 2.00 | 0.84 | 45.69 | 48.54 |
| sensor, noisy f64 | fresh | 1.00 | 11.00 | 42.14 | 54.14 |
| sensor, noisy f32 widened | reuse | 2.00 | 0.83 | 16.70 | 19.53 |
| sensor, noisy f32 widened | fresh | 1.00 | 11.00 | 13.15 | 25.15 |
| sensor, 12-bit ADC in volts | reuse | 1.77 | 0.08 | 38.11 | 39.97 |
| sensor, 12-bit ADC in volts | fresh | 1.00 | 8.51 | 33.85 | 43.37 |
| sensor, held f64 | reuse | 1.05 | 0.12 | 2.36 | 3.54 |
| sensor, held f64 | fresh | 1.00 | 0.55 | 2.18 | 3.74 |
| price, cents | reuse | 1.92 | 0.05 | 41.00 | 42.97 |
| price, cents | fresh | 1.00 | 10.09 | 34.96 | 46.05 |
| price, split-adjusted | reuse | 1.92 | 0.12 | 39.98 | 42.02 |
| price, split-adjusted | fresh | 1.00 | 10.09 | 34.86 | 45.95 |
| price, running VWAP | reuse | 2.00 | 0.36 | 34.59 | 36.95 |
| price, running VWAP | fresh | 1.00 | 11.00 | 32.06 | 44.07 |
| decimal, 3 digits | reuse | 2.00 | 0.63 | 55.50 | 58.13 |
| decimal, 3 digits | fresh | 1.00 | 11.00 | 52.73 | 64.74 |
| decimal, 7-digit GPS track | reuse | 1.99 | 0.34 | 34.15 | 36.49 |
| decimal, 7-digit GPS track | fresh | 1.00 | 10.94 | 31.93 | 43.87 |
| constant | reuse | 1.00 | 0.00 | 0.00 | 1.00 |
| constant | fresh | 1.00 | 0.00 | 0.00 | 1.00 |
| random, 0 to 1 | reuse | 2.00 | 0.63 | 54.96 | 57.59 |
| random, 0 to 1 | fresh | 1.00 | 11.00 | 51.84 | 63.84 |
| random, 64-bit patterns | reuse | 2.00 | 0.07 | 63.96 | 66.04 |
| random, 64-bit patterns | fresh | 1.00 | 11.00 | 61.99 | 73.99 |

## Stored size, `None`

No secondary compression runs, so these are also the encoded sizes for every profile. Bytes of all 8 chunks:

| Data | Current codec | Raw | Shuffle | Current | XOR reuse | XOR fresh | XOR shuffle |
|---|---:|---:|---:|---:|---:|---:|---:|
| sensor, smooth f64 | shuffle | 1048592 | 1048592 | 1048592 | 777409 | 838617 | 1048592 |
| sensor, noisy f64 | shuffle | 1048592 | 1048592 | 1048592 | 795216 | 887118 | 1048592 |
| sensor, noisy f32 widened | shuffle | 1048592 | 1048592 | 1048592 | 319980 | 412152 | 1048592 |
| sensor, 12-bit ADC in volts | shuffle | 1048592 | 1048592 | 1048592 | 654888 | 710568 | 1048592 |
| sensor, held f64 | shuffle | 1048592 | 1048592 | 1048592 | 58014 | 61229 | 1048592 |
| price, cents | decimal | 1048592 | 1048592 | 65600 | 704039 | 754546 | 1048592 |
| price, split-adjusted | shuffle | 1048592 | 1048592 | 1048592 | 688511 | 752804 | 1048592 |
| price, running VWAP | shuffle | 1048592 | 1048592 | 1048592 | 605449 | 721977 | 1048592 |
| decimal, 3 digits | decimal | 1048592 | 1048592 | 327733 | 952446 | 1060686 | 1048592 |
| decimal, 7-digit GPS track | shuffle | 1048592 | 1048592 | 1048592 | 597900 | 718771 | 1048592 |
| constant | constant | 1048592 | 1048592 | 80 | 16464 | 16464 | 1048592 |
| random, 0 to 1 | shuffle | 1048592 | 1048592 | 1048592 | 943593 | 1045964 | 1048592 |
| random, 64-bit patterns | shuffle | 1048592 | 1048592 | 1048592 | 1082026 | 1212297 | 1048592 |

Database file in bytes:

| Data | File now | Raw allowed, vs now | and XOR, vs raw allowed | and XOR shuffle, vs raw allowed |
|---|---:|---:|---:|---:|
| sensor, smooth f64 | 1083077 | 1083077 (0%) | 811894 (-25.0%) | 1083077 (0%) |
| sensor, noisy f64 | 1083077 | 1083077 (0%) | 829701 (-23.4%) | 1083077 (0%) |
| sensor, noisy f32 widened | 1083077 | 1083077 (0%) | 354465 (-67.3%) | 1083077 (0%) |
| sensor, 12-bit ADC in volts | 1083077 | 1083077 (0%) | 689373 (-36.4%) | 1083077 (0%) |
| sensor, held f64 | 1083077 | 1083077 (0%) | 92499 (-91.5%) | 1083077 (0%) |
| price, cents | 100052 | 100052 (0%) | 100052 (0%) | 100052 (0%) |
| price, split-adjusted | 1083077 | 1083077 (0%) | 722996 (-33.2%) | 1083077 (0%) |
| price, running VWAP | 1083077 | 1083077 (0%) | 639934 (-40.9%) | 1083077 (0%) |
| decimal, 3 digits | 362218 | 362218 (0%) | 362218 (0%) | 362218 (0%) |
| decimal, 7-digit GPS track | 1083077 | 1083077 (0%) | 632385 (-41.6%) | 1083077 (0%) |
| constant | 34514 | 34514 (0%) | 34514 (0%) | 34514 (0%) |
| random, 0 to 1 | 1083077 | 1083077 (0%) | 978078 (-9.7%) | 1083077 (0%) |
| random, 64-bit patterns | 1082933 | 1082933 (0%) | 1082933 (0%) | 1082933 (0%) |

## Stored size, `Fast`

Bytes of all 8 chunks:

| Data | Current codec | Raw | Shuffle | Current | XOR reuse | XOR fresh | XOR shuffle |
|---|---:|---:|---:|---:|---:|---:|---:|
| sensor, smooth f64 | shuffle | 841461 | 708625 | 708625 | 777409 | 834171 | 677099 |
| sensor, noisy f64 | shuffle | 887303 | 783407 | 783407 | 795216 | 884003 | 762210 |
| sensor, noisy f32 widened | shuffle | 412020 | 344197 | 344197 | 319749 | 400320 | 316782 |
| sensor, 12-bit ADC in volts | shuffle | 154424 | 361971 | 361971 | 237439 | 244296 | 252381 |
| sensor, held f64 | shuffle | 53242 | 90367 | 90367 | 51235 | 55292 | 101201 |
| price, cents | decimal | 187955 | 418079 | 60815 | 263102 | 288685 | 531786 |
| price, split-adjusted | shuffle | 203455 | 619785 | 619785 | 595004 | 630064 | 611449 |
| price, running VWAP | shuffle | 635044 | 534216 | 534216 | 594226 | 674687 | 519031 |
| decimal, 3 digits | decimal | 489970 | 841383 | 327733 | 793488 | 911027 | 897874 |
| decimal, 7-digit GPS track | shuffle | 494774 | 549397 | 549397 | 597541 | 689119 | 545104 |
| constant | constant | 1736 | 1240 | 80 | 216 | 208 | 1328 |
| random, 0 to 1 | shuffle | 989840 | 893916 | 893916 | 943593 | 1044942 | 902725 |
| random, 64-bit patterns | shuffle | 1048592 | 1048592 | 1048592 | 1082026 | 1204748 | 1048592 |

Database file in bytes:

| Data | File now | Raw allowed, vs now | and XOR, vs raw allowed | and XOR shuffle, vs raw allowed |
|---|---:|---:|---:|---:|
| sensor, smooth f64 | 710452 | 710452 (0%) | 710452 (0%) | 678926 (-4.4%) |
| sensor, noisy f64 | 785230 | 785230 (0%) | 785230 (0%) | 764033 (-2.7%) |
| sensor, noisy f32 widened | 345972 | 345972 (0%) | 321524 (-7.1%) | 318557 (-7.9%) |
| sensor, 12-bit ADC in volts | 363736 | 156189 (-57.1%) | 156189 (0%) | 156189 (0%) |
| sensor, held f64 | 92182 | 55057 (-40.3%) | 53050 (-3.6%) | 55057 (0%) |
| price, cents | 62572 | 62572 (0%) | 62572 (0%) | 62572 (0%) |
| price, split-adjusted | 621600 | 205270 (-67.0%) | 205270 (0%) | 205270 (0%) |
| price, running VWAP | 536037 | 536037 (0%) | 536037 (0%) | 520852 (-2.8%) |
| decimal, 3 digits | 329530 | 329530 (0%) | 329530 (0%) | 329530 (0%) |
| decimal, 7-digit GPS track | 551201 | 496578 (-9.9%) | 496578 (0%) | 496578 (0%) |
| constant | 1713 | 1713 (0%) | 1713 (0%) | 1713 (0%) |
| random, 0 to 1 | 895725 | 895725 (0%) | 895725 (0%) | 895725 (0%) |
| random, 64-bit patterns | 1050258 | 1050258 (0%) | 1050258 (0%) | 1050258 (0%) |

## Stored size, `Balanced`

Bytes of all 8 chunks:

| Data | Current codec | Raw | Shuffle | Current | XOR reuse | XOR fresh | XOR shuffle |
|---|---:|---:|---:|---:|---:|---:|---:|
| sensor, smooth f64 | shuffle | 930145 | 705025 | 705025 | 777409 | 832823 | 680652 |
| sensor, noisy f64 | shuffle | 931446 | 785396 | 785396 | 795216 | 882594 | 743531 |
| sensor, noisy f32 widened | shuffle | 401642 | 312999 | 312999 | 319345 | 400487 | 271681 |
| sensor, 12-bit ADC in volts | shuffle | 156804 | 221185 | 221185 | 245075 | 251985 | 198134 |
| sensor, held f64 | shuffle | 49264 | 100724 | 100724 | 51155 | 55743 | 104483 |
| price, cents | decimal | 202169 | 411749 | 60740 | 277900 | 303897 | 509183 |
| price, split-adjusted | shuffle | 214514 | 610594 | 610594 | 617443 | 647730 | 571937 |
| price, running VWAP | shuffle | 634607 | 537603 | 537603 | 593414 | 687439 | 504006 |
| decimal, 3 digits | decimal | 465769 | 808983 | 327733 | 943738 | 1043313 | 889617 |
| decimal, 7-digit GPS track | shuffle | 434503 | 543533 | 543533 | 597900 | 694401 | 535903 |
| constant | constant | 184 | 272 | 80 | 176 | 176 | 352 |
| random, 0 to 1 | shuffle | 984070 | 881814 | 881814 | 943593 | 1045964 | 896942 |
| random, 64-bit patterns | shuffle | 1048592 | 1048592 | 1048592 | 1082026 | 1203073 | 1048592 |

Database file in bytes:

| Data | File now | Raw allowed, vs now | and XOR, vs raw allowed | and XOR shuffle, vs raw allowed |
|---|---:|---:|---:|---:|
| sensor, smooth f64 | 706812 | 706812 (0%) | 706812 (0%) | 682439 (-3.4%) |
| sensor, noisy f64 | 787213 | 787213 (0%) | 787213 (0%) | 745348 (-5.3%) |
| sensor, noisy f32 widened | 314713 | 314713 (0%) | 314713 (0%) | 273395 (-13.1%) |
| sensor, 12-bit ADC in volts | 222896 | 158515 (-28.9%) | 158515 (0%) | 158515 (0%) |
| sensor, held f64 | 102520 | 51060 (-50.2%) | 51060 (0%) | 51060 (0%) |
| price, cents | 62462 | 62462 (0%) | 62462 (0%) | 62462 (0%) |
| price, split-adjusted | 612402 | 216322 (-64.7%) | 216322 (0%) | 216322 (0%) |
| price, running VWAP | 539413 | 539413 (0%) | 539413 (0%) | 505816 (-6.2%) |
| decimal, 3 digits | 329477 | 329477 (0%) | 329477 (0%) | 329477 (0%) |
| decimal, 7-digit GPS track | 545267 | 436237 (-20.0%) | 436237 (0%) | 436237 (0%) |
| constant | 1680 | 1680 (0%) | 1680 (0%) | 1680 (0%) |
| random, 0 to 1 | 883557 | 883557 (0%) | 883557 (0%) | 883557 (0%) |
| random, 64-bit patterns | 1050214 | 1050214 (0%) | 1050214 (0%) | 1050214 (0%) |

## Stored size, `Max`

Bytes of all 8 chunks:

| Data | Current codec | Raw | Shuffle | Current | XOR reuse | XOR fresh | XOR shuffle |
|---|---:|---:|---:|---:|---:|---:|---:|
| sensor, smooth f64 | shuffle | 762942 | 696836 | 696836 | 777409 | 832867 | 674973 |
| sensor, noisy f64 | shuffle | 823351 | 785366 | 785366 | 795216 | 882599 | 745489 |
| sensor, noisy f32 widened | shuffle | 370688 | 316051 | 316051 | 319344 | 400484 | 276565 |
| sensor, 12-bit ADC in volts | shuffle | 146043 | 213887 | 213887 | 222862 | 228169 | 200163 |
| sensor, held f64 | shuffle | 48645 | 77277 | 77277 | 51342 | 55818 | 93383 |
| price, cents | decimal | 171814 | 404942 | 60740 | 250586 | 273821 | 508355 |
| price, split-adjusted | shuffle | 176945 | 642295 | 642295 | 596956 | 626691 | 570490 |
| price, running VWAP | shuffle | 543476 | 535792 | 535792 | 593432 | 687939 | 503289 |
| decimal, 3 digits | decimal | 449424 | 808945 | 327733 | 789673 | 909294 | 889543 |
| decimal, 7-digit GPS track | shuffle | 412285 | 548607 | 548607 | 597869 | 694663 | 533836 |
| constant | constant | 200 | 320 | 80 | 208 | 208 | 352 |
| random, 0 to 1 | shuffle | 984240 | 881839 | 881839 | 943593 | 1045102 | 896949 |
| random, 64-bit patterns | shuffle | 1048592 | 1048592 | 1048592 | 1082026 | 1203153 | 1048592 |

Database file in bytes:

| Data | File now | Raw allowed, vs now | and XOR, vs raw allowed | and XOR shuffle, vs raw allowed |
|---|---:|---:|---:|---:|
| sensor, smooth f64 | 698647 | 698647 (0%) | 698647 (0%) | 676784 (-3.1%) |
| sensor, noisy f64 | 787180 | 787180 (0%) | 787180 (0%) | 747303 (-5.1%) |
| sensor, noisy f32 widened | 317762 | 317762 (0%) | 317762 (0%) | 278276 (-12.4%) |
| sensor, 12-bit ADC in volts | 215597 | 147753 (-31.5%) | 147753 (0%) | 147753 (0%) |
| sensor, held f64 | 79074 | 50442 (-36.2%) | 50442 (0%) | 50442 (0%) |
| price, cents | 62462 | 62462 (0%) | 62462 (0%) | 62462 (0%) |
| price, split-adjusted | 644107 | 178757 (-72.2%) | 178757 (0%) | 178757 (0%) |
| price, running VWAP | 537606 | 537606 (0%) | 537606 (0%) | 505103 (-6.0%) |
| decimal, 3 digits | 329477 | 329477 (0%) | 329477 (0%) | 329477 (0%) |
| decimal, 7-digit GPS track | 550336 | 414014 (-24.8%) | 414014 (0%) | 414014 (0%) |
| constant | 1680 | 1680 (0%) | 1680 (0%) | 1680 (0%) |
| random, 0 to 1 | 883581 | 883581 (0%) | 883581 (0%) | 883581 (0%) |
| random, 64-bit patterns | 1050214 | 1050214 (0%) | 1050214 (0%) | 1050214 (0%) |

## Why XOR loses after secondary compression

A bit-packed stream has no byte alignment, so Brotli and Deflate find almost no repeats in it. On the GPS track, the XOR stream is 597,900 bytes before and after Brotli. The `Raw` bytes start at 1,048,592 and end at 434,503, because the same doubles come back within a page and Brotli finds them.

XOR shuffle keeps the bytes aligned. With `Balanced` it saves 3.4% to 13.1% on the three sensor columns and the VWAP column where `Raw` does not help. It also needs a new tag, and the gain is on synthetic data.

## Fallback

The prototype encodes the current chunk and the XOR chunk, compresses both and keeps XOR only if it is strictly smaller. Random 64-bit patterns grow to 66.04 bits per value with XOR, so every profile returns the current chunk byte for byte. Two runs on the same values return the same bytes. Uniform random values between 0 and 1 are not incompressible without secondary compression, because they share the sign and most exponent bits.

## Time

One page per step, seven steps interleaved in each of 25 rounds. A ratio is the median over the rounds, with the 10th and 90th percentile in parentheses. Other builds kept the CPU saturated, so the absolute times are too high and the spread is wide. Read them as rough factors. Encode time includes compression and decode time includes decompression, without the CRC32 check.

Without secondary compression, XOR decodes 2 to 9 times slower than the current codec on every column that the current encoder stores with `ByteShuffle`. With `Balanced` it is faster on some columns, because it gives Brotli fewer bytes to read. Trying a second codec and keeping the smaller chunk costs a second compression.

`None`:

| Data | Encode ms now | XOR / now | Now and XOR, smaller kept / now | Now and raw, smaller kept / now | Decode MB/s now | XOR MB/s | XOR time / now | Raw time / now |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| sensor, smooth f64 | 0.26 | 2.13 (1.38 to 3.63) | 3.03 (2.20 to 6.39) | 3.05 (1.53 to 25.64) | 3519 | 380 | 8.69 (4.31 to 16.43) | 0.40 (0.23 to 0.75) |
| sensor, noisy f64 | 0.27 | 1.41 (0.73 to 3.41) | 3.25 (1.58 to 7.53) | 2.29 (1.02 to 16.92) | 2481 | 365 | 6.79 (3.07 to 11.82) | 0.34 (0.18 to 0.54) |
| sensor, noisy f32 widened | 0.16 | 1.48 (0.94 to 2.39) | 3.82 (1.95 to 32.76) | 2.12 (1.40 to 3.40) | 2897 | 380 | 7.79 (4.56 to 12.49) | 0.33 (0.21 to 0.45) |
| sensor, 12-bit ADC in volts | 0.12 | 1.55 (1.00 to 1.92) | 3.19 (2.14 to 5.27) | 1.89 (1.30 to 2.49) | 3456 | 588 | 6.23 (3.23 to 7.83) | 0.39 (0.16 to 0.42) |
| sensor, held f64 | 0.14 | 0.38 (0.23 to 0.56) | 1.15 (0.45 to 2.24) | 2.23 (0.88 to 3.71) | 3232 | 1530 | 2.38 (1.54 to 2.84) | 0.38 (0.21 to 0.44) |
| price, cents | 0.99 | 0.26 (0.18 to 0.36) | 1.25 (0.96 to 1.81) | 1.18 (0.96 to 1.62) | 978 | 455 | 1.95 (1.11 to 2.98) | 0.11 (0.07 to 0.18) |
| price, split-adjusted | 0.19 | 1.62 (0.69 to 4.29) | 2.52 (1.33 to 4.36) | 1.11 (0.55 to 4.05) | 2959 | 290 | 7.93 (3.21 to 13.15) | 0.41 (0.10 to 0.91) |
| price, running VWAP | 0.12 | 1.85 (0.98 to 3.14) | 2.96 (1.40 to 4.26) | 1.61 (0.76 to 2.57) | 3452 | 460 | 7.33 (4.17 to 12.99) | 0.37 (0.24 to 0.64) |
| decimal, 3 digits | 1.44 | 0.17 (0.05 to 0.28) | 1.38 (0.24 to 4.85) | 1.19 (0.24 to 4.96) | 641 | 440 | 1.40 (1.08 to 2.17) | 0.07 (0.04 to 0.09) |
| decimal, 7-digit GPS track | 0.10 | 1.71 (0.06 to 2.83) | 2.87 (0.07 to 4.41) | 1.42 (0.06 to 2.10) | 3486 | 461 | 6.48 (3.66 to 9.14) | 0.38 (0.11 to 0.48) |
| constant | 0.03 | 0.97 (0.69 to 2.09) | 1.55 (0.78 to 2.07) | 2.21 (1.46 to 7.38) | 74898 | 1883 | 41.60 (4.63 to 59.68) | 7.82 (0.96 to 9.36) |
| random, 0 to 1 | 0.10 | 1.98 (1.40 to 3.13) | 2.84 (1.52 to 4.12) | 1.54 (0.81 to 3.62) | 3424 | 501 | 7.01 (5.84 to 7.96) | 0.40 (0.30 to 0.63) |
| random, 64-bit patterns | 0.11 | 1.96 (1.03 to 3.48) | 3.18 (1.86 to 4.18) | 1.52 (0.84 to 2.69) | 3569 | 520 | 6.63 (4.92 to 9.40) | 0.39 (0.24 to 0.67) |

`Fast`:

| Data | Encode ms now | XOR / now | Now and XOR, smaller kept / now | Now and raw, smaller kept / now | Decode MB/s now | XOR MB/s | XOR time / now | Raw time / now |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| sensor, smooth f64 | 2.73 | 1.12 (0.32 to 3.27) | 2.73 (1.11 to 5.03) | 3.19 (1.39 to 5.72) | 765 | 394 | 1.94 (0.80 to 3.15) | 2.95 (1.65 to 19.62) |
| sensor, noisy f64 | 3.66 | 1.18 (0.33 to 3.01) | 1.93 (1.21 to 4.00) | 2.79 (1.55 to 5.00) | 733 | 517 | 1.57 (0.76 to 5.65) | 2.80 (2.19 to 7.58) |
| sensor, noisy f32 widened | 1.63 | 0.67 (0.34 to 0.98) | 1.86 (0.97 to 2.91) | 3.41 (1.65 to 5.10) | 498 | 359 | 1.47 (1.05 to 1.90) | 1.40 (1.02 to 2.19) |
| sensor, 12-bit ADC in volts | 4.13 | 0.43 (0.21 to 1.79) | 1.45 (0.85 to 3.46) | 1.48 (0.92 to 3.19) | 261 | 213 | 1.14 (0.16 to 1.50) | 0.54 (0.06 to 0.81) |
| sensor, held f64 | 1.07 | 0.25 (0.05 to 0.50) | 1.27 (0.21 to 6.16) | 1.70 (0.33 to 7.87) | 557 | 875 | 0.60 (0.42 to 0.87) | 0.41 (0.28 to 1.00) |
| price, cents | 0.97 | 2.17 (0.75 to 3.91) | 3.36 (2.10 to 5.32) | 2.88 (0.95 to 4.62) | 850 | 261 | 3.37 (1.87 to 4.60) | 1.49 (0.74 to 2.09) |
| price, split-adjusted | 3.97 | 0.66 (0.34 to 2.64) | 1.98 (1.15 to 3.63) | 1.75 (0.83 to 2.78) | 329 | 223 | 1.46 (0.88 to 2.32) | 0.48 (0.35 to 0.71) |
| price, running VWAP | 2.27 | 1.07 (0.22 to 3.06) | 1.99 (0.80 to 4.19) | 2.84 (1.15 to 5.34) | 1094 | 270 | 4.17 (2.29 to 5.01) | 3.03 (1.35 to 3.84) |
| decimal, 3 digits | 2.08 | 2.07 (1.14 to 4.67) | 3.39 (1.95 to 4.96) | 3.31 (1.86 to 5.69) | 688 | 166 | 3.96 (2.59 to 12.33) | 1.76 (1.21 to 3.89) |
| decimal, 7-digit GPS track | 2.22 | 1.19 (0.34 to 3.88) | 2.36 (1.35 to 4.60) | 2.46 (1.48 to 4.94) | 999 | 292 | 3.75 (1.52 to 5.39) | 3.44 (1.35 to 5.59) |
| constant | 0.03 | 1.41 (1.04 to 2.30) | 1.81 (1.53 to 3.41) | 10.02 (6.45 to 64.20) | 61681 | 1606 | 38.54 (33.61 to 50.28) | 47.77 (42.74 to 64.51) |
| random, 0 to 1 | 4.17 | 0.97 (0.58 to 1.79) | 1.93 (1.20 to 3.25) | 2.22 (1.04 to 4.49) | 569 | 494 | 1.18 (0.67 to 1.55) | 1.94 (1.24 to 3.18) |
| random, 64-bit patterns | 5.25 | 1.14 (0.54 to 1.32) | 1.79 (1.21 to 2.65) | 1.79 (1.10 to 2.67) | 3618 | 516 | 6.47 (3.79 to 7.41) | 0.39 (0.22 to 0.48) |

`Balanced`:

| Data | Encode ms now | XOR / now | Now and XOR, smaller kept / now | Now and raw, smaller kept / now | Decode MB/s now | XOR MB/s | XOR time / now | Raw time / now |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| sensor, smooth f64 | 3.31 | 0.49 (0.14 to 2.28) | 1.32 (0.66 to 4.01) | 2.36 (1.05 to 4.06) | 325 | 415 | 0.80 (0.24 to 1.13) | 2.70 (0.66 to 8.30) |
| sensor, noisy f64 | 1.73 | 0.60 (0.12 to 0.89) | 1.44 (0.40 to 3.86) | 1.88 (1.05 to 6.34) | 394 | 519 | 0.76 (0.33 to 0.84) | 3.06 (2.03 to 8.36) |
| sensor, noisy f32 widened | 1.55 | 0.60 (0.10 to 2.99) | 1.64 (0.29 to 5.65) | 3.08 (1.17 to 7.81) | 349 | 305 | 1.02 (0.16 to 1.79) | 1.73 (0.20 to 3.03) |
| sensor, 12-bit ADC in volts | 7.66 | 0.35 (0.20 to 1.12) | 1.48 (0.98 to 3.58) | 1.32 (0.86 to 4.15) | 299 | 214 | 1.64 (1.08 to 1.96) | 0.77 (0.55 to 2.76) |
| sensor, held f64 | 1.38 | 0.29 (0.10 to 0.58) | 1.44 (0.73 to 2.20) | 1.44 (0.84 to 2.13) | 405 | 895 | 0.44 (0.28 to 0.61) | 0.53 (0.36 to 1.21) |
| price, cents | 0.97 | 2.24 (1.14 to 7.92) | 3.37 (1.66 to 5.40) | 3.85 (1.56 to 7.25) | 868 | 226 | 4.21 (2.26 to 7.85) | 2.12 (1.24 to 5.10) |
| price, split-adjusted | 7.72 | 0.84 (0.20 to 3.62) | 1.54 (0.82 to 4.80) | 1.40 (0.48 to 3.71) | 175 | 180 | 0.98 (0.10 to 10.44) | 0.39 (0.05 to 0.53) |
| price, running VWAP | 1.44 | 0.85 (0.19 to 3.34) | 2.06 (0.33 to 5.85) | 4.54 (0.99 to 8.46) | 407 | 214 | 2.11 (1.00 to 6.74) | 3.26 (1.52 to 9.31) |
| decimal, 3 digits | 1.35 | 1.76 (1.15 to 6.13) | 2.81 (1.97 to 7.42) | 4.12 (2.38 to 6.98) | 657 | 155 | 4.53 (3.39 to 24.81) | 3.04 (2.16 to 4.15) |
| decimal, 7-digit GPS track | 1.93 | 0.30 (0.07 to 3.12) | 1.24 (0.28 to 3.72) | 3.23 (1.09 to 5.46) | 297 | 494 | 0.63 (0.39 to 2.04) | 1.13 (0.74 to 1.54) |
| constant | 0.03 | 2.68 (1.56 to 13.15) | 2.24 (1.03 to 6.18) | 15.02 (9.98 to 140.57) | 58909 | 1355 | 39.71 (10.02 to 55.26) | 55.23 (11.80 to 80.01) |
| random, 0 to 1 | 1.81 | 0.48 (0.12 to 2.14) | 1.34 (0.34 to 4.77) | 1.75 (1.10 to 3.15) | 309 | 469 | 0.65 (0.11 to 0.82) | 2.04 (0.18 to 8.62) |
| random, 64-bit patterns | 0.69 | 0.96 (0.58 to 2.24) | 1.97 (1.63 to 8.19) | 1.90 (0.95 to 6.78) | 3742 | 502 | 7.26 (4.38 to 9.57) | 0.39 (0.24 to 0.54) |

`Max`:

| Data | Encode ms now | XOR / now | Now and XOR, smaller kept / now | Now and raw, smaller kept / now | Decode MB/s now | XOR MB/s | XOR time / now | Raw time / now |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| sensor, smooth f64 | 5.51 | 0.54 (0.27 to 1.18) | 1.64 (1.04 to 2.43) | 5.09 (2.53 to 7.35) | 354 | 405 | 0.90 (0.65 to 1.30) | 1.66 (1.27 to 2.91) |
| sensor, noisy f64 | 3.35 | 0.69 (0.32 to 2.23) | 1.86 (1.31 to 3.85) | 5.50 (3.18 to 10.30) | 344 | 485 | 0.67 (0.39 to 0.93) | 1.86 (0.87 to 3.06) |
| sensor, noisy f32 widened | 4.21 | 5.40 (3.70 to 10.36) | 7.35 (4.40 to 13.41) | 3.95 (2.23 to 7.51) | 357 | 266 | 1.35 (1.03 to 12.64) | 1.89 (1.40 to 15.07) |
| sensor, 12-bit ADC in volts | 10.50 | 1.06 (0.81 to 1.27) | 1.99 (1.58 to 2.78) | 2.27 (1.66 to 2.75) | 289 | 212 | 1.36 (0.16 to 4.19) | 0.72 (0.08 to 1.05) |
| sensor, held f64 | 8.66 | 2.60 (1.81 to 8.45) | 3.93 (2.50 to 10.29) | 1.81 (1.05 to 3.38) | 311 | 871 | 0.36 (0.23 to 0.52) | 0.42 (0.26 to 0.63) |
| price, cents | 10.96 | 0.90 (0.59 to 1.14) | 1.78 (1.31 to 2.23) | 2.01 (1.10 to 2.65) | 775 | 251 | 3.24 (2.40 to 8.00) | 1.70 (1.10 to 2.36) |
| price, split-adjusted | 12.39 | 0.87 (0.63 to 1.05) | 2.06 (1.26 to 2.78) | 1.50 (1.14 to 3.09) | 80 | 166 | 0.47 (0.10 to 2.01) | 0.16 (0.03 to 0.39) |
| price, running VWAP | 9.31 | 0.41 (0.22 to 0.96) | 1.59 (1.11 to 2.08) | 2.88 (2.07 to 3.49) | 131 | 213 | 0.59 (0.10 to 0.82) | 0.51 (0.08 to 5.40) |
| decimal, 3 digits | 15.46 | 0.58 (0.44 to 0.65) | 1.54 (1.34 to 1.94) | 1.42 (0.94 to 1.99) | 735 | 159 | 5.36 (3.76 to 15.52) | 3.46 (2.40 to 13.70) |
| decimal, 7-digit GPS track | 2.89 | 0.54 (0.44 to 0.60) | 1.53 (1.30 to 1.76) | 2.84 (2.42 to 3.12) | 271 | 542 | 0.47 (0.16 to 0.70) | 0.87 (0.69 to 1.15) |
| constant | 0.02 | 5.67 (4.37 to 6.23) | 5.85 (4.42 to 6.31) | 15.36 (13.36 to 20.11) | 74898 | 1518 | 47.11 (41.99 to 86.59) | 65.11 (57.69 to 84.06) |
| random, 0 to 1 | 2.56 | 0.72 (0.47 to 0.95) | 1.62 (1.10 to 2.08) | 1.94 (1.40 to 2.44) | 328 | 556 | 0.50 (0.21 to 0.67) | 1.95 (1.20 to 3.00) |
| random, 64-bit patterns | 2.03 | 1.27 (0.60 to 4.21) | 2.38 (1.51 to 4.11) | 2.43 (1.46 to 4.33) | 3766 | 580 | 6.47 (2.66 to 8.48) | 0.38 (0.30 to 0.63) |

## Compatibility

Shipping any XOR variant needs format version 6. [FILE_FORMAT.md](../FILE_FORMAT.md) lists the steps. Real codec tag 4 is the next free number, and this experiment does not reserve it. Released readers decode pages only when a query needs them, so without a new version they would open the file and fail in the middle of a query. A vacuumed or checkpointed file would no longer open in 0.5.0-alpha.3 or older.

A new tag would go into `decode_f64_stream`, which both `decode_column` and `decode_column_vector` call. The tests decode every prototype chunk to a `Raw` chunk and pass it through both functions, with and without NULLs. The decoder rejects windows wider than 64 bits, reuse before a first window, truncation, set padding bits, trailing bytes and counts that the stream cannot hold.

## Next steps

1. Let the encoder try `Raw` beside `ByteShuffle` and keep the smaller stored chunk. Released readers already decode tag 3, so this needs no new format version. It costs a second compression for columns that are neither constant nor decimal. Measure it on real data first, because the gain comes from values that repeat within a page.
2. Reopen XOR shuffle if real sensor or VWAP data shows the same gain after step 1, and another codec already justifies format version 6.

## Reproduce

```
cargo test --release --test experiment_30_xor_floats -- --ignored --nocapture --test-threads=1
```

The generator uses `sin` and `cos`, so byte counts can differ slightly on another platform.
