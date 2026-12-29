use std::borrow::Cow;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::buffers::{Buffers, NO_BUFFERS};
use crate::cache::{ChunkCache, PageCache};
use crate::encoding::{decode_column_with, decode_i64_stream};
use crate::fault::{self, Point};
use crate::index::{
    decode_btree_block, decode_index_block, encode_btree_block, encode_index_block, BTreeBlock, BloomFilter,
    BTreeBlockMeta, BTreeLeafEntry, IndexBlockMeta, IndexEntry,
};
use crate::pax::{
    compress_bytes, decode_column_chunk_vector, decode_pax_page, decode_rowids_chunk,
    decompress_bytes, encode_pax_page, unpack_chunk, ColumnChunkMeta, ColumnZoneMap, CompressionAlgo, CompressionProfile,
    EncodedPaxPage, PaxHeader,
};
use crate::shared::Shared;
use crate::types::{
    read_exact, read_str, read_u8, read_uvarint, read_zigzag_varint, write_str, write_uvarint,
    write_zigzag_varint, CheckConstraint, ColumnDef, ColumnType, Error, FkAction, ForeignKeyDef,
    Result, Row, TableSchema, Value,
};
use crate::vector::{ColumnBatch, ColumnVector};

pub const MAGIC_V4: &[u8; 8] = b"SQSHDB04";
pub const FORMAT_VERSION_V4: u32 = 4;

pub const MAGIC_V5: &[u8; 8] = b"SQSHDB05";
pub const FORMAT_VERSION_V5: u32 = 5;

pub const MAGIC: &[u8; 8] = MAGIC_V5;
pub const FORMAT_VERSION: u32 = FORMAT_VERSION_V5;
pub const MIN_SUPPORTED_FORMAT_VERSION: u32 = FORMAT_VERSION_V4;

pub const SUPERBLOCK_SIZE: u64 = 512;
pub const DATA_START_OFFSET: u64 = SUPERBLOCK_SIZE * 2; // 1024 bytes (Slot A + Slot B)

#[derive(Debug, Clone)]
pub struct Superblock {
    pub version: u32,
    pub generation: u64,
    pub catalog_offset: u64,
    pub catalog_stored_len: u32,
    pub catalog_raw_len: u32,
    pub catalog_algo: CompressionAlgo,
    pub catalog_crc32: u32,
    pub next_table_id: u32,
    pub next_page_id: u64,
    pub data_end_offset: u64,
}

enum SuperblockSlot {
    Valid(Superblock),
    Unsupported {
        generation: u64,
        err: Error,
    },
    Invalid,
}

impl Superblock {
    fn inspect_slot(buf: &[u8; SUPERBLOCK_SIZE as usize]) -> SuperblockSlot {
        if &buf[0..6] != b"SQSHDB" {
            return SuperblockSlot::Invalid;
        }
        let expected_crc = u32::from_le_bytes(buf[508..512].try_into().unwrap());
        let actual_crc = crc32fast::hash(&buf[0..508]);
        if expected_crc != actual_crc {
            return SuperblockSlot::Invalid;
        }
        let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        let generation = u64::from_le_bytes(buf[12..20].try_into().unwrap());
        if version > FORMAT_VERSION {
            return SuperblockSlot::Unsupported {
                                generation,
                err: Error::Schema(format!(
                    "Database on-disk format v{} is newer than supported format v{}; upgrade SquishDB",
                    version, FORMAT_VERSION
                )),
            };
        }
        if version < MIN_SUPPORTED_FORMAT_VERSION {
            return SuperblockSlot::Unsupported {
                                generation,
                err: Error::Schema(format!(
                    "Database on-disk format v{} is below minimum supported v{}",
                    version, MIN_SUPPORTED_FORMAT_VERSION
                )),
            };
        }
        match Self::deserialize_checked(buf) {
            Ok(Some(sb)) => SuperblockSlot::Valid(sb),
            Ok(None) => SuperblockSlot::Invalid,
            Err(err) => SuperblockSlot::Unsupported { generation, err },
        }
    }

    fn inspect_slot_in_bounds(
        buf: &[u8; SUPERBLOCK_SIZE as usize],
        file_len: u64,
    ) -> SuperblockSlot {
        match Self::inspect_slot(buf) {
            SuperblockSlot::Valid(sb) => {
                let data_ok = sb.data_end_offset >= DATA_START_OFFSET;
                let cat_ok = sb.catalog_stored_len == 0
                    || (sb.catalog_offset >= DATA_START_OFFSET
                        && sb
                            .catalog_offset
                            .checked_add(sb.catalog_stored_len as u64)
                            .is_some_and(|end| end <= file_len));
                if data_ok && cat_ok {
                    SuperblockSlot::Valid(sb)
                } else {
                    SuperblockSlot::Invalid
                }
            }
            other => other,
        }
    }

    pub fn empty() -> Self {
        Superblock {
            version: FORMAT_VERSION,
            generation: 0,
            catalog_offset: 0,
            catalog_stored_len: 0,
            catalog_raw_len: 0,
            catalog_algo: CompressionAlgo::None,
            catalog_crc32: 0,
            next_table_id: 1,
            next_page_id: 1,
            data_end_offset: DATA_START_OFFSET,
        }
    }

    pub fn serialize(&self) -> [u8; SUPERBLOCK_SIZE as usize] {
        let magic: &[u8; 8] = match self.version {
            FORMAT_VERSION_V4 => MAGIC_V4,
            _ => MAGIC_V5,
        };
        let mut buf = [0u8; SUPERBLOCK_SIZE as usize];
        buf[0..8].copy_from_slice(magic);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[12..20].copy_from_slice(&self.generation.to_le_bytes());
        buf[20..28].copy_from_slice(&self.catalog_offset.to_le_bytes());
        buf[28..32].copy_from_slice(&self.catalog_stored_len.to_le_bytes());
        buf[32..36].copy_from_slice(&self.catalog_raw_len.to_le_bytes());
        buf[36] = self.catalog_algo as u8;
        buf[40..44].copy_from_slice(&self.catalog_crc32.to_le_bytes());
        buf[44..48].copy_from_slice(&self.next_table_id.to_le_bytes());
        buf[48..56].copy_from_slice(&self.next_page_id.to_le_bytes());
        buf[56..64].copy_from_slice(&self.data_end_offset.to_le_bytes());

        let crc = crc32fast::hash(&buf[0..508]);
        buf[508..512].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    /// Parses any valid SquishDB superblock (v4 or v5) and distinguishes unsupported future
    /// versions from corrupt/missing superblocks.
    pub fn deserialize_checked(buf: &[u8; SUPERBLOCK_SIZE as usize]) -> Result<Option<Self>> {
        if &buf[0..6] != b"SQSHDB" {
            return Ok(None);
        }
        let expected_crc = u32::from_le_bytes(buf[508..512].try_into().unwrap());
        let actual_crc = crc32fast::hash(&buf[0..508]);
        if expected_crc != actual_crc {
            return Ok(None);
        }
        let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        if version > FORMAT_VERSION {
            return Err(Error::Schema(format!(
                "Database on-disk format v{} is newer than supported format v{}; upgrade SquishDB",
                version, FORMAT_VERSION
            )));
        }
        if version < MIN_SUPPORTED_FORMAT_VERSION {
            return Err(Error::Schema(format!(
                "Database on-disk format v{} is below minimum supported v{}",
                version, MIN_SUPPORTED_FORMAT_VERSION
            )));
        }
        let expected_magic = match version {
            FORMAT_VERSION_V4 => MAGIC_V4,
            FORMAT_VERSION_V5 => MAGIC_V5,
            _ => return Ok(None),
        };
        if &buf[0..8] != expected_magic {
            return Ok(None);
        }
        let generation = u64::from_le_bytes(buf[12..20].try_into().unwrap());
        let catalog_offset = u64::from_le_bytes(buf[20..28].try_into().unwrap());
        let catalog_stored_len = u32::from_le_bytes(buf[28..32].try_into().unwrap());
        let catalog_raw_len = u32::from_le_bytes(buf[32..36].try_into().unwrap());
        let catalog_algo = CompressionAlgo::from_u8(buf[36])?;
        let catalog_crc32 = u32::from_le_bytes(buf[40..44].try_into().unwrap());
        let next_table_id = u32::from_le_bytes(buf[44..48].try_into().unwrap());
        let next_page_id = u64::from_le_bytes(buf[48..56].try_into().unwrap());
        // The v0.4 writer left `data_end_offset` at the start of its catalog. Appending there
        // would destroy the only catalog before the upgraded one is active.
        let data_end_offset = u64::from_le_bytes(buf[56..64].try_into().unwrap())
            .max(catalog_offset.saturating_add(catalog_stored_len as u64));

        Ok(Some(Superblock {
            version,
            generation,
            catalog_offset,
            catalog_stored_len,
            catalog_raw_len,
            catalog_algo,
            catalog_crc32,
            next_table_id,
            next_page_id,
            data_end_offset,
        }))
    }

    pub fn deserialize(buf: &[u8; SUPERBLOCK_SIZE as usize]) -> Option<Self> {
        Self::deserialize_checked(buf).ok().flatten()
    }
}

#[derive(Debug, Clone)]
pub struct PageMeta {
    pub page_id: u64,
    pub offset: u64,
    pub stored_len: u32,
    pub raw_pax_len: u32,
    pub compression: CompressionAlgo,
    pub crc32: u32,
    pub row_count: u32,
    pub min_rowid: i64,
    pub max_rowid: i64,
    pub zone_maps: Vec<ColumnZoneMap>,
    pub blooms: Vec<Option<BloomFilter>>,
    pub deleted_slots: Vec<u32>,
}

impl PageMeta {
    pub fn live_rows(&self) -> u32 {
        self.row_count.saturating_sub(self.deleted_slots.len() as u32)
    }

    pub fn is_deleted(&self, slot: u32) -> bool {
        self.deleted_slots.binary_search(&slot).is_ok()
    }

    pub fn mark_deleted(&mut self, slot: u32) -> bool {
        match self.deleted_slots.binary_search(&slot) {
            Ok(_) => false,
            Err(idx) => {
                self.deleted_slots.insert(idx, slot);
                true
            }
        }
    }

    fn write_binary(&self, out: &mut Vec<u8>) {
        write_uvarint(self.page_id, out);
        write_uvarint(self.offset, out);
        write_uvarint(self.stored_len as u64, out);
        write_uvarint(self.raw_pax_len as u64, out);
        out.push(self.compression as u8);
        out.extend_from_slice(&self.crc32.to_le_bytes());
        write_uvarint(self.row_count as u64, out);
        write_zigzag_varint(self.min_rowid, out);
        write_zigzag_varint(self.max_rowid, out);

        write_uvarint(self.zone_maps.len() as u64, out);
        for zm in &self.zone_maps {
            zm.write_binary(out);
        }

        write_uvarint(self.blooms.len() as u64, out);
        for b in &self.blooms {
            match b {
                Some(bf) => {
                    out.push(1);
                    bf.write_binary(out);
                }
                None => out.push(0),
            }
        }

        write_uvarint(self.deleted_slots.len() as u64, out);
        let mut prev = 0u64;
        for &slot in &self.deleted_slots {
            let s = slot as u64;
            write_uvarint(s.saturating_sub(prev), out);
            prev = s;
        }
    }

    fn read_binary(buf: &[u8], pos: &mut usize) -> Result<Self> {
        let page_id = read_uvarint(buf, pos)?;
        let offset = read_uvarint(buf, pos)?;
        let stored_len = u32::try_from(read_uvarint(buf, pos)?)
            .map_err(|_| Error::Corruption("PageMeta stored_len overflow".into()))?;
        let raw_pax_len = u32::try_from(read_uvarint(buf, pos)?)
            .map_err(|_| Error::Corruption("PageMeta raw_pax_len overflow".into()))?;
        let compression = CompressionAlgo::from_u8(read_u8(buf, pos)?)?;
        let crc32 = u32::from_le_bytes(read_exact::<4>(buf, pos)?);
        let row_count = u32::try_from(read_uvarint(buf, pos)?)
            .map_err(|_| Error::Corruption("PageMeta row_count overflow".into()))?;
        let min_rowid = read_zigzag_varint(buf, pos)?;
        let max_rowid = read_zigzag_varint(buf, pos)?;

        let zm_len = usize::try_from(read_uvarint(buf, pos)?)
            .map_err(|_| Error::Corruption("PageMeta zone_maps length overflow".into()))?;
        if zm_len > buf.len().saturating_sub(*pos) {
            return Err(Error::Corruption("PageMeta zone_maps count exceeds buffer".into()));
        }
        let mut zone_maps = Vec::with_capacity(zm_len);
        for _ in 0..zm_len {
            zone_maps.push(ColumnZoneMap::read_binary(buf, pos)?);
        }

        let bl_len = usize::try_from(read_uvarint(buf, pos)?)
            .map_err(|_| Error::Corruption("PageMeta blooms length overflow".into()))?;
        if bl_len > buf.len().saturating_sub(*pos) {
            return Err(Error::Corruption("PageMeta blooms count exceeds buffer".into()));
        }
        let mut blooms = Vec::with_capacity(bl_len);
        for _ in 0..bl_len {
            let has = read_u8(buf, pos)?;
            if has == 1 {
                blooms.push(Some(BloomFilter::read_binary(buf, pos)?));
            } else {
                blooms.push(None);
            }
        }

        let del_len = usize::try_from(read_uvarint(buf, pos)?)
            .map_err(|_| Error::Corruption("PageMeta deleted_slots length overflow".into()))?;
        if del_len > buf.len().saturating_sub(*pos) {
            return Err(Error::Corruption("PageMeta deleted_slots count exceeds buffer".into()));
        }
        let mut deleted_slots = Vec::with_capacity(del_len);
        let mut prev = 0u64;
        for idx in 0..del_len {
            let delta = read_uvarint(buf, pos)?;
            if idx > 0 && delta == 0 {
                return Err(Error::Corruption("Duplicate deleted_slot in PageMeta".into()));
            }
            prev = prev
                .checked_add(delta)
                .ok_or_else(|| Error::Corruption("PageMeta deleted_slot overflow".into()))?;
            let slot = u32::try_from(prev)
                .map_err(|_| Error::Corruption("PageMeta deleted_slot u32 overflow".into()))?;
            deleted_slots.push(slot);
        }
        Ok(PageMeta {
            page_id,
            offset,
            stored_len,
            raw_pax_len,
            compression,
            crc32,
            row_count,
            min_rowid,
            max_rowid,
            zone_maps,
            blooms,
            deleted_slots,
        })
    }
}

#[derive(Debug, Clone)]
pub struct TableEntry {
    pub schema: TableSchema,
    pub pages: Vec<Shared<PageMeta>>,
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub tables: Vec<Shared<TableEntry>>,
    pub indexes: Vec<Shared<IndexEntry>>,
}

pub fn write_col_def(c: &ColumnDef, out: &mut Vec<u8>) {
    write_str(&c.name, out);
    out.push(c.col_type as u8);
    let flags = (c.primary_key as u8)
        | ((c.not_null as u8) << 1)
        | ((c.unique as u8) << 2)
        | ((c.default_value.is_some() as u8) << 3);
    out.push(flags);
    if let Some(ref dv) = c.default_value {
        dv.write_binary(out);
    }
}

pub fn read_col_def(buf: &[u8], pos: &mut usize) -> Result<ColumnDef> {
    let name = read_str(buf, pos)?;
    let col_type = ColumnType::from_u8(read_u8(buf, pos)?)?;
    let flags = read_u8(buf, pos)?;
    let default_value = if (flags & 8) != 0 {
        Some(Value::read_binary(buf, pos)?)
    } else {
        None
    };
    Ok(ColumnDef {
        name,
        col_type,
        primary_key: (flags & 1) != 0,
        not_null: (flags & 2) != 0,
        unique: (flags & 4) != 0,
        default_value,
    })
}

pub fn write_check_constraint(c: &CheckConstraint, out: &mut Vec<u8>) {
    match &c.name {
        Some(n) => {
            out.push(1);
            write_str(n, out);
        }
        None => out.push(0),
    }
    write_str(&c.expr_sql, out);
}

pub fn read_check_constraint(buf: &[u8], pos: &mut usize) -> Result<CheckConstraint> {
    let has_name = read_u8(buf, pos)? != 0;
    let name = if has_name {
        Some(read_str(buf, pos)?)
    } else {
        None
    };
    let expr_sql = read_str(buf, pos)?;
    Ok(CheckConstraint { name, expr_sql })
}

pub fn write_foreign_key(fk: &ForeignKeyDef, out: &mut Vec<u8>) {
    match &fk.name {
        Some(n) => {
            out.push(1);
            write_str(n, out);
        }
        None => out.push(0),
    }
    write_uvarint(fk.columns.len() as u64, out);
    for c in &fk.columns {
        write_str(c, out);
    }
    write_str(&fk.ref_table, out);
    write_uvarint(fk.ref_columns.len() as u64, out);
    for c in &fk.ref_columns {
        write_str(c, out);
    }
    out.push(fk.on_delete as u8);
    out.push(fk.on_update as u8);
}

pub fn read_foreign_key(buf: &[u8], pos: &mut usize) -> Result<ForeignKeyDef> {
    let has_name = read_u8(buf, pos)? != 0;
    let name = if has_name {
        Some(read_str(buf, pos)?)
    } else {
        None
    };
    let clen = usize::try_from(read_uvarint(buf, pos)?)
        .map_err(|_| Error::Corruption("FK columns count overflow".into()))?;
    if clen > buf.len().saturating_sub(*pos) {
        return Err(Error::Corruption("FK columns count exceeds buffer".into()));
    }
    let mut columns = Vec::with_capacity(clen);
    for _ in 0..clen {
        columns.push(read_str(buf, pos)?);
    }
    let ref_table = read_str(buf, pos)?;
    let rlen = usize::try_from(read_uvarint(buf, pos)?)
        .map_err(|_| Error::Corruption("FK ref_columns count overflow".into()))?;
    if rlen > buf.len().saturating_sub(*pos) {
        return Err(Error::Corruption("FK ref_columns count exceeds buffer".into()));
    }
    let mut ref_columns = Vec::with_capacity(rlen);
    for _ in 0..rlen {
        ref_columns.push(read_str(buf, pos)?);
    }
    let on_delete = FkAction::from_u8(read_u8(buf, pos)?)?;
    let on_update = FkAction::from_u8(read_u8(buf, pos)?)?;
    Ok(ForeignKeyDef {
        name,
        columns,
        ref_table,
        ref_columns,
        on_delete,
        on_update,
    })
}

/// Deterministic step-by-step forward migration pipeline across on-disk catalog versions.
/// Every future format bump adds a `v -> v+1` arm here so older files always upgrade cleanly.
pub fn migrate_catalog_forward(
    catalog: &mut Catalog,
    from_version: u32,
    to_version: u32,
) -> Result<Vec<String>> {
    if from_version > to_version {
        return Err(Error::Schema(format!(
            "Cannot downgrade catalog from v{} to v{}",
            from_version, to_version
        )));
    }
    let mut steps = Vec::new();
    let mut cur = from_version;
    while cur < to_version {
        match cur {
            4 => {
                // v4 -> v5: ensure every legacy single-column index has consistent columns/desc metadata.
                for ix in &mut catalog.indexes {
                    let ix: &mut IndexEntry = ix;
                    if ix.columns.is_empty() && !ix.column_name.is_empty() {
                        ix.columns.push(ix.column_name.clone());
                    }
                    if ix.desc.len() != ix.columns.len() {
                        ix.desc = vec![false; ix.columns.len()];
                    }
                }
                steps.push("Migrated catalog metadata v4 (SQSHDB04) -> v5 (SQSHDB05)".into());
                cur = 5;
            }
            other => {
                return Err(Error::Schema(format!(
                    "No forward migration step registered from format v{}",
                    other
                )));
            }
        }
    }
    Ok(steps)
}

impl Catalog {
    /// Serializes catalog in legacy v4 format (used to test guaranteed v4 -> v5 migration).
    pub fn serialize_v4(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_uvarint(self.tables.len() as u64, &mut out);
        for t in &self.tables {
            write_uvarint(t.schema.id as u64, &mut out);
            write_str(&t.schema.name, &mut out);
            write_zigzag_varint(t.schema.next_rowid, &mut out);
            write_uvarint(t.schema.cluster_by.len() as u64, &mut out);
            for cb in &t.schema.cluster_by {
                write_str(cb, &mut out);
            }
            write_uvarint(t.schema.columns.len() as u64, &mut out);
            for c in &t.schema.columns {
                write_col_def(c, &mut out);
            }
            write_uvarint(t.pages.len() as u64, &mut out);
            for p in &t.pages {
                p.write_binary(&mut out);
            }
        }
        write_uvarint(self.indexes.len() as u64, &mut out);
        for idx in &self.indexes {
            idx.write_binary_v4(&mut out);
        }
        out
    }

    /// Serializes catalog in current v5 format (with explicit version tag, CHECKs, FKs, composite/B-tree indexes).
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_uvarint(FORMAT_VERSION_V5 as u64, &mut out);
        write_uvarint(self.tables.len() as u64, &mut out);
        for t in &self.tables {
            write_uvarint(t.schema.id as u64, &mut out);
            write_str(&t.schema.name, &mut out);
            write_zigzag_varint(t.schema.next_rowid, &mut out);
            write_uvarint(t.schema.cluster_by.len() as u64, &mut out);
            for cb in &t.schema.cluster_by {
                write_str(cb, &mut out);
            }
            write_uvarint(t.schema.columns.len() as u64, &mut out);
            for c in &t.schema.columns {
                write_col_def(c, &mut out);
            }
            write_uvarint(t.schema.check_constraints.len() as u64, &mut out);
            for chk in &t.schema.check_constraints {
                write_check_constraint(chk, &mut out);
            }
            write_uvarint(t.schema.foreign_keys.len() as u64, &mut out);
            for fk in &t.schema.foreign_keys {
                write_foreign_key(fk, &mut out);
            }
            write_uvarint(t.pages.len() as u64, &mut out);
            for p in &t.pages {
                p.write_binary(&mut out);
            }
        }
        write_uvarint(self.indexes.len() as u64, &mut out);
        for idx in &self.indexes {
            idx.write_binary(&mut out);
        }
        out
    }

    pub fn deserialize_v4(buf: &[u8]) -> Result<Self> {
        let mut pos = 0usize;
        let rem = |p: usize| buf.len().saturating_sub(p);
        let num_tables = usize::try_from(read_uvarint(buf, &mut pos)?)
            .map_err(|_| Error::Corruption("Catalog v4 table count overflow".into()))?;
        if num_tables > rem(pos) {
            return Err(Error::Corruption("Catalog v4 table count exceeds buffer".into()));
        }
        let mut tables = Vec::with_capacity(num_tables);
        for _ in 0..num_tables {
            let id = read_uvarint(buf, &mut pos)? as u32;
            let name = read_str(buf, &mut pos)?;
            let next_rowid = read_zigzag_varint(buf, &mut pos)?;
            let cb_len = usize::try_from(read_uvarint(buf, &mut pos)?)
                .map_err(|_| Error::Corruption("Catalog cluster_by count overflow".into()))?;
            if cb_len > rem(pos) {
                return Err(Error::Corruption("Catalog cluster_by count exceeds buffer".into()));
            }
            let mut cluster_by = Vec::with_capacity(cb_len);
            for _ in 0..cb_len {
                cluster_by.push(read_str(buf, &mut pos)?);
            }
            let num_cols = usize::try_from(read_uvarint(buf, &mut pos)?)
                .map_err(|_| Error::Corruption("Catalog column count overflow".into()))?;
            if num_cols > rem(pos) {
                return Err(Error::Corruption("Catalog column count exceeds buffer".into()));
            }
            let mut columns = Vec::with_capacity(num_cols);
            for _ in 0..num_cols {
                columns.push(read_col_def(buf, &mut pos)?);
            }
            let num_pages = usize::try_from(read_uvarint(buf, &mut pos)?)
                .map_err(|_| Error::Corruption("Catalog page count overflow".into()))?;
            if num_pages > rem(pos) {
                return Err(Error::Corruption("Catalog page count exceeds buffer".into()));
            }
            let mut pages = Vec::with_capacity(num_pages);
            for _ in 0..num_pages {
                pages.push(PageMeta::read_binary(buf, &mut pos)?.into());
            }
            tables.push(TableEntry {
                schema: TableSchema {
                    id,
                    name,
                    columns,
                    next_rowid,
                    cluster_by,
                    check_constraints: Vec::new(),
                    foreign_keys: Vec::new(),
                },
                pages,
            }.into());
        }
        let num_indexes = usize::try_from(read_uvarint(buf, &mut pos)?)
            .map_err(|_| Error::Corruption("Catalog index count overflow".into()))?;
        if num_indexes > rem(pos) {
            return Err(Error::Corruption("Catalog index count exceeds buffer".into()));
        }
        let mut indexes = Vec::with_capacity(num_indexes);
        for _ in 0..num_indexes {
            indexes.push(IndexEntry::read_binary_v4(buf, &mut pos)?.into());
        }
        Ok(Catalog { tables, indexes })
    }

    pub fn deserialize_v5(buf: &[u8]) -> Result<Self> {
        let mut pos = 0usize;
        let rem = |p: usize| buf.len().saturating_sub(p);
        let cat_ver = read_uvarint(buf, &mut pos)? as u32;
        if cat_ver != FORMAT_VERSION_V5 {
            return Err(Error::Corruption(format!(
                "Unexpected v5 catalog version header: {}",
                cat_ver
            )));
        }
        let num_tables = usize::try_from(read_uvarint(buf, &mut pos)?)
            .map_err(|_| Error::Corruption("Catalog v5 table count overflow".into()))?;
        if num_tables > rem(pos) {
            return Err(Error::Corruption("Catalog v5 table count exceeds buffer".into()));
        }
        let mut tables = Vec::with_capacity(num_tables);
        for _ in 0..num_tables {
            let id = read_uvarint(buf, &mut pos)? as u32;
            let name = read_str(buf, &mut pos)?;
            let next_rowid = read_zigzag_varint(buf, &mut pos)?;
            let cb_len = usize::try_from(read_uvarint(buf, &mut pos)?)
                .map_err(|_| Error::Corruption("Catalog cluster_by count overflow".into()))?;
            if cb_len > rem(pos) {
                return Err(Error::Corruption("Catalog cluster_by count exceeds buffer".into()));
            }
            let mut cluster_by = Vec::with_capacity(cb_len);
            for _ in 0..cb_len {
                cluster_by.push(read_str(buf, &mut pos)?);
            }
            let num_cols = usize::try_from(read_uvarint(buf, &mut pos)?)
                .map_err(|_| Error::Corruption("Catalog column count overflow".into()))?;
            if num_cols > rem(pos) {
                return Err(Error::Corruption("Catalog column count exceeds buffer".into()));
            }
            let mut columns = Vec::with_capacity(num_cols);
            for _ in 0..num_cols {
                columns.push(read_col_def(buf, &mut pos)?);
            }
            let num_checks = usize::try_from(read_uvarint(buf, &mut pos)?)
                .map_err(|_| Error::Corruption("Catalog check count overflow".into()))?;
            if num_checks > rem(pos) {
                return Err(Error::Corruption("Catalog check count exceeds buffer".into()));
            }
            let mut check_constraints = Vec::with_capacity(num_checks);
            for _ in 0..num_checks {
                check_constraints.push(read_check_constraint(buf, &mut pos)?);
            }
            let num_fks = usize::try_from(read_uvarint(buf, &mut pos)?)
                .map_err(|_| Error::Corruption("Catalog FK count overflow".into()))?;
            if num_fks > rem(pos) {
                return Err(Error::Corruption("Catalog FK count exceeds buffer".into()));
            }
            let mut foreign_keys = Vec::with_capacity(num_fks);
            for _ in 0..num_fks {
                foreign_keys.push(read_foreign_key(buf, &mut pos)?);
            }
            let num_pages = usize::try_from(read_uvarint(buf, &mut pos)?)
                .map_err(|_| Error::Corruption("Catalog page count overflow".into()))?;
            if num_pages > rem(pos) {
                return Err(Error::Corruption("Catalog page count exceeds buffer".into()));
            }
            let mut pages = Vec::with_capacity(num_pages);
            for _ in 0..num_pages {
                pages.push(PageMeta::read_binary(buf, &mut pos)?.into());
            }
            tables.push(TableEntry {
                schema: TableSchema {
                    id,
                    name,
                    columns,
                    next_rowid,
                    cluster_by,
                    check_constraints,
                    foreign_keys,
                },
                pages,
            }.into());
        }
        let num_indexes = usize::try_from(read_uvarint(buf, &mut pos)?)
            .map_err(|_| Error::Corruption("Catalog index count overflow".into()))?;
        if num_indexes > rem(pos) {
            return Err(Error::Corruption("Catalog index count exceeds buffer".into()));
        }
        let mut indexes = Vec::with_capacity(num_indexes);
        for _ in 0..num_indexes {
            indexes.push(IndexEntry::read_binary(buf, &mut pos)?.into());
        }
        Ok(Catalog { tables, indexes })
    }

    pub fn deserialize_versioned(buf: &[u8], format_version: u32) -> Result<Self> {
        let mut cat = match format_version {
            FORMAT_VERSION_V4 => Self::deserialize_v4(buf)?,
            FORMAT_VERSION_V5 => Self::deserialize_v5(buf)?,
            other => {
                return Err(Error::Schema(format!(
                    "Unsupported catalog format version v{}",
                    other
                )));
            }
        };
        if format_version < FORMAT_VERSION {
            migrate_catalog_forward(&mut cat, format_version, FORMAT_VERSION)?;
        }
        Ok(cat)
    }

    pub fn deserialize(buf: &[u8]) -> Result<Self> {
        Self::deserialize_v5(buf)
    }
}

pub struct StorageFile {
    file: Option<File>,
    pub path: PathBuf,
    pub superblock: Superblock,
    active_slot: u8,
    read_only: bool,
    pub migrated_from_version: Option<u32>,
    /// A storage error left this handle out of step with the file. Writes need a reopen.
    pub(crate) stopped: bool,
}

/// Reads a PAX-v4 page header from any caller-owned `File` handle (used by parallel workers).
pub fn read_pax_header_from_file(file: &mut File, meta: &PageMeta) -> Result<(u64, PaxHeader)> {
    if meta.stored_len < 8 {
        return Err(Error::Corruption(
            "PAX-v4 page smaller than 8-byte header".into(),
        ));
    }
    file.seek(SeekFrom::Start(meta.offset))?;
    let mut prefix = [0u8; 8];
    file.read_exact(&mut prefix)?;
    let hlen = u32::from_le_bytes(prefix[0..4].try_into().unwrap()) as usize;
    let hcrc = u32::from_le_bytes(prefix[4..8].try_into().unwrap());
    let header_total = 8usize
        .checked_add(hlen)
        .ok_or_else(|| Error::Corruption("PAX-v4 header length overflow".into()))?;
    if header_total > meta.stored_len as usize {
        return Err(Error::Corruption(
            "PAX-v4 header length exceeds page bounds".into(),
        ));
    }
    let mut hbytes = vec![0u8; hlen];
    file.read_exact(&mut hbytes)?;
    if crc32fast::hash(&hbytes) != hcrc {
        return Err(Error::Corruption("PAX-v4 header CRC32 mismatch".into()));
    }
    let header = PaxHeader::parse_bytes(&hbytes)?;
    if header.row_count != meta.row_count as usize {
        return Err(Error::Corruption(format!(
            "PAX-v4 header row_count ({}) does not match PageMeta ({})",
            header.row_count, meta.row_count
        )));
    }
    Ok((meta.offset + header_total as u64, header))
}

fn validate_chunk_in_page(
    meta: &PageMeta,
    data_base: u64,
    rel_offset: u32,
    stored_len: u32,
) -> Result<u64> {
    let page_end = meta
        .offset
        .checked_add(meta.stored_len as u64)
        .ok_or_else(|| Error::Corruption("PAX page offset overflow".into()))?;
    let start = data_base
        .checked_add(rel_offset as u64)
        .ok_or_else(|| Error::Corruption("PAX chunk offset overflow".into()))?;
    let end = start
        .checked_add(stored_len as u64)
        .ok_or_else(|| Error::Corruption("PAX chunk end overflow".into()))?;
    if end > page_end {
        return Err(Error::Corruption(
            "PAX-v4 column chunk exceeds page bounds".into(),
        ));
    }
    Ok(start)
}

/// Reads and decodes a full or projected PAX page from any caller-owned `File` handle.
pub fn read_pax_page_from_file(
    file: &mut File,
    schema: &TableSchema,
    meta: &PageMeta,
    needed_cols: Option<&[bool]>,
) -> Result<Vec<Row>> {
    file.seek(SeekFrom::Start(meta.offset))?;
    let mut stored = vec![0u8; meta.stored_len as usize];
    file.read_exact(&mut stored)?;
    decode_pax_page(
        schema,
        &stored,
        meta.compression,
        meta.raw_pax_len,
        meta.crc32,
        needed_cols,
    )
}

/// Reads only needed column chunks directly into typed `ColumnBatch` from any `File` handle.
pub fn read_pax_batch_from_file(
    file: &mut File,
    schema: &TableSchema,
    meta: &PageMeta,
    needed_cols: &[bool],
    need_rowids: bool,
) -> Result<ColumnBatch> {
    let header = read_pax_header_from_file(file, meta)?;
    decode_batch(schema, meta, needed_cols, need_rowids, &NO_BUFFERS, |col| {
        Ok(Arc::new(read_chunk(file, meta, &header, col)?))
    })
}

/// Reads and decompresses a column chunk, or the rowids for `None`. The result is empty for a
/// column that the page does not store, and no stored chunk is empty.
fn read_chunk(
    file: &mut File,
    meta: &PageMeta,
    (data_base, header): &(u64, PaxHeader),
    col: Option<usize>,
) -> Result<Vec<u8>> {
    let chunk = match col {
        None => &header.rowids_chunk,
        Some(col) if col >= header.stored_col_count => return Ok(Vec::new()),
        Some(col) => &header.col_chunks[col],
    };
    let off = validate_chunk_in_page(meta, *data_base, chunk.rel_offset, chunk.stored_len)?;
    file.seek(SeekFrom::Start(off))?;
    let mut buf = vec![0u8; chunk.stored_len as usize];
    file.read_exact(&mut buf)?;
    if let Cow::Owned(raw) = unpack_chunk(&buf, chunk, col.is_none())? {
        return Ok(raw);
    }
    Ok(buf)
}

/// `chunk` returns what `read_chunk` does.
fn decode_batch(
    schema: &TableSchema,
    meta: &PageMeta,
    needed_cols: &[bool],
    need_rowids: bool,
    buffers: &Buffers,
    mut chunk: impl FnMut(Option<usize>) -> Result<Arc<Vec<u8>>>,
) -> Result<ColumnBatch> {
    let row_count = meta.row_count as usize;
    let needed = |col: usize| needed_cols.get(col).copied().unwrap_or(false);
    let int_pk_col = schema.integer_pk_col();
    let mut rowids = if need_rowids || int_pk_col.is_some_and(needed) {
        decode_i64_stream(&chunk(None)?, &mut 0, row_count)?
    } else {
        Vec::new()
    };

    let mut columns: Vec<Option<ColumnVector>> = vec![None; schema.columns.len()];
    for (c_idx, col_def) in schema.columns.iter().enumerate().filter(|&(c_idx, _)| needed(c_idx)) {
        columns[c_idx] = Some(if Some(c_idx) == int_pk_col {
            let data = if need_rowids { rowids.clone() } else { std::mem::take(&mut rowids) };
            ColumnVector::Int64 { data, valid: None }
        } else {
            let raw = chunk(Some(c_idx))?;
            if raw.is_empty() {
                ColumnVector::filled(col_def.col_type, col_def.default_value.as_ref(), row_count)
            } else {
                decode_column_with(col_def.col_type, &raw, &mut 0, row_count, buffers)?
            }
        });
    }
    Ok(ColumnBatch { row_count, rowids, columns })
}

/// Reads pages for one worker of a scan. It opens the file for the first chunk that is not in the
/// cache.
pub(crate) struct PageReader<'a> {
    path: &'a Path,
    chunks: &'a ChunkCache,
    buffers: &'a Buffers,
    file: Option<File>,
}

impl<'a> PageReader<'a> {
    pub(crate) fn new(path: &'a Path, cache: &'a PageCache) -> Self {
        PageReader { path, chunks: &cache.chunks, buffers: &cache.buffers, file: None }
    }

    fn file(&mut self) -> Result<&mut File> {
        if self.file.is_none() {
            self.file = Some(File::open(self.path)?);
        }
        Ok(self.file.as_mut().unwrap())
    }

    /// `encoding::has_fraction` for a REAL column, or false if its chunk is not in the cache.
    pub(crate) fn has_fraction(&self, meta: &PageMeta, col: usize) -> bool {
        let chunk = self.chunks.get(&(meta.page_id, meta.crc32, Some(col)));
        chunk.is_some_and(|chunk| crate::encoding::has_fraction(&chunk, meta.row_count as usize))
    }

    pub(crate) fn rows(
        &mut self,
        schema: &TableSchema,
        meta: &PageMeta,
        needed_cols: Option<&[bool]>,
    ) -> Result<Vec<Row>> {
        read_pax_page_from_file(self.file()?, schema, meta, needed_cols)
    }

    pub(crate) fn batch(
        &mut self,
        schema: &TableSchema,
        meta: &PageMeta,
        needed_cols: &[bool],
        need_rowids: bool,
    ) -> Result<ColumnBatch> {
        let mut header = None;
        decode_batch(schema, meta, needed_cols, need_rowids, self.buffers, |col| {
            // A page that another one replaced has another CRC32.
            let key = (meta.page_id, meta.crc32, col);
            if let Some(chunk) = self.chunks.get(&key) {
                return Ok(chunk);
            }
            let file = self.file()?;
            if header.is_none() {
                header = Some(read_pax_header_from_file(file, meta)?);
            }
            let chunk = Arc::new(read_chunk(file, meta, header.as_ref().unwrap(), col)?);
            self.chunks.insert(key, Arc::clone(&chunk));
            Ok(chunk)
        })
    }
}

impl StorageFile {
    fn ensure_file_mut(&mut self) -> Result<&mut File> {
        if self.file.is_none() {
            if self.stopped {
                return Err(self.stopped_error());
            }
            let f = if self.read_only {
                OpenOptions::new().read(true).open(&self.path)?
            } else {
                OpenOptions::new().read(true).write(true).open(&self.path)?
            };
            self.file = Some(f);
        }
        Ok(self.file.as_mut().unwrap())
    }

    pub(crate) fn stopped_error(&self) -> Error {
        Error::Io(std::io::Error::other(format!(
            "a storage error stopped this handle, reopen '{}'",
            self.path.display()
        )))
    }

    /// Closes the underlying OS file handle while idle (reopened lazily on next I/O).
    /// Used on Windows by `SharedDatabase` so peer cross-process `VACUUM` can replace `.sqdb` atomically.
    pub fn close_idle_handle(&mut self) {
        let _ = self.file.take();
    }

    /// Opens a lightweight read-only data handle using an already-known `Superblock`,
    /// avoiding a redundant catalog read/decompression on MVCC snapshot open.
    pub fn open_data_handle_readonly(path: &Path, superblock: Superblock) -> Result<Self> {
        let file = OpenOptions::new().read(true).open(path)?;
        Ok(StorageFile {
            file: Some(file),
            path: path.to_path_buf(),
            superblock,
            active_slot: 0,
            read_only: true,
            migrated_from_version: None,
            stopped: false,
        })
    }

    /// Reads raw bytes. The caller checks `len` against the file length first.
    pub(crate) fn read_raw(&mut self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let f = self.ensure_file_mut()?;
        f.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; len];
        f.read_exact(&mut buf)?;
        Ok(buf)
    }

    /// Copies `len` stored bytes of `from` to the end of this file and returns their new offset.
    /// The bytes must match `crc32`, so a copy never spreads damage.
    pub(crate) fn append_copy(
        &mut self,
        from: &mut File,
        offset: u64,
        len: u32,
        crc32: u32,
    ) -> Result<u64> {
        from.seek(SeekFrom::Start(offset))?;
        let mut stored = vec![0u8; len as usize];
        from.read_exact(&mut stored)?;
        if crc32fast::hash(&stored) != crc32 {
            return Err(Error::Corruption(format!("CRC32 mismatch at offset {}", offset)));
        }
        let to = self.superblock.data_end_offset.max(DATA_START_OFFSET);
        let f = self.ensure_file_mut()?;
        f.seek(SeekFrom::Start(to))?;
        fault::write_all(Point::PageWrite, f, &stored)?;
        self.superblock.data_end_offset = to + len as u64;
        Ok(to)
    }

    /// Reads one stored chunk of a page. `data_base` comes from `read_pax_header`.
    pub(crate) fn read_chunk(
        &mut self,
        meta: &PageMeta,
        data_base: u64,
        cm: &ColumnChunkMeta,
    ) -> Result<Vec<u8>> {
        let off = validate_chunk_in_page(meta, data_base, cm.rel_offset, cm.stored_len)?;
        let f = self.ensure_file_mut()?;
        f.seek(SeekFrom::Start(off))?;
        let mut buf = vec![0u8; cm.stored_len as usize];
        f.read_exact(&mut buf)?;
        Ok(buf)
    }

    pub fn open(path: &Path) -> Result<(Self, Catalog)> {
        Self::open_mode(path, false)
    }

    pub fn open_readonly(path: &Path) -> Result<(Self, Catalog)> {
        Self::open_mode(path, true)
    }

    /// Creates a fresh truncated temp file for `VACUUM` starting cleanly at `DATA_START_OFFSET`
    /// without writing an empty placeholder catalog.
    pub fn create_temp_for_vacuum(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        Ok(StorageFile {
            file: Some(file),
            path: path.to_path_buf(),
            superblock: Superblock::empty(),
            active_slot: 0,
            read_only: false,
            migrated_from_version: None,
            stopped: false,
        })
    }

    /// Mirrors the current superblock into both A/B slots (used at the end of `VACUUM` so both
    /// slots hold the compacted generation immediately).
    pub fn mirror_superblock_both_slots(&mut self) -> Result<()> {
        if self.read_only {
            return Err(Error::Sql("Database is opened read-only".into()));
        }
        let sb_bytes = self.superblock.serialize();
        let f = self.ensure_file_mut()?;
        f.seek(SeekFrom::Start(0))?;
        fault::write_all(Point::HeaderWrite, f, &[sb_bytes, sb_bytes].concat())?;
        fault::step(Point::HeaderSync, || f.sync_all())?;
        self.active_slot = 0;
        Ok(())
    }

    /// Reads only the two 512-byte A/B superblocks to check the latest committed generation on disk.
    pub fn read_latest_generation(path: &Path) -> Result<u64> {
        let mut f = OpenOptions::new().read(true).open(path)?;
        let len = f.metadata()?.len();
        if len == 0 {
            return Ok(0);
        }
        if len < DATA_START_OFFSET {
            return Err(Error::Corruption(format!(
                "Database file is truncated ({} bytes, minimum header is {} bytes)",
                len, DATA_START_OFFSET
            )));
        }
        let mut buf_a = [0u8; SUPERBLOCK_SIZE as usize];
        let mut buf_b = [0u8; SUPERBLOCK_SIZE as usize];
        f.read_exact(&mut buf_a)?;
        f.read_exact(&mut buf_b)?;
        let slot_a = Superblock::inspect_slot_in_bounds(&buf_a, len);
        let slot_b = Superblock::inspect_slot_in_bounds(&buf_b, len);
        match (slot_a, slot_b) {
            (SuperblockSlot::Valid(a), SuperblockSlot::Valid(b)) => {
                Ok(a.generation.max(b.generation))
            }
            (SuperblockSlot::Valid(a), SuperblockSlot::Invalid) => Ok(a.generation),
            (SuperblockSlot::Invalid, SuperblockSlot::Valid(b)) => Ok(b.generation),
            (
                SuperblockSlot::Valid(a),
                SuperblockSlot::Unsupported { generation, err },
            ) => {
                if generation > a.generation {
                    return Err(err);
                }
                Ok(a.generation)
            }
            (
                SuperblockSlot::Unsupported { generation, err },
                SuperblockSlot::Valid(b),
            ) => {
                if generation > b.generation {
                    return Err(err);
                }
                Ok(b.generation)
            }
            (SuperblockSlot::Unsupported { err, .. }, _)
            | (_, SuperblockSlot::Unsupported { err, .. }) => Err(err),
            (SuperblockSlot::Invalid, SuperblockSlot::Invalid) => Err(Error::Corruption(
                "Both A/B superblocks are missing or corrupted".into(),
            )),
        }
    }

    fn open_mode(path: &Path, read_only: bool) -> Result<(Self, Catalog)> {
        let existed = path.exists();
        let file = if read_only {
            OpenOptions::new().read(true).open(path)?
        } else {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?
        };

        let mut file_len = file.metadata()?.len();
        if !read_only && file_len > 0 && file_len < DATA_START_OFFSET {
            // Creation wrote part of the empty header. Nothing was committed yet.
            let mut head = Vec::new();
            (&file).read_to_end(&mut head)?;
            let empty = Superblock::empty().serialize();
            if [empty, empty].concat().starts_with(&head) {
                file.set_len(0)?;
                file_len = 0;
            }
        }
        if file_len == 0 {
            if read_only {
                return Err(Error::Corruption(
                    "Database file is empty or too small to open read-only".into(),
                ));
            }
            let mut sf = StorageFile {
                file: Some(file),
                path: path.to_path_buf(),
                superblock: Superblock::empty(),
                active_slot: 0,
                read_only: false,
                migrated_from_version: None,
                stopped: false,
            };
            // Valid empty superblocks first, so a process that dies during the first catalog
            // commit leaves a file that opens as an empty database.
            if let Err(e) = sf.mirror_superblock_both_slots() {
                let _ = sf.ensure_file_mut()?.set_len(0);
                return Err(e);
            }
            let cat = Catalog::default();
            sf.commit_catalog(&cat, CompressionProfile::Balanced)?;
            if !existed {
                crate::lock::sync_parent_dir(path);
            }
            return Ok((sf, cat));
        }
        if file_len < DATA_START_OFFSET {
            return Err(Error::Corruption(format!(
                "Database file is truncated or corrupted ({} bytes, minimum header is {} bytes)",
                file_len, DATA_START_OFFSET
            )));
        }

        let mut sf = StorageFile {
            file: Some(file),
            path: path.to_path_buf(),
            superblock: Superblock::empty(),
            active_slot: 0,
            read_only,
            migrated_from_version: None,
            stopped: false,
        };

        let mut buf_a = [0u8; SUPERBLOCK_SIZE as usize];
        let mut buf_b = [0u8; SUPERBLOCK_SIZE as usize];
        {
            let f = sf.ensure_file_mut()?;
            f.seek(SeekFrom::Start(0))?;
            f.read_exact(&mut buf_a)?;
            f.read_exact(&mut buf_b)?;
        }

        let slot_a = Superblock::inspect_slot_in_bounds(&buf_a, file_len);
        let slot_b = Superblock::inspect_slot_in_bounds(&buf_b, file_len);

        // Build ordered candidate list (newest valid slot first, fallback to older valid slot if
        // the newer slot's catalog payload is corrupted on disk).
        let mut candidates: Vec<(Superblock, u8)> = Vec::with_capacity(2);
        match (slot_a, slot_b) {
            (SuperblockSlot::Valid(a), SuperblockSlot::Valid(b)) => {
                if b.generation > a.generation {
                    candidates.push((b, 1u8));
                    candidates.push((a, 0u8));
                } else {
                    candidates.push((a, 0u8));
                    candidates.push((b, 1u8));
                }
            }
            (SuperblockSlot::Valid(a), SuperblockSlot::Invalid) => candidates.push((a, 0u8)),
            (SuperblockSlot::Invalid, SuperblockSlot::Valid(b)) => candidates.push((b, 1u8)),
            (
                SuperblockSlot::Valid(a),
                SuperblockSlot::Unsupported { generation, err },
            ) => {
                if generation > a.generation {
                    return Err(err);
                }
                candidates.push((a, 0u8));
            }
            (
                SuperblockSlot::Unsupported { generation, err },
                SuperblockSlot::Valid(b),
            ) => {
                if generation > b.generation {
                    return Err(err);
                }
                candidates.push((b, 1u8));
            }
            (SuperblockSlot::Unsupported { err, .. }, _)
            | (_, SuperblockSlot::Unsupported { err, .. }) => return Err(err),
            (SuperblockSlot::Invalid, SuperblockSlot::Invalid) => {
                return Err(Error::Corruption(
                    "Both A/B superblocks are missing or corrupted (or incompatible format version)"
                        .into(),
                ));
            }
        }

        let mut last_err: Option<Error> = None;
        for (sb, slot) in candidates {
            let loaded_version = sb.version;
            sf.superblock = sb;
            sf.active_slot = slot;
            sf.migrated_from_version = if loaded_version < FORMAT_VERSION {
                Some(loaded_version)
            } else {
                None
            };

            let cat_res = if sf.superblock.catalog_stored_len == 0 {
                Ok(Catalog::default())
            } else {
                sf.read_catalog_versioned(loaded_version)
            };
            match cat_res {
                Ok(catalog) => return Ok((sf, catalog)),
                // The bytes match their CRC32, so this catalog is intact and holds a tag this
                // version does not know. The older generation would hide committed rows.
                Err(e) if sf.read_stored_catalog().is_ok() => return Err(e),
                Err(e) => last_err = Some(e),
            }
        }

        Err(last_err.unwrap_or_else(|| {
            Error::Corruption("Failed to load catalog from A/B superblocks".into())
        }))
    }

    pub(crate) fn read_catalog_versioned(&mut self, format_version: u32) -> Result<Catalog> {
        let stored = self.read_stored_catalog()?;
        let sb = &self.superblock;
        let raw = decompress_bytes(&stored, sb.catalog_algo, sb.catalog_raw_len as usize)?;
        Catalog::deserialize_versioned(&raw, format_version)
    }

    fn read_stored_catalog(&mut self) -> Result<Vec<u8>> {
        let sb = self.superblock.clone();
        let f = self.ensure_file_mut()?;
        f.seek(SeekFrom::Start(sb.catalog_offset))?;
        let mut stored = vec![0u8; sb.catalog_stored_len as usize];
        f.read_exact(&mut stored)?;
        let actual_crc = crc32fast::hash(&stored);
        if actual_crc != sb.catalog_crc32 {
            return Err(Error::Corruption(format!(
                "Catalog CRC32 mismatch: expected {:08x}, got {:08x}",
                sb.catalog_crc32, actual_crc
            )));
        }
        Ok(stored)
    }

    pub fn write_encoded_pax_page(&mut self, encoded: EncodedPaxPage) -> Result<PageMeta> {
        if self.read_only {
            return Err(Error::Sql("Database is opened read-only".into()));
        }
        let stored_len = u32::try_from(encoded.stored_bytes.len())
            .map_err(|_| Error::InvalidData("PAX page stored size exceeds 4 GiB".into()))?;
        let offset = self.superblock.data_end_offset.max(DATA_START_OFFSET);
        let f = self.ensure_file_mut()?;
        f.seek(SeekFrom::Start(offset))?;
        fault::write_all(Point::PageWrite, f, &encoded.stored_bytes)?;

        let page_id = self.superblock.next_page_id;
        self.superblock.next_page_id += 1;
        self.superblock.data_end_offset = offset + stored_len as u64;

        Ok(PageMeta {
            page_id,
            offset,
            stored_len,
            raw_pax_len: encoded.raw_pax_len,
            compression: encoded.compression,
            crc32: encoded.crc32,
            row_count: encoded.row_count,
            min_rowid: encoded.min_rowid,
            max_rowid: encoded.max_rowid,
            zone_maps: encoded.zone_maps,
            blooms: encoded.blooms,
            deleted_slots: Vec::new(),
        })
    }

    pub fn write_pax_page(
        &mut self,
        schema: &TableSchema,
        rows: &[Row],
        profile: CompressionProfile,
    ) -> Result<PageMeta> {
        if self.read_only {
            return Err(Error::Sql("Database is opened read-only".into()));
        }
        let encoded = encode_pax_page(schema, rows, profile)?;
        self.write_encoded_pax_page(encoded)
    }

    pub fn read_pax_page(
        &mut self,
        schema: &TableSchema,
        meta: &PageMeta,
        needed_cols: Option<&[bool]>,
    ) -> Result<Vec<Row>> {
        let f = self.ensure_file_mut()?;
        read_pax_page_from_file(f, schema, meta, needed_cols)
    }

    pub fn read_pax_header(&mut self, meta: &PageMeta) -> Result<(u64, PaxHeader)> {
        let f = self.ensure_file_mut()?;
        read_pax_header_from_file(f, meta)
    }

    pub fn read_pax_column(
        &mut self,
        schema: &TableSchema,
        meta: &PageMeta,
        col_idx: Option<usize>,
    ) -> Result<ColumnVector> {
        let (data_base, header) = self.read_pax_header(meta)?;
        let int_pk_col = schema.integer_pk_col();

        if col_idx.is_none() || col_idx == int_pk_col {
            let rc = &header.rowids_chunk;
            let off = validate_chunk_in_page(meta, data_base, rc.rel_offset, rc.stored_len)?;
            let f = self.ensure_file_mut()?;
            f.seek(SeekFrom::Start(off))?;
            let mut buf = vec![0u8; rc.stored_len as usize];
            f.read_exact(&mut buf)?;
            let rowids = decode_rowids_chunk(&buf, rc, header.row_count)?;
            return Ok(ColumnVector::Int64 {
                data: rowids,
                valid: None,
            });
        }

        let ci = col_idx.unwrap();
        let col_def = schema.columns.get(ci).ok_or_else(|| {
            Error::Corruption(format!("Column index {} out of bounds for table '{}'", ci, schema.name))
        })?;
        if ci >= header.stored_col_count {
            return Ok(ColumnVector::filled(
                col_def.col_type,
                col_def.default_value.as_ref(),
                header.row_count,
            ));
        }
        let cm = &header.col_chunks[ci];
        let off = validate_chunk_in_page(meta, data_base, cm.rel_offset, cm.stored_len)?;
        let f = self.ensure_file_mut()?;
        f.seek(SeekFrom::Start(off))?;
        let mut buf = vec![0u8; cm.stored_len as usize];
        f.read_exact(&mut buf)?;
        decode_column_chunk_vector(col_def.col_type, &buf, cm, header.row_count)
    }

    pub fn read_pax_batch(
        &mut self,
        schema: &TableSchema,
        meta: &PageMeta,
        needed_cols: &[bool],
        need_rowids: bool,
    ) -> Result<ColumnBatch> {
        let f = self.ensure_file_mut()?;
        read_pax_batch_from_file(f, schema, meta, needed_cols, need_rowids)
    }

    /// Appends a sorted, compressed on-disk hash index leaf block.
    pub fn write_index_block(
        &mut self,
        entries: &[(u64, u64, u32)],
        profile: CompressionProfile,
    ) -> Result<IndexBlockMeta> {
        if self.read_only {
            return Err(Error::Sql("Database is opened read-only".into()));
        }
        let min_hash = entries.first().map(|e| e.0).unwrap_or(0);
        let max_hash = entries.last().map(|e| e.0).unwrap_or(0);
        let (stored, raw_len, compression, crc32) = encode_index_block(entries, profile)?;
        let stored_len = u32::try_from(stored.len())
            .map_err(|_| Error::InvalidData("Hash index block exceeds 4 GiB".into()))?;
        let offset = self.superblock.data_end_offset.max(DATA_START_OFFSET);
        let f = self.ensure_file_mut()?;
        f.seek(SeekFrom::Start(offset))?;
        fault::write_all(Point::PageWrite, f, &stored)?;
        self.superblock.data_end_offset = offset + stored_len as u64;

        Ok(IndexBlockMeta {
            min_hash,
            max_hash,
            offset,
            stored_len,
            raw_len,
            compression,
            crc32,
            entry_count: entries.len() as u32,
        })
    }

    pub fn read_index_block(&mut self, meta: &IndexBlockMeta) -> Result<Vec<(u64, u64, u32)>> {
        let f = self.ensure_file_mut()?;
        f.seek(SeekFrom::Start(meta.offset))?;
        let mut stored = vec![0u8; meta.stored_len as usize];
        f.read_exact(&mut stored)?;
        decode_index_block(&stored, meta.compression, meta.raw_len, meta.crc32)
    }

    /// Appends a sorted, front-coded compressed on-disk B-tree index leaf block.
    pub fn write_btree_index_block(
        &mut self,
        entries: &[BTreeLeafEntry],
        key_cols: usize,
        profile: CompressionProfile,
    ) -> Result<BTreeBlockMeta> {
        if self.read_only {
            return Err(Error::Sql("Database is opened read-only".into()));
        }
        let min_key = entries
            .first()
            .map(|e| e.0.clone())
            .unwrap_or_default();
        let max_key = entries
            .last()
            .map(|e| e.0.clone())
            .unwrap_or_default();
        let (stored, raw_len, compression, crc32) =
            encode_btree_block(entries, key_cols, profile)?;
        let stored_len = u32::try_from(stored.len())
            .map_err(|_| Error::InvalidData("B-tree index block exceeds 4 GiB".into()))?;
        let offset = self.superblock.data_end_offset.max(DATA_START_OFFSET);
        let f = self.ensure_file_mut()?;
        f.seek(SeekFrom::Start(offset))?;
        fault::write_all(Point::PageWrite, f, &stored)?;
        self.superblock.data_end_offset = offset + stored_len as u64;

        Ok(BTreeBlockMeta {
            min_key,
            max_key,
            offset,
            stored_len,
            raw_len,
            compression,
            crc32,
            entry_count: entries.len() as u32,
        })
    }

    pub fn read_btree_index_block(&mut self, meta: &BTreeBlockMeta) -> Result<Vec<BTreeLeafEntry>> {
        let stored = self.read_raw(meta.offset, meta.stored_len as usize)?;
        decode_btree_block(&stored, meta.compression, meta.raw_len, meta.crc32)
    }

    /// Like `read_btree_index_block`, but decodes the entries when a lookup needs them.
    pub(crate) fn open_btree_index_block(&mut self, meta: &BTreeBlockMeta) -> Result<BTreeBlock> {
        let stored = self.read_raw(meta.offset, meta.stored_len as usize)?;
        BTreeBlock::open(stored, meta.compression, meta.raw_len, meta.crc32)
    }

    /// Writes a v4-format superblock + catalog snapshot (for format migration verification).
    pub fn commit_catalog_v4_for_test(
        &mut self,
        catalog: &Catalog,
        profile: CompressionProfile,
    ) -> Result<()> {
        if self.read_only {
            return Err(Error::Sql("Database is opened read-only".into()));
        }
        let raw_cat = catalog.serialize_v4();
        let (algo, stored_cat) = compress_bytes(&raw_cat, profile)?;
        let crc = crc32fast::hash(&stored_cat);
        let stored_len = u32::try_from(stored_cat.len())
            .map_err(|_| Error::InvalidData("Catalog exceeds 4 GiB".into()))?;
        let raw_len = u32::try_from(raw_cat.len())
            .map_err(|_| Error::InvalidData("Raw catalog exceeds 4 GiB".into()))?;

        let cat_offset = self.superblock.data_end_offset.max(DATA_START_OFFSET);
        let new_end = cat_offset + stored_len as u64;
        {
            let f = self.ensure_file_mut()?;
            f.seek(SeekFrom::Start(cat_offset))?;
            f.write_all(&stored_cat)?;
            f.set_len(new_end)?;
            f.sync_data()?;
        }

        self.superblock.version = FORMAT_VERSION_V4;
        self.superblock.generation += 1;
        self.superblock.catalog_offset = cat_offset;
        self.superblock.catalog_stored_len = stored_len;
        self.superblock.catalog_raw_len = raw_len;
        self.superblock.catalog_algo = algo;
        self.superblock.catalog_crc32 = crc;
        self.superblock.data_end_offset = new_end;

        let sb_bytes = self.superblock.serialize();
        {
            let f = self.ensure_file_mut()?;
            f.seek(SeekFrom::Start(0))?;
            f.write_all(&sb_bytes)?;
            f.seek(SeekFrom::Start(SUPERBLOCK_SIZE))?;
            f.write_all(&sb_bytes)?;
            f.sync_data()?;
        }
        self.active_slot = 0;
        Ok(())
    }

    pub fn commit_catalog(
        &mut self,
        catalog: &Catalog,
        profile: CompressionProfile,
    ) -> Result<()> {
        if self.read_only {
            return Err(Error::Sql("Database is opened read-only".into()));
        }
        let raw_cat = catalog.serialize();
        // Catalog commits happen once per checkpoint or vacuum, so use Brotli quality 6
        // for Balanced/Max profiles to shrink zone maps and page metadata further.
        let cat_profile = match profile {
            CompressionProfile::Balanced => CompressionProfile::Max,
            other => other,
        };
        let (algo, stored_cat) = compress_bytes(&raw_cat, cat_profile)?;
        let crc = crc32fast::hash(&stored_cat);
        let stored_len = u32::try_from(stored_cat.len())
            .map_err(|_| Error::InvalidData("Catalog exceeds 4 GiB".into()))?;
        let raw_len = u32::try_from(raw_cat.len())
            .map_err(|_| Error::InvalidData("Raw catalog exceeds 4 GiB".into()))?;

        let cat_offset = self.superblock.data_end_offset.max(DATA_START_OFFSET);
        let new_end = cat_offset + stored_len as u64;
        {
            let f = self.ensure_file_mut()?;
            f.seek(SeekFrom::Start(cat_offset))?;
            fault::write_all(Point::CatalogWrite, f, &stored_cat)?;
            f.set_len(new_end)?;
            fault::sync(Point::CatalogSync, f)?;
        }

        let next = Superblock {
            version: FORMAT_VERSION,
            generation: self.superblock.generation + 1,
            catalog_offset: cat_offset,
            catalog_stored_len: stored_len,
            catalog_raw_len: raw_len,
            catalog_algo: algo,
            catalog_crc32: crc,
            // Advance data_end_offset past this catalog so the next checkpoint never overwrites
            // the previous valid superblock's catalog before the new superblock is durable.
            data_end_offset: new_end,
            ..self.superblock.clone()
        };

        let next_slot = if self.active_slot == 0 { 1 } else { 0 };
        let slot_offset = (next_slot as u64) * SUPERBLOCK_SIZE;
        let sb_bytes = next.serialize();
        let f = self.ensure_file_mut()?;
        let mut previous = [0u8; SUPERBLOCK_SIZE as usize];
        f.seek(SeekFrom::Start(slot_offset))?;
        f.read_exact(&mut previous)?;
        f.seek(SeekFrom::Start(slot_offset))?;
        let published = fault::write_all(Point::SuperblockWrite, f, &sb_bytes)
            .and_then(|_| fault::sync(Point::SuperblockSync, f));
        if let Err(e) = published {
            // The new superblock may already be readable. Commits that follow carry the old
            // generation, and recovery would skip them, so put the old bytes back.
            let restored = f
                .seek(SeekFrom::Start(slot_offset))
                .and_then(|_| fault::write_all(Point::SuperblockRestore, f, &previous))
                .and_then(|_| fault::sync(Point::SuperblockRestore, f));
            if restored.is_err() {
                self.stopped = true;
            }
            return Err(Error::Io(e));
        }
        self.superblock = next;
        self.active_slot = next_slot;
        if self.migrated_from_version.take().is_some() {
            // v0.4 skips superblocks it does not know and would open the old one, so replace it.
            // The upgrade is already durable, and the next checkpoint rewrites this slot.
            let _ = self.mirror_superblock_both_slots();
        }
        Ok(())
    }

    pub fn sync_all(&mut self) -> Result<()> {
        self.ensure_file_mut()?.sync_all()?;
        Ok(())
    }

    /// Closes this file handle, atomically replaces `self.path` with `tmp_path`,
    /// and reopens the compacted database file.
    pub fn replace_from_temp(&mut self, tmp_path: &Path) -> Result<Catalog> {
        if self.read_only {
            return Err(Error::Sql("Database is opened read-only".into()));
        }
        // Release the handle to `self.path` before atomic rename/MoveFileExW (required on Windows).
        let _ = self.file.take();
        let mut last_err: Option<std::io::Error> = None;
        for attempt in 0..8 {
            match fault::step(Point::VacuumReplace, || {
                crate::lock::atomic_replace_file(tmp_path, &self.path)
            }) {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(e) => {
                    #[cfg(windows)]
                    let retryable = matches!(e.raw_os_error(), Some(5) | Some(32));
                    #[cfg(not(windows))]
                    let retryable = false;
                    last_err = Some(e);
                    if retryable && attempt < 7 {
                        std::thread::sleep(std::time::Duration::from_millis(5 * (attempt + 1)));
                        continue;
                    }
                    break;
                }
            }
        }
        // A rename can report an error after it took effect, so look at the file.
        let replaced = last_err.is_none()
            || Self::read_latest_generation(&self.path)
                .is_ok_and(|g| g != self.superblock.generation);
        if let Some(e) = last_err.filter(|_| !replaced) {
            if let Ok(reopened) = OpenOptions::new().read(true).write(true).open(&self.path) {
                self.file = Some(reopened);
            }
            return Err(Error::Io(e));
        }
        // This handle still describes the old file until the reopen succeeds.
        self.stopped = true;
        fault::step(Point::VacuumReopen, || Ok(()))?;
        let (reopened, catalog) = Self::open(&self.path)?;
        *self = reopened;
        Ok(catalog)
    }

    pub fn file_len(&self) -> Result<u64> {
        if let Some(f) = self.file.as_ref() {
            Ok(f.metadata()?.len())
        } else {
            Ok(std::fs::metadata(&self.path)?.len())
        }
    }
}
