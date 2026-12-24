# FSST-style symbol compression for text (issue #32)

**Decision.** Ship it as text codec 3 in the next format version that adds a tag, limited to large high-cardinality pages. Do not raise the format version for this codec alone. Until then the current encoder stays, and this change adds no tag and no dependency.

With the default profile (`Balanced`), the codec makes the files of three real datasets 9.0% smaller in original order and 5.8% smaller in sorted order. Encoding a page takes 0.66 to 0.77 times the current CPU time, because Brotli gets less than half the input. Decoding takes 1.06 to 1.54 times the current CPU time. Text that repeats whole values, UUIDs and random strings gain nothing, so the encoder must keep the current codecs for them.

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
| Servicing log | 39,878 | Real. The unique lines of a Windows `CBS.log`, in time order |
| Source lines | About 22,600 | Real. Unique lines in `src/*.rs` of this repository at commit `da41718` |
| Generated URLs, log lines, categories, UUIDs, random strings | 65,536 each | Generated in the test from a fixed seed. There are 500 distinct categories |

The generated URLs and logs use small word lists, which favors any substring codec. The decision uses the first three rows. Those files stay on the machine that measured them, so only the generated datasets, and the source lines at the same commit, give the same numbers elsewhere. Set `EXP32_FILES` to a `;` separated list of text files to measure other data.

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
| Source lines | original | 291,606 | 281,925 (-3.3%) | 281,791 (-3.4%) |
| Source lines | sorted | 282,513 | 272,800 (-3.4%) | 272,884 (-3.4%) |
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
| Source lines | 25 KB | 200 KB | 200 KB | 1.6 KB |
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
| Crate URLs | 42 MB/s | 0.67x [0.64-0.71] | 289 MB/s | 1.06x [0.99-1.11] | 3.10 ms | 0.99x [0.88-1.05] | 0.60x [0.53-0.64] | 3.01 ms | 1.04x [0.99-1.07] |
| Package paths | 63 MB/s | 0.77x [0.72-0.82] | 408 MB/s | 1.11x [0.99-1.27] | 1.99 ms | 1.12x [1.03-1.18] | 0.58x [0.54-0.62] | 2.08 ms | 1.13x [1.04-1.24] |
| Servicing log | 83 MB/s | 0.66x [0.64-0.72] | 780 MB/s | 1.54x [1.42-1.63] | 4.62 ms | 1.47x [1.31-1.54] | 0.59x [0.51-0.63] | 4.59 ms | 1.50x [1.32-1.57] |
| Source lines | 57 MB/s | 0.95x [0.84-1.03] | 327 MB/s | 1.31x [1.16-1.46] | 2.44 ms | 1.32x [1.19-1.48] | 0.77x [0.68-0.91] | 2.75 ms | 1.27x [1.24-1.35] |
| Generated URLs | 42 MB/s | 0.45x [0.40-0.51] | 376 MB/s | 1.04x [0.90-1.13] | 4.34 ms | 1.04x [0.88-1.11] | 0.60x [0.50-0.74] | 4.53 ms | 1.03x [0.90-1.11] |
| Generated log lines | 45 MB/s | 0.44x [0.41-0.47] | 449 MB/s | 1.15x [1.07-1.26] | 5.45 ms | 1.06x [0.93-1.30] | 0.59x [0.48-0.68] | 5.64 ms | 1.10x [0.89-1.26] |
| Categories | 184 MB/s | 2.21x [2.04-2.30] | 1,759 MB/s | 3.44x [2.99-3.69] | 0.22 ms | 3.49x [3.08-3.63] | 2.21x [2.11-2.40] | 0.24 ms | 5.20x [4.85-5.96] |
| UUIDs | 39 MB/s | 0.44x [0.43-0.46] | 202 MB/s | 0.93x [0.87-0.95] | 3.12 ms | 0.91x [0.79-0.97] | 0.65x [0.56-0.67] | 3.44 ms | 0.86x [0.80-0.95] |
| Random strings | 63 MB/s | 1.10x [1.04-1.16] | 263 MB/s | 1.77x [1.70-1.83] | 2.62 ms | 1.70x [1.63-1.77] | 1.02x [0.96-1.08] | 2.78 ms | 1.69x [1.59-1.76] |

With `None`, FSST decoding of the three real datasets takes 3.71 to 5.02 times the current CPU time, since the current path only copies bytes.

Training takes 0.7 to 1.9 ms per page and at most 0.49 MB of heap. Most of that is the fixed match table. Peak heap for encoding the column, before compression, is 1.8 to 2.5 times the current peak because the prototype copies the page text into one buffer.

SquishDB cannot run SQL on the prototype, because a query would need the new tag. For scale, a cold `=` query over the 65,536 generated URLs takes 23 ms of elapsed time with the current codec [18 to 26 ms], and `LIKE '%garden-lamp%'` takes 75 ms [70 to 93 ms], both on one worker.

## A stronger Brotli setting

A higher Brotli quality needs no format change. This table shows the text chunk bytes of one page and the encode CPU time, both relative to the current codec with quality 4:

| Data | Current, q5 | Current, q6 | Current, q9 | FSST, q4 | FSST, q5 | FSST, q6 |
|---|---|---|---|---|---|---|
| Crate URLs | -7.6%, 1.41x | -10.5%, 1.62x | -15.0%, 3.50x | -11.9%, 0.87x | -16.3%, 1.23x | -17.7%, 1.28x |
| Package paths | -5.4%, 1.23x | -6.0%, 1.38x | -7.7%, 2.68x | -4.6%, 0.89x | -10.1%, 1.07x | -10.3%, 1.22x |
| Servicing log | -6.4%, 1.30x | -6.7%, 1.43x | -7.4%, 2.05x | -3.3%, 0.45x | -6.3%, 0.63x | -6.9%, 0.71x |

Quality 5 alone gets much of the size gain today, at 1.23 to 1.41 times the encode time. FSST with quality 5 saves another 9.4% on URLs and 5.0% on paths, and nothing on the first page of the log. That is why the codec does not justify a format version by itself.

## Format change it needs

This follows "Adding a codec or tag" in [FILE_FORMAT.md](../FILE_FORMAT.md).

1. A new format version, shared with any other codec that ships in the same release.
2. Text and blob codec tag 3, if that number is still free, with byte lengths and without the prototype's layout byte: 8 symbol counts, symbol bytes, lengths as an integer stream, the code byte count as `uvarint`, and the codes.
3. Writer rule: consider tag 3 only where the encoder would write codec 2 and the page has at least 256 KiB of text in the column. Compress both and keep the smaller chunk. A dictionary page never changes. For `None`, the limit can be 8 KiB.
4. The decoder checks listed above, in `decode_bytes_stream` and `decode_column_vector`.

Compressing both variants costs the current encode time plus the FSST time, so about 1.66 to 1.77 times the current time on the real datasets with `Balanced`. A cheaper rule could compress a sample first. I did not measure one.

## Library choice

The prototype uses only `std` and is an independent implementation of the published algorithm (Boncz, Neumann and Leis, "FSST: Fast Random Access String Compression", PVLDB 13(11), 2020). I propose no third-party library. The authors' C++ code is MIT licensed, but it would add a C++ toolchain. The `fsst-rs` crate 0.7.0 is pure Rust under Apache-2.0. The prototype's codec is about 500 lines, so a dependency is not needed.

## Reproduce

```sh
cargo test --release --test experiment_32_fsst_text
cargo test --release --test experiment_32_fsst_text -- --ignored --nocapture --test-threads=1
```

The second command prints all tables, including the profiles left out here. It takes about two minutes with the three real files.

CPU time per thread is only available on Windows here. On other systems the test uses elapsed time.
