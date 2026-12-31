use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::cache::LruMap;
use crate::pax::{compress_bytes, decompress_bytes_cow, ChunkReader, CompressionAlgo, CompressionProfile};
use crate::types::{
    read_exact, read_slice, read_str, read_u8, read_uvarint, read_zigzag_varint, write_str,
    write_uvarint, write_zigzag_varint, Error, Result, Value,
};

pub const INDEX_BLOCK_ENTRIES: usize = 4096;

// ============================================================================
// Fast deterministic 64-bit value hashing (SplitMix64 + FNV-1a)
// ============================================================================

#[inline]
pub fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    splitmix64(h)
}

#[inline]
pub fn hash_i64(i: i64) -> u64 {
    splitmix64((i as u64) ^ 0x1111_2222_3333_4444)
}

#[inline]
pub fn hash_f64(f: f64) -> u64 {
    if f.is_nan() {
        return splitmix64(f64::NAN.to_bits() ^ 0x5555_6666_7777_8888);
    }
    if f.is_finite()
        && f.fract() == 0.0
        && f >= -9223372036854775808.0
        && f < 9223372036854775808.0
    {
        let iv = f as i64;
        if Value::Integer(iv).sql_cmp(&Value::Real(f)).is_eq() {
            return hash_i64(iv);
        }
    }
    let bits = if f == 0.0 { 0u64 } else { f.to_bits() };
    splitmix64(bits ^ 0x5555_6666_7777_8888)
}

#[inline]
pub fn hash_str(s: &str) -> u64 {
    fnv1a_64(s.as_bytes()) ^ 0xAAAA_BBBB_CCCC_DDDD
}

#[inline]
pub fn hash_blob(b: &[u8]) -> u64 {
    fnv1a_64(b) ^ 0xDDDD_EEEE_FFFF_1111
}

/// Deterministic 64-bit hash for any non-NULL SQL Value.
/// Numeric values that compare equal in SQL (e.g. Integer(5) and Real(5.0)) hash identically.
pub fn hash_value(val: &Value) -> Option<u64> {
    match val {
        Value::Null => None,
        Value::Integer(i) => Some(hash_i64(*i)),
        Value::Real(f) => Some(hash_f64(*f)),
        Value::Text(s) => Some(hash_str(s)),
        Value::Blob(b) => Some(hash_blob(b)),
    }
}

/// Deterministic 64-bit hash for a composite key tuple (returns None if any column is NULL).
pub fn hash_key_tuple(vals: &[Value]) -> Option<u64> {
    if vals.len() == 1 {
        return hash_value(&vals[0]);
    }
    let mut acc = 0x517c_c1b7_2722_0a95u64;
    for v in vals {
        let h = hash_value(v)?;
        acc = splitmix64(acc ^ h.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    }
    Some(acc)
}

// ============================================================================
// Composite Key Ordering & Range Bounds (for B-Tree Indexes)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IndexKind {
    Hash = 1,
    BTree = 2,
}

impl IndexKind {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(IndexKind::Hash),
            2 => Ok(IndexKind::BTree),
            _ => Err(Error::Corruption(format!("Unknown index kind tag: {}", v))),
        }
    }
}

#[derive(Debug, Clone)]
pub enum RangeBound {
    Unbounded,
    Included(Value),
    Excluded(Value),
}

/// Range/prefix scan specification for a composite B-tree index:
/// matches keys where `key[0..prefix_eq.len()] == prefix_eq` and
/// `key[prefix_eq.len()]` falls within `[range_lo, range_hi]`.
#[derive(Debug, Clone)]
pub struct BTreeScanSpec {
    pub prefix_eq: Vec<Value>,
    pub range_lo: RangeBound,
    pub range_hi: RangeBound,
}

#[inline]
pub fn cmp_key_tuple(a: &[Value], b: &[Value], desc: &[bool]) -> Ordering {
    let n = a.len().min(b.len());
    for i in 0..n {
        let o = a[i].sql_cmp(&b[i]);
        if o != Ordering::Equal {
            return if desc.get(i).copied().unwrap_or(false) {
                o.reverse()
            } else {
                o
            };
        }
    }
    a.len().cmp(&b.len())
}

fn spec_has_null_bound(spec: &BTreeScanSpec) -> bool {
    if spec.prefix_eq.iter().any(|v| v.is_null()) {
        return true;
    }
    matches!(&spec.range_lo, RangeBound::Included(v) | RangeBound::Excluded(v) if v.is_null())
        || matches!(&spec.range_hi, RangeBound::Included(v) | RangeBound::Excluded(v) if v.is_null())
}

/// Compares a stored key against the lower bound of a `BTreeScanSpec`.
/// Returns `Less` if `key` is strictly before the scan range, `Equal` or `Greater` if at/past start.
pub fn cmp_key_vs_spec_lo(key: &[Value], spec: &BTreeScanSpec, desc: &[bool]) -> Ordering {
    let plen = spec.prefix_eq.len();
    let cmp_len = plen.min(key.len());
    for i in 0..cmp_len {
        let mut o = key[i].sql_cmp(&spec.prefix_eq[i]);
        if desc.get(i).copied().unwrap_or(false) {
            o = o.reverse();
        }
        if o != Ordering::Equal {
            return o;
        }
    }
    if key.len() < plen {
        return Ordering::Less;
    }
    if plen >= key.len() {
        return Ordering::Equal;
    }
    let col_desc = desc.get(plen).copied().unwrap_or(false);
    // If the range column is stored DESC, the logical upper bound is the physical lower bound!
    let eff_lo = if col_desc {
        &spec.range_hi
    } else {
        &spec.range_lo
    };
    match eff_lo {
        RangeBound::Unbounded => Ordering::Equal,
        RangeBound::Included(bound) => {
            let mut o = key[plen].sql_cmp(bound);
            if col_desc {
                o = o.reverse();
            }
            if o == Ordering::Less {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        }
        RangeBound::Excluded(bound) => {
            let mut o = key[plen].sql_cmp(bound);
            if col_desc {
                o = o.reverse();
            }
            if o != Ordering::Greater {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        }
    }
}

/// Compares a stored key against the upper bound of a `BTreeScanSpec`.
/// Returns `Greater` if `key` is strictly past the scan range.
pub fn cmp_key_vs_spec_hi(key: &[Value], spec: &BTreeScanSpec, desc: &[bool]) -> Ordering {
    let plen = spec.prefix_eq.len();
    let cmp_len = plen.min(key.len());
    for i in 0..cmp_len {
        let mut o = key[i].sql_cmp(&spec.prefix_eq[i]);
        if desc.get(i).copied().unwrap_or(false) {
            o = o.reverse();
        }
        if o != Ordering::Equal {
            return o;
        }
    }
    if key.len() < plen {
        return Ordering::Less;
    }
    if plen >= key.len() {
        return Ordering::Equal;
    }
    let col_desc = desc.get(plen).copied().unwrap_or(false);
    let eff_hi = if col_desc {
        &spec.range_lo
    } else {
        &spec.range_hi
    };
    match eff_hi {
        RangeBound::Unbounded => Ordering::Equal,
        RangeBound::Included(bound) => {
            let mut o = key[plen].sql_cmp(bound);
            if col_desc {
                o = o.reverse();
            }
            if o == Ordering::Greater {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
        RangeBound::Excluded(bound) => {
            let mut o = key[plen].sql_cmp(bound);
            if col_desc {
                o = o.reverse();
            }
            if o != Ordering::Less {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
    }
}

#[inline]
fn key_passes_null_checks(key: &[Value], spec: &BTreeScanSpec) -> bool {
    let plen = spec.prefix_eq.len();
    if key.len() < plen || spec_has_null_bound(spec) {
        return false;
    }
    for v in &key[..plen] {
        if v.is_null() {
            return false;
        }
    }
    if plen < key.len()
        && (!matches!(spec.range_lo, RangeBound::Unbounded)
            || !matches!(spec.range_hi, RangeBound::Unbounded))
        && key[plen].is_null()
    {
        return false;
    }
    true
}

pub fn key_matches_spec(key: &[Value], spec: &BTreeScanSpec, desc: &[bool]) -> bool {
    // SQL NULLs never match equality or range predicates (=, <, <=, >, >=, BETWEEN)
    if !key_passes_null_checks(key, spec) {
        return false;
    }
    cmp_key_vs_spec_lo(key, spec, desc) != Ordering::Less
        && cmp_key_vs_spec_hi(key, spec, desc) != Ordering::Greater
}

// ============================================================================
// Per-Page Compact Adaptive Bloom Filter
// ============================================================================

/// Maximum value byte length eligible for per-page Bloom filters (matches ColumnZoneMap).
const BLOOM_MAX_VALUE_BYTES: usize = 64;
/// Default upper cap per column-page Bloom filter when no chunk budget is provided.
const BLOOM_DEFAULT_MAX_BYTES: usize = 8192;
/// Minimum byte budget floor so small pages keep low false-positive rates.
const BLOOM_MIN_BUDGET_BYTES: usize = 256;

#[derive(Debug, Clone)]
pub struct BloomFilter {
    pub num_hashes: u8,
    pub bits: Vec<u8>,
}

impl BloomFilter {
    pub fn build_for_column(values: &[Value]) -> Option<Self> {
        let refs: Vec<&Value> = values.iter().collect();
        Self::build_for_column_refs(&refs)
    }

    pub fn build_for_column_refs(values: &[&Value]) -> Option<Self> {
        Self::build_for_column_refs_budgeted(values, None)
    }

    /// Builds an adaptive per-page Bloom filter when equality pruning is likely to pay off.
    ///
    /// Skips columns where Bloom filters bloat the catalog with little pruning benefit:
    /// - values longer than 64 bytes (JSON payloads, articles, large blobs),
    /// - fewer than 16 distinct values or heavily repeated low-cardinality columns (`uniq * 32 < non_null`),
    /// - dense integer domains where >= 12.5% of `[min, max]` appears on the page (`span <= uniq * 8`),
    /// - columns where the byte budget cannot provide at least 2 bits per distinct value.
    pub fn build_for_column_refs_budgeted(
        values: &[&Value],
        max_bytes: Option<usize>,
    ) -> Option<Self> {
        let mut hashes = Vec::with_capacity(values.len());
        let mut all_int = true;
        let mut min_int = i64::MAX;
        let mut max_int = i64::MIN;

        for &v in values {
            match v {
                Value::Null => continue,
                Value::Integer(i) => {
                    if *i < min_int {
                        min_int = *i;
                    }
                    if *i > max_int {
                        max_int = *i;
                    }
                }
                Value::Real(_) => {
                    all_int = false;
                }
                Value::Text(s) => {
                    if s.len() > BLOOM_MAX_VALUE_BYTES {
                        return None;
                    }
                    all_int = false;
                }
                Value::Blob(b) => {
                    if b.len() > BLOOM_MAX_VALUE_BYTES {
                        return None;
                    }
                    all_int = false;
                }
            }
            hashes.extend(hash_value(v));
        }
        let non_null = hashes.len();
        Self::from_hashes(hashes, non_null, all_int.then_some((min_int, max_int)), max_bytes)
    }

    /// `build_for_column_refs_budgeted` for the INTEGER values of a column that are not NULL.
    pub(crate) fn build_for_ints_budgeted(ints: &[i64], max_bytes: usize) -> Option<Self> {
        let range = ints.iter().min().copied().zip(ints.iter().max().copied());
        Self::from_hashes(ints.iter().map(|&i| hash_i64(i)).collect(), ints.len(), range, Some(max_bytes))
    }

    /// `build_for_column_refs_budgeted` for a TEXT column with `non_null` values that are not NULL.
    /// `texts` has each different one at least once.
    pub(crate) fn build_for_texts_budgeted(texts: &[&str], non_null: usize, max_bytes: usize) -> Option<Self> {
        if texts.iter().any(|t| t.len() > BLOOM_MAX_VALUE_BYTES) {
            return None;
        }
        // Without a value the column has less than 16 of them either way.
        Self::from_hashes(texts.iter().map(|t| hash_str(t)).collect(), non_null, None, Some(max_bytes))
    }

    /// `hashes` has the hash of each of the `non_null` values, or of each different one. `int_range` is the smallest and the
    /// largest value if all are integers.
    fn from_hashes(
        mut hashes: Vec<u64>,
        non_null: usize,
        int_range: Option<(i64, i64)>,
        max_bytes: Option<usize>,
    ) -> Option<Self> {
        // For one page this takes less time than a set that crafted values cannot slow down.
        hashes.sort_unstable();
        hashes.dedup();
        let n = hashes.len();
        if n < 16 {
            return None;
        }
        // Skip heavily repeated low-cardinality columns (< 3.125% distinct ratio).
        if n.saturating_mul(32) < non_null {
            return None;
        }
        // Skip dense integer ranges where zone maps already bound the domain and most in-range
        // values are present on the page (>= 12.5% domain fill).
        if let Some((min_int, max_int)) = int_range {
            let span = (max_int as i128 - min_int as i128) as u128 + 1;
            if span <= (n as u128).saturating_mul(8) {
                return None;
            }
        }

        let budget_bytes = max_bytes
            .unwrap_or(BLOOM_DEFAULT_MAX_BYTES)
            .clamp(BLOOM_MIN_BUDGET_BYTES, BLOOM_DEFAULT_MAX_BYTES);
        let budget_bits = budget_bytes * 8;
        // Require at least 2 bits/key; below that the false-positive rate exceeds ~39%.
        if budget_bits < n.saturating_mul(2) {
            return None;
        }

        let target_bpk = if n <= 512 { 6 } else { 4 };
        let num_bits = (n * target_bpk).max(64).min(budget_bits);
        let num_bytes = num_bits.div_ceil(8).min(budget_bytes);
        let total_bits = (num_bytes * 8) as u64;
        let actual_bpk = (total_bits as f64) / (n as f64);
        let num_hashes = (actual_bpk * std::f64::consts::LN_2)
            .round()
            .clamp(1.0, 6.0) as u8;
        let mut bits = vec![0u8; num_bytes];

        for h in hashes {
            let h1 = h;
            let h2 = splitmix64(h.rotate_left(17));
            for i in 0..(num_hashes as u64) {
                let bit_idx = (h1.wrapping_add(i.wrapping_mul(h2)) % total_bits) as usize;
                bits[bit_idx >> 3] |= 1 << (bit_idx & 7);
            }
        }

        Some(BloomFilter { num_hashes, bits })
    }

    #[inline]
    pub fn might_contain(&self, val: &Value) -> bool {
        let h = match hash_value(val) {
            Some(h) => h,
            None => return false,
        };
        if self.bits.is_empty() {
            return false;
        }
        let total_bits = (self.bits.len() * 8) as u64;
        let h1 = h;
        let h2 = splitmix64(h.rotate_left(17));
        for i in 0..(self.num_hashes as u64) {
            let bit_idx = (h1.wrapping_add(i.wrapping_mul(h2)) % total_bits) as usize;
            if (self.bits[bit_idx >> 3] & (1 << (bit_idx & 7))) == 0 {
                return false;
            }
        }
        true
    }

    pub fn write_binary(&self, out: &mut Vec<u8>) {
        out.push(self.num_hashes);
        write_uvarint(self.bits.len() as u64, out);
        out.extend_from_slice(&self.bits);
    }

    pub fn read_binary(buf: &[u8], pos: &mut usize) -> Result<Self> {
        let num_hashes = read_u8(buf, pos)?;
        let len = read_uvarint(buf, pos)? as usize;
        let bytes = read_slice(buf, pos, len)?;
        Ok(BloomFilter {
            num_hashes,
            bits: bytes.to_vec(),
        })
    }
}

// ============================================================================
// Paged On-Disk Hash SSTable Secondary Index
// ============================================================================

#[derive(Debug, Clone)]
pub struct IndexBlockMeta {
    pub min_hash: u64,
    pub max_hash: u64,
    pub offset: u64,
    pub stored_len: u32,
    pub raw_len: u32,
    pub compression: CompressionAlgo,
    pub crc32: u32,
    pub entry_count: u32,
}

impl IndexBlockMeta {
    pub fn write_binary(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.min_hash.to_le_bytes());
        out.extend_from_slice(&self.max_hash.to_le_bytes());
        write_uvarint(self.offset, out);
        write_uvarint(self.stored_len as u64, out);
        write_uvarint(self.raw_len as u64, out);
        out.push(self.compression as u8);
        out.extend_from_slice(&self.crc32.to_le_bytes());
        write_uvarint(self.entry_count as u64, out);
    }

    pub fn read_binary(buf: &[u8], pos: &mut usize) -> Result<Self> {
        let min_hash = u64::from_le_bytes(read_exact::<8>(buf, pos)?);
        let max_hash = u64::from_le_bytes(read_exact::<8>(buf, pos)?);
        let offset = read_uvarint(buf, pos)?;
        let stored_len = read_uvarint(buf, pos)? as u32;
        let raw_len = read_uvarint(buf, pos)? as u32;
        let compression = CompressionAlgo::from_u8(read_u8(buf, pos)?)?;
        let crc32 = u32::from_le_bytes(read_exact::<4>(buf, pos)?);
        let entry_count = read_uvarint(buf, pos)? as u32;
        Ok(IndexBlockMeta {
            min_hash,
            max_hash,
            offset,
            stored_len,
            raw_len,
            compression,
            crc32,
            entry_count,
        })
    }
}

pub fn encode_index_block(
    entries: &[(u64, u64, u32)],
    profile: CompressionProfile,
) -> Result<(Vec<u8>, u32, CompressionAlgo, u32)> {
    let mut raw = Vec::with_capacity(entries.len() * 10);
    write_uvarint(entries.len() as u64, &mut raw);
    let mut prev_h = 0u64;
    for &(h, pid, slot) in entries {
        write_uvarint(h.wrapping_sub(prev_h), &mut raw);
        write_uvarint(pid, &mut raw);
        write_uvarint(slot as u64, &mut raw);
        prev_h = h;
    }
    let raw_len = u32::try_from(raw.len())
        .map_err(|_| Error::InvalidData("Hash index block raw size exceeds 4 GiB".into()))?;
    let (algo, stored) = compress_bytes(&raw, profile)?;
    let crc = crc32fast::hash(&stored);
    Ok((stored, raw_len, algo, crc))
}

pub fn decode_index_block(
    stored: &[u8],
    algo: CompressionAlgo,
    raw_len: u32,
    expected_crc32: u32,
) -> Result<Vec<(u64, u64, u32)>> {
    let actual_crc = crc32fast::hash(stored);
    if actual_crc != expected_crc32 {
        return Err(Error::Corruption(format!(
            "Index block CRC32 mismatch: expected {:08x}, got {:08x}",
            expected_crc32, actual_crc
        )));
    }
    let raw = decompress_bytes_cow(stored, algo, raw_len as usize)?;
    let mut pos = 0usize;
    let len = usize::try_from(read_uvarint(&raw, &mut pos)?)
        .map_err(|_| Error::Corruption("Index block entry count overflow".into()))?;
    if len > raw.len().saturating_sub(pos) / 3 {
        return Err(Error::Corruption("Index block entry count exceeds buffer".into()));
    }
    let mut entries = Vec::with_capacity(len);
    let mut prev_h = 0u64;
    for _ in 0..len {
        let dh = read_uvarint(&raw, &mut pos)?;
        prev_h = prev_h.wrapping_add(dh);
        let pid = read_uvarint(&raw, &mut pos)?;
        let slot = read_uvarint(&raw, &mut pos)? as u32;
        entries.push((prev_h, pid, slot));
    }
    Ok(entries)
}

// ============================================================================
// Paged On-Disk Range B-Tree Secondary Index (Single & Composite Multi-Column)
// ============================================================================

pub type BTreeLeafEntry = (Vec<Value>, u64, u32);

#[derive(Debug, Clone)]
pub struct BTreeBlockMeta {
    pub min_key: Vec<Value>,
    pub max_key: Vec<Value>,
    pub offset: u64,
    pub stored_len: u32,
    pub raw_len: u32,
    pub compression: CompressionAlgo,
    pub crc32: u32,
    pub entry_count: u32,
}

impl BTreeBlockMeta {
    pub fn write_binary(&self, out: &mut Vec<u8>) {
        write_uvarint(self.min_key.len() as u64, out);
        for v in &self.min_key {
            v.write_binary(out);
        }
        write_uvarint(self.max_key.len() as u64, out);
        for v in &self.max_key {
            v.write_binary(out);
        }
        write_uvarint(self.offset, out);
        write_uvarint(self.stored_len as u64, out);
        write_uvarint(self.raw_len as u64, out);
        out.push(self.compression as u8);
        out.extend_from_slice(&self.crc32.to_le_bytes());
        write_uvarint(self.entry_count as u64, out);
    }

    pub fn read_binary(buf: &[u8], pos: &mut usize) -> Result<Self> {
        let min_len = usize::try_from(read_uvarint(buf, pos)?)
            .map_err(|_| Error::Corruption("B-tree min_key length overflow".into()))?;
        if min_len > buf.len().saturating_sub(*pos) {
            return Err(Error::Corruption("B-tree min_key count exceeds buffer".into()));
        }
        let mut min_key = Vec::with_capacity(min_len);
        for _ in 0..min_len {
            min_key.push(Value::read_binary(buf, pos)?);
        }
        let max_len = usize::try_from(read_uvarint(buf, pos)?)
            .map_err(|_| Error::Corruption("B-tree max_key length overflow".into()))?;
        if max_len > buf.len().saturating_sub(*pos) {
            return Err(Error::Corruption("B-tree max_key count exceeds buffer".into()));
        }
        let mut max_key = Vec::with_capacity(max_len);
        for _ in 0..max_len {
            max_key.push(Value::read_binary(buf, pos)?);
        }
        let offset = read_uvarint(buf, pos)?;
        let stored_len = read_uvarint(buf, pos)? as u32;
        let raw_len = read_uvarint(buf, pos)? as u32;
        let compression = CompressionAlgo::from_u8(read_u8(buf, pos)?)?;
        let crc32 = u32::from_le_bytes(read_exact::<4>(buf, pos)?);
        let entry_count = read_uvarint(buf, pos)? as u32;
        Ok(BTreeBlockMeta {
            min_key,
            max_key,
            offset,
            stored_len,
            raw_len,
            compression,
            crc32,
            entry_count,
        })
    }
}

/// Front-coded + delta-encoded compressed B-tree leaf block encoder.
pub fn encode_btree_block(
    entries: &[BTreeLeafEntry],
    key_cols: usize,
    profile: CompressionProfile,
) -> Result<(Vec<u8>, u32, CompressionAlgo, u32)> {
    let mut raw = Vec::with_capacity(entries.len() * (8 + key_cols * 8));
    write_uvarint(entries.len() as u64, &mut raw);
    write_uvarint(key_cols as u64, &mut raw);

    let mut prev_vals: Vec<Option<&Value>> = vec![None; key_cols];

    for (key, pid, slot) in entries {
        for c in 0..key_cols {
            let v = &key[c];
            match (prev_vals[c], v) {
                (Some(Value::Integer(prev_i)), Value::Integer(cur_i)) => {
                    // Tag 10 = delta from previous integer
                    raw.push(10);
                    write_zigzag_varint(cur_i.wrapping_sub(*prev_i), &mut raw);
                }
                (Some(Value::Text(prev_s)), Value::Text(cur_s)) => {
                    // Tag 11 = front-coded UTF-8 prefix share
                    let pb = prev_s.as_bytes();
                    let cb = cur_s.as_bytes();
                    let shared = pb
                        .iter()
                        .zip(cb.iter())
                        .take_while(|(a, b)| a == b)
                        .count();
                    raw.push(11);
                    write_uvarint(shared as u64, &mut raw);
                    let suffix = &cb[shared..];
                    write_uvarint(suffix.len() as u64, &mut raw);
                    raw.extend_from_slice(suffix);
                }
                _ => {
                    v.write_binary(&mut raw);
                }
            }
            prev_vals[c] = Some(v);
        }
        write_uvarint(*pid, &mut raw);
        write_uvarint(*slot as u64, &mut raw);
    }

    let raw_len = u32::try_from(raw.len())
        .map_err(|_| Error::InvalidData("B-tree index block raw size exceeds 4 GiB".into()))?;
    let (algo, stored) = compress_bytes(&raw, profile)?;
    let crc = crc32fast::hash(&stored);
    Ok((stored, raw_len, algo, crc))
}

pub fn decode_btree_block(
    stored: &[u8],
    algo: CompressionAlgo,
    raw_len: u32,
    expected_crc32: u32,
) -> Result<Vec<BTreeLeafEntry>> {
    let mut block = BTreeBlock::open(stored.to_vec(), algo, raw_len, expected_crc32)?;
    block.finish()?;
    Ok(block.entries)
}

/// Decodes the entry at `pos`. Text and integers build on the entry before.
fn read_btree_entry(
    raw: &[u8],
    pos: &mut usize,
    key_cols: usize,
    prev: Option<&BTreeLeafEntry>,
) -> Result<BTreeLeafEntry> {
    let mut key = Vec::with_capacity(key_cols);
    for c in 0..key_cols {
        if *pos >= raw.len() {
            return Err(Error::Corruption("Unexpected EOF in B-tree block".into()));
        }
        let prev_v = prev.map(|e| &e.0[c]);
        let tag = raw[*pos];
        let val = match tag {
            10 => {
                *pos += 1;
                let delta = read_zigzag_varint(raw, pos)?;
                match prev_v {
                    Some(Value::Integer(prev_i)) => Value::Integer(prev_i.wrapping_add(delta)),
                    _ => {
                        return Err(Error::Corruption(
                            "Invalid delta integer in B-tree block".into(),
                        ))
                    }
                }
            }
            11 => {
                *pos += 1;
                let shared = usize::try_from(read_uvarint(raw, pos)?)
                    .map_err(|_| Error::Corruption("B-tree prefix length overflow".into()))?;
                let suff_len = usize::try_from(read_uvarint(raw, pos)?)
                    .map_err(|_| Error::Corruption("B-tree suffix length overflow".into()))?;
                let suff = read_slice(raw, pos, suff_len)?;
                match prev_v {
                    Some(Value::Text(prev_s)) if shared <= prev_s.len() => {
                        let total_len = shared.checked_add(suff_len).ok_or_else(|| {
                            Error::Corruption("B-tree string length overflow".into())
                        })?;
                        let mut bytes = Vec::with_capacity(total_len);
                        bytes.extend_from_slice(&prev_s.as_bytes()[..shared]);
                        bytes.extend_from_slice(suff);
                        let s = String::from_utf8(bytes).map_err(|e| {
                            Error::Corruption(format!("Invalid UTF-8 in B-tree block: {}", e))
                        })?;
                        Value::Text(s)
                    }
                    _ => {
                        return Err(Error::Corruption(
                            "Invalid front-coded string in B-tree block".into(),
                        ))
                    }
                }
            }
            _ => Value::read_binary(raw, pos)?,
        };
        key.push(val);
    }
    let pid = read_uvarint(raw, pos)?;
    let slot = read_uvarint(raw, pos)? as u32;
    Ok((key, pid, slot))
}

/// The first 8 bytes of a text, in an order that never contradicts `sql_cmp`: NULL comes first.
fn text_prefix(v: &Value) -> u64 {
    let Value::Text(s) = v else { return 0 };
    let mut b = [0u8; 8];
    let n = s.len().min(8);
    b[..n].copy_from_slice(&s.as_bytes()[..n]);
    u64::from_be_bytes(b)
}

/// A B-tree leaf block that decodes its sorted entries as far as the lookups need.
pub struct BTreeBlock {
    entries: Vec<BTreeLeafEntry>,
    /// `text_prefix` of the first key column of each entry. A search in this array touches a few
    /// cache lines, while each key it skips would take three jumps in memory.
    prefixes: Vec<u64>,
    rest: Option<BTreeBlockRest>,
}

/// The entries of a block that no lookup needed yet.
struct BTreeBlockRest {
    chunk: ChunkReader,
    pos: usize,
    key_cols: usize,
    left: usize,
}

impl BTreeBlock {
    pub(crate) fn open(
        stored: Vec<u8>,
        algo: CompressionAlgo,
        raw_len: u32,
        expected_crc32: u32,
    ) -> Result<Self> {
        let actual_crc = crc32fast::hash(&stored);
        if actual_crc != expected_crc32 {
            return Err(Error::Corruption(format!(
                "B-tree index block CRC32 mismatch: expected {:08x}, got {:08x}",
                expected_crc32, actual_crc
            )));
        }
        let mut chunk = ChunkReader::new(stored, algo, raw_len as usize)?;
        let (pos, len, key_cols) = loop {
            let mut pos = 0usize;
            let counts = read_uvarint(chunk.bytes(), &mut pos)
                .and_then(|len| Ok((len, read_uvarint(chunk.bytes(), &mut pos)?)));
            match counts {
                Ok((len, key_cols)) => break (pos, len, key_cols),
                Err(e) if !chunk.read_more(ChunkReader::STEP)? => return Err(e),
                Err(_) => {}
            }
        };
        let len = usize::try_from(len)
            .map_err(|_| Error::Corruption("B-tree block entry count overflow".into()))?;
        let key_cols = usize::try_from(key_cols)
            .map_err(|_| Error::Corruption("B-tree block key_cols overflow".into()))?;
        let min_entry_bytes = key_cols.saturating_add(2);
        if len > 0
            && (key_cols > 1024 || len > chunk.raw_len().saturating_sub(pos) / min_entry_bytes.max(1))
        {
            return Err(Error::Corruption("B-tree block counts exceed buffer".into()));
        }
        Ok(BTreeBlock {
            entries: Vec::new(),
            prefixes: Vec::new(),
            rest: Some(BTreeBlockRest { chunk, pos, key_cols, left: len }),
        })
    }

    /// Decodes one more entry. Returns `false` if there is none.
    fn decode_next(&mut self) -> Result<bool> {
        let Some(rest) = &mut self.rest else { return Ok(false) };
        if rest.left == 0 {
            // The rest of the chunk must still have the length that the directory gives.
            while rest.chunk.read_more(usize::MAX)? {}
            self.rest = None;
            return Ok(false);
        }
        if self.entries.is_empty() {
            self.entries.reserve_exact(rest.left);
            self.prefixes.reserve_exact(rest.left);
        }
        let mut step = ChunkReader::STEP;
        let entry = loop {
            let mut pos = rest.pos;
            match read_btree_entry(rest.chunk.bytes(), &mut pos, rest.key_cols, self.entries.last()) {
                Ok(entry) => {
                    rest.pos = pos;
                    break entry;
                }
                // The entry may go on in the next step. Longer steps keep the retries of a large
                // entry few.
                Err(e) if !rest.chunk.read_more(step)? => return Err(e),
                Err(_) => step = step.saturating_mul(2),
            }
        };
        rest.left -= 1;
        self.prefixes.push(entry.0.first().map_or(0, text_prefix));
        self.entries.push(entry);
        Ok(true)
    }

    pub(crate) fn finish(&mut self) -> Result<()> {
        // The decoder returns its memory here, and the entries take it over.
        if let Some(rest) = &mut self.rest {
            while rest.chunk.read_more(usize::MAX)? {}
        }
        while self.decode_next()? {}
        Ok(())
    }

    /// Adds the entries that match `spec` to `by_page`.
    pub(crate) fn search(
        &mut self,
        spec: &BTreeScanSpec,
        desc: &[bool],
        removed: &HashSet<u64>,
        by_page: &mut HashMap<u64, Vec<u32>>,
    ) -> Result<()> {
        // The entries are sorted, so one past the upper bound ends the range.
        while self.rest.is_some()
            && !self.entries.last().is_some_and(|e| cmp_key_vs_spec_hi(&e.0, spec, desc) == Ordering::Greater)
        {
            self.decode_next()?;
        }
        let entries = match spec.prefix_eq.first() {
            Some(target @ Value::Text(_)) if desc.first() != Some(&true) => {
                let p = text_prefix(target);
                let start = self.prefixes.partition_point(|&x| x < p);
                let len = self.prefixes[start..].partition_point(|&x| x == p);
                &self.entries[start..start + len]
            }
            _ => &self.entries[..],
        };
        IndexEntry::search_btree_slice(entries, spec, desc, removed, by_page);
        Ok(())
    }
}

pub(crate) fn btree_entry_bytes(entry: &BTreeLeafEntry) -> usize {
    std::mem::size_of::<BTreeLeafEntry>() + crate::memory::values_bytes(&entry.0)
}

/// Bounded O(1) LRU cache for demand-paged on-disk index leaf blocks (both Hash and B-Tree).
pub struct IndexBlockCache {
    entries: LruMap<u64, Vec<(u64, u64, u32)>>,
    btree_entries: LruMap<u64, BTreeBlock>,
    max_bytes: Option<usize>,
    pub hits: u64,
    pub misses: u64,
}

impl IndexBlockCache {
    pub fn new(max_blocks: usize) -> Self {
        let cap = max_blocks.max(1);
        IndexBlockCache {
            entries: LruMap::new(cap),
            btree_entries: LruMap::new(cap),
            max_bytes: None,
            hits: 0,
            misses: 0,
        }
    }

    pub fn get(&mut self, offset: u64) -> Option<&[(u64, u64, u32)]> {
        if let Some(block) = self.entries.get(&offset) {
            self.hits += 1;
            Some(block.as_slice())
        } else {
            self.misses += 1;
            None
        }
    }

    pub fn insert(&mut self, offset: u64, block: Vec<(u64, u64, u32)>) {
        self.entries.insert(offset, block);
    }

    /// Returns the block at `offset` and whether `load` had to read it.
    pub(crate) fn get_or_load_btree(
        &mut self,
        offset: u64,
        load: impl FnOnce() -> Result<BTreeBlock>,
    ) -> Result<(&mut BTreeBlock, bool)> {
        let missing = !self.btree_entries.contains_key(&offset);
        if missing {
            self.misses += 1;
            self.insert_btree(offset, load()?)?;
        } else {
            self.hits += 1;
        }
        Ok((self.btree_entries.get_mut(&offset).unwrap(), missing))
    }

    /// Limits the B-tree blocks. Hash blocks have a fixed size of about 100 KiB.
    pub(crate) fn set_max_bytes(&mut self, max_bytes: Option<usize>) {
        self.clear();
        self.max_bytes = max_bytes;
    }

    fn insert_btree(&mut self, offset: u64, mut block: BTreeBlock) -> Result<()> {
        // Only the first block waits for lookups. The buffers of a decoder take as much memory as
        // the entries, and new memory for them costs more than the entries it leaves out.
        if !self.btree_entries.is_empty() {
            block.finish()?;
        }
        if let Some(max) = self.max_bytes {
            // The size is only known once every entry is there.
            block.finish()?;
            let bytes = block.entries.iter().map(|e| btree_entry_bytes(e) + std::mem::size_of::<u64>()).sum();
            while self.btree_entries.is_full_for(bytes, max) {
                self.btree_entries.pop_oldest();
            }
        }
        self.btree_entries.insert(offset, block);
        Ok(())
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.btree_entries.clear();
    }
}

#[derive(Debug, Clone)]
pub struct IndexEntry {
    pub name: String,
    pub table_name: String,
    /// First indexed column (kept for backward compatibility with single-column callers).
    pub column_name: String,
    /// Ordered list of indexed columns (1 for single-column, >=2 for composite indexes).
    pub columns: Vec<String>,
    /// Per-column descending flags (`false` = ASC, `true` = DESC).
    pub desc: Vec<bool>,
    pub kind: IndexKind,
    pub unique: bool,
    /// Sparse directory of sorted compressed on-disk hash leaf blocks.
    pub blocks: Vec<IndexBlockMeta>,
    /// Unflushed in-memory hash delta entries.
    pub pending_entries: Vec<(u64, u64, u32)>,
    /// Sparse directory of sorted compressed on-disk B-tree leaf blocks.
    pub btree_blocks: Vec<BTreeBlockMeta>,
    /// Unflushed in-memory sorted B-tree entries.
    pub pending_btree: Vec<BTreeLeafEntry>,
    /// Page IDs removed since last index block compaction.
    pub removed_pages: HashSet<u64>,
}

impl IndexEntry {
    pub fn new(name: String, table_name: String, column_name: String) -> Self {
        Self::new_composite(
            name,
            table_name,
            vec![column_name],
            vec![false],
            IndexKind::BTree,
            false,
        )
    }

    pub fn new_composite(
        name: String,
        table_name: String,
        columns: Vec<String>,
        desc: Vec<bool>,
        kind: IndexKind,
        unique: bool,
    ) -> Self {
        let first_col = columns.first().cloned().unwrap_or_default();
        let norm_desc = if desc.len() == columns.len() {
            desc
        } else {
            vec![false; columns.len()]
        };
        IndexEntry {
            name,
            table_name,
            column_name: first_col,
            columns,
            desc: norm_desc,
            kind,
            unique,
            blocks: Vec::new(),
            pending_entries: Vec::new(),
            btree_blocks: Vec::new(),
            pending_btree: Vec::new(),
            removed_pages: HashSet::new(),
        }
    }

    pub fn is_dirty(&self) -> bool {
        !self.pending_entries.is_empty()
            || !self.pending_btree.is_empty()
            || !self.removed_pages.is_empty()
    }

    /// Appends page entries without re-sorting; call `sort_pending()` once after a multi-page batch.
    pub fn index_page_tuples_unsorted(&mut self, page_id: u64, key_tuples: Vec<Vec<Value>>) {
        match self.kind {
            IndexKind::Hash => {
                for (slot, vals) in key_tuples.iter().enumerate() {
                    if let Some(h) = hash_key_tuple(vals) {
                        self.pending_entries.push((h, page_id, slot as u32));
                    }
                }
            }
            IndexKind::BTree => {
                for (slot, vals) in key_tuples.into_iter().enumerate() {
                    self.pending_btree.push((vals, page_id, slot as u32));
                }
            }
        }
    }

    pub fn sort_pending(&mut self) {
        match self.kind {
            IndexKind::Hash => {
                if !self.pending_entries.is_empty() {
                    self.pending_entries.sort_unstable();
                    self.pending_entries.dedup();
                }
            }
            IndexKind::BTree => {
                if !self.pending_btree.is_empty() {
                    let desc = &self.desc;
                    self.pending_btree.sort_by(|a, b| {
                        cmp_key_tuple(&a.0, &b.0, desc)
                            .then_with(|| a.1.cmp(&b.1))
                            .then_with(|| a.2.cmp(&b.2))
                    });
                    self.pending_btree.dedup_by(|a, b| {
                        a.1 == b.1 && a.2 == b.2 && cmp_key_tuple(&a.0, &b.0, desc) == Ordering::Equal
                    });
                }
            }
        }
    }

    pub fn index_page_tuples(&mut self, page_id: u64, key_tuples: Vec<Vec<Value>>) {
        self.index_page_tuples_unsorted(page_id, key_tuples);
        self.sort_pending();
    }

    pub fn index_page_values(&mut self, page_id: u64, values: &[Value]) {
        let tuples: Vec<Vec<Value>> = values.iter().map(|v| vec![v.clone()]).collect();
        self.index_page_tuples(page_id, tuples);
    }

    pub fn remove_pages(&mut self, removed: &HashSet<u64>) {
        for &pid in removed {
            self.removed_pages.insert(pid);
        }
        if !self.pending_entries.is_empty() {
            self.pending_entries
                .retain(|(_, pid, _)| !removed.contains(pid));
        }
        if !self.pending_btree.is_empty() {
            self.pending_btree
                .retain(|(_, pid, _)| !removed.contains(pid));
        }
    }

    pub fn total_disk_bytes(&self) -> u64 {
        let hash_bytes: u64 = self.blocks.iter().map(|b| b.stored_len as u64).sum();
        let btree_bytes: u64 = self.btree_blocks.iter().map(|b| b.stored_len as u64).sum();
        hash_bytes + btree_bytes
    }

    /// Finds which on-disk hash leaf block indices could contain `target_hash`.
    pub fn candidate_blocks(&self, target_hash: u64) -> Vec<usize> {
        if self.blocks.is_empty() {
            return Vec::new();
        }
        let start = self.blocks.partition_point(|b| b.max_hash < target_hash);
        let mut out = Vec::new();
        let mut i = start;
        while i < self.blocks.len() && self.blocks[i].min_hash <= target_hash {
            out.push(i);
            i += 1;
        }
        out
    }

    /// Finds which on-disk B-tree leaf blocks overlap `spec` via O(log B) binary search.
    pub fn candidate_btree_blocks(&self, spec: &BTreeScanSpec) -> Vec<usize> {
        if self.btree_blocks.is_empty() || spec_has_null_bound(spec) {
            return Vec::new();
        }
        // First block whose max_key is not strictly less than spec lower bound
        let start = self
            .btree_blocks
            .partition_point(|b| cmp_key_vs_spec_lo(&b.max_key, spec, &self.desc) == Ordering::Less);
        let mut out = Vec::new();
        let mut i = start;
        while i < self.btree_blocks.len() {
            if cmp_key_vs_spec_hi(&self.btree_blocks[i].min_key, spec, &self.desc)
                == Ordering::Greater
            {
                break;
            }
            out.push(i);
            i += 1;
        }
        out
    }

    pub fn search_sorted_slice(
        slice: &[(u64, u64, u32)],
        target_hash: u64,
        removed: &HashSet<u64>,
        by_page: &mut HashMap<u64, Vec<u32>>,
    ) {
        let start = slice.partition_point(|&(h, _, _)| h < target_hash);
        let mut i = start;
        while i < slice.len() && slice[i].0 == target_hash {
            let (_, pid, slot) = slice[i];
            if !removed.contains(&pid) {
                by_page.entry(pid).or_default().push(slot);
            }
            i += 1;
        }
    }

    pub fn search_btree_slice(
        slice: &[BTreeLeafEntry],
        spec: &BTreeScanSpec,
        desc: &[bool],
        removed: &HashSet<u64>,
        by_page: &mut HashMap<u64, Vec<u32>>,
    ) {
        if slice.is_empty() || spec_has_null_bound(spec) {
            return;
        }
        let start =
            slice.partition_point(|(k, _, _)| cmp_key_vs_spec_lo(k, spec, desc) == Ordering::Less);
        let mut i = start;
        while i < slice.len() {
            let (ref k, pid, slot) = slice[i];
            if cmp_key_vs_spec_hi(k, spec, desc) == Ordering::Greater {
                break;
            }
            // Lower bound was satisfied by `partition_point` and upper bound was checked above.
            if !removed.contains(&pid) && key_passes_null_checks(k, spec) {
                by_page.entry(pid).or_default().push(slot);
            }
            i += 1;
        }
    }

    /// v4 legacy binary writer (kept for migration tests).
    pub fn write_binary_v4(&self, out: &mut Vec<u8>) {
        write_str(&self.name, out);
        write_str(&self.table_name, out);
        write_str(&self.column_name, out);
        write_uvarint(self.blocks.len() as u64, out);
        for b in &self.blocks {
            b.write_binary(out);
        }
    }

    /// v4 legacy binary reader (upgrades v4 single-column hash indexes cleanly).
    pub fn read_binary_v4(buf: &[u8], pos: &mut usize) -> Result<Self> {
        let name = read_str(buf, pos)?;
        let table_name = read_str(buf, pos)?;
        let column_name = read_str(buf, pos)?;
        let blen = usize::try_from(read_uvarint(buf, pos)?)
            .map_err(|_| Error::Corruption("Index v4 blocks length overflow".into()))?;
        if blen > buf.len().saturating_sub(*pos) {
            return Err(Error::Corruption("Index v4 blocks count exceeds buffer".into()));
        }
        let mut blocks = Vec::with_capacity(blen);
        for _ in 0..blen {
            blocks.push(IndexBlockMeta::read_binary(buf, pos)?);
        }
        Ok(IndexEntry {
            name,
            table_name,
            column_name: column_name.clone(),
            columns: vec![column_name],
            desc: vec![false],
            kind: IndexKind::Hash,
            unique: false,
            blocks,
            pending_entries: Vec::new(),
            btree_blocks: Vec::new(),
            pending_btree: Vec::new(),
            removed_pages: HashSet::new(),
        })
    }

    /// v5 binary writer supporting composite multi-column + B-Tree & Hash indexes.
    pub fn write_binary(&self, out: &mut Vec<u8>) {
        write_str(&self.name, out);
        write_str(&self.table_name, out);
        out.push(self.kind as u8);
        out.push(self.unique as u8);
        write_uvarint(self.columns.len() as u64, out);
        for (i, c) in self.columns.iter().enumerate() {
            write_str(c, out);
            out.push(self.desc.get(i).copied().unwrap_or(false) as u8);
        }
        write_uvarint(self.blocks.len() as u64, out);
        for b in &self.blocks {
            b.write_binary(out);
        }
        write_uvarint(self.btree_blocks.len() as u64, out);
        for b in &self.btree_blocks {
            b.write_binary(out);
        }
    }

    pub fn read_binary(buf: &[u8], pos: &mut usize) -> Result<Self> {
        let name = read_str(buf, pos)?;
        let table_name = read_str(buf, pos)?;
        let kind = IndexKind::from_u8(read_u8(buf, pos)?)?;
        let unique = read_u8(buf, pos)? != 0;
        let clen = usize::try_from(read_uvarint(buf, pos)?)
            .map_err(|_| Error::Corruption("Index column count overflow".into()))?;
        if clen > buf.len().saturating_sub(*pos) {
            return Err(Error::Corruption("Index column count exceeds buffer".into()));
        }
        let mut columns = Vec::with_capacity(clen);
        let mut desc = Vec::with_capacity(clen);
        for _ in 0..clen {
            columns.push(read_str(buf, pos)?);
            desc.push(read_u8(buf, pos)? != 0);
        }
        let blen = usize::try_from(read_uvarint(buf, pos)?)
            .map_err(|_| Error::Corruption("Index hash block count overflow".into()))?;
        if blen > buf.len().saturating_sub(*pos) {
            return Err(Error::Corruption("Index hash block count exceeds buffer".into()));
        }
        let mut blocks = Vec::with_capacity(blen);
        for _ in 0..blen {
            blocks.push(IndexBlockMeta::read_binary(buf, pos)?);
        }
        let btlen = usize::try_from(read_uvarint(buf, pos)?)
            .map_err(|_| Error::Corruption("Index B-tree block count overflow".into()))?;
        if btlen > buf.len().saturating_sub(*pos) {
            return Err(Error::Corruption("Index B-tree block count exceeds buffer".into()));
        }
        let mut btree_blocks = Vec::with_capacity(btlen);
        for _ in 0..btlen {
            let meta = BTreeBlockMeta::read_binary(buf, pos)?;
            if !meta.min_key.is_empty() && meta.min_key.len() != clen {
                return Err(Error::Corruption(
                    "B-tree block min_key arity does not match index columns".into(),
                ));
            }
            if !meta.max_key.is_empty() && meta.max_key.len() != clen {
                return Err(Error::Corruption(
                    "B-tree block max_key arity does not match index columns".into(),
                ));
            }
            btree_blocks.push(meta);
        }
        let column_name = columns.first().cloned().unwrap_or_default();
        Ok(IndexEntry {
            name,
            table_name,
            column_name,
            columns,
            desc,
            kind,
            unique,
            blocks,
            pending_entries: Vec::new(),
            btree_blocks,
            pending_btree: Vec::new(),
            removed_pages: HashSet::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(seed: &mut u64) -> u64 {
        *seed = splitmix64(*seed);
        *seed
    }

    fn text(seed: &mut u64) -> Value {
        const STARTS: [&str; 6] = ["", "a", "same prefix ", "\0\0", "é日", "zzzzzzzzzzzzzzzzzzzz"];
        let start = STARTS[next(seed) as usize % STARTS.len()];
        match next(seed) % 40 {
            0 => Value::Null,
            1 => Value::Text(start.repeat(3000)),
            2..=9 => Value::Text(start.into()),
            _ => Value::Text(format!("{start}{:016x}", next(seed))),
        }
    }

    fn found(search: impl FnOnce(&mut HashMap<u64, Vec<u32>>)) -> Vec<(u64, Vec<u32>)> {
        let mut by_page = HashMap::new();
        search(&mut by_page);
        let mut found: Vec<_> = by_page.into_iter().collect();
        found.sort_unstable();
        found
    }

    #[test]
    fn repeated_values_do_not_change_a_bloom_filter() {
        let ints: Vec<i64> = (0..600).map(|i| splitmix64(i) as i64).collect();
        let mut repeated = [&ints[..], &ints[100..], &ints[..300]].concat();
        repeated.reverse();
        let filter = BloomFilter::build_for_ints_budgeted(&ints, 2000).unwrap();
        // Four bits for each of the 600 values, and three hashes.
        assert_eq!((filter.bits.len(), filter.num_hashes), (300, 3));
        let mut bits = vec![0u8; 300];
        for &i in &ints {
            let h = hash_i64(i);
            for k in 0..3 {
                let bit = h.wrapping_add(splitmix64(h.rotate_left(17)).wrapping_mul(k)) % 2400;
                bits[bit as usize / 8] |= 1 << (bit % 8);
            }
        }
        assert_eq!(filter.bits, bits);
        assert_eq!(BloomFilter::build_for_ints_budgeted(&repeated, 2000).unwrap().bits, bits);
        // Every eighth number of a range is there, and then a few less.
        let spread = |step: i64| (0..600).map(|i| i * 7919 % 600 * step).collect::<Vec<_>>();
        assert!(BloomFilter::build_for_ints_budgeted(&spread(8), 2000).is_none());
        assert!(BloomFilter::build_for_ints_budgeted(&spread(9), 2000).is_some());
    }

    #[test]
    fn a_block_decoded_in_steps_finds_what_the_whole_block_has() {
        let mut seed = 131;
        for round in 0..24 {
            let desc = [round % 4 == 3, round % 3 == 0];
            let profile = [CompressionProfile::Balanced, CompressionProfile::Fast, CompressionProfile::None][round % 3];
            let mut entries: Vec<BTreeLeafEntry> = (0..[1, 60, 3000][round / 3 % 3])
                .map(|slot| (vec![text(&mut seed), Value::Integer(next(&mut seed) as i64 % 9)], next(&mut seed) % 5, slot))
                .collect();
            entries.sort_by(|a, b| cmp_key_tuple(&a.0, &b.0, &desc).then((a.1, a.2).cmp(&(b.1, b.2))));
            let (stored, raw_len, algo, crc) = encode_btree_block(&entries, 2, profile).unwrap();
            let whole = decode_btree_block(&stored, algo, raw_len, crc).unwrap();
            assert_eq!(format!("{whole:?}"), format!("{entries:?}"));

            let removed = HashSet::from([3]);
            let mut block = BTreeBlock::open(stored, algo, raw_len, crc).unwrap();
            for _ in 0..60 {
                let first = match next(&mut seed) % 4 {
                    0 => text(&mut seed),
                    1 => Value::Integer(5),
                    _ => entries[next(&mut seed) as usize % entries.len()].0[0].clone(),
                };
                let bound = |seed: &mut u64| match next(seed) % 3 {
                    0 => RangeBound::Unbounded,
                    1 => RangeBound::Included(Value::Integer(next(seed) as i64 % 9)),
                    _ => RangeBound::Excluded(Value::Integer(next(seed) as i64 % 9)),
                };
                let mut spec = BTreeScanSpec {
                    prefix_eq: vec![first.clone()],
                    range_lo: bound(&mut seed),
                    range_hi: bound(&mut seed),
                };
                if next(&mut seed) % 5 == 0 {
                    spec = BTreeScanSpec {
                        prefix_eq: Vec::new(),
                        range_lo: RangeBound::Included(first),
                        range_hi: RangeBound::Unbounded,
                    };
                }
                let expected = found(|m| IndexEntry::search_btree_slice(&whole, &spec, &desc, &removed, m));
                assert_eq!(found(|m| block.search(&spec, &desc, &removed, m).unwrap()), expected, "{spec:?}");
            }
        }
    }

    fn eq(key: String) -> BTreeScanSpec {
        BTreeScanSpec {
            prefix_eq: vec![Value::Text(key)],
            range_lo: RangeBound::Unbounded,
            range_hi: RangeBound::Unbounded,
        }
    }

    #[test]
    fn a_lookup_decodes_no_more_than_it_needs() {
        let entries: Vec<BTreeLeafEntry> = (0..4096u64)
            .map(|i| (vec![Value::Text(format!("{i:04}{:032x}", splitmix64(i)))], i, 0))
            .collect();
        let (stored, raw_len, algo, crc) = encode_btree_block(&entries, 1, CompressionProfile::Balanced).unwrap();
        let mut block = BTreeBlock::open(stored.clone(), algo, raw_len, crc).unwrap();
        for i in [100, 40, 2000, 4095] {
            let Value::Text(key) = &entries[i].0[0] else { unreachable!() };
            let hits = found(|m| block.search(&eq(key.clone()), &[false], &HashSet::new(), m).unwrap());
            assert_eq!(hits, [(i as u64, vec![0])]);
            assert_eq!(block.entries.len(), [102, 102, 2002, 4096][[100, 40, 2000, 4095].iter().position(|&x| x == i).unwrap()]);
        }
        assert!(block.rest.is_none());

        // A length that does not fit the data fails, also after a lookup near the start.
        for wrong in [raw_len - 1, raw_len + 1] {
            assert!(decode_btree_block(&stored, algo, wrong, crc).is_err());
            let mut block = BTreeBlock::open(stored.clone(), algo, wrong, crc).unwrap();
            let last = eq("9".into());
            for _ in 0..2 {
                assert!(block.search(&last, &[false], &HashSet::new(), &mut HashMap::new()).is_err());
            }
        }
        let cut = &stored[..stored.len() - 9];
        assert!(decode_btree_block(cut, algo, raw_len, crc32fast::hash(cut)).is_err());
    }
}
