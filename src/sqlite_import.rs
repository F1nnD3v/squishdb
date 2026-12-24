use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::index::IndexKind;
use crate::pax::CompressionProfile;
use crate::memory::{values_bytes, LOAD_BATCH_BYTES};
use crate::types::{
    CheckConstraint, ColumnDef, ColumnType, Error, FkAction, ForeignKeyDef, Result, Value,
};
use crate::{Database, DbOptions};

mod verify;
pub use verify::{migrate_sqlite_verified, TableVerification, VerifiedMigration, VerifyOutcome};

const MAX_SQLITE_BTREE_DEPTH: usize = 64;

#[derive(Debug, Clone)]
pub struct MigrateOptions {
    pub compression: CompressionProfile,
    pub cluster_by: HashMap<String, Vec<String>>,
    pub parallel_workers: usize,
}

impl Default for MigrateOptions {
    fn default() -> Self {
        MigrateOptions {
            compression: CompressionProfile::Balanced,
            cluster_by: HashMap::new(),
            parallel_workers: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MigrationReport {
    pub tables_migrated: usize,
    pub indexes_migrated: usize,
    pub total_rows: u64,
    pub sqlite_bytes: u64,
    pub sqdb_bytes: u64,
}

// ============================================================================
// Pure-Rust SQLite 3 Binary File Reader (B-trees, Overflow Pages, Records, WAL)
// ============================================================================

struct SqliteReader {
    file: File,
    page_size: usize,
    usable_size: usize,
    text_encoding: u32,
    max_payload_bytes: usize,
    wal_pages: HashMap<u32, Vec<u8>>,
    /// Returns TEXT that is not valid in the database encoding as a BLOB of the stored bytes,
    /// so verification sees the bytes that the lossy decoding replaces.
    strict_text: bool,
}

impl SqliteReader {
    fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let db_file_len = file.metadata()?.len();
        let mut hdr = [0u8; 100];
        file.read_exact(&mut hdr).map_err(|e| {
            Error::InvalidData(format!("Cannot read SQLite header from '{}': {}", path.display(), e))
        })?;
        if &hdr[0..16] != b"SQLite format 3\0" {
            return Err(Error::InvalidData(format!(
                "'{}' is not a valid SQLite 3 database file",
                path.display()
            )));
        }
        let raw_ps = u16::from_be_bytes([hdr[16], hdr[17]]) as usize;
        let page_size = if raw_ps == 1 { 65536 } else { raw_ps };
        if page_size < 512 || !page_size.is_power_of_two() {
            return Err(Error::Corruption(format!(
                "Invalid SQLite page size: {}",
                page_size
            )));
        }
        let reserved = hdr[20] as usize;
        let usable_size = page_size.saturating_sub(reserved);
        if usable_size < 480 {
            return Err(Error::Corruption("Invalid SQLite usable page size".into()));
        }
        let text_encoding = u32::from_be_bytes([hdr[56], hdr[57], hdr[58], hdr[59]]);

        // Only replay companion -wal when header format read/write versions indicate WAL mode (2/2).
        let is_wal_mode = hdr[18] == 2 && hdr[19] == 2;
        let (wal_pages, wal_file_len) = if is_wal_mode {
            Self::load_sqlite_wal(path, page_size)?
        } else {
            (HashMap::new(), 0u64)
        };
        let max_payload_bytes = db_file_len
            .saturating_add(wal_file_len)
            .max(page_size as u64)
            .min(usize::MAX as u64) as usize;

        Ok(SqliteReader {
            file,
            page_size,
            usable_size,
            text_encoding,
            max_payload_bytes,
            wal_pages,
            strict_text: false,
        })
    }

    /// SQLite WAL cumulative checksum (Section 2.2 of SQLite WAL file format specification).
    fn sqlite_wal_checksum(bytes: &[u8], init: (u32, u32), big_endian: bool) -> (u32, u32) {
        let (mut s0, mut s1) = init;
        for chunk in bytes.chunks_exact(8) {
            let x0 = if big_endian {
                u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
            } else {
                u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
            };
            let x1 = if big_endian {
                u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]])
            } else {
                u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]])
            };
            s0 = s0.wrapping_add(x0).wrapping_add(s1);
            s1 = s1.wrapping_add(x1).wrapping_add(s0);
        }
        (s0, s1)
    }

    /// Streams committed, checksum-verified frames from a companion `<file>-wal` when SQLite is in WAL mode.
    fn load_sqlite_wal(
        db_path: &Path,
        expected_page_size: usize,
    ) -> Result<(HashMap<u32, Vec<u8>>, u64)> {
        let mut wal_os = db_path.as_os_str().to_os_string();
        wal_os.push("-wal");
        let f = match File::open(Path::new(&wal_os)) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok((HashMap::new(), 0)),
            Err(e) => return Err(e.into()),
        };
        let wal_len = f.metadata()?.len();
        if wal_len == 0 {
            return Ok((HashMap::new(), 0));
        }
        if wal_len < 32 {
            return Err(Error::Corruption("Truncated SQLite WAL header".into()));
        }
        let mut reader = BufReader::new(f);
        let mut hdr = [0u8; 32];
        reader.read_exact(&mut hdr)?;
        let magic = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let big_endian = match magic {
            0x377f_0682 => false,
            0x377f_0683 => true,
            _ => {
                return Err(Error::Corruption(format!(
                    "Invalid SQLite WAL magic: 0x{:08x}",
                    magic
                )));
            }
        };
        let wal_ps = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
        if wal_ps != expected_page_size {
            return Err(Error::Corruption(format!(
                "SQLite WAL page size {} does not match database page size {}",
                wal_ps, expected_page_size
            )));
        }
        let salt1 = u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
        let salt2 = u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
        let hdr_c0 = u32::from_be_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]);
        let hdr_c1 = u32::from_be_bytes([hdr[28], hdr[29], hdr[30], hdr[31]]);
        let calc_hdr = Self::sqlite_wal_checksum(&hdr[0..24], (0, 0), big_endian);
        if calc_hdr != (hdr_c0, hdr_c1) {
            return Err(Error::Corruption("SQLite WAL header checksum mismatch".into()));
        }

        let frame_size = 24 + wal_ps;
        let mut frame_buf = vec![0u8; frame_size];
        let mut committed = HashMap::new();
        let mut pending: Vec<(u32, Vec<u8>)> = Vec::new();
        let mut running_csum = calc_hdr;

        loop {
            match reader.read_exact(&mut frame_buf) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e.into()),
            }
            let pgno = u32::from_be_bytes([frame_buf[0], frame_buf[1], frame_buf[2], frame_buf[3]]);
            let commit_pages =
                u32::from_be_bytes([frame_buf[4], frame_buf[5], frame_buf[6], frame_buf[7]]);
            let f_salt1 =
                u32::from_be_bytes([frame_buf[8], frame_buf[9], frame_buf[10], frame_buf[11]]);
            let f_salt2 =
                u32::from_be_bytes([frame_buf[12], frame_buf[13], frame_buf[14], frame_buf[15]]);
            let f_c0 =
                u32::from_be_bytes([frame_buf[16], frame_buf[17], frame_buf[18], frame_buf[19]]);
            let f_c1 =
                u32::from_be_bytes([frame_buf[20], frame_buf[21], frame_buf[22], frame_buf[23]]);
            if f_salt1 != salt1 || f_salt2 != salt2 || pgno == 0 {
                break;
            }
            let page_slice = &frame_buf[24..frame_size];
            let step1 = Self::sqlite_wal_checksum(&frame_buf[0..8], running_csum, big_endian);
            let step2 = Self::sqlite_wal_checksum(page_slice, step1, big_endian);
            if step2 != (f_c0, f_c1) {
                break;
            }
            running_csum = step2;
            pending.push((pgno, page_slice.to_vec()));
            if commit_pages > 0 {
                for (p, data) in pending.drain(..) {
                    committed.insert(p, data);
                }
            }
        }
        Ok((committed, wal_len))
    }

    fn read_page(&mut self, pgno: u32) -> Result<Vec<u8>> {
        if pgno == 0 {
            return Err(Error::Corruption("SQLite page number 0 is invalid".into()));
        }
        if let Some(p) = self.wal_pages.get(&pgno) {
            return Ok(p.clone());
        }
        let offset = ((pgno as u64) - 1)
            .checked_mul(self.page_size as u64)
            .ok_or_else(|| Error::Corruption("SQLite page offset overflow".into()))?;
        self.file.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; self.page_size];
        self.file.read_exact(&mut buf)?;
        Ok(buf)
    }

    fn read_cell_payload<'a>(
        &mut self,
        page: &'a [u8],
        pos: usize,
        payload_len_u64: u64,
        max_local: usize,
        min_local: usize,
    ) -> Result<Cow<'a, [u8]>> {
        let payload_len = usize::try_from(payload_len_u64)
            .map_err(|_| Error::Corruption("SQLite cell payload length overflow".into()))?;
        if payload_len > self.max_payload_bytes {
            return Err(Error::Corruption(
                "SQLite cell payload length exceeds database size".into(),
            ));
        }
        let u = self.usable_size;
        if pos > page.len() {
            return Err(Error::Corruption("SQLite cell offset exceeds page".into()));
        }
        if payload_len <= max_local {
            let end = pos
                .checked_add(payload_len)
                .ok_or_else(|| Error::Corruption("SQLite cell length overflow".into()))?;
            if end > page.len() {
                return Err(Error::Corruption("SQLite cell exceeds page".into()));
            }
            Ok(Cow::Borrowed(&page[pos..end]))
        } else {
            let k = min_local + ((payload_len.saturating_sub(min_local)) % (u - 4));
            let local_len = if k <= max_local { k } else { min_local };
            let ptr_end = pos
                .checked_add(local_len)
                .and_then(|x| x.checked_add(4))
                .ok_or_else(|| Error::Corruption("SQLite overflow cell offset overflow".into()))?;
            if ptr_end > page.len() {
                return Err(Error::Corruption("SQLite overflow cell exceeds page".into()));
            }
            let mut buf = Vec::with_capacity(payload_len.min(1024 * 1024));
            buf.extend_from_slice(&page[pos..pos + local_len]);
            let mut ov_pg = u32::from_be_bytes(
                page[pos + local_len..pos + local_len + 4]
                    .try_into()
                    .unwrap(),
            );
            let mut visited_ov = HashSet::new();
            while buf.len() < payload_len && ov_pg != 0 {
                if !visited_ov.insert(ov_pg) {
                    return Err(Error::Corruption(
                        "SQLite overflow chain loop detected".into(),
                    ));
                }
                let ov_page = self.read_page(ov_pg)?;
                let next_pg = u32::from_be_bytes(ov_page[0..4].try_into().unwrap());
                let take = (payload_len - buf.len()).min(u - 4);
                buf.extend_from_slice(&ov_page[4..4 + take]);
                ov_pg = next_pg;
            }
            if buf.len() < payload_len {
                return Err(Error::Corruption(
                    "Truncated SQLite overflow payload chain".into(),
                ));
            }
            Ok(Cow::Owned(buf))
        }
    }

    fn read_table_btree(&mut self, root_page: u32) -> Result<Vec<(i64, Vec<Value>)>> {
        let mut rows = Vec::new();
        self.stream_table_btree(root_page, |rowid, vals| {
            rows.push((rowid, vals));
            Ok(())
        })?;
        Ok(rows)
    }

    fn stream_table_btree<F>(&mut self, root_page: u32, mut cb: F) -> Result<()>
    where
        F: FnMut(i64, Vec<Value>) -> Result<()>,
    {
        let mut visited = HashSet::new();
        self.walk_table_page_stream(root_page, 0, &mut visited, &mut cb)
    }

    /// Streams all records from a SQLite index B-tree (used for `WITHOUT ROWID` tables),
    /// performing an in-order traversal over interior (`0x02`) and leaf (`0x0A`) pages.
    fn stream_index_btree<F>(&mut self, root_page: u32, mut cb: F) -> Result<()>
    where
        F: FnMut(Vec<Value>) -> Result<()>,
    {
        let mut visited = HashSet::new();
        self.walk_index_page_stream(root_page, 0, &mut visited, &mut cb)
    }

    /// Streams the rows of `tbl` in table column order, before type conversion. Fills columns that
    /// a short record lacks with their defaults, and NULL rowid aliases with the rowid. The callback
    /// also gets the number of fields that the record stored.
    fn stream_table_rows<F>(&mut self, tbl: &ParsedSqliteTable, mut cb: F) -> Result<()>
    where
        F: FnMut(Vec<Value>, usize) -> Result<()>,
    {
        let num_cols = tbl.columns.len();
        let col_defaults: Vec<Value> = tbl
            .columns
            .iter()
            .map(|c| c.default_value.clone().unwrap_or(Value::Null))
            .collect();
        if tbl.without_rowid {
            let rec_to_tbl = tbl.record_column_order();
            self.stream_index_btree(tbl.root_page, |rec_vals| {
                let stored = rec_vals.len();
                let mut vals = col_defaults.clone();
                for (v, &tbl_i) in rec_vals.into_iter().zip(&rec_to_tbl) {
                    vals[tbl_i] = v;
                }
                cb(vals, stored)
            })
        } else {
            self.stream_table_btree(tbl.root_page, |rowid, mut vals| {
                let stored = vals.len();
                vals.truncate(num_cols);
                vals.extend_from_slice(&col_defaults[vals.len()..]);
                if let Some(pk_i) = tbl.rowid_alias_col {
                    if vals[pk_i].is_null() {
                        vals[pk_i] = Value::Integer(rowid);
                    }
                }
                cb(vals, stored)
            })
        }
    }

    fn walk_index_page_stream<F>(
        &mut self,
        pgno: u32,
        depth: usize,
        visited: &mut HashSet<u32>,
        cb: &mut F,
    ) -> Result<()>
    where
        F: FnMut(Vec<Value>) -> Result<()>,
    {
        if depth > MAX_SQLITE_BTREE_DEPTH {
            return Err(Error::Corruption(
                "SQLite index B-tree exceeds maximum depth".into(),
            ));
        }
        if !visited.insert(pgno) {
            return Err(Error::Corruption(format!(
                "Cycle detected in SQLite index B-tree at page {}",
                pgno
            )));
        }
        let page = self.read_page(pgno)?;
        let hdr_off = if pgno == 1 { 100usize } else { 0usize };
        if hdr_off + 8 > page.len() {
            return Err(Error::Corruption("Truncated SQLite B-tree page".into()));
        }
        let page_type = page[hdr_off];
        let cell_count = u16::from_be_bytes([page[hdr_off + 3], page[hdr_off + 4]]) as usize;
        let u = self.usable_size;
        let max_local = ((u - 12) * 64 / 255) - 23;
        let min_local = ((u - 12) * 32 / 255) - 23;

        match page_type {
            0x02 => {
                // Interior index B-tree page: each cell holds a left_child pointer AND a full key/row record.
                if hdr_off + 12 > page.len() {
                    return Err(Error::Corruption(
                        "Truncated interior index B-tree header".into(),
                    ));
                }
                let right_most =
                    u32::from_be_bytes(page[hdr_off + 8..hdr_off + 12].try_into().unwrap());
                let ptr_start = hdr_off + 12;
                for i in 0..cell_count {
                    let p_off = ptr_start + i * 2;
                    if p_off + 2 > page.len() {
                        return Err(Error::Corruption(
                            "Invalid SQLite index cell pointer array".into(),
                        ));
                    }
                    let mut pos = u16::from_be_bytes([page[p_off], page[p_off + 1]]) as usize;
                    if pos + 4 > page.len() {
                        return Err(Error::Corruption(
                            "Invalid SQLite interior index cell offset".into(),
                        ));
                    }
                    let left_child = u32::from_be_bytes(page[pos..pos + 4].try_into().unwrap());
                    pos += 4;
                    let (payload_len_u64, n1) = read_sqlite_varint(&page, pos)?;
                    pos += n1;
                    let payload = self.read_cell_payload(
                        &page,
                        pos,
                        payload_len_u64,
                        max_local,
                        min_local,
                    )?;
                    let values = decode_sqlite_record(&payload, self.text_encoding, self.strict_text)?;
                    self.walk_index_page_stream(left_child, depth + 1, visited, cb)?;
                    cb(values)?;
                }
                self.walk_index_page_stream(right_most, depth + 1, visited, cb)?;
            }
            0x0A => {
                // Leaf index B-tree page: each cell holds varint(payload_len) + payload (no rowid varint).
                let ptr_start = hdr_off + 8;
                for i in 0..cell_count {
                    let p_off = ptr_start + i * 2;
                    if p_off + 2 > page.len() {
                        return Err(Error::Corruption(
                            "Invalid SQLite leaf index cell pointer array".into(),
                        ));
                    }
                    let mut pos = u16::from_be_bytes([page[p_off], page[p_off + 1]]) as usize;
                    let (payload_len_u64, n1) = read_sqlite_varint(&page, pos)?;
                    pos += n1;
                    let payload = self.read_cell_payload(
                        &page,
                        pos,
                        payload_len_u64,
                        max_local,
                        min_local,
                    )?;
                    let values = decode_sqlite_record(&payload, self.text_encoding, self.strict_text)?;
                    cb(values)?;
                }
            }
            other => {
                return Err(Error::Corruption(format!(
                    "Expected SQLite index B-tree page (0x02/0x0a) for WITHOUT ROWID table, got 0x{:02x}",
                    other
                )));
            }
        }
        Ok(())
    }

    fn walk_table_page_stream<F>(
        &mut self,
        pgno: u32,
        depth: usize,
        visited: &mut HashSet<u32>,
        cb: &mut F,
    ) -> Result<()>
    where
        F: FnMut(i64, Vec<Value>) -> Result<()>,
    {
        if depth > MAX_SQLITE_BTREE_DEPTH {
            return Err(Error::Corruption(
                "SQLite table B-tree exceeds maximum depth".into(),
            ));
        }
        if !visited.insert(pgno) {
            return Err(Error::Corruption(format!(
                "Cycle detected in SQLite B-tree at page {}",
                pgno
            )));
        }
        let page = self.read_page(pgno)?;
        let hdr_off = if pgno == 1 { 100usize } else { 0usize };
        if hdr_off + 8 > page.len() {
            return Err(Error::Corruption("Truncated SQLite B-tree page".into()));
        }
        let page_type = page[hdr_off];
        let cell_count = u16::from_be_bytes([page[hdr_off + 3], page[hdr_off + 4]]) as usize;

        match page_type {
            0x05 => {
                // Interior table B-tree page
                if hdr_off + 12 > page.len() {
                    return Err(Error::Corruption("Truncated interior B-tree header".into()));
                }
                let right_most = u32::from_be_bytes(
                    page[hdr_off + 8..hdr_off + 12].try_into().unwrap(),
                );
                let ptr_start = hdr_off + 12;
                let max_cells = (page.len().saturating_sub(ptr_start)) / 2;
                if cell_count > max_cells {
                    return Err(Error::Corruption(
                        "Invalid SQLite interior cell pointer array".into(),
                    ));
                }
                let mut child_pages = Vec::with_capacity(cell_count + 1);
                for i in 0..cell_count {
                    let p_off = ptr_start + i * 2;
                    if p_off + 2 > page.len() {
                        return Err(Error::Corruption(
                            "Invalid SQLite interior cell pointer array".into(),
                        ));
                    }
                    let cell_off = u16::from_be_bytes([page[p_off], page[p_off + 1]]) as usize;
                    if cell_off + 4 > page.len() {
                        return Err(Error::Corruption("Invalid SQLite interior cell offset".into()));
                    }
                    let left_child = u32::from_be_bytes(
                        page[cell_off..cell_off + 4].try_into().unwrap(),
                    );
                    child_pages.push(left_child);
                }
                child_pages.push(right_most);
                for child in child_pages {
                    self.walk_table_page_stream(child, depth + 1, visited, cb)?;
                }
            }
            0x0D => {
                // Leaf table B-tree page
                let ptr_start = hdr_off + 8;
                let u = self.usable_size;
                let max_local = u - 35;
                let min_local = ((u - 12) * 32 / 255) - 23;

                for i in 0..cell_count {
                    let p_off = ptr_start + i * 2;
                    if p_off + 2 > page.len() {
                        return Err(Error::Corruption("Invalid SQLite cell pointer array".into()));
                    }
                    let mut pos = u16::from_be_bytes([page[p_off], page[p_off + 1]]) as usize;
                    let (payload_len_u64, n1) = read_sqlite_varint(&page, pos)?;
                    pos += n1;
                    let (rowid_u64, n2) = read_sqlite_varint(&page, pos)?;
                    pos += n2;
                    let rowid = rowid_u64 as i64;
                    let payload =
                        self.read_cell_payload(&page, pos, payload_len_u64, max_local, min_local)?;
                    let values = decode_sqlite_record(&payload, self.text_encoding, self.strict_text)?;
                    cb(rowid, values)?;
                }
            }
            0x02 | 0x0A => {
                // Skipping the page would drop its rows without an error.
                return Err(Error::Corruption(
                    "Expected SQLite table B-tree page, got an index page".into(),
                ));
            }
            other => {
                return Err(Error::InvalidData(format!(
                    "Unsupported SQLite B-tree page type 0x{:02x}",
                    other
                )));
            }
        }
        Ok(())
    }
}

fn read_sqlite_varint(buf: &[u8], start: usize) -> Result<(u64, usize)> {
    let mut val: u64 = 0;
    for i in 0..9 {
        let idx = start + i;
        if idx >= buf.len() {
            return Err(Error::Corruption("Truncated SQLite varint".into()));
        }
        let b = buf[idx];
        if i == 8 {
            val = (val << 8) | (b as u64);
            return Ok((val, 9));
        }
        val = (val << 7) | ((b & 0x7F) as u64);
        if (b & 0x80) == 0 {
            return Ok((val, i + 1));
        }
    }
    unreachable!()
}

fn decode_sqlite_record(payload: &[u8], text_encoding: u32, strict_text: bool) -> Result<Vec<Value>> {
    if payload.is_empty() {
        return Ok(Vec::new());
    }
    let (hdr_len_u64, mut hpos) = read_sqlite_varint(payload, 0)?;
    let hdr_len = usize::try_from(hdr_len_u64)
        .map_err(|_| Error::Corruption("SQLite record header length overflow".into()))?;
    if hdr_len < hpos || hdr_len > payload.len() {
        return Err(Error::Corruption("SQLite record header exceeds payload".into()));
    }
    let mut serial_types = Vec::new();
    while hpos < hdr_len {
        let (st, n) = read_sqlite_varint(payload, hpos)?;
        hpos += n;
        serial_types.push(st);
    }
    if hpos != hdr_len {
        return Err(Error::Corruption(
            "SQLite record header serial type extends past header".into(),
        ));
    }

    let mut dpos = hdr_len;
    let mut vals = Vec::with_capacity(serial_types.len());
    for st in serial_types {
        match st {
            0 => vals.push(Value::Null),
            1 => {
                ensure_len(payload, dpos, 1)?;
                vals.push(Value::Integer(payload[dpos] as i8 as i64));
                dpos += 1;
            }
            2 => {
                ensure_len(payload, dpos, 2)?;
                let v = i16::from_be_bytes([payload[dpos], payload[dpos + 1]]) as i64;
                vals.push(Value::Integer(v));
                dpos += 2;
            }
            3 => {
                ensure_len(payload, dpos, 3)?;
                let sign = if (payload[dpos] & 0x80) != 0 { 0xFF } else { 0x00 };
                let v = i32::from_be_bytes([sign, payload[dpos], payload[dpos + 1], payload[dpos + 2]])
                    as i64;
                vals.push(Value::Integer(v));
                dpos += 3;
            }
            4 => {
                ensure_len(payload, dpos, 4)?;
                let v = i32::from_be_bytes(payload[dpos..dpos + 4].try_into().unwrap()) as i64;
                vals.push(Value::Integer(v));
                dpos += 4;
            }
            5 => {
                ensure_len(payload, dpos, 6)?;
                let sign = if (payload[dpos] & 0x80) != 0 { 0xFF } else { 0x00 };
                let v = i64::from_be_bytes([
                    sign,
                    sign,
                    payload[dpos],
                    payload[dpos + 1],
                    payload[dpos + 2],
                    payload[dpos + 3],
                    payload[dpos + 4],
                    payload[dpos + 5],
                ]);
                vals.push(Value::Integer(v));
                dpos += 6;
            }
            6 => {
                ensure_len(payload, dpos, 8)?;
                let v = i64::from_be_bytes(payload[dpos..dpos + 8].try_into().unwrap());
                vals.push(Value::Integer(v));
                dpos += 8;
            }
            7 => {
                ensure_len(payload, dpos, 8)?;
                let v = f64::from_bits(u64::from_be_bytes(
                    payload[dpos..dpos + 8].try_into().unwrap(),
                ));
                vals.push(Value::Real(v));
                dpos += 8;
            }
            8 => vals.push(Value::Integer(0)),
            9 => vals.push(Value::Integer(1)),
            10 | 11 => vals.push(Value::Null),
            n if n >= 12 && n % 2 == 0 => {
                let len = usize::try_from((n - 12) / 2)
                    .map_err(|_| Error::Corruption("SQLite blob length overflow".into()))?;
                ensure_len(payload, dpos, len)?;
                vals.push(Value::Blob(payload[dpos..dpos + len].to_vec()));
                dpos += len;
            }
            n if n >= 13 && n % 2 == 1 => {
                let len = usize::try_from((n - 13) / 2)
                    .map_err(|_| Error::Corruption("SQLite text length overflow".into()))?;
                ensure_len(payload, dpos, len)?;
                let bytes = &payload[dpos..dpos + len];
                if strict_text && !is_valid_sqlite_text(bytes, text_encoding) {
                    vals.push(Value::Blob(bytes.to_vec()));
                } else {
                    vals.push(Value::Text(decode_sqlite_text(bytes, text_encoding)?));
                }
                dpos += len;
            }
            _ => unreachable!(),
        }
    }
    Ok(vals)
}

fn ensure_len(buf: &[u8], pos: usize, need: usize) -> Result<()> {
    if buf.len().saturating_sub(pos) < need {
        Err(Error::Corruption("Truncated SQLite record value".into()))
    } else {
        Ok(())
    }
}

fn is_valid_sqlite_text(bytes: &[u8], encoding: u32) -> bool {
    let from_bytes = match encoding {
        2 => u16::from_le_bytes,
        3 => u16::from_be_bytes,
        _ => return std::str::from_utf8(bytes).is_ok(),
    };
    let units = bytes.chunks_exact(2).map(|c| from_bytes([c[0], c[1]]));
    bytes.len() % 2 == 0 && char::decode_utf16(units).all(|c| c.is_ok())
}

fn decode_sqlite_text(bytes: &[u8], encoding: u32) -> Result<String> {
    match encoding {
        2 => {
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            Ok(String::from_utf16_lossy(&units))
        }
        3 => {
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            Ok(String::from_utf16_lossy(&units))
        }
        _ => Ok(String::from_utf8_lossy(bytes).into_owned()),
    }
}

// ============================================================================
// SQLite DDL Parser (normalizes SQLite syntax -> SquishDB TableSchema / Index)
// ============================================================================

struct ParsedSqliteTable {
    name: String,
    root_page: u32,
    columns: Vec<ColumnDef>,
    checks: Vec<CheckConstraint>,
    foreign_keys: Vec<ForeignKeyDef>,
    rowid_alias_col: Option<usize>,
    without_rowid: bool,
    /// Ordered PRIMARY KEY column names (used to remap WITHOUT ROWID records into table column order).
    pk_columns: Vec<String>,
    /// Columns whose DEFAULT the import drops or changes. Short records need that value.
    inexact_defaults: Vec<usize>,
}

impl ParsedSqliteTable {
    /// Table column index of each record field. A `WITHOUT ROWID` record stores the PRIMARY KEY
    /// columns in key order first, then the other columns in table order.
    fn record_column_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = Vec::with_capacity(self.columns.len());
        if self.without_rowid {
            for pkc in &self.pk_columns {
                let ci = self
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(pkc));
                order.extend(ci.filter(|ci| !order.contains(ci)));
            }
        }
        for ci in 0..self.columns.len() {
            if !order.contains(&ci) {
                order.push(ci);
            }
        }
        order
    }
}

struct ParsedSqliteIndex {
    name: String,
    table_name: String,
    columns: Vec<String>,
    desc: Vec<bool>,
    unique: bool,
}

fn normalize_sqlite_ident_quotes(sql: &str) -> String {
    // Strip comments first so comment text containing `[` or `` ` `` cannot affect quote matching,
    // then convert SQLite [bracketed] and `backtick` identifiers outside string literals into "double-quoted" ones.
    let clean = strip_sql_comments(sql);
    let bytes = clean.as_bytes();
    let mut out = String::with_capacity(clean.len());
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let ch = clean[i..].chars().next().unwrap();
        if in_single {
            out.push(ch);
            if ch == '\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    out.push('\'');
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += ch.len_utf8();
        } else if in_double {
            out.push(ch);
            if ch == '"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    out.push('"');
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += ch.len_utf8();
        } else if ch == '\'' {
            in_single = true;
            out.push(ch);
            i += 1;
        } else if ch == '"' {
            in_double = true;
            out.push(ch);
            i += 1;
        } else if ch == '[' {
            out.push('"');
            i += 1;
            while i < bytes.len() && bytes[i] != b']' {
                let c2 = clean[i..].chars().next().unwrap();
                if c2 == '"' {
                    out.push_str("\"\"");
                } else {
                    out.push(c2);
                }
                i += c2.len_utf8();
            }
            if i < bytes.len() && bytes[i] == b']' {
                i += 1;
            }
            out.push('"');
        } else if ch == '`' {
            out.push('"');
            i += 1;
            while i < bytes.len() {
                let c2 = clean[i..].chars().next().unwrap();
                if c2 == '`' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'`' {
                        out.push('`');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                } else if c2 == '"' {
                    out.push_str("\"\"");
                } else {
                    out.push(c2);
                }
                i += c2.len_utf8();
            }
            out.push('"');
        } else {
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Replaces single-quoted string literals and parenthesized expressions with spaces so
/// keyword scans on column constraints cannot match tokens inside `CHECK (...)` or `DEFAULT '...'`.
fn strip_parens_and_strings(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let ch = s[i..].chars().next().unwrap();
        if in_single {
            if ch == '\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            out.push(' ');
            i += ch.len_utf8();
        } else if in_double {
            if depth == 0 {
                out.push(ch);
            } else {
                out.push(' ');
            }
            if ch == '"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    if depth == 0 {
                        out.push('"');
                    }
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += ch.len_utf8();
        } else if ch == '\'' {
            in_single = true;
            out.push(' ');
            i += 1;
        } else if ch == '"' {
            in_double = true;
            if depth == 0 {
                out.push(ch);
            } else {
                out.push(' ');
            }
            i += 1;
        } else if ch == '(' {
            depth += 1;
            out.push(' ');
            i += 1;
        } else if ch == ')' {
            depth = (depth - 1).max(0);
            out.push(' ');
            i += 1;
        } else {
            if depth == 0 {
                out.push(ch);
            } else {
                out.push(' ');
            }
            i += ch.len_utf8();
        }
    }
    out
}

/// Collapses ASCII whitespace runs to single spaces and converts ASCII letters to uppercase.
fn collapse_ws_upper(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_ws = true;
    for ch in s.chars() {
        if ch.is_ascii_whitespace() {
            if !last_ws {
                out.push(' ');
                last_ws = true;
            }
        } else {
            out.push(ch.to_ascii_uppercase());
            last_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Returns true if `haystack_collapsed_upper` contains the space-separated word sequence `needle`
/// on word boundaries.
fn contains_kw_seq(haystack_collapsed_upper: &str, needle: &str) -> bool {
    let h_words: Vec<&str> = haystack_collapsed_upper.split_whitespace().collect();
    let n_words: Vec<&str> = needle.split_whitespace().collect();
    if n_words.is_empty() || h_words.len() < n_words.len() {
        return false;
    }
    h_words.windows(n_words.len()).any(|w| w == n_words.as_slice())
}

/// Returns true if `s` begins with the given whitespace-separated SQL keyword sequence.
fn starts_with_kw_seq(s: &str, kws: &[&str]) -> bool {
    let mut rest = s.trim_start();
    for (idx, kw) in kws.iter().enumerate() {
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(rest.len());
        if end == 0 || !rest[..end].eq_ignore_ascii_case(kw) {
            return false;
        }
        rest = &rest[end..];
        if idx + 1 < kws.len() {
            let trimmed = rest.trim_start();
            if trimmed.len() == rest.len() {
                return false;
            }
            rest = trimmed;
        }
    }
    true
}

/// Strips a leading `CONSTRAINT <ident>` prefix (handling multiline whitespace and quoted names).
fn strip_leading_constraint(s: &str) -> (Option<String>, &str) {
    let trimmed = s.trim_start();
    if !starts_with_kw_seq(trimmed, &["CONSTRAINT"]) {
        return (None, trimmed);
    }
    let after_kw = trimmed["CONSTRAINT".len()..].trim_start();
    let (cname, rest) = split_first_ident(after_kw);
    if cname.is_empty() {
        (None, trimmed)
    } else {
        (Some(cname), rest.trim_start())
    }
}

/// Finds a keyword in `s` outside single/double quotes and parentheses, returning its byte offset.
fn find_top_level_kw(s: &str, kw: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let kw_len = kw.len();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
        } else if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
        } else if b == b'\'' {
            in_single = true;
            i += 1;
        } else if b == b'"' {
            in_double = true;
            i += 1;
        } else if b == b'(' {
            depth += 1;
            i += 1;
        } else if b == b')' {
            depth = (depth - 1).max(0);
            i += 1;
        } else if depth == 0
            && i + kw_len <= bytes.len()
            && s.is_char_boundary(i)
            && s.is_char_boundary(i + kw_len)
            && s[i..i + kw_len].eq_ignore_ascii_case(kw)
        {
            let before_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let after_ok = i + kw_len == bytes.len()
                || !(bytes[i + kw_len].is_ascii_alphanumeric() || bytes[i + kw_len] == b'_');
            if before_ok && after_ok {
                return Some(i);
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    None
}

/// Parses a literal column `DEFAULT` value from a column constraint remainder.
fn parse_lenient_default_value(remainder: &str, col_type: ColumnType) -> Option<Value> {
    let def_pos = find_top_level_kw(remainder, "DEFAULT")?;
    let mut after = remainder[def_pos + "DEFAULT".len()..].trim_start();
    if after.starts_with('(') {
        let close = find_matching_paren(after, 0)?;
        after = after[1..close].trim();
    }
    if after.is_empty() {
        return None;
    }
    // Single-quoted string literal
    if after.starts_with('\'') {
        let bytes = after.as_bytes();
        let mut i = 1usize;
        let mut s = String::new();
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    s.push('\'');
                    i += 2;
                    continue;
                }
                return Some(coerce_sqlite_value(Value::Text(s), col_type));
            }
            let ch = after[i..].chars().next()?;
            s.push(ch);
            i += ch.len_utf8();
        }
        return None;
    }
    // Blob hex literal: X'...' or x'...'
    if (after.starts_with("X'") || after.starts_with("x'")) && after.len() >= 3 {
        let end = after[2..].find('\'')?;
        let hex = &after[2..2 + end];
        if hex.len() % 2 == 0 {
            let mut out = Vec::with_capacity(hex.len() / 2);
            let mut ok = true;
            for pair in hex.as_bytes().chunks_exact(2) {
                if let Ok(s) = std::str::from_utf8(pair) {
                    if let Ok(b) = u8::from_str_radix(s, 16) {
                        out.push(b);
                        continue;
                    }
                }
                ok = false;
                break;
            }
            if ok {
                return Some(coerce_sqlite_value(Value::Blob(out), col_type));
            }
        }
        return None;
    }
    // Signed or unsigned numeric literal, NULL, TRUE, FALSE
    let (tok, rest) = split_first_word(after);
    if tok.eq_ignore_ascii_case("NULL") {
        return Some(Value::Null);
    }
    if tok.eq_ignore_ascii_case("TRUE") {
        return Some(coerce_sqlite_value(Value::Integer(1), col_type));
    }
    if tok.eq_ignore_ascii_case("FALSE") {
        return Some(coerce_sqlite_value(Value::Integer(0), col_type));
    }
    let num_str: Cow<'_, str> = if tok == "-" || tok == "+" {
        let (n2, _) = split_first_word(rest);
        Cow::Owned(format!("{}{}", tok, n2))
    } else {
        Cow::Borrowed(tok)
    };
    if let Ok(i) = num_str.parse::<i64>() {
        return Some(coerce_sqlite_value(Value::Integer(i), col_type));
    }
    if let Ok(f) = num_str.parse::<f64>() {
        if f.is_finite() {
            return Some(coerce_sqlite_value(Value::Real(f), col_type));
        }
    }
    None
}

/// Maps SQLite type affinity rules (Section 3.1 of SQLite docs) to SquishDB ColumnType.
fn sqlite_type_affinity(type_name: &str) -> ColumnType {
    let up = type_name.to_ascii_uppercase();
    if up.contains("INT") || up.contains("BOOL") {
        ColumnType::Integer
    } else if up.contains("CHAR") || up.contains("CLOB") || up.contains("TEXT") || up.contains("STR")
    {
        ColumnType::Text
    } else if up.contains("BLOB") || up.contains("BIN") || up.contains("BYTE") {
        ColumnType::Blob
    } else if up.contains("REAL")
        || up.contains("FLOA")
        || up.contains("DOUB")
        || up.contains("NUM")
        || up.contains("DEC")
    {
        ColumnType::Real
    } else {
        // SQLite untyped or date/time columns store text cleanly
        ColumnType::Text
    }
}

fn split_top_level_commas(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = s[i..].chars().next().unwrap();
        if in_single {
            cur.push(ch);
            if ch == '\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    cur.push('\'');
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            cur.push(ch);
            if ch == '"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    cur.push('"');
                    i += 2;
                    continue;
                }
                in_double = false;
            }
        } else {
            match ch {
                '\'' => {
                    in_single = true;
                    cur.push(ch);
                }
                '"' => {
                    in_double = true;
                    cur.push(ch);
                }
                '(' => {
                    depth += 1;
                    cur.push(ch);
                }
                ')' => {
                    depth -= 1;
                    cur.push(ch);
                }
                ',' if depth == 0 => {
                    parts.push(cur.trim().to_string());
                    cur.clear();
                }
                _ => cur.push(ch),
            }
        }
        i += ch.len_utf8();
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        parts.push(tail.to_string());
    }
    parts
}

fn unquote_ident(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 {
        let first = t.as_bytes()[0];
        let last = t.as_bytes()[t.len() - 1];
        if (first == b'"' && last == b'"')
            || (first == b'`' && last == b'`')
            || (first == b'\'' && last == b'\'')
        {
            let inner = &t[1..t.len() - 1];
            let q = first as char;
            return inner.replace(&format!("{}{}", q, q), &q.to_string());
        }
    }
    t.to_string()
}

fn find_matching_paren(s: &str, open_idx: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = open_idx;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Returns the exact SQLite rowid-alias column name (if any) for a CREATE TABLE DDL.
/// Per SQLite rules, only a single-column PRIMARY KEY whose declared type is exact `INTEGER`
/// (case-insensitive, no length modifier, and not `DESC`) aliases the rowid.
fn find_sqlite_rowid_alias_col(sql: &str) -> Option<String> {
    let clean = strip_sql_comments(sql);
    let (open, close) = find_create_table_body_parens(&clean)?;
    let body = &clean[open + 1..close];
    let items = split_top_level_commas(body);

    let mut exact_integer_cols: Vec<String> = Vec::new();
    let mut alias_candidate: Option<String> = None;

    for item in items {
        let (_, rest) = strip_leading_constraint(&item);

        if starts_with_kw_seq(rest, &["PRIMARY", "KEY"]) {
            if let Some(p0) = rest.find('(') {
                if let Some(p1) = find_matching_paren(rest, p0) {
                    let pk_items = split_top_level_commas(&rest[p0 + 1..p1]);
                    if pk_items.len() == 1 {
                        let (col, col_rem) = split_first_ident(&pk_items[0]);
                        let rem_up = collapse_ws_upper(col_rem);
                        let has_desc = contains_kw_seq(&rem_up, "DESC");
                        if !has_desc
                            && exact_integer_cols
                                .iter()
                                .any(|c| c.eq_ignore_ascii_case(&col))
                        {
                            alias_candidate = Some(col);
                        }
                    }
                }
            }
            continue;
        }
        if starts_with_kw_seq(rest, &["UNIQUE"])
            || starts_with_kw_seq(rest, &["CHECK"])
            || starts_with_kw_seq(rest, &["FOREIGN", "KEY"])
        {
            continue;
        }

        let (col_name, after_name) = split_first_ident(rest);
        if col_name.is_empty() {
            continue;
        }
        let mut remainder = after_name.trim();
        let mut type_tokens = String::new();
        let mut had_type_parens = false;
        while !remainder.is_empty() {
            let (tok, next_rem) = split_first_word(remainder);
            let tok_up = tok.to_ascii_uppercase();
            if matches!(
                tok_up.as_str(),
                "PRIMARY"
                    | "NOT"
                    | "NULL"
                    | "UNIQUE"
                    | "DEFAULT"
                    | "CHECK"
                    | "REFERENCES"
                    | "CONSTRAINT"
                    | "COLLATE"
                    | "GENERATED"
                    | "AS"
            ) {
                break;
            }
            if !type_tokens.is_empty() {
                type_tokens.push(' ');
            }
            type_tokens.push_str(tok);
            remainder = next_rem.trim();
            if remainder.starts_with('(') {
                had_type_parens = true;
                if let Some(p1) = find_matching_paren(remainder, 0) {
                    remainder = remainder[p1 + 1..].trim();
                }
            }
        }

        let is_exact_integer = !had_type_parens && type_tokens.eq_ignore_ascii_case("INTEGER");
        if is_exact_integer {
            exact_integer_cols.push(col_name.clone());
        }

        let flags_up = collapse_ws_upper(&strip_parens_and_strings(remainder));
        if let Some(pk_pos) = flags_up.find("PRIMARY KEY") {
            let after_pk = flags_up[pk_pos + "PRIMARY KEY".len()..].trim();
            let first_after = after_pk.split_whitespace().next().unwrap_or("");
            let is_desc = first_after == "DESC";
            if is_exact_integer && !is_desc {
                alias_candidate = Some(col_name);
            }
        }
    }

    alias_candidate
}

/// Ensures only a genuine SQLite `INTEGER PRIMARY KEY` rowid alias keeps `primary_key = true`
/// on an integer column; non-alias integer PKs (such as `INT PRIMARY KEY` or `INTEGER PRIMARY KEY DESC`)
/// are stored as `unique = true` so SquishDB does not alias them to internal rowid or replace NULLs.
fn reconcile_sqlite_rowid_alias(
    columns: &mut [ColumnDef],
    alias_name: Option<&str>,
) -> Option<usize> {
    let rowid_alias_col = alias_name.and_then(|an| {
        columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(an) && c.col_type == ColumnType::Integer)
    });
    for (i, c) in columns.iter_mut().enumerate() {
        if c.col_type == ColumnType::Integer && c.primary_key && Some(i) != rowid_alias_col {
            c.primary_key = false;
            c.unique = true;
        }
    }
    if let Some(i) = rowid_alias_col {
        columns[i].primary_key = true;
    }
    rowid_alias_col
}

/// Strips `-- ...` line comments and `/* ... */` block comments outside quoted literals/identifiers.
fn strip_sql_comments(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut in_bracket = false;
    while i < bytes.len() {
        let ch = sql[i..].chars().next().unwrap();
        if in_single {
            out.push(ch);
            if ch == '\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    out.push('\'');
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += ch.len_utf8();
        } else if in_double {
            out.push(ch);
            if ch == '"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    out.push('"');
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += ch.len_utf8();
        } else if in_backtick {
            out.push(ch);
            if ch == '`' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'`' {
                    out.push('`');
                    i += 2;
                    continue;
                }
                in_backtick = false;
            }
            i += ch.len_utf8();
        } else if in_bracket {
            out.push(ch);
            if ch == ']' {
                in_bracket = false;
            }
            i += ch.len_utf8();
        } else if ch == '-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
        } else if ch == '/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                i = bytes.len();
            }
            out.push(' ');
        } else {
            if ch == '\'' {
                in_single = true;
            } else if ch == '"' {
                in_double = true;
            } else if ch == '`' {
                in_backtick = true;
            } else if ch == '[' {
                in_bracket = true;
            }
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Finds the top-level column-list `(...)` span in a comment-stripped CREATE TABLE/INDEX statement,
/// ignoring any parentheses inside quoted table names or string literals.
fn find_create_table_body_parens(sql: &str) -> Option<(usize, usize)> {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'(' => {
                    let close = find_matching_paren(sql, i)?;
                    return Some((i, close));
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Detects whether a normalized SQLite CREATE TABLE statement ends with `WITHOUT ROWID`.
fn is_sqlite_without_rowid(sql: &str) -> bool {
    let clean = strip_sql_comments(sql);
    let Some((_, close)) = find_create_table_body_parens(&clean) else {
        return false;
    };
    let tail = &clean[close + 1..];
    let words: Vec<String> = tail
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_uppercase())
        .collect();
    words
        .windows(2)
        .any(|w| w[0] == "WITHOUT" && w[1] == "ROWID")
}

/// Extracts ordered, deduplicated PRIMARY KEY column names from a normalized SQLite CREATE TABLE DDL.
fn extract_sqlite_pk_columns(sql: &str) -> Vec<String> {
    let clean = strip_sql_comments(sql);
    let Some((open, close)) = find_create_table_body_parens(&clean) else {
        return Vec::new();
    };
    let body = &clean[open + 1..close];
    let mut pk_cols: Vec<String> = Vec::new();
    let mut push_unique = |name: String| {
        if !pk_cols.iter().any(|c| c.eq_ignore_ascii_case(&name)) {
            pk_cols.push(name);
        }
    };

    for item in split_top_level_commas(body) {
        let (_, rest) = strip_leading_constraint(&item);

        if starts_with_kw_seq(rest, &["PRIMARY", "KEY"]) {
            if let Some(p0) = rest.find('(') {
                if let Some(p1) = find_matching_paren(rest, p0) {
                    for part in split_top_level_commas(&rest[p0 + 1..p1]) {
                        let (cname, _) = split_first_ident(&part);
                        if !cname.is_empty() {
                            push_unique(cname);
                        }
                    }
                }
            }
            continue;
        }
        if starts_with_kw_seq(rest, &["UNIQUE"])
            || starts_with_kw_seq(rest, &["CHECK"])
            || starts_with_kw_seq(rest, &["FOREIGN", "KEY"])
        {
            continue;
        }
        let (col_name, after_name) = split_first_ident(rest);
        let flags_up = collapse_ws_upper(&strip_parens_and_strings(after_name));
        if !col_name.is_empty() && contains_kw_seq(&flags_up, "PRIMARY KEY") {
            push_unique(col_name);
        }
    }
    pk_cols
}

fn parse_sqlite_create_table(table_name: &str, root_page: u32, raw_sql: &str) -> Result<ParsedSqliteTable> {
    let sql = normalize_sqlite_ident_quotes(raw_sql);
    let without_rowid = is_sqlite_without_rowid(&sql);
    let pk_columns = extract_sqlite_pk_columns(&sql);
    let alias_name = if without_rowid {
        None
    } else {
        find_sqlite_rowid_alias_col(&sql)
    };

    // Try SquishDB's own SQL parser first for 100% fidelity on standard DDL (non-WITHOUT-ROWID).
    if !without_rowid {
        if let Ok(stmts) = crate::sql::parse_sql(&sql) {
            if let Some(crate::sql::Statement::CreateTable {
                mut columns,
                check_constraints,
                foreign_keys,
                ..
            }) = stmts.into_iter().next()
            {
                let rowid_alias_col =
                    reconcile_sqlite_rowid_alias(&mut columns, alias_name.as_deref());
                return Ok(ParsedSqliteTable {
                    name: table_name.to_string(),
                    root_page,
                    columns,
                    checks: check_constraints,
                    foreign_keys,
                    rowid_alias_col,
                    without_rowid: false,
                    pk_columns,
                    inexact_defaults: Vec::new(),
                });
            }
        }
    }

    // Fallback lenient SQLite DDL parser (handles COLLATE, ON CONFLICT, untyped cols, etc.)
    let clean_sql = strip_sql_comments(&sql);
    let (open, close) = find_create_table_body_parens(&clean_sql)
        .ok_or_else(|| Error::Sql(format!("Cannot parse SQLite DDL for '{}': {}", table_name, raw_sql)))?;
    let body = &clean_sql[open + 1..close];
    let items = split_top_level_commas(body);

    let mut columns: Vec<ColumnDef> = Vec::new();
    let mut checks: Vec<CheckConstraint> = Vec::new();
    let mut foreign_keys: Vec<ForeignKeyDef> = Vec::new();

    for item in items {
        let (cname, rest) = strip_leading_constraint(&item);

        if starts_with_kw_seq(rest, &["PRIMARY", "KEY"]) {
            if let Some(p0) = rest.find('(') {
                if let Some(p1) = find_matching_paren(rest, p0) {
                    let pk_cols: Vec<String> = split_top_level_commas(&rest[p0 + 1..p1])
                        .into_iter()
                        .map(|c| split_first_ident(&c).0)
                        .filter(|c| !c.is_empty())
                        .collect();
                    if pk_cols.len() == 1 {
                        if let Some(col) = columns
                            .iter_mut()
                            .find(|c| c.name.eq_ignore_ascii_case(&pk_cols[0]))
                        {
                            col.primary_key = true;
                        }
                    }
                }
            }
            continue;
        }
        if starts_with_kw_seq(rest, &["UNIQUE"]) {
            if let Some(p0) = rest.find('(') {
                if let Some(p1) = find_matching_paren(rest, p0) {
                    let ucols: Vec<String> = split_top_level_commas(&rest[p0 + 1..p1])
                        .into_iter()
                        .map(|c| split_first_ident(&c).0)
                        .filter(|c| !c.is_empty())
                        .collect();
                    if ucols.len() == 1 {
                        if let Some(col) = columns
                            .iter_mut()
                            .find(|c| c.name.eq_ignore_ascii_case(&ucols[0]))
                        {
                            col.unique = true;
                        }
                    }
                }
            }
            continue;
        }
        if starts_with_kw_seq(rest, &["CHECK"]) {
            if let Some(p0) = rest.find('(') {
                if let Some(p1) = find_matching_paren(rest, p0) {
                    let expr_sql = rest[p0 + 1..p1].trim().to_string();
                    if crate::sql::parse_expr_str(&expr_sql).is_ok() {
                        checks.push(CheckConstraint {
                            name: cname,
                            expr_sql,
                        });
                    }
                }
            }
            continue;
        }
        if starts_with_kw_seq(rest, &["FOREIGN", "KEY"]) {
            if let Some(fk) = parse_lenient_fk(cname, rest) {
                foreign_keys.push(fk);
            }
            continue;
        }

        // Column definition: <name> [type [(len)]] [constraints...]
        let (col_name, after_name) = split_first_ident(rest);
        if col_name.is_empty() {
            continue;
        }
        let mut remainder = after_name.trim();
        let mut type_tokens = String::new();
        while !remainder.is_empty() {
            let (tok, next_rem) = split_first_word(remainder);
            let tok_up = tok.to_ascii_uppercase();
            if matches!(
                tok_up.as_str(),
                "PRIMARY"
                    | "NOT"
                    | "NULL"
                    | "UNIQUE"
                    | "DEFAULT"
                    | "CHECK"
                    | "REFERENCES"
                    | "CONSTRAINT"
                    | "COLLATE"
                    | "GENERATED"
                    | "AS"
            ) {
                break;
            }
            if !type_tokens.is_empty() {
                type_tokens.push(' ');
            }
            type_tokens.push_str(tok);
            remainder = next_rem.trim();
            if remainder.starts_with('(') {
                if let Some(p1) = find_matching_paren(remainder, 0) {
                    remainder = remainder[p1 + 1..].trim();
                }
            }
        }

        let col_type = sqlite_type_affinity(&type_tokens);
        let flags_up = collapse_ws_upper(&strip_parens_and_strings(remainder));
        // SQLite VIRTUAL generated columns are not stored in B-tree records; skip them so
        // remaining physical column positions stay aligned with record slots.
        let is_generated = contains_kw_seq(&flags_up, "GENERATED ALWAYS AS")
            || contains_kw_seq(&flags_up, "AS");
        if is_generated && !contains_kw_seq(&flags_up, "STORED") {
            continue;
        }

        let primary_key = contains_kw_seq(&flags_up, "PRIMARY KEY");
        let not_null = contains_kw_seq(&flags_up, "NOT NULL");
        let unique = contains_kw_seq(&flags_up, "UNIQUE");
        let default_value = parse_lenient_default_value(remainder, col_type);

        // Extract column-level CHECK (...) if present (outside strings/parens)
        if let Some(chk_pos) = find_top_level_kw(remainder, "CHECK") {
            let sub = &remainder[chk_pos..];
            if let Some(p0) = sub.find('(') {
                if let Some(p1) = find_matching_paren(sub, p0) {
                    let expr_sql = sub[p0 + 1..p1].trim().to_string();
                    if crate::sql::parse_expr_str(&expr_sql).is_ok() {
                        checks.push(CheckConstraint {
                            name: None,
                            expr_sql,
                        });
                    }
                }
            }
        }

        // Extract column-level REFERENCES tbl(col) if present (outside strings/parens)
        if let Some(ref_pos) = find_top_level_kw(remainder, "REFERENCES") {
            let sub = &remainder[ref_pos..];
            if let Some(fk) = parse_lenient_col_fk(&col_name, sub) {
                foreign_keys.push(fk);
            }
        }

        columns.push(ColumnDef {
            name: col_name,
            col_type,
            primary_key,
            not_null,
            unique,
            default_value,
        });
    }

    if columns.is_empty() {
        return Err(Error::Schema(format!(
            "No columns parsed from SQLite table '{}'",
            table_name
        )));
    }

    if without_rowid {
        // Every PRIMARY KEY column in a WITHOUT ROWID table is implicitly NOT NULL in SQLite.
        for pkc in &pk_columns {
            if let Some(c) = columns.iter_mut().find(|c| c.name.eq_ignore_ascii_case(pkc)) {
                c.not_null = true;
            }
        }
    }
    if pk_columns.len() > 1 {
        // Composite PK uniqueness is preserved via a generated UNIQUE B-tree index.
        for c in &mut columns {
            c.primary_key = false;
        }
    }

    let rowid_alias_col = reconcile_sqlite_rowid_alias(&mut columns, alias_name.as_deref());

    Ok(ParsedSqliteTable {
        name: table_name.to_string(),
        root_page,
        columns,
        checks,
        foreign_keys,
        rowid_alias_col,
        without_rowid,
        pk_columns,
        inexact_defaults: Vec::new(),
    })
}

fn split_first_ident(s: &str) -> (String, &str) {
    let t = s.trim();
    if t.starts_with('"') || t.starts_with('`') {
        let q = t.as_bytes()[0];
        let bytes = t.as_bytes();
        let mut i = 1;
        while i < bytes.len() {
            if bytes[i] == q {
                if i + 1 < bytes.len() && bytes[i + 1] == q {
                    i += 2;
                    continue;
                }
                return (unquote_ident(&t[..=i]), &t[i + 1..]);
            }
            i += 1;
        }
        return (unquote_ident(t), "");
    }
    let end = t
        .find(|c: char| c.is_ascii_whitespace() || c == '(' || c == ',')
        .unwrap_or(t.len());
    (t[..end].to_string(), &t[end..])
}

fn split_first_word(s: &str) -> (&str, &str) {
    let t = s.trim();
    let end = t
        .find(|c: char| c.is_ascii_whitespace() || c == '(')
        .unwrap_or(t.len());
    (&t[..end], &t[end..])
}

fn parse_fk_actions(tail: &str) -> (FkAction, FkAction) {
    let up = collapse_ws_upper(tail);
    let parse_one = |kw: &str| -> FkAction {
        if let Some(idx) = up.find(kw) {
            let after = up[idx + kw.len()..].trim();
            if after.starts_with("CASCADE") {
                FkAction::Cascade
            } else if after.starts_with("SET NULL") {
                FkAction::SetNull
            } else if after.starts_with("SET DEFAULT") {
                FkAction::SetDefault
            } else if after.starts_with("RESTRICT") {
                FkAction::Restrict
            } else {
                FkAction::NoAction
            }
        } else {
            FkAction::NoAction
        }
    };
    (parse_one("ON DELETE"), parse_one("ON UPDATE"))
}

fn parse_lenient_fk(name: Option<String>, rest: &str) -> Option<ForeignKeyDef> {
    let p0 = rest.find('(')?;
    let p1 = find_matching_paren(rest, p0)?;
    let cols: Vec<String> = split_top_level_commas(&rest[p0 + 1..p1])
        .into_iter()
        .map(|c| unquote_ident(&c))
        .collect();
    let after_cols = &rest[p1 + 1..];
    let up_after = after_cols.to_ascii_uppercase();
    let ref_pos = up_after.find("REFERENCES")?;
    let after_ref = after_cols[ref_pos + 10..].trim();
    let (ref_table, after_tbl) = split_first_ident(after_ref);
    let after_tbl = after_tbl.trim();
    let (ref_columns, actions_tail) = if after_tbl.starts_with('(') {
        let rp1 = find_matching_paren(after_tbl, 0)?;
        let rcols: Vec<String> = split_top_level_commas(&after_tbl[1..rp1])
            .into_iter()
            .map(|c| unquote_ident(&c))
            .collect();
        (rcols, &after_tbl[rp1 + 1..])
    } else {
        (Vec::new(), after_tbl)
    };
    let (on_delete, on_update) = parse_fk_actions(actions_tail);
    Some(ForeignKeyDef {
        name,
        columns: cols,
        ref_table,
        ref_columns,
        on_delete,
        on_update,
    })
}

fn parse_lenient_col_fk(col_name: &str, ref_clause: &str) -> Option<ForeignKeyDef> {
    let after_ref = ref_clause[10..].trim();
    let (ref_table, after_tbl) = split_first_ident(after_ref);
    let after_tbl = after_tbl.trim();
    let (ref_columns, actions_tail) = if after_tbl.starts_with('(') {
        let rp1 = find_matching_paren(after_tbl, 0)?;
        let rcols: Vec<String> = split_top_level_commas(&after_tbl[1..rp1])
            .into_iter()
            .map(|c| unquote_ident(&c))
            .collect();
        (rcols, &after_tbl[rp1 + 1..])
    } else {
        (Vec::new(), after_tbl)
    };
    let (on_delete, on_update) = parse_fk_actions(actions_tail);
    Some(ForeignKeyDef {
        name: None,
        columns: vec![col_name.to_string()],
        ref_table,
        ref_columns,
        on_delete,
        on_update,
    })
}

fn parse_sqlite_create_index(name: &str, table_name: &str, raw_sql: &str) -> Option<ParsedSqliteIndex> {
    let sql = normalize_sqlite_ident_quotes(raw_sql);
    let (p0, p1) = find_create_table_body_parens(&sql)?;
    let head_up = collapse_ws_upper(&sql[..p0]);
    let unique = contains_kw_seq(&head_up, "CREATE UNIQUE INDEX");
    // Skip partial indexes (WHERE ...): SquishDB indexes cover all rows, so migrating a
    // partial UNIQUE index as a full UNIQUE index would reject valid rows.
    let tail_up = collapse_ws_upper(&strip_parens_and_strings(&sql[p1 + 1..]));
    if contains_kw_seq(&tail_up, "WHERE") {
        return None;
    }
    let parts = split_top_level_commas(&sql[p0 + 1..p1]);
    let mut columns = Vec::new();
    let mut desc = Vec::new();
    for p in parts {
        let pt = p.trim();
        // Expression indexes like `(a + b)` or `lower(name)` are not column-list indexes.
        if pt.starts_with('(') {
            return None;
        }
        let (col, rem) = split_first_ident(pt);
        if col.is_empty() {
            return None;
        }
        let mut r = rem.trim();
        // Function call expression like `lower(name)` has `(` immediately after the identifier.
        if r.starts_with('(') {
            return None;
        }
        // Only allow optional COLLATE <name>, ASC/DESC, NULLS FIRST/LAST modifiers on plain columns.
        let mut is_desc = false;
        while !r.is_empty() {
            let (kw, next_r) = split_first_word(r);
            let kw_up = kw.to_ascii_uppercase();
            match kw_up.as_str() {
                "COLLATE" => {
                    let (coll, after_coll) = split_first_ident(next_r);
                    if coll.is_empty() {
                        return None;
                    }
                    r = after_coll.trim();
                }
                "ASC" => {
                    is_desc = false;
                    r = next_r.trim();
                }
                "DESC" => {
                    is_desc = true;
                    r = next_r.trim();
                }
                "NULLS" => {
                    let (dir, after_dir) = split_first_word(next_r);
                    if !dir.eq_ignore_ascii_case("FIRST") && !dir.eq_ignore_ascii_case("LAST") {
                        return None;
                    }
                    r = after_dir.trim();
                }
                _ => {
                    // Operator or extra expression token (e.g. `a + b`, `a || b`).
                    return None;
                }
            }
        }
        columns.push(col);
        desc.push(is_desc);
    }
    if columns.is_empty() {
        return None;
    }
    Some(ParsedSqliteIndex {
        name: name.to_string(),
        table_name: table_name.to_string(),
        columns,
        desc,
        unique,
    })
}

/// Topologically orders tables iteratively (Kahn's algorithm) so parent tables referenced
/// by FOREIGN KEYs are created and populated before their child tables without recursion limits.
fn order_tables_for_fk(tables: Vec<ParsedSqliteTable>) -> Vec<ParsedSqliteTable> {
    let n = tables.len();
    let mut by_name: HashMap<String, usize> = HashMap::with_capacity(n);
    for (i, t) in tables.iter().enumerate() {
        by_name.insert(t.name.to_ascii_lowercase(), i);
    }

    let mut indegree = vec![0usize; n];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (child_idx, t) in tables.iter().enumerate() {
        let mut parents_seen: HashSet<usize> = HashSet::new();
        for fk in &t.foreign_keys {
            let ref_l = fk.ref_table.to_ascii_lowercase();
            if let Some(&parent_idx) = by_name.get(&ref_l) {
                if parent_idx != child_idx && parents_seen.insert(parent_idx) {
                    children[parent_idx].push(child_idx);
                    indegree[child_idx] += 1;
                }
            }
        }
    }

    let mut ready: std::collections::VecDeque<usize> = (0..n)
        .filter(|&i| indegree[i] == 0)
        .collect();
    let mut order = Vec::with_capacity(n);
    while let Some(u) = ready.pop_front() {
        order.push(u);
        for &v in &children[u] {
            indegree[v] -= 1;
            if indegree[v] == 0 {
                ready.push_back(v);
            }
        }
    }
    // Append any remaining cyclic tables in original order
    if order.len() < n {
        let placed: HashSet<usize> = order.iter().copied().collect();
        for i in 0..n {
            if !placed.contains(&i) {
                order.push(i);
            }
        }
    }

    let mut opts: Vec<Option<ParsedSqliteTable>> = tables.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| opts[i].take()).collect()
}

fn coerce_sqlite_value(v: Value, target: ColumnType) -> Value {
    match (v, target) {
        (Value::Null, _) => Value::Null,
        (Value::Integer(i), ColumnType::Integer) => Value::Integer(i),
        (Value::Real(f), ColumnType::Real) => Value::Real(f),
        (Value::Integer(i), ColumnType::Real) => Value::Real(i as f64),
        (Value::Text(s), ColumnType::Text) => Value::Text(s),
        (Value::Blob(b), ColumnType::Blob) => Value::Blob(b),
        (Value::Text(s), ColumnType::Blob) => Value::Blob(s.into_bytes()),
        (Value::Integer(i), ColumnType::Blob) => Value::Blob(i.to_string().into_bytes()),
        (Value::Real(f), ColumnType::Blob) => Value::Blob(f.to_string().into_bytes()),
        (Value::Integer(i), ColumnType::Text) => Value::Text(i.to_string()),
        (Value::Real(f), ColumnType::Text) => Value::Text(f.to_string()),
        (Value::Real(f), ColumnType::Integer) => {
            if f.is_finite() {
                Value::Integer(f as i64)
            } else {
                Value::Null
            }
        }
        (Value::Text(s), ColumnType::Integer) => {
            s.trim().parse::<i64>().map(Value::Integer).unwrap_or(Value::Null)
        }
        (Value::Text(s), ColumnType::Real) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map(Value::Real)
            .unwrap_or(Value::Null),
        (Value::Blob(b), ColumnType::Text) => {
            Value::Text(String::from_utf8_lossy(&b).into_owned())
        }
        (Value::Blob(b), ColumnType::Integer) => std::str::from_utf8(&b)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .map(Value::Integer)
            .unwrap_or(Value::Null),
        (Value::Blob(b), ColumnType::Real) => std::str::from_utf8(&b)
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|f| f.is_finite())
            .map(Value::Real)
            .unwrap_or(Value::Null),
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(suffix);
    PathBuf::from(p)
}

fn remove_sqdb_files(sqdb_path: &Path) {
    let _ = std::fs::remove_file(sqdb_path);
    for suffix in ["-wal", ".lock", "-mvcc.log", "-mvcc.meta", "-mvcc.snap.lock"] {
        let _ = std::fs::remove_file(with_suffix(sqdb_path, suffix));
    }
}

/// Directly migrates a SQLite 3 database file (`.sqlite` / `.db`) into a compressed SquishDB
/// `.sqdb` file in pure Rust without linking `libsqlite3`.
pub fn migrate_sqlite<P1: AsRef<Path>, P2: AsRef<Path>>(
    sqlite_path: P1,
    sqdb_path: P2,
    migrate_opts: MigrateOptions,
) -> Result<MigrationReport> {
    let sqlite_path = sqlite_path.as_ref();
    let sqdb_path = sqdb_path.as_ref();
    check_distinct_paths(sqlite_path, sqdb_path)?;
    let sqlite_bytes = std::fs::metadata(sqlite_path)?.len();
    let mut reader = SqliteReader::open(sqlite_path)?;
    let source = read_source_schema(&mut reader)?;
    write_sqdb(&mut reader, &source, sqdb_path, &migrate_opts, sqlite_bytes)
}

fn check_distinct_paths(sqlite_path: &Path, sqdb_path: &Path) -> Result<()> {
    if sqlite_path == sqdb_path {
        return Err(Error::InvalidData(
            "Source SQLite path and destination SquishDB path must be different".into(),
        ));
    }
    if let (Ok(c1), Ok(c2)) = (
        std::fs::canonicalize(sqlite_path),
        std::fs::canonicalize(sqdb_path),
    ) {
        if c1 == c2 {
            return Err(Error::InvalidData(
                "Source SQLite path and destination SquishDB path must be different".into(),
            ));
        }
    }

    Ok(())
}

/// Tables and indexes to import, parsed from `sqlite_schema`.
struct SourceSchema {
    /// Ordered so that foreign key parents come before their children.
    tables: Vec<ParsedSqliteTable>,
    indexes: Vec<ParsedSqliteIndex>,
    /// Objects and column properties that the import does not carry over.
    skipped: Vec<String>,
    /// Root page of `sqlite_sequence`, which holds the AUTOINCREMENT counters.
    sequence_root: Option<u32>,
}

fn read_source_schema(reader: &mut SqliteReader) -> Result<SourceSchema> {
    // Page 1 is always sqlite_schema: (type, name, tbl_name, rootpage, sql)
    let master_rows = reader.read_table_btree(1)?;

    let mut parsed_tables = Vec::new();
    let mut parsed_indexes = Vec::new();
    let mut skipped = Vec::new();
    let mut sequence_root = None;

    for (_, vals) in master_rows {
        if vals.len() < 5 {
            continue;
        }
        let obj_type = match &vals[0] {
            Value::Text(s) => s.as_str(),
            _ => continue,
        };
        let obj_name = match &vals[1] {
            Value::Text(s) => s.clone(),
            _ => continue,
        };
        let tbl_name = match &vals[2] {
            Value::Text(s) => s.clone(),
            _ => continue,
        };
        let root_page = match &vals[3] {
            Value::Integer(p) if *p > 0 => *p as u32,
            _ => 0,
        };
        let ddl_sql = match &vals[4] {
            Value::Text(s) => s.clone(),
            _ => continue,
        };

        if obj_name.starts_with("sqlite_") || tbl_name.starts_with("sqlite_") {
            if obj_name == "sqlite_sequence" {
                sequence_root = Some(root_page).filter(|&p| p > 0);
            }
            continue;
        }

        if obj_type.eq_ignore_ascii_case("table") && root_page > 0 {
            let mut tbl = parse_sqlite_create_table(&tbl_name, root_page, &ddl_sql)?;
            skipped.extend(verify::note_ddl_losses(&mut tbl, &ddl_sql));
            parsed_tables.push(tbl);
        } else if obj_type.eq_ignore_ascii_case("table") {
            skipped.push(format!("virtual table \"{}\"", obj_name));
        } else if obj_type.eq_ignore_ascii_case("index") {
            if let Some(idx) = parse_sqlite_create_index(&obj_name, &tbl_name, &ddl_sql) {
                if verify::has_collation(&ddl_sql) {
                    skipped.push(format!("collation of index \"{}\"", obj_name));
                }
                parsed_indexes.push(idx);
            } else {
                skipped.push(format!("partial or expression index \"{}\"", obj_name));
            }
        } else {
            skipped.push(format!("{} \"{}\"", obj_type, obj_name));
        }
    }

    // Resolve implicit SQLite `REFERENCES parent` (empty ref_columns) using the target table's
    // declared PRIMARY KEY columns before table creation clears non-rowid `primary_key` flags.
    let pk_map: HashMap<String, Vec<String>> = parsed_tables
        .iter()
        .map(|t| (t.name.to_ascii_lowercase(), t.pk_columns.clone()))
        .collect();
    for tbl in &mut parsed_tables {
        for fk in &mut tbl.foreign_keys {
            if fk.ref_columns.is_empty() {
                if let Some(ref_pks) = pk_map.get(&fk.ref_table.to_ascii_lowercase()) {
                    if !ref_pks.is_empty() {
                        fk.ref_columns = ref_pks.clone();
                    }
                }
            }
        }
    }

    Ok(SourceSchema {
        tables: order_tables_for_fk(parsed_tables),
        indexes: parsed_indexes,
        skipped,
        sequence_root,
    })
}

/// CLUSTER BY columns requested for `table`.
fn cluster_columns(opts: &MigrateOptions, table: &str) -> Vec<String> {
    opts.cluster_by
        .get(&table.to_ascii_lowercase())
        .or_else(|| opts.cluster_by.get(table))
        .cloned()
        .unwrap_or_default()
}

/// Name of the generated UNIQUE index that keeps a composite PRIMARY KEY.
fn pk_index_name(table: &str) -> String {
    format!("idx_pk_{}", table.to_ascii_lowercase())
}

fn write_sqdb(
    reader: &mut SqliteReader,
    source: &SourceSchema,
    sqdb_path: &Path,
    migrate_opts: &MigrateOptions,
    sqlite_bytes: u64,
) -> Result<MigrationReport> {
    // Overwrite destination and any stale WAL/MVCC sidecars cleanly if they already exist.
    remove_sqdb_files(sqdb_path);
    let mut db_opts = DbOptions::default();
    db_opts.compression = migrate_opts.compression;
    db_opts.parallel_workers = migrate_opts.parallel_workers;
    let mut db = Database::open_with_options(sqdb_path, db_opts)?;
    // Disable FK enforcement during bulk load if source SQLite had orphaned rows,
    // while still preserving the FK metadata in the schema.
    db.set_foreign_keys_enabled(false);

    let mut total_rows = 0u64;
    let has_any_cluster = !migrate_opts.cluster_by.is_empty();

    for tbl in &source.tables {
        let cluster_cols = cluster_columns(migrate_opts, &tbl.name);
        db.create_table_full(
            &tbl.name,
            tbl.columns.clone(),
            cluster_cols,
            tbl.checks.clone(),
            tbl.foreign_keys.clone(),
        )?;

        let batch_limit = crate::pax::DEFAULT_PAGE_ROWS * 4;
        let mut batch: Vec<Vec<Value>> = Vec::with_capacity(batch_limit);
        let mut batch_bytes = 0;
        reader.stream_table_rows(tbl, |vals, _| {
            let row: Vec<Value> = vals
                .into_iter()
                .zip(&tbl.columns)
                .map(|(v, col)| coerce_sqlite_value(v, col.col_type))
                .collect();
            batch_bytes += values_bytes(&row);
            batch.push(row);
            total_rows += 1;
            if batch.len() >= batch_limit || batch_bytes >= LOAD_BATCH_BYTES {
                batch_bytes = 0;
                db.bulk_insert(&tbl.name, std::mem::take(&mut batch))?;
            }
            Ok(())
        })?;
        if !batch.is_empty() {
            db.bulk_insert(&tbl.name, batch)?;
        }
    }

    if has_any_cluster {
        db.vacuum()?;
    } else {
        db.checkpoint()?;
    }

    let mut indexes_migrated = 0usize;
    for tbl in &source.tables {
        if tbl.pk_columns.len() > 1 {
            let pk_idx_name = pk_index_name(&tbl.name);
            let desc = vec![false; tbl.pk_columns.len()];
            if db
                .create_index_full(
                    &pk_idx_name,
                    &tbl.name,
                    tbl.pk_columns.clone(),
                    desc,
                    IndexKind::BTree,
                    true,
                    true,
                )
                .is_ok()
            {
                indexes_migrated += 1;
            }
        }
    }
    for idx in &source.indexes {
        if db
            .create_index_full(
                &idx.name,
                &idx.table_name,
                idx.columns.clone(),
                idx.desc.clone(),
                IndexKind::BTree,
                idx.unique,
                true,
            )
            .is_ok()
        {
            indexes_migrated += 1;
        }
    }

    db.checkpoint()?;
    let sqdb_bytes = db.stats()?.db_file_bytes;
    drop(db);

    Ok(MigrationReport {
        tables_migrated: source.tables.len(),
        indexes_migrated,
        total_rows,
        sqlite_bytes,
        sqdb_bytes,
    })
}
