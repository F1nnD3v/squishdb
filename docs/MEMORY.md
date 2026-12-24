# Memory use of large operations

`memory_budget.py` measures the peak resident memory, time and temporary disk space of large operations, each in its own process. The target is 512 MiB per process. It needs Python 3.10 or newer and no packages.

```bash
cargo build --release
python3 benchmarks/memory_budget.py             # 0.05 GiB per table
python3 benchmarks/memory_budget.py --gib 10 --dir <folder>
```

The size is the CSV source of each of two tables. The narrow table has a timestamp, a key and a number per row. The wide table also has a text of 100 bytes to 64 KiB. A separate process writes the source in blocks, so it does not count. The script stops before it starts a table if the folder has less than 3 times the source size free, which is 30 GiB for `--gib 10`. It deletes its files at the end.

The 10 GiB run has not been measured. At 1 GiB the operations of both tables took 218 seconds in total, and the folder held at most 1.9 times the source size, during `VACUUM` of the narrow table. At that rate 10 GiB needs about 19 GiB and 40 minutes. `VACUUM` can need more disk space if its sort takes an extra merge pass. Run it on an idle machine.

`VACUUM` and the queries run with `SET memory_limit = '256MB'`. Import and export run with the default settings, without a limit. The export must give back the bytes of the source, and `VACUUM` must not change the result of a query. For sources up to 100 MiB, each query also runs without a limit, and the script fails if a completed query returns other rows. It skips this for larger sources, because the queries without a limit would need many times the source size in memory.

Results on Windows 11 with a Core Ultra 7 265K, 8 workers and other jobs running, one run each. The two 1 GiB tables ran at the same time. "Limit" means that the query stopped with `Error::MemoryLimit`.

| Operation | Narrow, 0.05 GiB | Narrow, 1 GiB | Wide, 0.05 GiB | Wide, 1 GiB |
|---|---|---|---|---|
| Rows | 2,050,000 | 40,050,000 | 6,000 | 109,500 |
| CSV import | 26 MiB | 16 MiB | 186 MiB | 152 MiB |
| CSV export | 36 MiB | 44 MiB | 119 MiB | 135 MiB |
| `export-bin` | 36 MiB | 44 MiB | 119 MiB | 136 MiB |
| `VACUUM` with `CLUSTER BY` | 55 MiB | 65 MiB | 119 MiB | 141 MiB |
| `GROUP BY` with 1,000 groups | 11 MiB | 14 MiB | 6 MiB | 9 MiB |
| `GROUP BY` with one group per row | Limit | Limit | 7 MiB | 26 MiB |
| `COUNT(DISTINCT)` per group | Limit | Limit | 9 MiB | 41 MiB |
| Join with 1,000 rows | Limit | Limit | 120 MiB | Limit |
| `ORDER BY` with `LIMIT 5` | Limit | Limit | 9 MiB | 56 MiB |
| 100 rows by `ts` range | 10 MiB | 12 MiB | 119 MiB | 135 MiB |
| `SELECT *` | Limit | Limit | 119 MiB | Limit |
| `CREATE INDEX` | Limit | Limit | 9 MiB | 33 MiB |

Every completed operation with a limit, and every import and export, stayed below 512 MiB at both sizes. The stopped queries peaked at 285 MiB or less. Without a limit, the join, `ORDER BY` and `SELECT *` on the narrow table took 750, 776 and 642 MiB at 0.05 GiB, so they miss the target.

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
