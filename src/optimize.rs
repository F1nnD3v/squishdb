//! Reviewed layout changes for `squishdb optimize`.
//!
//! A plan never writes to the database. It encodes a bounded sample of each table in every
//! candidate layout, inside temporary databases, and proposes a `CLUSTER BY` key and a compression
//! profile. `Database::apply_optimize` checks the plan again under the write lock, rewrites only
//! the planned tables into a second file, compares it with the original and then replaces it.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::advise::{
    json_list, or_null, printable, profile_name, quoted, sample_runs, AdviseOptions, Decision,
    LayoutKind, DEFAULT_SAMPLE_PAGES, MIN_SAVING,
};
use crate::index::IndexEntry;
use crate::memory::{row_bytes, PAGE_BYTES};
use crate::pax::{encode_pax_page, CompressionProfile};
use crate::rpc::Json;
use crate::sql::{extract_column_predicates, parse_sql, SelectStmt, Statement};
use crate::storage::{Catalog, TableEntry, DATA_START_OFFSET};
use crate::types::{Error, Result, Row, TableSchema};
use crate::vacuum::{self, Changes};
use crate::{cluster_cmp, sort_rows_by_cluster, Database, DbOptions};

/// Version of the plan's JSON layout. Raise it when a field is removed or changes its meaning.
pub const PLAN_VERSION: u32 = 1;
/// `balanced` accepts a layout whose workload takes at most this multiple of the current time.
pub const BALANCED_TIME_LIMIT: f64 = 1.10;
/// `speed` proposes a layout only if the workload takes at most this multiple of the current time.
pub const SPEED_TIME_LIMIT: f64 = 0.90;
/// Among layouts within this multiple of the fastest one, `speed` takes the smallest.
const SPEED_TIE: f64 = 1.05;
/// Timed runs of each query. One more run before them does not count.
const RUNS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The fewest stored bytes.
    Size,
    /// The shortest total time of the workload. Needs at least one query.
    Speed,
    /// Without a workload, the fewest bytes with the `balanced` profile. With one, the fewest
    /// bytes among layouts that stay below `BALANCED_TIME_LIMIT`.
    Balanced,
}

#[derive(Debug, Clone)]
pub struct OptimizeOptions {
    pub target: Target,
    /// `None` plans every table.
    pub table: Option<String>,
    /// The workload: `SELECT` statements that read only `table`. Repeat one to give it weight.
    pub queries: Vec<String>,
    /// Pages of rows to sample per table. 0 means 24. Smaller tables are encoded whole.
    pub sample_pages: usize,
    /// Moves the sampled rows.
    pub seed: u64,
}

/// Row order and compression of a rewritten table.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    /// `CLUSTER BY` columns. Empty means rowid order.
    pub key: Vec<String>,
    pub profile: CompressionProfile,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub layout: Layout,
    /// Predicted bytes of the whole table: pages and index blocks.
    pub bytes: u64,
    /// Median milliseconds of each query on the sampled rows.
    pub sample_ms: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TablePlan {
    pub table: String,
    pub live_rows: u64,
    pub sampled_rows: u64,
    pub current_key: Vec<String>,
    /// The profile that reproduces the stored pages, or `None` if no single profile does.
    pub current_profile: Option<CompressionProfile>,
    /// Measured bytes of the table's pages and index blocks.
    pub stored_bytes: u64,
    /// Median milliseconds of each query on the database now.
    pub current_ms: Vec<f64>,
    /// `None` leaves the table as it is.
    pub proposed: Option<Layout>,
    pub reason: String,
    /// Equal to `stored_bytes` without a proposal.
    pub predicted_bytes: u64,
    pub predicted_ms: Vec<f64>,
    /// Query times of the current layout on the sampled rows.
    pub current_sample_ms: Vec<f64>,
    /// Every layout that the planner tried. Empty in a plan that was read from JSON.
    pub candidates: Vec<Candidate>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OptimizePlan {
    pub target: Target,
    pub queries: Vec<String>,
    pub page_rows: usize,
    /// These three identify the source. The catalog checksum covers the schema and the checksum of
    /// every page.
    pub generation: u64,
    pub catalog_crc32: u32,
    pub wal_bytes: u64,
    pub file_bytes: u64,
    /// Also the size of the second file that exists until it replaces the first.
    pub predicted_file_bytes: u64,
    /// Estimated size of the sort files beside the database.
    pub sort_bytes: u64,
    /// Free space next to the database, if the platform reports it.
    pub free_bytes: Option<u64>,
    pub tables: Vec<TablePlan>,
    pub planning_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableResult {
    pub table: String,
    pub layout: Layout,
    pub bytes_before: u64,
    pub bytes_predicted: u64,
    pub bytes_after: u64,
    /// Median milliseconds per query. Empty without a workload or a rewrite.
    pub ms_before: Vec<f64>,
    pub ms_predicted: Vec<f64>,
    pub ms_after: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OptimizeReport {
    /// False if every table already had its planned layout. The file is then unchanged.
    pub rewritten: bool,
    pub queries: Vec<String>,
    pub tables: Vec<TableResult>,
    pub file_bytes_before: u64,
    pub file_bytes_predicted: u64,
    pub file_bytes_after: u64,
    pub elapsed_ms: u64,
}

/// Plans a layout change for the database at `path` without writing to it.
pub fn plan_database<P: AsRef<Path>>(path: P, options: &OptimizeOptions) -> Result<OptimizePlan> {
    crate::analyze::open_snapshot(path.as_ref())?.0.plan_optimize(options)
}

/// Opens the database at `path` for writing and applies a plan.
pub fn apply_to_database<P: AsRef<Path>>(path: P, plan: &OptimizePlan) -> Result<OptimizeReport> {
    // Opening a missing path would create a database.
    if !std::fs::metadata(path.as_ref())?.is_file() {
        return Err(Error::InvalidData(format!(
            "'{}' is not a regular file",
            path.as_ref().display()
        )));
    }
    Database::open(path)?.apply_optimize(plan)
}

/// A temporary directory that only this user can read, removed on drop.
struct TrialDir(PathBuf);

impl TrialDir {
    fn new() -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let nanos = time.map_or(0, |t| t.as_nanos());
        let name = format!("squishdb-optimize-{}-{}-{}", std::process::id(), nanos, n);
        let dir = std::env::temp_dir().join(name);
        #[allow(unused_mut)]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        // Fails if the path exists, so nobody can prepare the directory.
        builder.create(&dir)?;
        Ok(TrialDir(dir))
    }
}

impl Drop for TrialDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The sampled rows of one table and what is needed to store them in another layout.
struct Trials<'a> {
    schema: &'a TableSchema,
    /// Definitions without entries.
    indexes: Vec<IndexEntry>,
    options: DbOptions,
    // Declared before `dir`, so the files are closed before the directory is removed.
    open: Vec<Database>,
    dir: TrialDir,
    next: usize,
}

impl Trials<'_> {
    /// Stores `rows` as they are ordered and returns the bytes of the pages and index blocks.
    fn add(&mut self, layout: &Layout, rows: &[Row]) -> Result<u64> {
        let options = DbOptions { compression: layout.profile, ..self.options.clone() };
        let path = self.dir.0.join(format!("{}.sqdb", self.next));
        self.next += 1;
        let mut db = Database::open_with_options(path, options)?;
        let mut schema = self.schema.clone();
        schema.cluster_by = layout.key.clone();
        let tables = vec![TableEntry { schema: schema.clone(), pages: Vec::new() }.into()];
        let indexes = self.indexes.iter().cloned().map(Into::into).collect();
        db.catalog = Catalog { tables, indexes }.into();
        let chunks: Vec<&[Row]> = rows.chunks(self.options.page_rows).collect();
        let pages = db.pool.execute_indexed(&chunks, |_, c| encode_pax_page(&schema, c, layout.profile));
        for (chunk, page) in chunks.iter().zip(pages) {
            let meta = db.storage.write_encoded_pax_page(page?)?;
            db.update_indexes_for_new_page_unsorted(&schema, meta.page_id, chunk);
            db.catalog.tables[0].pages.push(meta.into());
        }
        db.flush_dirty_indexes()?;
        db.storage.commit_catalog(&db.catalog, layout.profile)?;
        let bytes = db.table_bytes(0);
        self.open.push(db);
        Ok(bytes)
    }
}

/// Median milliseconds of each query on each database. The rounds alternate between the
/// databases, and every run starts with empty page and index caches.
fn time_queries(dbs: &mut [&mut Database], queries: &[String]) -> Result<Vec<Vec<f64>>> {
    let mut runs = vec![vec![Vec::with_capacity(RUNS); queries.len()]; dbs.len()];
    if queries.is_empty() {
        return Ok(vec![Vec::new(); dbs.len()]);
    }
    for round in 0..=RUNS {
        for (db, runs) in dbs.iter_mut().zip(&mut runs) {
            for (query, runs) in queries.iter().zip(runs) {
                db.cache.clear();
                db.index_cache.clear();
                let start = Instant::now();
                db.execute(query)?;
                if round > 0 {
                    runs.push(start.elapsed().as_secs_f64() * 1000.0);
                }
            }
        }
    }
    let median = |mut runs: Vec<f64>| {
        runs.sort_by(f64::total_cmp);
        runs[RUNS / 2]
    };
    Ok(runs.into_iter().map(|db| db.into_iter().map(median).collect()).collect())
}

/// Accepts exactly one `SELECT`, so a plan file cannot carry a statement that writes.
fn parse_query(text: &str) -> Result<SelectStmt> {
    let mut statements = parse_sql(text)?;
    match (statements.pop(), statements.is_empty()) {
        (Some(Statement::Select(select)), true) => Ok(select),
        _ => Err(Error::InvalidData(format!("Not a single SELECT statement: {}", printable(text)))),
    }
}

/// The filtered columns of a query, equality first, as a `CLUSTER BY` key.
fn filter_key(schema: &TableSchema, select: &SelectStmt) -> Vec<String> {
    let predicates = select.where_clause.as_ref().map(extract_column_predicates).unwrap_or_default();
    let mut columns: Vec<(bool, usize)> = predicates
        .iter()
        .filter_map(|(name, p)| Some((p.eq_values.is_none(), schema.col_index(name)?)))
        .collect();
    columns.sort_unstable();
    columns.dedup_by_key(|c| c.1);
    columns.into_iter().map(|(_, c)| schema.columns[c].name.clone()).collect()
}

fn total(ms: &[f64]) -> f64 {
    ms.iter().sum()
}

impl Target {
    pub fn as_str(self) -> &'static str {
        match self {
            Target::Size => "size",
            Target::Speed => "speed",
            Target::Balanced => "balanced",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        [Target::Size, Target::Speed, Target::Balanced]
            .into_iter()
            .find(|t| t.as_str() == text)
            .ok_or_else(|| {
                Error::InvalidData(format!(
                    "Unsupported target '{}' (expected: size, speed, balanced)",
                    printable(text)
                ))
            })
    }

    /// Position of the candidate that serves the target best. `list` is not empty.
    fn best(self, current_ms: &[f64], list: &[Candidate]) -> usize {
        let fastest = list.iter().map(|c| total(&c.sample_ms)).fold(f64::INFINITY, f64::min);
        let limit = match self {
            Target::Size => f64::INFINITY,
            Target::Speed => fastest * SPEED_TIE,
            Target::Balanced => (total(current_ms) * BALANCED_TIME_LIMIT).max(fastest),
        };
        let allowed = (0..list.len()).filter(|&i| total(&list[i].sample_ms) <= limit);
        allowed.min_by_key(|&i| list[i].bytes).unwrap_or(0)
    }
}

impl TablePlan {
    /// Why `pick` is or is not worth a rewrite. `current` is what the table takes now, buffered
    /// rows included.
    fn judge(&self, target: Target, current: u64, pick: &Candidate) -> (bool, String) {
        let bytes = 1.0 - pick.bytes as f64 / current.max(1) as f64;
        let time = total(&pick.sample_ms) / total(&self.current_sample_ms).max(f64::MIN_POSITIVE);
        let timed = !pick.sample_ms.is_empty();
        let sizes = format!("The best layout changes the table's bytes by {:+.1}%", -100.0 * bytes);
        let times = format!("the workload time on the sampled rows by {:+.1}%", 100.0 * (time - 1.0));
        let effect = if timed { format!("{} and {}", sizes, times) } else { sizes };
        let (worth, rule) = match target {
            Target::Speed => (
                time <= SPEED_TIME_LIMIT,
                format!("speed needs {:.0}% less time", 100.0 * (1.0 - SPEED_TIME_LIMIT)),
            ),
            Target::Balanced if timed => (
                bytes >= MIN_SAVING && time <= BALANCED_TIME_LIMIT,
                format!(
                    "balanced needs {:.0}% fewer bytes and at most {:.0}% more time",
                    100.0 * MIN_SAVING,
                    100.0 * (BALANCED_TIME_LIMIT - 1.0)
                ),
            ),
            _ => (
                bytes >= MIN_SAVING,
                format!("{} needs {:.0}% fewer bytes", target.as_str(), 100.0 * MIN_SAVING),
            ),
        };
        (worth, format!("{}. A rewrite for {}.", effect, rule))
    }
}

impl Database {
    /// Bytes of a table's pages and index blocks in the file.
    fn table_bytes(&self, t: usize) -> u64 {
        let table = &self.catalog.tables[t];
        let pages: u64 = table.pages.iter().map(|p| p.stored_len as u64).sum();
        let of_table =
            |i: &&crate::Shared<IndexEntry>| i.table_name.eq_ignore_ascii_case(&table.schema.name);
        pages + self.catalog.indexes.iter().filter(of_table).map(|i| i.total_disk_bytes()).sum::<u64>()
    }

    /// True if encoding the first, a middle and the last page with `profile` gives the same bytes.
    fn uses_profile(&mut self, t: usize, profile: CompressionProfile) -> Result<bool> {
        let table = self.catalog.tables[t].clone();
        let n = table.pages.len();
        let mut picks = vec![0, n / 2, n.saturating_sub(1)];
        picks.dedup();
        for page in picks.into_iter().filter_map(|i| table.pages.get(i)) {
            let rows = self.storage.read_pax_page(&table.schema, page, None)?;
            if encode_pax_page(&table.schema, &rows, profile)?.crc32 != page.crc32 {
                return Ok(false);
            }
        }
        Ok(n > 0)
    }

    /// True if a rewrite of the table with `layout` would not change it.
    fn has_layout(&mut self, t: usize, layout: &Layout) -> Result<bool> {
        let table = self.catalog.tables[t].clone();
        let schema = &table.schema;
        let same_key = schema.cluster_by.len() == layout.key.len()
            && schema.cluster_by.iter().zip(&layout.key).all(|(a, b)| a.eq_ignore_ascii_case(b));
        let buffered = self.hot_buffers.get(&schema.name.to_ascii_lowercase());
        if !same_key
            || buffered.is_some_and(|rows| !rows.is_empty())
            || table.pages.iter().any(|p| !p.deleted_slots.is_empty())
            || !self.uses_profile(t, layout.profile)?
        {
            return Ok(false);
        }
        // Every page but the last has `page_rows` rows, or it ended early at the byte limit.
        let page_bytes = self.memory.share(PAGE_BYTES);
        for page in table.pages.iter().rev().skip(1) {
            if page.row_count as usize != self.options.page_rows {
                let rows = self.storage.read_pax_page(schema, page, None)?;
                if rows.iter().map(row_bytes).sum::<usize>() < page_bytes {
                    return Ok(false);
                }
            }
        }
        // Only the key columns and the rowids decide the order.
        let columns: Vec<bool> =
            schema.columns.iter().map(|c| layout.key.iter().any(|k| c.name.eq_ignore_ascii_case(k))).collect();
        let order = cluster_cmp(schema);
        let mut last: Option<Row> = None;
        for page in &table.pages {
            let rows = self.storage.read_pax_page(schema, page, Some(&columns))?;
            let mut pairs = last.iter().chain(&rows).zip(rows.iter().skip(usize::from(last.is_none())));
            if pairs.any(|(a, b)| order(a, b).is_gt()) {
                return Ok(false);
            }
            last = rows.into_iter().last();
        }
        Ok(true)
    }

    /// Plans a layout for one table or all of them. Reads the database and writes only to a
    /// temporary directory. Holds the sampled rows of one table in memory.
    pub fn plan_optimize(&mut self, options: &OptimizeOptions) -> Result<OptimizePlan> {
        let started = Instant::now();
        if self.active_tx.is_some() {
            return Err(Error::Sql("Cannot plan while a transaction is active".into()));
        }
        if options.queries.is_empty() && options.target == Target::Speed {
            return Err(Error::InvalidData(
                "The speed target needs a workload: pass at least one query".into(),
            ));
        }
        if !options.queries.is_empty() && options.table.is_none() {
            return Err(Error::InvalidData("A workload needs a table name".into()));
        }
        let selected = match &options.table {
            Some(name) => {
                let t = self.find_table_idx(name);
                let t = t.ok_or_else(|| Error::Schema(format!("No such table: '{}'", name)))?;
                t..t + 1
            }
            None => 0..self.catalog.tables.len(),
        };
        let mut plan = OptimizePlan {
            target: options.target,
            queries: options.queries.clone(),
            page_rows: self.options.page_rows,
            generation: self.storage.superblock.generation,
            catalog_crc32: self.storage.superblock.catalog_crc32,
            wal_bytes: self.wal.file_len(),
            file_bytes: self.storage.file_len()?,
            predicted_file_bytes: 0,
            sort_bytes: 0,
            free_bytes: self.free_bytes(),
            tables: Vec::new(),
            planning_ms: 0,
        };
        let mut file = DATA_START_OFFSET + self.storage.superblock.catalog_stored_len as u64;
        file += (0..self.catalog.tables.len()).map(|t| self.table_bytes(t)).sum::<u64>();
        for t in selected {
            let (table, sort_bytes) = self.plan_table(t, options)?;
            file = file - table.stored_bytes + table.predicted_bytes;
            // shortcut: adds up the row sorts of all tables, although they run one after another.
            // Take the largest one if plans get refused for space that they do not need.
            plan.sort_bytes += sort_bytes;
            plan.tables.push(table);
        }
        plan.predicted_file_bytes = file;
        plan.planning_ms = started.elapsed().as_millis() as u64;
        Ok(plan)
    }

    fn plan_table(&mut self, t: usize, options: &OptimizeOptions) -> Result<(TablePlan, u64)> {
        let entry = self.catalog.tables[t].clone();
        let schema = &entry.schema;
        let stored_bytes = self.table_bytes(t);
        let selects = options.queries.iter().map(|q| parse_query(q)).collect::<Result<Vec<_>>>()?;
        let mut plan = TablePlan {
            table: schema.name.clone(),
            live_rows: self.count_rows(&schema.name)?,
            sampled_rows: 0,
            current_key: schema.cluster_by.clone(),
            current_profile: None,
            stored_bytes,
            current_ms: Vec::new(),
            proposed: None,
            reason: "The table has no rows.".into(),
            predicted_bytes: stored_bytes,
            predicted_ms: Vec::new(),
            current_sample_ms: Vec::new(),
            candidates: Vec::new(),
        };
        if plan.live_rows == 0 {
            return Ok((plan, 0));
        }
        use CompressionProfile::{Balanced, Fast, Max, None as Uncompressed};
        for profile in [Balanced, Max, Fast, Uncompressed] {
            if self.uses_profile(t, profile)? {
                plan.current_profile = Some(profile);
                break;
            }
        }

        // The first profile compares the keys. The others are tried with the best key.
        let timed = !options.queries.is_empty();
        let (first, others): (_, &[CompressionProfile]) = match options.target {
            Target::Size => (Max, &[Balanced]),
            Target::Balanced if !timed => (Balanced, &[]),
            Target::Balanced => (Balanced, &[Max, Fast]),
            Target::Speed => (Balanced, &[Uncompressed, Fast, Max]),
        };
        let advise = AdviseOptions {
            sample_pages: options.sample_pages,
            seed: options.seed,
            predicates: Vec::new(),
        };
        let own_profile = std::mem::replace(&mut self.options.compression, first);
        let advice = self.advise_cluster(&schema.name, &advise);
        self.options.compression = own_profile;
        let advice = advice?;
        let mut keys = vec![schema.cluster_by.clone()];
        keys.extend(advice.recommended_key.clone());
        let rewrites = advice.layouts.iter().filter(|l| l.kind == LayoutKind::Rewrite);
        if timed && options.target != Target::Size {
            keys.extend(selects.iter().map(|s| filter_key(schema, s)));
            keys.extend(rewrites.map(|l| l.key.clone()));
        } else if advice.decision != Decision::Recommend {
            // Dropping a key that makes the table larger.
            let unsorted = rewrites.filter(|l| {
                l.key.is_empty() && l.saving.is_some_and(|s| s.low >= MIN_SAVING)
            });
            keys.extend(unsorted.map(|l| l.key.clone()));
        }
        let mut seen = std::collections::HashSet::new();
        keys.retain(|key| seen.insert(key.clone()));

        let sample_pages = match options.sample_pages {
            0 => DEFAULT_SAMPLE_PAGES,
            n => n.max(4),
        };
        let page_rows = self.options.page_rows.max(1);
        let runs = if plan.live_rows <= sample_pages.saturating_mul(page_rows) as u64 {
            vec![(0, 0, plan.live_rows)]
        } else {
            sample_runs(plan.live_rows, page_rows as u64, sample_pages, options.seed)
        };
        let mut rows: Vec<Row> =
            self.read_sample(t, &runs)?.into_iter().flat_map(|(_, rows)| rows).collect();
        plan.sampled_rows = rows.len() as u64;

        // Bytes that the sampled rows take now, from the pages that hold them.
        let paged: u64 = entry.pages.iter().map(|p| p.live_rows() as u64).sum();
        let (mut first_row, mut sampled, mut sampled_bytes) = (0u64, 0f64, 0f64);
        for page in &entry.pages {
            let end = first_row + page.live_rows() as u64;
            for &(_, start, n) in &runs {
                let shared = end.min(start + n).saturating_sub(first_row.max(start)) as f64;
                if shared > 0.0 {
                    sampled += shared;
                    sampled_bytes += shared / page.live_rows() as f64 * page.stored_len as f64;
                }
            }
            first_row = end;
        }
        let page_bytes = |dead: bool| -> u64 {
            let pages = entry.pages.iter().filter(|p| (p.live_rows() == 0) == dead);
            pages.map(|p| p.stored_len as u64).sum()
        };
        // No sampled row lies in a page without live rows, so such pages do not scale.
        let dead_bytes = page_bytes(true);
        let live_bytes = stored_bytes - dead_bytes;
        sampled_bytes += (live_bytes - page_bytes(false)) as f64 * sampled / paged.max(1) as f64;

        let mut options_for_trials = self.options.clone();
        options_for_trials.page_rows = page_rows;
        options_for_trials.sync_wal = false;
        let of_table = |i: &&crate::Shared<IndexEntry>| i.table_name.eq_ignore_ascii_case(&schema.name);
        let definitions = self.catalog.indexes.iter().filter(of_table).map(|i| {
            let (columns, desc) = (i.columns.clone(), i.desc.clone());
            IndexEntry::new_composite(i.name.clone(), i.table_name.clone(), columns, desc, i.kind, i.unique)
        });
        let mut trials = Trials {
            schema,
            indexes: definitions.collect(),
            options: options_for_trials,
            open: Vec::new(),
            dir: TrialDir::new()?,
            next: 0,
        };
        // Sorting changes `rows`, so the current order comes first.
        let current = Layout {
            key: schema.cluster_by.clone(),
            profile: plan.current_profile.unwrap_or_default(),
        };
        let per_row = |bytes: u64| bytes as f64 / plan.sampled_rows as f64;
        // The share of the stored pages is exact if the sample is the whole table. A part of the
        // table can cut through pages of different sizes, so there the same rows in their current
        // order are the better baseline, if their profile is known.
        let whole = plan.sampled_rows == plan.live_rows;
        let encode_baseline = sampled == 0.0 || (!whole && plan.current_profile.is_some());
        let mut current_per_row = sampled_bytes / sampled;
        if timed || encode_baseline {
            let bytes = trials.add(&current, &rows)?;
            if encode_baseline {
                current_per_row = per_row(bytes);
            }
            if !timed {
                trials.open.clear();
            }
        }
        // Bytes of the live rows now, scaled for buffered rows that have no page yet.
        let live_now = if sampled == 0.0 {
            current_per_row * plan.live_rows as f64
        } else {
            live_bytes as f64 * plan.live_rows as f64 / paged as f64
        };

        let mut sort_schema = schema.clone();
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut current_sample_ms = Vec::new();
        for stage in 0..2 {
            let layouts: Vec<Layout> = if stage == 0 {
                keys.iter().map(|key| Layout { key: key.clone(), profile: first }).collect()
            } else {
                let key = candidates[options.target.best(&current_sample_ms, &candidates)].layout.key.clone();
                others.iter().map(|&profile| Layout { key: key.clone(), profile }).collect()
            };
            for layout in layouts {
                sort_schema.cluster_by = layout.key.clone();
                sort_rows_by_cluster(&sort_schema, &mut rows);
                let bytes = per_row(trials.add(&layout, &rows)?) / current_per_row * live_now;
                if !timed {
                    trials.open.clear();
                }
                candidates.push(Candidate { layout, bytes: bytes as u64, sample_ms: Vec::new() });
            }
            if timed && (stage == 0 || !others.is_empty()) {
                let mut dbs: Vec<&mut Database> = trials.open.iter_mut().collect();
                let mut ms = time_queries(&mut dbs, &options.queries)?.into_iter();
                current_sample_ms = ms.next().unwrap_or_default();
                candidates.iter_mut().zip(ms).for_each(|(c, ms)| c.sample_ms = ms);
            }
        }
        drop(trials);

        plan.current_sample_ms = current_sample_ms;
        let pick = candidates[options.target.best(&plan.current_sample_ms, &candidates)].clone();
        plan.candidates = candidates;
        plan.current_ms = time_queries(&mut [&mut *self], &options.queries)?.remove(0);
        plan.predicted_ms = plan.current_ms.clone();
        if self.has_layout(t, &pick.layout)? {
            plan.reason = "The table already has the best layout that the planner found.".into();
            return Ok((plan, 0));
        }
        let (worth, reason) = plan.judge(options.target, live_now as u64 + dead_bytes, &pick);
        plan.reason = reason;
        if !worth {
            return Ok((plan, 0));
        }
        plan.predicted_bytes = pick.bytes;
        let ratio = |i: usize| pick.sample_ms[i] / plan.current_sample_ms[i].max(f64::MIN_POSITIVE);
        plan.predicted_ms = plan.current_ms.iter().enumerate().map(|(i, ms)| ms * ratio(i)).collect();

        sort_schema.cluster_by = pick.layout.key.clone();
        let live: Vec<_> = entry.pages.iter().map(|p| &**p).filter(|p| p.live_rows() > 0).collect();
        let sorts = vacuum::pages_in_rowid_order(&sort_schema, &live).is_none();
        let indexes: Vec<_> = self
            .catalog
            .indexes
            .iter()
            .filter(of_table)
            .filter_map(|i| {
                let columns = i.columns.iter().map(|c| schema.col_index(c)).collect::<Option<Vec<_>>>()?;
                Some((columns, i.kind))
            })
            .collect();
        let sort_bytes =
            vacuum::sort_file_bytes(&self.memory, &rows, plan.live_rows, sorts, &indexes, self.catalog.indexes.len());
        plan.proposed = Some(pick.layout);
        Ok((plan, sort_bytes))
    }

    fn free_bytes(&self) -> Option<u64> {
        let dir = self.path.parent().filter(|d| !d.as_os_str().is_empty());
        crate::disk_space::free_bytes(dir.unwrap_or(Path::new(".")))
    }

    /// Applies a plan. The handle holds the write lock, so no other connection or snapshot is open.
    ///
    /// Tables that already have their planned layout are not rewritten. Otherwise the plan must
    /// come from the current state of the database. The new file replaces the old one only after
    /// it was synced, read back and compared. Any earlier error leaves the original in place.
    pub fn apply_optimize(&mut self, plan: &OptimizePlan) -> Result<OptimizeReport> {
        let started = Instant::now();
        self.require_writable()?;
        if self.active_tx.is_some() {
            return Err(Error::Sql("Cannot apply a plan while a transaction is active".into()));
        }
        if plan.page_rows != self.options.page_rows {
            return Err(Error::InvalidData(format!(
                "The plan is for {} rows per page, but this connection uses {}",
                plan.page_rows, self.options.page_rows
            )));
        }
        for query in &plan.queries {
            parse_query(query)?;
        }
        let mut changes = Changes::new();
        let mut results: Vec<TableResult> = Vec::new();
        for table in &plan.tables {
            let Some(layout) = &table.proposed else { continue };
            let t = self.find_table_idx(&table.table);
            let t = t.ok_or_else(|| Error::Schema(format!("No such table: '{}'", table.table)))?;
            let schema = &self.catalog.tables[t].schema;
            let mut key: Vec<String> = Vec::new();
            for column in &layout.key {
                let Some(c) = schema.col_index(column) else {
                    return Err(Error::Schema(format!(
                        "Unknown CLUSTER BY column '{}' on table '{}'",
                        column, schema.name
                    )));
                };
                if key.contains(&schema.columns[c].name) {
                    return Err(Error::Schema(format!("CLUSTER BY names '{}' twice", column)));
                }
                key.push(schema.columns[c].name.clone());
            }
            let layout = Layout { key, profile: layout.profile };
            let name = schema.name.clone();
            if results.iter().any(|r| r.table == name) {
                return Err(Error::InvalidData(format!("The plan names table '{}' twice", name)));
            }
            if !self.has_layout(t, &layout)? {
                changes.insert(name.to_ascii_lowercase(), layout.clone());
            }
            results.push(TableResult {
                table: name,
                layout,
                bytes_before: self.table_bytes(t),
                bytes_predicted: table.predicted_bytes,
                bytes_after: self.table_bytes(t),
                ms_before: Vec::new(),
                ms_predicted: Vec::new(),
                ms_after: Vec::new(),
            });
        }
        let file_bytes = self.storage.file_len()?;
        let mut report = OptimizeReport {
            rewritten: false,
            queries: plan.queries.clone(),
            tables: results,
            file_bytes_before: file_bytes,
            file_bytes_predicted: plan.predicted_file_bytes,
            file_bytes_after: file_bytes,
            elapsed_ms: 0,
        };
        if changes.is_empty() {
            report.elapsed_ms = started.elapsed().as_millis() as u64;
            return Ok(report);
        }

        let source = (
            self.storage.superblock.generation,
            self.storage.superblock.catalog_crc32,
            self.wal.file_len(),
        );
        if source != (plan.generation, plan.catalog_crc32, plan.wal_bytes) {
            return Err(Error::InvalidData(format!(
                "The plan is stale: it was made from generation {} with {} WAL bytes, and the database \
                 is at generation {} with {} WAL bytes. Make a new plan",
                plan.generation, plan.wal_bytes, source.0, source.2
            )));
        }
        let needed = plan.scratch_bytes();
        if let Some(free) = self.free_bytes().filter(|free| *free < needed) {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                format!("the rewrite needs about {} free bytes, and the volume has {}", needed, free),
            )));
        }
        let before = time_queries(&mut [&mut *self], &plan.queries)?.remove(0);

        // Buffered rows of the other tables need pages, because those tables are copied.
        if self.dirty || self.wal.file_len() > 0 || self.total_hot_rows() > 0 {
            self.checkpoint()?;
        }
        self.rewrite_file(Some(&changes))?;

        report.rewritten = true;
        report.file_bytes_after = self.storage.file_len()?;
        let after = time_queries(&mut [&mut *self], &plan.queries).map_err(|e| {
            Error::Sql(format!("The rewrite is complete, but timing the workload failed: {}", e))
        })?;
        for result in &mut report.tables {
            if let Some(t) = self.find_table_idx(&result.table) {
                result.bytes_after = self.table_bytes(t);
            }
        }
        // A workload belongs to the only table of its plan.
        if let ([result], [table]) = (&mut report.tables[..], &plan.tables[..]) {
            result.ms_before = before;
            result.ms_predicted = table.predicted_ms.clone();
            result.ms_after = after.into_iter().flatten().collect();
        }
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(report)
    }
}

fn ms_json(ms: &[f64]) -> String {
    json_list(ms, |ms| format!("{:.3}", ms))
}

fn key_json(key: &[String]) -> String {
    json_list(key, |c| quoted(c))
}

fn layout_json(layout: &Layout) -> String {
    format!("\"key\":{},\"profile\":\"{}\"", key_json(&layout.key), profile_name(layout.profile))
}

fn field<'a>(json: &'a Json, name: &str) -> Result<&'a Json> {
    match json {
        Json::Obj(map) => map.get(name),
        _ => None,
    }
    .ok_or_else(|| Error::InvalidData(format!("The plan has no '{}'", name)))
}

fn wrong(name: &str) -> Error {
    Error::InvalidData(format!("The plan has an unsupported value for '{}'", name))
}

fn text(json: &Json, name: &str) -> Result<String> {
    match field(json, name)? {
        Json::Str(s) => Ok(s.clone()),
        _ => Err(wrong(name)),
    }
}

fn number(json: &Json, name: &str) -> Result<u64> {
    match field(json, name)? {
        Json::Int(n) => u64::try_from(*n).map_err(|_| wrong(name)),
        _ => Err(wrong(name)),
    }
}

fn list<T>(json: &Json, name: &str, item: impl Fn(&Json) -> Option<T>) -> Result<Vec<T>> {
    match field(json, name)? {
        Json::Arr(items) => items.iter().map(|i| item(i).ok_or_else(|| wrong(name))).collect(),
        _ => Err(wrong(name)),
    }
}

fn string(json: &Json) -> Option<String> {
    match json {
        Json::Str(s) => Some(s.clone()),
        _ => None,
    }
}

fn milliseconds(json: &Json) -> Option<f64> {
    match json {
        Json::Int(n) => Some(*n as f64),
        Json::Float(f) => Some(*f),
        _ => None,
    }
}

fn parse_profile(json: &Json) -> Result<CompressionProfile> {
    use CompressionProfile::{Balanced, Fast, Max, None as Uncompressed};
    let name = text(json, "profile")?;
    let mut all = [Balanced, Max, Fast, Uncompressed].into_iter();
    all.find(|p| profile_name(*p) == name).ok_or_else(|| wrong("profile"))
}

impl OptimizePlan {
    /// True if at least one table gets a new layout.
    pub fn changes_layout(&self) -> bool {
        self.tables.iter().any(|t| t.proposed.is_some())
    }

    /// Estimated bytes that the rewrite needs beside the original file: the new file, the sort
    /// files, and a checkpoint of the WAL.
    pub fn scratch_bytes(&self) -> u64 {
        self.predicted_file_bytes.saturating_add(self.sort_bytes).saturating_add(self.wal_bytes)
    }

    pub fn to_json(&self) -> String {
        let tables = json_list(&self.tables, |t| {
            format!(
                "{{\"table\":{},\"live_rows\":{},\"sampled_rows\":{},\"current\":{{\"key\":{},\"profile\":{},\"bytes\":{},\"ms\":{},\"sample_ms\":{}}},\"proposed\":{},\"reason\":{},\"candidates\":{}}}",
                quoted(&t.table),
                t.live_rows,
                t.sampled_rows,
                key_json(&t.current_key),
                or_null(t.current_profile, |p| quoted(profile_name(p))),
                t.stored_bytes,
                ms_json(&t.current_ms),
                ms_json(&t.current_sample_ms),
                or_null(t.proposed.as_ref(), |l| format!(
                    "{{{},\"bytes\":{},\"ms\":{}}}",
                    layout_json(l),
                    t.predicted_bytes,
                    ms_json(&t.predicted_ms)
                )),
                quoted(&t.reason),
                json_list(&t.candidates, |c| format!(
                    "{{{},\"bytes\":{},\"sample_ms\":{}}}",
                    layout_json(&c.layout),
                    c.bytes,
                    ms_json(&c.sample_ms)
                ))
            )
        });
        format!(
            "{{\"optimize_version\":{},\"target\":\"{}\",\"queries\":{},\"page_rows\":{},\"source\":{{\"generation\":{},\"catalog_crc32\":{},\"wal_bytes\":{}}},\"file_bytes\":{},\"predicted_file_bytes\":{},\"sort_bytes\":{},\"scratch_bytes\":{},\"free_bytes\":{},\"tables\":{},\"planning_ms\":{}}}",
            PLAN_VERSION,
            self.target.as_str(),
            json_list(&self.queries, |q| quoted(q)),
            self.page_rows,
            self.generation,
            self.catalog_crc32,
            self.wal_bytes,
            self.file_bytes,
            self.predicted_file_bytes,
            self.sort_bytes,
            self.scratch_bytes(),
            or_null(self.free_bytes, |b| b.to_string()),
            tables,
            self.planning_ms
        )
    }

    /// Reads a plan that `to_json` wrote, without its candidates.
    pub fn from_json(json: &str) -> Result<Self> {
        let json = Json::parse(json)?;
        let version = number(&json, "optimize_version")?;
        if version != u64::from(PLAN_VERSION) {
            return Err(Error::InvalidData(format!(
                "Unsupported plan version {} (expected {})",
                version, PLAN_VERSION
            )));
        }
        let source = field(&json, "source")?;
        let tables = match field(&json, "tables")? {
            Json::Arr(tables) => tables.iter().map(TablePlan::from_json).collect::<Result<_>>()?,
            _ => return Err(wrong("tables")),
        };
        Ok(OptimizePlan {
            target: Target::parse(&text(&json, "target")?)?,
            queries: list(&json, "queries", string)?,
            page_rows: usize::try_from(number(&json, "page_rows")?).map_err(|_| wrong("page_rows"))?,
            generation: number(source, "generation")?,
            catalog_crc32: u32::try_from(number(source, "catalog_crc32")?)
                .map_err(|_| wrong("catalog_crc32"))?,
            wal_bytes: number(source, "wal_bytes")?,
            file_bytes: number(&json, "file_bytes")?,
            predicted_file_bytes: number(&json, "predicted_file_bytes")?,
            sort_bytes: number(&json, "sort_bytes")?,
            free_bytes: match field(&json, "free_bytes")? {
                Json::Null => None,
                _ => Some(number(&json, "free_bytes")?),
            },
            tables,
            planning_ms: number(&json, "planning_ms")?,
        })
    }
}

impl TablePlan {
    fn from_json(json: &Json) -> Result<Self> {
        let current = field(json, "current")?;
        let stored_bytes = number(current, "bytes")?;
        let current_ms = list(current, "ms", milliseconds)?;
        let (proposed, predicted_bytes, predicted_ms) = match field(json, "proposed")? {
            Json::Null => (None, stored_bytes, current_ms.clone()),
            new => (
                Some(Layout { key: list(new, "key", string)?, profile: parse_profile(new)? }),
                number(new, "bytes")?,
                list(new, "ms", milliseconds)?,
            ),
        };
        Ok(TablePlan {
            table: text(json, "table")?,
            live_rows: number(json, "live_rows")?,
            sampled_rows: number(json, "sampled_rows")?,
            current_key: list(current, "key", string)?,
            current_profile: match field(current, "profile")? {
                Json::Null => None,
                _ => Some(parse_profile(current)?),
            },
            stored_bytes,
            current_ms,
            proposed,
            reason: text(json, "reason")?,
            predicted_bytes,
            predicted_ms,
            current_sample_ms: list(current, "sample_ms", milliseconds)?,
            candidates: Vec::new(),
        })
    }
}

fn key_label(key: &[String]) -> String {
    if key.is_empty() {
        return "rowid order".into();
    }
    let key: Vec<String> = key.iter().map(|c| printable(c)).collect();
    format!("({})", key.join(", "))
}

fn percent(new: f64, old: f64) -> String {
    format!("{:+.1}%", 100.0 * (new / old.max(f64::MIN_POSITIVE) - 1.0))
}

impl fmt::Display for OptimizePlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Plan for target {}, generation {}", self.target.as_str(), self.generation)?;
        for t in &self.tables {
            let change = if t.proposed.is_some() { "rewrite" } else { "keep" };
            write!(f, "\n\n{}: {}. {}", printable(&t.table), change, printable(&t.reason))?;
            write!(
                f,
                "\n  now       {}, {} profile, {} bytes",
                key_label(&t.current_key),
                t.current_profile.map_or("mixed or unknown", profile_name),
                t.stored_bytes
            )?;
            if let Some(new) = &t.proposed {
                write!(
                    f,
                    "\n  proposed  {}, {} profile, about {} bytes",
                    key_label(&new.key),
                    profile_name(new.profile),
                    t.predicted_bytes
                )?;
            }
            for ((query, now), new) in self.queries.iter().zip(&t.current_ms).zip(&t.predicted_ms) {
                write!(f, "\n  {:.2} ms now", now)?;
                if t.proposed.is_some() {
                    write!(f, ", about {:.2} ms predicted", new)?;
                }
                write!(f, ": {}", printable(query))?;
            }
            if !t.candidates.is_empty() {
                write!(f, "\n  Tried on {} of {} rows:", t.sampled_rows, t.live_rows)?;
            }
            for c in &t.candidates {
                write!(
                    f,
                    "\n    {:>12} bytes  {:<8}  {}",
                    c.bytes,
                    profile_name(c.layout.profile),
                    key_label(&c.layout.key)
                )?;
                if !c.sample_ms.is_empty() {
                    let time = percent(total(&c.sample_ms), total(&t.current_sample_ms));
                    write!(f, ", workload time {}", time)?;
                }
            }
        }
        write!(f, "\n\nFile: {} bytes now, about {} after.", self.file_bytes, self.predicted_file_bytes)?;
        if self.changes_layout() {
            write!(f, "\nThe rewrite needs about {} free bytes beside the database", self.scratch_bytes())?;
            match self.free_bytes {
                Some(free) => write!(f, ", and the volume has {}.", free)?,
                None => write!(f, ". This platform does not report free space.")?,
            }
            write!(f, "\nIt encodes the tables marked rewrite again and copies the stored bytes of all others.")?;
            write!(f, "\nRows inserted later use the profile of their own connection, not the planned one.")?;
        }
        if self.queries.is_empty() {
            write!(f, "\nNo query was given, so the plan says nothing about query speed.")?;
        }
        write!(f, "\nPlanned in {} ms. Nothing was changed.", self.planning_ms)
    }
}

impl OptimizeReport {
    pub fn to_json(&self) -> String {
        format!(
            "{{\"rewritten\":{},\"queries\":{},\"tables\":{},\"file_bytes\":{{\"before\":{},\"predicted\":{},\"after\":{}}},\"elapsed_ms\":{}}}",
            self.rewritten,
            json_list(&self.queries, |q| quoted(q)),
            json_list(&self.tables, |t| format!(
                "{{\"table\":{},{},\"bytes\":{{\"before\":{},\"predicted\":{},\"after\":{}}},\"ms\":{{\"before\":{},\"predicted\":{},\"after\":{}}}}}",
                quoted(&t.table),
                layout_json(&t.layout),
                t.bytes_before,
                t.bytes_predicted,
                t.bytes_after,
                ms_json(&t.ms_before),
                ms_json(&t.ms_predicted),
                ms_json(&t.ms_after)
            )),
            self.file_bytes_before,
            self.file_bytes_predicted,
            self.file_bytes_after,
            self.elapsed_ms
        )
    }
}

impl fmt::Display for OptimizeReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.rewritten {
            return write!(f, "Nothing to do: every planned table already has its layout.");
        }
        for t in &self.tables {
            write!(
                f,
                "{}: {}, {} profile\n  bytes: {} before, {} predicted, {} achieved ({})\n",
                printable(&t.table),
                key_label(&t.layout.key),
                profile_name(t.layout.profile),
                t.bytes_before,
                t.bytes_predicted,
                t.bytes_after,
                percent(t.bytes_after as f64, t.bytes_before as f64)
            )?;
            for (i, query) in self.queries.iter().enumerate().take(t.ms_after.len()) {
                writeln!(
                    f,
                    "  ms: {:.2} before, {:.2} predicted, {:.2} achieved ({}): {}",
                    t.ms_before[i],
                    t.ms_predicted.get(i).copied().unwrap_or(f64::NAN),
                    t.ms_after[i],
                    percent(t.ms_after[i], t.ms_before[i]),
                    printable(query)
                )?;
            }
        }
        write!(
            f,
            "File: {} bytes before, {} predicted, {} achieved ({}). Took {} ms.",
            self.file_bytes_before,
            self.file_bytes_predicted,
            self.file_bytes_after,
            percent(self.file_bytes_after as f64, self.file_bytes_before as f64),
            self.elapsed_ms
        )
    }
}

#[cfg(test)]
#[path = "optimize_tests.rs"]
mod tests;
