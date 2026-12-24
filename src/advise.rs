//! `CLUSTER BY` advice for `squishdb analyze --advise`.
//!
//! The planner reads a bounded sample of rows, sorts it by candidate keys and encodes it with
//! the encoder that `VACUUM` uses. One part of the sample picks the key. The other three parts
//! measure it, so the reported saving does not come from the rows that chose the key.

use std::collections::HashSet;
use std::fmt::{self, Write};
use std::time::Instant;

use crate::index::{
    encode_btree_block, encode_index_block, hash_value, splitmix64, BTreeBlockMeta, IndexBlockMeta,
    IndexEntry, IndexKind, INDEX_BLOCK_ENTRIES,
};
use crate::parallel::ParallelPool;
use crate::pax::{compress_bytes, encode_pax_page, CompressionProfile, PaxHeader};
use crate::rpc::json_escape;
use crate::sql::{page_might_match, parse_expr_str, validate_where_columns, EvalSchema, Expr};
use crate::storage::{Catalog, PageMeta, TableEntry, DATA_START_OFFSET};
use crate::types::{ColumnType, Error, Result, Row, TableSchema};
use crate::{sort_rows_by_cluster, Database};

/// Version of the plan's JSON layout. Raise it when a field is removed or changes its meaning.
pub const PLAN_VERSION: u32 = 1;
/// The planner recommends a key only if the low end of its saving reaches this fraction.
pub const MIN_SAVING: f64 = 0.02;

/// One set picks the key, the others measure it.
const SETS: usize = 4;
/// Early, middle and recent rows. Every set has one run of rows from each region.
const REGIONS: usize = 3;
pub(crate) const DEFAULT_SAMPLE_PAGES: usize = 24;
const MAX_COLUMNS: usize = 8;
/// A longer key must beat a shorter one by this fraction of the bytes.
const KEY_LENGTH_TOLERANCE: f64 = 0.005;
/// Two-sided 95% Student t value for the three measuring sets.
const T_95: f64 = 4.303;
/// Added to both sides of every range. The sets can agree with each other and still differ from
/// the whole table by about this much, see docs/experiments/42-cluster-advice.md.
const MODEL_ERROR: f64 = 0.01;

#[derive(Debug, Clone, Default)]
pub struct AdviseOptions {
    /// Limit for the sample, in pages of `DbOptions::page_rows` rows. 0 means 24, and the planner
    /// uses at least 4. A larger sample narrows the range on tables with many distinct keys.
    pub sample_pages: usize,
    /// Moves the sampled runs. The same seed on the same data gives the same plan.
    pub seed: u64,
    /// `WHERE` expressions for which the plan reports page pruning.
    pub predicates: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Recommend,
    NotEnoughRows,
    /// No column has more than one value.
    NoCandidate,
    CurrentKeyIsBest,
    SavingTooSmall,
    /// The estimate is large enough, but the low end of its range is not.
    SavingUncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutKind {
    /// The rows in the order in which the file stores them now.
    CurrentOrder,
    /// All live rows sorted by the key and written again, as `VACUUM` does.
    Rewrite,
}

/// Fractions of the baseline's bytes. Negative means larger than the baseline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Saving {
    pub estimate: f64,
    pub low: f64,
    pub high: f64,
}

/// Share of the sampled rows and pages that zone maps and Bloom filters cannot skip.
#[derive(Debug, Clone, PartialEq)]
pub struct PredicateReads {
    pub predicate: String,
    pub rows_fraction: f64,
    pub pages_fraction: f64,
}

/// Expected cost of one layout for the whole table.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutEstimate {
    pub kind: LayoutKind,
    /// Empty means rowid order.
    pub key: Vec<String>,
    /// Pages with their headers, columns and rowids.
    pub page_bytes: u64,
    /// The part of `page_bytes` that stores rowids.
    pub rowid_bytes: u64,
    /// Page locations, zone maps, Bloom filters and index block locations.
    pub catalog_bytes: u64,
    pub index_bytes: u64,
    /// `None` for the baseline.
    pub saving: Option<Saving>,
    pub reads: Vec<PredicateReads>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleRun {
    /// Position of the first row among the live rows, in storage order. Buffered rows come last.
    pub first_row: u64,
    pub rows: u64,
    /// True if the run helped to pick the key, false if it measured the result.
    pub selects_key: bool,
}

#[derive(Debug, Clone)]
pub struct ClusterPlan {
    /// Generation of the superblock that the planner read. With `wal_bytes` it identifies the
    /// source. If either differs, the table may have changed since.
    pub generation: u64,
    pub wal_bytes: u64,
    pub table: String,
    pub current_key: Vec<String>,
    pub decision: Decision,
    pub reason: String,
    /// Set only for `Decision::Recommend`.
    pub recommended_key: Option<Vec<String>>,
    /// Index into `layouts` of the cheaper one of the current order and a rewrite by the current
    /// key. Every saving is relative to it.
    pub baseline: Option<usize>,
    /// Index into `layouts` of the key that the selection rows picked.
    pub selected: Option<usize>,
    pub layouts: Vec<LayoutEstimate>,
    pub seed: u64,
    pub live_rows: u64,
    pub buffered_rows: u64,
    /// Bytes of the table's pages and index blocks in the file now, deleted rows included.
    pub stored_bytes: u64,
    pub sample: Vec<SampleRun>,
    /// Keys encoded on the selection rows.
    pub keys_tried: usize,
    /// Columns with more than one value that were not tried because of the column limit.
    pub columns_skipped: Vec<String>,
    pub page_rows: usize,
    pub compression: CompressionProfile,
    /// Size of the second file that `VACUUM` writes beside the database while it applies the
    /// selected key.
    pub vacuum_temp_bytes: Option<u64>,
    pub planning_ms: u64,
}

impl LayoutEstimate {
    pub fn total_bytes(&self) -> u64 {
        self.page_bytes + self.catalog_bytes + self.index_bytes
    }
}

impl ClusterPlan {
    /// Rows in the sample that picked the key (`true`) or measured the result (`false`).
    pub fn sampled_rows(&self, selects_key: bool) -> u64 {
        self.sample.iter().filter(|r| r.selects_key == selects_key).map(|r| r.rows).sum()
    }
}

/// Bytes of a layout for the rows it was measured on.
#[derive(Debug, Clone, Default)]
struct Cost {
    pages: f64,
    rowids: f64,
    catalog: f64,
    indexes: f64,
    /// Per predicate, the fraction of rows and of pages that a scan reads.
    reads: Vec<(f64, f64)>,
}

impl Cost {
    fn total(&self) -> f64 {
        self.pages + self.catalog + self.indexes
    }
}

/// What the planner needs to encode a layout. It holds no handle to the database file.
struct Encoder<'a> {
    schema: TableSchema,
    /// Definitions without entries.
    indexes: Vec<IndexEntry>,
    predicates: Vec<(String, Expr)>,
    page_rows: usize,
    profile: CompressionProfile,
    pool: &'a ParallelPool,
}

impl Encoder<'_> {
    fn names(&self, key: &[usize]) -> Vec<String> {
        key.iter().map(|&c| self.schema.columns[c].name.clone()).collect()
    }

    /// Sorts `rows` by `key` and encodes them as `VACUUM` would.
    fn rewrite(&self, key: &[usize], rows: &mut [Row], with_indexes: bool) -> Result<Cost> {
        let mut schema = self.schema.clone();
        schema.cluster_by = self.names(key);
        sort_rows_by_cluster(&schema, rows);
        self.encode(schema, rows, with_indexes)
    }

    fn encode(&self, schema: TableSchema, rows: &[Row], with_indexes: bool) -> Result<Cost> {
        let chunks: Vec<&[Row]> = rows.chunks(self.page_rows).collect();
        let encoded = self
            .pool
            .execute_indexed(&chunks, |i, chunk| encode_page(&schema, chunk, self.profile, i as u64 + 1));
        let mut pages = Vec::with_capacity(chunks.len());
        let mut rowids = 0;
        for page in encoded {
            let (meta, rowid_bytes) = page?;
            rowids += rowid_bytes;
            pages.push(meta);
        }
        let reads = self.reads(&pages);
        let by_page: Vec<(u64, &[Row])> =
            pages.iter().zip(&chunks).map(|(p, rows)| (p.page_id, *rows)).collect();
        let page_bytes: u64 = pages.iter().map(|p| p.stored_len as u64).sum();
        let (indexes, index_bytes) =
            if with_indexes { self.index_blocks(&by_page)? } else { (Vec::new(), 0) };
        Ok(Cost {
            pages: page_bytes as f64,
            rowids: rowids as f64,
            catalog: self.catalog_bytes(schema, pages, indexes)? as f64,
            indexes: index_bytes as f64,
            reads,
        })
    }

    fn reads(&self, pages: &[PageMeta]) -> Vec<(f64, f64)> {
        let all: u64 = pages.iter().map(|p| p.row_count as u64).sum();
        let kept = |expr: &Expr| {
            let (mut kept_rows, mut kept_pages) = (0u64, 0usize);
            for p in pages {
                let (zone_maps, blooms) = page_might_match(
                    expr,
                    &self.schema,
                    p.min_rowid,
                    p.max_rowid,
                    p.row_count,
                    &p.zone_maps,
                    &p.blooms,
                );
                if zone_maps && blooms {
                    kept_rows += p.row_count as u64;
                    kept_pages += 1;
                }
            }
            (kept_rows as f64 / all as f64, kept_pages as f64 / pages.len() as f64)
        };
        self.predicates.iter().map(|(_, expr)| kept(expr)).collect()
    }

    /// Encodes the blocks of every index over `pages`, given as page ids with their rows.
    fn index_blocks(&self, pages: &[(u64, &[Row])]) -> Result<(Vec<IndexEntry>, u64)> {
        let too_large = |_| Error::InvalidData("Index block exceeds 4 GiB".into());
        let mut built = Vec::with_capacity(self.indexes.len());
        let mut bytes = 0u64;
        for definition in &self.indexes {
            let mut ix = definition.clone();
            let columns: Option<Vec<usize>> =
                ix.columns.iter().map(|c| self.schema.col_index(c)).collect();
            let Some(columns) = columns else { continue };
            for (page_id, rows) in pages {
                let key = |r: &Row| columns.iter().map(|&c| r.values[c].clone()).collect();
                ix.index_page_tuples_unsorted(*page_id, rows.iter().map(key).collect());
            }
            ix.sort_pending();
            let mut offset = DATA_START_OFFSET;
            match ix.kind {
                IndexKind::Hash => {
                    let entries = std::mem::take(&mut ix.pending_entries);
                    let chunks: Vec<_> = entries.chunks(INDEX_BLOCK_ENTRIES).collect();
                    let encoded =
                        self.pool.execute_indexed(&chunks, |_, c| encode_index_block(c, self.profile));
                    for (chunk, block) in chunks.iter().zip(encoded) {
                        let (stored, raw_len, compression, crc32) = block?;
                        ix.blocks.push(IndexBlockMeta {
                            min_hash: chunk[0].0,
                            max_hash: chunk[chunk.len() - 1].0,
                            offset,
                            stored_len: u32::try_from(stored.len()).map_err(too_large)?,
                            raw_len,
                            compression,
                            crc32,
                            entry_count: chunk.len() as u32,
                        });
                        offset += stored.len() as u64;
                    }
                }
                IndexKind::BTree => {
                    let entries = std::mem::take(&mut ix.pending_btree);
                    let chunks: Vec<_> = entries.chunks(INDEX_BLOCK_ENTRIES).collect();
                    let encoded = self.pool.execute_indexed(&chunks, |_, c| {
                        encode_btree_block(c, columns.len(), self.profile)
                    });
                    for (chunk, block) in chunks.iter().zip(encoded) {
                        let (stored, raw_len, compression, crc32) = block?;
                        ix.btree_blocks.push(BTreeBlockMeta {
                            min_key: chunk[0].0.clone(),
                            max_key: chunk[chunk.len() - 1].0.clone(),
                            offset,
                            stored_len: u32::try_from(stored.len()).map_err(too_large)?,
                            raw_len,
                            compression,
                            crc32,
                            entry_count: chunk.len() as u32,
                        });
                        offset += stored.len() as u64;
                    }
                }
            }
            bytes += ix.total_disk_bytes();
            built.push(ix);
        }
        Ok((built, bytes))
    }

    /// Compressed catalog bytes that the pages and index blocks add to an empty table.
    fn catalog_bytes(
        &self,
        schema: TableSchema,
        pages: Vec<PageMeta>,
        indexes: Vec<IndexEntry>,
    ) -> Result<u64> {
        let pages = pages.into_iter().map(Into::into).collect();
        let indexes = indexes.into_iter().map(Into::into).collect();
        // `StorageFile::commit_catalog` makes the same substitution.
        let profile = match self.profile {
            CompressionProfile::Balanced => CompressionProfile::Max,
            other => other,
        };
        let size = |catalog: &Catalog| -> Result<u64> {
            Ok(compress_bytes(&catalog.serialize(), profile)?.1.len() as u64)
        };
        let mut catalog = Catalog { tables: vec![TableEntry { schema, pages }.into()], indexes };
        let full = size(&catalog)?;
        catalog.tables[0].pages.clear();
        for ix in &mut catalog.indexes {
            ix.blocks.clear();
            ix.btree_blocks.clear();
        }
        Ok(full.saturating_sub(size(&catalog)?))
    }
}

/// Encodes one page and returns its catalog entry and the stored size of its rowids.
fn encode_page(
    schema: &TableSchema,
    rows: &[Row],
    profile: CompressionProfile,
    page_id: u64,
) -> Result<(PageMeta, u64)> {
    let page = encode_pax_page(schema, rows, profile)?;
    let header = PaxHeader::parse_bytes(&page.stored_bytes[8..])?;
    let stored_len = page.stored_bytes.len() as u32;
    let meta = PageMeta {
        page_id,
        // Pages differ in size, but the average offset step is enough for the catalog estimate.
        offset: DATA_START_OFFSET + (page_id - 1) * stored_len as u64,
        stored_len,
        raw_pax_len: page.raw_pax_len,
        compression: page.compression,
        crc32: page.crc32,
        row_count: page.row_count,
        min_rowid: page.min_rowid,
        max_rowid: page.max_rowid,
        zone_maps: page.zone_maps,
        blooms: page.blooms,
        deleted_slots: Vec::new(),
    };
    Ok((meta, header.rowids_chunk.stored_len as u64))
}

/// Picks the sampled runs as `(set, first row, rows)`, in row order. Empty if the table cannot
/// fill one page per set.
pub(crate) fn sample_runs(
    live_rows: u64,
    page_rows: u64,
    sample_pages: usize,
    seed: u64,
) -> Vec<(usize, u64, u64)> {
    let sample_pages = if sample_pages == 0 { DEFAULT_SAMPLE_PAGES } else { sample_pages };
    let set_pages =
        (live_rows / page_rows.saturating_mul(SETS as u64)).min((sample_pages / SETS).max(1) as u64);
    let set_rows = set_pages * page_rows;
    if set_rows < REGIONS as u64 {
        return Vec::new();
    }
    let runs = (SETS * REGIONS) as u64;
    let random = |n: u64| splitmix64(splitmix64(seed) ^ n);
    let bound = |k: u64| (k as u128 * live_rows as u128 / runs as u128) as u64;
    (0..runs)
        .map(|k| {
            let (region, place) = (k / SETS as u64, k % SETS as u64);
            let set = (place + random(region) % SETS as u64) % SETS as u64;
            let (first, end) = (bound(k), bound(k + 1));
            let extra = u64::from(region < set_rows % REGIONS as u64);
            let rows = (set_rows / REGIONS as u64 + extra).min(end - first);
            let shift = random(REGIONS as u64 + k) % (end - first - rows + 1);
            (set as usize, first + shift, rows)
        })
        .collect()
}

/// Range of the saving over the whole table, from the savings of the single sets and of all
/// measuring sets together. It is a guide, not a guarantee.
///
/// The spread of the sets gives the 95% t interval. A sorted set of rows can also compress
/// differently from a sorted table, because a page then covers a wider key range. If the saving
/// moved when three sets were sorted as one, the range assumes that every further tripling up to
/// the table size moves it by the same amount.
fn saving_range(single: &[f64], together: f64, sampled_rows: f64, live_rows: f64) -> Saving {
    let n = single.len() as f64;
    let mean = single.iter().sum::<f64>() / n;
    let variance = single.iter().map(|s| (s - mean).powi(2)).sum::<f64>() / (n - 1.0);
    let half = T_95 * (variance / n).sqrt() + MODEL_ERROR;
    let triplings = (live_rows / sampled_rows).ln().max(0.0) / 3f64.ln();
    let drift = (together - mean) * triplings;
    Saving {
        estimate: together,
        low: together - half + drift.min(0.0),
        high: (together + half + drift.max(0.0)).min(1.0),
    }
}

/// Columns worth sorting by, fewest distinct values first, with their distinct counts, and the
/// ones over the limit.
fn candidate_columns(schema: &TableSchema, rows: &[Row]) -> (Vec<(usize, usize)>, Vec<usize>) {
    let mut columns: Vec<(usize, usize)> = (0..schema.columns.len())
        .filter(|&c| Some(c) != schema.integer_pk_col())
        .map(|c| {
            let distinct: HashSet<_> = rows.iter().map(|r| hash_value(&r.values[c])).collect();
            (distinct.len(), c)
        })
        .filter(|(distinct, _)| *distinct > 1)
        .collect();
    columns.sort_unstable();
    let mut skipped = Vec::new();
    // Timestamps have many distinct values, so the last two places go to integer columns.
    while columns.len() > MAX_COLUMNS {
        let integer = |&(_, c): &(usize, usize)| schema.columns[c].col_type == ColumnType::Integer;
        let tail = &columns[MAX_COLUMNS - 2..];
        let drop = tail.iter().rposition(|c| !integer(c)).unwrap_or(0);
        skipped.push(columns.remove(MAX_COLUMNS - 2 + drop).1);
    }
    skipped.sort_unstable();
    (columns.into_iter().map(|(distinct, c)| (c, distinct)).collect(), skipped)
}

/// The integer column that grows with the rowid, such as a timestamp. `rows` are in rowid order.
fn time_column(schema: &TableSchema, rows: &[Row], columns: &[(usize, usize)]) -> Option<usize> {
    let grows = |c: usize| {
        let steps = rows.windows(2).filter(|w| !w[1].values[c].sql_cmp(&w[0].values[c]).is_lt());
        steps.count() * 10 >= (rows.len() - 1) * 9
    };
    let times = columns
        .iter()
        .filter(|(c, _)| schema.columns[*c].col_type == ColumnType::Integer && grows(*c));
    times.max_by_key(|(c, distinct)| (*distinct, std::cmp::Reverse(*c))).map(|(c, _)| *c)
}

/// Tries keys on the selection rows.
struct Search<'e, 'p> {
    encoder: &'e Encoder<'p>,
    rows: &'e mut [Row],
    tried: Vec<(Vec<usize>, f64)>,
}

impl Search<'_, '_> {
    fn try_key(&mut self, key: Vec<usize>) -> Result<f64> {
        if let Some((_, bytes)) = self.tried.iter().find(|(k, _)| *k == key) {
            return Ok(*bytes);
        }
        let bytes = self.encoder.rewrite(&key, self.rows, false)?.total();
        self.tried.push((key, bytes));
        Ok(bytes)
    }

    /// Tried keys with `len` columns, smallest first.
    fn best(&self, len: usize) -> Vec<(Vec<usize>, f64)> {
        let mut keys: Vec<_> = self.tried.iter().filter(|(k, _)| k.len() == len).cloned().collect();
        keys.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        keys
    }

    fn extend(&mut self, key: &[usize], columns: &[(usize, usize)]) -> Result<()> {
        // Almost every row has its own value already, so a further column changes nothing.
        let distinct = |c: usize| columns.iter().find(|(i, _)| *i == c).map_or(0, |(_, d)| *d);
        if key.iter().any(|&c| distinct(c) * 2 > self.rows.len()) {
            return Ok(());
        }
        for &(c, _) in columns.iter().filter(|(c, _)| !key.contains(c)) {
            self.try_key([key, &[c]].concat())?;
        }
        Ok(())
    }

    /// Returns the picked key first, then the other keys to report.
    fn run(&mut self, current: &[usize], columns: &[(usize, usize)]) -> Result<Vec<Vec<usize>>> {
        if !current.is_empty() {
            self.try_key(current.to_vec())?;
        }
        self.rows.sort_by_key(|r| r.rowid);
        let time = time_column(&self.encoder.schema, self.rows, columns);
        for &(c, _) in columns {
            self.try_key(vec![c])?;
        }
        for (key, _) in self.best(1).iter().take(3) {
            self.extend(key, columns)?;
        }
        if let Some((pair, bytes)) = self.best(2).first().cloned() {
            if bytes < self.try_key(vec![pair[0]])? * (1.0 - KEY_LENGTH_TOLERANCE) {
                self.extend(&pair, columns)?;
            }
        }

        let mut ranked: Vec<_> = (1..=self.tried.iter().map(|(k, _)| k.len()).max().unwrap_or(0))
            .flat_map(|len| self.best(len))
            .collect();
        ranked.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.len().cmp(&b.0.len())));
        // Among keys that are about equally small, a column with few distinct values wins. It is more
        // likely to be the entity than a reading that happens to identify it.
        let place = |key: &[usize]| -> Vec<Option<usize>> {
            key.iter().map(|c| columns.iter().position(|(i, _)| i == c)).collect()
        };
        let choose = |list: &[(Vec<usize>, f64)]| -> Option<Vec<usize>> {
            let least = list.iter().map(|k| k.1).fold(f64::INFINITY, f64::min);
            let near = list.iter().filter(|k| k.1 <= least * (1.0 + KEY_LENGTH_TOLERANCE));
            near.min_by_key(|k| (k.0 != current, k.0.len(), place(&k.0))).map(|k| k.0.clone())
        };
        // Only the short list pays for encoding the indexes.
        let mut short: Vec<(Vec<usize>, f64)> = choose(&ranked)
            .into_iter()
            .chain(ranked.iter().map(|k| k.0.clone()).take(3))
            .map(|key| (key, 0.0))
            .collect();
        for entry in &mut short {
            entry.1 = self.encoder.rewrite(&entry.0, self.rows, true)?.total();
        }
        let Some(pick) = choose(&short) else { return Ok(Vec::new()) };

        let mut report = vec![pick.clone()];
        report.extend(short.into_iter().map(|k| k.0));
        if let Some(time) = time {
            report.push(vec![time]);
            let lead = ranked.iter().map(|k| k.0[0]).find(|c| *c != time);
            report.extend(lead.map(|lead| vec![lead, time]));
        }
        let mut seen = HashSet::new();
        report.retain(|key| seen.insert(key.clone()));
        Ok(report)
    }
}

impl Database {
    /// Looks for a `CLUSTER BY` key that makes `table` smaller. It holds only the sampled rows in
    /// memory and never writes.
    pub fn advise_cluster(&mut self, table: &str, options: &AdviseOptions) -> Result<ClusterPlan> {
        let started = Instant::now();
        let t = self
            .find_table_idx(table)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;
        let schema = self.catalog.tables[t].schema.clone();
        let scope = EvalSchema::from_single(&schema.name, &schema);
        let mut predicates = Vec::new();
        for text in &options.predicates {
            let expr = parse_expr_str(text)?;
            validate_where_columns(&expr, &scope)?;
            predicates.push((text.clone(), expr));
        }
        let of_table = |i: &&IndexEntry| i.table_name.eq_ignore_ascii_case(&schema.name);
        let indexes: Vec<&IndexEntry> = self.catalog.indexes.iter().map(|i| &**i).filter(of_table).collect();
        let stored: u64 = self.catalog.tables[t].pages.iter().map(|p| p.stored_len as u64).sum::<u64>()
            + indexes.iter().map(|i| i.total_disk_bytes()).sum::<u64>();
        let definitions = indexes
            .iter()
            .map(|i| {
                IndexEntry::new_composite(
                    i.name.clone(),
                    i.table_name.clone(),
                    i.columns.clone(),
                    i.desc.clone(),
                    i.kind,
                    i.unique,
                )
            })
            .collect();
        let buffered = self.hot_buffers.get(&schema.name.to_ascii_lowercase());
        let page_rows = self.options.page_rows.max(1);
        let mut plan = ClusterPlan {
            generation: self.storage.superblock.generation,
            wal_bytes: self.wal.file_len(),
            table: schema.name.clone(),
            current_key: schema.cluster_by.clone(),
            decision: Decision::NotEnoughRows,
            reason: String::new(),
            recommended_key: None,
            baseline: None,
            selected: None,
            layouts: Vec::new(),
            seed: options.seed,
            live_rows: self.count_rows(&schema.name)?,
            buffered_rows: buffered.map_or(0, |rows| rows.len() as u64),
            stored_bytes: stored,
            sample: Vec::new(),
            keys_tried: 0,
            columns_skipped: Vec::new(),
            page_rows,
            compression: self.options.compression,
            vacuum_temp_bytes: None,
            planning_ms: 0,
        };
        let runs = sample_runs(plan.live_rows, page_rows as u64, options.sample_pages, options.seed);
        if runs.is_empty() {
            plan.reason = format!(
                "The table has {} live rows. The estimate needs {}, one page of {} rows for each of {} sets.",
                plan.live_rows,
                page_rows.saturating_mul(SETS).max(SETS * REGIONS),
                page_rows,
                SETS
            );
            plan.planning_ms = started.elapsed().as_millis() as u64;
            return Ok(plan);
        }
        plan.sample = runs
            .iter()
            .map(|&(set, first_row, rows)| SampleRun { first_row, rows, selects_key: set == 0 })
            .collect();
        let sample = self.read_sample(t, &runs)?;
        let current: Vec<usize> =
            schema.cluster_by.iter().filter_map(|c| schema.col_index(c)).collect();
        let encoder = Encoder {
            schema,
            indexes: definitions,
            predicates,
            page_rows,
            profile: self.options.compression,
            pool: &self.pool,
        };
        plan.choose(&encoder, sample, &current)?;
        if let Some(selected) = plan.selected {
            // The other tables keep their size here. `VACUUM` also writes their buffered rows and
            // drops their deleted ones.
            let pages = self.catalog.tables.iter().flat_map(|t| &t.pages);
            let live = DATA_START_OFFSET
                + self.storage.superblock.catalog_stored_len as u64
                + pages.map(|p| p.stored_len as u64).sum::<u64>()
                + self.catalog.indexes.iter().map(|i| i.total_disk_bytes()).sum::<u64>();
            plan.vacuum_temp_bytes =
                Some(live.saturating_sub(stored) + plan.layouts[selected].total_bytes());
        }
        plan.planning_ms = started.elapsed().as_millis() as u64;
        Ok(plan)
    }

    /// Reads the live rows of every run, with the set of the run. `runs` are in row order, so each
    /// page is read once. Buffered rows follow the pages, in the order of the next checkpoint.
    pub(crate) fn read_sample(&mut self, t: usize, runs: &[(usize, u64, u64)]) -> Result<Vec<(usize, Vec<Row>)>> {
        let entry = self.catalog.tables[t].clone();
        let schema = &entry.schema;
        let mut sample: Vec<(usize, Vec<Row>)> = runs.iter().map(|r| (r.0, Vec::new())).collect();
        let mut first = 0u64;
        for page in &entry.pages {
            let end = first + page.live_rows() as u64;
            if runs.iter().any(|&(_, start, n)| start < end && first < start + n) {
                let rows = self
                    .storage
                    .read_pax_page(schema, page, None)
                    .map_err(|e| in_page(e, &schema.name, page))?;
                let live = rows.into_iter().enumerate().filter(|(i, _)| !page.is_deleted(*i as u32));
                take_runs(runs, &mut sample, first, live.map(|(_, row)| row));
            }
            first = end;
        }
        if let Some(rows) = self.hot_buffers.get(&schema.name.to_ascii_lowercase()) {
            let mut rows = rows.map_to_vec(Row::clone);
            if !schema.cluster_by.is_empty() {
                sort_rows_by_cluster(schema, &mut rows);
            }
            take_runs(runs, &mut sample, first, rows);
        }
        Ok(sample)
    }
}

/// Moves the rows that belong to a run into the sample. `first` is the position of the first row.
fn take_runs(
    runs: &[(usize, u64, u64)],
    sample: &mut [(usize, Vec<Row>)],
    first: u64,
    rows: impl IntoIterator<Item = Row>,
) {
    let mut run = 0;
    for (position, row) in (first..).zip(rows) {
        while run < runs.len() && runs[run].1 + runs[run].2 <= position {
            run += 1;
        }
        match runs.get(run) {
            Some(&(_, start, _)) if start <= position => sample[run].1.push(row),
            Some(_) => {}
            None => return,
        }
    }
}

impl ClusterPlan {
    /// Picks a key on the first set, measures it on the others and decides.
    fn choose(
        &mut self,
        encoder: &Encoder,
        mut sample: Vec<(usize, Vec<Row>)>,
        current: &[usize],
    ) -> Result<()> {
        let mut selection = Vec::new();
        for (_, rows) in sample.iter_mut().filter(|(set, _)| *set == 0) {
            selection.append(rows);
        }
        let (columns, skipped) = candidate_columns(&encoder.schema, &selection);
        self.columns_skipped = encoder.names(&skipped);
        let mut search = Search { encoder, rows: &mut selection, tried: Vec::new() };
        let mut keys = search.run(current, &columns)?;
        self.keys_tried = search.tried.len();
        let pick = keys.first().cloned();
        // Rewrites to report: the current order, rowid order, then the keys.
        keys.splice(0..0, [current.to_vec(), Vec::new()]);
        let mut seen = HashSet::new();
        keys.retain(|key| seen.insert(key.clone()));

        // costs[layout] has one entry per measuring set and a last one for all of them together.
        let mut costs: Vec<Vec<Cost>> = vec![Vec::new(); keys.len() + 1];
        let mut measure = |mut rows: Vec<Row>| -> Result<usize> {
            costs[0].push(encoder.encode(encoder.schema.clone(), &rows, true)?);
            for (key, costs) in keys.iter().zip(&mut costs[1..]) {
                costs.push(encoder.rewrite(key, &mut rows, true)?);
            }
            Ok(rows.len())
        };
        for set in 1..SETS {
            let runs = sample.iter().filter(|(s, _)| *s == set);
            measure(runs.flat_map(|(_, rows)| rows.iter().cloned()).collect())?;
        }
        let measured_rows = measure(sample.into_iter().flat_map(|(_, rows)| rows).collect())? as f64;

        let together = SETS - 1;
        let total = |layout: usize| costs[layout][together].total();
        let baseline = usize::from(total(1) < total(0));
        let scale = self.live_rows as f64 / measured_rows;
        for (i, layout) in costs.iter().enumerate() {
            let savings: Vec<f64> =
                layout.iter().zip(&costs[baseline]).map(|(c, b)| 1.0 - c.total() / b.total()).collect();
            let cost = &layout[together];
            let scaled = |bytes: f64| (bytes * scale).round() as u64;
            let reads = encoder.predicates.iter().zip(&cost.reads);
            self.layouts.push(LayoutEstimate {
                kind: if i == 0 { LayoutKind::CurrentOrder } else { LayoutKind::Rewrite },
                key: if i == 0 { self.current_key.clone() } else { encoder.names(&keys[i - 1]) },
                page_bytes: scaled(cost.pages),
                rowid_bytes: scaled(cost.rowids),
                catalog_bytes: scaled(cost.catalog),
                index_bytes: scaled(cost.indexes),
                saving: (i != baseline).then(|| {
                    saving_range(
                        &savings[..together],
                        savings[together],
                        measured_rows,
                        self.live_rows as f64,
                    )
                }),
                reads: reads
                    .map(|((text, _), &(rows_fraction, pages_fraction))| PredicateReads {
                        predicate: text.clone(),
                        rows_fraction,
                        pages_fraction,
                    })
                    .collect(),
            });
        }
        self.baseline = Some(baseline);
        self.selected = pick.as_ref().and_then(|p| keys.iter().position(|k| k == p)).map(|i| i + 1);
        self.decide(pick.map_or(false, |p| p == current));
        Ok(())
    }

    fn decide(&mut self, picked_current: bool) {
        let Some(selected) = self.selected else {
            self.decision = Decision::NoCandidate;
            self.reason = "No column can change the row order in the selection rows.".into();
            return;
        };
        let layout = &self.layouts[selected];
        let key = layout.key.join(", ");
        let saving = layout.saving.unwrap_or(Saving { estimate: 0.0, low: 0.0, high: 0.0 });
        let range = format!(
            "{:.1}% estimated, {:.1}% to {:.1}%",
            100.0 * saving.estimate,
            100.0 * saving.low,
            100.0 * saving.high
        );
        let least = 100.0 * MIN_SAVING;
        (self.decision, self.reason) = if picked_current {
            (Decision::CurrentKeyIsBest, format!("No tried key beats the current key ({}).", key))
        } else if saving.low >= MIN_SAVING {
            (Decision::Recommend, format!("({}) saves bytes: {}.", key, range))
        } else if saving.estimate < MIN_SAVING {
            (
                Decision::SavingTooSmall,
                format!("The best key, ({}), saves less than {:.0}%: {}.", key, least, range),
            )
        } else {
            (
                Decision::SavingUncertain,
                format!("({}) may save less than {:.0}%: {}.", key, least, range),
            )
        };
        if self.decision == Decision::Recommend {
            self.recommended_key = Some(layout.key.clone());
        } else if !self.current_key.is_empty() {
            let unsorted = self.layouts.iter().find(|l| l.kind == LayoutKind::Rewrite && l.key.is_empty());
            if let Some(saving) = unsorted.and_then(|l| l.saving).filter(|s| s.low >= MIN_SAVING) {
                let _ = write!(
                    self.reason,
                    " Rowid order without a key saves an estimated {:.1}%.",
                    100.0 * saving.estimate
                );
            }
        }
    }
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Recommend => "recommend",
            Decision::NotEnoughRows => "not_enough_rows",
            Decision::NoCandidate => "no_candidate",
            Decision::CurrentKeyIsBest => "current_key_is_best",
            Decision::SavingTooSmall => "saving_too_small",
            Decision::SavingUncertain => "saving_uncertain",
        }
    }
}

impl LayoutKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LayoutKind::CurrentOrder => "current_order",
            LayoutKind::Rewrite => "rewrite",
        }
    }
}

fn in_page(err: Error, table: &str, page: &PageMeta) -> Error {
    match err {
        Error::Corruption(m) => {
            Error::Corruption(format!("table '{}' page {}: {}", table, page.page_id, m))
        }
        other => other,
    }
}

pub(crate) fn quoted(s: &str) -> String {
    let mut out = String::new();
    json_escape(s, &mut out);
    out
}

pub(crate) fn json_list<T>(items: impl IntoIterator<Item = T>, item: impl Fn(T) -> String) -> String {
    let items: Vec<String> = items.into_iter().map(item).collect();
    format!("[{}]", items.join(","))
}

/// Escapes control characters, so a name cannot forge a line of the report. Quotes stay readable.
pub(crate) fn printable(s: &str) -> String {
    let escape = |c: char| if c.is_control() { c.escape_debug().to_string() } else { c.to_string() };
    s.chars().map(escape).collect()
}

pub(crate) fn or_null<T>(value: Option<T>, json: impl Fn(T) -> String) -> String {
    value.map_or_else(|| "null".into(), json)
}

pub(crate) fn profile_name(profile: CompressionProfile) -> &'static str {
    match profile {
        CompressionProfile::Fast => "fast",
        CompressionProfile::Balanced => "balanced",
        CompressionProfile::Max => "max",
        CompressionProfile::None => "none",
    }
}

impl LayoutEstimate {
    fn to_json(&self) -> String {
        format!(
            "{{\"kind\":\"{}\",\"key\":{},\"page_bytes\":{},\"rowid_bytes\":{},\"catalog_bytes\":{},\"index_bytes\":{},\"total_bytes\":{},\"saving\":{},\"reads\":{}}}",
            self.kind.as_str(),
            json_list(&self.key, |c| quoted(c)),
            self.page_bytes,
            self.rowid_bytes,
            self.catalog_bytes,
            self.index_bytes,
            self.total_bytes(),
            or_null(self.saving, |s| format!(
                "{{\"estimate\":{:.4},\"low\":{:.4},\"high\":{:.4}}}",
                s.estimate, s.low, s.high
            )),
            json_list(&self.reads, |r| format!(
                "{{\"predicate\":{},\"rows_fraction\":{:.4},\"pages_fraction\":{:.4}}}",
                quoted(&r.predicate),
                r.rows_fraction,
                r.pages_fraction
            ))
        )
    }

    fn label(&self) -> String {
        let key: Vec<String> = self.key.iter().map(|c| printable(c)).collect();
        match (self.kind, key.is_empty()) {
            (LayoutKind::CurrentOrder, _) => "current order".into(),
            (_, true) => "rowid order".into(),
            _ => format!("({})", key.join(", ")),
        }
    }
}

impl ClusterPlan {
    /// What the estimate takes for granted. Part of the plan, so a reader can check it.
    pub fn assumptions(&self) -> Vec<String> {
        let mut list = vec![
            format!(
                "VACUUM applies the key with {} rows per page and the {} profile.",
                self.page_rows,
                profile_name(self.compression)
            ),
            "Rows outside the sample compress like the sampled ones.".into(),
            "Savings leave out what VACUUM alone reclaims from deleted rows and small pages.".into(),
        ];
        if self.layouts.iter().all(|l| l.reads.is_empty()) {
            list.push("No predicate was given, so the plan says nothing about query speed.".into());
        } else {
            list.push("Reads count zone map and Bloom filter pruning in the sample, not index use or time.".into());
        }
        if !self.columns_skipped.is_empty() {
            list.push(format!("Columns not tried: {}.", self.columns_skipped.join(", ")));
        }
        list
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"plan_version\":{},\"source\":{{\"generation\":{},\"wal_bytes\":{},\"live_rows\":{},\"buffered_rows\":{},\"stored_bytes\":{}}},\"table\":{},\"current_key\":{},\"decision\":\"{}\",\"reason\":{},\"recommended_key\":{},\"baseline\":{},\"selected\":{},\"layouts\":{},\"sample\":{{\"seed\":{},\"selection_rows\":{},\"measuring_rows\":{},\"runs\":{}}},\"keys_tried\":{},\"columns_skipped\":{},\"page_rows\":{},\"compression\":\"{}\",\"assumptions\":{},\"vacuum_temp_bytes\":{},\"planning_ms\":{}}}",
            PLAN_VERSION,
            self.generation,
            self.wal_bytes,
            self.live_rows,
            self.buffered_rows,
            self.stored_bytes,
            quoted(&self.table),
            json_list(&self.current_key, |c| quoted(c)),
            self.decision.as_str(),
            quoted(&self.reason),
            or_null(self.recommended_key.as_ref(), |key| json_list(key, |c| quoted(c))),
            or_null(self.baseline, |i| i.to_string()),
            or_null(self.selected, |i| i.to_string()),
            json_list(&self.layouts, LayoutEstimate::to_json),
            self.seed,
            self.sampled_rows(true),
            self.sampled_rows(false),
            json_list(&self.sample, |r| format!(
                "{{\"first_row\":{},\"rows\":{},\"selects_key\":{}}}",
                r.first_row, r.rows, r.selects_key
            )),
            self.keys_tried,
            json_list(&self.columns_skipped, |c| quoted(c)),
            self.page_rows,
            profile_name(self.compression),
            json_list(self.assumptions(), |a| quoted(&a)),
            or_null(self.vacuum_temp_bytes, |b| b.to_string()),
            self.planning_ms
        )
    }
}

impl fmt::Display for ClusterPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CLUSTER BY advice for {}: {}",
            printable(&self.table),
            if self.recommended_key.is_some() { "change the key" } else { "no recommendation" }
        )?;
        write!(f, "\n{}", printable(&self.reason))?;
        if let Some(key) = &self.recommended_key {
            let ident = |name: &str| format!("\"{}\"", printable(name).replace('"', "\"\""));
            let key: Vec<String> = key.iter().map(|c| ident(c)).collect();
            write!(
                f,
                "\nTo apply it: ALTER TABLE {} CLUSTER BY ({}); VACUUM;",
                ident(&self.table),
                key.join(", ")
            )?;
        }
        if self.layouts.is_empty() {
            return Ok(());
        }
        write!(
            f,
            "\nSample: {} of {} live rows, {} to pick from {} keys and {} to measure. Seed {}. {} ms.",
            self.sampled_rows(true) + self.sampled_rows(false),
            self.live_rows,
            self.sampled_rows(true),
            self.keys_tried,
            self.sampled_rows(false),
            self.seed,
            self.planning_ms
        )?;
        let width = self.layouts.iter().map(|l| l.label().chars().count()).max().unwrap_or(0).max(5);
        write!(
            f,
            "\n  {:<width$}  {:>12}  {:>12}  {:>10}  {:>10}  {:>10}  saving (range)",
            "order", "total", "pages", "rowids", "catalog", "indexes"
        )?;
        for (i, l) in self.layouts.iter().enumerate() {
            let saving = l.saving.map_or("baseline".into(), |v| {
                format!("{:.1}% ({:.1}% to {:.1}%)", 100.0 * v.estimate, 100.0 * v.low, 100.0 * v.high)
            });
            write!(
                f,
                "\n  {:<width$}  {:>12}  {:>12}  {:>10}  {:>10}  {:>10}  {}{}",
                l.label(),
                l.total_bytes(),
                l.page_bytes,
                l.rowid_bytes,
                l.catalog_bytes,
                l.index_bytes,
                saving,
                if self.selected == Some(i) { ", picked" } else { "" }
            )?;
        }
        for (i, first) in self.layouts[0].reads.iter().enumerate() {
            write!(f, "\nRows read for {}:", printable(&first.predicate))?;
            for l in &self.layouts {
                write!(f, "\n  {:<width$}  {:>6.1}%", l.label(), 100.0 * l.reads[i].rows_fraction)?;
            }
        }
        if let (Some(_), Some(bytes)) = (&self.recommended_key, self.vacuum_temp_bytes) {
            write!(f, "\nVACUUM writes a second file of about {} bytes before it replaces the first.", bytes)?;
        }
        for a in self.assumptions() {
            write!(f, "\n{}", printable(&a))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ColumnDef, Value};

    #[test]
    fn every_set_gets_an_early_a_middle_and_a_recent_run() {
        for (live, page, pages) in [(4_096, 1_024, 0), (5_000, 1_000, 0), (1_000_003, 1_000, 0), (90_001, 7, 64)] {
            for seed in 0..50 {
                let runs = sample_runs(live, page, pages, seed);
                assert_eq!(runs, sample_runs(live, page, pages, seed));
                assert_eq!(runs.len(), 12);
                assert!(runs.windows(2).all(|w| w[0].1 + w[0].2 <= w[1].1), "runs overlap: {:?}", runs);
                assert!(runs[11].1 + runs[11].2 <= live);
                for set in 0..SETS {
                    let regions: Vec<usize> =
                        (0..12).filter(|&k| runs[k].0 == set).map(|k| k / SETS).collect();
                    assert_eq!(regions, [0, 1, 2]);
                }
                let limit = page * if pages == 0 { 24 } else { pages as u64 };
                assert!(runs.iter().map(|r| r.2).sum::<u64>() <= limit);
            }
        }
        assert_ne!(sample_runs(1_000_000, 100, 0, 1), sample_runs(1_000_000, 100, 0, 2));
        assert!(sample_runs(3_999, 1_000, 0, 0).is_empty());
        assert!(sample_runs(8, 1, 0, 0).is_empty() && sample_runs(0, 1, 0, 0).is_empty());
        assert!(sample_runs(10, u64::MAX, 0, 0).is_empty());
    }

    #[test]
    fn the_range_grows_with_spread_and_with_the_distance_to_the_table_size() {
        let same = saving_range(&[0.2; 3], 0.2, 100.0, 1e6);
        assert!((same.high - same.low - 2.0 * MODEL_ERROR).abs() < 1e-9);
        let spread = saving_range(&[0.1, 0.2, 0.3], 0.2, 100.0, 100.0);
        assert!(spread.low < 0.0 && spread.high > 0.4);
        // The saving fell by 0.05 when the sample tripled, and the table is 9 times larger.
        let falling = saving_range(&[0.2; 3], 0.15, 100.0, 900.0);
        assert!((falling.low - (0.05 - MODEL_ERROR)).abs() < 1e-9);
        assert!((falling.high - (0.15 + MODEL_ERROR)).abs() < 1e-9);
    }

    #[test]
    fn wide_tables_keep_low_cardinality_and_integer_columns() {
        let types = [ColumnType::Text; 12].into_iter().chain([ColumnType::Integer; 2]);
        let columns = types.enumerate().map(|(i, col_type)| ColumnDef {
            name: format!("c{}", i),
            col_type,
            primary_key: false,
            not_null: false,
            unique: false,
            default_value: None,
        });
        let schema = TableSchema {
            id: 1,
            name: "t".into(),
            columns: columns.collect(),
            cluster_by: Vec::new(),
            next_rowid: 1,
            check_constraints: Vec::new(),
            foreign_keys: Vec::new(),
        };
        // Column c has c + 1 distinct values, so column 0 is constant.
        let rows: Vec<Row> = (0..100)
            .map(|r| Row { rowid: r, values: (0..14).map(|c| Value::Integer(r % (c + 1))).collect() })
            .collect();
        let (kept, skipped) = candidate_columns(&schema, &rows);
        assert_eq!(kept.iter().map(|c| c.0).collect::<Vec<_>>(), [1, 2, 3, 4, 5, 6, 12, 13]);
        assert_eq!(skipped, [7, 8, 9, 10, 11]);
    }
}
