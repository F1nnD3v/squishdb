pub mod advise;
mod aggregate;
pub mod analyze;
#[cfg(feature = "arrow")]
pub mod arrow_io;
mod backup;
mod buffers;
pub mod cache;
pub mod check;
pub mod csv_io;
mod disk_space;
pub mod encoding;
mod export_file;
mod fault;
#[cfg(test)]
mod fault_tests;
pub mod ffi;
#[cfg(test)]
mod import_tests;
pub mod index;
#[allow(static_mut_refs, dead_code)]
pub mod keep;
mod join_columns;
mod join_scan;
mod join_stats;
pub mod lock;
mod memory;
pub mod mvcc;
pub mod optimize;
pub mod parallel;
pub mod pax;
mod retention;
pub mod rpc;
mod scan;
pub mod shared;
pub mod sql;
pub mod sqlite_import;
pub mod storage;
mod stored_size;
mod stream_load;
mod top_rows;
pub mod types;
mod vacuum;
pub mod vector;
pub mod wal;

pub use check::{check_database, CheckCounts, CheckFinding, CheckOutcome, CheckReport};
pub use analyze::{
    analyze_database, analyze_database_with_advice, AnalyzeProblem, AnalyzeReport, CodecUse,
    ColumnCost, IndexCost, LogicalBytes, TableCost,
};
pub use csv_io::{export_csv, export_csv_file, import_csv, CsvOptions, ImportReport};
pub use mvcc::{MvccConnection, SharedDatabase};
pub use sqlite_import::{
    migrate_sqlite, migrate_sqlite_verified, MigrateOptions, MigrationReport, TableVerification,
    VerifiedMigration, VerifyOutcome,
};

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};

use crate::aggregate::Plan;
use crate::cache::PageCache;
use crate::index::{
    cmp_key_tuple, hash_key_tuple, hash_value, BTreeLeafEntry, BTreeScanSpec, IndexBlockCache,
    IndexEntry, IndexKind, RangeBound, INDEX_BLOCK_ENTRIES,
};
use crate::lock::OsFileLock;
use crate::memory::{Held, MemoryBudget};
use crate::parallel::ParallelPool;
use crate::pax::{encode_column_pages, encode_pax_pages, ColumnPage, CompressionProfile, DEFAULT_PAGE_ROWS};
use crate::shared::{HotRows, Shared};
use crate::sql::{
    eval_bool, eval_expr_fast, execute_statement, extract_column_predicates, keeps_row,
    format_expr, page_might_match, parse_expr_str, parse_sql, parse_sql_with_params,
    ColumnPredicates, EvalSchema, Expr,
};
use crate::storage::{
    read_pax_page_from_file, Catalog, PageReader, StorageFile, TableEntry,
    FORMAT_VERSION,
};
use crate::stored_size::ColumnTries;
use crate::types::{
    CheckConstraint, ColumnDef, ColumnType, Error, FkAction, ForeignKeyDef, Result, Row, TableSchema, Value,
};
use crate::vector::{
    ColumnBatch, ColumnVector, TypedGroups, VecAggKind, VecFilter, VecGroupKey, VectorGroupTable,
};
use crate::wal::{WalFile, WalFrame, WalOp};

#[derive(Debug, Clone)]
pub struct DbOptions {
    /// Rows per page. 0 means the default, as in the C and Python bindings.
    pub page_rows: usize,
    pub compression: CompressionProfile,
    /// When true, fsyncs WAL on every commit (SQLite FULL synchronous mode).
    pub sync_wal: bool,
    /// Automatically checkpoint when total buffered hot rows across tables reaches this limit.
    pub auto_checkpoint_rows: usize,
    /// Number of decoded PAX pages kept in the in-memory LRU cache.
    /// Point lookups cache decoded columns instead, up to 8 columns or 1 MiB per page of this number,
    /// whichever is more. Scans that use columns keep up to 1 MiB per page of this number in
    /// decompressed column chunks.
    pub cache_pages: usize,
    /// Number of decoded on-disk index leaf blocks kept in the LRU index cache.
    pub index_cache_blocks: usize,
    /// Parallel worker threads (0 = auto-detect up to 8 cores, 1 = single-threaded).
    pub parallel_workers: usize,
    /// Estimated bytes of working memory that the statements of one handle may use. A statement
    /// that needs more fails with `Error::MemoryLimit`. The process uses more than this.
    pub memory_limit: Option<usize>,
}

impl DbOptions {
    fn use_defaults_for_zero(&mut self) {
        if self.page_rows == 0 {
            self.page_rows = DEFAULT_PAGE_ROWS;
        }
    }
}

impl Default for DbOptions {
    fn default() -> Self {
        DbOptions {
            page_rows: DEFAULT_PAGE_ROWS,
            compression: CompressionProfile::Balanced,
            sync_wal: false,
            auto_checkpoint_rows: DEFAULT_PAGE_ROWS * 2,
            cache_pages: 64,
            index_cache_blocks: 64,
            parallel_workers: 0,
            memory_limit: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum QueryResult {
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    Affected(usize),
    Message(String),
}

#[derive(Debug, Clone, Default)]
pub struct ScanMetrics {
    pub total_pages: usize,
    pub pruned_by_index: usize,
    pub pruned_by_zonemap: usize,
    pub pruned_by_bloom: usize,
    pub pages_scanned: usize,
    pub cache_hits: usize,
    pub index_used: Option<String>,
    pub index_blocks_read: usize,
    pub parallel_workers: usize,
}

#[derive(Debug, Clone)]
pub struct TableStats {
    pub name: String,
    pub live_rows: u64,
    pub deleted_slots: u64,
    pub hot_buffer_rows: u64,
    pub page_count: usize,
    pub raw_pax_bytes: u64,
    pub stored_pax_bytes: u64,
    pub cluster_by: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DbStats {
    pub db_file_bytes: u64,
    pub wal_file_bytes: u64,
    pub catalog_stored_bytes: u64,
    pub catalog_raw_bytes: u64,
    pub generation: u64,
    pub index_count: usize,
    pub index_disk_bytes: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub index_cache_hits: u64,
    pub index_cache_misses: u64,
    pub read_only: bool,
    pub tables: Vec<TableStats>,
}

impl DbStats {
    pub fn format_report(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!(
            "SquishDB Stats (gen={}, mode={}):\n  DB file:  {} bytes\n  WAL file: {} bytes\n  Catalog:  {} bytes (raw {} bytes)\n  Indexes:  {} ({} bytes paged on disk | idx cache: {} hits / {} misses)\n  Page LRU: {} hits / {} misses\n",
            self.generation,
            if self.read_only { "RO/shared" } else { "RW/exclusive" },
            self.db_file_bytes,
            self.wal_file_bytes,
            self.catalog_stored_bytes,
            self.catalog_raw_bytes,
            self.index_count,
            self.index_disk_bytes,
            self.index_cache_hits,
            self.index_cache_misses,
            self.cache_hits,
            self.cache_misses
        ));
        for t in &self.tables {
            let ratio = if t.stored_pax_bytes > 0 {
                (t.raw_pax_bytes as f64) / (t.stored_pax_bytes as f64)
            } else {
                1.0
            };
            let cluster = if t.cluster_by.is_empty() {
                String::new()
            } else {
                format!(", cluster_by=({})", t.cluster_by.join(","))
            };
            s.push_str(&format!(
                "  Table '{}': {} live rows ({} hot, {} deleted), {} pages, PAX raw={} B -> stored={} B ({:.2}x{})\n",
                t.name,
                t.live_rows,
                t.hot_buffer_rows,
                t.deleted_slots,
                t.page_count,
                t.raw_pax_bytes,
                t.stored_pax_bytes,
                ratio,
                cluster
            ));
        }
        s
    }

    pub fn to_json(&self) -> String {
        fn esc(s: &str) -> String {
            let mut out = String::with_capacity(s.len() + 2);
            out.push('"');
            for ch in s.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        }
        let mut s = format!(
            "{{\"db_file_bytes\":{},\"wal_file_bytes\":{},\"catalog_stored_bytes\":{},\"catalog_raw_bytes\":{},\"generation\":{},\"index_count\":{},\"index_disk_bytes\":{},\"cache_hits\":{},\"cache_misses\":{},\"index_cache_hits\":{},\"index_cache_misses\":{},\"read_only\":{},\"tables\":[",
            self.db_file_bytes,
            self.wal_file_bytes,
            self.catalog_stored_bytes,
            self.catalog_raw_bytes,
            self.generation,
            self.index_count,
            self.index_disk_bytes,
            self.cache_hits,
            self.cache_misses,
            self.index_cache_hits,
            self.index_cache_misses,
            self.read_only
        );
        for (i, t) in self.tables.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            let ratio = if t.stored_pax_bytes > 0 {
                (t.raw_pax_bytes as f64) / (t.stored_pax_bytes as f64)
            } else {
                1.0
            };
            s.push_str(&format!(
                "{{\"name\":{},\"live_rows\":{},\"deleted_slots\":{},\"hot_buffer_rows\":{},\"page_count\":{},\"raw_pax_bytes\":{},\"stored_pax_bytes\":{},\"compression_ratio\":{:.4},\"cluster_by\":[",
                esc(&t.name),
                t.live_rows,
                t.deleted_slots,
                t.hot_buffer_rows,
                t.page_count,
                t.raw_pax_bytes,
                t.stored_pax_bytes,
                ratio
            ));
            for (j, cb) in t.cluster_by.iter().enumerate() {
                if j > 0 {
                    s.push(',');
                }
                s.push_str(&esc(cb));
            }
            s.push_str("]}");
        }
        s.push_str("]}");
        s
    }
}

/// Buffered rows by lowercase table name.
type HotBuffers = Shared<HashMap<String, HotRows>>;

struct SavepointState {
    name: String,
    snapshot_catalog: Shared<Catalog>,
    snapshot_hot: HotBuffers,
    wal_ops_len: usize,
    /// `TxState::memory` when the savepoint began.
    tx_bytes: usize,
    /// The copy in `snapshot_hot`.
    _memory: Held,
}

struct TxState {
    snapshot_catalog: Shared<Catalog>,
    snapshot_hot: HotBuffers,
    pending_wal_ops: Vec<WalOp>,
    savepoints: Vec<SavepointState>,
    implicit_savepoint_tx: bool,
    /// `bulk_insert` writes pages that only the closing checkpoint publishes.
    staged_import: bool,
    /// Rows and row ids that wait for COMMIT.
    memory: Held,
}

pub struct Database {
    path: PathBuf,
    read_only: bool,
    mvcc_sandbox: bool,
    mvcc_managed: bool,
    storage: StorageFile,
    wal: WalFile,
    catalog: Shared<Catalog>,
    hot_buffers: HotBuffers,
    cache: PageCache,
    index_cache: IndexBlockCache,
    options: DbOptions,
    memory: MemoryBudget,
    /// Estimated bytes that `bulk_insert` added to the hot buffers since it last wrote pages.
    bulk_bytes: usize,
    pool: ParallelPool,
    foreign_keys_enabled: bool,
    active_tx: Option<TxState>,
    next_internal_sp: u64,
    dirty: bool,
    stmt_now: Option<std::time::SystemTime>,
    /// The running SELECT belongs to an EXPLAIN. Others skip the plan text of a point lookup.
    explain: bool,
    // Declared LAST so Rust drops `storage` and `wal` handles BEFORE releasing OS file locks.
    _mvcc_snap_lock: Option<OsFileLock>,
    _lock: Option<OsFileLock>,
}

/// Runs `f` on parts of `rows` on all workers. The results are in the order of the parts.
fn for_row_parts<T: Send, R: Send>(
    pool: &ParallelPool,
    rows: &mut [T],
    f: impl Fn(&mut [T]) -> R + Sync,
) -> Vec<R> {
    // Starting the workers takes longer than a pass over fewer rows.
    let part_rows = if rows.len() < 4096 { 4096 } else { 1024 };
    let parts: Vec<_> = rows.chunks_mut(part_rows).map(std::sync::Mutex::new).collect();
    pool.execute_each(&parts, |part| f(&mut part.lock().unwrap_or_else(|e| e.into_inner())))
}

pub fn sort_rows_by_cluster(schema: &TableSchema, rows: &mut [Row]) {
    rows.sort_by(cluster_cmp(schema));
}

/// Orders rows by the table's `CLUSTER BY` columns, then by rowid.
pub(crate) fn cluster_cmp(schema: &TableSchema) -> impl Fn(&Row, &Row) -> Ordering {
    let idxs: Vec<usize> = schema
        .cluster_by
        .iter()
        .filter_map(|c| schema.col_index(c))
        .collect();
    move |a, b| {
        for &ci in &idxs {
            let o = a.values[ci].sql_cmp(&b.values[ci]);
            if o != Ordering::Equal {
                return o;
            }
        }
        a.rowid.cmp(&b.rowid)
    }
}

impl Database {
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open_with_options(path, DbOptions::default())
    }

    /// Opens a read-only snapshot connection holding an OS-level **shared** lock.
    /// Multiple processes/handles can open read-only concurrently without blocking each other.
    pub fn open_readonly<P: AsRef<Path>>(path: P) -> Result<Self> {
        Ok(Self::open_readonly_with_wal_end(path.as_ref())?.0)
    }

    /// `open_readonly`, plus the WAL offset after the last frame that it read.
    fn open_readonly_with_wal_end(path: &Path) -> Result<(Self, u64)> {
        let path_buf = path.to_path_buf();
        let lock = OsFileLock::try_acquire(&path_buf, false)?;
        // Hold a shared snapshot lock on `<db>-mvcc.snap.lock` when accessible so a concurrent
        // `SharedDatabase::vacuum()` cannot replace `.sqdb` while this read-only handle is open.
        let snap_lock_path = {
            let mut os = path_buf.as_os_str().to_os_string();
            os.push("-mvcc.snap.lock");
            PathBuf::from(os)
        };
        let mvcc_snap_lock = match OsFileLock::try_acquire_path(snap_lock_path, &path_buf, false) {
            Ok(l) => Some(l),
            Err(Error::Busy(msg)) => return Err(Error::Busy(msg)),
            Err(_) => None, // Read-only directory without an existing snap lock file.
        };
        let (storage, catalog) = StorageFile::open_readonly(&path_buf)?;
        let mut wal = WalFile::open_readonly(&path_buf)?;
        let (frames, wal_end) = wal.read_frames_from(&storage.superblock, 0)?;
        let options = DbOptions::default();
        let pool = ParallelPool::new(options.parallel_workers);

        let mut db = Database {
            path: path_buf,
            read_only: true,
            mvcc_sandbox: false,
            mvcc_managed: false,
            storage,
            wal,
            catalog: catalog.into(),
            hot_buffers: HotBuffers::default(),
            cache: PageCache::new(options.cache_pages),
            index_cache: IndexBlockCache::new(options.index_cache_blocks),
            options,
            memory: MemoryBudget::default(),
            bulk_bytes: 0,
            pool,
            foreign_keys_enabled: true,
            active_tx: None,
            next_internal_sp: 0,
            // The base file lacks the replayed WAL frames, so `backup_to` must refuse.
            dirty: !frames.is_empty(),
            stmt_now: None,
            explain: false,
            _mvcc_snap_lock: mvcc_snap_lock,
            _lock: Some(lock),
        };

        if !frames.is_empty() {
            for frame in frames {
                for op in frame.ops {
                    db.apply_wal_op_in_memory(op)?;
                }
            }
        }
        Ok((db, wal_end))
    }

    pub fn open_with_options<P: AsRef<Path>>(path: P, mut options: DbOptions) -> Result<Self> {
        options.use_defaults_for_zero();
        let path_buf = path.as_ref().to_path_buf();
        let lock = OsFileLock::try_acquire(&path_buf, true)?;
        let (storage, catalog) = StorageFile::open(&path_buf)?;
        let mut wal = WalFile::open(&path_buf)?;
        let (frames, wal_offset) = wal.read_frames_from(&storage.superblock, 0)?;
        if frames.is_empty() && wal.file_len() > 0 {
            // All WAL frames were strictly older than current_gen (or corrupt); reset stale WAL.
            wal.truncate_to(0)?;
        } else if wal.file_len() > wal_offset {
            wal.truncate_to(wal_offset)?;
        }
        let cache_cap = options.cache_pages;
        let idx_cap = options.index_cache_blocks;
        let pool = ParallelPool::new(options.parallel_workers);
        let migrated = storage.migrated_from_version.is_some();

        let mut db = Database {
            path: path_buf,
            read_only: false,
            mvcc_sandbox: false,
            mvcc_managed: false,
            storage,
            wal,
            catalog: catalog.into(),
            hot_buffers: HotBuffers::default(),
            cache: PageCache::new(cache_cap),
            index_cache: IndexBlockCache::new(idx_cap),
            options,
            memory: MemoryBudget::default(),
            bulk_bytes: 0,
            pool,
            foreign_keys_enabled: true,
            active_tx: None,
            next_internal_sp: 0,
            dirty: migrated,
            stmt_now: None,
            explain: false,
            _mvcc_snap_lock: None,
            _lock: Some(lock),
        };

        if !frames.is_empty() {
            for frame in frames {
                for op in frame.ops {
                    db.apply_wal_op_in_memory(op)?;
                }
            }
            db.dirty = true;
        }
        // The replay above must not fail for lack of budget, because it restores committed rows.
        db.set_memory_limit(db.options.memory_limit);

        Ok(db)
    }

    /// Opens a writable canonical database handle coordinated by cross-process MVCC.
    /// Holds a **shared** OS lock on `<db>.lock` (so multiple `SharedDatabase` processes can
    /// open the same database simultaneously while excluding legacy single-writer `Database::open`),
    /// and skips unlocked checkpoint/WAL-removal in `Drop`.
    pub(crate) fn open_for_mvcc<P: AsRef<Path>>(
        path: P,
        mut options: DbOptions,
    ) -> Result<(Self, u64)> {
        options.use_defaults_for_zero();
        let path_buf = path.as_ref().to_path_buf();
        let lock = OsFileLock::try_acquire(&path_buf, false)?;
        let (storage, catalog) = StorageFile::open(&path_buf)?;
        let mut wal = WalFile::open(&path_buf)?;
        let (frames, wal_offset) = wal.read_frames_from(&storage.superblock, 0)?;
        // Keep frames older than the last checkpoint. Another process may hold an offset
        // behind them, and commits that reuse those bytes would look like a torn tail to it.
        if wal.file_len() > wal_offset {
            wal.truncate_to(wal_offset)?;
        }
        let cache_cap = options.cache_pages;
        let idx_cap = options.index_cache_blocks;
        let pool = ParallelPool::new(options.parallel_workers);
        let migrated = storage.migrated_from_version.is_some();

        let mut db = Database {
            path: path_buf,
            read_only: false,
            mvcc_sandbox: false,
            mvcc_managed: true,
            storage,
            wal,
            catalog: catalog.into(),
            hot_buffers: HotBuffers::default(),
            cache: PageCache::new(cache_cap),
            index_cache: IndexBlockCache::new(idx_cap),
            options,
            memory: MemoryBudget::default(),
            bulk_bytes: 0,
            pool,
            foreign_keys_enabled: true,
            active_tx: None,
            next_internal_sp: 0,
            dirty: migrated,
            stmt_now: None,
            explain: false,
            _mvcc_snap_lock: None,
            _lock: Some(lock),
        };

        if !frames.is_empty() {
            for frame in frames {
                for op in frame.ops {
                    db.apply_wal_op_in_memory(op)?;
                }
            }
            db.dirty = true;
        }
        // The replay above must not fail for lack of budget, because it restores committed rows.
        db.set_memory_limit(db.options.memory_limit);

        Ok((db, wal_offset))
    }

    pub(crate) fn close_idle_storage_handle(&mut self) {
        self.storage.close_idle_handle();
    }

    /// Refreshes an MVCC-managed canonical `Database` from disk after another process commits,
    /// checkpoints, or vacuums. Uses O(delta) WAL tail replay when superblock generation is unchanged.
    /// Only truncates a torn WAL tail when `allow_wal_truncate` is true (caller holds exclusive commit lock).
    pub(crate) fn sync_from_disk_mvcc(
        &mut self,
        wal_offset: &mut u64,
        force_reload: bool,
        allow_wal_truncate: bool,
    ) -> Result<()> {
        // Other connections already committed these changes, so no limit applies.
        let limit = self.memory.limit.take();
        let res = self.sync_from_disk_inner(wal_offset, force_reload, allow_wal_truncate);
        self.memory.limit = limit;
        res
    }

    fn sync_from_disk_inner(
        &mut self,
        wal_offset: &mut u64,
        force_reload: bool,
        allow_wal_truncate: bool,
    ) -> Result<()> {
        let disk_gen = StorageFile::read_latest_generation(&self.path)?;
        let cur_wal_len = self.wal.file_len();
        self.wal.cancel_rollback();
        if force_reload
            || self.storage.stopped
            || disk_gen != self.storage.superblock.generation
            || cur_wal_len < *wal_offset
        {
            let (storage, catalog) = StorageFile::open(&self.path)?;
            self.storage = storage;
            self.catalog = catalog.into();
            self.hot_buffers.clear();
            self.cache.clear();
            self.index_cache.clear();
            let (frames, new_off) = self
                .wal
                .read_frames_from(&self.storage.superblock, 0)?;
            self.replay_mvcc_frames(frames)?;
            *wal_offset = new_off;
            self.dirty = !self.hot_buffers.is_empty();
        } else if cur_wal_len > *wal_offset {
            let (frames, new_off) = self
                .wal
                .read_frames_from(&self.storage.superblock, *wal_offset)?;
            self.replay_mvcc_frames(frames)?;
            *wal_offset = new_off;
            if !self.hot_buffers.is_empty() {
                self.dirty = true;
            }
        }
        // Recovery stops at a torn frame, so a commit must never land behind one.
        if allow_wal_truncate && self.wal.file_len() > *wal_offset {
            self.wal.truncate_to(*wal_offset)?;
        }
        Ok(())
    }

    fn replay_mvcc_frames(&mut self, frames: Vec<WalFrame>) -> Result<()> {
        for op in frames.into_iter().flat_map(|f| f.ops) {
            if let Err(e) = self.apply_wal_op_in_memory(op) {
                // Part of the tail is applied. Reload from disk instead of applying it twice.
                self.storage.stopped = true;
                return Err(e);
            }
        }
        Ok(())
    }

    pub(crate) fn wal_file_len(&self) -> u64 {
        self.wal.file_len()
    }

    pub(crate) fn sync_wal_enabled(&self) -> bool {
        self.options.sync_wal
    }

    pub(crate) fn superblock_generation(&self) -> u64 {
        self.storage.superblock.generation
    }

    pub(crate) fn maybe_auto_checkpoint_mvcc(&mut self) {
        self.maybe_auto_checkpoint();
    }

    /// Returns the parts of a new MVCC snapshot. The catalog and buffered rows stay shared with
    /// this database until one side changes them (called by `SharedDatabase`).
    pub(crate) fn snapshot_for_mvcc(
        &self,
    ) -> (
        PathBuf,
        storage::Superblock,
        Shared<Catalog>,
        HotBuffers,
        DbOptions,
        bool,
    ) {
        (
            self.path.clone(),
            self.storage.superblock.clone(),
            self.catalog.clone(),
            self.hot_buffers.clone(),
            self.options.clone(),
            self.foreign_keys_enabled,
        )
    }

    /// Opens an isolated MVCC sandbox against immutable on-disk PAX pages (no OS lock,
    /// and skips redundant catalog decompression by reusing the snapshot superblock).
    pub(crate) fn from_mvcc_snapshot(
        path: PathBuf,
        superblock: storage::Superblock,
        catalog: Shared<Catalog>,
        hot_buffers: HotBuffers,
        options: DbOptions,
        foreign_keys_enabled: bool,
        read_only: bool,
    ) -> Result<Self> {
        let storage = StorageFile::open_data_handle_readonly(&path, superblock)?;
        let wal = WalFile::open_readonly(&path)?;
        let cache_cap = options.cache_pages;
        let idx_cap = options.index_cache_blocks;
        // Keep per-connection sandbox single-threaded by default to avoid oversubscribing CPU
        // when many MVCC client threads run concurrently.
        let pool = ParallelPool::new(1);
        let mut db = Database {
            path,
            read_only,
            mvcc_sandbox: true,
            mvcc_managed: false,
            storage,
            wal,
            catalog,
            hot_buffers,
            cache: PageCache::new(cache_cap),
            index_cache: IndexBlockCache::new(idx_cap),
            options,
            memory: MemoryBudget::default(),
            bulk_bytes: 0,
            pool,
            foreign_keys_enabled,
            active_tx: None,
            next_internal_sp: 0,
            dirty: false,
            stmt_now: None,
            explain: false,
            _mvcc_snap_lock: None,
            _lock: None,
        };
        db.set_memory_limit(db.options.memory_limit);
        Ok(db)
    }

    fn alloc_internal_savepoint(&mut self, tag: &str) -> String {
        self.next_internal_sp = self.next_internal_sp.wrapping_add(1);
        format!("__squish_internal_{}_{}", tag, self.next_internal_sp)
    }

    pub(crate) fn stmt_now(&self) -> Option<std::time::SystemTime> {
        self.stmt_now
    }

    pub(crate) fn set_stmt_now(
        &mut self,
        now: Option<std::time::SystemTime>,
    ) -> Option<std::time::SystemTime> {
        std::mem::replace(&mut self.stmt_now, now)
    }

    pub(crate) fn memory(&mut self) -> &mut MemoryBudget {
        &mut self.memory
    }

    pub(crate) fn take_tx_wal_ops(&mut self) -> Vec<WalOp> {
        self.active_tx
            .take()
            .map(|t| t.pending_wal_ops)
            .unwrap_or_default()
    }

    /// Atomically validates and applies a committing MVCC transaction's WAL ops onto the
    /// canonical committed database. `before_wal` receives the final ops (with any remapped
    /// auto-rowids) after validation and before the WAL append that commits them.
    pub(crate) fn apply_mvcc_commit_ops(
        &mut self,
        ops: Vec<WalOp>,
        before_wal: impl FnOnce(&[WalOp]) -> Result<()>,
    ) -> Result<()> {
        self.require_writable()?;
        if ops.is_empty() {
            return Ok(());
        }
        let saved_catalog = self.catalog.clone();
        let saved_hot = self.hot_buffers.clone();
        let saved_next_table_id = self.storage.superblock.next_table_id;

        let res: Result<()> = (|| {
            let mut applied = Vec::with_capacity(ops.len());
            let mut deleted_parent_tables: Vec<(String, Vec<Row>)> = Vec::new();
            let mut rowid_remap: HashMap<String, HashMap<i64, i64>> = HashMap::new();
            for op in ops {
                match op {
                    WalOp::CreateTable(schema) | WalOp::CreateTableV5(schema) => {
                        if self.find_table_idx(&schema.name).is_some() {
                            return Err(Error::Busy(format!(
                                "MVCC conflict: table '{}' already exists",
                                schema.name
                            )));
                        }
                        self.validate_table_constraints_ddl(&schema)?;
                        let mut s = schema;
                        s.id = self.storage.superblock.next_table_id;
                        self.storage.superblock.next_table_id += 1;
                        self.catalog.tables.push(TableEntry {
                            schema: s.clone(),
                            pages: Vec::new(),
                        }.into());
                        applied.push(WalOp::CreateTableV5(s));
                    }
                    WalOp::DropTable(name) => {
                        self.check_drop_table_fk(&name)?;
                        let idx = self
                            .find_table_idx(&name)
                            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", name)))?;
                        let canonical = self.catalog.tables[idx].schema.name.clone();
                        let key = canonical.to_ascii_lowercase();
                        for p in &self.catalog.tables[idx].pages {
                            self.cache.invalidate(p.page_id);
                        }
                        self.catalog.tables.remove(idx);
                        self.hot_buffers.remove(&key);
                        rowid_remap.remove(&key);
                        self.catalog
                            .indexes
                            .retain(|ix| !ix.table_name.eq_ignore_ascii_case(&canonical));
                        applied.push(WalOp::DropTable(canonical));
                    }
                    WalOp::InsertRows {
                        table_name,
                        mut rows,
                    } => {
                        let idx = self.find_table_idx(&table_name).ok_or_else(|| {
                            Error::Schema(format!("No such table: '{}'", table_name))
                        })?;
                        let schema = self.catalog.tables[idx].schema.clone();
                        let pk_col = schema.integer_pk_col();
                        let mut next_rowid = schema.next_rowid;
                        let key = schema.name.to_ascii_lowercase();
                        // For rowid-only tables (no explicit INTEGER PRIMARY KEY), re-assign
                        // colliding internal rowids so concurrent inserts both succeed cleanly,
                        // and record the remap so subsequent UPDATE/DELETE ops in the same tx
                        // target the remapped rowid rather than another transaction's row.
                        if pk_col.is_none() {
                            for r in &mut rows {
                                let orig_id = r.rowid;
                                if r.rowid < next_rowid {
                                    r.rowid = next_rowid;
                                    next_rowid = next_rowid.saturating_add(1);
                                    rowid_remap
                                        .entry(key.clone())
                                        .or_default()
                                        .insert(orig_id, r.rowid);
                                } else {
                                    next_rowid = r.rowid.saturating_add(1);
                                }
                            }
                        } else {
                            for r in &rows {
                                if r.rowid >= next_rowid {
                                    next_rowid = r.rowid.saturating_add(1);
                                }
                            }
                        }
                        self.check_row_constraints(&schema, &rows)?;
                        self.check_unique_constraints(&schema.name, &schema, &rows, None)?;
                        if self.foreign_keys_enabled {
                            self.check_foreign_keys_on_write(&schema, &rows)?;
                        }
                        self.catalog.tables[idx].schema.next_rowid = next_rowid;
                        self.hot_buffers
                            .entry(key)
                            .or_default()
                            .extend(rows.clone());
                        applied.push(WalOp::InsertRows {
                            table_name: schema.name,
                            rows,
                        });
                    }
                    WalOp::DeleteRowIds {
                        table_name,
                        mut rowids,
                    } => {
                        let idx = self.find_table_idx(&table_name).ok_or_else(|| {
                            Error::Schema(format!("No such table: '{}'", table_name))
                        })?;
                        let canonical = self.catalog.tables[idx].schema.name.clone();
                        let key = canonical.to_ascii_lowercase();
                        if let Some(map) = rowid_remap.get(&key) {
                            for id in &mut rowids {
                                if let Some(&mapped) = map.get(id) {
                                    *id = mapped;
                                }
                            }
                        }
                        let set: HashSet<i64> = rowids.iter().copied().collect();
                        let del_rows = if self.foreign_keys_enabled
                            && !self.find_referencing_fks(&canonical).is_empty()
                        {
                            self.fetch_rows_by_ids(&canonical, &set)?
                        } else {
                            Vec::new()
                        };
                        self.mark_rowids_deleted_in_memory(&canonical, &set)?;
                        if !del_rows.is_empty() {
                            deleted_parent_tables.push((canonical.clone(), del_rows));
                        }
                        applied.push(WalOp::DeleteRowIds {
                            table_name: canonical,
                            rowids,
                        });
                    }
                    WalOp::UpdateRows {
                        table_name,
                        mut rows,
                    } => {
                        let idx = self.find_table_idx(&table_name).ok_or_else(|| {
                            Error::Schema(format!("No such table: '{}'", table_name))
                        })?;
                        let schema = self.catalog.tables[idx].schema.clone();
                        let key = schema.name.to_ascii_lowercase();
                        if let Some(map) = rowid_remap.get(&key) {
                            for r in &mut rows {
                                if let Some(&mapped) = map.get(&r.rowid) {
                                    r.rowid = mapped;
                                }
                            }
                        }
                        let old_ids: HashSet<i64> = rows.iter().map(|r| r.rowid).collect();
                        let old_parent_rows = if self.foreign_keys_enabled
                            && !self.find_referencing_fks(&schema.name).is_empty()
                        {
                            self.fetch_rows_by_ids(&schema.name, &old_ids)?
                        } else {
                            Vec::new()
                        };
                        self.check_row_constraints(&schema, &rows)?;
                        self.check_unique_constraints(
                            &schema.name,
                            &schema,
                            &rows,
                            Some(&old_ids),
                        )?;
                        if self.foreign_keys_enabled {
                            self.check_foreign_keys_on_write(&schema, &rows)?;
                        }
                        self.mark_rowids_deleted_in_memory(&schema.name, &old_ids)?;
                        self.hot_buffers
                            .entry(key)
                            .or_default()
                            .extend(rows.clone());
                        if !old_parent_rows.is_empty() {
                            deleted_parent_tables.push((schema.name.clone(), old_parent_rows));
                        }
                        applied.push(WalOp::UpdateRows {
                            table_name: schema.name,
                            rows,
                        });
                    }
                    WalOp::CreateIndex {
                        name,
                        table_name,
                        column_name,
                    } => {
                        if self
                            .catalog
                            .indexes
                            .iter()
                            .any(|i| i.name.eq_ignore_ascii_case(&name))
                        {
                            return Err(Error::Busy(format!(
                                "MVCC conflict: index '{}' already exists",
                                name
                            )));
                        }
                        self.build_index_in_memory(
                            &name,
                            &table_name,
                            &[column_name.clone()],
                            &[false],
                            IndexKind::Hash,
                            false,
                        )?;
                        applied.push(WalOp::CreateIndex {
                            name,
                            table_name,
                            column_name,
                        });
                    }
                    WalOp::CreateIndexV5 {
                        name,
                        table_name,
                        columns,
                        desc,
                        kind,
                        unique,
                    } => {
                        if self
                            .catalog
                            .indexes
                            .iter()
                            .any(|i| i.name.eq_ignore_ascii_case(&name))
                        {
                            return Err(Error::Busy(format!(
                                "MVCC conflict: index '{}' already exists",
                                name
                            )));
                        }
                        self.build_index_in_memory(
                            &name,
                            &table_name,
                            &columns,
                            &desc,
                            kind,
                            unique,
                        )?;
                        applied.push(WalOp::CreateIndexV5 {
                            name,
                            table_name,
                            columns,
                            desc,
                            kind,
                            unique,
                        });
                    }
                    WalOp::DropIndex(name) => {
                        self.catalog
                            .indexes
                            .retain(|i| !i.name.eq_ignore_ascii_case(&name));
                        applied.push(WalOp::DropIndex(name));
                    }
                    WalOp::SetClusterBy {
                        table_name,
                        cluster_by,
                    } => {
                        if let Some(idx) = self.find_table_idx(&table_name) {
                            self.catalog.tables[idx].schema.cluster_by = cluster_by.clone();
                        }
                        applied.push(WalOp::SetClusterBy {
                            table_name,
                            cluster_by,
                        });
                    }
                    WalOp::AddColumn { table_name, column } => {
                        let idx = self.find_table_idx(&table_name).ok_or_else(|| {
                            Error::Schema(format!("No such table: '{}'", table_name))
                        })?;
                        if self.catalog.tables[idx]
                            .schema
                            .col_index(&column.name)
                            .is_some()
                        {
                            return Err(Error::Busy(format!(
                                "MVCC conflict: column '{}' already exists on '{}'",
                                column.name, table_name
                            )));
                        }
                        self.apply_wal_op_in_memory(WalOp::AddColumn {
                            table_name: table_name.clone(),
                            column: column.clone(),
                        })?;
                        applied.push(WalOp::AddColumn { table_name, column });
                    }
                    WalOp::AddColumnV5 {
                        table_name,
                        column,
                        check_constraints,
                        foreign_keys,
                    } => {
                        let idx = self.find_table_idx(&table_name).ok_or_else(|| {
                            Error::Schema(format!("No such table: '{}'", table_name))
                        })?;
                        if self.catalog.tables[idx]
                            .schema
                            .col_index(&column.name)
                            .is_some()
                        {
                            return Err(Error::Busy(format!(
                                "MVCC conflict: column '{}' already exists on '{}'",
                                column.name, table_name
                            )));
                        }
                        let mut candidate_schema = self.catalog.tables[idx].schema.clone();
                        candidate_schema.columns.push(column.clone());
                        candidate_schema
                            .check_constraints
                            .extend(check_constraints.clone());
                        candidate_schema
                            .foreign_keys
                            .extend(foreign_keys.clone());
                        self.validate_table_constraints_ddl(&candidate_schema)?;

                        let existing_rows = self.count_rows(&table_name)?;
                        let has_non_null_default = column
                            .default_value
                            .as_ref()
                            .is_some_and(|v| !v.is_null());
                        if column.not_null && !has_non_null_default && existing_rows > 0 {
                            return Err(Error::Schema(
                                "Cannot ADD COLUMN with NOT NULL and NULL/no DEFAULT to non-empty table"
                                    .into(),
                            ));
                        }
                        if self.foreign_keys_enabled && existing_rows > 0 && !foreign_keys.is_empty()
                        {
                            let mut existing = self.scan_all(&table_name)?;
                            let fill = column.default_value.clone().unwrap_or(Value::Null);
                            for r in &mut existing {
                                r.values.push(fill.clone());
                            }
                            self.check_foreign_keys_on_write(&candidate_schema, &existing)?;
                        }
                        self.apply_wal_op_in_memory(WalOp::AddColumnV5 {
                            table_name: table_name.clone(),
                            column: column.clone(),
                            check_constraints: check_constraints.clone(),
                            foreign_keys: foreign_keys.clone(),
                        })?;
                        applied.push(WalOp::AddColumnV5 {
                            table_name,
                            column,
                            check_constraints,
                            foreign_keys,
                        });
                    }
                    WalOp::DropColumn {
                        table_name,
                        column_name,
                    } => {
                        self.apply_drop_column_core(&table_name, &column_name, false)?;
                        applied.push(WalOp::DropColumn {
                            table_name,
                            column_name,
                        });
                    }
                    WalOp::RenameColumn {
                        table_name,
                        old_name,
                        new_name,
                    } => {
                        self.apply_rename_column_core(&table_name, &old_name, &new_name)?;
                        applied.push(WalOp::RenameColumn {
                            table_name,
                            old_name,
                            new_name,
                        });
                    }
                }
            }

            // Post-commit FK integrity check: verify no remaining child row (including one
            // inserted concurrently by another MVCC writer) still references a deleted/changed parent key.
            if self.foreign_keys_enabled {
                for (parent_tbl, del_rows) in &deleted_parent_tables {
                    self.verify_no_referencing_children(parent_tbl, del_rows)?;
                }
            }

            before_wal(&applied)?;
            self.wal.append_frame(
                self.storage.superblock.generation,
                &applied,
                self.options.sync_wal,
            )
        })();

        match res {
            Ok(()) => {
                self.dirty = true;
                Ok(())
            }
            Err(e) => {
                self.catalog = saved_catalog;
                self.hot_buffers = saved_hot;
                self.storage.superblock.next_table_id = saved_next_table_id;
                self.cache.clear();
                Err(e)
            }
        }
    }

    pub fn format_version(&self) -> u32 {
        self.storage.superblock.version
    }

    pub fn migrated_from_version(&self) -> Option<u32> {
        self.storage.migrated_from_version
    }

    /// Explicitly persists a forward format migration (e.g. v4 `SQSHDB04` -> v5 `SQSHDB05`)
    /// atomically via the inactive A/B superblock slot. Returns `true` if upgraded.
    pub fn upgrade_format(&mut self) -> Result<bool> {
        self.require_writable()?;
        if self.storage.superblock.version < FORMAT_VERSION
            || self.storage.migrated_from_version.is_some()
        {
            self.checkpoint()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Writes a v4-format superblock+catalog snapshot for format forward-migration tests.
    #[doc(hidden)]
    pub fn write_v4_snapshot_for_test(&mut self) -> Result<()> {
        self.require_writable()?;
        self.checkpoint()?;
        let profile = self.options.compression;
        self.storage
            .commit_catalog_v4_for_test(&self.catalog, profile)?;
        self.wal.truncate()?;
        self.dirty = false;
        Ok(())
    }

    pub fn set_foreign_keys_enabled(&mut self, enabled: bool) {
        self.foreign_keys_enabled = enabled;
    }

    pub fn foreign_keys_enabled(&self) -> bool {
        self.foreign_keys_enabled
    }

    pub fn set_parallel_workers(&mut self, workers: usize) {
        self.options.parallel_workers = workers;
        self.pool = ParallelPool::new(workers);
    }

    pub fn parallel_workers(&self) -> usize {
        self.pool.worker_count()
    }

    /// True after a storage error that left this handle out of step with the file.
    pub(crate) fn needs_reopen(&self) -> bool {
        self.storage.stopped
    }

    /// Changes `DbOptions.memory_limit` for the next statements. SQL has `SET memory_limit`.
    pub fn set_memory_limit(&mut self, limit: Option<usize>) {
        self.options.memory_limit = limit;
        self.memory.limit = limit;
        self.cache.set_max_bytes(limit.map(|l| l / 16));
        self.index_cache.set_max_bytes(limit.map(|l| l / 16));
    }

    pub fn memory_limit(&self) -> Option<usize> {
        self.options.memory_limit
    }

    /// Memory for rows on their way to the file. They are in the hot buffer, in a WAL operation,
    /// in the encoded WAL frame and in the copy that a checkpoint can go back to. The rows that
    /// the WAL already holds are in a hot buffer too, and in that copy.
    fn hold_write(&self, rows: &[Row]) -> Result<Held> {
        let mut held = self.memory.hold();
        held.add("Writing rows", || {
            4 * rows.iter().map(memory::row_bytes).sum::<usize>() + 2 * self.wal.file_len() as usize
        })?;
        Ok(held)
    }

    /// An open transaction holds `held` until it ends.
    fn keep_for_transaction(&mut self, held: Held) {
        if let Some(tx) = self.active_tx.as_mut() {
            tx.memory.absorb(held);
        }
    }

    fn require_writable(&self) -> Result<()> {
        if self.read_only {
            Err(Error::Sql("Database is opened read-only".into()))
        } else if self.storage.stopped {
            Err(self.storage.stopped_error())
        } else {
            Ok(())
        }
    }

    fn apply_wal_op_in_memory(&mut self, op: WalOp) -> Result<()> {
        match op {
            WalOp::CreateTable(schema) | WalOp::CreateTableV5(schema) => {
                if self.find_table_idx(&schema.name).is_none() {
                    if schema.id >= self.storage.superblock.next_table_id {
                        self.storage.superblock.next_table_id = schema.id + 1;
                    }
                    self.catalog.tables.push(TableEntry {
                        schema,
                        pages: Vec::new(),
                    }.into());
                }
            }
            WalOp::DropTable(name) => {
                if let Some(idx) = self.find_table_idx(&name) {
                    let canonical = self.catalog.tables[idx].schema.name.clone();
                    let key = canonical.to_ascii_lowercase();
                    self.catalog.tables.remove(idx);
                    self.hot_buffers.remove(&key);
                    self.catalog
                        .indexes
                        .retain(|ix| !ix.table_name.eq_ignore_ascii_case(&canonical));
                }
            }
            WalOp::InsertRows { table_name, rows } => {
                if let Some(idx) = self.find_table_idx(&table_name) {
                    let key = self.catalog.tables[idx].schema.name.to_ascii_lowercase();
                    let mut next_id = self.catalog.tables[idx].schema.next_rowid;
                    for r in &rows {
                        if r.rowid >= next_id {
                            next_id = r.rowid.saturating_add(1);
                        }
                    }
                    self.catalog.tables[idx].schema.next_rowid = next_id;
                    self.hot_buffers.entry(key).or_default().extend(rows);
                }
            }
            WalOp::DeleteRowIds { table_name, rowids } => {
                let set: HashSet<i64> = rowids.into_iter().collect();
                self.mark_rowids_deleted_in_memory(&table_name, &set)?;
            }
            WalOp::UpdateRows { table_name, rows } => {
                let set: HashSet<i64> = rows.iter().map(|r| r.rowid).collect();
                self.mark_rowids_deleted_in_memory(&table_name, &set)?;
                if let Some(idx) = self.find_table_idx(&table_name) {
                    let key = self.catalog.tables[idx].schema.name.to_ascii_lowercase();
                    self.hot_buffers.entry(key).or_default().extend(rows);
                }
            }
            WalOp::CreateIndex {
                name,
                table_name,
                column_name,
            } => {
                if !self
                    .catalog
                    .indexes
                    .iter()
                    .any(|i| i.name.eq_ignore_ascii_case(&name))
                {
                    self.build_index_in_memory(
                        &name,
                        &table_name,
                        &[column_name],
                        &[false],
                        IndexKind::Hash,
                        false,
                    )?;
                }
            }
            WalOp::CreateIndexV5 {
                name,
                table_name,
                columns,
                desc,
                kind,
                unique,
            } => {
                if !self
                    .catalog
                    .indexes
                    .iter()
                    .any(|i| i.name.eq_ignore_ascii_case(&name))
                {
                    self.build_index_in_memory(&name, &table_name, &columns, &desc, kind, unique)?;
                }
            }
            WalOp::DropIndex(name) => {
                self.catalog
                    .indexes
                    .retain(|i| !i.name.eq_ignore_ascii_case(&name));
            }
            WalOp::SetClusterBy {
                table_name,
                cluster_by,
            } => {
                if let Some(idx) = self.find_table_idx(&table_name) {
                    self.catalog.tables[idx].schema.cluster_by = cluster_by;
                }
            }
            WalOp::AddColumn { table_name, column } => {
                if let Some(idx) = self.find_table_idx(&table_name) {
                    if self.catalog.tables[idx]
                        .schema
                        .col_index(&column.name)
                        .is_none()
                    {
                        let fill = column.default_value.clone().unwrap_or(Value::Null);
                        let key = self.catalog.tables[idx].schema.name.to_ascii_lowercase();
                        self.catalog.tables[idx].schema.columns.push(column);
                        if let Some(hot) = self.hot_buffers.get_mut(&key) {
                            for r in hot.iter_mut() {
                                r.values.push(fill.clone());
                            }
                        }
                        self.cache.clear();
                    }
                }
            }
            WalOp::AddColumnV5 {
                table_name,
                column,
                check_constraints,
                foreign_keys,
            } => {
                if let Some(idx) = self.find_table_idx(&table_name) {
                    if self.catalog.tables[idx]
                        .schema
                        .col_index(&column.name)
                        .is_none()
                    {
                        let fill = column.default_value.clone().unwrap_or(Value::Null);
                        let key = self.catalog.tables[idx].schema.name.to_ascii_lowercase();
                        self.catalog.tables[idx].schema.columns.push(column);
                        self.catalog.tables[idx]
                            .schema
                            .check_constraints
                            .extend(check_constraints);
                        self.catalog.tables[idx]
                            .schema
                            .foreign_keys
                            .extend(foreign_keys);
                        if let Some(hot) = self.hot_buffers.get_mut(&key) {
                            for r in hot.iter_mut() {
                                r.values.push(fill.clone());
                            }
                        }
                        self.cache.clear();
                    }
                }
            }
            WalOp::DropColumn {
                table_name,
                column_name,
            } => {
                let _ = self.apply_drop_column_core(&table_name, &column_name, true)?;
            }
            WalOp::RenameColumn {
                table_name,
                old_name,
                new_name,
            } => {
                if self.find_table_idx(&table_name).is_some() {
                    self.apply_rename_column_core(&table_name, &old_name, &new_name)?;
                }
            }
        }
        Ok(())
    }

    fn find_table_idx(&self, name: &str) -> Option<usize> {
        self.catalog
            .tables
            .iter()
            .position(|t| t.schema.name.eq_ignore_ascii_case(name))
    }

    pub fn table_schema(&self, name: &str) -> Option<&TableSchema> {
        self.find_table_idx(name)
            .map(|i| &self.catalog.tables[i].schema)
    }

    pub fn table_names(&self) -> Vec<String> {
        self.catalog
            .tables
            .iter()
            .map(|t| t.schema.name.clone())
            .collect()
    }

    pub fn index_names(&self) -> Vec<String> {
        self.catalog
            .indexes
            .iter()
            .map(|i| i.name.clone())
            .collect()
    }

    pub fn execute(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let stmts = parse_sql(sql)?;
        let mut results = Vec::with_capacity(stmts.len());
        for stmt in stmts {
            results.push(execute_statement(self, stmt)?);
        }
        Ok(results)
    }

    pub fn execute_params(&mut self, sql: &str, params: &[Value]) -> Result<Vec<QueryResult>> {
        let stmts = parse_sql_with_params(sql, params)?;
        let mut results = Vec::with_capacity(stmts.len());
        for stmt in stmts {
            results.push(execute_statement(self, stmt)?);
        }
        Ok(results)
    }

    // ========================================================================
    // Transactions & Nested SAVEPOINTs
    // ========================================================================

    pub fn begin(&mut self) -> Result<()> {
        self.require_writable()?;
        if self.active_tx.is_some() {
            return Err(Error::Sql("Transaction already active".into()));
        }
        self.active_tx = Some(TxState {
            snapshot_catalog: self.catalog.clone(),
            snapshot_hot: self.hot_buffers.clone(),
            pending_wal_ops: Vec::new(),
            savepoints: Vec::new(),
            implicit_savepoint_tx: false,
            staged_import: false,
            memory: self.memory.hold(),
        });
        Ok(())
    }

    pub fn commit(&mut self) -> Result<()> {
        let tx = self
            .active_tx
            .take()
            .ok_or_else(|| Error::Sql("No active transaction".into()))?;
        if !tx.pending_wal_ops.is_empty() && !self.mvcc_sandbox {
            if let Err(e) = self.wal.append_frame(
                self.storage.superblock.generation,
                &tx.pending_wal_ops,
                self.options.sync_wal,
            ) {
                self.catalog = tx.snapshot_catalog;
                self.hot_buffers = tx.snapshot_hot;
                self.cache.clear();
                return Err(e);
            }
            self.dirty = true;
            self.maybe_auto_checkpoint();
        }
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<()> {
        let tx = self
            .active_tx
            .take()
            .ok_or_else(|| Error::Sql("No active transaction".into()))?;
        self.catalog = tx.snapshot_catalog;
        self.hot_buffers = tx.snapshot_hot;
        self.cache.clear();
        Ok(())
    }

    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        self.require_writable()?;
        if self.active_tx.is_none() {
            self.active_tx = Some(TxState {
                snapshot_catalog: self.catalog.clone(),
                snapshot_hot: self.hot_buffers.clone(),
                pending_wal_ops: Vec::new(),
                savepoints: Vec::new(),
                implicit_savepoint_tx: true,
                staged_import: false,
                memory: self.memory.hold(),
            });
        }
        let mut memory = self.memory.hold();
        let res = memory.add("The savepoint", || {
            self.hot_buffers.values().flat_map(|h| h.iter()).map(memory::row_bytes).sum()
        });
        if let Err(e) = res {
            if self.active_tx.as_ref().is_some_and(|t| t.implicit_savepoint_tx && t.savepoints.is_empty()) {
                self.active_tx = None;
            }
            return Err(e);
        }
        let cat_snap = self.catalog.clone();
        let hot_snap = self.hot_buffers.clone();
        let tx = self.active_tx.as_mut().unwrap();
        let wal_ops_len = tx.pending_wal_ops.len();
        tx.savepoints.push(SavepointState {
            name: name.to_string(),
            snapshot_catalog: cat_snap,
            snapshot_hot: hot_snap,
            wal_ops_len,
            tx_bytes: tx.memory.bytes(),
            _memory: memory,
        });
        Ok(())
    }

    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        let should_commit = {
            let tx = self
                .active_tx
                .as_mut()
                .ok_or_else(|| Error::Sql(format!("No such savepoint: '{}'", name)))?;
            let pos = tx
                .savepoints
                .iter()
                .rposition(|sp| sp.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| Error::Sql(format!("No such savepoint: '{}'", name)))?;
            tx.savepoints.truncate(pos);
            tx.implicit_savepoint_tx && tx.savepoints.is_empty()
        };
        if should_commit {
            self.commit()?;
        }
        Ok(())
    }

    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        let (cat_snap, hot_snap) = {
            let tx = self
                .active_tx
                .as_mut()
                .ok_or_else(|| Error::Sql(format!("No such savepoint: '{}'", name)))?;
            let pos = tx
                .savepoints
                .iter()
                .rposition(|sp| sp.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| Error::Sql(format!("No such savepoint: '{}'", name)))?;
            // Keep `pos` itself active on the stack (per SQL standard), discard inner savepoints.
            tx.savepoints.truncate(pos + 1);
            let sp = &tx.savepoints[pos];
            tx.pending_wal_ops.truncate(sp.wal_ops_len);
            tx.memory.shrink_to(sp.tx_bytes);
            (sp.snapshot_catalog.clone(), sp.snapshot_hot.clone())
        };
        self.catalog = cat_snap;
        self.hot_buffers = hot_snap;
        self.cache.clear();
        Ok(())
    }

    /// Runs a multi-batch import that keeps all of its changes or none.
    ///
    /// Without an active transaction, `bulk_insert` calls inside `load` write pages that no
    /// catalog on disk references, and one checkpoint publishes them. Inside a transaction,
    /// `load` runs under a private savepoint and the outer transaction decides the commit.
    ///
    /// shortcut: inside a transaction the rows stay in memory until commit, upgrade to staged
    /// pages once a WAL frame can reference them.
    #[doc(hidden)]
    pub fn import_atomically<T>(
        &mut self,
        load: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        Ok(self.import_staged(load, false)?.0)
    }

    /// `import_atomically` followed by a `VACUUM`, without encoding the rows twice.
    ///
    /// The rename of the `VACUUM` publishes the import. If the `VACUUM` fails before the rename,
    /// a checkpoint publishes the import and the `VACUUM` error is returned next to the result.
    #[doc(hidden)]
    pub fn import_atomically_compacted<T>(
        &mut self,
        load: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<(T, Option<Error>)> {
        self.import_staged(load, true)
    }

    fn import_staged<T>(
        &mut self,
        load: impl FnOnce(&mut Self) -> Result<T>,
        compact: bool,
    ) -> Result<(T, Option<Error>)> {
        if self.active_tx.is_some() {
            let sp = self.alloc_internal_savepoint("import");
            self.savepoint(&sp)?;
            let res = load(self);
            if res.is_err() {
                self.rollback_to_savepoint(&sp)?;
            }
            self.release_savepoint(&sp)?;
            // `VACUUM` refuses to run inside the outer transaction and reports that.
            return Ok((res?, compact.then(|| self.vacuum().err()).flatten()));
        }

        let was_dirty = self.dirty;
        let saved_bulk_bytes = self.bulk_bytes;
        let saved_sb = self.storage.superblock.clone();
        self.begin()?;
        if let Some(tx) = self.active_tx.as_mut() {
            tx.staged_import = true;
        }
        let out = match load(self) {
            Ok(out) => out,
            Err(e) => {
                self.rollback()?;
                // Nothing references the staged pages, so the next write can reuse their space.
                self.storage.superblock = saved_sb;
                self.dirty = was_dirty;
                self.bulk_bytes = saved_bulk_bytes;
                return Err(e);
            }
        };
        let tx = self.active_tx.take();
        let mut vacuum_error = None;
        if compact {
            match self.vacuum() {
                Ok(()) => return Ok((out, None)),
                // The rename took effect, so the old catalog no longer matches the file.
                Err(e) if self.storage.stopped => return Err(e),
                Err(e) => vacuum_error = Some(e),
            }
        }
        if let Err(e) = self.checkpoint() {
            // Keep the staged pages allocated. A failed superblock sync may still reach the disk.
            if let Some(tx) = tx {
                self.catalog = tx.snapshot_catalog;
                self.hot_buffers = tx.snapshot_hot;
            }
            self.dirty = was_dirty;
            self.bulk_bytes = saved_bulk_bytes;
            return Err(e);
        }
        Ok((out, vacuum_error))
    }

    pub fn has_savepoints(&self) -> bool {
        self.active_tx
            .as_ref()
            .map(|t| !t.savepoints.is_empty())
            .unwrap_or(false)
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty && !self.read_only
    }

    pub fn in_transaction(&self) -> bool {
        self.active_tx.is_some()
    }

    fn record_wal_op(&mut self, op: WalOp) -> Result<()> {
        self.record_wal_ops(vec![op])
    }

    fn record_wal_ops(&mut self, ops: Vec<WalOp>) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        if let Some(ref mut tx) = self.active_tx {
            tx.pending_wal_ops.extend(ops);
        } else if !self.mvcc_sandbox {
            self.wal.append_frame(
                self.storage.superblock.generation,
                &ops,
                self.options.sync_wal,
            )?;
            self.dirty = true;
            self.maybe_auto_checkpoint();
        }
        Ok(())
    }

    /// Copies the state that a DDL statement changes before its WAL append.
    /// Returns `None` inside a transaction, where `commit` restores the state.
    fn autocommit_snapshot(&self) -> Option<(Shared<Catalog>, HotBuffers)> {
        self.active_tx
            .is_none()
            .then(|| (self.catalog.clone(), self.hot_buffers.clone()))
    }

    fn record_ddl(
        &mut self,
        op: WalOp,
        before: Option<(Shared<Catalog>, HotBuffers)>,
    ) -> Result<()> {
        let res = self.record_wal_op(op);
        if let (Err(_), Some((catalog, hot))) = (&res, before) {
            self.catalog = catalog;
            self.hot_buffers = hot;
            self.cache.clear();
        }
        res
    }

    fn total_hot_rows(&self) -> usize {
        self.hot_buffers.values().map(|v| v.len()).sum()
    }

    /// Runs after a commit is in the WAL, so a failed checkpoint must not fail the commit.
    /// The rows stay in the WAL and the next commit or `checkpoint` call tries again.
    fn maybe_auto_checkpoint(&mut self) {
        if !self.mvcc_sandbox
            && self.active_tx.is_none()
            && (self.total_hot_rows() >= self.options.auto_checkpoint_rows
                || self.memory.limit.is_some_and(|l| self.wal.file_len() >= l as u64 / 8))
        {
            // `Error::MemoryLimit` included: writes fail once the WAL is too large to buffer, and an
            // explicit CHECKPOINT reports the error.
            let _ = self.checkpoint();
        }
    }

    // ========================================================================
    // DDL: Tables, CHECK & FOREIGN KEY validation, Schema Evolution, Indexes
    // ========================================================================

    pub fn create_table(&mut self, name: &str, columns: Vec<ColumnDef>) -> Result<()> {
        self.create_table_full(name, columns, Vec::new(), Vec::new(), Vec::new())
    }

    pub fn create_table_clustered(
        &mut self,
        name: &str,
        columns: Vec<ColumnDef>,
        cluster_by: Vec<String>,
    ) -> Result<()> {
        self.create_table_full(name, columns, cluster_by, Vec::new(), Vec::new())
    }

    fn validate_table_constraints_ddl(&self, schema: &TableSchema) -> Result<()> {
        // Validate CHECK expressions parse and only reference valid columns
        let dummy_row = Row {
            rowid: 0,
            values: vec![Value::Null; schema.columns.len()],
        };
        for chk in &schema.check_constraints {
            let expr = parse_expr_str(&chk.expr_sql)?;
            let _ = format_expr(&expr)?;
            let _ = eval_bool(&expr, schema, Some(&dummy_row))?;
        }
        // Validate FOREIGN KEY targets
        for fk in &schema.foreign_keys {
            for col in &fk.columns {
                if schema.col_index(col).is_none() {
                    return Err(Error::Schema(format!(
                        "FOREIGN KEY column '{}' does not exist on table '{}'",
                        col, schema.name
                    )));
                }
            }
            let parent_schema: &TableSchema = if fk.ref_table.eq_ignore_ascii_case(&schema.name) {
                schema
            } else {
                self.table_schema(&fk.ref_table).ok_or_else(|| {
                    Error::Schema(format!(
                        "FOREIGN KEY references unknown parent table '{}'",
                        fk.ref_table
                    ))
                })?
            };
            if fk.ref_columns.is_empty() {
                if fk.columns.len() != 1 {
                    return Err(Error::Schema(format!(
                        "FOREIGN KEY on '{}' must specify parent columns when referencing >1 columns",
                        schema.name
                    )));
                }
                if !parent_schema.columns.iter().any(|c| c.primary_key) {
                    return Err(Error::Schema(format!(
                        "Referenced table '{}' has no PRIMARY KEY for implicit FOREIGN KEY",
                        parent_schema.name
                    )));
                }
            } else {
                if fk.columns.len() != fk.ref_columns.len() {
                    return Err(Error::Schema(format!(
                        "FOREIGN KEY column count mismatch ({} vs {}) on table '{}'",
                        fk.columns.len(),
                        fk.ref_columns.len(),
                        schema.name
                    )));
                }
                for rc in &fk.ref_columns {
                    if parent_schema.col_index(rc).is_none() {
                        return Err(Error::Schema(format!(
                            "FOREIGN KEY references unknown column '{}.{}'",
                            parent_schema.name, rc
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn create_table_full(
        &mut self,
        name: &str,
        mut columns: Vec<ColumnDef>,
        cluster_by: Vec<String>,
        check_constraints: Vec<CheckConstraint>,
        mut foreign_keys: Vec<ForeignKeyDef>,
    ) -> Result<()> {
        self.require_writable()?;
        if columns.is_empty() {
            return Err(Error::Schema("Table must have at least one column".into()));
        }
        if self.find_table_idx(name).is_some() {
            return Err(Error::Schema(format!("Table '{}' already exists", name)));
        }
        let mut seen_cols: HashSet<String> = HashSet::with_capacity(columns.len());
        let mut pk_count = 0usize;
        for c in &mut columns {
            let lower = c.name.to_ascii_lowercase();
            if !seen_cols.insert(lower) {
                return Err(Error::Schema(format!(
                    "Duplicate column '{}' in table '{}'",
                    c.name, name
                )));
            }
            if c.primary_key {
                pk_count += 1;
                if pk_count > 1 {
                    return Err(Error::Schema(format!(
                        "Table '{}' cannot have multiple PRIMARY KEY columns",
                        name
                    )));
                }
            }
            if let Some(ref dv) = c.default_value {
                c.default_value = Some(dv.coerce_for_column(c.col_type)?);
            }
        }
        for cb in &cluster_by {
            if !columns.iter().any(|c| c.name.eq_ignore_ascii_case(cb)) {
                return Err(Error::Schema(format!(
                    "Unknown CLUSTER BY column '{}' on table '{}'",
                    cb, name
                )));
            }
        }

        // Resolve implicit parent PK column when REFERENCES parent_table omits `(col)`
        for fk in &mut foreign_keys {
            if fk.ref_columns.is_empty() {
                let pk_name = if fk.ref_table.eq_ignore_ascii_case(name) {
                    columns
                        .iter()
                        .find(|c| c.primary_key)
                        .map(|c| c.name.clone())
                } else {
                    self.table_schema(&fk.ref_table).and_then(|ps| {
                        ps.columns
                            .iter()
                            .find(|c| c.primary_key)
                            .map(|c| c.name.clone())
                    })
                };
                if let Some(pk) = pk_name {
                    fk.ref_columns.push(pk);
                }
            }
        }

        let id = self.storage.superblock.next_table_id;
        let schema = TableSchema {
            id,
            name: name.to_string(),
            columns,
            next_rowid: 1,
            cluster_by,
            check_constraints,
            foreign_keys,
        };
        self.validate_table_constraints_ddl(&schema)?;

        let before = self.autocommit_snapshot();
        self.storage.superblock.next_table_id += 1;
        self.catalog.tables.push(TableEntry {
            schema: schema.clone(),
            pages: Vec::new(),
        }.into());
        let wal_op = if schema.check_constraints.is_empty() && schema.foreign_keys.is_empty() {
            WalOp::CreateTable(schema)
        } else {
            WalOp::CreateTableV5(schema)
        };
        self.record_ddl(wal_op, before)
    }

    pub fn add_column(&mut self, table_name: &str, column: ColumnDef) -> Result<()> {
        self.add_column_with_constraints(table_name, column, Vec::new(), Vec::new())
    }

    pub fn add_column_with_constraints(
        &mut self,
        table_name: &str,
        mut column: ColumnDef,
        check_constraints: Vec<CheckConstraint>,
        foreign_keys: Vec<ForeignKeyDef>,
    ) -> Result<()> {
        self.require_writable()?;
        let idx = self
            .find_table_idx(table_name)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table_name)))?;
        if self.catalog.tables[idx]
            .schema
            .col_index(&column.name)
            .is_some()
        {
            return Err(Error::Schema(format!(
                "Column '{}' already exists on '{}'",
                column.name, table_name
            )));
        }
        if let Some(ref dv) = column.default_value {
            column.default_value = Some(dv.coerce_for_column(column.col_type)?);
        }
        let existing_rows = self.count_rows(table_name)?;
        if column.primary_key
            && self.catalog.tables[idx]
                .schema
                .columns
                .iter()
                .any(|c| c.primary_key)
        {
            return Err(Error::Schema(format!(
                "Table '{}' already has a PRIMARY KEY column",
                table_name
            )));
        }
        if column.primary_key && existing_rows > 0 {
            return Err(Error::Schema(
                "Cannot ADD COLUMN with PRIMARY KEY to non-empty table".into(),
            ));
        }
        let has_non_null_default = column
            .default_value
            .as_ref()
            .is_some_and(|v| !v.is_null());
        if column.unique && has_non_null_default && existing_rows > 1 {
            return Err(Error::Schema(
                "Cannot ADD COLUMN with UNIQUE and non-NULL DEFAULT to table with >1 rows".into(),
            ));
        }
        if column.not_null && !has_non_null_default && existing_rows > 0 {
            return Err(Error::Schema(
                "Cannot ADD COLUMN with NOT NULL and no non-NULL DEFAULT to non-empty table".into(),
            ));
        }
        let mut foreign_keys = foreign_keys;
        let canonical_for_fk = self.catalog.tables[idx].schema.name.clone();
        for fk in &mut foreign_keys {
            if fk.ref_columns.is_empty() {
                let pk_name = if fk.ref_table.eq_ignore_ascii_case(&canonical_for_fk) {
                    self.catalog.tables[idx]
                        .schema
                        .columns
                        .iter()
                        .find(|c| c.primary_key)
                        .map(|c| c.name.clone())
                } else {
                    self.table_schema(&fk.ref_table).and_then(|ps| {
                        ps.columns
                            .iter()
                            .find(|c| c.primary_key)
                            .map(|c| c.name.clone())
                    })
                };
                if let Some(pk) = pk_name {
                    fk.ref_columns.push(pk);
                }
            }
        }

        let mut candidate_schema = self.catalog.tables[idx].schema.clone();
        candidate_schema.columns.push(column.clone());
        candidate_schema
            .check_constraints
            .extend(check_constraints.clone());
        candidate_schema.foreign_keys.extend(foreign_keys.clone());
        self.validate_table_constraints_ddl(&candidate_schema)?;

        let fill = column.default_value.clone().unwrap_or(Value::Null);
        let need_fk_backfill_check =
            self.foreign_keys_enabled && !foreign_keys.is_empty() && !fill.is_null();
        if existing_rows > 0 && (!check_constraints.is_empty() || need_fk_backfill_check) {
            // Verify backfilled rows satisfy the new CHECK and FOREIGN KEY constraints.
            let mut rows = self.scan_all(table_name)?;
            for r in &mut rows {
                r.values.push(fill.clone());
            }
            if !check_constraints.is_empty() {
                self.check_row_constraints(&candidate_schema, &rows)?;
            }
            if need_fk_backfill_check {
                let mut fk_only_schema = candidate_schema.clone();
                fk_only_schema.foreign_keys = foreign_keys.clone();
                self.check_foreign_keys_on_write(&fk_only_schema, &rows)?;
            }
        }

        let canonical = self.catalog.tables[idx].schema.name.clone();
        let key = canonical.to_ascii_lowercase();
        let before = self.autocommit_snapshot();
        self.catalog.tables[idx].schema = candidate_schema;
        if let Some(hot) = self.hot_buffers.get_mut(&key) {
            for r in hot.iter_mut() {
                r.values.push(fill.clone());
            }
        }
        for p in &self.catalog.tables[idx].pages {
            self.cache.invalidate(p.page_id);
        }
        let wal_op = if check_constraints.is_empty() && foreign_keys.is_empty() {
            WalOp::AddColumn {
                table_name: canonical,
                column,
            }
        } else {
            WalOp::AddColumnV5 {
                table_name: canonical,
                column,
                check_constraints,
                foreign_keys,
            }
        };
        self.record_ddl(wal_op, before)
    }

    fn apply_drop_column_core(
        &mut self,
        table_name: &str,
        column_name: &str,
        if_exists: bool,
    ) -> Result<Option<(String, String)>> {
        let idx = self
            .find_table_idx(table_name)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table_name)))?;
        let canonical_table = self.catalog.tables[idx].schema.name.clone();
        let col_idx = match self.catalog.tables[idx].schema.col_index(column_name) {
            Some(i) => i,
            None => {
                if if_exists {
                    return Ok(None);
                }
                return Err(Error::Schema(format!(
                    "No such column '{}' on table '{}'",
                    column_name, canonical_table
                )));
            }
        };
        let canonical_col = self.catalog.tables[idx].schema.columns[col_idx].name.clone();

        if self.catalog.tables[idx].schema.columns.len() <= 1 {
            return Err(Error::Schema(format!(
                "Cannot DROP the only column '{}' of table '{}'",
                canonical_col, canonical_table
            )));
        }
        if self.catalog.tables[idx].schema.columns[col_idx].primary_key {
            return Err(Error::Schema(format!(
                "Cannot DROP PRIMARY KEY column '{}.{}'",
                canonical_table, canonical_col
            )));
        }
        // Reject if any index references this column
        for ix in &self.catalog.indexes {
            if ix.table_name.eq_ignore_ascii_case(&canonical_table)
                && ix
                    .columns
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(&canonical_col))
            {
                return Err(Error::Schema(format!(
                    "Cannot DROP column '{}.{}' because index '{}' references it",
                    canonical_table, canonical_col, ix.name
                )));
            }
        }
        // Reject if any FOREIGN KEY on this table or another table references this column
        for fk in &self.catalog.tables[idx].schema.foreign_keys {
            if fk
                .columns
                .iter()
                .any(|c| c.eq_ignore_ascii_case(&canonical_col))
            {
                return Err(Error::Schema(format!(
                    "Cannot DROP column '{}.{}' because a FOREIGN KEY constraint references it",
                    canonical_table, canonical_col
                )));
            }
        }
        for t in &self.catalog.tables {
            for fk in &t.schema.foreign_keys {
                if fk.ref_table.eq_ignore_ascii_case(&canonical_table)
                    && fk
                        .ref_columns
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(&canonical_col))
                {
                    return Err(Error::Schema(format!(
                        "Cannot DROP column '{}.{}' because table '{}' references it via FOREIGN KEY",
                        canonical_table, canonical_col, t.schema.name
                    )));
                }
            }
        }
        // Reject if any CHECK constraint references this column
        let schema_snapshot = self.catalog.tables[idx].schema.clone();
        for chk in &schema_snapshot.check_constraints {
            let expr = crate::sql::parse_expr_str(&chk.expr_sql)?;
            let mut used = vec![false; schema_snapshot.columns.len()];
            crate::sql::collect_expr_columns(&expr, &schema_snapshot, &mut used)?;
            if used[col_idx] {
                return Err(Error::Schema(format!(
                    "Cannot DROP column '{}.{}' because CHECK constraint ({}) references it",
                    canonical_table, canonical_col, chk.expr_sql
                )));
            }
        }

        // Materialize all live rows BEFORE mutating schema, strip the dropped column, and move
        // them to hot_buffers so uncommitted txns, savepoints, and WAL replay stay atomic.
        let mut live_rows = self.scan_all(&canonical_table)?;
        for r in &mut live_rows {
            if col_idx < r.values.len() {
                r.values.remove(col_idx);
            }
        }

        for p in &self.catalog.tables[idx].pages {
            self.cache.invalidate(p.page_id);
        }
        self.catalog.tables[idx].pages.clear();
        self.catalog.tables[idx].schema.columns.remove(col_idx);
        self.catalog.tables[idx]
            .schema
            .cluster_by
            .retain(|c| !c.eq_ignore_ascii_case(&canonical_col));

        // Reset on-disk index blocks for remaining indexes on this table (live rows are in
        // hot_buffers and will be re-indexed automatically on checkpoint).
        for ix in &mut self.catalog.indexes {
            if ix.table_name.eq_ignore_ascii_case(&canonical_table) {
                ix.blocks.clear();
                ix.btree_blocks.clear();
                ix.pending_entries.clear();
                ix.pending_btree.clear();
                ix.removed_pages.clear();
            }
        }
        self.index_cache.clear();

        let key = canonical_table.to_ascii_lowercase();
        if live_rows.is_empty() {
            self.hot_buffers.remove(&key);
        } else {
            self.hot_buffers.insert(key, live_rows.into());
        }

        Ok(Some((canonical_table, canonical_col)))
    }

    pub fn drop_column(
        &mut self,
        table_name: &str,
        column_name: &str,
        if_exists: bool,
    ) -> Result<bool> {
        self.require_writable()?;
        let before = self.autocommit_snapshot();
        if let Some((canonical_table, canonical_col)) =
            self.apply_drop_column_core(table_name, column_name, if_exists)?
        {
            let op = WalOp::DropColumn {
                table_name: canonical_table,
                column_name: canonical_col,
            };
            self.record_ddl(op, before)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn apply_rename_column_core(
        &mut self,
        table_name: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<(String, String)> {
        if new_name.trim().is_empty() {
            return Err(Error::Schema("New column name cannot be empty".into()));
        }
        let idx = self
            .find_table_idx(table_name)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table_name)))?;
        let canonical_table = self.catalog.tables[idx].schema.name.clone();
        let col_idx = self.catalog.tables[idx]
            .schema
            .col_index(old_name)
            .ok_or_else(|| {
                Error::Schema(format!(
                    "No such column '{}' on table '{}'",
                    old_name, canonical_table
                ))
            })?;
        let canonical_old = self.catalog.tables[idx].schema.columns[col_idx].name.clone();

        if self.catalog.tables[idx]
            .schema
            .columns
            .iter()
            .enumerate()
            .any(|(i, c)| i != col_idx && c.name.eq_ignore_ascii_case(new_name))
        {
            return Err(Error::Schema(format!(
                "Column '{}' already exists on '{}'",
                new_name, canonical_table
            )));
        }

        // Rewrite CHECK constraint ASTs first so any failure leaves schema untouched.
        let mut new_checks = Vec::with_capacity(
            self.catalog.tables[idx].schema.check_constraints.len(),
        );
        for chk in &self.catalog.tables[idx].schema.check_constraints {
            let mut expr = crate::sql::parse_expr_str(&chk.expr_sql)?;
            crate::sql::rename_column_in_expr(&mut expr, &canonical_table, &canonical_old, new_name);
            new_checks.push(CheckConstraint {
                name: chk.name.clone(),
                expr_sql: crate::sql::format_expr(&expr)?,
            });
        }

        // Apply rename across column definition, CHECKs, CLUSTER BY, FKs (local & referencing), and indexes.
        self.catalog.tables[idx].schema.columns[col_idx].name = new_name.to_string();
        self.catalog.tables[idx].schema.check_constraints = new_checks;
        for cb in &mut self.catalog.tables[idx].schema.cluster_by {
            if cb.eq_ignore_ascii_case(&canonical_old) {
                *cb = new_name.to_string();
            }
        }
        for fk in &mut self.catalog.tables[idx].schema.foreign_keys {
            for c in &mut fk.columns {
                if c.eq_ignore_ascii_case(&canonical_old) {
                    *c = new_name.to_string();
                }
            }
        }
        for t in &mut self.catalog.tables {
            for fk in &mut t.schema.foreign_keys {
                if fk.ref_table.eq_ignore_ascii_case(&canonical_table) {
                    for rc in &mut fk.ref_columns {
                        if rc.eq_ignore_ascii_case(&canonical_old) {
                            *rc = new_name.to_string();
                        }
                    }
                }
            }
        }
        for ix in &mut self.catalog.indexes {
            if ix.table_name.eq_ignore_ascii_case(&canonical_table) {
                for c in &mut ix.columns {
                    if c.eq_ignore_ascii_case(&canonical_old) {
                        *c = new_name.to_string();
                    }
                }
                if let Some(first) = ix.columns.first() {
                    ix.column_name = first.clone();
                }
            }
        }

        Ok((canonical_table, canonical_old))
    }

    pub fn rename_column(
        &mut self,
        table_name: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<()> {
        self.require_writable()?;
        let before = self.autocommit_snapshot();
        let (canonical_table, canonical_old) =
            self.apply_rename_column_core(table_name, old_name, new_name)?;
        let op = WalOp::RenameColumn {
            table_name: canonical_table,
            old_name: canonical_old,
            new_name: new_name.to_string(),
        };
        self.record_ddl(op, before)
    }

    pub fn set_cluster_by(&mut self, table_name: &str, cluster_by: Vec<String>) -> Result<()> {
        self.require_writable()?;
        let idx = self
            .find_table_idx(table_name)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table_name)))?;
        let schema = &self.catalog.tables[idx].schema;
        for cb in &cluster_by {
            if schema.col_index(cb).is_none() {
                return Err(Error::Schema(format!(
                    "Unknown CLUSTER BY column '{}' on table '{}'",
                    cb, schema.name
                )));
            }
        }
        let canonical = schema.name.clone();
        let before = self.autocommit_snapshot();
        self.catalog.tables[idx].schema.cluster_by = cluster_by.clone();
        let op = WalOp::SetClusterBy {
            table_name: canonical,
            cluster_by,
        };
        self.record_ddl(op, before)
    }

    fn check_drop_table_fk(&self, name: &str) -> Result<()> {
        if !self.foreign_keys_enabled {
            return Ok(());
        }
        for t in &self.catalog.tables {
            if t.schema.name.eq_ignore_ascii_case(name) {
                continue;
            }
            for fk in &t.schema.foreign_keys {
                if fk.ref_table.eq_ignore_ascii_case(name) {
                    return Err(Error::InvalidData(format!(
                        "FOREIGN KEY constraint failed: cannot DROP table '{}' because '{}' references it",
                        name, t.schema.name
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn drop_table(&mut self, name: &str) -> Result<()> {
        self.require_writable()?;
        let idx = self
            .find_table_idx(name)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", name)))?;
        let canonical = self.catalog.tables[idx].schema.name.clone();
        self.check_drop_table_fk(&canonical)?;
        let key = canonical.to_ascii_lowercase();
        let before = self.autocommit_snapshot();
        for p in &self.catalog.tables[idx].pages {
            self.cache.invalidate(p.page_id);
        }
        self.catalog.tables.remove(idx);
        self.hot_buffers.remove(&key);
        self.catalog
            .indexes
            .retain(|ix| !ix.table_name.eq_ignore_ascii_case(&canonical));
        self.record_ddl(WalOp::DropTable(canonical), before)
    }

    fn build_index_in_memory(
        &mut self,
        index_name: &str,
        table_name: &str,
        columns: &[String],
        desc: &[bool],
        kind: IndexKind,
        unique: bool,
    ) -> Result<()> {
        let t_idx = self
            .find_table_idx(table_name)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table_name)))?;
        let schema = self.catalog.tables[t_idx].schema.clone();
        if columns.is_empty() {
            return Err(Error::Schema("Index must reference at least one column".into()));
        }
        let mut col_idxs = Vec::with_capacity(columns.len());
        let mut canonical_cols = Vec::with_capacity(columns.len());
        let mut needed = vec![false; schema.columns.len()];
        for c in columns {
            let ci = schema.col_index(c).ok_or_else(|| {
                Error::Schema(format!("Unknown column '{}' on table '{}'", c, schema.name))
            })?;
            col_idxs.push(ci);
            canonical_cols.push(schema.columns[ci].name.clone());
            needed[ci] = true;
        }
        let norm_desc: Vec<bool> = if desc.len() == col_idxs.len() {
            desc.to_vec()
        } else {
            vec![false; col_idxs.len()]
        };

        let pages = self.catalog.tables[t_idx].pages.clone();

        // Parallel page scan for index build when >= 4 pages or >= 2 pages with >= 16,384 rows
        // (1 File handle per shard, not per page!).
        let total_index_rows: usize = pages.iter().map(|p| p.row_count as usize).sum();
        let what = format!("Building index '{}'", index_name);
        let memory = &self.memory;
        // The checkpoint copies the entries twice, and a UNIQUE check copies every key.
        let keys_bytes = |keys: &[BTreeLeafEntry]| {
            (3 + usize::from(unique)) * keys.iter().map(index::btree_entry_bytes).sum::<usize>()
        };
        type Keys = (Vec<BTreeLeafEntry>, Held);
        let extracted: Vec<Result<Keys>> =
            if (pages.len() >= 4 || (pages.len() >= 2 && total_index_rows >= 16_384))
                && self.pool.worker_count() > 1
            {
                let path = self.path.clone();
                let schema_ref = &schema;
                let needed_ref = &needed;
                let col_idxs_ref = &col_idxs;
                let pages_ref = &pages;
                let num_shards = self.pool.worker_count().min(pages.len());
                let base = pages.len() / num_shards;
                let rem = pages.len() % num_shards;
                self.pool.execute_shards(num_shards, |shard, _| {
                    let start = shard * base + shard.min(rem);
                    let end = start + base + usize::from(shard < rem);
                    let mut f = File::open(&path)?;
                    let mut local = Vec::new();
                    let mut held = memory.hold();
                    for p in &pages_ref[start..end] {
                        if p.live_rows() == 0 {
                            continue;
                        }
                        let rows = read_pax_page_from_file(&mut f, schema_ref, p, Some(needed_ref))?;
                        for (slot, row) in rows.iter().enumerate() {
                            if p.is_deleted(slot as u32) {
                                continue;
                            }
                            let key: Vec<Value> = col_idxs_ref
                                .iter()
                                .map(|&ci| row.values[ci].clone())
                                .collect();
                            local.push((key, p.page_id, slot as u32));
                        }
                        held.set(&what, || keys_bytes(&local))?;
                    }
                    Ok((local, held))
                })
            } else {
                let mut out = Vec::with_capacity(pages.len());
                for p in &pages {
                    if p.live_rows() == 0 {
                        continue;
                    }
                    let rows = self.storage.read_pax_page(&schema, p, Some(&needed))?;
                    let mut local = Vec::with_capacity(rows.len());
                    for (slot, row) in rows.iter().enumerate() {
                        if p.is_deleted(slot as u32) {
                            continue;
                        }
                        let key: Vec<Value> =
                            col_idxs.iter().map(|&ci| row.values[ci].clone()).collect();
                        local.push((key, p.page_id, slot as u32));
                    }
                    let mut held = memory.hold();
                    held.add(&what, || keys_bytes(&local))?;
                    out.push(Ok((local, held)));
                }
                out
            };

        let mut all_tuples: Vec<BTreeLeafEntry> = Vec::new();
        let mut held = self.memory.hold();
        for res in extracted {
            let (keys, keys_held) = res?;
            all_tuples.extend(keys);
            held.absorb(keys_held);
        }

        // If UNIQUE index, validate existing persisted + hot rows have no duplicate non-NULL keys
        if unique {
            let mut seen: HashMap<u64, Vec<Vec<Value>>> = HashMap::new();
            for (k, _, _) in &all_tuples {
                if let Some(h) = hash_key_tuple(k) {
                    let bucket = seen.entry(h).or_default();
                    if bucket
                        .iter()
                        .any(|ex| cmp_key_tuple(ex, k, &norm_desc).is_eq())
                    {
                        return Err(Error::InvalidData(format!(
                            "UNIQUE index '{}' failed on '{}': duplicate key {:?}",
                            index_name, schema.name, k
                        )));
                    }
                    bucket.push(k.clone());
                }
            }
            let tbl_key = schema.name.to_ascii_lowercase();
            if let Some(hot) = self.hot_buffers.get(&tbl_key) {
                for r in hot.iter() {
                    let k: Vec<Value> = col_idxs.iter().map(|&ci| r.values[ci].clone()).collect();
                    if let Some(h) = hash_key_tuple(&k) {
                        let bucket = seen.entry(h).or_default();
                        if bucket
                            .iter()
                            .any(|ex| cmp_key_tuple(ex, &k, &norm_desc).is_eq())
                        {
                            return Err(Error::InvalidData(format!(
                                "UNIQUE index '{}' failed on '{}': duplicate key {:?}",
                                index_name, schema.name, k
                            )));
                        }
                        bucket.push(k);
                    }
                }
            }
        }

        let mut entry = IndexEntry::new_composite(
            index_name.to_string(),
            schema.name.clone(),
            canonical_cols,
            norm_desc.clone(),
            kind,
            unique,
        );

        match kind {
            IndexKind::Hash => {
                let mut hashes: Vec<(u64, u64, u32)> = Vec::with_capacity(all_tuples.len());
                for (k, pid, slot) in all_tuples {
                    if let Some(h) = hash_key_tuple(&k) {
                        hashes.push((h, pid, slot));
                    }
                }
                hashes.sort_unstable();
                hashes.dedup();
                entry.pending_entries = hashes;
            }
            IndexKind::BTree => {
                all_tuples.sort_by(|a, b| {
                    cmp_key_tuple(&a.0, &b.0, &norm_desc)
                        .then_with(|| a.1.cmp(&b.1))
                        .then_with(|| a.2.cmp(&b.2))
                });
                entry.pending_btree = all_tuples;
            }
        }

        self.catalog.indexes.push(entry.into());
        Ok(())
    }

    pub fn create_index(
        &mut self,
        index_name: &str,
        table_name: &str,
        column_name: &str,
        if_not_exists: bool,
    ) -> Result<()> {
        self.create_index_full(
            index_name,
            table_name,
            vec![column_name.to_string()],
            vec![false],
            IndexKind::BTree,
            false,
            if_not_exists,
        )
    }

    pub fn create_index_full(
        &mut self,
        index_name: &str,
        table_name: &str,
        columns: Vec<String>,
        desc: Vec<bool>,
        kind: IndexKind,
        unique: bool,
        if_not_exists: bool,
    ) -> Result<()> {
        self.require_writable()?;
        if self
            .catalog
            .indexes
            .iter()
            .any(|i| i.name.eq_ignore_ascii_case(index_name))
        {
            if if_not_exists {
                return Ok(());
            }
            return Err(Error::Schema(format!(
                "Index '{}' already exists",
                index_name
            )));
        }
        let before = self.autocommit_snapshot();
        self.build_index_in_memory(index_name, table_name, &columns, &desc, kind, unique)?;
        let last = IndexEntry::clone(self.catalog.indexes.last().unwrap());
        let op = WalOp::CreateIndexV5 {
            name: last.name,
            table_name: last.table_name,
            columns: last.columns,
            desc: last.desc,
            kind: last.kind,
            unique: last.unique,
        };
        self.record_ddl(op, before)
    }

    pub fn drop_index(&mut self, index_name: &str, if_exists: bool) -> Result<()> {
        self.require_writable()?;
        let pos = self
            .catalog
            .indexes
            .iter()
            .position(|i| i.name.eq_ignore_ascii_case(index_name));
        match pos {
            Some(i) => {
                let canonical = self.catalog.indexes[i].name.clone();
                let before = self.autocommit_snapshot();
                self.catalog.indexes.remove(i);
                self.record_ddl(WalOp::DropIndex(canonical), before)
            }
            None if if_exists => Ok(()),
            None => Err(Error::Schema(format!("No such index: '{}'", index_name))),
        }
    }

    fn update_indexes_for_new_page_unsorted(
        &mut self,
        schema: &TableSchema,
        page_id: u64,
        rows: &[Row],
    ) {
        for idx in &mut self.catalog.indexes {
            if idx.table_name.eq_ignore_ascii_case(&schema.name) {
                let col_idxs: Option<Vec<usize>> = idx
                    .columns
                    .iter()
                    .map(|cn| schema.col_index(cn))
                    .collect();
                if let Some(cis) = col_idxs {
                    let tuples: Vec<Vec<Value>> = rows
                        .iter()
                        .map(|r| cis.iter().map(|&ci| r.values[ci].clone()).collect())
                        .collect();
                    idx.index_page_tuples_unsorted(page_id, tuples);
                }
            }
        }
    }

    /// Index entries of `schema` that wait for the next checkpoint, at the average key size of
    /// `rows`.
    fn pending_index_bytes(&self, schema: &TableSchema, rows: &[Row]) -> usize {
        let on_table = |ix: &&Shared<IndexEntry>| ix.table_name.eq_ignore_ascii_case(&schema.name);
        self.catalog.indexes.iter().filter(on_table).fold(0, |sum, ix| {
            let cols = ix.columns.iter().filter_map(|c| schema.col_index(c));
            let heap: usize = cols
                .map(|ci| rows.iter().map(|r| memory::value_heap_bytes(&r.values[ci])).sum::<usize>())
                .sum();
            let key = ix.columns.len() * std::mem::size_of::<Value>() + heap / rows.len().max(1);
            let entry = std::mem::size_of::<BTreeLeafEntry>() + memory::ALLOC_BYTES + key;
            sum + ix.pending_btree.len() * entry
                + std::mem::size_of_val(ix.pending_entries.as_slice())
        })
    }

    fn sort_pending_indexes_for_table(&mut self, table_name: &str) {
        for idx in &mut self.catalog.indexes {
            if idx.table_name.eq_ignore_ascii_case(table_name) {
                idx.sort_pending();
            }
        }
    }

    /// Demand-paged hash index lookup.
    fn lookup_hash_index(
        &mut self,
        ix_idx: usize,
        key_tuples: &[Vec<Value>],
    ) -> Result<(HashMap<u64, Vec<u32>>, usize)> {
        let mut by_page: HashMap<u64, Vec<u32>> = HashMap::new();
        let mut blocks_read = 0usize;

        // Disjoint field borrows avoid cloning index metadata on every lookup!
        let ix = &self.catalog.indexes[ix_idx];
        let storage = &mut self.storage;
        let index_cache = &mut self.index_cache;
        let mut held = self.memory.hold();

        for tuple in key_tuples {
            let target = match hash_key_tuple(tuple) {
                Some(h) => h,
                None => continue,
            };
            if !ix.pending_entries.is_empty() {
                IndexEntry::search_sorted_slice(
                    &ix.pending_entries,
                    target,
                    &ix.removed_pages,
                    &mut by_page,
                );
            }
            let cand_blocks = ix.candidate_blocks(target);
            for b_i in cand_blocks {
                let bmeta = &ix.blocks[b_i];
                held.add("The index lookup", || 4 * bmeta.entry_count as usize)?;
                if let Some(cached) = index_cache.get(bmeta.offset) {
                    IndexEntry::search_sorted_slice(
                        cached,
                        target,
                        &ix.removed_pages,
                        &mut by_page,
                    );
                } else {
                    blocks_read += 1;
                    let decoded = storage.read_index_block(bmeta)?;
                    IndexEntry::search_sorted_slice(
                        &decoded,
                        target,
                        &ix.removed_pages,
                        &mut by_page,
                    );
                    index_cache.insert(bmeta.offset, decoded);
                }
            }
        }
        for slots in by_page.values_mut() {
            slots.sort_unstable();
            slots.dedup();
        }
        Ok((by_page, blocks_read))
    }

    /// Demand-paged B-tree index lookup (supports composite prefixes + range scans!).
    fn lookup_btree_index(
        &mut self,
        ix_idx: usize,
        specs: &[BTreeScanSpec],
    ) -> Result<(HashMap<u64, Vec<u32>>, usize)> {
        let mut by_page: HashMap<u64, Vec<u32>> = HashMap::new();
        let mut blocks_read = 0usize;

        // Disjoint field borrows avoid cloning B-tree directories & pending entries per lookup!
        let ix = &self.catalog.indexes[ix_idx];
        let storage = &mut self.storage;
        let index_cache = &mut self.index_cache;
        let mut held = self.memory.hold();

        for spec in specs {
            if !ix.pending_btree.is_empty() {
                IndexEntry::search_btree_slice(
                    &ix.pending_btree,
                    spec,
                    &ix.desc,
                    &ix.removed_pages,
                    &mut by_page,
                );
            }
            let cand_blocks = ix.candidate_btree_blocks(spec);
            for b_i in cand_blocks {
                let bmeta = &ix.btree_blocks[b_i];
                held.add("The index lookup", || 4 * bmeta.entry_count as usize)?;
                let (block, missed) = index_cache
                    .get_or_load_btree(bmeta.offset, || storage.open_btree_index_block(bmeta))?;
                blocks_read += usize::from(missed);
                block.search(spec, &ix.desc, &ix.removed_pages, &mut by_page)?;
            }
        }
        for slots in by_page.values_mut() {
            slots.sort_unstable();
            slots.dedup();
        }
        Ok((by_page, blocks_read))
    }

    /// Selects the best matching index (composite prefix equality + optional range bound)
    /// for a table given extracted column predicates.
    fn match_index_plan(
        &self,
        table_name: &str,
        preds: &HashMap<String, ColumnPredicates>,
    ) -> Option<(usize, IndexPlan)> {
        const MAX_INDEX_IN_TUPLES: usize = 256;
        let mut best: Option<(usize, usize, IndexPlan)> = None; // (score, ix_idx, plan)

        for (ix_idx, ix) in self.catalog.indexes.iter().enumerate() {
            if !ix.table_name.eq_ignore_ascii_case(table_name) || ix.columns.is_empty() {
                continue;
            }
            match ix.kind {
                IndexKind::Hash => {
                    // Hash index requires equality on ALL indexed columns
                    let mut all_eqs: Vec<&[Value]> = Vec::with_capacity(ix.columns.len());
                    let mut ok = true;
                    let mut prod = 1usize;
                    for col in &ix.columns {
                        if let Some(cp) = preds.get(&col.to_ascii_lowercase()) {
                            if let Some(ref eqs) = cp.eq_values {
                                prod = prod.saturating_mul(eqs.len());
                                if prod > MAX_INDEX_IN_TUPLES {
                                    ok = false;
                                    break;
                                }
                                all_eqs.push(eqs.as_slice());
                                continue;
                            }
                        }
                        ok = false;
                        break;
                    }
                    if !ok {
                        continue;
                    }
                    // Build complete Cartesian product (never truncate, which would silently drop rows!).
                    let mut tuples: Vec<Vec<Value>> = vec![Vec::new()];
                    for vals in &all_eqs {
                        let mut next = Vec::with_capacity(tuples.len() * vals.len());
                        for pref in &tuples {
                            for v in *vals {
                                let mut t = pref.clone();
                                t.push(v.clone());
                                next.push(t);
                            }
                        }
                        tuples = next;
                    }
                    let score = ix.columns.len() * 10 + 1;
                    if best.as_ref().map(|b| score > b.0).unwrap_or(true) {
                        best = Some((score, ix_idx, IndexPlan::Hash(tuples)));
                    }
                }
                IndexKind::BTree => {
                    // Match leftmost prefix equality columns, optionally followed by a range column!
                    let mut eq_prefixes: Vec<Vec<Value>> = vec![Vec::new()];
                    let mut matched_eq_cols = 0usize;
                    let mut trailing_range: Option<(RangeBound, RangeBound)> = None;

                    for col in &ix.columns {
                        if let Some(cp) = preds.get(&col.to_ascii_lowercase()) {
                            if let Some(ref eqs) = cp.eq_values {
                                if eq_prefixes.len().saturating_mul(eqs.len()) > MAX_INDEX_IN_TUPLES
                                {
                                    // Stop extending the prefix here instead of truncating keys.
                                    break;
                                }
                                let mut next = Vec::with_capacity(eq_prefixes.len() * eqs.len());
                                for pref in &eq_prefixes {
                                    for v in eqs {
                                        let mut t = pref.clone();
                                        t.push(v.clone());
                                        next.push(t);
                                    }
                                }
                                eq_prefixes = next;
                                matched_eq_cols += 1;
                                continue;
                            } else if cp.has_range() {
                                trailing_range = Some((cp.range_lo.clone(), cp.range_hi.clone()));
                                break;
                            }
                        }
                        break;
                    }

                    if matched_eq_cols == 0 && trailing_range.is_none() {
                        continue;
                    }
                    let (rlo, rhi) = trailing_range
                        .unwrap_or((RangeBound::Unbounded, RangeBound::Unbounded));
                    let has_range = !matches!(rlo, RangeBound::Unbounded)
                        || !matches!(rhi, RangeBound::Unbounded);
                    let specs: Vec<BTreeScanSpec> = eq_prefixes
                        .into_iter()
                        .map(|prefix_eq| BTreeScanSpec {
                            prefix_eq,
                            range_lo: rlo.clone(),
                            range_hi: rhi.clone(),
                        })
                        .collect();
                    let score = matched_eq_cols * 10 + if has_range { 5 } else { 0 };
                    if best.as_ref().map(|b| score > b.0).unwrap_or(true) {
                        best = Some((score, ix_idx, IndexPlan::BTree(specs)));
                    }
                }
            }
        }
        best.map(|(_, ix_idx, plan)| (ix_idx, plan))
    }

    /// Flushes all dirty secondary indexes into fresh compressed sorted on-disk leaf blocks.
    fn flush_dirty_indexes(&mut self) -> Result<()> {
        let profile = self.options.compression;
        let num_ix = self.catalog.indexes.len();
        for i in 0..num_ix {
            if !self.catalog.indexes[i].is_dirty() {
                continue;
            }
            let kind = self.catalog.indexes[i].kind;
            let mut held = self.memory.hold();
            let what = format!("Writing index '{}'", self.catalog.indexes[i].name);
            held.add(&what, || {
                let ix = &self.catalog.indexes[i];
                let keys: usize = ix.pending_btree.iter().map(index::btree_entry_bytes).sum();
                // Once in the catalog and once in the copy that a failed checkpoint goes back to.
                2 * (keys + std::mem::size_of_val(ix.pending_entries.as_slice()))
            })?;
            match kind {
                IndexKind::Hash => {
                    let old_blocks = std::mem::take(&mut self.catalog.indexes[i].blocks);
                    let pending = std::mem::take(&mut self.catalog.indexes[i].pending_entries);
                    let removed = std::mem::take(&mut self.catalog.indexes[i].removed_pages);

                    let mut all_entries = Vec::new();
                    for bmeta in &old_blocks {
                        let decoded = self.storage.read_index_block(bmeta)?;
                        held.add(&what, || std::mem::size_of_val(decoded.as_slice()))?;
                        for e in decoded {
                            if !removed.contains(&e.1) {
                                all_entries.push(e);
                            }
                        }
                    }
                    for e in pending {
                        if !removed.contains(&e.1) {
                            all_entries.push(e);
                        }
                    }
                    all_entries.sort_unstable();
                    all_entries.dedup();

                    let mut new_blocks = Vec::new();
                    for chunk in all_entries.chunks(INDEX_BLOCK_ENTRIES) {
                        let bmeta = self.storage.write_index_block(chunk, profile)?;
                        new_blocks.push(bmeta);
                    }
                    self.catalog.indexes[i].blocks = new_blocks;
                }
                IndexKind::BTree => {
                    let old_blocks = std::mem::take(&mut self.catalog.indexes[i].btree_blocks);
                    let pending = std::mem::take(&mut self.catalog.indexes[i].pending_btree);
                    let removed = std::mem::take(&mut self.catalog.indexes[i].removed_pages);
                    let desc = self.catalog.indexes[i].desc.clone();
                    let key_cols = self.catalog.indexes[i].columns.len();

                    let mut all_entries = Vec::new();
                    for bmeta in &old_blocks {
                        let decoded = self.storage.read_btree_index_block(bmeta)?;
                        held.add(&what, || decoded.iter().map(index::btree_entry_bytes).sum())?;
                        for e in decoded {
                            if !removed.contains(&e.1) {
                                all_entries.push(e);
                            }
                        }
                    }
                    for e in pending {
                        if !removed.contains(&e.1) {
                            all_entries.push(e);
                        }
                    }
                    all_entries.sort_by(|a, b| {
                        cmp_key_tuple(&a.0, &b.0, &desc)
                            .then_with(|| a.1.cmp(&b.1))
                            .then_with(|| a.2.cmp(&b.2))
                    });

                    let mut new_blocks = Vec::new();
                    for chunk in all_entries.chunks(INDEX_BLOCK_ENTRIES) {
                        let bmeta =
                            self.storage
                                .write_btree_index_block(chunk, key_cols, profile)?;
                        new_blocks.push(bmeta);
                    }
                    self.catalog.indexes[i].btree_blocks = new_blocks;
                }
            }
        }
        Ok(())
    }

    // ========================================================================
    // Constraint checking: CHECK, UNIQUE / PRIMARY KEY, FOREIGN KEY
    // ========================================================================

    fn check_row_constraints(&self, schema: &TableSchema, rows: &[Row]) -> Result<()> {
        if schema.check_constraints.is_empty() || rows.is_empty() {
            return Ok(());
        }
        let parsed: Vec<(&CheckConstraint, Expr)> = schema
            .check_constraints
            .iter()
            .map(|c| parse_expr_str(&c.expr_sql).map(|e| (c, e)))
            .collect::<Result<Vec<_>>>()?;

        for row in rows {
            for (chk, expr) in &parsed {
                // Per SQL standard: CHECK fails ONLY when expression evaluates to FALSE (Some(false)).
                // TRUE (Some(true)) and UNKNOWN/NULL (None) both pass.
                if eval_bool(expr, schema, Some(row))? == Some(false) {
                    let label = chk
                        .name
                        .as_deref()
                        .unwrap_or(&chk.expr_sql);
                    return Err(Error::InvalidData(format!(
                        "CHECK constraint '{}' failed on table '{}'",
                        label, schema.name
                    )));
                }
            }
        }
        Ok(())
    }

    fn key_exists_in_table(
        &mut self,
        table_name: &str,
        col_names: &[String],
        target_vals: &[Value],
        extra_batch: Option<&[Row]>,
    ) -> Result<bool> {
        let t_idx = self
            .find_table_idx(table_name)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table_name)))?;
        let schema = self.catalog.tables[t_idx].schema.clone();
        let col_idxs: Vec<usize> = col_names
            .iter()
            .map(|c| {
                schema.col_index(c).ok_or_else(|| {
                    Error::Schema(format!("Unknown column '{}.{}'", schema.name, c))
                })
            })
            .collect::<Result<Vec<_>>>()?;

        // Check self-referential incoming batch first
        if let Some(batch) = extra_batch {
            for r in batch {
                if col_idxs
                    .iter()
                    .zip(target_vals)
                    .all(|(&ci, tv)| r.values[ci].sql_cmp(tv).is_eq())
                {
                    return Ok(true);
                }
            }
        }

        // Check hot buffer
        let key = schema.name.to_ascii_lowercase();
        if let Some(hot) = self.hot_buffers.get(&key) {
            for r in hot.iter() {
                if col_idxs
                    .iter()
                    .zip(target_vals)
                    .all(|(&ci, tv)| r.values[ci].sql_cmp(tv).is_eq())
                {
                    return Ok(true);
                }
            }
        }

        // Check persisted pages (with zone-map / Bloom pruning)
        let pages = self.catalog.tables[t_idx].pages.clone();
        let mut needed = vec![false; schema.columns.len()];
        for &ci in &col_idxs {
            needed[ci] = true;
        }
        let pk_col = schema.integer_pk_col();

        for p in &pages {
            if p.live_rows() == 0 {
                continue;
            }
            let mut pruned = false;
            for (&ci, tv) in col_idxs.iter().zip(target_vals) {
                if Some(ci) == pk_col {
                    if let Value::Integer(iv) = tv {
                        if *iv < p.min_rowid || *iv > p.max_rowid {
                            pruned = true;
                            break;
                        }
                    }
                }
                if let Some(zm) = p.zone_maps.get(ci) {
                    if let (Some(lo), Some(hi)) = (&zm.min_val, &zm.max_val) {
                        if tv.sql_cmp(lo).is_lt() || tv.sql_cmp(hi).is_gt() {
                            pruned = true;
                            break;
                        }
                    }
                }
                if let Some(Some(bf)) = p.blooms.get(ci) {
                    if !bf.might_contain(tv) {
                        pruned = true;
                        break;
                    }
                }
            }
            if pruned {
                continue;
            }
            let rows = self.storage.read_pax_page(&schema, p, Some(&needed))?;
            for (slot, r) in rows.iter().enumerate() {
                if p.is_deleted(slot as u32) {
                    continue;
                }
                if col_idxs
                    .iter()
                    .zip(target_vals)
                    .all(|(&ci, tv)| r.values[ci].sql_cmp(tv).is_eq())
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn check_foreign_keys_on_write(&mut self, schema: &TableSchema, rows: &[Row]) -> Result<()> {
        if !self.foreign_keys_enabled || schema.foreign_keys.is_empty() || rows.is_empty() {
            return Ok(());
        }
        for fk in &schema.foreign_keys {
            let child_idxs: Vec<usize> = fk
                .columns
                .iter()
                .map(|c| {
                    schema.col_index(c).ok_or_else(|| {
                        Error::Schema(format!("Unknown FK column '{}.{}'", schema.name, c))
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let is_self_ref = fk.ref_table.eq_ignore_ascii_case(&schema.name);
            let mut checked_keys: HashMap<u64, Vec<Vec<Value>>> = HashMap::new();

            for row in rows {
                let key_vals: Vec<Value> = child_idxs
                    .iter()
                    .map(|&ci| row.values[ci].clone())
                    .collect();
                // SQL MATCH SIMPLE: if any FK column is NULL, constraint passes
                if key_vals.iter().any(|v| v.is_null()) {
                    continue;
                }
                if let Some(h) = hash_key_tuple(&key_vals) {
                    let bucket = checked_keys.entry(h).or_default();
                    if bucket
                        .iter()
                        .any(|prev| prev.iter().zip(&key_vals).all(|(a, b)| a.sql_cmp(b).is_eq()))
                    {
                        continue;
                    }
                    let extra = if is_self_ref { Some(rows) } else { None };
                    if !self.key_exists_in_table(&fk.ref_table, &fk.ref_columns, &key_vals, extra)?
                    {
                        return Err(Error::InvalidData(format!(
                            "FOREIGN KEY constraint failed on '{}' ({}) referencing '{}' ({}): value {:?} not found",
                            schema.name,
                            fk.columns.join(", "),
                            fk.ref_table,
                            fk.ref_columns.join(", "),
                            key_vals
                        )));
                    }
                    bucket.push(key_vals);
                }
            }
        }
        Ok(())
    }

    fn find_referencing_fks(&self, parent_table: &str) -> Vec<(String, ForeignKeyDef)> {
        let mut out = Vec::new();
        for t in &self.catalog.tables {
            for fk in &t.schema.foreign_keys {
                if fk.ref_table.eq_ignore_ascii_case(parent_table) {
                    out.push((t.schema.name.clone(), fk.clone()));
                }
            }
        }
        out
    }

    fn verify_no_referencing_children(&mut self, parent_table: &str, deleted_rows: &[Row]) -> Result<()> {
        if deleted_rows.is_empty() {
            return Ok(());
        }
        let parent_schema = match self.table_schema(parent_table) {
            Some(s) => s.clone(),
            None => return Ok(()),
        };
        let refs = self.find_referencing_fks(parent_table);
        for (child_table, fk) in refs {
            let p_idxs: Vec<usize> = fk
                .ref_columns
                .iter()
                .filter_map(|c| parent_schema.col_index(c))
                .collect();
            let deleted_ids: HashSet<i64> = deleted_rows.iter().map(|r| r.rowid).collect();
            let child_rows = self.scan_all(&child_table)?;
            let child_schema = self.table_schema(&child_table).unwrap().clone();
            let c_idxs: Vec<usize> = fk
                .columns
                .iter()
                .filter_map(|c| child_schema.col_index(c))
                .collect();

            for prow in deleted_rows {
                let pkey_owned: Vec<Value> = p_idxs.iter().map(|&i| prow.values[i].clone()).collect();
                if pkey_owned.iter().any(|v| v.is_null()) {
                    continue;
                }
                // Skip keys that still exist in the parent table after all ops in this transaction
                // (e.g. a PK swap or delete + re-insert of the same key).
                if self.key_exists_in_table(&parent_schema.name, &fk.ref_columns, &pkey_owned, None)? {
                    continue;
                }
                for crow in &child_rows {
                    if child_table.eq_ignore_ascii_case(parent_table)
                        && deleted_ids.contains(&crow.rowid)
                    {
                        continue;
                    }
                    if c_idxs
                        .iter()
                        .zip(&pkey_owned)
                        .all(|(&ci, pv)| crow.values[ci].sql_cmp(pv).is_eq())
                    {
                        return Err(Error::InvalidData(format!(
                            "FOREIGN KEY constraint failed: cannot DELETE from '{}' because '{}' references {:?}",
                            parent_table, child_table, pkey_owned
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    fn fetch_rows_by_ids(&mut self, table: &str, ids: &HashSet<i64>) -> Result<Vec<Row>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let all = self.scan_all(table)?;
        Ok(all.into_iter().filter(|r| ids.contains(&r.rowid)).collect())
    }

    fn enforce_parent_delete_cascades(
        &mut self,
        parent_table: &str,
        deleted_rows: &[Row],
        visited: &mut HashSet<(String, i64)>,
    ) -> Result<()> {
        if !self.foreign_keys_enabled || deleted_rows.is_empty() {
            return Ok(());
        }
        let parent_schema = match self.table_schema(parent_table) {
            Some(s) => s.clone(),
            None => return Ok(()),
        };
        let refs = self.find_referencing_fks(parent_table);
        if refs.is_empty() {
            return Ok(());
        }

        for (child_table, fk) in refs {
            let p_idxs: Vec<usize> = fk
                .ref_columns
                .iter()
                .filter_map(|c| parent_schema.col_index(c))
                .collect();
            let child_schema = match self.table_schema(&child_table) {
                Some(s) => s.clone(),
                None => continue,
            };
            let c_idxs: Vec<usize> = fk
                .columns
                .iter()
                .filter_map(|c| child_schema.col_index(c))
                .collect();

            let mut deleted_keys: Vec<Vec<Value>> = Vec::new();
            for prow in deleted_rows {
                let pkey: Vec<Value> = p_idxs.iter().map(|&i| prow.values[i].clone()).collect();
                if !pkey.iter().any(|v| v.is_null()) {
                    deleted_keys.push(pkey);
                }
            }
            if deleted_keys.is_empty() {
                continue;
            }

            let child_rows = self.scan_all(&child_table)?;
            let mut matched_children: Vec<Row> = Vec::new();
            for crow in child_rows {
                if visited.contains(&(child_table.to_ascii_lowercase(), crow.rowid)) {
                    continue;
                }
                let matches_any = deleted_keys.iter().any(|pk| {
                    c_idxs
                        .iter()
                        .zip(pk)
                        .all(|(&ci, pv)| crow.values[ci].sql_cmp(pv).is_eq())
                });
                if matches_any {
                    matched_children.push(crow);
                }
            }
            if matched_children.is_empty() {
                continue;
            }

            match fk.on_delete {
                FkAction::NoAction | FkAction::Restrict => {
                    return Err(Error::InvalidData(format!(
                        "FOREIGN KEY constraint failed: cannot DELETE from '{}' while rows in '{}' reference it",
                        parent_table, child_table
                    )));
                }
                FkAction::Cascade => {
                    for r in &matched_children {
                        visited.insert((child_table.to_ascii_lowercase(), r.rowid));
                    }
                    let rowids: Vec<i64> = matched_children.iter().map(|r| r.rowid).collect();
                    let set: HashSet<i64> = rowids.iter().copied().collect();
                    self.mark_rowids_deleted_in_memory(&child_table, &set)?;
                    self.record_wal_op(WalOp::DeleteRowIds {
                        table_name: child_table.clone(),
                        rowids,
                    })?;
                    self.enforce_parent_delete_cascades(&child_table, &matched_children, visited)?;
                }
                FkAction::SetNull | FkAction::SetDefault => {
                    let is_null = fk.on_delete == FkAction::SetNull;
                    let pk_col = child_schema.integer_pk_col();
                    let mut next_rowid = child_schema.next_rowid;
                    let mut rowid_changed = false;
                    let mut updated = Vec::with_capacity(matched_children.len());
                    let mut old_ids = HashSet::with_capacity(matched_children.len());
                    let mut old_ids_vec = Vec::with_capacity(matched_children.len());
                    let mut child_pairs = Vec::with_capacity(matched_children.len());
                    for mut crow in matched_children {
                        let orig = crow.clone();
                        old_ids.insert(crow.rowid);
                        old_ids_vec.push(crow.rowid);
                        for &ci in &c_idxs {
                            let col_def = &child_schema.columns[ci];
                            let new_v = if is_null {
                                Value::Null
                            } else {
                                col_def
                                    .default_value
                                    .as_ref()
                                    .map(|dv| dv.coerce_for_column(col_def.col_type))
                                    .transpose()?
                                    .unwrap_or(Value::Null)
                            };
                            if (col_def.not_null || col_def.primary_key) && new_v.is_null() {
                                return Err(Error::InvalidData(format!(
                                    "NOT NULL constraint failed during FOREIGN KEY action on '{}.{}'",
                                    child_schema.name, col_def.name
                                )));
                            }
                            crow.values[ci] = new_v;
                        }
                        if let Some(pk_i) = pk_col {
                            if let Value::Integer(new_pk) = crow.values[pk_i] {
                                if new_pk != crow.rowid {
                                    crow.rowid = new_pk;
                                    rowid_changed = true;
                                }
                                if new_pk >= next_rowid {
                                    next_rowid = new_pk.saturating_add(1);
                                }
                            }
                        }
                        child_pairs.push((orig, crow.clone()));
                        updated.push(crow);
                    }
                    self.check_row_constraints(&child_schema, &updated)?;
                    self.check_unique_constraints(
                        &child_schema.name,
                        &child_schema,
                        &updated,
                        Some(&old_ids),
                    )?;
                    self.check_foreign_keys_on_write(&child_schema, &updated)?;
                    if let Some(c_idx) = self.find_table_idx(&child_schema.name) {
                        self.catalog.tables[c_idx].schema.next_rowid = next_rowid;
                    }
                    self.mark_rowids_deleted_in_memory(&child_schema.name, &old_ids)?;
                    let ckey = child_schema.name.to_ascii_lowercase();
                    self.hot_buffers
                        .entry(ckey)
                        .or_default()
                        .extend(updated.clone());
                    if rowid_changed {
                        self.record_wal_ops(vec![
                            WalOp::DeleteRowIds {
                                table_name: child_schema.name.clone(),
                                rowids: old_ids_vec,
                            },
                            WalOp::InsertRows {
                                table_name: child_schema.name.clone(),
                                rows: updated,
                            },
                        ])?;
                    } else {
                        self.record_wal_op(WalOp::UpdateRows {
                            table_name: child_schema.name.clone(),
                            rows: updated,
                        })?;
                    }
                    self.enforce_parent_update_cascades(&child_schema.name, &child_pairs)?;
                }
            }
        }
        Ok(())
    }

    fn enforce_parent_update_cascades(
        &mut self,
        parent_table: &str,
        changed_pairs: &[(Row, Row)],
    ) -> Result<()> {
        if !self.foreign_keys_enabled || changed_pairs.is_empty() {
            return Ok(());
        }
        let parent_schema = match self.table_schema(parent_table) {
            Some(s) => s.clone(),
            None => return Ok(()),
        };
        let refs = self.find_referencing_fks(parent_table);
        if refs.is_empty() {
            return Ok(());
        }

        for (child_table, fk) in refs {
            let p_idxs: Vec<usize> = fk
                .ref_columns
                .iter()
                .filter_map(|c| parent_schema.col_index(c))
                .collect();
            let child_schema = match self.table_schema(&child_table) {
                Some(s) => s.clone(),
                None => continue,
            };
            let c_idxs: Vec<usize> = fk
                .columns
                .iter()
                .filter_map(|c| child_schema.col_index(c))
                .collect();

            let mut key_changes: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
            for (old_r, new_r) in changed_pairs {
                let old_k: Vec<Value> = p_idxs.iter().map(|&i| old_r.values[i].clone()).collect();
                let new_k: Vec<Value> = p_idxs.iter().map(|&i| new_r.values[i].clone()).collect();
                if old_k.iter().any(|v| v.is_null()) {
                    continue;
                }
                if old_k
                    .iter()
                    .zip(&new_k)
                    .any(|(a, b)| !a.sql_cmp(b).is_eq())
                {
                    key_changes.push((old_k, new_k));
                }
            }
            if key_changes.is_empty() {
                continue;
            }

            let child_rows = self.scan_all(&child_table)?;
            let mut matched: Vec<(Row, Vec<Value>)> = Vec::new();
            for crow in child_rows {
                for (ok, nk) in &key_changes {
                    if c_idxs
                        .iter()
                        .zip(ok)
                        .all(|(&ci, pv)| crow.values[ci].sql_cmp(pv).is_eq())
                    {
                        matched.push((crow, nk.clone()));
                        break;
                    }
                }
            }
            if matched.is_empty() {
                continue;
            }

            match fk.on_update {
                FkAction::NoAction | FkAction::Restrict => {
                    return Err(Error::InvalidData(format!(
                        "FOREIGN KEY constraint failed: cannot UPDATE referenced key on '{}' while '{}' references it",
                        parent_table, child_table
                    )));
                }
                FkAction::Cascade | FkAction::SetNull | FkAction::SetDefault => {
                    let pk_col = child_schema.integer_pk_col();
                    let mut next_rowid = child_schema.next_rowid;
                    let mut rowid_changed = false;
                    let mut updated = Vec::with_capacity(matched.len());
                    let mut old_ids = HashSet::with_capacity(matched.len());
                    let mut old_ids_vec = Vec::with_capacity(matched.len());
                    let mut child_pairs = Vec::with_capacity(matched.len());
                    for (mut crow, new_k) in matched {
                        let orig = crow.clone();
                        old_ids.insert(crow.rowid);
                        old_ids_vec.push(crow.rowid);
                        for (pos, &ci) in c_idxs.iter().enumerate() {
                            let col_def = &child_schema.columns[ci];
                            let nv = match fk.on_update {
                                FkAction::Cascade => new_k[pos].coerce_for_column(col_def.col_type)?,
                                FkAction::SetNull => Value::Null,
                                FkAction::SetDefault => col_def
                                    .default_value
                                    .as_ref()
                                    .map(|dv| dv.coerce_for_column(col_def.col_type))
                                    .transpose()?
                                    .unwrap_or(Value::Null),
                                _ => unreachable!(),
                            };
                            if (col_def.not_null || col_def.primary_key) && nv.is_null() {
                                return Err(Error::InvalidData(format!(
                                    "NOT NULL constraint failed during ON UPDATE action on '{}.{}'",
                                    child_schema.name, col_def.name
                                )));
                            }
                            crow.values[ci] = nv;
                        }
                        if let Some(pk_i) = pk_col {
                            if let Value::Integer(new_pk) = crow.values[pk_i] {
                                if new_pk != crow.rowid {
                                    crow.rowid = new_pk;
                                    rowid_changed = true;
                                }
                                if new_pk >= next_rowid {
                                    next_rowid = new_pk.saturating_add(1);
                                }
                            }
                        }
                        child_pairs.push((orig, crow.clone()));
                        updated.push(crow);
                    }
                    self.check_row_constraints(&child_schema, &updated)?;
                    self.check_unique_constraints(
                        &child_schema.name,
                        &child_schema,
                        &updated,
                        Some(&old_ids),
                    )?;
                    self.check_foreign_keys_on_write(&child_schema, &updated)?;
                    if let Some(c_idx) = self.find_table_idx(&child_schema.name) {
                        self.catalog.tables[c_idx].schema.next_rowid = next_rowid;
                    }
                    self.mark_rowids_deleted_in_memory(&child_schema.name, &old_ids)?;
                    let ckey = child_schema.name.to_ascii_lowercase();
                    self.hot_buffers
                        .entry(ckey)
                        .or_default()
                        .extend(updated.clone());
                    if rowid_changed {
                        self.record_wal_ops(vec![
                            WalOp::DeleteRowIds {
                                table_name: child_schema.name.clone(),
                                rowids: old_ids_vec,
                            },
                            WalOp::InsertRows {
                                table_name: child_schema.name.clone(),
                                rows: updated,
                            },
                        ])?;
                    } else {
                        self.record_wal_op(WalOp::UpdateRows {
                            table_name: child_schema.name.clone(),
                            rows: updated,
                        })?;
                    }
                    self.enforce_parent_update_cascades(&child_schema.name, &child_pairs)?;
                }
            }
        }
        Ok(())
    }

    fn check_unique_constraints(
        &mut self,
        table: &str,
        schema: &TableSchema,
        new_rows: &[Row],
        ignore_rowids: Option<&HashSet<i64>>,
    ) -> Result<()> {
        if new_rows.is_empty() {
            return Ok(());
        }
        let unique_cols: Vec<usize> = schema
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.unique || c.primary_key)
            .map(|(i, _)| i)
            .collect();

        let pk_col = schema.integer_pk_col();
        let t_idx = self.find_table_idx(table).unwrap();
        let current_next_rowid = self.catalog.tables[t_idx].schema.next_rowid;

        for &c_idx in &unique_cols {
            let col_name = &schema.columns[c_idx].name;
            let mut batch_hashes: HashMap<u64, Vec<&Value>> = HashMap::with_capacity(new_rows.len());
            let mut min_int_val = i64::MAX;
            let mut max_int_val = i64::MIN;
            let mut all_int = true;
            for r in new_rows {
                let v = &r.values[c_idx];
                if v.is_null() {
                    continue;
                }
                if let Value::Integer(iv) = v {
                    if *iv < min_int_val {
                        min_int_val = *iv;
                    }
                    if *iv > max_int_val {
                        max_int_val = *iv;
                    }
                } else {
                    all_int = false;
                }
                if let Some(h) = hash_value(v) {
                    let bucket = batch_hashes.entry(h).or_default();
                    if bucket.iter().any(|existing| existing.sql_cmp(v).is_eq()) {
                        return Err(Error::InvalidData(format!(
                            "UNIQUE constraint failed on '{}.{}': duplicate value {}",
                            schema.name, col_name, v
                        )));
                    }
                    bucket.push(v);
                }
            }
            if batch_hashes.is_empty() {
                continue;
            }

            if Some(c_idx) == pk_col
                && ignore_rowids.is_none()
                && all_int
                && current_next_rowid < i64::MAX
                && min_int_val >= current_next_rowid
            {
                continue;
            }

            let key = schema.name.to_ascii_lowercase();
            if let Some(hot) = self.hot_buffers.get(&key) {
                for ex in hot.iter() {
                    if let Some(ign) = ignore_rowids {
                        if ign.contains(&ex.rowid) {
                            continue;
                        }
                    }
                    let ev = &ex.values[c_idx];
                    if let Some(h) = hash_value(ev) {
                        if let Some(bucket) = batch_hashes.get(&h) {
                            if bucket.iter().any(|nv| nv.sql_cmp(ev).is_eq()) {
                                return Err(Error::InvalidData(format!(
                                    "UNIQUE constraint failed on '{}.{}': value {} already exists",
                                    schema.name, col_name, ev
                                )));
                            }
                        }
                    }
                }
            }

            let pages = self.catalog.tables[t_idx].pages.clone();
            let mut needed = vec![false; schema.columns.len()];
            needed[c_idx] = true;
            for p in &pages {
                if p.live_rows() == 0 {
                    continue;
                }
                if all_int {
                    if Some(c_idx) == pk_col {
                        if max_int_val < p.min_rowid || min_int_val > p.max_rowid {
                            continue;
                        }
                    } else if let Some(zm) = p.zone_maps.get(c_idx) {
                        if let (Some(Value::Integer(lo)), Some(Value::Integer(hi))) =
                            (&zm.min_val, &zm.max_val)
                        {
                            if max_int_val < *lo || min_int_val > *hi {
                                continue;
                            }
                        }
                    }
                }
                if batch_hashes.len() <= 32 {
                    if let Some(Some(bf)) = p.blooms.get(c_idx) {
                        let any_hit = batch_hashes
                            .values()
                            .flat_map(|b| b.iter())
                            .any(|v| bf.might_contain(v));
                        if !any_hit {
                            continue;
                        }
                    }
                }
                let page_rows = self.storage.read_pax_page(&schema, p, Some(&needed))?;
                for (slot, ex) in page_rows.iter().enumerate() {
                    if p.is_deleted(slot as u32) {
                        continue;
                    }
                    if let Some(ign) = ignore_rowids {
                        if ign.contains(&ex.rowid) {
                            continue;
                        }
                    }
                    let ev = &ex.values[c_idx];
                    if let Some(h) = hash_value(ev) {
                        if let Some(bucket) = batch_hashes.get(&h) {
                            if bucket.iter().any(|nv| nv.sql_cmp(ev).is_eq()) {
                                return Err(Error::InvalidData(format!(
                                    "UNIQUE constraint failed on '{}.{}': value {} already exists",
                                    schema.name, col_name, ev
                                )));
                            }
                        }
                    }
                }
            }
        }

        // Also enforce CREATE UNIQUE INDEX (single-column or composite multi-column!)
        let unique_indexes: Vec<(String, Vec<usize>)> = self
            .catalog
            .indexes
            .iter()
            .filter(|ix| ix.unique && ix.table_name.eq_ignore_ascii_case(&schema.name))
            .filter_map(|ix| {
                let cis: Option<Vec<usize>> = ix
                    .columns
                    .iter()
                    .map(|c| schema.col_index(c))
                    .collect();
                cis.map(|v| (ix.name.clone(), v))
            })
            .collect();

        for (ix_name, cis) in unique_indexes {
            let mut batch_map: HashMap<u64, Vec<Vec<Value>>> = HashMap::new();
            for r in new_rows {
                let tup: Vec<Value> = cis.iter().map(|&ci| r.values[ci].clone()).collect();
                if let Some(h) = hash_key_tuple(&tup) {
                    let bucket = batch_map.entry(h).or_default();
                    if bucket
                        .iter()
                        .any(|ex| ex.iter().zip(&tup).all(|(a, b)| a.sql_cmp(b).is_eq()))
                    {
                        return Err(Error::InvalidData(format!(
                            "UNIQUE index '{}' failed on '{}': duplicate key {:?}",
                            ix_name, schema.name, tup
                        )));
                    }
                    bucket.push(tup);
                }
            }
            if batch_map.is_empty() {
                continue;
            }
            let key = schema.name.to_ascii_lowercase();
            if let Some(hot) = self.hot_buffers.get(&key) {
                for ex in hot.iter() {
                    if let Some(ign) = ignore_rowids {
                        if ign.contains(&ex.rowid) {
                            continue;
                        }
                    }
                    let tup: Vec<Value> = cis.iter().map(|&ci| ex.values[ci].clone()).collect();
                    if let Some(h) = hash_key_tuple(&tup) {
                        if let Some(bucket) = batch_map.get(&h) {
                            if bucket
                                .iter()
                                .any(|nv| nv.iter().zip(&tup).all(|(a, b)| a.sql_cmp(b).is_eq()))
                            {
                                return Err(Error::InvalidData(format!(
                                    "UNIQUE index '{}' failed on '{}': key {:?} already exists",
                                    ix_name, schema.name, tup
                                )));
                            }
                        }
                    }
                }
            }
            let pages = self.catalog.tables[t_idx].pages.clone();
            let mut needed = vec![false; schema.columns.len()];
            for &ci in &cis {
                needed[ci] = true;
            }
            for p in &pages {
                if p.live_rows() == 0 {
                    continue;
                }
                let page_rows = self.storage.read_pax_page(&schema, p, Some(&needed))?;
                for (slot, ex) in page_rows.iter().enumerate() {
                    if p.is_deleted(slot as u32) {
                        continue;
                    }
                    if let Some(ign) = ignore_rowids {
                        if ign.contains(&ex.rowid) {
                            continue;
                        }
                    }
                    let tup: Vec<Value> = cis.iter().map(|&ci| ex.values[ci].clone()).collect();
                    if let Some(h) = hash_key_tuple(&tup) {
                        if let Some(bucket) = batch_map.get(&h) {
                            if bucket
                                .iter()
                                .any(|nv| nv.iter().zip(&tup).all(|(a, b)| a.sql_cmp(b).is_eq()))
                            {
                                return Err(Error::InvalidData(format!(
                                    "UNIQUE index '{}' failed on '{}': key {:?} already exists",
                                    ix_name, schema.name, tup
                                )));
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    // ========================================================================
    // DML: Insert, Bulk Insert, Scan, Parallel Vectorized Analytics, Update, Delete
    // ========================================================================

    pub fn insert_row(&mut self, table: &str, values: Vec<Value>) -> Result<i64> {
        let ids = self.insert_batch_returning_rowids(table, vec![values])?;
        Ok(ids[0])
    }

    pub fn insert_batch(&mut self, table: &str, batch: Vec<Vec<Value>>) -> Result<usize> {
        Ok(self.insert_batch_returning_rowids(table, batch)?.len())
    }

    fn insert_batch_returning_rowids(
        &mut self,
        table: &str,
        batch: Vec<Vec<Value>>,
    ) -> Result<Vec<i64>> {
        self.require_writable()?;
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let idx = self
            .find_table_idx(table)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;

        let schema = self.catalog.tables[idx].schema.clone();
        let pk_col = schema.integer_pk_col();
        let mut next_rowid = schema.next_rowid;

        let mut rows = Vec::with_capacity(batch.len());
        let mut rowids = Vec::with_capacity(batch.len());
        for raw_vals in batch {
            if raw_vals.len() != schema.columns.len() {
                return Err(Error::InvalidData(format!(
                    "Expected {} values for table '{}', got {}",
                    schema.columns.len(),
                    schema.name,
                    raw_vals.len()
                )));
            }
            let mut coerced = Vec::with_capacity(schema.columns.len());
            for (c_idx, (v, col_def)) in raw_vals.iter().zip(&schema.columns).enumerate() {
                let cv = v.coerce_for_column(col_def.col_type)?;
                if (col_def.not_null || col_def.primary_key)
                    && cv.is_null()
                    && Some(c_idx) != pk_col
                {
                    return Err(Error::InvalidData(format!(
                        "NOT NULL constraint failed on '{}.{}'",
                        schema.name, col_def.name
                    )));
                }
                coerced.push(cv);
            }
            let rowid = if let Some(pk_i) = pk_col {
                match coerced[pk_i] {
                    Value::Integer(id) => {
                        if id >= next_rowid {
                            next_rowid = id.saturating_add(1);
                        }
                        id
                    }
                    Value::Null => {
                        let id = next_rowid;
                        next_rowid = next_rowid.saturating_add(1);
                        coerced[pk_i] = Value::Integer(id);
                        id
                    }
                    _ => unreachable!(),
                }
            } else {
                let id = next_rowid;
                next_rowid = next_rowid.saturating_add(1);
                id
            };
            rowids.push(rowid);
            rows.push(Row {
                rowid,
                values: coerced,
            });
        }

        // Enforce CHECK, UNIQUE/PK, and FOREIGN KEY constraints
        self.check_row_constraints(&schema, &rows)?;
        self.check_unique_constraints(table, &schema, &rows, None)?;
        self.check_foreign_keys_on_write(&schema, &rows)?;
        let held = self.hold_write(&rows)?;
        self.keep_for_transaction(held);

        self.catalog.tables[idx].schema.next_rowid = next_rowid;
        let canonical = self.catalog.tables[idx].schema.name.clone();
        let key = canonical.to_ascii_lowercase();
        let hot = self.hot_buffers.entry(key.clone()).or_default();
        let hot_len = hot.len();
        hot.extend(rows.clone());

        let op = WalOp::InsertRows {
            table_name: canonical,
            rows,
        };
        if let Err(e) = self.record_wal_op(op) {
            self.catalog.tables[idx].schema.next_rowid = schema.next_rowid;
            self.hot_buffers.entry(key).or_default().truncate(hot_len);
            return Err(e);
        }
        Ok(rowids)
    }

    pub fn bulk_insert(&mut self, table: &str, mut batch: Vec<Vec<Value>>) -> Result<usize> {
        self.require_writable()?;
        if batch.is_empty() {
            return Ok(0);
        }
        if self.active_tx.as_ref().is_some_and(|tx| !tx.staged_import) {
            return self.insert_batch(table, batch);
        }
        let idx = self
            .find_table_idx(table)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;

        let schema = self.catalog.tables[idx].schema.clone();
        let pk_col = schema.integer_pk_col();
        let mut next_rowid = schema.next_rowid;
        let mut rows = Vec::with_capacity(batch.len());

        // A part stops at its first bad row, and the first part with one decides the error.
        let checked = for_row_parts(&self.pool, &mut batch, |part| -> Result<usize> {
            let mut bytes = 0;
            for values in part {
                if values.len() != schema.columns.len() {
                    return Err(Error::InvalidData("Column count mismatch".into()));
                }
                for (c_idx, (v, col_def)) in values.iter_mut().zip(&schema.columns).enumerate() {
                    *v = std::mem::replace(v, Value::Null).into_column_type(col_def.col_type)?;
                    if (col_def.not_null || col_def.primary_key)
                        && v.is_null()
                        && Some(c_idx) != pk_col
                    {
                        return Err(Error::InvalidData(format!(
                            "NOT NULL constraint failed on '{}.{}'",
                            schema.name, col_def.name
                        )));
                    }
                }
                values.shrink_to_fit();
                bytes += std::mem::size_of::<Row>() + memory::values_bytes(values);
            }
            Ok(bytes)
        });
        let mut new_bytes = 0;
        for bytes in checked {
            new_bytes += bytes?;
        }

        for mut values in batch {
            let rowid = if let Some(pk_i) = pk_col {
                match values[pk_i] {
                    Value::Integer(id) => {
                        if id >= next_rowid {
                            next_rowid = id.saturating_add(1);
                        }
                        id
                    }
                    Value::Null => {
                        let id = next_rowid;
                        next_rowid = next_rowid.saturating_add(1);
                        values[pk_i] = Value::Integer(id);
                        id
                    }
                    _ => unreachable!(),
                }
            } else {
                let id = next_rowid;
                next_rowid = next_rowid.saturating_add(1);
                id
            };
            rows.push(Row { rowid, values });
        }

        let mut held = self.memory.hold();
        held.add(&format!("Loading rows into '{}'", schema.name), || {
            // The rows are in memory once as values and once in encoded pages.
            2 * (self.bulk_bytes + new_bytes) + self.pending_index_bytes(&schema, &rows)
        })?;

        if !schema.check_constraints.is_empty() {
            self.check_row_constraints(&schema, &rows)?;
        }
        self.check_unique_constraints(&schema.name, &schema, &rows, None)?;
        if self.foreign_keys_enabled && !schema.foreign_keys.is_empty() {
            self.check_foreign_keys_on_write(&schema, &rows)?;
        }

        let count = rows.len();
        let saved_next_rowid = self.catalog.tables[idx].schema.next_rowid;
        let saved_pages_len = self.catalog.tables[idx].pages.len();
        self.catalog.tables[idx].schema.next_rowid = next_rowid;
        let key = schema.name.to_ascii_lowercase();
        let flush_thresh = if schema.cluster_by.is_empty() {
            self.options.page_rows
        } else {
            self.options.page_rows * 16
        };
        let page_rows = self.options.page_rows;
        let profile = self.options.compression;

        let page_bytes = self.memory.share(memory::PAGE_BYTES);
        self.bulk_bytes += new_bytes;

        let combined_len = self.hot_buffers.get(&key).map(|b| b.len()).unwrap_or(0) + rows.len();
        if combined_len >= flush_thresh || self.bulk_bytes >= page_bytes {
            let mut to_flush = self
                .hot_buffers
                .remove(&key)
                .unwrap_or_default()
                .into_rows();
            let prev_hot_ids: HashSet<i64> = to_flush.iter().map(|r| r.rowid).collect();
            to_flush.extend(rows);
            if !schema.cluster_by.is_empty() {
                sort_rows_by_cluster(&schema, &mut to_flush);
            }
            // Rows that reach the byte limit before they fill a page go to disk as short pages.
            let full_len = match to_flush.len() / page_rows {
                0 => to_flush.len(),
                n => n * page_rows,
            };
            let sizes = for_row_parts(&self.pool, &mut to_flush, |part| -> Vec<usize> {
                part.iter().map(memory::row_bytes).collect()
            })
            .concat();
            let remainder = to_flush.split_off(full_len);

            let row_sizes = sizes.iter().copied();
            let chunks = memory::sized_page_chunks(&to_flush, row_sizes, page_rows, page_bytes);
            let write_res: Result<()> = (|| {
                let encoded = encode_pax_pages(&self.pool, &schema, &chunks, profile);
                for (chunk, page) in chunks.into_iter().zip(encoded) {
                    let meta = self.storage.write_encoded_pax_page(page?)?;
                    let pid = meta.page_id;
                    self.catalog.tables[idx].pages.push(meta.into());
                    self.update_indexes_for_new_page_unsorted(&schema, pid, chunk);
                }
                self.sort_pending_indexes_for_table(&schema.name);
                Ok(())
            })();

            if let Err(e) = write_res {
                // Restore table pages, next_rowid, and pre-existing hot rows on flush failure.
                let dropped: HashSet<u64> = self.catalog.tables[idx]
                    .pages
                    .drain(saved_pages_len..)
                    .map(|p| p.page_id)
                    .collect();
                for ix in &mut self.catalog.indexes {
                    if ix.table_name.eq_ignore_ascii_case(&schema.name) {
                        ix.remove_pages(&dropped);
                    }
                }
                self.catalog.tables[idx].schema.next_rowid = saved_next_rowid;
                self.bulk_bytes -= new_bytes;
                to_flush.extend(remainder);
                // The cluster sort mixed the old hot rows with the rejected ones.
                to_flush.retain(|r| prev_hot_ids.contains(&r.rowid));
                if !to_flush.is_empty() {
                    self.hot_buffers.insert(key, to_flush.into());
                }
                return Err(e);
            }
            // In glibc the workers wait for each other when they free what another thread allocated. A
            // load of 50,000 rows took 22 ms with them and 15 ms without. Windows and macOS are up to 15%
            // faster with them.
            if !cfg!(target_os = "linux") {
                for_row_parts(&self.pool, &mut to_flush, |part| {
                    part.iter_mut().for_each(|row| row.values = Vec::new());
                });
            }
            self.bulk_bytes = sizes[full_len..].iter().sum();
            if !remainder.is_empty() {
                self.hot_buffers.insert(key, remainder.into());
            }
        } else {
            self.hot_buffers.entry(key).or_default().extend(rows);
        }
        self.dirty = true;
        Ok(count)
    }

    /// Whether `append_column_pages` can load `rows` rows of `num_cols` columns. Tables with a key, an
    /// index, a constraint, `CLUSTER BY` or a BLOB column take rows, and so do those with rows that wait
    /// for a page. So does a load below a page that the checkpoint joins with the last page. An import
    /// must be able to roll the pages back.
    pub(crate) fn takes_columns(&self, table: &str, num_cols: usize, rows: u64) -> bool {
        let Some(idx) = self.find_table_idx(table) else { return false };
        let schema = &self.catalog.tables[idx].schema;
        let joins_last_page = rows < self.options.page_rows as u64
            && self.catalog.tables[idx].pages.last().is_some_and(|p| self.has_room(p));
        let plain = |c: &ColumnDef| !(c.primary_key || c.not_null || c.unique || c.col_type == ColumnType::Blob);
        !joins_last_page
            && schema.columns.len() == num_cols
            && schema.columns.iter().all(plain)
            && schema.cluster_by.is_empty()
            && schema.check_constraints.is_empty()
            && schema.foreign_keys.is_empty()
            && !self.catalog.indexes.iter().any(|ix| ix.table_name.eq_ignore_ascii_case(table))
            && self.hot_buffers.get(&table.to_ascii_lowercase()).is_none_or(|b| b.len() == 0)
            && self.active_tx.as_ref().is_some_and(|tx| tx.staged_import)
            && i64::try_from(rows).is_ok_and(|rows| schema.next_rowid.checked_add(rows).is_some())
    }

    /// Whether a checkpoint writes `page`, the last one of a table, again with the rows that wait.
    fn has_room(&self, page: &crate::storage::PageMeta) -> bool {
        (page.live_rows() as usize) < self.options.page_rows / 2
    }

    /// `bulk_insert` for a table that `takes_columns`. The rows take `bytes` as `memory::row_bytes`
    /// counts them. After an error the caller must roll the import back.
    pub(crate) fn append_column_pages(
        &mut self,
        table: &str,
        pages: Vec<ColumnPage>,
        bytes: usize,
        tries: &mut [ColumnTries],
    ) -> Result<()> {
        self.require_writable()?;
        let idx = self
            .find_table_idx(table)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;
        let schema = self.catalog.tables[idx].schema.clone();
        let mut held = self.memory.hold();
        held.add(&format!("Loading rows into '{}'", schema.name), || 2 * bytes)?;
        let profile = self.options.compression;
        for page in encode_column_pages(&self.pool, &schema, &pages, schema.next_rowid, profile, tries) {
            let meta = self.storage.write_encoded_pax_page(page?)?;
            self.catalog.tables[idx].pages.push(meta.into());
        }
        self.catalog.tables[idx].schema.next_rowid += pages.iter().map(|p| p.rows as i64).sum::<i64>();
        self.dirty = true;
        Ok(())
    }

    pub fn count_rows(&self, table: &str) -> Result<u64> {
        let idx = self
            .find_table_idx(table)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;
        let entry = &self.catalog.tables[idx];
        let mut total: u64 = entry.pages.iter().map(|p| p.live_rows() as u64).sum();
        let key = entry.schema.name.to_ascii_lowercase();
        if let Some(hot) = self.hot_buffers.get(&key) {
            total += hot.len() as u64;
        }
        Ok(total)
    }

    pub fn scan_all(&mut self, table: &str) -> Result<Vec<Row>> {
        self.scan_filtered(table, None, None)
    }

    pub fn scan_filtered(
        &mut self,
        table: &str,
        where_clause: Option<&Expr>,
        needed_cols: Option<&[bool]>,
    ) -> Result<Vec<Row>> {
        let (rows, _) = self.scan_filtered_with_metrics(table, where_clause, needed_cols)?;
        Ok(rows)
    }

    /// Parallel vectorized columnar streaming GROUP BY executor (single-column and multi-column,
    /// PostgreSQL-style Gather + Partial HashAggregate across worker threads).
    pub fn vectorized_group_by(
        &mut self,
        table: &str,
        group_keys: &[VecGroupKey],
        agg_kinds: &[VecAggKind],
        vec_filter: Option<&VecFilter>,
        where_expr: Option<&Expr>,
        needed_cols: &[bool],
    ) -> Result<(Vec<(Vec<Value>, Vec<Value>)>, ScanMetrics)> {
        let limit = usize::MAX;
        self.group_by_up_to(limit, table, group_keys, agg_kinds, vec_filter, where_expr, needed_cols)
            .map(|found| found.expect("no limit on the groups"))
            .map(|(groups, metrics)| (groups.into_rows(), metrics))
    }

    /// `vectorized_group_by` that stops with `None` if a worker holds more than `limit` groups, or four
    /// times as many with one TEXT key. Keys that are all texts with small dictionaries have a limit of at least
    /// `MAX_TYPED_GROUPS`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn group_by_up_to(
        &mut self,
        limit: usize,
        table: &str,
        group_keys: &[VecGroupKey],
        agg_kinds: &[VecAggKind],
        vec_filter: Option<&VecFilter>,
        where_expr: Option<&Expr>,
        needed_cols: &[bool],
    ) -> Result<Option<(TypedGroups, ScanMetrics)>> {
        let idx = self
            .find_table_idx(table)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;
        let schema = self.catalog.tables[idx].schema.clone();
        let pages = self.catalog.tables[idx].pages.clone();
        let key = schema.name.to_ascii_lowercase();

        let mut metrics = ScanMetrics {
            total_pages: pages.len(),
            ..Default::default()
        };

        let mut candidate_indices: Vec<usize> = Vec::with_capacity(pages.len());
        for (p_i, page_meta) in pages.iter().enumerate() {
            if page_meta.live_rows() == 0 {
                continue;
            }
            if let Some(expr) = where_expr {
                let (zm_ok, bloom_ok) = page_might_match(
                    expr,
                    &schema,
                    page_meta.min_rowid,
                    page_meta.max_rowid,
                    page_meta.row_count,
                    &page_meta.zone_maps,
                    &page_meta.blooms,
                );
                if !zm_ok {
                    metrics.pruned_by_zonemap += 1;
                    continue;
                }
                if !bloom_ok {
                    metrics.pruned_by_bloom += 1;
                    continue;
                }
            }
            candidate_indices.push(p_i);
        }

        metrics.pages_scanned = candidate_indices.len();
        let new_table = || {
            let mut table = VectorGroupTable::new(group_keys.to_vec(), agg_kinds.to_vec());
            table.max_groups = limit;
            table
        };
        let is_full = |t: &VectorGroupTable| t.is_full || t.group_count() > limit.max(sql::MAX_TYPED_GROUPS);
        // About 920 different keys in 1,024 rows are what 4,600 keys in random order give.
        // A page has no dictionary if its texts hardly repeat.
        let many_keys = |batch: &ColumnBatch| match group_keys {
            [VecGroupKey::Column(c)] => match &batch.columns[*c] {
                Some(ColumnVector::Int64 { data, .. }) => {
                    let mut sample: Vec<i64> = data.iter().take(1024).copied().collect();
                    sample.sort_unstable();
                    sample.dedup();
                    sample.len() > 920
                }
                Some(ColumnVector::Text { .. }) => true,
                _ => false,
            },
            _ => false,
        };
        let mut group_table = new_table();
        let what = format!("GROUP BY on '{}'", schema.name);
        let batch_bytes = |p_i: usize| scan::decoded_bytes(&pages[p_i], &schema, Some(needed_cols));
        let mut groups_held = self.memory.hold();

        // Parallel vectorized scan + partial aggregation across worker pool!
        let num_workers = self.pool.worker_count();
        let cand_rows: usize = candidate_indices
            .iter()
            .map(|&pi| pages[pi].row_count as usize)
            .sum();
        if (candidate_indices.len() >= 4 || (candidate_indices.len() >= 2 && cand_rows >= 16_384))
            && num_workers > 1
        {
            let eff_workers = self.memory.workers(num_workers.min(candidate_indices.len()), || {
                candidate_indices.iter().map(|&p_i| batch_bytes(p_i)).max().unwrap_or(0)
            });
            metrics.parallel_workers = eff_workers;
            let (path, cache) = (&self.path, &self.cache);
            let pages_ref = &pages;
            let cand_ref = &candidate_indices;
            let schema_ref = &schema;
            let memory = &self.memory;
            let stop = std::sync::atomic::AtomicBool::new(false);

            let partials: Vec<Result<(VectorGroupTable, Held)>> =
                self.pool.execute_shards(eff_workers, |shard_id, total_shards| {
                    let mut local = new_table();
                    let (mut page_held, mut held) = (memory.hold(), memory.hold());
                    let chunk = (cand_ref.len() + total_shards - 1) / total_shards;
                    let start = shard_id * chunk;
                    if start >= cand_ref.len() {
                        return Ok((local, held));
                    }
                    let end = (start + chunk).min(cand_ref.len());
                    let mut reader = PageReader::new(path, cache);
                    for &p_i in &cand_ref[start..end] {
                        if stop.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        let page_meta = &pages_ref[p_i];
                        page_held.set(&what, || batch_bytes(p_i))?;
                        let batch = reader.batch(schema_ref, page_meta, needed_cols, false)?;
                        if limit == sql::MAX_TYPED_GROUPS && p_i == cand_ref[start] && where_expr.is_none() && many_keys(&batch) {
                            stop.store(true, std::sync::atomic::Ordering::Relaxed);
                            break;
                        }
                        local.ingest_batch(&batch, &page_meta.deleted_slots, vec_filter)?;
                        cache.buffers.give_columns(batch.columns);
                        if is_full(&local) {
                            stop.store(true, std::sync::atomic::Ordering::Relaxed);
                            break;
                        }
                        held.set(&what, || local.mem_bytes())?;
                    }
                    Ok((local, held))
                });
            if stop.into_inner() {
                return Ok(None);
            }
            let mut partials_iter = partials.into_iter();
            if let Some(first_res) = partials_iter.next() {
                (group_table, groups_held) = first_res?;
            }
            for part_res in partials_iter {
                let (part, held) = part_res?;
                group_table.merge_from(part);
                groups_held.absorb(held);
            }
        } else {
            let mut reader = PageReader::new(&self.path, &self.cache);
            for &p_i in &candidate_indices {
                let page_meta = &pages[p_i];
                let mut page_held = self.memory.hold();
                page_held.add(&what, || batch_bytes(p_i))?;
                let batch = reader.batch(&schema, page_meta, needed_cols, false)?;
                group_table.ingest_batch(&batch, &page_meta.deleted_slots, vec_filter)?;
                self.cache.buffers.give_columns(batch.columns);
                if is_full(&group_table) {
                    return Ok(None);
                }
                groups_held.set(&what, || group_table.mem_bytes())?;
            }
        }

        // Also ingest any unflushed hot-buffer rows
        if let Some(hot) = self.hot_buffers.get(&key) {
            if !hot.is_empty() {
                let n = hot.len();
                let mut cols: Vec<Option<ColumnVector>> = vec![None; schema.columns.len()];
                for (c_idx, col_def) in schema.columns.iter().enumerate() {
                    if needed_cols[c_idx] {
                        let vals = hot.map_to_vec(|r| r.values[c_idx].clone());
                        cols[c_idx] = Some(ColumnVector::from_values(col_def.col_type, vals));
                    }
                }
                let hot_batch = ColumnBatch {
                    row_count: n,
                    rowids: hot.map_to_vec(|r| r.rowid),
                    columns: cols,
                };
                // The pages are done, so starting again would cost more.
                if limit > 0 || !candidate_indices.is_empty() {
                    group_table.max_groups = usize::MAX;
                }
                group_table.ingest_batch(&hot_batch, &[], vec_filter)?;
                if group_table.is_full {
                    return Ok(None);
                }
                groups_held.set(&what, || group_table.mem_bytes())?;
            }
        }

        let groups = TypedGroups::new(group_table);
        let int_sum = |(agg, kind): (usize, &VecAggKind)| match kind {
            VecAggKind::Sum(c) if schema.columns[*c].col_type == types::ColumnType::Integer => Some(agg),
            _ => None,
        };
        let int_sums: Vec<usize> = agg_kinds.iter().enumerate().filter_map(int_sum).collect();
        if int_sums.iter().any(|&agg| groups.overflowed(agg)) {
            return Err(vector::integer_overflow());
        }
        Ok(Some((groups, metrics)))
    }

    /// Ultra-fast zero-clone indexed point lookup (supports both Hash and B-Tree indexes!).
    pub fn fast_indexed_point_lookup(
        &mut self,
        table: &str,
        filter_col_idx: usize,
        target_val: &Value,
        proj_cols: &[Option<usize>],
    ) -> Result<Option<(Vec<Vec<Value>>, ScanMetrics)>> {
        let t_idx = match self.find_table_idx(table) {
            Some(i) => i,
            None => return Err(Error::Schema(format!("No such table: '{}'", table))),
        };
        let schema = &self.catalog.tables[t_idx].schema;
        let col_name = &schema.columns[filter_col_idx].name;

        // Find any index where `col_name` is the sole column (Hash) or leading column (BTree)
        let ix_idx = match self.catalog.indexes.iter().position(|i| {
            i.table_name.eq_ignore_ascii_case(&schema.name)
                && i.columns
                    .first()
                    .map(|c| c.eq_ignore_ascii_case(col_name))
                    .unwrap_or(false)
                && (i.kind == IndexKind::BTree || i.columns.len() == 1)
        }) {
            Some(i) => i,
            None => return self.fast_pk_point_lookup(t_idx, filter_col_idx, target_val, proj_cols),
        };

        let total_pages = self.catalog.tables[t_idx].pages.len();
        let index_name = self.catalog.indexes[ix_idx].name.clone();
        let index_kind = self.catalog.indexes[ix_idx].kind;

        if target_val.is_null() {
            return Ok(Some((
                Vec::new(),
                ScanMetrics {
                    total_pages,
                    pruned_by_index: total_pages,
                    index_used: Some(index_name),
                    ..Default::default()
                },
            )));
        }

        let mut metrics = ScanMetrics {
            total_pages,
            index_used: Some(index_name),
            ..Default::default()
        };

        let mut matched_locs: Vec<(u64, u32)> = Vec::new();
        let needs_hash_recheck = match index_kind {
            IndexKind::Hash => {
                let (by_page, bread) =
                    self.lookup_hash_index(ix_idx, &[vec![target_val.clone()]])?;
                metrics.index_blocks_read += bread;
                for (pid, slots) in by_page {
                    for slot in slots {
                        matched_locs.push((pid, slot));
                    }
                }
                true
            }
            IndexKind::BTree => {
                let spec = BTreeScanSpec {
                    prefix_eq: vec![target_val.clone()],
                    range_lo: RangeBound::Unbounded,
                    range_hi: RangeBound::Unbounded,
                };
                let (by_page, bread) = self.lookup_btree_index(ix_idx, &[spec])?;
                metrics.index_blocks_read += bread;
                for (pid, slots) in by_page {
                    for slot in slots {
                        matched_locs.push((pid, slot));
                    }
                }
                false // B-tree stores exact keys: zero hash-collision recheck needed!
            }
        };
        matched_locs.sort_unstable();
        matched_locs.dedup();

        let mut unique_pids: Vec<u64> = matched_locs.iter().map(|&(p, _)| p).collect();
        unique_pids.dedup();
        metrics.pages_scanned = unique_pids.len();
        metrics.pruned_by_index = total_pages.saturating_sub(unique_pids.len());

        self.read_point_rows(
            t_idx,
            filter_col_idx,
            target_val,
            proj_cols,
            matched_locs,
            needs_hash_recheck,
            metrics,
        )
        .map(Some)
    }

    /// Point lookup on the `INTEGER PRIMARY KEY`: finds the slot in the rowid chunks of the pages
    /// whose rowid range holds the key.
    fn fast_pk_point_lookup(
        &mut self,
        t_idx: usize,
        pk_col: usize,
        target_val: &Value,
        proj_cols: &[Option<usize>],
    ) -> Result<Option<(Vec<Vec<Value>>, ScanMetrics)>> {
        let table = &self.catalog.tables[t_idx];
        let id = match target_val {
            Value::Integer(id) if table.schema.integer_pk_col() == Some(pk_col) => *id,
            _ => return Ok(None),
        };
        let candidates: Vec<usize> = (0..table.pages.len())
            .filter(|&i| {
                let p = &table.pages[i];
                p.live_rows() > 0 && p.min_rowid <= id && id <= p.max_rowid
            })
            .collect();
        // `CLUSTER BY` and random keys make page ranges overlap. The parallel scan is faster
        // when their rowids do not fit in the cache.
        if candidates.len() > self.options.cache_pages {
            return Ok(None);
        }

        let metrics = ScanMetrics {
            total_pages: table.pages.len(),
            pruned_by_zonemap: table.pages.len() - candidates.len(),
            pages_scanned: candidates.len(),
            ..Default::default()
        };
        let prev_hits = self.cache.hits;
        let mut matched_locs: Vec<(u64, u32)> = Vec::new();
        for p_i in candidates {
            let storage = &mut self.storage;
            let table = &self.catalog.tables[t_idx];
            let page_meta = &table.pages[p_i];
            let pid = page_meta.page_id;
            let rowids = self.cache.get_or_load_col(pid, u32::MAX, || {
                storage.read_pax_column(&table.schema, page_meta, None)
            })?;
            if let ColumnVector::Int64 { data, .. } = rowids {
                let slots = data.iter().enumerate().filter(|&(_, &r)| r == id);
                matched_locs.extend(slots.map(|(slot, _)| (pid, slot as u32)));
            }
        }
        let cache_hits = (self.cache.hits - prev_hits) as usize;

        let (rows, mut metrics) =
            self.read_point_rows(t_idx, pk_col, target_val, proj_cols, matched_locs, false, metrics)?;
        // Count pages, not the columns read from them.
        metrics.cache_hits = cache_hits;
        Ok(Some((rows, metrics)))
    }

    /// Reads `proj_cols` of the matched slots through the column cache, then adds buffered rows.
    #[allow(clippy::too_many_arguments)]
    fn read_point_rows(
        &mut self,
        t_idx: usize,
        filter_col_idx: usize,
        target_val: &Value,
        proj_cols: &[Option<usize>],
        matched_locs: Vec<(u64, u32)>,
        needs_hash_recheck: bool,
        mut metrics: ScanMetrics,
    ) -> Result<(Vec<Vec<Value>>, ScanMetrics)> {
        let table_name = self.catalog.tables[t_idx].schema.name.clone();
        let int_pk_col = self.catalog.tables[t_idx].schema.integer_pk_col();
        let col_key_for = |opt_c: Option<usize>| -> u32 {
            match opt_c {
                None => u32::MAX,
                Some(c) if Some(c) == int_pk_col => u32::MAX,
                Some(c) => c as u32,
            }
        };

        let mut held = self.memory.hold();
        // Only a memory limit reads this name.
        let what = self.memory.limit.map(|_| format!("The rows of '{}'", table_name)).unwrap_or_default();
        held.add(&what, || 2 * std::mem::size_of_val(matched_locs.as_slice()))?;
        let mut out_rows: Vec<Vec<Value>> = Vec::new();
        let filter_ck = col_key_for(Some(filter_col_idx));

        for (pid, slot) in matched_locs {
            let pages = &self.catalog.tables[t_idx].pages;
            let p_pos = match pages.binary_search_by_key(&pid, |p| p.page_id) {
                Ok(p) => p,
                Err(_) => match pages.iter().position(|p| p.page_id == pid) {
                    Some(p) => p,
                    None => continue,
                },
            };
            if self.catalog.tables[t_idx].pages[p_pos].is_deleted(slot) {
                continue;
            }

            if needs_hash_recheck {
                let prev_hits = self.cache.hits;
                let storage = &mut self.storage;
                let schema_ref = &self.catalog.tables[t_idx].schema;
                let page_meta = &self.catalog.tables[t_idx].pages[p_pos];
                let matched = self
                    .cache
                    .get_or_load_col(pid, filter_ck, || {
                        storage.read_pax_column(schema_ref, page_meta, Some(filter_col_idx))
                    })?
                    .eq_value_at(slot as usize, target_val);
                if self.cache.hits > prev_hits {
                    metrics.cache_hits += 1;
                }
                if !matched {
                    continue;
                }
            }

            let mut row_vals = Vec::with_capacity(proj_cols.len());
            let mut counted_hit = false;
            for &pc in proj_cols {
                let ck = col_key_for(pc);
                let prev_hits = self.cache.hits;
                let storage = &mut self.storage;
                let schema_ref = &self.catalog.tables[t_idx].schema;
                let page_meta = &self.catalog.tables[t_idx].pages[p_pos];
                let v = self
                    .cache
                    .get_or_load_col(pid, ck, || {
                        storage.read_pax_column(schema_ref, page_meta, pc)
                    })?
                    .get_value(slot as usize);
                if self.cache.hits > prev_hits && !needs_hash_recheck && !counted_hit {
                    metrics.cache_hits += 1;
                    counted_hit = true;
                }
                row_vals.push(v);
            }
            held.add(&what, || memory::values_bytes(&row_vals))?;
            out_rows.push(row_vals);
        }

        let key = table_name.to_ascii_lowercase();
        if let Some(hot) = self.hot_buffers.get(&key) {
            for r in hot.iter() {
                if r.values[filter_col_idx].sql_cmp(target_val).is_eq() {
                    let mut row_vals = Vec::with_capacity(proj_cols.len());
                    for &pc in proj_cols {
                        match pc {
                            None => row_vals.push(Value::Integer(r.rowid)),
                            Some(ci) => row_vals.push(r.values[ci].clone()),
                        }
                    }
                    out_rows.push(row_vals);
                }
            }
        }

        Ok((out_rows, metrics))
    }

    pub fn scan_filtered_with_metrics(
        &mut self,
        table: &str,
        where_clause: Option<&Expr>,
        needed_cols: Option<&[bool]>,
    ) -> Result<(Vec<Row>, ScanMetrics)> {
        self.scan_filtered_with_alias(table, None, where_clause, needed_cols)
    }

    pub fn scan_filtered_with_alias(
        &mut self,
        table: &str,
        alias: Option<&str>,
        where_clause: Option<&Expr>,
        needed_cols: Option<&[bool]>,
    ) -> Result<(Vec<Row>, ScanMetrics)> {
        let idx = self
            .find_table_idx(table)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;
        let schema = self.catalog.tables[idx].schema.clone();
        let pages = self.catalog.tables[idx].pages.clone();
        let key = schema.name.to_ascii_lowercase();

        let mut metrics = ScanMetrics {
            total_pages: pages.len(),
            ..Default::default()
        };

        let eff_alias = alias.unwrap_or(&schema.name);
        let eval_schema = EvalSchema::from_single(eff_alias, &schema).with_now(self.stmt_now);

        // Step 1: Composite & Range B-Tree / Hash Secondary Index lookup!
        let mut allowed_locs: Option<HashMap<u64, Vec<u32>>> = None;
        if let Some(expr) = where_clause {
            let preds = extract_column_predicates(expr);
            if let Some((ix_idx, plan)) = self.match_index_plan(&schema.name, &preds) {
                let ix_name = self.catalog.indexes[ix_idx].name.clone();
                let (matched_locs, b_read) = match plan {
                    IndexPlan::Hash(tuples) => self.lookup_hash_index(ix_idx, &tuples)?,
                    IndexPlan::BTree(specs) => self.lookup_btree_index(ix_idx, &specs)?,
                };
                metrics.index_blocks_read += b_read;
                metrics.index_used = Some(ix_name);
                allowed_locs = Some(matched_locs);
            }
        }

        let mut candidate_pages: Vec<(usize, Option<&[u32]>)> = Vec::new();
        for (p_i, page_meta) in pages.iter().enumerate() {
            if page_meta.live_rows() == 0 {
                continue;
            }
            let slot_filter: Option<&[u32]> = if let Some(ref locs) = allowed_locs {
                match locs.get(&page_meta.page_id) {
                    Some(slots) => Some(slots.as_slice()),
                    None => {
                        metrics.pruned_by_index += 1;
                        continue;
                    }
                }
            } else {
                None
            };
            if let Some(expr) = where_clause {
                let (zm_ok, bloom_ok) = page_might_match(
                    expr,
                    &schema,
                    page_meta.min_rowid,
                    page_meta.max_rowid,
                    page_meta.row_count,
                    &page_meta.zone_maps,
                    &page_meta.blooms,
                );
                if !zm_ok {
                    metrics.pruned_by_zonemap += 1;
                    continue;
                }
                if !bloom_ok {
                    metrics.pruned_by_bloom += 1;
                    continue;
                }
            }
            candidate_pages.push((p_i, slot_filter));
        }

        let typed = where_clause.and_then(|e| Plan::for_filter(self, &schema, eff_alias, e));

        let what = format!("The rows of '{}'", schema.name);
        let page_bytes = |p_i: usize| scan::decoded_bytes(&pages[p_i], &schema, needed_cols);
        let mut results: Vec<Row> = Vec::new();
        let mut results_held = self.memory.hold();
        results_held.add(&what, || {
            let slots = allowed_locs.iter().flat_map(|locs| locs.values()).map(|s| s.len());
            slots.sum::<usize>() * std::mem::size_of::<u32>()
        })?;

        // Parallel Sequential Scan & Filter when scanning >= 4 pages (or >= 2 pages totaling >= 16,384 rows)!
        let num_workers = self.pool.worker_count();
        let cand_rows: usize = candidate_pages
            .iter()
            .map(|&(pi, _)| pages[pi].row_count as usize)
            .sum();
        if (candidate_pages.len() >= 4 || (candidate_pages.len() >= 2 && cand_rows >= 16_384))
            && num_workers > 1
            && allowed_locs.is_none()
        {
            let eff_workers = self.memory.workers(num_workers.min(candidate_pages.len()), || {
                candidate_pages.iter().map(|&(p_i, _)| page_bytes(p_i)).max().unwrap_or(0)
            });
            metrics.parallel_workers = eff_workers;
            metrics.pages_scanned = candidate_pages.len();
            let (path, cache) = (&self.path, &self.cache);
            let pages_ref = &pages;
            let cand_ref = &candidate_pages;
            let schema_ref = &schema;
            let es_ref = &eval_schema;
            let memory = &self.memory;

            let shard_results: Vec<Result<(Vec<Row>, Held)>> =
                self.pool.execute_shards(eff_workers, |shard_id, total_shards| {
                    let (mut page_held, mut held) = (memory.hold(), memory.hold());
                    let chunk = (cand_ref.len() + total_shards - 1) / total_shards;
                    let start = shard_id * chunk;
                    if start >= cand_ref.len() {
                        return Ok((Vec::new(), held));
                    }
                    let end = (start + chunk).min(cand_ref.len());
                    let mut reader = PageReader::new(path, cache);
                    let mut local = Vec::new();
                    for &(p_i, _) in &cand_ref[start..end] {
                        let page_meta = &pages_ref[p_i];
                        let kept = local.len();
                        page_held.set(&what, || page_bytes(p_i))?;
                        if let Some(expr) = where_clause {
                            local.extend(scan::matching_rows(
                                expr,
                                typed.as_ref(),
                                es_ref,
                                schema_ref,
                                page_meta,
                                needed_cols,
                                |cols, rowids| reader.batch(schema_ref, page_meta, cols, rowids),
                            )?);
                        } else {
                            let page_rows =
                                reader.rows(schema_ref, page_meta, needed_cols)?;
                            let live = page_rows.into_iter().enumerate();
                            let live = live.filter(|&(slot, _)| !page_meta.is_deleted(slot as u32));
                            local.extend(live.map(|(_, row)| row));
                        }
                        held.add(&what, || local[kept..].iter().map(memory::row_bytes).sum())?;
                    }
                    Ok((local, held))
                });
            for sr in shard_results {
                let (rows, held) = sr?;
                results.extend(rows);
                results_held.absorb(held);
            }
        } else {
            let mut counted = 0;
            for (p_i, slot_filter) in candidate_pages {
                let page_meta = &pages[p_i];
                metrics.pages_scanned += 1;
                results_held.add(&what, || results[counted..].iter().map(memory::row_bytes).sum())?;
                counted = results.len();
                let mut page_held = self.memory.hold();
                page_held.add(&what, || page_bytes(p_i))?;

                let Some(slots) = slot_filter else {
                    let mut reader = PageReader::new(&self.path, &self.cache);
                    if let Some(expr) = where_clause {
                        results.extend(scan::matching_rows(
                            expr,
                            typed.as_ref(),
                            &eval_schema,
                            &schema,
                            page_meta,
                            needed_cols,
                            |cols, rowids| reader.batch(&schema, page_meta, cols, rowids),
                        )?);
                    } else {
                        let live = reader.rows(&schema, page_meta, needed_cols)?.into_iter().enumerate();
                        let live = live.filter(|&(slot, _)| !page_meta.is_deleted(slot as u32));
                        results.extend(live.map(|(_, row)| row));
                    }
                    continue;
                };
                let full;
                let page_rows = match self.cache.get(page_meta.page_id) {
                    Some(rows) => {
                        metrics.cache_hits += 1;
                        rows
                    }
                    None => {
                        full = self.storage.read_pax_page(&schema, page_meta, None)?;
                        self.cache.insert(page_meta.page_id, full.clone());
                        &full[..]
                    }
                };
                for &slot in slots.iter().filter(|&&slot| !page_meta.is_deleted(slot)) {
                    let Some(row) = page_rows.get(slot as usize) else { continue };
                    if let Some(expr) = where_clause {
                        if !keeps_row(expr, &eval_schema, &row.values, Some(row.rowid))? {
                            continue;
                        }
                    }
                    results.push(row.clone());
                }
            }
        }

        if let Some(hot) = self.hot_buffers.get(&key) {
            for row in hot.iter() {
                if let Some(expr) = where_clause {
                    if !keeps_row(expr, &eval_schema, &row.values, Some(row.rowid))? {
                        continue;
                    }
                }
                results.push(row.clone());
            }
        }
        results_held.set(&what, || results.iter().map(memory::row_bytes).sum())?;

        Ok((results, metrics))
    }

    fn mark_rowids_deleted_in_memory(
        &mut self,
        table: &str,
        target_rowids: &HashSet<i64>,
    ) -> Result<usize> {
        let mut undo = DeleteUndo::default();
        let res = self.mark_rowids_deleted_with_undo(table, target_rowids, &mut undo);
        if res.is_err() {
            self.undo_mark_deleted(table, undo);
        }
        res
    }

    /// Restores the rows that `mark_rowids_deleted_with_undo` removed.
    fn undo_mark_deleted(&mut self, table: &str, undo: DeleteUndo) {
        let Some(idx) = self.find_table_idx(table) else {
            return;
        };
        if !undo.hot.is_empty() {
            let hot = self.hot_buffers.entry(table.to_ascii_lowercase()).or_default();
            let mut rows = std::mem::take(hot).into_rows();
            for (pos, row) in undo.hot {
                rows.insert(pos, row);
            }
            *hot = rows.into();
        }
        for (page, slot) in undo.slots {
            let slots = &mut self.catalog.tables[idx].pages[page].deleted_slots;
            if let Ok(pos) = slots.binary_search(&slot) {
                slots.remove(pos);
            }
        }
    }

    fn mark_rowids_deleted_with_undo(
        &mut self,
        table: &str,
        target_rowids: &HashSet<i64>,
        undo: &mut DeleteUndo,
    ) -> Result<usize> {
        if target_rowids.is_empty() {
            return Ok(0);
        }
        let idx = match self.find_table_idx(table) {
            Some(i) => i,
            None => return Ok(0),
        };
        let schema = self.catalog.tables[idx].schema.clone();
        let key = schema.name.to_ascii_lowercase();
        let mut deleted_count = 0usize;

        if let Some(hot) = self.hot_buffers.get_mut(&key) {
            let mut pos = 0;
            hot.retain(|r| {
                let keep = !target_rowids.contains(&r.rowid);
                if !keep {
                    undo.hot.push((pos, r.clone()));
                }
                pos += 1;
                keep
            });
            deleted_count += undo.hot.len();
        }

        let num_pages = self.catalog.tables[idx].pages.len();
        for p_idx in 0..num_pages {
            let p_meta = self.catalog.tables[idx].pages[p_idx].clone();
            if p_meta.live_rows() == 0 {
                continue;
            }
            let any_in_range = target_rowids
                .iter()
                .any(|&id| id >= p_meta.min_rowid && id <= p_meta.max_rowid);
            if !any_in_range {
                continue;
            }
            // Read ONLY the rowids column chunk instead of reading & CRC-hashing the whole page!
            let rowids_cv = self.storage.read_pax_column(&schema, &p_meta, None)?;
            if let ColumnVector::Int64 { data: rowids, .. } = rowids_cv {
                let pm = &mut self.catalog.tables[idx].pages[p_idx];
                for (slot, &rid) in rowids.iter().enumerate() {
                    if target_rowids.contains(&rid) && pm.mark_deleted(slot as u32) {
                        undo.slots.push((p_idx, slot as u32));
                        deleted_count += 1;
                    }
                }
            }
        }
        Ok(deleted_count)
    }

    pub fn delete_where(&mut self, table: &str, where_clause: Option<&Expr>) -> Result<usize> {
        self.require_writable()?;
        let idx = self
            .find_table_idx(table)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;
        if let Some(count) = self.delete_by_zone_maps(idx, where_clause)? {
            return Ok(count);
        }
        let canonical = self.catalog.tables[idx].schema.name.clone();

        let matched = self.scan_filtered(table, where_clause, None)?;
        if matched.is_empty() {
            return Ok(0);
        }
        let mut held = self.memory.hold();
        held.add("DELETE", || {
            matched.iter().map(|r| memory::row_bytes(r) + memory::DELETED_ROW_BYTES).sum()
        })?;
        let mut ids_held = self.memory.hold();
        ids_held.add("DELETE", || matched.len() * memory::DELETED_ROW_BYTES)?;
        self.keep_for_transaction(ids_held);

        let has_refs = self.foreign_keys_enabled && !self.find_referencing_fks(&canonical).is_empty();
        if has_refs {
            // Use a unique internal savepoint so any mid-cascade FK error rolls back atomically
            // without colliding with user savepoint names.
            let sp_name = self.alloc_internal_savepoint("fk_del");
            self.savepoint(&sp_name)?;
            let res: Result<usize> = (|| {
                let mut visited: HashSet<(String, i64)> = matched
                    .iter()
                    .map(|r| (canonical.to_ascii_lowercase(), r.rowid))
                    .collect();
                let rowids: Vec<i64> = matched.iter().map(|r| r.rowid).collect();
                let set: HashSet<i64> = rowids.iter().copied().collect();
                let count = self.mark_rowids_deleted_in_memory(&canonical, &set)?;
                self.record_wal_op(WalOp::DeleteRowIds {
                    table_name: canonical.clone(),
                    rowids,
                })?;
                self.enforce_parent_delete_cascades(&canonical, &matched, &mut visited)?;
                Ok(count)
            })();
            match res {
                Ok(count) => {
                    self.release_savepoint(&sp_name)?;
                    return Ok(count);
                }
                Err(e) => {
                    let _ = self.rollback_to_savepoint(&sp_name);
                    let _ = self.release_savepoint(&sp_name);
                    return Err(e);
                }
            }
        }

        let rowids: Vec<i64> = matched.iter().map(|r| r.rowid).collect();
        let set: HashSet<i64> = rowids.iter().copied().collect();
        let mut undo = DeleteUndo::default();
        let res = self
            .mark_rowids_deleted_with_undo(&canonical, &set, &mut undo)
            .and_then(|count| {
                self.record_wal_op(WalOp::DeleteRowIds {
                    table_name: canonical.clone(),
                    rowids,
                })?;
                Ok(count)
            });
        if res.is_err() {
            self.undo_mark_deleted(&canonical, undo);
        }
        res
    }

    pub fn update_where(
        &mut self,
        table: &str,
        assignments: &[(String, Expr)],
        where_clause: Option<&Expr>,
    ) -> Result<usize> {
        self.require_writable()?;
        let idx = self
            .find_table_idx(table)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;
        let schema = self.catalog.tables[idx].schema.clone();
        let canonical = schema.name.clone();
        let key = canonical.to_ascii_lowercase();

        let mut assign_indices = Vec::with_capacity(assignments.len());
        for (col_name, expr) in assignments {
            let c_idx = schema
                .col_index(col_name)
                .ok_or_else(|| Error::Schema(format!("Unknown column '{}'", col_name)))?;
            assign_indices.push((c_idx, expr));
        }

        let matched = self.scan_filtered(table, where_clause, None)?;
        if matched.is_empty() {
            return Ok(0);
        }
        // The old row, the new row and one copy of each.
        let mut held = self.memory.hold();
        held.add("UPDATE", || 4 * matched.iter().map(memory::row_bytes).sum::<usize>())?;

        let pk_col = schema.integer_pk_col();
        let mut next_rowid = schema.next_rowid;
        let mut rowid_changed = false;
        let mut updated_rows = Vec::with_capacity(matched.len());
        let mut changed_pairs = Vec::with_capacity(matched.len());
        let mut old_ids = HashSet::with_capacity(matched.len());
        let mut old_ids_vec = Vec::with_capacity(matched.len());
        let eval_schema = EvalSchema::from_single(&schema.name, &schema).with_now(self.stmt_now);
        for mut row in matched {
            old_ids.insert(row.rowid);
            old_ids_vec.push(row.rowid);
            let orig = row.clone();
            for &(c_idx, expr) in &assign_indices {
                let new_val = eval_expr_fast(expr, &eval_schema, &orig)?;
                let col_def = &schema.columns[c_idx];
                let coerced = new_val.coerce_for_column(col_def.col_type)?;
                if (col_def.not_null || col_def.primary_key) && coerced.is_null() {
                    return Err(Error::InvalidData(format!(
                        "NOT NULL constraint failed on '{}.{}'",
                        schema.name, col_def.name
                    )));
                }
                row.values[c_idx] = coerced;
            }
            if let Some(pk_i) = pk_col {
                if let Value::Integer(new_pk) = row.values[pk_i] {
                    if new_pk != row.rowid {
                        row.rowid = new_pk;
                        rowid_changed = true;
                    }
                    if new_pk >= next_rowid {
                        next_rowid = new_pk.saturating_add(1);
                    }
                }
            }
            changed_pairs.push((orig, row.clone()));
            updated_rows.push(row);
        }

        self.check_row_constraints(&schema, &updated_rows)?;
        self.check_unique_constraints(&canonical, &schema, &updated_rows, Some(&old_ids))?;
        self.check_foreign_keys_on_write(&schema, &updated_rows)?;
        let write_held = self.hold_write(&updated_rows)?;
        self.keep_for_transaction(write_held);

        let ref_fks = if self.foreign_keys_enabled {
            self.find_referencing_fks(&canonical)
        } else {
            Vec::new()
        };
        let has_refs = ref_fks.iter().any(|(_, fk)| {
            fk.ref_columns.iter().any(|rc| {
                schema
                    .col_index(rc)
                    .is_some_and(|rci| assign_indices.iter().any(|&(aci, _)| aci == rci))
            })
        });
        if has_refs {
            let sp_name = self.alloc_internal_savepoint("fk_upd");
            self.savepoint(&sp_name)?;
            let res: Result<usize> = (|| {
                let count = updated_rows.len();
                self.catalog.tables[idx].schema.next_rowid = next_rowid;
                self.mark_rowids_deleted_in_memory(&canonical, &old_ids)?;
                self.hot_buffers
                    .entry(key.clone())
                    .or_default()
                    .extend(updated_rows.clone());
                if rowid_changed {
                    self.record_wal_ops(vec![
                        WalOp::DeleteRowIds {
                            table_name: canonical.clone(),
                            rowids: old_ids_vec.clone(),
                        },
                        WalOp::InsertRows {
                            table_name: canonical.clone(),
                            rows: updated_rows.clone(),
                        },
                    ])?;
                } else {
                    self.record_wal_op(WalOp::UpdateRows {
                        table_name: canonical.clone(),
                        rows: updated_rows.clone(),
                    })?;
                }
                self.enforce_parent_update_cascades(&canonical, &changed_pairs)?;
                Ok(count)
            })();
            match res {
                Ok(count) => {
                    self.release_savepoint(&sp_name)?;
                    return Ok(count);
                }
                Err(e) => {
                    let _ = self.rollback_to_savepoint(&sp_name);
                    let _ = self.release_savepoint(&sp_name);
                    return Err(e);
                }
            }
        }

        let count = updated_rows.len();
        let mut undo = DeleteUndo::default();
        if let Err(e) = self.mark_rowids_deleted_with_undo(&canonical, &old_ids, &mut undo) {
            self.undo_mark_deleted(&canonical, undo);
            return Err(e);
        }
        self.catalog.tables[idx].schema.next_rowid = next_rowid;
        let hot = self.hot_buffers.entry(key.clone()).or_default();
        let hot_len = hot.len();
        hot.extend(updated_rows.clone());

        let ops = if rowid_changed {
            vec![
                WalOp::DeleteRowIds {
                    table_name: canonical.clone(),
                    rowids: old_ids_vec,
                },
                WalOp::InsertRows {
                    table_name: canonical.clone(),
                    rows: updated_rows,
                },
            ]
        } else {
            vec![WalOp::UpdateRows {
                table_name: canonical.clone(),
                rows: updated_rows,
            }]
        };
        if let Err(e) = self.record_wal_ops(ops) {
            self.catalog.tables[idx].schema.next_rowid = schema.next_rowid;
            self.hot_buffers.entry(key).or_default().truncate(hot_len);
            self.undo_mark_deleted(&canonical, undo);
            return Err(e);
        }
        Ok(count)
    }

    /// Writes the committed state this handle sees to `dest` as one standalone file.
    ///
    /// A writable handle checkpoints first. The call fails and leaves `dest` unchanged when:
    /// - a transaction is active. Commit or roll back, then retry.
    /// - the handle is read-only and replayed WAL rows that the base file lacks. Run
    ///   `CHECKPOINT` on a writable handle, reopen the read-only handle, then retry.
    /// - another process checkpointed after this read-only handle opened. Reopen and retry.
    /// - the copy, flush, file sync, or rename fails.
    ///
    /// On Unix the directory sync runs after the rename. If it fails, the error says
    /// that the new backup is already visible.
    pub fn backup_to<P: AsRef<Path>>(&mut self, dest: P) -> Result<()> {
        if self.active_tx.is_some() {
            return Err(Error::Sql(
                "Cannot back up while a transaction is active".into(),
            ));
        }
        if self.read_only {
            if self.dirty {
                return Err(Error::Sql(
                    "Cannot back up from a read-only handle while committed rows are only in the WAL. \
                     Run CHECKPOINT on a writable handle, reopen, and retry"
                        .into(),
                ));
            }
        } else if self.dirty || self.wal.file_len() > 0 {
            // `dirty` misses deletes and DDL that MVCC replayed from another process.
            self.checkpoint()?;
        }
        backup::copy_and_publish(&self.path, dest.as_ref(), self.storage.superblock.generation)
    }

    // ========================================================================
    // Checkpoint & Vacuum (Parallel PAX Page Compression + Paged B-Tree/Hash Compaction)
    // ========================================================================

    pub fn checkpoint(&mut self) -> Result<()> {
        self.require_writable()?;
        if self.active_tx.is_some() {
            return Err(Error::Sql(
                "Cannot checkpoint while a transaction is active".into(),
            ));
        }
        let saved_catalog = self.catalog.clone();
        let saved_hot = self.hot_buffers.clone();
        let saved_sb = self.storage.superblock.clone();
        let res = self.checkpoint_inner();
        if let Err(e) = res {
            self.catalog = saved_catalog;
            self.hot_buffers = saved_hot;
            self.storage.superblock = saved_sb;
            self.cache.clear();
            self.index_cache.clear();
            return Err(e);
        }
        Ok(())
    }

    fn checkpoint_inner(&mut self) -> Result<()> {
        let page_rows = self.options.page_rows;
        let profile = self.options.compression;

        for t_idx in 0..self.catalog.tables.len() {
            let schema = self.catalog.tables[t_idx].schema.clone();
            let key = schema.name.to_ascii_lowercase();
            let mut pending = self
                .hot_buffers
                .remove(&key)
                .unwrap_or_default()
                .into_rows();
            let mut removed_pids = HashSet::new();

            if !pending.is_empty() {
                if let Some(last) = self.catalog.tables[t_idx].pages.last().cloned() {
                    if self.has_room(&last) {
                        let old_rows = self.storage.read_pax_page(&schema, &last, None)?;
                        let mut merged: Vec<Row> = old_rows
                            .into_iter()
                            .enumerate()
                            .filter(|(slot, _)| !last.is_deleted(*slot as u32))
                            .map(|(_, r)| r)
                            .collect();
                        merged.extend(pending);
                        pending = merged;
                        removed_pids.insert(last.page_id);
                        self.cache.invalidate(last.page_id);
                        self.catalog.tables[t_idx].pages.pop();
                    }
                }
            }

            self.catalog.tables[t_idx].pages.retain(|p| {
                if p.live_rows() == 0 {
                    removed_pids.insert(p.page_id);
                    self.cache.invalidate(p.page_id);
                    false
                } else {
                    true
                }
            });

            if !removed_pids.is_empty() {
                for ix in &mut self.catalog.indexes {
                    if ix.table_name.eq_ignore_ascii_case(&schema.name) {
                        ix.remove_pages(&removed_pids);
                    }
                }
            }

            if !pending.is_empty() {
                if !schema.cluster_by.is_empty() {
                    sort_rows_by_cluster(&schema, &mut pending);
                }
                let page_bytes = self.memory.share(memory::PAGE_BYTES);
                let chunks = memory::page_chunks(&pending, page_rows, page_bytes);
                let encoded = encode_pax_pages(&self.pool, &schema, &chunks, profile);
                for (chunk, page) in chunks.into_iter().zip(encoded) {
                    let meta = self.storage.write_encoded_pax_page(page?)?;
                    let pid = meta.page_id;
                    self.catalog.tables[t_idx].pages.push(meta.into());
                    self.update_indexes_for_new_page_unsorted(&schema, pid, chunk);
                }
            }
        }

        self.flush_dirty_indexes()?;
        self.storage.commit_catalog(&self.catalog, profile)?;
        // The checkpoint is durable. Recovery skips WAL frames from older generations, so a
        // failed truncate only costs space until the next checkpoint.
        let _ = self.wal.truncate();
        self.dirty = false;
        self.bulk_bytes = 0;
        Ok(())
    }

    pub fn vacuum(&mut self) -> Result<()> {
        self.rewrite_file(None)
    }

    /// Writes a compacted copy of the database and replaces the file with it. With `changes`, only
    /// the named tables get a new layout, every other table keeps its stored bytes, and the copy
    /// must pass `vacuum::verify` before it replaces the original.
    fn rewrite_file(&mut self, changes: Option<&vacuum::Changes>) -> Result<()> {
        self.require_writable()?;
        if self.active_tx.is_some() {
            return Err(Error::Sql(
                "Cannot VACUUM while a transaction is active".into(),
            ));
        }
        let tmp_path = {
            let mut os = self.path.as_os_str().to_os_string();
            os.push(".vacuum");
            PathBuf::from(os)
        };
        let _ = std::fs::remove_file(&tmp_path);

        let final_catalog = match self
            .write_vacuum_file(&tmp_path, changes)
            .and_then(|_| self.storage.replace_from_temp(&tmp_path))
        {
            Ok(cat) => cat,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e);
            }
        };

        self.catalog = final_catalog.into();
        self.hot_buffers.clear();
        self.cache.clear();
        self.index_cache.clear();
        if let Err(e) = crate::lock::try_sync_parent_dir(&self.path) {
            // A power loss can undo the rename. Keep the WAL that belongs to the old file and
            // refuse commits that only the new file could replay.
            self.storage.stopped = true;
            return Err(Error::Io(e));
        }
        // A failed truncate leaves frames that recovery skips, as in `checkpoint_inner`.
        let _ = self.wal.truncate();
        self.dirty = false;
        self.bulk_bytes = 0;
        Ok(())
    }

    /// Writes and syncs a compacted copy of the committed rows, indexes, and catalog.
    fn write_vacuum_file(
        &mut self,
        tmp_path: &Path,
        changes: Option<&vacuum::Changes>,
    ) -> Result<()> {
        let mut new_storage = StorageFile::create_temp_for_vacuum(tmp_path)?;
        let mut new_catalog = Catalog::default();
        new_storage.superblock.next_table_id = self.storage.superblock.next_table_id;

        let profile = self.options.compression;
        // Nothing below reads the caches, and a successful VACUUM empties them anyway.
        self.cache.clear();
        self.index_cache.clear();
        let mut catalog = self.catalog.clone();
        for (table, layout) in changes.into_iter().flatten() {
            let t = self.find_table_idx(table).ok_or_else(|| {
                Error::Schema(format!("No such table: '{}'", table))
            })?;
            catalog.tables[t].schema.cluster_by = layout.key.clone();
        }
        if changes.is_some() {
            // Copied pages keep their ids, so new pages must not reuse one.
            new_storage.superblock.next_page_id = self.storage.superblock.next_page_id;
        }
        let source = vacuum::Source {
            path: &self.path,
            catalog: &catalog,
            hot: &self.hot_buffers,
            pool: &self.pool,
            memory: &self.memory,
            page_rows: self.options.page_rows,
            profile,
            changes,
        };
        vacuum::rebuild(&source, &mut new_storage, &mut new_catalog)?;

        // Keep generation strictly monotonic across VACUUM so stale pre-vacuum WAL frames
        // are ignored even if power fails between atomic file replacement and WAL truncation.
        new_storage.superblock.generation = self.storage.superblock.generation;
        new_storage.commit_catalog(&new_catalog, profile)?;
        new_storage.mirror_superblock_both_slots()?;
        if changes.is_some() {
            vacuum::verify(&source, tmp_path)?;
        }
        Ok(())
    }

    pub fn stats(&self) -> Result<DbStats> {
        let mut tables = Vec::with_capacity(self.catalog.tables.len());
        for t in &self.catalog.tables {
            let key = t.schema.name.to_ascii_lowercase();
            let hot_rows = self
                .hot_buffers
                .get(&key)
                .map(|v| v.len() as u64)
                .unwrap_or(0);
            let live_page_rows: u64 = t.pages.iter().map(|p| p.live_rows() as u64).sum();
            let deleted_slots: u64 = t.pages.iter().map(|p| p.deleted_slots.len() as u64).sum();
            let raw_pax_bytes: u64 = t.pages.iter().map(|p| p.raw_pax_len as u64).sum();
            let stored_pax_bytes: u64 = t.pages.iter().map(|p| p.stored_len as u64).sum();
            tables.push(TableStats {
                name: t.schema.name.clone(),
                live_rows: live_page_rows + hot_rows,
                deleted_slots,
                hot_buffer_rows: hot_rows,
                page_count: t.pages.len(),
                raw_pax_bytes,
                stored_pax_bytes,
                cluster_by: t.schema.cluster_by.clone(),
            });
        }
        let index_disk_bytes: u64 = self
            .catalog
            .indexes
            .iter()
            .map(|i| i.total_disk_bytes())
            .sum();
        Ok(DbStats {
            db_file_bytes: self.storage.file_len()?,
            wal_file_bytes: self.wal.file_len(),
            catalog_stored_bytes: self.storage.superblock.catalog_stored_len as u64,
            catalog_raw_bytes: self.storage.superblock.catalog_raw_len as u64,
            generation: self.storage.superblock.generation,
            index_count: self.catalog.indexes.len(),
            index_disk_bytes,
            cache_hits: self.cache.hits,
            cache_misses: self.cache.misses,
            index_cache_hits: self.index_cache.hits,
            index_cache_misses: self.index_cache.misses,
            read_only: self.read_only,
            tables,
        })
    }
}

/// Rows removed by one statement, kept until its WAL append succeeds.
#[derive(Default)]
struct DeleteUndo {
    /// Position in the hot buffer before the delete, ascending.
    hot: Vec<(usize, Row)>,
    /// Page index and slot.
    slots: Vec<(usize, u32)>,
}

enum IndexPlan {
    Hash(Vec<Vec<Value>>),
    BTree(Vec<BTreeScanSpec>),
}

impl Drop for Database {
    fn drop(&mut self) {
        if !self.read_only
            && !self.mvcc_sandbox
            && !self.mvcc_managed
            && self.active_tx.is_none()
            && (self.dirty || self.wal.has_failed_commit())
        {
            // The checkpoint also retires a failed commit that is still in the WAL.
            let _ = self.checkpoint();
        }
        if !self.mvcc_sandbox && !self.mvcc_managed {
            self.wal.remove_if_empty();
        }
    }
}
