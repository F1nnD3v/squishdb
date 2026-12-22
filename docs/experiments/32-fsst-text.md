# FSST-style symbol compression for text (issue #32)

**Decision.** Ship it as text codec 3 in the next format version that adds a tag, limited to large high-cardinality pages. Do not raise the format version for this codec alone. Until then the current encoder stays, and this change adds no tag and no dependency.

With the default profile (`Balanced`), the codec makes the files of three real datasets 9.0% smaller in original order and 5.8% smaller in sorted order. Encoding a page takes 0.65 to 0.78 times the current CPU time, because Brotli gets less than half the input. Decoding takes 1.14 to 1.27 times the current CPU time. Text that repeats whole values, UUIDs and random strings gain nothing, so the encoder must keep the current codecs for them.

The prototype, its tests and the measurements are in [tests/experiment_32_fsst_text.rs](../../tests/experiment_32_fsst_text.rs).

## Codec

A page gets a table of up to 255 symbols of 1 to 8 bytes. The encoder replaces each longest match with a one-byte code. Code 255 is an escape, and the byte after it is a literal.

- Training reads at most 16 KiB of the page, in 32 windows of 512 bytes at fixed relative positions, and makes five passes. It uses no random numbers and no hash map order, so equal input gives equal bytes.
- Symbols never cross a value end.
- The stream is 8 counts of symbols per length, the symbol bytes, the value lengths as an existing integer stream, the code byte count and the codes. Brotli or Deflate then compresses the chunk as usual.

I measured two kinds of lengths. Byte lengths count the bytes of each value, as codec 2 does. Code lengths count its codes, so an equality filter can compare codes without decoding. The prototype has one extra byte that selects the kind.

The table is small. These are the uncompressed parts of one page of 16,384 rows with byte lengths:

| Data | Text bytes | Symbols | Table bytes | Length bytes | Code bytes | Escaped literals |
|---|---:|---:|---:|---:|---:|---:|
| Crate URLs | 863,288 | 220 | 616 | 16,618 | 389,476 | 2,164 |
| Package paths | 788,914 | 216 | 783 | 14,339 | 335,811 | 1,283 |
| Servicing log | 3,409,965 | 198 | 739 | 16,610 | 1,224,903 | 11,376 |
| Generated URLs | 1,567,853 | 200 | 775 | 14,339 | 541,910 | 0 |
| UUIDs | 589,824 | 255 | 516 | 2 | 325,530 | 0 |

### Malformed input

The decoder returns `Error::Corruption` for a code without a symbol, an escape without a literal byte, more than 255 symbols, negative or overflowing lengths, lengths that do not match the decoded bytes, and trailing bytes. One code yields at most 8 bytes, and the decoder checks the lengths against that limit before it allocates the output. TEXT must be UTF-8 and every value must end at a code point boundary. BLOB keeps any bytes. The tests cover each case, every truncation of a page, and 40,000 damaged pages.

## Data

Each dataset has up to 65,536 rows, which is four default pages.

| Data | Rows | Source |
|---|---:|---|
| Crate URLs | 20,098 | Real. Unique URLs in the Markdown, TOML and JSON files at the top of each crate in a local Cargo registry, shuffled |
| Package paths | 65,536 | Real. The file lists of installed Python packages, package by package |
| Servicing log | 65,536 | Real. The first unique lines of a Windows `CBS.log`, in time order |
| Source lines | About 16,600 | Real. Unique lines in `src/*.rs` of this repository |
| Generated URLs, log lines, categories, UUIDs, random strings | 65,536 each | Generated in the test from a fixed seed. There are 500 distinct categories |

The generated URLs and logs use small word lists, which favors any substring codec. The decision uses the first three rows. Those files stay on the machine that measured them, so only the other datasets give the same numbers elsewhere. Set `EXP32_FILES` to a `;` separated list of text files to measure other data.

## Final file size

The baseline is the length of a vacuumed database with one `TEXT` column. For FSST, the test checks that each encoded page is byte for byte in that file. It then replaces the text chunk and recomputes the page header. The catalog keeps its old size, although a real one would differ by a few bytes. Bloom filters also keep their size. Their budget is 1/16 of the stored chunk, with a minimum of 256 bytes, so smaller chunks could also mean smaller filters.

Bytes with `Balanced`:

| Data | Order | Current file | Byte lengths | Code lengths |
|---|---|---:|---:|---:|
| Crate URLs | original | 267,336 | 237,779 (-11.1%) | 238,678 (-10.7%) |
| Crate URLs | sorted | 176,858 | 174,741 (-1.2%) | 178,296 (+0.8%) |
| Package paths | original | 414,180 | 397,567 (-4.0%) | 393,565 (-5.0%) |
| Package paths | sorted | 413,963 | 401,186 (-3.1%) | 397,683 (-3.9%) |
| Servicing log | original | 418,335 | 365,820 (-12.6%) | 377,846 (-9.7%) |
| Servicing log | sorted | 408,062 | 365,074 (-10.5%) | 376,237 (-7.8%) |
| Source lines | original | 194,834 | 185,141 (-5.0%) | 185,440 (-4.8%) |
| Source lines | sorted | 188,865 | 180,234 (-4.6%) | 180,403 (-4.5%) |
| Generated URLs | original | 1,532,253 | 1,311,620 (-14.4%) | 1,303,879 (-14.9%) |
| Generated URLs | sorted | 1,329,725 | 1,198,648 (-9.9%) | 1,190,373 (-10.5%) |
| Generated log lines | original | 1,658,614 | 1,545,149 (-6.8%) | 1,551,979 (-6.4%) |
| Generated log lines | sorted | 1,658,461 | 1,545,026 (-6.8%) | 1,551,991 (-6.4%) |
| Categories | original | 85,241 | 181,047 (+112.4%) | 176,179 (+106.7%) |
| Categories | sorted | 6,214 | 7,217 (+16.1%) | 7,404 (+19.2%) |
| UUIDs | original | 1,288,915 | 1,294,423 (+0.4%) | 1,314,312 (+2.0%) |
| UUIDs | sorted | 1,250,778 | 1,252,422 (+0.1%) | 1,271,177 (+1.6%) |
| Random strings | original | 2,046,653 | 2,063,019 (+0.8%) | 2,063,052 (+0.8%) |
| Random strings | sorted | 2,008,970 | 2,029,654 (+1.0%) | 2,029,709 (+1.0%) |

Byte lengths win on the sum of the three real files, 1,001,166 bytes against 1,010,089. The proposed codec uses them.

The same comparison for every profile, as the sum of the three real files with byte lengths:

| Profile | Original order | Sorted order | Worst real file |
|---|---:|---:|---|
| `Fast` | -10.3% | -8.1% | Crate URLs sorted, -4.8% |
| `Balanced` | -9.0% | -5.8% | Crate URLs sorted, -1.2% |
| `Max` | -2.4% | -0.4% | Servicing log sorted, +4.0% |
| `None` | -60.7% | -58.9% | Crate URLs sorted, -51.0% |

`Max` needs a comparison per page. If the writer keeps the smallest of the current chunk and the two FSST variants, `Max` saves 4.0% and 2.3%, and no file grows.

## Smallest page that pays off

The payload is the text bytes of one page. The test doubles the rows per page from 4 to 16,384 and compares stored chunk bytes for up to eight pages of each size. The table shows the first size from which every larger size is smaller with FSST.

| Data | `Fast` | `Balanced` | `Max` | `None` |
|---|---:|---:|---:|---:|
| Crate URLs | 27 KB | 54 KB | 108 KB | 0.8 KB |
| Package paths | 51 KB | 213 KB | 213 KB | 0.4 KB |
| Servicing log | 95 KB | 192 KB | never | 1.5 KB |
| Source lines | 24 KB | 99 KB | 197 KB | 1.5 KB |
| Generated URLs | 12 KB | 25 KB | 98 KB | 1.5 KB |
| Generated log lines | 37 KB | 149 KB | 299 KB | 2.3 KB |
| UUIDs | 18 KB | never | 74 KB | 1.2 KB |
| Categories | never | never | never | never |
| Random strings | never | never | never | 5.0 KB |

With `Balanced`, pages of 256 rows were 4% to 13% larger on the three real datasets. A writer should not train below 256 KiB of text per page, except with `None`.

## Speed and memory

Times are thread CPU time for one page, measured in turn with the current codec over 21 rounds on a busy machine. Each ratio is the median FSST time divided by the current time, with the 10th to 90th percentile. A page scan checks the CRC, decompresses, decodes and tests each value, with no page skipped. All columns use `Balanced`.

| Data | Encode now | FSST encode | Decode now | FSST decode | Scan `=` now | FSST, byte lengths | FSST, comparing codes | Scan `LIKE '%x%'` now | FSST `LIKE` |
|---|---:|---|---:|---|---:|---|---|---:|---|
| Crate URLs | 64 MB/s | 0.69x [0.64-0.72] | 443 MB/s | 1.14x [1.07-1.19] | 1.96 ms | 1.13x [1.08-1.24] | 0.68x [0.63-0.74] | 2.13 ms | 1.11x [1.06-1.18] |
| Package paths | 89 MB/s | 0.78x [0.77-0.83] | 650 MB/s | 1.27x [1.21-1.34] | 1.26 ms | 1.24x [1.14-1.29] | 0.61x [0.55-0.66] | 1.97 ms | 1.22x [1.13-1.27] |
| Servicing log | 47 MB/s | 0.65x [0.60-0.74] | 498 MB/s | 1.26x [1.15-1.43] | 7.04 ms | 1.25x [1.08-1.32] | 0.48x [0.42-0.53] | 7.65 ms | 1.20x [1.11-1.32] |
| Source lines | 65 MB/s | 0.85x [0.83-0.89] | 312 MB/s | 1.26x [1.15-1.32] | 2.68 ms | 1.20x [1.06-1.25] | 0.72x [0.67-0.80] | 2.80 ms | 1.20x [1.14-1.28] |
| Generated URLs | 31 MB/s | 0.38x [0.32-0.41] | 287 MB/s | 0.93x [0.90-0.98] | 6.08 ms | 0.87x [0.82-0.93] | 0.52x [0.47-0.56] | 6.26 ms | 0.88x [0.85-0.95] |
| Generated log lines | 24 MB/s | 0.34x [0.30-0.36] | 298 MB/s | 0.99x [0.92-1.07] | 8.75 ms | 0.90x [0.84-0.97] | 0.49x [0.45-0.53] | 8.29 ms | 0.99x [0.89-1.06] |
| Categories | 213 MB/s | 2.31x [2.12-2.73] | 3,120 MB/s | 4.80x [3.27-5.22] | 0.23 ms | 3.37x [3.22-3.58] | 2.24x [2.12-2.32] | 0.26 ms | 5.15x [4.68-6.25] |
| UUIDs | 51 MB/s | 0.46x [0.39-0.48] | 265 MB/s | 0.98x [0.95-1.05] | 2.27 ms | 1.00x [0.95-1.04] | 0.70x [0.66-0.76] | 2.45 ms | 0.97x [0.91-1.05] |
| Random strings | 72 MB/s | 1.18x [1.12-1.23] | 299 MB/s | 1.87x [1.83-1.91] | 1.87 ms | 1.85x [1.79-1.94] | 1.11x [1.02-1.16] | 2.03 ms | 1.78x [1.74-1.86] |

With `None`, FSST decoding of the three real datasets takes 3.15 to 5.62 times the current CPU time, since the current path only copies bytes.

Training takes 0.8 to 1.9 ms per page and at most 0.49 MB of heap. Most of that is the fixed match table. Peak heap for encoding the column, before compression, is 1.8 to 2.5 times the current peak because the prototype copies the page text into one buffer.

SquishDB cannot run SQL on the prototype, because a query would need the new tag. For scale, a cold `=` query over the 65,536 generated URLs takes 60 ms of elapsed time with the current codec [23 to 102 ms], and `LIKE '%garden-lamp%'` takes 315 ms [107 to 370 ms], both on one worker.

## A stronger Brotli setting

A higher Brotli quality needs no format change. This table shows the text chunk bytes of one page and the encode CPU time, both relative to the current codec with quality 4:

| Data | Current, q5 | Current, q6 | Current, q9 | FSST, q4 | FSST, q5 | FSST, q6 |
|---|---|---|---|---|---|---|
| Crate URLs | -7.6%, 1.33x | -10.5%, 1.51x | -15.0%, 3.44x | -11.9%, 0.82x | -16.3%, 1.10x | -17.7%, 1.19x |
| Package paths | -5.4%, 1.16x | -6.0%, 1.34x | -7.7%, 2.73x | -4.6%, 0.88x | -10.1%, 0.99x | -10.3%, 1.20x |
| Servicing log | -6.4%, 1.19x | -6.7%, 1.34x | -7.4%, 1.68x | -3.3%, 0.43x | -6.3%, 0.57x | -6.9%, 0.65x |

Quality 5 alone gets much of the size gain today, at 1.16 to 1.33 times the encode time. FSST with quality 5 saves another 9.4% on URLs and 5.0% on paths, and nothing on the first page of the log. That is why the codec does not justify a format version by itself.

## Format change it needs

This follows "Adding a codec or tag" in [FILE_FORMAT.md](../FILE_FORMAT.md).

1. A new format version, shared with any other codec that ships in the same release.
2. Text and blob codec tag 3, if that number is still free, with byte lengths and without the prototype's layout byte: 8 symbol counts, symbol bytes, lengths as an integer stream, the code byte count as `uvarint`, and the codes.
3. Writer rule: consider tag 3 only where the encoder would write codec 2 and the page has at least 256 KiB of text in the column. Compress both and keep the smaller chunk. A dictionary page never changes. For `None`, the limit can be 8 KiB.
4. The decoder checks listed above, in `decode_bytes_stream` and `decode_column_vector`.

Compressing both variants costs the current encode time plus the FSST time, so about 1.65 to 1.78 times the current time on the real datasets with `Balanced`. A cheaper rule could compress a sample first. I did not measure one.

## Library choice

The prototype uses only `std` and is an independent implementation of the published algorithm (Boncz, Neumann and Leis, "FSST: Fast Random Access String Compression", PVLDB 13(11), 2020). I propose no third-party library. The authors' C++ code is MIT licensed, but it would add a C++ toolchain. The `fsst-rs` crate 0.7.0 is pure Rust under Apache-2.0. The prototype's codec is about 500 lines, so a dependency is not needed.

## Reproduce

```sh
cargo test --release --test experiment_32_fsst_text
cargo test --release --test experiment_32_fsst_text -- --ignored --nocapture --test-threads=1
```

The second command prints all tables, including the profiles left out here. It takes about five minutes with the three real files.

CPU time per thread is only available on Windows here. On other systems the test uses elapsed time.
