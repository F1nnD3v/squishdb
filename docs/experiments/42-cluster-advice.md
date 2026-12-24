# CLUSTER BY advice from a sample

Issue #42. `squishdb analyze --advise` picks a `CLUSTER BY` key on one part of a sample and measures it on the rest. This page compares its predictions with real rewrites.

Decision: ship it as advice only. The plan never changes a database, and it recommends a key only if the low end of the predicted range is at least 2%. The estimate is weak for tables with thousands of interleaved keys. The last section has the numbers.

## Method

- **Sample.** The planner splits the live rows into 12 equal parts, 4 early, 4 middle and 4 recent. It takes one run of consecutive rows from each part, at a position that the seed sets. Buffered rows follow the page rows. The default limit is 24 pages of 16,384 rows.
- **Sets.** Each of 4 sets gets one early, one middle and one recent run. Set 1 picks the key. Sets 2 to 4 measure it, so the rows that chose a key do not grade it.
- **Search.** The planner sorts set 1 by up to 8 single columns, then extends the best 3 to pairs and the best pair to triples. It encodes every order with `encode_pax_page` at real page boundaries. Within 0.5% of the smallest result, the current key wins, then the shorter key, then the one with fewer distinct values.
- **Cost.** A layout costs its pages with headers and rowids, plus its catalog entries with zone maps and Bloom filters, plus its index blocks. All of them go through the encoders that `VACUUM` uses.
- **Baseline.** The planner encodes the same rows in their stored order and in the order of the current key. The smaller one is the baseline.
- **Range.** The range joins three parts. One is the 95% t interval over the 3 measuring sets. One is the change in saving when the 3 sets are sorted as one, extended to the table size. The last is 1 point for errors that the sets cannot show. It is not a guaranteed interval.

An earlier version took the baseline from the stored size of the sampled pages, in proportion to the sampled rows. Pages differ in size, so that baseline was noisy. The range of `device_id` on interleaved sensors was 9.7% to 97.2%, and only 117 of 191 measured savings were inside their range. Encoding the same rows in both orders fixed that.

## Results

`python benchmarks/cluster_advice.py` imports each dataset without a key, plans with 5 seeds, and applies every key in each plan to its own copy of the file with `ALTER TABLE` and `VACUUM`. Measured on 2026-12-24 on a busy Windows 11 desktop, so the planning times are high and vary. The byte counts do not depend on load. The script also checks that the same seed gives the same plan and that the source file keeps its SHA-256.

The first four datasets come from `bench_v2.py` and `compare_sqlite.py`. Predictions are for seed 0.

| Data | Rows | Decision | Best key | Predicted (range) | Measured | Decisions with 5 seeds | Planning |
|---|---|---|---|---|---|---|---|
| Interleaved sensors | 150,000 | recommend | `firmware, device_id` | 52.3% (2.2% to 100.0%) | 54.5% | 2 recommend `firmware, device_id`, 1 recommend `battery_mv, device_id`, 2 recommend `device_id` | 1836 ms (1650 to 1990) |
| Same, two indexes | 150,000 | saving_uncertain | `firmware, device_id` | 26.9% (-4.0% to 60.2%) | 25.9% | 1 saving_uncertain `firmware, device_id`, 1 recommend `battery_mv, device_id`, 2 recommend `firmware, device_id`, 1 recommend `device_id` | 2803 ms (2494 to 3202) |
| JSON logs | 80,000 | recommend | `endpoint, http_status` | 4.1% (2.3% to 6.4%) | 5.3% | 5 recommend `endpoint, http_status` | 2539 ms (2392 to 2727) |
| Orders | 100,000 | saving_too_small | `created_ts` | -0.0% (-1.0% to 1.0%) | -0.0% | 5 saving_too_small `created_ts` | 2956 ms (2253 to 3129) |
| Already sorted sensors | 150,000 | saving_too_small | `device` | 0.0% (-1.0% to 1.0%) | 0.0% | 5 saving_too_small `device` | 588 ms (584 to 689) |
| Random identifiers | 100,000 | saving_too_small | `owner` | -0.7% (-2.5% to 1.4%) | -0.4% | 5 saving_too_small `owner` | 1195 ms (940 to 1281) |
| Skewed sensors | 150,000 | recommend | `device` | 26.7% (17.6% to 35.8%) | 26.0% | 5 recommend `device` | 782 ms (672 to 1059) |
| Changing distribution | 250,000 | saving_uncertain | `volts, device` | 21.3% (-12.1% to 66.5%) | 32.6% | 4 saving_uncertain `volts, device`, 1 saving_too_small `device` | 1114 ms (923 to 1194) |
| 2,000 interleaved sensors | 1,000,000 | saving_uncertain | `volts` | 6.5% (-12.8% to 20.2%) | 30.5% | 3 saving_uncertain `volts`, 2 saving_too_small `ts` | 1857 ms (1697 to 2073) |

Over all seeds, 127 predictions concern an order that changes the file by 0.1% or more. The measured saving is inside the range for 121 of them. Many of these orders are near copies of each other, such as `device` and `device, ts`, so they are not 127 independent checks.

Every estimate with seed 0. The error is predicted minus measured saving, in points.

| Data | Order | Predicted bytes | Real file bytes | Predicted saving (range) | Measured saving | Error | In range |
|---|---|---|---|---|---|---|---|
| Interleaved sensors | rowid order | 1,026,413 | 998,103 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| Interleaved sensors | `firmware, device_id` | 489,869 | 453,963 | 52.3% (2.2% to 100.0%) | 54.5% | -2.2 | yes |
| Interleaved sensors | `firmware, device_id, ts_sec` | 489,861 | 453,964 | 52.3% (2.2% to 100.0%) | 54.5% | -2.2 | yes |
| Interleaved sensors | `firmware, device_id, battery_mv` | 489,864 | 453,963 | 52.3% (2.2% to 100.0%) | 54.5% | -2.2 | yes |
| Interleaved sensors | `ts_sec` | 1,026,408 | 998,106 | 0.0% (-1.0% to 1.0%) | 0.0% | +0.0 | yes |
| Interleaved sensors | `firmware, ts_sec` | 1,024,429 | 993,243 | 0.2% (-28.2% to 26.2%) | 0.5% | -0.3 | yes |
| Same, two indexes | rowid order | 1,794,374 | 1,751,903 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| Same, two indexes | `firmware, device_id` | 1,310,956 | 1,298,688 | 26.9% (-4.0% to 60.2%) | 25.9% | +1.0 | yes |
| Same, two indexes | `firmware, device_id, ts_sec` | 1,310,953 | 1,298,687 | 26.9% (-4.0% to 60.2%) | 25.9% | +1.0 | yes |
| Same, two indexes | `firmware, device_id, battery_mv` | 1,310,961 | 1,298,688 | 26.9% (-4.0% to 60.2%) | 25.9% | +1.0 | yes |
| Same, two indexes | `ts_sec` | 1,794,380 | 1,751,906 | -0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| Same, two indexes | `firmware, ts_sec` | 1,884,814 | 1,830,846 | -5.0% (-23.1% to 11.5%) | -4.5% | -0.6 | yes |
| JSON logs | rowid order | 1,079,115 | 1,087,528 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| JSON logs | `endpoint, http_status` | 1,035,345 | 1,030,029 | 4.1% (2.3% to 6.4%) | 5.3% | -1.2 | yes |
| JSON logs | `endpoint, http_status, ts_ms` | 1,035,346 | 1,030,031 | 4.1% (2.3% to 6.4%) | 5.3% | -1.2 | yes |
| JSON logs | `endpoint, http_status, payload_json` | 1,035,351 | 1,030,031 | 4.1% (2.3% to 6.4%) | 5.3% | -1.2 | yes |
| JSON logs | `ts_ms` | 1,079,111 | 1,087,529 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| JSON logs | `endpoint, ts_ms` | 1,055,247 | 1,050,374 | 2.2% (0.6% to 4.4%) | 3.4% | -1.2 | yes |
| Orders | rowid order | 1,201,068 | 1,211,967 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| Orders | `created_ts` | 1,201,072 | 1,211,971 | -0.0% (-1.0% to 1.0%) | -0.0% | +0.0 | yes |
| Orders | `status, created_ts` | 1,260,545 | 1,263,900 | -5.0% (-6.1% to -3.8%) | -4.3% | -0.7 | yes |
| Orders | `status` | 1,260,543 | 1,263,896 | -5.0% (-6.1% to -3.8%) | -4.3% | -0.7 | yes |
| Already sorted sensors | rowid order | 252,970 | 195,051 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| Already sorted sensors | `device` | 252,970 | 195,053 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| Already sorted sensors | `device, volts` | 252,977 | 195,057 | -0.0% (-1.1% to 1.0%) | -0.0% | +0.0 | yes |
| Already sorted sensors | `device, ts` | 252,964 | 195,057 | 0.0% (-1.0% to 1.0%) | -0.0% | +0.0 | yes |
| Already sorted sensors | `ts` | 252,967 | 195,054 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| Random identifiers | rowid order | 3,225,460 | 3,224,051 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| Random identifiers | `owner` | 3,246,763 | 3,236,082 | -0.7% (-2.5% to 1.4%) | -0.4% | -0.3 | yes |
| Random identifiers | `score` | 3,296,460 | 3,283,062 | -2.2% (-3.8% to -0.3%) | -1.8% | -0.4 | yes |
| Random identifiers | `token` | 3,385,001 | 3,383,463 | -5.0% (-7.0% to -3.2%) | -4.9% | -0.0 | yes |
| Skewed sensors | rowid order | 362,552 | 374,579 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| Skewed sensors | `device` | 265,625 | 277,226 | 26.7% (17.6% to 35.8%) | 26.0% | +0.7 | yes |
| Skewed sensors | `device, ts` | 265,619 | 277,231 | 26.7% (17.7% to 35.7%) | 26.0% | +0.8 | yes |
| Skewed sensors | `device, volts` | 265,626 | 277,229 | 26.7% (17.6% to 35.8%) | 26.0% | +0.7 | yes |
| Skewed sensors | `ts` | 362,549 | 374,582 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| Changing distribution | rowid order | 560,151 | 479,692 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| Changing distribution | `volts, device` | 440,946 | 323,312 | 21.3% (-12.1% to 66.5%) | 32.6% | -11.3 | yes |
| Changing distribution | `volts, device, ts` | 440,941 | 323,310 | 21.3% (-12.1% to 66.5%) | 32.6% | -11.3 | yes |
| Changing distribution | `volts, ts` | 462,408 | 347,644 | 17.4% (11.2% to 32.6%) | 27.5% | -10.1 | yes |
| Changing distribution | `ts` | 560,147 | 479,693 | 0.0% (-1.0% to 1.0%) | 0.0% | -0.0 | yes |
| 2,000 interleaved sensors | rowid order | 4,080,404 | 4,419,570 | 0.0% (-1.0% to 1.0%) | -0.0% | +0.0 | yes |
| 2,000 interleaved sensors | `volts` | 3,813,904 | 3,071,126 | 6.5% (-12.8% to 20.2%) | 30.5% | -24.0 | no |
| 2,000 interleaved sensors | `volts, ts` | 3,813,881 | 3,071,124 | 6.5% (-12.8% to 20.2%) | 30.5% | -24.0 | no |
| 2,000 interleaved sensors | `ts` | 4,080,404 | 4,419,571 | 0.0% (-1.0% to 1.0%) | -0.0% | +0.0 | yes |

## Poor predictions

- **2,000 interleaved sensors.** The plan predicts 6.5% and the rewrite saves 30.5%, 24 points more and outside the range. A page of the sorted table holds 33 sensors. A page of the 3 sorted measuring sets holds 111 and a page of one set 333, so the sample cannot show the whole gain. No seed gives a recommendation, so a user misses a real saving. With `--sample 64` the prediction is 26.5% (-9.3% to 66.4%), 4 of 5 seeds recommend `volts`, and planning takes a median of 6.9 s in place of 2.7 s.
- **Changing distribution.** The plan predicts 21.3% and the rewrite saves 32.6%. The table changes from 1 sensor to 300, and the early, middle and recent runs weigh those phases differently from the whole table. The range reaches from -12.1% to 66.5%, so there is no recommendation.
- **Wide ranges.** Three measuring sets give a t factor of 4.3. On interleaved sensors the range is 2.2% to 100.0% around a good estimate of 52.3%. With two indexes, seed 0 falls below the limit and gives no recommendation although the rewrite saves 25.9%.
- **Absolute bytes.** The byte columns scale the sample to all rows. On already sorted sensors they are 30% too high, although the savings are right. Use the savings to compare orders.

The planner prefers to miss a gain. No recommendation in this run, over all 9 datasets and 5 seeds, picked a key that made the file larger.

## Limits

- The planner ranks keys by bytes. It reports how many rows a predicate reads under each order, but does not use that to rank.
- Rowid order appears in the plan, but the planner never recommends it for a table that has a key, because SQL has no statement that removes a key. `Database::set_cluster_by` with an empty list does.
- A table needs at least 4 pages of rows, 65,536 with the default page size.
- Peak memory on the 1,000,000-row table was 144 MiB with the default sample and 324 MiB with `--sample 64`.
