//! Rebuilds tables and indexes for `VACUUM` in bounded memory.
//!
//! Rows and index entries go through [`Sorter`], which writes sorted runs to
//! `<db>.vacuum-sort-<n>` files once its buffer is full and then merges them.
//! Tables whose pages already follow rowid order skip the sort.

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::hash::Hasher;
use std::io::{Read, Seek, SeekFrom, Write};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::index::{
    btree_entry_bytes, cmp_key_tuple, BTreeLeafEntry, IndexEntry, IndexKind, INDEX_BLOCK_ENTRIES,
};
use crate::memory::{page_chunks, row_bytes, MemoryBudget, PAGE_BYTES};
use crate::optimize::Layout;
use crate::parallel::ParallelPool;
use crate::pax::{encode_pax_page, CompressionProfile};
use crate::scan::decoded_bytes;
use crate::shared::HotRows;
use crate::storage::{read_pax_page_from_file, Catalog, PageMeta, StorageFile, TableEntry};
use crate::types::{
    read_uvarint, read_zigzag_varint, write_uvarint, write_zigzag_varint, Error, Result, Row,
    TableSchema, Value,
};

/// Bytes of decoded rows that the row sort holds. All index sorts together get the same amount.
/// A page is decoded whole, so an old page wider than this raises the peak.
const BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Block header in a sort file: payload length (u64) and CRC32 (u32).
const BLOCK_HEADER: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    RunWrite,
    MergeWrite,
    Built,
}

#[cfg(not(test))]
fn budget_bytes() -> usize {
    BUDGET_BYTES
}

#[cfg(not(test))]
#[inline(always)]
fn step(_: Step) -> Result<()> {
    Ok(())
}

#[cfg(test)]
use tests::{budget_bytes, step};

/// The parts of a `Database` that a rebuild reads.
pub(crate) struct Source<'a> {
    pub path: &'a Path,
    pub catalog: &'a Catalog,
    pub hot: &'a HashMap<String, HotRows>,
    pub pool: &'a ParallelPool,
    pub memory: &'a MemoryBudget,
    pub page_rows: usize,
    pub profile: CompressionProfile,
    /// `None` rebuilds every table with `profile`.
    pub changes: Option<&'a Changes>,
}

/// New layouts by lowercase table name.
pub(crate) type Changes = HashMap<String, Layout>;

impl Source<'_> {
    /// Profile for a table that the rebuild encodes again, or `None` if it copies the stored bytes.
    fn rebuild_profile(&self, table: &str) -> Option<CompressionProfile> {
        match self.changes {
            None => Some(self.profile),
            Some(changes) => changes.get(&table.to_ascii_lowercase()).map(|l| l.profile),
        }
    }
}

/// Writes every live row and a fresh copy of every index to `out` and adds them to `catalog`.
pub(crate) fn rebuild(src: &Source, out: &mut StorageFile, catalog: &mut Catalog) -> Result<()> {
    remove_stale_sort_files(src.path);
    let budget = src.memory.share(budget_bytes());
    let files = SortFiles {
        db: src.path,
        next: Cell::new(0),
    };
    let index_budget = budget / src.catalog.indexes.len().max(1);
    let mut indexes: Vec<IndexBuild> = src
        .catalog
        .indexes
        .iter()
        .map(|ix| IndexBuild::new(ix, &files, index_budget))
        .collect();

    for table in &src.catalog.tables {
        let schema = &table.schema;
        let Some(profile) = src.rebuild_profile(&schema.name) else {
            catalog.tables.push(copy_table(src, table, out)?.into());
            continue;
        };
        let hot = src.hot.get(&schema.name.to_ascii_lowercase());
        let hot = hot.into_iter().flat_map(|h| h.iter());
        let mut pages = PageBuilder {
            src,
            schema,
            out,
            indexes: indexes
                .iter_mut()
                .filter(|ix| ix.entry.table_name.eq_ignore_ascii_case(&schema.name))
                .filter_map(|ix| {
                    let cols = ix.entry.columns.iter().map(|c| schema.col_index(c));
                    Some((cols.collect::<Option<Vec<_>>>()?, ix))
                })
                .collect(),
            budget,
            page_bytes: src.memory.share(PAGE_BYTES),
            profile,
            rows: Vec::new(),
            bytes: 0,
            last_page: (0, 0),
            full_pages: 0,
            pages: Vec::new(),
        };

        let live: Vec<&PageMeta> = table.pages.iter().map(|p| &**p).filter(|p| p.live_rows() > 0).collect();
        if let Some(ordered) = pages_in_rowid_order(schema, &live) {
            let mut hot: Vec<&Row> = hot.collect();
            hot.sort_by_key(|r| r.rowid);
            let mut hot = hot.into_iter().peekable();
            for_each_page(src, schema, &ordered, budget, |mut rows| {
                rows.sort_by_key(|r| r.rowid);
                for row in rows {
                    while let Some(h) = hot.next_if(|h| h.rowid < row.rowid) {
                        pages.push(h.clone())?;
                    }
                    pages.push(row)?;
                }
                Ok(())
            })?;
            for h in hot {
                pages.push(h.clone())?;
            }
        } else {
            let mut sorter = Sorter::new(&files, budget, crate::cluster_cmp(schema));
            for_each_page(src, schema, &live, budget, |rows| {
                rows.into_iter().try_for_each(|r| sorter.push(r))
            })?;
            for h in hot {
                sorter.push(h.clone())?;
            }
            let mut sorted = sorter.finish()?;
            while let Some(row) = sorted.next()? {
                pages.push(row)?;
            }
        }
        pages.flush()?;
        catalog.tables.push(TableEntry {
            schema: schema.clone(),
            pages: pages.pages.into_iter().map(Into::into).collect(),
        }.into());
    }

    for (ix, old) in indexes.into_iter().zip(&src.catalog.indexes) {
        let entry = match src.rebuild_profile(&old.table_name) {
            Some(profile) => ix.finish(out, profile)?,
            None => copy_index(src, old, out)?,
        };
        catalog.indexes.push(entry.into());
    }
    step(Step::Built)
}

/// Copies the stored pages of a table. Page ids and deleted slots stay as they are.
fn copy_table(src: &Source, table: &TableEntry, out: &mut StorageFile) -> Result<TableEntry> {
    if src.hot.get(&table.schema.name.to_ascii_lowercase()).is_some_and(|h| !h.is_empty()) {
        return Err(Error::InvalidData("Checkpoint buffered rows before a rewrite".into()));
    }
    let mut from = File::open(src.path)?;
    let mut table = table.clone();
    for page in &mut table.pages {
        page.offset = out.append_copy(&mut from, page.offset, page.stored_len, page.crc32)?;
    }
    Ok(table)
}

fn copy_index(src: &Source, old: &IndexEntry, out: &mut StorageFile) -> Result<IndexEntry> {
    let mut from = File::open(src.path)?;
    let mut ix = old.clone();
    for b in &mut ix.blocks {
        b.offset = out.append_copy(&mut from, b.offset, b.stored_len, b.crc32)?;
    }
    for b in &mut ix.btree_blocks {
        b.offset = out.append_copy(&mut from, b.offset, b.stored_len, b.crc32)?;
    }
    Ok(ix)
}

/// Reads the finished copy at `tmp` back and compares it with the source: checksums, zone maps and
/// index entries through the full `check`, then schemas, index definitions, and the rowid and
/// values of every row in the tables that got a new layout.
pub(crate) fn verify(src: &Source, tmp: &Path) -> Result<()> {
    let differs = |what: String| Error::Corruption(format!("The rewritten copy is wrong: {}", what));
    let report = crate::check::check_private_file(tmp)?;
    if report.outcome() != crate::check::CheckOutcome::Verified {
        let first = report.problems.iter().chain(&report.skipped).next();
        return Err(differs(first.map_or_else(String::new, |f| format!("{}: {}", f.object, f.detail))));
    }
    let (_, catalog) = StorageFile::open_readonly(tmp)?;
    if catalog.tables.len() != src.catalog.tables.len()
        || catalog.indexes.len() != src.catalog.indexes.len()
    {
        return Err(differs("a table or an index is missing".into()));
    }
    for (new, old) in catalog.indexes.iter().zip(&src.catalog.indexes) {
        let definition = |i: &IndexEntry| {
            (i.name.clone(), i.table_name.clone(), i.columns.clone(), i.desc.clone(), i.kind, i.unique)
        };
        if definition(new) != definition(old) {
            return Err(differs(format!("index '{}' changed", old.name)));
        }
    }
    let copy = Source { path: tmp, catalog: &catalog, ..*src };
    for (new, old) in catalog.tables.iter().zip(&src.catalog.tables) {
        if new.schema != old.schema {
            return Err(differs(format!("the schema of table '{}' changed", old.schema.name)));
        }
        // The full check covered the checksums of pages that were copied.
        if src.rebuild_profile(&old.schema.name).is_some()
            && row_sum(&copy, new)? != row_sum(src, old)?
        {
            return Err(differs(format!("the rows of table '{}' changed", old.schema.name)));
        }
    }
    Ok(())
}

/// Count and order-independent sum of the hashes of all live rows, rowids included.
fn row_sum(src: &Source, table: &TableEntry) -> Result<(u64, u64)> {
    let pages: Vec<&PageMeta> = table.pages.iter().map(|p| &**p).collect();
    let (mut count, mut sum, mut buf) = (0u64, 0u64, Vec::new());
    for_each_page(src, &table.schema, &pages, src.memory.share(budget_bytes()), |rows| {
        for row in rows {
            buf.clear();
            row.write(&mut buf);
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            hasher.write(&buf);
            count += 1;
            sum = sum.wrapping_add(hasher.finish());
        }
        Ok(())
    })?;
    Ok((count, sum))
}

/// Estimated size of the sort files that a rebuild of `rows` rows writes: one row sort if `sorts`
/// is true, and one sort per entry of `indexes`, which holds the key columns and the kind.
/// `total_indexes` is the number of indexes in the database, which share one budget.
pub(crate) fn sort_file_bytes(
    memory: &MemoryBudget,
    sample: &[Row],
    rows: u64,
    sorts: bool,
    indexes: &[(Vec<usize>, IndexKind)],
    total_indexes: usize,
) -> u64 {
    fn spill<T: Spill>(items: impl Iterator<Item = T>, scale: f64, budget: usize) -> f64 {
        let (mut held, mut stored, mut buf) = (0usize, 0usize, Vec::new());
        for item in items {
            held += item.mem_bytes();
            buf.clear();
            item.write(&mut buf);
            stored += buf.len();
        }
        match held as f64 * scale / budget as f64 {
            runs if runs <= 1.0 => 0.0,
            // A merge holds one block of 1/256 budget per run in a quarter of the budget.
            runs if runs <= 64.0 => stored as f64 * scale,
            _ => 2.0 * stored as f64 * scale,
        }
    }
    if sample.is_empty() {
        return 0;
    }
    let scale = rows as f64 / sample.len() as f64;
    let budget = memory.share(budget_bytes());
    let mut bytes = if sorts { spill(sample.iter().cloned(), scale, budget) } else { 0.0 };
    let budget = budget / total_indexes.max(1);
    for (cols, kind) in indexes {
        let slots = sample.iter().zip(0u32..);
        bytes += match kind {
            IndexKind::Hash => spill(slots.map(|(_, i)| (u64::MAX, rows, i)), scale, budget),
            IndexKind::BTree => {
                let key = |r: &Row| cols.iter().map(|&c| r.values[c].clone()).collect::<Vec<_>>();
                spill(slots.map(|(r, i)| -> BTreeLeafEntry { (key(r), rows, i) }), scale, budget)
            }
        };
    }
    bytes as u64
}

/// Returns the pages by ascending rowid if the table has no cluster key and no two pages overlap.
pub(crate) fn pages_in_rowid_order<'p>(
    schema: &TableSchema,
    live: &[&'p PageMeta],
) -> Option<Vec<&'p PageMeta>> {
    if schema.cluster_by.iter().any(|c| schema.col_index(c).is_some()) {
        return None;
    }
    let mut pages = live.to_vec();
    pages.sort_by_key(|p| p.min_rowid);
    pages
        .windows(2)
        .all(|w| w[0].max_rowid < w[1].min_rowid)
        .then_some(pages)
}

/// Decodes `pages` in order and passes the live rows of each page to `f`.
fn for_each_page(
    src: &Source,
    schema: &TableSchema,
    pages: &[&PageMeta],
    budget: usize,
    mut f: impl FnMut(Vec<Row>) -> Result<()>,
) -> Result<()> {
    let mut largest = 0usize;
    let mut held = src.memory.hold();
    let mut rest = pages;
    while !rest.is_empty() {
        // Decode one page first to learn its size, then as many at once as a quarter of the
        // budget allows.
        let batch = match largest {
            0 => 1,
            n => (budget / 4 / n).clamp(1, src.pool.worker_count()),
        };
        // Later pages can be larger than any so far.
        let mut estimate = 0;
        let fits = rest.iter().take(batch).take_while(|m| {
            estimate += decoded_bytes(m, schema, None);
            estimate <= budget / 4
        });
        let (now, later) = rest.split_at(fits.count().max(1));
        rest = later;
        held.set(&format!("Reading a page of '{}'", schema.name), || {
            now.iter().map(|m| decoded_bytes(m, schema, None)).sum()
        })?;
        let decoded = src.pool.execute_indexed(now, |_, meta| -> Result<(usize, Vec<Row>)> {
            let rows = read_pax_page_from_file(&mut File::open(src.path)?, schema, meta, None)?;
            let bytes: usize = rows.iter().map(Spill::mem_bytes).sum();
            let live = rows
                .into_iter()
                .enumerate()
                .filter(|(slot, _)| !meta.is_deleted(*slot as u32))
                .map(|(_, r)| r)
                .collect();
            Ok((bytes, live))
        });
        for page in decoded {
            let (bytes, rows) = page?;
            largest = largest.max(bytes);
            f(rows)?;
        }
    }
    Ok(())
}

/// Cuts sorted rows into pages and compresses up to one page per worker at a time.
struct PageBuilder<'a, 'f> {
    src: &'a Source<'a>,
    schema: &'a TableSchema,
    out: &'a mut StorageFile,
    /// Indexes of this table with the positions of their key columns.
    indexes: Vec<(Vec<usize>, &'a mut IndexBuild<'f>)>,
    budget: usize,
    /// A page ends early once its rows take this much memory.
    page_bytes: usize,
    profile: CompressionProfile,
    rows: Vec<Row>,
    bytes: usize,
    /// Rows and bytes of the page that is not full yet, at the end of `rows`.
    last_page: (usize, usize),
    full_pages: usize,
    pages: Vec<PageMeta>,
}

impl PageBuilder<'_, '_> {
    fn push(&mut self, row: Row) -> Result<()> {
        let bytes = row.mem_bytes();
        self.bytes += bytes;
        self.last_page.0 += 1;
        self.last_page.1 += bytes;
        self.rows.push(row);
        if self.last_page.0 == self.src.page_rows || self.last_page.1 >= self.page_bytes {
            self.last_page = (0, 0);
            self.full_pages += 1;
            if self.full_pages >= self.src.pool.worker_count() || self.bytes >= self.budget {
                self.flush()?;
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        let chunks = page_chunks(&self.rows, self.src.page_rows, self.page_bytes);
        let encoded = self.src.pool.execute_indexed(&chunks, |_, chunk| {
            encode_pax_page(self.schema, chunk, self.profile)
        });
        for (chunk, page) in chunks.into_iter().zip(encoded) {
            let meta = self.out.write_encoded_pax_page(page?)?;
            for (cols, ix) in &mut self.indexes {
                let key = |r: &Row| cols.iter().map(|&c| r.values[c].clone()).collect();
                ix.add_page(meta.page_id, chunk.iter().map(key).collect())?;
            }
            self.pages.push(meta);
        }
        self.rows.clear();
        self.bytes = 0;
        self.full_pages = 0;
        Ok(())
    }
}

/// An index under construction. Only the sorter that matches its kind receives entries.
struct IndexBuild<'f> {
    entry: IndexEntry,
    hash: Sorter<'f, (u64, u64, u32)>,
    btree: Sorter<'f, BTreeLeafEntry>,
}

impl<'f> IndexBuild<'f> {
    fn new(old: &IndexEntry, files: &'f SortFiles<'f>, budget: usize) -> Self {
        let entry = IndexEntry::new_composite(
            old.name.clone(),
            old.table_name.clone(),
            old.columns.clone(),
            old.desc.clone(),
            old.kind,
            old.unique,
        );
        let desc = entry.desc.clone();
        IndexBuild {
            entry,
            hash: Sorter::new(files, budget, Ord::cmp),
            btree: Sorter::new(files, budget, move |a: &BTreeLeafEntry, b: &BTreeLeafEntry| {
                cmp_key_tuple(&a.0, &b.0, &desc).then_with(|| (a.1, a.2).cmp(&(b.1, b.2)))
            }),
        }
    }

    fn add_page(&mut self, page_id: u64, keys: Vec<Vec<Value>>) -> Result<()> {
        self.entry.index_page_tuples_unsorted(page_id, keys);
        let hash = &mut self.hash;
        self.entry.pending_entries.drain(..).try_for_each(|e| hash.push(e))?;
        let btree = &mut self.btree;
        self.entry.pending_btree.drain(..).try_for_each(|e| btree.push(e))
    }

    fn finish(self, out: &mut StorageFile, profile: CompressionProfile) -> Result<IndexEntry> {
        let mut entry = self.entry;
        // `add_page` leaves the buffers empty but allocated, and the catalog outlives the rebuild.
        entry.pending_entries = Vec::new();
        entry.pending_btree = Vec::new();
        let mut hash = self.hash.finish()?;
        loop {
            let block = hash.next_chunk(INDEX_BLOCK_ENTRIES)?;
            if block.is_empty() {
                break;
            }
            entry.blocks.push(out.write_index_block(&block, profile)?);
        }
        let mut btree = self.btree.finish()?;
        loop {
            let block = btree.next_chunk(INDEX_BLOCK_ENTRIES)?;
            if block.is_empty() {
                break;
            }
            let meta = out.write_btree_index_block(&block, entry.columns.len(), profile)?;
            entry.btree_blocks.push(meta);
        }
        Ok(entry)
    }
}

/// An item that a [`Sorter`] can write to disk and read back.
trait Spill: Sized {
    /// Approximate memory of the decoded item, including its heap allocations.
    fn mem_bytes(&self) -> usize;
    fn write(&self, out: &mut Vec<u8>);
    fn read(buf: &[u8], pos: &mut usize) -> Result<Self>;
}

fn write_values(values: &[Value], out: &mut Vec<u8>) {
    write_uvarint(values.len() as u64, out);
    for v in values {
        v.write_binary(out);
    }
}

fn read_values(buf: &[u8], pos: &mut usize) -> Result<Vec<Value>> {
    let n = read_uvarint(buf, pos)? as usize;
    if n > buf.len() - *pos {
        return Err(Error::Corruption("VACUUM sort file: value count exceeds block".into()));
    }
    let mut values = Vec::with_capacity(n);
    for _ in 0..n {
        values.push(Value::read_binary(buf, pos)?);
    }
    Ok(values)
}

impl Spill for Row {
    fn mem_bytes(&self) -> usize {
        row_bytes(self)
    }
    fn write(&self, out: &mut Vec<u8>) {
        write_zigzag_varint(self.rowid, out);
        write_values(&self.values, out);
    }
    fn read(buf: &[u8], pos: &mut usize) -> Result<Self> {
        Ok(Row {
            rowid: read_zigzag_varint(buf, pos)?,
            values: read_values(buf, pos)?,
        })
    }
}

impl Spill for (u64, u64, u32) {
    fn mem_bytes(&self) -> usize {
        size_of::<Self>()
    }
    fn write(&self, out: &mut Vec<u8>) {
        write_uvarint(self.0, out);
        write_uvarint(self.1, out);
        write_uvarint(self.2 as u64, out);
    }
    fn read(buf: &[u8], pos: &mut usize) -> Result<Self> {
        Ok((
            read_uvarint(buf, pos)?,
            read_uvarint(buf, pos)?,
            read_uvarint(buf, pos)? as u32,
        ))
    }
}

impl Spill for BTreeLeafEntry {
    fn mem_bytes(&self) -> usize {
        btree_entry_bytes(self)
    }
    fn write(&self, out: &mut Vec<u8>) {
        write_values(&self.0, out);
        write_uvarint(self.1, out);
        write_uvarint(self.2 as u64, out);
    }
    fn read(buf: &[u8], pos: &mut usize) -> Result<Self> {
        Ok((
            read_values(buf, pos)?,
            read_uvarint(buf, pos)?,
            read_uvarint(buf, pos)? as u32,
        ))
    }
}

fn sort_file_prefix(db: &Path) -> OsString {
    let mut prefix = db.as_os_str().to_os_string();
    prefix.push(".vacuum-sort-");
    prefix
}

/// Deletes sort files that a killed `VACUUM` left behind. The caller holds the write lock.
fn remove_stale_sort_files(db: &Path) {
    let prefix = PathBuf::from(sort_file_prefix(db));
    let (Some(dir), Some(name)) = (prefix.parent(), prefix.file_name()) else {
        return;
    };
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let file = entry.file_name();
        let number = file.as_encoded_bytes().strip_prefix(name.as_encoded_bytes());
        if number.is_some_and(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit)) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Names the sort files of one `VACUUM`.
struct SortFiles<'a> {
    db: &'a Path,
    next: Cell<u32>,
}

impl SortFiles<'_> {
    fn create(&self) -> Result<SortFile> {
        let mut path = sort_file_prefix(self.db);
        path.push(self.next.get().to_string());
        self.next.set(self.next.get() + 1);
        let path = PathBuf::from(path);
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let file = opts.open(&path)?;
        Ok(SortFile {
            file: Some(file),
            path,
            len: 0,
        })
    }
}

/// A temporary file of sorted runs, deleted on drop.
struct SortFile {
    file: Option<File>,
    path: PathBuf,
    len: u64,
}

impl SortFile {
    fn file(&mut self) -> &mut File {
        self.file.as_mut().expect("sort file is open until drop")
    }
}

impl Drop for SortFile {
    fn drop(&mut self) {
        // Windows cannot delete an open file.
        self.file.take();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A sorted byte range of a [`SortFile`].
struct Run {
    start: u64,
    end: u64,
    /// Memory of the largest decoded block, which a merge holds for this run.
    max_block: usize,
}

/// Appends one run to a sort file as blocks of about `block_bytes` decoded bytes.
struct RunWriter<'s> {
    to: &'s mut SortFile,
    step: Step,
    block_bytes: usize,
    block: Vec<u8>,
    block_mem: usize,
    run: Run,
}

impl<'s> RunWriter<'s> {
    fn new(to: &'s mut SortFile, step: Step, block_bytes: usize) -> Self {
        let start = to.len;
        RunWriter {
            to,
            step,
            block_bytes,
            block: vec![0; BLOCK_HEADER],
            block_mem: 0,
            run: Run {
                start,
                end: start,
                max_block: 0,
            },
        }
    }

    fn push<T: Spill>(&mut self, item: &T) -> Result<()> {
        item.write(&mut self.block);
        self.block_mem += item.mem_bytes();
        if self.block_mem >= self.block_bytes {
            self.write_block()?;
        }
        Ok(())
    }

    fn write_block(&mut self) -> Result<()> {
        step(self.step)?;
        let payload = &self.block[BLOCK_HEADER..];
        let (len, crc) = (payload.len() as u64, crc32fast::hash(payload));
        self.block[..8].copy_from_slice(&len.to_le_bytes());
        self.block[8..BLOCK_HEADER].copy_from_slice(&crc.to_le_bytes());
        self.to.file().write_all(&self.block)?;
        self.to.len += self.block.len() as u64;
        self.run.max_block = self.run.max_block.max(self.block_mem);
        self.block.truncate(BLOCK_HEADER);
        self.block_mem = 0;
        Ok(())
    }

    fn finish(mut self) -> Result<Run> {
        if self.block_mem > 0 {
            self.write_block()?;
        }
        self.run.end = self.to.len;
        Ok(self.run)
    }
}

type Cmp<'a, T> = Rc<dyn Fn(&T, &T) -> Ordering + 'a>;

/// Stable external merge sort that buffers up to `budget` bytes.
struct Sorter<'a, T> {
    files: &'a SortFiles<'a>,
    cmp: Cmp<'a, T>,
    budget: usize,
    buf: Vec<T>,
    bytes: usize,
    spilled: Option<SortFile>,
    runs: Vec<Run>,
}

impl<'a, T: Spill> Sorter<'a, T> {
    fn new(
        files: &'a SortFiles<'a>,
        budget: usize,
        cmp: impl Fn(&T, &T) -> Ordering + 'a,
    ) -> Self {
        Sorter {
            files,
            cmp: Rc::new(cmp),
            budget,
            buf: Vec::new(),
            bytes: 0,
            spilled: None,
            runs: Vec::new(),
        }
    }

    fn push(&mut self, item: T) -> Result<()> {
        let bytes = item.mem_bytes();
        if self.bytes + bytes > self.budget && !self.buf.is_empty() {
            self.write_run()?;
        }
        self.bytes += bytes;
        self.buf.push(item);
        Ok(())
    }

    fn write_run(&mut self) -> Result<()> {
        self.buf.sort_by(|a, b| (self.cmp)(a, b));
        let to = match &mut self.spilled {
            Some(f) => f,
            none => none.insert(self.files.create()?),
        };
        let mut run = RunWriter::new(to, Step::RunWrite, self.budget / 256);
        for item in self.buf.drain(..) {
            run.push(&item)?;
        }
        self.runs.push(run.finish()?);
        self.bytes = 0;
        Ok(())
    }

    fn finish(mut self) -> Result<Sorted<'a, T>> {
        if self.spilled.is_none() {
            self.buf.sort_by(|a, b| (self.cmp)(a, b));
            return Ok(Sorted::Memory(self.buf.into_iter()));
        }
        if !self.buf.is_empty() {
            self.write_run()?;
        }
        self.buf = Vec::new();
        let mut from = self.spilled.take().expect("checked above");
        let mut runs = self.runs;
        loop {
            let mut groups = merge_groups(runs, self.budget / 4);
            if groups.len() == 1 {
                return Ok(Sorted::Disk(Merge::new(from, groups.remove(0), self.cmp)?));
            }
            let mut to = self.files.create()?;
            runs = Vec::with_capacity(groups.len());
            for group in groups {
                let mut merge = Merge::new(from, group, Rc::clone(&self.cmp))?;
                let mut run = RunWriter::new(&mut to, Step::MergeWrite, self.budget / 256);
                while let Some(item) = merge.next()? {
                    run.push(&item)?;
                }
                runs.push(run.finish()?);
                from = merge.file;
            }
            from = to;
        }
    }
}

/// Splits runs into adjacent groups whose merge holds at most `budget` bytes of blocks.
/// Every group but the last has at least two runs, so each pass leaves fewer runs.
fn merge_groups(runs: Vec<Run>, budget: usize) -> Vec<Vec<Run>> {
    let mut groups: Vec<Vec<Run>> = Vec::new();
    let mut held = 0usize;
    for run in runs {
        match groups.last_mut() {
            Some(g) if g.len() < 2 || held + run.max_block <= budget => {
                held += run.max_block;
                g.push(run);
            }
            _ => {
                held = run.max_block;
                groups.push(vec![run]);
            }
        }
    }
    groups
}

enum Sorted<'a, T> {
    Memory(std::vec::IntoIter<T>),
    Disk(Merge<'a, T>),
}

impl<T: Spill> Sorted<'_, T> {
    fn next(&mut self) -> Result<Option<T>> {
        match self {
            Sorted::Memory(items) => Ok(items.next()),
            Sorted::Disk(merge) => merge.next(),
        }
    }

    fn next_chunk(&mut self, max: usize) -> Result<Vec<T>> {
        let mut chunk = Vec::new();
        while chunk.len() < max {
            match self.next()? {
                Some(item) => chunk.push(item),
                None => break,
            }
        }
        Ok(chunk)
    }
}

/// Merges adjacent runs. Ties go to the earlier run, which keeps the sort stable.
struct Merge<'a, T> {
    file: SortFile,
    runs: Vec<(Run, std::vec::IntoIter<T>)>,
    heap: BinaryHeap<Head<'a, T>>,
    cmp: Cmp<'a, T>,
}

impl<'a, T: Spill> Merge<'a, T> {
    fn new(file: SortFile, runs: Vec<Run>, cmp: Cmp<'a, T>) -> Result<Self> {
        let mut merge = Merge {
            file,
            runs: runs.into_iter().map(|r| (r, Vec::new().into_iter())).collect(),
            heap: BinaryHeap::new(),
            cmp,
        };
        for i in 0..merge.runs.len() {
            merge.advance(i)?;
        }
        Ok(merge)
    }

    fn next(&mut self) -> Result<Option<T>> {
        let Some(head) = self.heap.pop() else {
            return Ok(None);
        };
        self.advance(head.run)?;
        Ok(Some(head.item))
    }

    /// Moves the next item of run `i` to the heap.
    fn advance(&mut self, i: usize) -> Result<()> {
        let (run, items) = &mut self.runs[i];
        if items.as_slice().is_empty() && run.start < run.end {
            // Free the old block before reading the next one.
            *items = Vec::new().into_iter();
            *items = read_block(self.file.file(), run)?.into_iter();
        }
        if let Some(item) = items.next() {
            self.heap.push(Head {
                item,
                run: i,
                cmp: Rc::clone(&self.cmp),
            });
        }
        Ok(())
    }
}

fn read_block<T: Spill>(file: &mut File, run: &mut Run) -> Result<Vec<T>> {
    let damaged = || Error::Corruption("VACUUM sort file is damaged".into());
    let mut header = [0u8; BLOCK_HEADER];
    file.seek(SeekFrom::Start(run.start))?;
    file.read_exact(&mut header)?;
    let len = u64::from_le_bytes(header[..8].try_into().unwrap());
    let crc = u32::from_le_bytes(header[8..].try_into().unwrap());
    if len > (run.end - run.start).saturating_sub(BLOCK_HEADER as u64) {
        return Err(damaged());
    }
    let mut payload = vec![0u8; len as usize];
    file.read_exact(&mut payload)?;
    if crc32fast::hash(&payload) != crc {
        return Err(damaged());
    }
    run.start += BLOCK_HEADER as u64 + len;
    let mut items = Vec::new();
    let mut pos = 0;
    while pos < payload.len() {
        items.push(T::read(&payload, &mut pos)?);
    }
    Ok(items)
}

/// The next item of one run. `BinaryHeap` pops the greatest, so the order is reversed.
struct Head<'a, T> {
    item: T,
    run: usize,
    cmp: Cmp<'a, T>,
}

impl<T> Ord for Head<'_, T> {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.cmp)(&other.item, &self.item).then(other.run.cmp(&self.run))
    }
}

impl<T> PartialOrd for Head<'_, T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> PartialEq for Head<'_, T> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl<T> Eq for Head<'_, T> {}

#[cfg(test)]
#[path = "vacuum_tests.rs"]
mod tests;
