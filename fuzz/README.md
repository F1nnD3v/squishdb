# Coverage-guided fuzzing

This crate holds libFuzzer targets for `cargo fuzz`. It is a separate crate, so the library and `cargo test` do not depend on libFuzzer or a C++ toolchain.

```bash
rustup toolchain install nightly
cargo install cargo-fuzz
cargo +nightly fuzz run -O parse_sql -- -max_total_time=600
```

| Target | Input |
|---|---|
| `parse_sql` | SQL text, parser only |
| `execute_sql` | SQL text, run against a small database with indexes |
| `decode_column` | column codec bytes, after the page CRC check |
| `decode_blocks` | decompression plus hash and B-tree index blocks |
| `catalog` | catalog bytes, v4 and v5 readers |
| `open_file` | a whole `.sqdb` file, opened read-only and scanned |
| `sqlite_import` | a whole SQLite 3 file passed to `migrate_sqlite` |

`decode_column`, `decode_blocks` and `catalog` skip the CRC check on purpose. A crafted file can carry a valid CRC, so the decoders must reject bad bytes on their own.

`parse_sql` and `execute_sql` run on a 256 MiB stack. Deep nesting overflows the default stack, and `tests/sql_fuzz.rs` covers that case.

Seed corpora help the file targets. Copy a few small `.sqdb` files into `fuzz/corpus/open_file/` and SQLite files into `fuzz/corpus/sqlite_import/`. Crashes land in `fuzz/artifacts/<target>/`.

Use `-rss_limit_mb=2048 -malloc_limit_mb=1024` to report allocations driven by length fields in the input.
