# Memory use of large operations

`memory_budget.py` measures the peak resident memory, time and temporary disk space of large operations, each in its own process. The target is 512 MiB per process. It needs Python 3.10 or newer and no packages.

```bash
cargo build --release
python3 benchmarks/memory_budget.py             # 0.05 GiB per table, about 40 seconds
python3 benchmarks/memory_budget.py --gib 10 --dir <folder>
```

The size is the CSV source of each of two tables. The narrow table has a timestamp, a key and a number per row. The wide table also has a text of 100 bytes to 64 KiB. A separate process writes the source in blocks, so it does not count. The script stops before it starts a table if the folder has less than 3 times the source size free, which is 30 GiB for `--gib 10`. It deletes its files at the end.

The 10 GiB run has not been measured. The 1 GiB run took 184 seconds and used up to 1.33 times the source size on disk, so expect 30 to 45 minutes and 14 to 25 GiB at 10 GiB. Run it on an idle machine.

`VACUUM` and the queries run with `SET memory_limit = '256MB'`. Import and export run with the default settings, without a limit. The export must give back the bytes of the source, and `VACUUM` must not change the result of a query. For sources up to 100 MiB, each query also runs without a limit, and the script fails if a completed query returns other rows. It skips this for larger sources, because the queries without a limit would need many times the source size in memory.

Results on Windows 11 with a Core Ultra 7 265K, 8 workers and other jobs running, one run each. "Limit" means that the query stopped with `Error::MemoryLimit`.

| Operation | Narrow, 0.05 GiB | Narrow, 1 GiB | Wide, 0.05 GiB | Wide, 1 GiB |
|---|---|---|---|---|
| Rows | 2,050,000 | 40,050,000 | 6,000 | 109,500 |
| CSV import | 26 MiB | 16 MiB | 187 MiB | 154 MiB |
| CSV export | 39 MiB | 43 MiB | 119 MiB | 135 MiB |
| `export-bin` | 38 MiB | 43 MiB | 119 MiB | 136 MiB |
| `VACUUM` with `CLUSTER BY` | 66 MiB | 81 MiB | 119 MiB | 144 MiB |
| `GROUP BY` with 1,000 groups | 11 MiB | 15 MiB | 6 MiB | 9 MiB |
| `GROUP BY` with one group per row | Limit | Limit | 7 MiB | 25 MiB |
| `COUNT(DISTINCT)` per group | Limit | Limit | 9 MiB | 42 MiB |
| Join with 1,000 rows | Limit | Limit | 120 MiB | Limit |
| `ORDER BY` with `LIMIT 5` | Limit | Limit | 9 MiB | 54 MiB |
| 100 rows by `ts` range | 10 MiB | 12 MiB | 119 MiB | 135 MiB |
| `SELECT *` | Limit | Limit | 119 MiB | Limit |
| `CREATE INDEX` | Limit | Limit | 9 MiB | 33 MiB |

Every completed operation with a limit, and every import and export, stayed below 512 MiB at both sizes. The stopped queries peaked at 295 MiB or less. Without a limit, the join, `ORDER BY` and `SELECT *` on the narrow table took 750, 781 and 639 MiB at 0.05 GiB, so they miss the target at any larger size.

The script writes `benchmarks/memory_results.json`, or the file given with `--out`. `run` describes the machine and the commit. Each entry of `tables` has the shape, row count, source and database size, worker count and a list of operations:

| Field | Meaning |
|---|---|
| `status` | `complete` or `memory_limit_error`, with the message in `error` |
| `peak_rss_bytes` | Peak resident memory of the process |
| `meets_target` | The operation completed and `peak_rss_bytes` is at most 512 MiB |
| `elapsed_s` | Process start to exit |
| `rows_processed` | Rows in the table. `null` if the limit stopped the operation |
| `extra_disk_bytes` | Growth of the folder during the operation, at its highest point |
| `temporary_disk_bytes` | The part of it that was gone at the end. The script checks every 50 ms |
| `same_as_no_limit` | The query returned the same rows as the run without a limit |

`tests/memory_peak.rs` is the CI check. It counts heap bytes instead of resident memory, with a 4 MiB limit and one worker, and fails if an operation passes twice the limit. It leaves out the fixed 32 MiB table that Brotli allocates at each checkpoint.
