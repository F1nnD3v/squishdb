//! Read-only integrity check for database files and backups (`squishdb check`).
//!
//! The check never replays the WAL, repairs anything, or writes to the main file or WAL.
//! It holds the same shared locks as `Database::open_readonly`, so no `VACUUM` can replace the
//! file while it runs. A `SharedDatabase` writer can still append and checkpoint. The committed
//! generation read at the start stays valid, because a checkpoint only writes past its end.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::index::{cmp_key_tuple, hash_key_tuple, hash_value, splitmix64, IndexEntry, IndexKind};
use crate::lock::OsFileLock;
use crate::pax::{decode_column_chunk_vector, decode_rowids_chunk, ColumnChunkMeta};
use crate::rpc::json_escape;
use crate::storage::{
    Catalog, PageMeta, StorageFile, Superblock, TableEntry, DATA_START_OFFSET, FORMAT_VERSION,
    SUPERBLOCK_SIZE,
};
use crate::types::{Error, Result, TableSchema, Value};
use crate::vector::ColumnVector;
use crate::wal::{inspect_wal, WalFile, WalInspection};

/// Times the opening read restarts when a writer commits a checkpoint during it.
const SNAPSHOT_ATTEMPTS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    /// Full mode read and verified every reachable object.
    Verified,
    /// The default structural checks passed. Column data and index entries were not read.
    StructureOk,
    /// At least one problem was found in committed data.
    Corrupt,
    /// No problem was found, but the check could not cover one stable snapshot.
    Incomplete,
}

impl CheckOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckOutcome::Verified => "verified",
            CheckOutcome::StructureOk => "structure_ok",
            CheckOutcome::Corrupt => "corrupt",
            CheckOutcome::Incomplete => "incomplete",
        }
    }

    /// Exit code of `squishdb check`. Code 1 means that the check could not run.
    pub fn exit_code(self) -> i32 {
        match self {
            CheckOutcome::Verified | CheckOutcome::StructureOk => 0,
            CheckOutcome::Corrupt => 2,
            CheckOutcome::Incomplete => 3,
        }
    }
}

/// One statement about a named object, such as `table 'a' page 3 column 'v'`.
/// Findings never contain row values.
#[derive(Debug, Clone)]
pub struct CheckFinding {
    pub object: String,
    pub detail: String,
}

/// Objects that were read and verified without a problem.
#[derive(Debug, Clone, Default)]
pub struct CheckCounts {
    pub tables: u64,
    pub indexes: u64,
    pub page_headers: u64,
    pub rowid_chunks: u64,
    pub column_chunks: u64,
    pub rows: u64,
    pub deleted_slots: u64,
    pub index_blocks: u64,
    pub index_entries: u64,
    /// Indexes whose entries were compared with every live row.
    pub indexes_matched: u64,
}

impl CheckCounts {
    fn fields(&self) -> [(&'static str, u64); 10] {
        [
            ("tables", self.tables),
            ("indexes", self.indexes),
            ("page_headers", self.page_headers),
            ("rowid_chunks", self.rowid_chunks),
            ("column_chunks", self.column_chunks),
            ("rows", self.rows),
            ("deleted_slots", self.deleted_slots),
            ("index_blocks", self.index_blocks),
            ("index_entries", self.index_entries),
            ("indexes_matched", self.indexes_matched),
        ]
    }
}

#[derive(Debug, Clone)]
pub struct CheckReport {
    pub full: bool,
    pub file_bytes: u64,
    /// Format, generation, and slot of the superblock that the check used.
    pub format_version: Option<u32>,
    pub generation: Option<u64>,
    pub superblock: Option<char>,
    /// State of slots A and B: `active`, `fallback`, `unused`, `damaged`, or `unsupported`.
    /// A slot whose catalog cannot be read is `damaged`.
    pub superblock_slots: [&'static str; 2],
    /// `ok`, `fallback` (the newest catalog is damaged), or `unreadable`.
    pub catalog: &'static str,
    /// `absent`, `empty`, `stale`, `live`, `recoverable_tail`, `damaged`, or `not_checked`.
    pub wal: &'static str,
    pub wal_bytes: u64,
    pub wal_live_frames: u64,
    pub wal_stale_frames: u64,
    pub wal_discarded_tail_bytes: u64,
    /// The database gained commits while the check ran.
    pub changed_during_check: bool,
    pub checked: CheckCounts,
    pub skipped: Vec<CheckFinding>,
    /// Harmless leftovers, such as an unfinished checkpoint.
    pub notes: Vec<CheckFinding>,
    pub problems: Vec<CheckFinding>,
}

impl CheckReport {
    pub fn outcome(&self) -> CheckOutcome {
        if !self.problems.is_empty() {
            CheckOutcome::Corrupt
        } else if self.skipped.iter().any(|s| s.object == SNAPSHOT_OBJECT) {
            CheckOutcome::Incomplete
        } else if !self.full {
            CheckOutcome::StructureOk
        } else if self.skipped.is_empty() {
            CheckOutcome::Verified
        } else {
            CheckOutcome::Incomplete
        }
    }

    pub fn to_json(&self) -> String {
        fn opt<T: fmt::Display>(v: Option<T>) -> String {
            v.map_or("null".into(), |v| v.to_string())
        }
        fn findings(name: &str, list: &[CheckFinding], out: &mut String) {
            let _ = write!(out, ",\"{}\":[", name);
            for (i, f) in list.iter().enumerate() {
                out.push_str(if i > 0 { ",{\"object\":" } else { "{\"object\":" });
                json_escape(&f.object, out);
                out.push_str(",\"detail\":");
                json_escape(&f.detail, out);
                out.push('}');
            }
            out.push(']');
        }
        let mut s = format!(
            "{{\"result\":\"{}\",\"mode\":\"{}\",\"file_bytes\":{},\"format_version\":{},\"generation\":{},\"superblock\":{},\"superblock_slots\":{{\"A\":\"{}\",\"B\":\"{}\"}},\"catalog\":\"{}\"",
            self.outcome().as_str(),
            if self.full { "full" } else { "structural" },
            self.file_bytes,
            opt(self.format_version),
            opt(self.generation),
            opt(self.superblock.map(|c| format!("\"{}\"", c))),
            self.superblock_slots[0],
            self.superblock_slots[1],
            self.catalog,
        );
        let _ = write!(
            s,
            ",\"wal\":{{\"state\":\"{}\",\"bytes\":{},\"live_frames\":{},\"stale_frames\":{},\"discarded_tail_bytes\":{}}},\"changed_during_check\":{},\"checked\":{{",
            self.wal,
            self.wal_bytes,
            self.wal_live_frames,
            self.wal_stale_frames,
            self.wal_discarded_tail_bytes,
            self.changed_during_check
        );
        for (i, (name, n)) in self.checked.fields().iter().enumerate() {
            let _ = write!(s, "{}\"{}\":{}", if i > 0 { "," } else { "" }, name, n);
        }
        s.push('}');
        findings("skipped", &self.skipped, &mut s);
        findings("notes", &self.notes, &mut s);
        findings("problems", &self.problems, &mut s);
        s.push('}');
        s
    }
}

impl fmt::Display for CheckReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let summary = match self.outcome() {
            CheckOutcome::Verified => "verified, every reachable object was read",
            CheckOutcome::StructureOk => {
                "structure ok, column data and index entries were not read (use --full)"
            }
            CheckOutcome::Corrupt => "CORRUPT",
            CheckOutcome::Incomplete => "INCOMPLETE, not everything was verified",
        };
        writeln!(f, "Result: {}", summary)?;
        if let (Some(v), Some(g), Some(slot)) =
            (self.format_version, self.generation, self.superblock)
        {
            writeln!(f, "Format: v{}, generation {}, superblock {}", v, g, slot)?;
        }
        writeln!(
            f,
            "Superblocks: A {}, B {}",
            self.superblock_slots[0], self.superblock_slots[1]
        )?;
        writeln!(f, "Catalog: {}", self.catalog)?;
        writeln!(
            f,
            "WAL: {} ({} bytes, {} live frames, {} stale frames)",
            self.wal, self.wal_bytes, self.wal_live_frames, self.wal_stale_frames
        )?;
        let counts: Vec<String> = self
            .checked
            .fields()
            .iter()
            .map(|(name, n)| format!("{} {}", n, name.replace('_', " ")))
            .collect();
        write!(f, "Checked: {}", counts.join(", "))?;
        for (label, list) in [
            ("Skipped", &self.skipped),
            ("Note", &self.notes),
            ("Problem", &self.problems),
        ] {
            for x in list {
                write!(f, "\n{}: {}: {}", label, x.object, x.detail)?;
            }
        }
        Ok(())
    }
}

/// `skipped` entry that marks the whole run as incomplete, in either mode.
const SNAPSHOT_OBJECT: &str = "stable snapshot";

/// Checks a database file without modifying it or its WAL. The default structural mode reads the
/// superblocks, catalog, WAL, and page headers. `full` also reads every column chunk, rowid chunk,
/// and index block, one page or block at a time.
///
/// Damage is reported in the `CheckReport`. An `Err` means that the check could not run, for
/// example because a writer holds the database or the file format is unsupported.
pub fn check_database<P: AsRef<Path>>(path: P, full: bool) -> Result<CheckReport> {
    Snapshot::open(path.as_ref(), true)?.check(full)
}

/// Full check of a file that only the caller knows about, without creating lock files beside it.
pub(crate) fn check_private_file(path: &Path) -> Result<CheckReport> {
    Snapshot::open(path, false)?.check(true)
}

enum Slot {
    Unused,
    Damaged,
    /// The superblock checksum is right, but the catalog lies outside the file.
    OutOfBounds(Superblock),
    Usable(Superblock),
    Unsupported { newer: bool, generation: u64, err: Error },
}

impl Slot {
    fn read(buf: &[u8], file_len: u64) -> Slot {
        let buf: &[u8; SUPERBLOCK_SIZE as usize] = buf.try_into().unwrap();
        if buf.iter().all(|&b| b == 0) {
            return Slot::Unused;
        }
        match Superblock::deserialize_checked(buf) {
            Ok(Some(sb)) => {
                let in_bounds = sb.catalog_stored_len == 0
                    || in_range(sb.catalog_offset, sb.catalog_stored_len, file_len);
                if in_bounds && sb.data_end_offset >= DATA_START_OFFSET {
                    Slot::Usable(sb)
                } else {
                    Slot::OutOfBounds(sb)
                }
            }
            Ok(None) => Slot::Damaged,
            Err(err) => Slot::Unsupported {
                newer: u32::from_le_bytes(buf[8..12].try_into().unwrap()) > FORMAT_VERSION,
                generation: u64::from_le_bytes(buf[12..20].try_into().unwrap()),
                err,
            },
        }
    }
}

/// True if `[offset, offset + len)` lies in the data area that ends at `end`.
fn in_range(offset: u64, len: u32, end: u64) -> bool {
    offset >= DATA_START_OFFSET && offset.checked_add(len as u64).is_some_and(|e| e <= end)
}

/// Order-independent sums over (key, page, slot). An index matches its table when both sides
/// give the same count and sum for every page, so the check never holds all entries in memory.
#[derive(Default, Clone, Copy, PartialEq)]
struct EntrySum {
    count: u64,
    sum: u64,
}

impl EntrySum {
    fn add(&mut self, key_hash: u64, page_id: u64, slot: u32) {
        let place = splitmix64(page_id.rotate_left(32) ^ slot as u64);
        self.count += 1;
        self.sum = self.sum.wrapping_add(splitmix64(key_hash ^ place));
    }
}

/// Key hash for an index entry, or `None` when this index kind stores no entry for the key.
fn index_key_hash(kind: IndexKind, key: &[Value]) -> Option<u64> {
    match kind {
        IndexKind::Hash => hash_key_tuple(key),
        // B-tree indexes also store keys with NULL columns.
        IndexKind::BTree => Some(key.iter().fold(0, |acc, v| {
            splitmix64(acc ^ hash_value(v).unwrap_or(0x4e55_4c4c))
        })),
    }
}

/// What the page scan learned about one index of the scanned table.
struct IndexRows {
    /// Column positions, or `None` if the table or a column is missing.
    cols: Option<Vec<usize>>,
    /// One entry for every page that supplied its keys.
    by_page: HashMap<u64, EntrySum>,
}

struct Snapshot {
    path: PathBuf,
    storage: StorageFile,
    head: Vec<u8>,
    file_len: u64,
    wal: Option<Vec<u8>>,
    locked: bool,
    _snap_lock: Option<OsFileLock>,
    _lock: Option<OsFileLock>,
}

/// Reads up to both superblock slots from the start of the file at `path`.
fn read_head(path: &Path) -> Result<Vec<u8>> {
    let mut storage = StorageFile::open_data_handle_readonly(path, Superblock::empty())?;
    let len = storage.file_len()?.min(DATA_START_OFFSET);
    storage.read_raw(0, len as usize)
}

impl Snapshot {
    fn open(path: &Path, lock_files: bool) -> Result<Self> {
        // Look before locking, so a mistyped path does not leave lock files behind.
        if !std::fs::metadata(path)?.is_file() {
            return Err(Error::InvalidData(format!(
                "'{}' is not a regular file",
                path.display()
            )));
        }
        // Backups can sit on read-only media, where the lock file cannot be created.
        let shared = |lock_path: PathBuf| {
            if !lock_files {
                return Ok(None);
            }
            match OsFileLock::try_acquire_path(lock_path, path, false) {
                Ok(l) => Ok(Some(l)),
                Err(Error::Io(_)) => Ok(None),
                Err(e) => Err(e),
            }
        };
        let lock = shared(OsFileLock::lock_path_for(path))?;
        let mut snap_name = path.as_os_str().to_os_string();
        snap_name.push("-mvcc.snap.lock");
        let snap_lock = shared(PathBuf::from(snap_name))?;

        for _ in 0..SNAPSHOT_ATTEMPTS {
            let mut storage = StorageFile::open_data_handle_readonly(path, Superblock::empty())?;
            let file_len = storage.file_len()?;
            let head = storage.read_raw(0, file_len.min(DATA_START_OFFSET) as usize)?;
            // shortcut: holds the whole WAL in memory, like opening does; stream frames if WALs outgrow RAM.
            let wal = match std::fs::read(WalFile::wal_path_for(path)) {
                Ok(b) => Some(b),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(Error::Io(e)),
            };
            // Same superblocks before and after means that the WAL belongs to this generation.
            if read_head(path)? == head {
                return Ok(Snapshot {
                    path: path.to_path_buf(),
                    storage,
                    head,
                    file_len,
                    wal,
                    locked: lock.is_some() && snap_lock.is_some(),
                    _snap_lock: snap_lock,
                    _lock: lock,
                });
            }
        }
        Err(Error::Busy(format!(
            "Database '{}' kept committing checkpoints while the check was starting",
            path.display()
        )))
    }

    fn check(mut self, full: bool) -> Result<CheckReport> {
        let mut r = CheckReport {
            full,
            file_bytes: self.file_len,
            format_version: None,
            generation: None,
            superblock: None,
            superblock_slots: ["damaged"; 2],
            catalog: "unreadable",
            wal: "not_checked",
            wal_bytes: self.wal.as_ref().map_or(0, |w| w.len() as u64),
            wal_live_frames: 0,
            wal_stale_frames: 0,
            wal_discarded_tail_bytes: 0,
            changed_during_check: false,
            checked: CheckCounts::default(),
            skipped: Vec::new(),
            notes: Vec::new(),
            problems: Vec::new(),
        };
        if self.file_len < DATA_START_OFFSET {
            r.problem(
                "file",
                format!(
                    "{} bytes is shorter than the {}-byte superblock area",
                    self.file_len, DATA_START_OFFSET
                ),
            );
        } else if let Some(catalog) = self.check_superblocks(&mut r)? {
            self.check_catalog(&catalog, &mut r);
        }
        if r.generation.is_none() {
            r.skip("tables, indexes, and WAL", "no readable superblock and catalog");
        }

        let wal_len = std::fs::metadata(WalFile::wal_path_for(&self.path)).map_or(0, |m| m.len());
        r.changed_during_check = wal_len != r.wal_bytes || read_head(&self.path)? != self.head;
        if r.changed_during_check {
            if self.locked {
                r.note(
                    "database",
                    "commits arrived during the check and were not checked".into(),
                );
            } else {
                r.skip(
                    SNAPSHOT_OBJECT,
                    "the database changed during the check and its lock files were not available",
                );
            }
        }
        Ok(r)
    }

    /// Picks the superblock that opening the database would use and returns its catalog.
    fn check_superblocks(&mut self, r: &mut CheckReport) -> Result<Option<Catalog>> {
        const NAMES: [char; 2] = ['A', 'B'];
        let half = SUPERBLOCK_SIZE as usize;
        let mut slots = [
            Slot::read(&self.head[..half], self.file_len),
            Slot::read(&self.head[half..], self.file_len),
        ];

        let mut candidates: Vec<(usize, Superblock)> = Vec::new();
        for (i, s) in slots.iter().enumerate() {
            if let Slot::Usable(sb) = s {
                candidates.push((i, sb.clone()));
            }
        }
        // The sort is stable, so slot A wins a tie, as it does on open.
        candidates.sort_by_key(|(_, sb)| std::cmp::Reverse(sb.generation));
        let newest = candidates.first().map(|(_, sb)| sb.generation);

        for s in &mut slots {
            if let Slot::Unsupported { newer, generation, err } = s {
                if newest.map_or(true, |n| *newer && *generation > n) {
                    let err = std::mem::replace(err, Error::Schema(String::new()));
                    return Err(err);
                }
            }
        }

        let mut found: Option<(usize, Superblock, Catalog)> = None;
        for (i, sb) in &candidates {
            self.storage.superblock = sb.clone();
            let res = if sb.catalog_stored_len == 0 {
                Ok(Catalog::default())
            } else {
                self.storage.read_catalog_versioned(sb.version)
            };
            let object = format!("catalog of superblock {}", NAMES[*i]);
            match res {
                Ok(cat) if found.is_none() => {
                    r.superblock_slots[*i] = "active";
                    r.catalog = if newest == Some(sb.generation) { "ok" } else { "fallback" };
                    found = Some((*i, sb.clone(), cat));
                }
                // Creation writes an empty generation 0 to both slots before the first commit.
                Ok(_) if sb.generation == 0 => r.superblock_slots[*i] = "unused",
                Ok(_) => r.superblock_slots[*i] = "fallback",
                Err(e) if found.is_none() => r.problem(object, e.to_string()),
                Err(e) => r.note(
                    object,
                    format!("older generation {} is not usable: {}", sb.generation, e),
                ),
            }
        }

        let Some((active, sb, catalog)) = found else {
            if candidates.is_empty() {
                r.problem("superblocks", "neither slot A nor slot B is usable".into());
            }
            return Ok(None);
        };
        r.format_version = Some(sb.version);
        r.generation = Some(sb.generation);
        r.superblock = Some(NAMES[active]);

        let wal = self.check_wal(&sb, r);

        let tail = self.file_len.saturating_sub(sb.data_end_offset);
        for (i, s) in slots.iter().enumerate() {
            let object = format!("superblock {}", NAMES[i]);
            match s {
                Slot::Usable(_) => {}
                // Only the first commit leaves a slot empty.
                Slot::Unused if sb.generation <= 1 => r.superblock_slots[i] = "unused",
                Slot::Unsupported { err, .. } => {
                    r.superblock_slots[i] = "unsupported";
                    r.note(object, err.to_string());
                }
                Slot::OutOfBounds(bad) if bad.generation > sb.generation => r.problem(
                    object,
                    format!(
                        "generation {} points past the end of the file, which looks truncated",
                        bad.generation
                    ),
                ),
                // A commit appends its catalog before it writes its superblock. Without appended
                // data the damaged slot held the older generation. With a replayable WAL the
                // commit was cut short and nothing is lost.
                _ if tail == 0 || wal.live_frames > 0 => r.note(
                    object,
                    format!("damaged, generation {} is intact in the other slot", sb.generation),
                ),
                _ => r.problem(
                    object,
                    format!(
                        "damaged, and {} bytes follow generation {} with no WAL to replay, so a newer checkpoint may be lost",
                        tail, sb.generation
                    ),
                ),
            }
        }
        if tail > 0 {
            r.note(
                "file",
                format!(
                    "{} bytes after the committed data end at byte {} belong to no checked object",
                    tail, sb.data_end_offset
                ),
            );
        }
        self.storage.superblock = sb;
        Ok(Some(catalog))
    }

    fn check_wal(&self, sb: &Superblock, r: &mut CheckReport) -> WalInspection {
        let Some(raw) = &self.wal else {
            r.wal = "absent";
            return WalInspection::default();
        };
        let w = inspect_wal(raw, sb);
        r.wal_live_frames = w.live_frames;
        r.wal_stale_frames = w.stale_frames;
        r.wal_discarded_tail_bytes = w.discarded_tail_bytes;
        r.wal = if let Some((offset, detail)) = &w.problem {
            r.problem(format!("WAL byte {}", offset), detail.clone());
            "damaged"
        } else if w.discarded_tail_bytes > 0 {
            r.note(
                "WAL",
                format!(
                    "{} bytes after the last complete frame were never committed and are ignored on open",
                    w.discarded_tail_bytes
                ),
            );
            "recoverable_tail"
        } else if w.live_frames > 0 {
            "live"
        } else if w.stale_frames > 0 {
            "stale"
        } else {
            "empty"
        };
        w
    }

    fn check_catalog(&mut self, catalog: &Catalog, r: &mut CheckReport) {
        let sb = self.storage.superblock.clone();
        if sb.data_end_offset > self.file_len {
            r.problem(
                "file",
                format!(
                    "truncated to {} bytes, committed data ends at byte {}",
                    self.file_len, sb.data_end_offset
                ),
            );
        }
        let data_end = sb.data_end_offset.min(self.file_len);
        self.check_extents(catalog, &sb, r);

        let mut names = HashSet::new();
        let mut page_ids = HashSet::new();
        let mut index_rows: Vec<IndexRows> = Vec::with_capacity(catalog.indexes.len());
        for ix in &catalog.indexes {
            let table = find_table(catalog, &ix.table_name);
            let cols = table.and_then(|t| {
                let cols: Option<Vec<usize>> =
                    ix.columns.iter().map(|c| t.schema.col_index(c)).collect();
                cols.filter(|c| !c.is_empty())
            });
            index_rows.push(IndexRows {
                cols,
                by_page: HashMap::new(),
            });
        }

        let (mut unread_rowids, mut unread_columns) = (0u64, 0u64);
        for t in &catalog.tables {
            let before = r.problems.len();
            let table = format!("table '{}'", t.schema.name);
            if !names.insert(t.schema.name.to_ascii_lowercase()) {
                r.problem(table.clone(), "the catalog lists this table name twice".into());
            }
            for p in &t.pages {
                let page = format!("{} page {}", table, p.page_id);
                if !page_ids.insert(p.page_id) || p.page_id >= sb.next_page_id {
                    r.problem(page.clone(), "page id is reused or was never allocated".into());
                }
                let ok = match self.check_page_meta(t, p, data_end) {
                    Err(e) => {
                        r.problem(page.clone(), e.to_string());
                        false
                    }
                    Ok(stored_cols) => {
                        r.checked.page_headers += 1;
                        r.checked.deleted_slots += p.deleted_slots.len() as u64;
                        if r.full {
                            self.check_page_data(t, p, &page, catalog, &mut index_rows, r)
                        } else {
                            unread_rowids += 1;
                            unread_columns += stored_cols as u64;
                            true
                        }
                    }
                };
                if !ok && r.full {
                    r.skip(page, "at least one chunk could not be verified");
                }
            }
            if r.problems.len() == before {
                r.checked.tables += 1;
            }
        }

        let mut unread_blocks = 0u64;
        for (ix, rows) in catalog.indexes.iter().zip(&index_rows) {
            let before = r.problems.len();
            let index = format!("index '{}'", ix.name);
            if rows.cols.is_none() {
                r.problem(
                    index.clone(),
                    format!("table '{}' or an indexed column does not exist", ix.table_name),
                );
            }
            if r.full {
                self.check_index_data(ix, &index, catalog, rows, data_end, r);
            } else {
                unread_blocks += (ix.blocks.len() + ix.btree_blocks.len()) as u64;
            }
            if r.problems.len() == before {
                r.checked.indexes += 1;
            }
        }
        for (what, n) in [
            ("rowid chunks", unread_rowids),
            ("column chunks", unread_columns),
            ("index blocks", unread_blocks),
        ] {
            if n > 0 {
                r.skip(what, &format!("{} not read without --full", n));
            }
        }
    }

    /// Pages, index blocks, and the catalog each own their bytes.
    fn check_extents(&self, catalog: &Catalog, sb: &Superblock, r: &mut CheckReport) {
        let end = sb.data_end_offset.min(self.file_len);
        let mut extents = vec![(sb.catalog_offset, sb.catalog_stored_len, "catalog".to_string())];
        for t in &catalog.tables {
            for p in &t.pages {
                let name = format!("table '{}' page {}", t.schema.name, p.page_id);
                extents.push((p.offset, p.stored_len, name));
            }
        }
        for ix in &catalog.indexes {
            let hash = ix.blocks.iter().map(|b| (b.offset, b.stored_len));
            let btree = ix.btree_blocks.iter().map(|b| (b.offset, b.stored_len));
            for (i, (offset, len)) in hash.chain(btree).enumerate() {
                let name = format!("index '{}' block {}", ix.name, i);
                if !in_range(offset, len, end) {
                    r.problem(name.clone(), out_of_bounds(offset, len, end).to_string());
                }
                extents.push((offset, len, name));
            }
        }
        // Out-of-range extents are reported on their own.
        extents.retain(|(offset, len, _)| *len > 0 && in_range(*offset, *len, end));
        extents.sort();
        for w in extents.windows(2) {
            if w[0].0 + w[0].1 as u64 > w[1].0 {
                r.problem(w[1].2.clone(), format!("overlaps {} at byte {}", w[0].2, w[1].0));
            }
        }
    }

    /// Checks page metadata against the schema and page header. Returns the stored column count.
    fn check_page_meta(&mut self, t: &TableEntry, p: &PageMeta, data_end: u64) -> Result<usize> {
        let corrupt = |m: String| Err(Error::Corruption(m));
        if !in_range(p.offset, p.stored_len, data_end) {
            return Err(out_of_bounds(p.offset, p.stored_len, data_end));
        }
        if p.row_count == 0 || p.min_rowid > p.max_rowid {
            return corrupt("row count or rowid range is empty".into());
        }
        // The catalog reader already rejects unsorted and duplicate slots.
        if p.deleted_slots.last().is_some_and(|&s| s >= p.row_count) {
            return corrupt(format!(
                "deleted slot {} is outside the {} stored rows",
                p.deleted_slots[p.deleted_slots.len() - 1],
                p.row_count
            ));
        }
        let (data_base, header) = self.storage.read_pax_header(p)?;
        // ADD COLUMN leaves older pages with fewer columns than the schema.
        let stored = header.stored_col_count;
        if stored > t.schema.columns.len() || p.zone_maps.len() != stored || p.blooms.len() != stored
        {
            return corrupt(format!(
                "header has {} columns, catalog has {} zone maps and {} Bloom filters, schema has {} columns",
                stored,
                p.zone_maps.len(),
                p.blooms.len(),
                t.schema.columns.len()
            ));
        }
        let last = header.col_chunks.last().unwrap_or(&header.rowids_chunk);
        let chunks_end = data_base + last.rel_offset as u64 + last.stored_len as u64;
        if chunks_end != p.offset + p.stored_len as u64 {
            return corrupt("chunk lengths in the header do not add up to the page length".into());
        }
        Ok(stored)
    }

    /// Reads one page, verifies every chunk, and records index keys of live rows.
    /// Returns false if any chunk could not be verified.
    fn check_page_data(
        &mut self,
        t: &TableEntry,
        p: &PageMeta,
        page: &str,
        catalog: &Catalog,
        index_rows: &mut [IndexRows],
        r: &mut CheckReport,
    ) -> bool {
        let before = r.problems.len();
        let schema = &t.schema;
        let mut on_table: Vec<(&IndexEntry, &mut IndexRows)> = catalog
            .indexes
            .iter()
            .map(|ix| &**ix)
            .zip(index_rows.iter_mut())
            .filter(|(ix, _)| ix.table_name.eq_ignore_ascii_case(&schema.name))
            .collect();

        let read = self.storage.read_pax_header(p).and_then(|(base, header)| {
            let bytes = self.storage.read_raw(p.offset, p.stored_len as usize)?;
            Ok(((base - p.offset) as usize, header, bytes))
        });
        let (base, header, bytes) = match read {
            Ok(v) => v,
            Err(e) => {
                r.problem(page.to_string(), e.to_string());
                return false;
            }
        };
        // `check_page_meta` proved that the chunks fill the page exactly.
        let chunk = |cm: &ColumnChunkMeta| {
            let start = base + cm.rel_offset as usize;
            &bytes[start..start + cm.stored_len as usize]
        };

        let rowids = decode_rowids_chunk(chunk(&header.rowids_chunk), &header.rowids_chunk, header.row_count)
            .and_then(|ids| {
                let range = ids.iter().min().zip(ids.iter().max());
                if ids.len() != header.row_count || range != Some((&p.min_rowid, &p.max_rowid)) {
                    return Err(Error::Corruption(
                        "row count or rowid range does not match the catalog".into(),
                    ));
                }
                Ok(ids)
            });
        let rowids = match rowids {
            Ok(ids) => {
                r.checked.rowid_chunks += 1;
                r.checked.rows += ids.len() as u64;
                Some(ids)
            }
            Err(e) => {
                r.problem(format!("{} rowids", page), e.to_string());
                None
            }
        };

        let int_pk = schema.integer_pk_col();
        let mut indexed: HashMap<usize, ColumnVector> = HashMap::new();
        for (c, def) in schema.columns.iter().enumerate() {
            let vector = if c >= header.stored_col_count {
                ColumnVector::filled(def.col_type, def.default_value.as_ref(), header.row_count)
            } else {
                let cm = &header.col_chunks[c];
                let decoded = if Some(c) == int_pk && cm.stored_len == 0 {
                    // The rowid chunk holds this column.
                    let Some(ids) = &rowids else { continue };
                    Ok(ColumnVector::Int64 { data: ids.clone(), valid: None })
                } else {
                    decode_column_chunk_vector(def.col_type, chunk(cm), cm, header.row_count)
                };
                match decoded.and_then(|v| check_column(&v, p, c).map(|()| v)) {
                    Ok(v) => {
                        r.checked.column_chunks += 1;
                        v
                    }
                    Err(e) => {
                        r.problem(format!("{} column '{}'", page, def.name), e.to_string());
                        continue;
                    }
                }
            };
            let is_indexed = |rows: &IndexRows| rows.cols.as_ref().is_some_and(|cs| cs.contains(&c));
            if on_table.iter().any(|(_, rows)| is_indexed(rows)) {
                indexed.insert(c, vector);
            }
        }
        if r.problems.len() == before && crc32fast::hash(&bytes) != p.crc32 {
            r.problem(page.to_string(), "page CRC32 does not match the catalog".into());
        }

        for (ix, rows) in &mut on_table {
            let Some(cols) = &rows.cols else { continue };
            let Some(vectors) = cols.iter().map(|c| indexed.get(c)).collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            let mut sum = EntrySum::default();
            for slot in (0..p.row_count).filter(|&s| !p.is_deleted(s)) {
                let key: Vec<Value> = vectors.iter().map(|v| v.get_value(slot as usize)).collect();
                if let Some(h) = index_key_hash(ix.kind, &key) {
                    sum.add(h, p.page_id, slot);
                }
            }
            rows.by_page.insert(p.page_id, sum);
        }
        r.problems.len() == before
    }

    /// Reads every block of an index and compares its entries with the live rows.
    fn check_index_data(
        &mut self,
        ix: &IndexEntry,
        index: &str,
        catalog: &Catalog,
        rows: &IndexRows,
        data_end: u64,
        r: &mut CheckReport,
    ) {
        let pages: HashMap<u64, &PageMeta> = find_table(catalog, &ix.table_name)
            .map(|t| t.pages.iter().map(|p| (p.page_id, &**p)).collect())
            .unwrap_or_default();
        let mut found: HashMap<u64, EntrySum> = HashMap::new();
        let mut blocks_ok = true;
        let mut visit = |hash: Option<u64>, page_id: u64, slot: u32| -> Result<()> {
            // Without the table there is nothing to resolve entries against.
            if rows.cols.is_none() {
                return Ok(());
            }
            let page = pages.get(&page_id).filter(|p| slot < p.row_count).ok_or_else(|| {
                Error::Corruption(format!(
                    "an entry points to page {} slot {}, which does not exist",
                    page_id, slot
                ))
            })?;
            // Deleting a row leaves its entry behind until the page is rewritten.
            if let (Some(h), false) = (hash, page.is_deleted(slot)) {
                found.entry(page_id).or_default().add(h, page_id, slot);
            }
            Ok(())
        };
        let mismatch = |what: &str| Err(Error::Corruption(format!("{} does not match the catalog", what)));
        let unsorted = || Err(Error::Corruption("entries are not sorted".into()));

        let mut prev_hash: Option<(u64, u64, u32)> = None;
        for (i, b) in ix.blocks.iter().enumerate() {
            // `check_extents` already reported blocks outside the file.
            if !in_range(b.offset, b.stored_len, data_end) {
                blocks_ok = false;
                continue;
            }
            let res = self.storage.read_index_block(b).and_then(|entries| {
                if entries.len() != b.entry_count as usize {
                    return mismatch("entry count");
                }
                let bounds = entries.first().zip(entries.last()).map(|(a, z)| (a.0, z.0));
                if bounds.is_some_and(|x| x != (b.min_hash, b.max_hash)) {
                    return mismatch("hash range");
                }
                for e in &entries {
                    if prev_hash.is_some_and(|p| p > *e) {
                        return unsorted();
                    }
                    visit(Some(e.0), e.1, e.2)?;
                    prev_hash = Some(*e);
                }
                Ok(entries.len())
            });
            blocks_ok &= r.record_block(index, i, res);
        }
        let mut prev_key: Option<(Vec<Value>, u64, u32)> = None;
        for (i, b) in ix.btree_blocks.iter().enumerate() {
            if !in_range(b.offset, b.stored_len, data_end) {
                blocks_ok = false;
                continue;
            }
            let res = self.storage.read_btree_index_block(b).and_then(|mut entries| {
                if entries.len() != b.entry_count as usize {
                    return mismatch("entry count");
                }
                if entries.iter().any(|e| e.0.len() != ix.columns.len()) {
                    return mismatch("key column count");
                }
                if let Some((a, z)) = entries.first().zip(entries.last()) {
                    if !same_key(&a.0, &b.min_key) || !same_key(&z.0, &b.max_key) {
                        return mismatch("key range");
                    }
                }
                let mut prev = prev_key.as_ref();
                for e in &entries {
                    if prev.is_some_and(|p| {
                        cmp_key_tuple(&p.0, &e.0, &ix.desc).then((p.1, p.2).cmp(&(e.1, e.2)))
                            == Ordering::Greater
                    }) {
                        return unsorted();
                    }
                    visit(index_key_hash(ix.kind, &e.0), e.1, e.2)?;
                    prev = Some(e);
                }
                let n = entries.len();
                prev_key = entries.pop().or(prev_key.take());
                Ok(n)
            });
            blocks_ok &= r.record_block(index, i, res);
        }

        if !blocks_ok || rows.by_page.len() != pages.len() || rows.cols.is_none() {
            r.skip(
                format!("{} comparison with live rows", index),
                "an index block, table page, or indexed column could not be read",
            );
            return;
        }
        let mut page_ids: Vec<u64> = pages.keys().copied().collect();
        page_ids.sort_unstable();
        let mut matches = true;
        for id in page_ids {
            let expected = rows.by_page.get(&id).copied().unwrap_or_default();
            let actual = found.get(&id).copied().unwrap_or_default();
            if expected != actual {
                matches = false;
                r.problem(
                    index.to_string(),
                    format!(
                        "entries for table '{}' page {} do not match its live rows ({} entries, {} expected)",
                        ix.table_name, id, actual.count, expected.count
                    ),
                );
            }
        }
        r.checked.indexes_matched += matches as u64;
    }
}

impl CheckReport {
    fn problem(&mut self, object: impl Into<String>, detail: String) {
        self.problems.push(finding(object, detail));
    }

    fn note(&mut self, object: impl Into<String>, detail: String) {
        self.notes.push(finding(object, detail));
    }

    fn skip(&mut self, object: impl Into<String>, reason: &str) {
        self.skipped.push(finding(object, reason.into()));
    }

    fn record_block(&mut self, index: &str, block: usize, res: Result<usize>) -> bool {
        match res {
            Ok(entries) => {
                self.checked.index_blocks += 1;
                self.checked.index_entries += entries as u64;
                true
            }
            Err(e) => {
                self.problem(format!("{} block {}", index, block), e.to_string());
                false
            }
        }
    }
}

fn finding(object: impl Into<String>, detail: String) -> CheckFinding {
    // The report already says whether the database is corrupt.
    let detail = detail.trim_start_matches("Database corruption: ").to_string();
    CheckFinding { object: object.into(), detail }
}

fn find_table<'a>(catalog: &'a Catalog, name: &str) -> Option<&'a TableEntry> {
    let matches = |s: &TableSchema| s.name.eq_ignore_ascii_case(name);
    catalog.tables.iter().map(|t| &**t).find(|t| matches(&t.schema))
}

fn out_of_bounds(offset: u64, len: u32, end: u64) -> Error {
    Error::Corruption(format!(
        "{} bytes at byte {} fall outside the data area that ends at byte {}",
        len, offset, end
    ))
}

fn same_key(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.exact_eq(y))
}

/// Compares a decoded column with the row count, zone map, and Bloom filter that queries use to
/// skip pages. A wrong one hides rows without any read error.
fn check_column(v: &ColumnVector, p: &PageMeta, col: usize) -> Result<()> {
    if v.len() != p.row_count as usize {
        return Err(Error::Corruption("value count does not match the page row count".into()));
    }
    let zone = &p.zone_maps[col];
    let mut nulls = 0u32;
    for i in 0..v.len() {
        let value = v.get_value(i);
        if value.is_null() {
            nulls += 1;
            continue;
        }
        let below = zone.min_val.as_ref().is_some_and(|m| value.sql_cmp(m).is_lt());
        let above = zone.max_val.as_ref().is_some_and(|m| value.sql_cmp(m).is_gt());
        if below || above {
            return Err(Error::Corruption("a value lies outside the zone map".into()));
        }
        if p.blooms[col].as_ref().is_some_and(|b| !b.might_contain(&value)) {
            return Err(Error::Corruption("a value is missing from the Bloom filter".into()));
        }
    }
    if nulls != zone.null_count {
        return Err(Error::Corruption("NULL count does not match the zone map".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DbOptions, SharedDatabase};

    fn shared_db(tag: &str) -> (PathBuf, SharedDatabase) {
        let dir = std::env::temp_dir().join(format!("squishdb_check_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqdb");
        let opts = DbOptions { page_rows: 16, ..DbOptions::default() };
        let db = SharedDatabase::open_with_options(&path, opts).unwrap();
        db.connect()
            .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, k TEXT); CREATE INDEX ik ON t (k);")
            .unwrap();
        insert(&db, 0);
        db.checkpoint().unwrap();
        (path, db)
    }

    fn insert(db: &SharedDatabase, from: i64) {
        let rows: Vec<String> = (from..from + 40).map(|i| format!("({}, 'k{}')", i, i % 7)).collect();
        db.connect().execute(&format!("INSERT INTO t VALUES {};", rows.join(", "))).unwrap();
    }

    #[test]
    fn checkpoints_during_the_check_leave_the_snapshot_verifiable() {
        let (path, db) = shared_db("locked");
        let snapshot = Snapshot::open(&path, true).unwrap();
        for i in 1..4 {
            insert(&db, i * 40);
            db.connect().execute(&format!("DELETE FROM t WHERE id = {};", i)).unwrap();
            db.checkpoint().unwrap();
        }
        // VACUUM would replace the file, so the snapshot lock must hold it off.
        assert!(matches!(db.vacuum(), Err(Error::Busy(_))));
        let r = snapshot.check(true).unwrap();
        assert_eq!(r.outcome(), CheckOutcome::Verified, "{}", r);
        assert!(r.changed_during_check);
        assert_eq!(r.checked.rows, 40);

        let r = check_database(&path, true).unwrap();
        assert_eq!(r.outcome(), CheckOutcome::Verified, "{}", r);
        assert!(!r.changed_during_check);
        assert!(r.checked.rows >= 157);
    }

    #[test]
    fn a_change_without_locks_makes_the_check_incomplete() {
        let (path, db) = shared_db("unlocked");
        for full in [false, true] {
            let mut snapshot = Snapshot::open(&path, true).unwrap();
            snapshot.locked = false;
            insert(&db, if full { 1000 } else { 2000 });
            let r = snapshot.check(full).unwrap();
            assert_eq!(r.outcome(), CheckOutcome::Incomplete, "{}", r);
            assert_eq!(r.outcome().exit_code(), 3);
        }
    }
}
