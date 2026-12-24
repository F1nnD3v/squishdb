# Coverage-guided fuzzing

This crate holds libFuzzer targets for `cargo fuzz`. It is a separate crate, so the library and `cargo test` do not depend on libFuzzer or a C++ toolchain.

```bash
rustup toolchain install nightly
cargo install cargo-fuzz
python3 fuzz/campaign.py run --seconds 60          # all seven targets
python3 fuzz/campaign.py run --seconds 3600 open_file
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

The target bodies are in `tests/fuzz_targets/mod.rs`. `tests/fuzz_regressions.rs` replays the seeds and the saved regression inputs through the same code on stable Rust, as part of `cargo test`.

## Campaigns

`.github/workflows/fuzz.yml` runs all seven targets for 30 minutes each on Monday and Thursday. Start it by hand from the Actions tab for a short run. It is separate from CI, so pull requests do not install nightly or wait for it.

`campaign.py` builds the targets with optimizations and overflow checks. `campaign.py run` prints a table with the elapsed time, execution count, stop reason and covered edges of each target. It writes the table, a JSON report with versions, seed and invocation, the logs, and the failing inputs to `fuzz/artifacts/campaign/`. The workflow uploads that directory for 30 days.

| Budget | Value |
|---|---|
| CPU | one process per target, two targets at a time |
| Memory | 2048 MiB resident per process, 1024 MiB per allocation |
| Time per input | 10 s |
| Time per target | `--seconds`, then up to 60 s to minimize a failure or 300 s to merge the corpus |
| Workflow | 330 minutes |

| Result | Meaning |
|---|---|
| `completed` | no failure within the time budget |
| `correctness` | a panic, a sanitizer report or another crash |
| `timeout` | one input ran longer than 10 s |
| `resource` | one input exceeded a memory limit |
| `infrastructure` | the target did not run, exited without a libFuzzer report or hit the wall-clock limit |

A target stops at its first failure. The exit status is 1 for a target failure and 2 for an infrastructure failure.

## Corpora

`fuzz/seeds/<target>/` holds the versioned seeds. `cargo test --test fuzz_regressions -- --ignored write_seeds` writes the codec, catalog and `.sqdb` seeds. `python3 fuzz/make_sqlite_seeds.py` writes the SQLite seeds. The SQL seeds are plain text.

New inputs go to `fuzz/corpus/<target>/`, which git ignores. The next run starts from them. After a run without a failure, the campaign merges that directory down to the inputs that add coverage. The workflow keeps it in the Actions cache between runs.

Do not seed a campaign with a real database. Mutated copies end up in the cache and in public artifacts.

## Replay, minimize and promote a failure

1. Download the `fuzz-campaign-*` artifact. `campaign/summary.md` names the input and the replay command. Files that start with `minimized-` are already minimized.
2. Replay it with libFuzzer, or on stable Rust without it.

   ```bash
   python3 fuzz/campaign.py replay parse_sql path/to/input
   SQUISHDB_FUZZ_INPUT=parse_sql:path/to/input cargo test --test fuzz_regressions -- --nocapture
   ```

3. Minimize it further if needed with `cargo +nightly fuzz tmin -O --debug-assertions parse_sql path/to/input`.
4. Copy it to `tests/fuzz_regressions/<target>/<what-failed>`. `cargo test --test fuzz_regressions` must fail.
5. Fix the bug. Add a named test with an assertion on the result when the input alone does not show what the correct behavior is.

`python3 fuzz/campaign.py self-test` checks this path. It feeds the `fixture` target inputs that panic, hang, allocate 2 GiB or exit, then checks the reported result, the saved input and its replay. `fixture` does not call SquishDB. The workflow runs the self-test before each campaign.

## Coverage limits

- `open_file` mutations rarely pass the superblock, catalog and page CRC checks, so most inputs stop at the superblock. `catalog`, `decode_column` and `decode_blocks` reach the decoders behind those checks.
- `open_file` and `sqlite_import` do not fuzz `-wal` files. `tests/file_corruption.rs` corrupts SquishDB WAL files.
- `execute_sql` opens a new database for each input, uses one worker and skips inputs that contain `BACKUP`. It finds panics, not wrong query results. `tests/sql_fuzz.rs` compares results.
- No target covers CSV, Arrow or Parquet import, JSON-RPC, the C ABI or concurrent connections.
- Inputs are at most 64 KiB.

## Campaign of 2026-12-24

This run used rustc 1.103.0-nightly, cargo-fuzz 0.13.2, seed 49 and a corpus from an earlier 20-minute round. It had overflow checks on and found no failure.

| Target | Result | Elapsed | Executions | Edges covered |
|---|---|---:|---:|---:|
| `execute_sql` | completed | 1201 s | 94,563 | 13,712 of 131,109 (10.5%) |
| `sqlite_import` | completed | 1201 s | 324,291 | 11,341 of 110,350 (10.3%) |
| `decode_blocks` | completed | 1201 s | 308,665 | 3,600 of 13,328 (27.0%) |
| `open_file` | completed | 1202 s | 2,037,665 | 3,542 of 130,540 (2.7%) |
| `parse_sql` | completed | 1202 s | 2,405,317 | 3,449 of 13,042 (26.4%) |
| `catalog` | completed | 1201 s | 7,162,497 | 1,173 of 3,376 (34.7%) |
| `decode_column` | completed | 1201 s | 8,098,679 | 909 of 2,937 (30.9%) |

The edge total counts all instrumented code linked into the target, including code that the target cannot call.
