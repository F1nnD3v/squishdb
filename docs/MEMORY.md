# Memory use of large operations

`memory_budget.py` measures the peak resident memory, time and temporary disk space of large operations, each in its own process. The target is 512 MiB per process. It needs Python 3.10 or newer and no packages.

```bash
cargo build --release
python3 benchmarks/memory_budget.py             # 0.05 GiB per table
python3 benchmarks/memory_budget.py --gib 10 --dir <folder>
```

The size is the CSV source of each of two tables. The narrow table has a timestamp, a key and a number per row. The wide table also has a text of 100 bytes to 64 KiB. A separate process writes the source in blocks, so it does not count. The script stops before it starts a table if the folder has less than 3 times the source size free, which is 30 GiB for `--gib 10`. It deletes its files at the end.

Run it on an idle machine. The run at 10 GiB took 35 minutes, and the folder held at most 2.0 times the source size, during `VACUUM` of the wide table. `VACUUM` can need more disk space if its sort takes an extra merge pass.

`VACUUM` and the queries run with `SET memory_limit = '256MB'`. Import and export run with the default settings, without a limit. The export must give back the bytes of the source, and `VACUUM` must not change the result of a query. For sources up to 100 MiB, each query also runs without a limit, and the script fails if a completed query returns other rows. It skips this for larger sources, because the queries without a limit would need many times the source size in memory.

## Results at 10 GiB

One run on December 24, 2026, of commit `b055f7f`, built with rustc 1.97.0. The machine is a cloud VM with Ubuntu 24.04, 4 logical cores of an Intel Xeon at 2.60 GHz and 15 GiB of RAM. SquishDB used 4 workers, and no other job ran. The narrow table has 400,200,000 rows and a database of 1,140 MiB. The wide table has 1,085,000 rows and a database of 351 MiB. "Limit" means that the query stopped with `Error::MemoryLimit`, at the given peak.

| Operation | Narrow, peak | Narrow, time | Wide, peak | Wide, time |
|---|---|---|---|---|
| CSV import | 37 MiB | 632 s | 222 MiB | 152 s |
| CSV export | 35 MiB | 89 s | 136 MiB | 43 s |
| `export-bin` | 36 MiB | 57 s | 136 MiB | 36 s |
| `VACUUM` with `CLUSTER BY` | 94 MiB | 637 s | 171 MiB | 118 s |
| `GROUP BY` with 1,000 groups | 20 MiB | 4.98 s | 22 MiB | 0.03 s |
| `GROUP BY` with one group per row | Limit at 78 MiB | 0.18 s | 180 MiB | 0.31 s |
| `COUNT(DISTINCT)` per group | Limit at 281 MiB | 0.15 s | 246 MiB | 0.76 s |
| Join with 1,000 rows | Limit at 283 MiB | 0.16 s | Limit at 264 MiB | 0.33 s |
| `ORDER BY` with `LIMIT 5` | Limit at 281 MiB | 0.17 s | Limit at 272 MiB | 0.30 s |
| 100 rows by `ts` range | 22 MiB | 0.03 s | 135 MiB | 0.13 s |
| `SELECT *` | Limit at 283 MiB | 0.13 s | Limit at 264 MiB | 0.32 s |
| `CREATE INDEX` | Limit at 165 MiB | 0.53 s | Limit at 117 MiB | 0.20 s |

No measured process went over 512 MiB. The highest peak was 283 MiB, in a query that the limit stopped.

14 of the 24 operations completed and meet the target. The other 10 miss it, because they did not complete with `memory_limit = '256MB'`:

- On the narrow table, `GROUP BY` with one group per row, `COUNT(DISTINCT)`, the join, `ORDER BY`, `SELECT *` and `CREATE INDEX`.
- On the wide table, the join, `ORDER BY`, `SELECT *` and `CREATE INDEX`.

`ORDER BY` and `CREATE INDEX` on the wide table completed at 1 GiB. These operations hold rows, groups or index entries in memory and do not spill to disk. [Working memory](GUIDE.md#working-memory) lists them, and the streaming calls to use instead of `SELECT *`.

`VACUUM` took 18.3 GiB of temporary disk space for the narrow table and 20.0 GiB for the wide table. The script saw no temporary files in the other operations. With the database, the folder held at most 20.3 GiB, 2.0 times the source size. The operations took 30 minutes, and the whole run took 35 minutes with the generation of the sources.

The exports gave back the bytes of both sources, and `VACUUM` did not change the result of the `GROUP BY` with 1,000 groups. No query ran without a limit at this size. The same commit and machine also passed the default run at 0.05 GiB, where every query it compared returned the same rows as without a limit.

On Linux, the peak of a process starts at the peak of the Python script that starts it, about 20 MiB in this run. Peaks near 20 MiB are therefore upper bounds. For sources up to 100 MiB the script also holds query results, so its small peaks on Linux can be far too high.

## Results at 0.05 and 1 GiB

Measured before the 10 GiB run, on Windows 11 with a Core Ultra 7 265K, 8 workers and other jobs running, one run each. The two 1 GiB tables ran at the same time. "Limit" means that the query stopped with `Error::MemoryLimit`.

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

## Report format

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

## CI check

`tests/memory_peak.rs` is the CI check. It counts heap bytes instead of resident memory, with a 4 MiB limit and one worker, and fails if an operation passes twice the limit. It leaves out the fixed 32 MiB table that Brotli allocates at each checkpoint.
