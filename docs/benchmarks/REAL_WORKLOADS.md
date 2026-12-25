# Real workloads

`benchmarks/update_charts.py` writes this page from the raw reports in this directory. Do not edit it.
[BENCHMARKS.md](../BENCHMARKS.md#real-workloads) explains the runs. Times are medians on a warm connection, in milliseconds. The fastest engine of each query is bold. Parquet files have no engine of their own, so DuckDB queries them.

## flights

nycflights13 0.0.3, flights table. Real data. Every flight that left New York City in 2013. NA is NULL.

```bash
python3 benchmarks/real_world.py --preset flights
```

- Code: [7fe64178c407cb69d64fd7ecc77e325ac09e6a03](https://github.com/F1nnD3v/squishdb/tree/7fe64178c407cb69d64fd7ecc77e325ac09e6a03). Raw output: [real_flights_results.json](real_flights_results.json).
- Machine: AMD EPYC 9V45 96-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-25T01:56:11+00:00.
- Licence: CC0
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. time_hour is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://files.pythonhosted.org/packages/a1/6a/ce6fe2de399a54e1fc4c4b60c61987854974b936bab6d0f6444bc76939db/nycflights13-0.0.3.tar.gz, published 2020-03-05, downloaded 2026-12-25, 8,717,407 bytes, SHA-256 `d9ef2f5cf1bebca7e30b4daf69dcd7a8fd71f25b7196f5dc489879ad7e3e8a37`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 22,159,360 | 4.80x smaller | 0.63 s | 163 MiB |
| DuckDB | 8,925,184 | 1.93x smaller | 0.24 s | 149 MiB |
| Parquet (DuckDB) | 5,116,640 | 1.11x smaller | 0.09 s | n/a |
| SquishDB | 4,614,295 |  | 0.45 s | 66 MiB |

200 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 21.92 | **0.73** | 2.71 | 3.47 | 29 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 17.87 | **0.82** | 2.33 | 1.32 | 29 MiB |
| the same time range, BETWEEN | filter | 17.09 | **0.81** | 2.32 | 1.41 | 29 MiB |
| GROUP BY carrier | grouped aggregate | 74.81 | **1.09** | 3.21 | 2.37 | 29 MiB |
| GROUP BY tailnum | grouped aggregate | 130.61 | **1.92** | 4.40 | 20.80 | 31 MiB |
| 86400 s time buckets | time bucket | 71.44 | **2.59** | 6.06 | 6.39 | 29 MiB |
| text equality on dest | filter | 15.73 | **0.82** | 2.51 | 3.00 | 29 MiB |

## nyc-taxi

NYC TLC yellow taxi trip records, January 2024. Real data. Every row of the file, with the few trips whose timestamps lie outside the month.

```bash
python3 benchmarks/real_world.py --preset nyc-taxi
```

- Code: [7fe64178c407cb69d64fd7ecc77e325ac09e6a03](https://github.com/F1nnD3v/squishdb/tree/7fe64178c407cb69d64fd7ecc77e325ac09e6a03). Raw output: [real_nyc-taxi_results.json](real_nyc-taxi_results.json).
- Machine: AMD EPYC 9V45 96-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-25T01:56:14+00:00.
- Licence: NYC.gov terms of use, no separate data licence. The TLC does not guarantee accuracy or completeness.
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. tpep_pickup_datetime is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_2024-01.parquet, published 2024-03-21, downloaded 2026-12-25, 49,961,641 bytes, SHA-256 `c4d59da7bbc8abaeeeb1727947ee93d9891a71acb42854bd80db1571b2030510`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 258,113,536 | 7.64x smaller | 7.15 s | 207 MiB |
| DuckDB | 69,480,448 | 2.06x smaller | 0.88 s | 562 MiB |
| Parquet (DuckDB) | 37,818,623 | 1.12x smaller | 1.49 s | n/a |
| SquishDB | 33,767,085 |  | 2.83 s | 86 MiB |

20 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 199.59 | **3.14** | 8.83 | 23.59 | 30 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 176.35 | **1.22** | 15.87 | 5.63 | 30 MiB |
| the same time range, BETWEEN | filter | 173.18 | **1.22** | 15.68 | 5.72 | 30 MiB |
| GROUP BY payment_type | grouped aggregate | 602.98 | **4.18** | 15.00 | 15.25 | 29 MiB |
| GROUP BY PULocationID | grouped aggregate | 779.99 | **6.31** | 13.13 | 26.84 | 30 MiB |
| 3600 s time buckets | time bucket | 771.05 | **11.71** | 32.81 | 29.69 | 30 MiB |
| text equality on store_and_fwd_flag | filter | 123.23 | **2.87** | 6.07 | 18.39 | 29 MiB |

## gharchive

GitHub Archive, 2024-01-15 from 12:00 UTC. Real data. Every public event from the start of that hour. Hours loaded: 1.

```bash
python3 benchmarks/real_world.py --preset gharchive
```

- Code: [7fe64178c407cb69d64fd7ecc77e325ac09e6a03](https://github.com/F1nnD3v/squishdb/tree/7fe64178c407cb69d64fd7ecc77e325ac09e6a03). Raw output: [real_gharchive_results.json](real_gharchive_results.json).
- Machine: AMD EPYC 7763 64-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-25T01:56:40+00:00.
- Licence: No licence for the event data. GitHub's terms cover it. The CC BY 4.0 and MIT licences of GH Archive cover its website and code.
- Schema: created_at is the column ts, an INTEGER epoch in seconds. The table has 10 fields of the JSON events. It leaves out user names, commit messages and e-mail addresses. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://data.gharchive.org/2024-01-15-12.json.gz, published 2024-01-15, downloaded 2026-12-25, 123,277,778 bytes, SHA-256 `0212afd8187544d465fe87a51668c54a91a2a2b3ebe925635c0635daa58ba143`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 20,918,272 | 4.15x smaller | 0.59 s | 189 MiB |
| DuckDB | 7,876,608 | 1.56x smaller | 0.27 s | 137 MiB |
| Parquet (DuckDB) | 5,161,241 | 1.02x smaller | 0.31 s | n/a |
| SquishDB | 5,038,505 |  | 0.47 s | 60 MiB |

50 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| count events and actors | full scan | 98.39 | **4.77** | 11.04 | 90.00 | 166 MiB |
| sum of pushed commits | filter | 28.38 | **2.08** | 5.04 | 3.74 | 29 MiB |
| repository name search | filter | 35.92 | **10.40** | 38.54 | 90.13 | 62 MiB |
| events by type | grouped aggregate | 201.13 | **13.05** | 25.36 | 171.96 | 195 MiB |
| pull request and issue actions | grouped aggregate | 32.94 | **2.64** | 5.36 | 45.79 | 66 MiB |
| top repositories by events | grouped aggregate | 158.82 | **15.20** | 37.24 | 79.20 | 68 MiB |
| top repositories by stars | grouped aggregate | 22.36 | **6.56** | 15.37 | 18.87 | 35 MiB |
| events per minute | time bucket | 94.06 | **2.31** | 4.72 | 3.50 | 29 MiB |

## clickbench

ClickBench hits, athena_partitioned files. Real data. Files in order, 1 of 100, each with 1,000,000 consecutive rows and all 105 columns. File 0 covers about one day and 7 counters, so filters keep other shares than in the full table.

Derived from ClickBench and not a ClickBench result. It uses a part of the data, changed queries and a different procedure.

```bash
python3 benchmarks/real_world.py --preset clickbench
```

- Code: [7fe64178c407cb69d64fd7ecc77e325ac09e6a03](https://github.com/F1nnD3v/squishdb/tree/7fe64178c407cb69d64fd7ecc77e325ac09e6a03). Raw output: [real_clickbench_results.json](real_clickbench_results.json).
- Machine: Intel(R) Xeon(R) 6973P-C, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-25T01:56:24+00:00.
- Licence: CC BY-NC-SA 4.0 (the licence of the ClickBench repository)
- Schema: EventTime stays in seconds and EventDate in days. The BYTE_ARRAY columns are UTF-8 TEXT. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet, published 2022-07-03, downloaded 2026-12-25, 122,446,530 bytes, SHA-256 `fa134fe101e68324e0de851146fda69624f5cbb707d387141d1c2a88a219a16d`.
- Source: https://raw.githubusercontent.com/ClickHouse/ClickBench/b5b34de45f98d216153494eea07b1620b5c343c2/duckdb/queries.sql, published 2022-11-15, downloaded 2026-12-25, 8,272 bytes, SHA-256 `274ffe1c4f83baad2fc177bbb6773bbdab0db779faeb2970de8cc531292a5dc6`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 645,455,872 | 10.22x smaller | 13.70 s | 458 MiB |
| DuckDB | 153,890,816 | 2.44x smaller | 3.05 s | 1,399 MiB |
| Parquet (DuckDB) | 73,635,883 | 1.17x smaller | 3.87 s | n/a |
| SquishDB | 63,156,827 |  | 11.95 s | 308 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | full scan | 122.22 | 0.40 | 1.57 | **0.02** | 31 MiB |
| Q2 | filter | 226.77 | **0.73** | 3.22 | 314.43 | 294 MiB |
| Q3 | full scan | 229.32 | **1.34** | 5.21 | 1.91 | 31 MiB |
| Q4 | full scan | 166.81 | **1.51** | 4.61 | 3.28 | 31 MiB |
| Q5 | full scan | 224.41 | **3.98** | 8.28 | 976.65 | 3,384 MiB |
| Q6 | full scan | 366.24 | **2.46** | 7.98 | 814.56 | 3,383 MiB |
| Q7 | full scan | 192.21 | 0.58 | 1.90 | **0.56** | 31 MiB |
| Q8 | grouped aggregate | 203.82 | **1.05** | 3.16 | 314.43 | 295 MiB |
| Q9 | grouped aggregate | 356.72 | **5.50** | 11.54 | 1,086.37 | 3,392 MiB |
| Q10 | grouped aggregate | 478.56 | **9.81** | 18.63 | 1,284.17 | 3,392 MiB |
| Q11 | grouped aggregate | 210.09 | **2.49** | 5.97 | 335.17 | 305 MiB |
| Q12 | grouped aggregate | 214.09 | **2.82** | 6.80 | 341.40 | 307 MiB |
| Q13 | grouped aggregate | 239.78 | **3.40** | 8.59 | 451.45 | 598 MiB |
| Q14 | grouped aggregate | 245.00 | **4.78** | 10.99 | 475.69 | 544 MiB |
| Q15 | grouped aggregate | 251.47 | **4.52** | 11.21 | 497.43 | 533 MiB |
| Q16 | grouped aggregate | 285.10 | **4.76** | 8.94 | 1,118.90 | 3,412 MiB |
| Q17 | grouped aggregate | 435.87 | **8.97** | 16.61 | 1,361.98 | 3,425 MiB |
| Q18 | grouped aggregate | 359.39 | **8.96** | 16.79 | 91.07 | 88 MiB |
| Q19 | grouped aggregate | 536.44 | **20.24** | 33.30 | 2,832.14 | 3,584 MiB |
| Q20 | filter | 169.82 | **0.57** | 2.90 | 7.62 | 273 MiB |
| Q21 | filter | 213.05 | **45.83** | 115.87 | 558.64 | 253 MiB |
| Q22 | grouped aggregate | 212.90 | **37.42** | 50.33 | 787.93 | 254 MiB |
| Q23 | grouped aggregate | 187.93 | **103.64** | 210.63 | 734.13 | 268 MiB |
| Q24 | filter | 217.61 | **56.21** | 192.59 | 1,760.27 | 486 MiB |
| Q25 | filter | 213.69 | **2.44** | 9.16 | 444.52 | 530 MiB |
| Q26 | filter | 215.97 | **2.04** | 7.08 | 435.71 | 536 MiB |
| Q27 | filter | 212.97 | **2.62** | 9.90 | 446.68 | 564 MiB |
| Q30 | full scan | 1,536.23 | **6.66** | 9.18 | 12,917.28 | 3,379 MiB |
| Q31 | grouped aggregate | 241.50 | **4.81** | 12.84 | 499.16 | 543 MiB |
| Q32 | grouped aggregate | 252.22 | **5.55** | 17.36 | 603.31 | 550 MiB |
| Q33 | grouped aggregate | 679.65 | **36.20** | 66.95 | 2,021.59 | 770 MiB |
| Q34 | grouped aggregate | 636.09 | **29.17** | 88.78 | 255.36 | 272 MiB |
| Q35 | grouped aggregate | 836.47 | **32.85** | 88.30 | 2,567.10 | 3,716 MiB |
| Q36 | grouped aggregate | 455.71 | **5.52** | 9.85 | 77.90 | 85 MiB |
| Q37 | grouped aggregate | 401.66 | **18.00** | 70.09 | 2,211.27 | 3,217 MiB |
| Q38 | grouped aggregate | 326.34 | **4.93** | 52.95 | 1,589.65 | 3,080 MiB |
| Q39 | grouped aggregate | 211.80 | **9.34** | 38.20 | 510.63 | 1,796 MiB |
| Q40 | grouped aggregate | 781.69 | **42.12** | 165.26 | 3,649.59 | 3,559 MiB |
| Q41 | grouped aggregate | 231.20 | **3.30** | 14.06 | 655.03 | 1,880 MiB |
| Q42 | grouped aggregate | 240.04 | **3.04** | 12.30 | 14.98 | 39 MiB |
| Q43 | time bucket | 275.62 | **3.22** | 10.14 | 9.20 | 34 MiB |

SquishDB cannot run these queries, so no engine was timed on them:

| Query | Missing in SquishDB | Error |
|---|---|---|
| Q28 | no STRLEN function | `SQL error: Expected RParen, got LParen` |
| Q29 | no REGEXP_REPLACE function and no STRLEN function | `SQL error: Expected keyword 'FROM', got LParen` |

## tpch

TPC-H tables from the dbgen of DuckDB's tpch extension. Generated data. All eight tables at scale factor 0.1, with the fixed dbgen seed. No keys and no indexes.

Derived from TPC-H and not comparable to published TPC-H results. It runs 11 of the 22 queries, with fixed parameters, no refresh functions and no throughput test.

```bash
python3 benchmarks/real_world.py --preset tpch
```

- Code: [7fe64178c407cb69d64fd7ecc77e325ac09e6a03](https://github.com/F1nnD3v/squishdb/tree/7fe64178c407cb69d64fd7ecc77e325ac09e6a03). Raw output: [real_tpch_results.json](real_tpch_results.json).
- Machine: AMD EPYC 9V45 96-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-25T01:56:26+00:00.
- Licence: Generated on this machine. The extension has the MIT licence of DuckDB.
- Schema: Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 97,320,960 | 4.39x smaller | 2.30 s | 234 MiB |
| DuckDB | 28,848,128 | 1.30x smaller | 0.68 s | 238 MiB |
| Parquet (DuckDB) | 23,558,524 | 1.06x smaller | 1.04 s | n/a |
| SquishDB | 22,170,356 |  | 1.83 s | 102 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | grouped aggregate | 361.50 | **5.89** | 13.73 | 815.92 | 481 MiB |
| Q3 | join | 193.28 | **10.26** | 18.44 | 420.32 | 397 MiB |
| Q5 | join | 6,875.26 | **10.30** | 19.55 | 617.51 | 706 MiB |
| Q6 | filter | 38.16 | **2.06** | 7.09 | 92.87 | 79 MiB |
| Q10 | join | 83.05 | **8.72** | 20.68 | 514.35 | 227 MiB |
| Q12 | join | 87.96 | **4.83** | 11.95 | 258.25 | 207 MiB |
| Q13 | join | 378.99 | **17.76** | 29.33 | 422.25 | 279 MiB |
| Q14 | join | 43.73 | **3.67** | 9.98 | 242.05 | 113 MiB |
| Q16 | join | 29.33 | **6.53** | 8.47 | 76.10 | 91 MiB |
| Q18 | join | 288.68 | **8.36** | 18.42 | 629.86 | 578 MiB |
| Q19 | join | 62.93 | **4.70** | 10.70 | 312.17 | 122 MiB |

SquishDB cannot run these queries, so no engine was timed on them:

| Query | Missing in SquishDB | Error |
|---|---|---|
| Q2 | no scalar subqueries | `SQL error: Expected RParen, got Ident("MAX")` |
| Q4 | no EXISTS | `SQL error: Expected ';' or end of input after statement, got LParen` |
| Q7 | no EXTRACT or other date functions | `SQL error: Expected keyword 'FROM', got LParen` |
| Q8 | no EXTRACT or other date functions | `SQL error: Expected keyword 'FROM', got LParen` |
| Q9 | no EXTRACT or other date functions | `SQL error: Expected keyword 'FROM', got LParen` |
| Q11 | no scalar subqueries | `SQL error: Expected RParen, got Ident("MAX")` |
| Q15 | no scalar subqueries | `SQL error: Expected RParen, got Ident("MAX")` |
| Q17 | no scalar subqueries | `SQL error: Expected RParen, got Ident("MAX")` |
| Q20 | no scalar subqueries | `SQL error: Expected RParen, got Ident("MAX")` |
| Q21 | no EXISTS | `SQL error: Expected ';' or end of input after statement, got LParen` |
| Q22 | no scalar subqueries and no EXISTS | `SQL error: Expected RParen, got Ident("MAX")` |
