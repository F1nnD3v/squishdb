//! Read-only storage report with bytes per column (`squishdb analyze`).
//!
//! The report opens the database like `Database::open_readonly`: shared locks, WAL replay in
//! memory, no checkpoint, and no format upgrade. It reads page headers. With a sample it also
//! decodes the chunks of a bounded number of pages, one chunk at a time.

use std::fmt::{self, Write as _};
use std::num::NonZeroUsize;
use std::path::Path;

use crate::advise::{AdviseOptions, ClusterPlan};
use crate::encoding::{column_codec, decode_column_vector, int_codec_name};
use crate::index::{IndexEntry, IndexKind};
use crate::pax::{decompress_bytes, ColumnChunkMeta, PaxHeader};
use crate::rpc::json_escape;
use crate::storage::{PageMeta, StorageFile, TableEntry, DATA_START_OFFSET};
use crate::types::{ColumnType, Error, Result};
use crate::vector::ColumnVector;
use crate::Database;

/// Version of the JSON layout. Raise it when a field changes meaning or goes away.
pub const ANALYZE_JSON_VERSION: u32 = 1;

/// Times the open restarts when a writer commits a checkpoint during it.
const SNAPSHOT_ATTEMPTS: usize = 20;

/// Size of the stored values before any encoding. INTEGER and REAL count 8 bytes, TEXT and BLOB
/// their byte length, and NULL 0 bytes. Deleted slots count, because their values are still stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicalBytes {
    Exact(u64),
    /// Scaled from the sampled pages by the number of non-NULL values.
    Estimated(u64),
    /// TEXT or BLOB values that no sample measured.
    Unknown,
    /// An `INTEGER PRIMARY KEY` column. The rowid chunks hold its values.
    InRowids,
}

impl LogicalBytes {
    pub fn bytes(self) -> Option<u64> {
        match self {
            LogicalBytes::Exact(n) | LogicalBytes::Estimated(n) => Some(n),
            LogicalBytes::Unknown | LogicalBytes::InRowids => None,
        }
    }

    pub fn basis(self) -> &'static str {
        match self {
            LogicalBytes::Exact(_) => "exact",
            LogicalBytes::Estimated(_) => "estimated",
            LogicalBytes::Unknown => "unknown",
            LogicalBytes::InRowids => "in_rowids",
        }
    }
}

impl fmt::Display for LogicalBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LogicalBytes::Exact(n) => write!(f, "{}", n),
            LogicalBytes::Estimated(n) => write!(f, "~{}", n),
            other => f.write_str(other.basis()),
        }
    }
}

/// Sampled chunks of one column that use the same inner codec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecUse {
    /// On-disk codec tag, or `None` for a chunk with only NULLs.
    pub id: Option<u8>,
    pub name: &'static str,
    pub chunks: u64,
    pub encoded_bytes: u64,
    pub stored_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct ColumnCost {
    pub name: String,
    pub col_type: ColumnType,
    pub logical: LogicalBytes,
    /// Chunk bytes after the column codec, or `None` if every page is unreadable.
    pub encoded_bytes: Option<u64>,
    /// Chunk bytes in the file, after secondary compression. `None` as for `encoded_bytes`.
    pub stored_bytes: Option<u64>,
    /// Pages that hold a chunk for this column.
    pub chunks: u64,
    /// Older pages written before `ADD COLUMN`. Reads fill in the default value.
    pub pages_without_column: u64,
    /// Chunks with no secondary compression, Deflate, and Brotli.
    pub compression: [u64; 3],
    /// Inner codecs of the sampled chunks, or `None` without a sample.
    pub codecs: Option<Vec<CodecUse>>,
}

const COMPRESSION_NAMES: [&str; 3] = ["none", "deflate", "brotli"];

#[derive(Debug, Clone)]
pub struct IndexCost {
    pub name: String,
    pub kind: IndexKind,
    pub blocks: u64,
    pub entries: u64,
    /// Block bytes before secondary compression.
    pub encoded_bytes: u64,
    pub stored_bytes: u64,
    /// Entries that exist only in memory until the next checkpoint.
    pub buffered_entries: u64,
}

#[derive(Debug, Clone)]
pub struct TableCost {
    pub name: String,
    /// Rows a query returns, including buffered rows.
    pub live_rows: u64,
    /// Rows replayed from the WAL that no page holds yet.
    pub buffered_rows: u64,
    pub deleted_slots: u64,
    pub pages: u64,
    /// Equals `header_bytes + rowids + columns + unreadable_bytes + unattributed_bytes`.
    pub page_bytes: u64,
    pub header_bytes: u64,
    pub rowids: ColumnCost,
    pub columns: Vec<ColumnCost>,
    /// Pages whose header could not be read. The column figures leave them out.
    pub unreadable_pages: u64,
    pub unreadable_bytes: u64,
    /// Page bytes that belong to no header or chunk.
    pub unattributed_bytes: u64,
    /// Pages whose chunks were decoded, or `None` without a sample.
    pub sampled_pages: Option<u64>,
    pub indexes: Vec<IndexCost>,
    /// `CLUSTER BY` advice, only from `analyze_database_with_advice`.
    pub cluster_plan: Option<ClusterPlan>,
}

/// One statement about a named object, such as `table 'a' page 3`. It never contains row values.
#[derive(Debug, Clone)]
pub struct AnalyzeProblem {
    pub object: String,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct AnalyzeReport {
    pub format_version: u32,
    /// Generation of the last checkpoint. Buffered rows come from the WAL on top of it.
    pub generation: u64,
    /// Equals the sum of the seven fields below.
    pub file_bytes: u64,
    pub superblock_bytes: u64,
    pub catalog_bytes: u64,
    /// Pages of every table, even if the report covers one table.
    pub table_page_bytes: u64,
    /// Blocks of every index, even if the report covers one table.
    pub index_bytes: u64,
    /// Superseded pages, index blocks, and catalogs. `VACUUM` reclaims them.
    pub free_bytes: u64,
    /// Bytes after the last checkpoint, such as a checkpoint that did not finish.
    pub tail_bytes: u64,
    /// Difference to the measured file size. Negative if objects overlap or the file is cut off.
    pub unattributed_bytes: i64,
    pub catalog_encoded_bytes: u64,
    /// Size of the separate WAL file.
    pub wal_bytes: u64,
    /// WAL bytes after the last readable frame. Rows in them are not in any count.
    pub wal_unread_bytes: u64,
    pub tables: Vec<TableCost>,
    pub problems: Vec<AnalyzeProblem>,
}

/// Reports where the bytes of a database file go, without modifying it or its WAL.
///
/// `table` limits the per-table part to one table. `sample_pages` decodes up to that many evenly
/// spaced pages per table to find inner codecs and the size of TEXT and BLOB values.
///
/// Damage is reported in `problems`. An `Err` means that no report exists, for example because a
/// writer holds the database, the table does not exist, or the newest catalog is damaged.
pub fn analyze_database<P: AsRef<Path>>(
    path: P,
    table: Option<&str>,
    sample_pages: Option<NonZeroUsize>,
) -> Result<AnalyzeReport> {
    analyze(path.as_ref(), table, sample_pages, None)
}

/// Like `analyze_database`, and also fills in `TableCost::cluster_plan` from the same snapshot.
///
/// A table whose sampled pages cannot be read has an entry in `problems` and no plan.
pub fn analyze_database_with_advice<P: AsRef<Path>>(
    path: P,
    table: Option<&str>,
    sample_pages: Option<NonZeroUsize>,
    advice: &AdviseOptions,
) -> Result<AnalyzeReport> {
    analyze(path.as_ref(), table, sample_pages, Some(advice))
}

fn analyze(
    path: &Path,
    table: Option<&str>,
    sample_pages: Option<NonZeroUsize>,
    advice: Option<&AdviseOptions>,
) -> Result<AnalyzeReport> {
    let (mut db, wal_end) = open_snapshot(path)?;
    let selected = match table {
        Some(name) => match db.find_table_idx(name) {
            Some(i) => i..i + 1,
            None => return Err(Error::Schema(format!("No such table: '{}'", name))),
        },
        None => 0..db.catalog.tables.len(),
    };

    let sb = &db.storage.superblock;
    let wal_bytes = db.wal.file_len();
    let mut r = AnalyzeReport {
        format_version: sb.version,
        generation: sb.generation,
        file_bytes: db.storage.file_len()?,
        superblock_bytes: DATA_START_OFFSET,
        catalog_bytes: sb.catalog_stored_len as u64,
        table_page_bytes: 0,
        index_bytes: 0,
        free_bytes: 0,
        tail_bytes: 0,
        unattributed_bytes: 0,
        catalog_encoded_bytes: sb.catalog_raw_len as u64,
        wal_bytes,
        wal_unread_bytes: wal_bytes.saturating_sub(wal_end),
        tables: Vec::new(),
        problems: Vec::new(),
    };
    attribute_file(&db, &mut r);

    for t in &db.catalog.tables[selected] {
        let hot = db.hot_buffers.get(&t.schema.name.to_ascii_lowercase());
        let mut cost = analyze_table(&mut db.storage, t, sample_pages, &mut r.problems);
        cost.buffered_rows = hot.map_or(0, |rows| rows.len() as u64);
        cost.live_rows += cost.buffered_rows;
        cost.indexes = db
            .catalog
            .indexes
            .iter()
            .filter(|ix| ix.table_name.eq_ignore_ascii_case(&t.schema.name))
            .map(|ix| index_cost(ix))
            .collect();
        r.tables.push(cost);
    }
    if let Some(advice) = advice {
        for t in &mut r.tables {
            match db.advise_cluster(&t.name, advice) {
                Ok(plan) => t.cluster_plan = Some(plan),
                Err(e @ (Error::Corruption(_) | Error::Io(_))) => {
                    problem(&mut r.problems, format!("table '{}' advice", t.name), e.to_string())
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(r)
}

/// Opens the newest generation together with the WAL that belongs to it.
pub(crate) fn open_snapshot(path: &Path) -> Result<(Database, u64)> {
    // Look before locking, so a mistyped path does not leave lock files behind.
    if !std::fs::metadata(path)?.is_file() {
        return Err(Error::InvalidData(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    for _ in 0..SNAPSHOT_ATTEMPTS {
        let before = StorageFile::read_latest_generation(path)?;
        let opened = Database::open_readonly_with_wal_end(path);
        let after = StorageFile::read_latest_generation(path)?;
        if before != after {
            continue;
        }
        let (db, wal_end) = opened?;
        let generation = db.storage.superblock.generation;
        if generation != after {
            return Err(Error::Corruption(format!(
                "The catalog of generation {} is damaged, only generation {} can be opened",
                after, generation
            )));
        }
        return Ok((db, wal_end));
    }
    Err(Error::Busy(format!(
        "Database '{}' kept committing checkpoints while the report was starting",
        path.display()
    )))
}

/// Splits the file size over the catalog, pages, index blocks, and the gaps between them.
fn attribute_file(db: &Database, r: &mut AnalyzeReport) {
    let sb = &db.storage.superblock;
    let mut extents = vec![(sb.catalog_offset, r.catalog_bytes)];
    for t in &db.catalog.tables {
        extents.extend(t.pages.iter().map(|p| (p.offset, p.stored_len as u64)));
        r.table_page_bytes += t.pages.iter().map(|p| p.stored_len as u64).sum::<u64>();
    }
    for ix in &db.catalog.indexes {
        extents.extend(ix.blocks.iter().map(|b| (b.offset, b.stored_len as u64)));
        extents.extend(ix.btree_blocks.iter().map(|b| (b.offset, b.stored_len as u64)));
        r.index_bytes += ix.total_disk_bytes();
    }
    extents.retain(|e| e.1 > 0);
    extents.sort_unstable();

    let data_end = sb.data_end_offset.min(r.file_bytes);
    let mut pos = DATA_START_OFFSET;
    let mut overlaps = 0u64;
    for (offset, len) in extents {
        if offset < pos {
            overlaps += 1;
        }
        r.free_bytes += offset.min(data_end).saturating_sub(pos);
        pos = pos.max(offset.saturating_add(len));
    }
    r.free_bytes += data_end.saturating_sub(pos);
    r.tail_bytes = r.file_bytes - data_end;
    let known = r.superblock_bytes
        + r.catalog_bytes
        + r.table_page_bytes
        + r.index_bytes
        + r.free_bytes
        + r.tail_bytes;
    r.unattributed_bytes = r.file_bytes as i64 - known as i64;
    if overlaps > 0 {
        problem(&mut r.problems, "file", format!("{} stored objects overlap another one", overlaps));
    }
    if pos > r.file_bytes || sb.data_end_offset > r.file_bytes {
        problem(
            &mut r.problems,
            "file",
            format!(
                "{} bytes long, but the catalog refers to data up to byte {}",
                r.file_bytes,
                pos.max(sb.data_end_offset)
            ),
        );
    }
}

fn problem(problems: &mut Vec<AnalyzeProblem>, object: impl Into<String>, detail: String) {
    problems.push(AnalyzeProblem {
        object: object.into(),
        detail,
    });
}

fn index_cost(ix: &IndexEntry) -> IndexCost {
    let hash = ix.blocks.iter().map(|b| (b.entry_count, b.raw_len));
    let btree = ix.btree_blocks.iter().map(|b| (b.entry_count, b.raw_len));
    let mut cost = IndexCost {
        name: ix.name.clone(),
        kind: ix.kind,
        blocks: 0,
        entries: 0,
        encoded_bytes: 0,
        stored_bytes: ix.total_disk_bytes(),
        buffered_entries: (ix.pending_entries.len() + ix.pending_btree.len()) as u64,
    };
    for (entries, raw_len) in hash.chain(btree) {
        cost.blocks += 1;
        cost.entries += entries as u64;
        cost.encoded_bytes += raw_len as u64;
    }
    cost
}

/// Totals for one column, or for the rowids, while its table is scanned.
struct ColumnScan {
    cost: ColumnCost,
    encoded_bytes: u64,
    stored_bytes: u64,
    values: u64,
    sampled_chunks: u64,
    sampled_values: u64,
    sampled_logical: u64,
}

impl ColumnScan {
    fn new(name: &str, col_type: ColumnType, sampling: bool) -> Self {
        ColumnScan {
            cost: ColumnCost {
                name: name.to_string(),
                col_type,
                logical: LogicalBytes::Unknown,
                encoded_bytes: None,
                stored_bytes: None,
                chunks: 0,
                pages_without_column: 0,
                compression: [0; 3],
                codecs: sampling.then(Vec::new),
            },
            encoded_bytes: 0,
            stored_bytes: 0,
            values: 0,
            sampled_chunks: 0,
            sampled_values: 0,
            sampled_logical: 0,
        }
    }

    fn add_chunk(&mut self, cm: &ColumnChunkMeta, values: u64) {
        self.cost.chunks += 1;
        self.encoded_bytes += cm.raw_len as u64;
        self.stored_bytes += cm.stored_len as u64;
        self.cost.compression[cm.algo as usize] += 1;
        self.values += values;
    }

    fn add_codec(&mut self, cm: &ColumnChunkMeta, (id, name): (Option<u8>, &'static str)) {
        let codecs = self.cost.codecs.get_or_insert_with(Vec::new);
        let i = codecs.iter().position(|c| c.id == id).unwrap_or_else(|| {
            codecs.push(CodecUse {
                id,
                name,
                chunks: 0,
                encoded_bytes: 0,
                stored_bytes: 0,
            });
            codecs.len() - 1
        });
        codecs[i].chunks += 1;
        codecs[i].encoded_bytes += cm.raw_len as u64;
        codecs[i].stored_bytes += cm.stored_len as u64;
    }

    /// `nothing_read` means that the table has pages and all of them are unreadable.
    fn finish(mut self, in_rowids: bool, nothing_read: bool) -> ColumnCost {
        if !nothing_read {
            self.cost.encoded_bytes = Some(self.encoded_bytes);
            self.cost.stored_bytes = Some(self.stored_bytes);
        }
        let fixed_width = matches!(self.cost.col_type, ColumnType::Integer | ColumnType::Real);
        self.cost.logical = if in_rowids && self.cost.chunks == 0 {
            LogicalBytes::InRowids
        } else if nothing_read {
            LogicalBytes::Unknown
        } else if fixed_width || self.values == 0 {
            LogicalBytes::Exact(self.values * 8)
        } else if self.sampled_chunks == self.cost.chunks {
            LogicalBytes::Exact(self.sampled_logical)
        } else if self.sampled_values == 0 {
            LogicalBytes::Unknown
        } else {
            let scaled = self.sampled_logical as u128 * self.values as u128;
            LogicalBytes::Estimated((scaled / self.sampled_values as u128) as u64)
        };
        if let Some(codecs) = &mut self.cost.codecs {
            codecs.sort_by_key(|c| std::cmp::Reverse((c.chunks, c.id)));
        }
        self.cost
    }
}

fn analyze_table(
    storage: &mut StorageFile,
    t: &TableEntry,
    sample_pages: Option<NonZeroUsize>,
    problems: &mut Vec<AnalyzeProblem>,
) -> TableCost {
    let sampling = sample_pages.is_some();
    let int_pk = t.schema.integer_pk_col();
    let mut rowids = ColumnScan::new("rowid", ColumnType::Integer, sampling);
    let mut columns: Vec<ColumnScan> = t
        .schema
        .columns
        .iter()
        .map(|c| ColumnScan::new(&c.name, c.col_type, sampling))
        .collect();
    let (mut header_bytes, mut unattributed_bytes) = (0u64, 0u64);
    let (mut unreadable_pages, mut unreadable_bytes) = (0u64, 0u64);

    let page_count = t.pages.len();
    let wanted = sample_pages.map_or(0, |n| n.get().min(page_count));
    let (mut sampled, mut decoded) = (0usize, 0u64);
    for (i, p) in t.pages.iter().enumerate() {
        // Evenly spaced: the k-th sampled page is page k * page_count / wanted.
        let in_sample =
            sampled < wanted && i as u128 == sampled as u128 * page_count as u128 / wanted as u128;
        sampled += in_sample as usize;
        let page = format!("table '{}' page {}", t.schema.name, p.page_id);
        let (data_base, header, unused) = match read_header(storage, t, p) {
            Ok(v) => v,
            Err(e) => {
                unreadable_pages += 1;
                unreadable_bytes += p.stored_len as u64;
                problem(problems, page, e.to_string());
                continue;
            }
        };
        header_bytes += data_base - p.offset;
        unattributed_bytes += unused;
        decoded += in_sample as u64;

        rowids.add_chunk(&header.rowids_chunk, p.row_count as u64);
        if in_sample {
            let res = sample_chunk(storage, p, data_base, &header.rowids_chunk).and_then(|raw| {
                let tag = *raw
                    .first()
                    .ok_or_else(|| Error::Corruption("rowid chunk is empty".into()))?;
                Ok((Some(tag), int_codec_name(tag)?))
            });
            match res {
                Ok(codec) => rowids.add_codec(&header.rowids_chunk, codec),
                Err(e) => problem(problems, format!("{} rowids", page), e.to_string()),
            }
        }
        for (c, scan) in columns.iter_mut().enumerate() {
            let Some(cm) = header.col_chunks.get(c) else {
                scan.cost.pages_without_column += 1;
                continue;
            };
            if Some(c) == int_pk && cm.stored_len == 0 {
                continue;
            }
            let nulls = p.zone_maps[c].null_count;
            scan.add_chunk(cm, p.row_count.saturating_sub(nulls) as u64);
            if !in_sample {
                continue;
            }
            let res = sample_chunk(storage, p, data_base, cm).and_then(|raw| {
                let rows = header.row_count;
                let codec = column_codec(scan.cost.col_type, &raw, rows)?;
                let lens = match scan.cost.col_type {
                    ColumnType::Integer | ColumnType::Real => (0, 0),
                    ty => value_lengths(&decode_column_vector(ty, &raw, &mut 0, rows)?, rows),
                };
                Ok((codec, lens))
            });
            match res {
                Ok((codec, (values, bytes))) => {
                    scan.add_codec(cm, codec);
                    scan.sampled_chunks += 1;
                    scan.sampled_values += values;
                    scan.sampled_logical += bytes;
                }
                Err(e) => {
                    let name = &t.schema.columns[c].name;
                    problem(problems, format!("{} column '{}'", page, name), e.to_string());
                }
            }
        }
    }

    let nothing_read = page_count > 0 && unreadable_pages == page_count as u64;
    TableCost {
        name: t.schema.name.clone(),
        live_rows: t.pages.iter().map(|p| p.live_rows() as u64).sum(),
        buffered_rows: 0,
        deleted_slots: t.pages.iter().map(|p| p.deleted_slots.len() as u64).sum(),
        pages: page_count as u64,
        page_bytes: t.pages.iter().map(|p| p.stored_len as u64).sum(),
        header_bytes,
        rowids: rowids.finish(false, nothing_read),
        columns: columns
            .into_iter()
            .enumerate()
            .map(|(c, scan)| scan.finish(Some(c) == int_pk, nothing_read))
            .collect(),
        unreadable_pages,
        unreadable_bytes,
        unattributed_bytes,
        sampled_pages: sampling.then_some(decoded),
        indexes: Vec::new(),
        cluster_plan: None,
    }
}

/// Reads a page header. Returns the start of the chunks and the page bytes no chunk uses.
fn read_header(storage: &mut StorageFile, t: &TableEntry, p: &PageMeta) -> Result<(u64, PaxHeader, u64)> {
    let (data_base, header) = storage.read_pax_header(p)?;
    let stored = header.stored_col_count;
    if stored > t.schema.columns.len() || p.zone_maps.len() != stored {
        return Err(Error::Corruption(format!(
            "header has {} columns, catalog has {} zone maps, schema has {} columns",
            stored,
            p.zone_maps.len(),
            t.schema.columns.len()
        )));
    }
    let last = header.col_chunks.last().unwrap_or(&header.rowids_chunk);
    let used = data_base - p.offset + last.rel_offset as u64 + last.stored_len as u64;
    let unused = (p.stored_len as u64).checked_sub(used).ok_or_else(|| {
        Error::Corruption(format!("chunks need {} bytes, page has {}", used, p.stored_len))
    })?;
    Ok((data_base, header, unused))
}

/// Reads, verifies, and decompresses one chunk.
fn sample_chunk(
    storage: &mut StorageFile,
    p: &PageMeta,
    data_base: u64,
    cm: &ColumnChunkMeta,
) -> Result<Vec<u8>> {
    let stored = storage.read_chunk(p, data_base, cm)?;
    let actual = crc32fast::hash(&stored);
    if actual != cm.crc32 {
        return Err(Error::Corruption(format!(
            "chunk CRC32 mismatch: expected {:08x}, got {:08x}",
            cm.crc32, actual
        )));
    }
    decompress_bytes(&stored, cm.algo, cm.raw_len as usize)
}

/// Number of non-NULL TEXT or BLOB values and the sum of their lengths.
fn value_lengths(v: &ColumnVector, rows: usize) -> (u64, u64) {
    let (mut values, mut bytes) = (0u64, 0u64);
    for row in (0..rows).filter(|&row| v.is_valid(row)) {
        values += 1;
        bytes += match v {
            ColumnVector::Text { data, .. } => data.as_str_at(row).len(),
            ColumnVector::DictText { dict, codes, .. } => {
                dict.get(codes[row] as usize).map_or(0, str::len)
            }
            ColumnVector::Blob { data, .. } => data[row].len(),
            ColumnVector::Int64 { .. } | ColumnVector::Float64 { .. } => 8,
        } as u64;
    }
    (values, bytes)
}

impl AnalyzeReport {
    /// `complete`, or `corrupt` if `problems` has entries and figures may leave out bytes.
    pub fn result(&self) -> &'static str {
        if self.problems.is_empty() {
            "complete"
        } else {
            "corrupt"
        }
    }

    pub fn to_json(&self) -> String {
        let mut s = format!(
            "{{\"analyze_version\":{},\"result\":\"{}\",\"format_version\":{},\"generation\":{},\"file\":{{\"bytes\":{},\"superblock_bytes\":{},\"catalog_bytes\":{},\"table_page_bytes\":{},\"index_bytes\":{},\"free_bytes\":{},\"tail_bytes\":{},\"unattributed_bytes\":{}}},\"catalog_encoded_bytes\":{},\"wal\":{{\"bytes\":{},\"unread_bytes\":{}}},\"tables\":[",
            ANALYZE_JSON_VERSION,
            self.result(),
            self.format_version,
            self.generation,
            self.file_bytes,
            self.superblock_bytes,
            self.catalog_bytes,
            self.table_page_bytes,
            self.index_bytes,
            self.free_bytes,
            self.tail_bytes,
            self.unattributed_bytes,
            self.catalog_encoded_bytes,
            self.wal_bytes,
            self.wal_unread_bytes,
        );
        json_list(&mut s, &self.tables, |t, s| t.write_json(s));
        s.push_str("],\"problems\":[");
        json_list(&mut s, &self.problems, |p, s| {
            s.push_str("{\"object\":");
            json_escape(&p.object, s);
            s.push_str(",\"detail\":");
            json_escape(&p.detail, s);
            s.push('}');
        });
        s.push_str("]}");
        s
    }
}

fn json_list<T>(s: &mut String, items: &[T], mut write: impl FnMut(&T, &mut String)) {
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        write(item, s);
    }
}

fn json_opt(v: Option<u64>) -> String {
    v.map_or("null".into(), |v| v.to_string())
}

fn text_opt(v: Option<u64>) -> String {
    v.map_or("unknown".into(), |v| v.to_string())
}

impl TableCost {
    /// `partial` if the column figures leave out unreadable pages.
    pub fn column_figures(&self) -> &'static str {
        if self.unreadable_pages > 0 {
            "partial"
        } else {
            "exact"
        }
    }

    fn write_json(&self, s: &mut String) {
        s.push_str("{\"name\":");
        json_escape(&self.name, s);
        let _ = write!(
            s,
            ",\"live_rows\":{},\"buffered_rows\":{},\"deleted_slots\":{},\"pages\":{},\"sampled_pages\":{},\"page_bytes\":{},\"header_bytes\":{},\"unreadable_pages\":{},\"unreadable_bytes\":{},\"unattributed_bytes\":{},\"column_figures\":\"{}\",\"rowids\":",
            self.live_rows,
            self.buffered_rows,
            self.deleted_slots,
            self.pages,
            json_opt(self.sampled_pages),
            self.page_bytes,
            self.header_bytes,
            self.unreadable_pages,
            self.unreadable_bytes,
            self.unattributed_bytes,
            self.column_figures(),
        );
        self.rowids.write_json(s);
        s.push_str(",\"columns\":[");
        json_list(s, &self.columns, |c, s| c.write_json(s));
        s.push_str("],\"indexes\":[");
        json_list(s, &self.indexes, |ix, s| {
            s.push_str("{\"name\":");
            json_escape(&ix.name, s);
            let _ = write!(
                s,
                ",\"kind\":\"{}\",\"blocks\":{},\"entries\":{},\"encoded_bytes\":{},\"stored_bytes\":{},\"buffered_entries\":{}}}",
                ix.kind_name(),
                ix.blocks,
                ix.entries,
                ix.encoded_bytes,
                ix.stored_bytes,
                ix.buffered_entries
            );
        });
        s.push_str("],\"cluster_plan\":");
        s.push_str(&self.cluster_plan.as_ref().map_or("null".into(), ClusterPlan::to_json));
        s.push('}');
    }
}

impl IndexCost {
    fn kind_name(&self) -> &'static str {
        match self.kind {
            IndexKind::Hash => "hash",
            IndexKind::BTree => "btree",
        }
    }
}

impl ColumnCost {
    fn write_json(&self, s: &mut String) {
        s.push_str("{\"name\":");
        json_escape(&self.name, s);
        let _ = write!(
            s,
            ",\"type\":\"{}\",\"logical_bytes\":{},\"logical_basis\":\"{}\",\"encoded_bytes\":{},\"stored_bytes\":{},\"chunks\":{},\"pages_without_column\":{},\"compression\":{{",
            self.col_type.as_str(),
            json_opt(self.logical.bytes()),
            self.logical.basis(),
            json_opt(self.encoded_bytes),
            json_opt(self.stored_bytes),
            self.chunks,
            self.pages_without_column,
        );
        for (i, (name, n)) in COMPRESSION_NAMES.iter().zip(self.compression).enumerate() {
            let _ = write!(s, "{}\"{}\":{}", if i > 0 { "," } else { "" }, name, n);
        }
        s.push_str("},\"sampled_codecs\":");
        match &self.codecs {
            None => s.push_str("null"),
            Some(codecs) => {
                s.push('[');
                json_list(s, codecs, |c, s| {
                    let _ = write!(
                        s,
                        "{{\"id\":{},\"name\":\"{}\",\"chunks\":{},\"encoded_bytes\":{},\"stored_bytes\":{}}}",
                        json_opt(c.id.map(u64::from)),
                        c.name,
                        c.chunks,
                        c.encoded_bytes,
                        c.stored_bytes
                    );
                });
                s.push(']');
            }
        }
        s.push('}');
    }

    /// Secondary compression, sampled codecs, and missing pages as short text.
    fn notes(&self) -> String {
        let mut notes: Vec<String> = COMPRESSION_NAMES
            .iter()
            .zip(self.compression)
            .filter(|(_, n)| *n > 0)
            .map(|(name, n)| format!("{} {}", name, n))
            .collect();
        for c in self.codecs.iter().flatten() {
            notes.push(match c.id {
                Some(id) => format!("codec {}={} {}", id, c.name, c.chunks),
                None => format!("codec {} {}", c.name, c.chunks),
            });
        }
        if self.pages_without_column > 0 {
            notes.push(format!("absent from {} older pages", self.pages_without_column));
        }
        notes.join(", ")
    }
}

impl fmt::Display for AnalyzeReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let summary = match self.result() {
            "complete" => "complete",
            _ => "CORRUPT, some figures leave out damaged data",
        };
        writeln!(f, "Result: {}", summary)?;
        writeln!(f, "Format: v{}, generation {}", self.format_version, self.generation)?;
        writeln!(f, "File: {} bytes", self.file_bytes)?;
        for (label, bytes) in [
            ("superblocks", self.superblock_bytes),
            ("catalog", self.catalog_bytes),
            ("table pages", self.table_page_bytes),
            ("index blocks", self.index_bytes),
            ("free until VACUUM", self.free_bytes),
            ("after last checkpoint", self.tail_bytes),
        ] {
            writeln!(f, "  {:<22}{:>14}", label, bytes)?;
        }
        writeln!(f, "  {:<22}{:>14}", "unattributed", self.unattributed_bytes)?;
        writeln!(f, "Catalog before compression: {} bytes", self.catalog_encoded_bytes)?;
        write!(
            f,
            "WAL: {} bytes in a separate file, {} bytes unread",
            self.wal_bytes, self.wal_unread_bytes
        )?;
        for t in &self.tables {
            write!(f, "\n{}", t)?;
        }
        for p in &self.problems {
            write!(f, "\nProblem: {}: {}", p.object, p.detail)?;
        }
        Ok(())
    }
}

impl fmt::Display for TableCost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "\nTable '{}': {} live rows ({} buffered), {} deleted slots, {} pages",
            self.name, self.live_rows, self.buffered_rows, self.deleted_slots, self.pages
        )?;
        match self.sampled_pages {
            Some(n) => write!(f, "  Sample: {} of {} pages decoded, ~ marks an estimate", n, self.pages)?,
            None => write!(f, "  Sample: none, inner codecs not read (use --sample N)")?,
        }
        if self.unreadable_pages > 0 {
            write!(
                f,
                "\n  PARTIAL: the column figures leave out {} unreadable pages",
                self.unreadable_pages
            )?;
        }
        let all = || std::iter::once(&self.rowids).chain(&self.columns);
        let label = |c: &ColumnCost| format!("{} {}", c.name, c.col_type.as_str());
        let width = all().map(|c| label(c).chars().count()).max().unwrap_or(0).max(22);
        let mut row = |name: &str, logical: &str, encoded: &str, stored: &str, notes: &str| {
            let line = format!(
                "  {:<width$}{:>14}{:>14}{:>14}  {}",
                name, logical, encoded, stored, notes
            );
            write!(f, "\n{}", line.trim_end())
        };
        row("bytes per column", "logical", "encoded", "stored", "")?;
        for c in all() {
            let (encoded, stored) = (text_opt(c.encoded_bytes), text_opt(c.stored_bytes));
            row(&label(c), &c.logical.to_string(), &encoded, &stored, &c.notes())?;
        }
        for (name, bytes) in [
            ("page headers", self.header_bytes),
            ("unreadable pages", self.unreadable_bytes),
            ("unattributed", self.unattributed_bytes),
            ("total page bytes", self.page_bytes),
        ] {
            row(name, "", "", &bytes.to_string(), "")?;
        }
        for ix in &self.indexes {
            write!(
                f,
                "\n  Index '{}' ({}): {} encoded bytes, {} stored bytes, {} blocks, {} entries, {} buffered entries",
                ix.name,
                ix.kind_name(),
                ix.encoded_bytes,
                ix.stored_bytes,
                ix.blocks,
                ix.entries,
                ix.buffered_entries
            )?;
        }
        if let Some(plan) = &self.cluster_plan {
            write!(f, "\n\n{}", plan)?;
        }
        Ok(())
    }
}
