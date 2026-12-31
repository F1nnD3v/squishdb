use std::borrow::Cow;
use std::io::{Read, Write};

use brotli::enc::{BrotliEncoderParams, StandardAlloc};
use brotli::{Allocator, CombiningAllocator, SliceWrapper, SliceWrapperMut};
use brotli::{BrotliDecompressStream, BrotliResult, BrotliState, HeapAlloc, HuffmanCode};
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression as FlateLevel;

use crate::encoding::{
    decode_column, decode_column_vector, decode_i64_stream, encode_bytes_stream, encode_column_refs,
    encode_f64_stream, encode_i64_stream, encode_validity,
};
use crate::index::BloomFilter;
use crate::parallel::ParallelPool;
use crate::stored_size::{compress_column, ColumnTries};
use crate::types::{
    read_exact, read_u8, read_uvarint, write_uvarint, ColumnType, Error, Result, Row, TableSchema,
    Value,
};
use crate::vector::ColumnVector;

/// Default rows per PAX page: balances columnar compression density against random access and pruning.
pub const DEFAULT_PAGE_ROWS: usize = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CompressionAlgo {
    None = 0,
    Deflate = 1,
    Brotli = 2,
}

impl CompressionAlgo {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(CompressionAlgo::None),
            1 => Ok(CompressionAlgo::Deflate),
            2 => Ok(CompressionAlgo::Brotli),
            _ => Err(Error::Corruption(format!(
                "Unknown compression algorithm tag: {}",
                v
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompressionProfile {
    /// Fastest writes/reads (Deflate level 4)
    Fast,
    /// Default: Brotli quality 4 — strong compression, fast decompression
    #[default]
    Balanced,
    /// Maximum space savings: Brotli quality 6
    Max,
    /// Disable secondary block compression (column codecs only)
    None,
}

/// Zone maps keep no bounds of a column with a longer text.
const MAX_BOUND_BYTES: usize = 64;

#[derive(Debug, Clone)]
pub struct ColumnZoneMap {
    pub null_count: u32,
    pub min_val: Option<Value>,
    pub max_val: Option<Value>,
}

impl ColumnZoneMap {
    pub fn from_values(col_type: ColumnType, values: &[Value]) -> Self {
        let refs: Vec<&Value> = values.iter().collect();
        Self::from_value_refs(col_type, &refs)
    }

    pub fn from_value_refs(col_type: ColumnType, values: &[&Value]) -> Self {
        let mut null_count = 0u32;
        let mut min_v: Option<&Value> = None;
        let mut max_v: Option<&Value> = None;

        let store_bounds = matches!(
            col_type,
            ColumnType::Integer | ColumnType::Real | ColumnType::Text
        );

        for &v in values {
            if v.is_null() {
                null_count += 1;
                continue;
            }
            if !store_bounds {
                continue;
            }
            if let Value::Text(s) = v {
                if s.len() > MAX_BOUND_BYTES {
                    return ColumnZoneMap {
                        null_count: values.iter().filter(|x| x.is_null()).count() as u32,
                        min_val: None,
                        max_val: None,
                    };
                }
            }
            if let Value::Real(r) = v {
                if r.is_nan() {
                    return ColumnZoneMap {
                        null_count: values.iter().filter(|x| x.is_null()).count() as u32,
                        min_val: None,
                        max_val: None,
                    };
                }
            }
            match min_v {
                None => min_v = Some(v),
                Some(cur) if v.sql_cmp(cur).is_lt() => min_v = Some(v),
                _ => {}
            }
            match max_v {
                None => max_v = Some(v),
                Some(cur) if v.sql_cmp(cur).is_gt() => max_v = Some(v),
                _ => {}
            }
        }

        ColumnZoneMap {
            null_count,
            min_val: min_v.cloned(),
            max_val: max_v.cloned(),
        }
    }

    pub fn write_binary(&self, out: &mut Vec<u8>) {
        write_uvarint(self.null_count as u64, out);
        match (&self.min_val, &self.max_val) {
            (Some(lo), Some(hi)) => {
                out.push(1);
                lo.write_binary(out);
                hi.write_binary(out);
            }
            _ => out.push(0),
        }
    }

    pub fn read_binary(buf: &[u8], pos: &mut usize) -> Result<Self> {
        let null_count = read_uvarint(buf, pos)? as u32;
        let has_bounds = read_u8(buf, pos)?;
        let (min_val, max_val) = if has_bounds == 1 {
            (
                Some(Value::read_binary(buf, pos)?),
                Some(Value::read_binary(buf, pos)?),
            )
        } else {
            (None, None)
        };
        Ok(ColumnZoneMap {
            null_count,
            min_val,
            max_val,
        })
    }
}

/// Metadata for a single independently-compressed column chunk inside a PAX-v4 page.
#[derive(Debug, Clone, Copy)]
pub struct ColumnChunkMeta {
    pub algo: CompressionAlgo,
    pub raw_len: u32,
    pub stored_len: u32,
    pub crc32: u32,
    /// Relative byte offset from the start of the chunk payload section.
    pub rel_offset: u32,
}

#[derive(Debug, Clone)]
pub struct PaxHeader {
    pub row_count: usize,
    pub stored_col_count: usize,
    pub rowids_chunk: ColumnChunkMeta,
    pub col_chunks: Vec<ColumnChunkMeta>,
}

impl PaxHeader {
    pub fn write_bytes(&self, out: &mut Vec<u8>) {
        write_uvarint(self.row_count as u64, out);
        write_uvarint(self.stored_col_count as u64, out);
        write_chunk_meta(&self.rowids_chunk, out);
        for cm in &self.col_chunks {
            write_chunk_meta(cm, out);
        }
    }

    pub fn parse_bytes(buf: &[u8]) -> Result<Self> {
        let mut pos = 0usize;
        let row_count = usize::try_from(read_uvarint(buf, &mut pos)?)
            .map_err(|_| Error::Corruption("PAX row_count overflow".into()))?;
        let stored_col_count = usize::try_from(read_uvarint(buf, &mut pos)?)
            .map_err(|_| Error::Corruption("PAX stored_col_count overflow".into()))?;
        let mut rel = 0u32;
        let rowids_chunk = read_chunk_meta(buf, &mut pos, &mut rel)?;
        let rem = buf.len().saturating_sub(pos);
        // Each chunk meta takes at least 7 bytes (1 algo + 1 raw + 1 stored + 4 crc).
        if stored_col_count > rem / 7 {
            return Err(Error::Corruption(
                "PAX stored_col_count exceeds header size".into(),
            ));
        }
        let mut col_chunks = Vec::with_capacity(stored_col_count);
        for _ in 0..stored_col_count {
            col_chunks.push(read_chunk_meta(buf, &mut pos, &mut rel)?);
        }
        Ok(PaxHeader {
            row_count,
            stored_col_count,
            rowids_chunk,
            col_chunks,
        })
    }
}

fn write_chunk_meta(cm: &ColumnChunkMeta, out: &mut Vec<u8>) {
    out.push(cm.algo as u8);
    write_uvarint(cm.raw_len as u64, out);
    write_uvarint(cm.stored_len as u64, out);
    out.extend_from_slice(&cm.crc32.to_le_bytes());
}

fn read_chunk_meta(buf: &[u8], pos: &mut usize, rel_acc: &mut u32) -> Result<ColumnChunkMeta> {
    let algo = CompressionAlgo::from_u8(read_u8(buf, pos)?)?;
    let raw_len = u32::try_from(read_uvarint(buf, pos)?)
        .map_err(|_| Error::Corruption("PAX chunk raw_len overflow".into()))?;
    let stored_len = u32::try_from(read_uvarint(buf, pos)?)
        .map_err(|_| Error::Corruption("PAX chunk stored_len overflow".into()))?;
    let crc32 = u32::from_le_bytes(read_exact::<4>(buf, pos)?);
    let rel_offset = *rel_acc;
    *rel_acc = rel_acc
        .checked_add(stored_len)
        .ok_or_else(|| Error::Corruption("PAX chunk relative offset overflow".into()))?;
    Ok(ColumnChunkMeta {
        algo,
        raw_len,
        stored_len,
        crc32,
        rel_offset,
    })
}

#[cfg(test)]
thread_local! {
    /// Rowid chunks and column chunks decoded on this thread.
    pub(crate) static CHUNKS_DECODED: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
fn count_decoded(rowids: usize, columns: usize) {
    CHUNKS_DECODED.with(|c| c.set((c.get().0 + rowids, c.get().1 + columns)));
}

pub struct EncodedPaxPage {
    pub stored_bytes: Vec<u8>,
    pub raw_pax_len: u32,
    pub compression: CompressionAlgo,
    pub crc32: u32,
    pub row_count: u32,
    pub min_rowid: i64,
    pub max_rowid: i64,
    pub zone_maps: Vec<ColumnZoneMap>,
    pub blooms: Vec<Option<BloomFilter>>,
}

/// Entries of the hash table that Brotli allocates for each input under 1 MiB at quality 4.
const BROTLI_TABLE: usize = 131_072 + 8;

thread_local! {
    static TABLE: std::cell::Cell<Option<BrotliTable>> = const { std::cell::Cell::new(None) };
}

type BrotliTable = <StandardAlloc as Allocator<u32>>::AllocatedMemory;

/// Allocates for Brotli and, with `true`, keeps one hash table of 512 KiB for each thread.
struct TableAlloc(bool);

impl Allocator<u32> for TableAlloc {
    type AllocatedMemory = BrotliTable;

    fn alloc_cell(&mut self, len: usize) -> BrotliTable {
        if self.0 && len == BROTLI_TABLE {
            // A database that closes while its thread ends may come here after `TABLE` is gone.
            if let Ok(Some(mut table)) = TABLE.try_with(|t| t.take()) {
                table.slice_mut().fill(0);
                return table;
            }
        }
        StandardAlloc::default().alloc_cell(len)
    }

    fn free_cell(&mut self, table: BrotliTable) {
        if self.0 && table.slice().len() == BROTLI_TABLE {
            let _ = TABLE.try_with(|t| t.set(Some(table)));
        }
    }
}

fn brotli_compress(raw: &[u8], params: &BrotliEncoderParams, keep_table: bool) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len() / 2);
    let s = StandardAlloc::default();
    let alloc = CombiningAllocator::new(s, s, s, TableAlloc(keep_table), s, s, s, s, s, s, s, s, s, s, s, s, s, s);
    let (mut input, mut output) = ([0; 4096], [0; 4096]);
    brotli::BrotliCompressCustomAlloc(&mut &raw[..], &mut out, &mut input, &mut output, params, alloc)?;
    Ok(out)
}

fn brotli_lgwin_for_len(len: usize, max_lgwin: i32) -> i32 {
    if len <= 1024 {
        return 10;
    }
    let pow = len.next_power_of_two().trailing_zeros() as i32;
    pow.clamp(10, max_lgwin)
}

pub fn compress_bytes(raw: &[u8], profile: CompressionProfile) -> Result<(CompressionAlgo, Vec<u8>)> {
    if raw.len() < 32 || matches!(profile, CompressionProfile::None) {
        return Ok((CompressionAlgo::None, raw.to_vec()));
    }

    let (algo, compressed) = match profile {
        CompressionProfile::None => return Ok((CompressionAlgo::None, raw.to_vec())),
        CompressionProfile::Fast => {
            let mut enc = DeflateEncoder::new(Vec::with_capacity(raw.len() / 2), FlateLevel::new(4));
            enc.write_all(raw)?;
            (CompressionAlgo::Deflate, enc.finish()?)
        }
        CompressionProfile::Balanced => {
            let params = BrotliEncoderParams {
                quality: 4,
                lgwin: brotli_lgwin_for_len(raw.len(), 20),
                size_hint: raw.len(),
                ..Default::default()
            };
            (CompressionAlgo::Brotli, brotli_compress(raw, &params, KEEP_BROTLI_TABLE)?)
        }
        CompressionProfile::Max => {
            let params = BrotliEncoderParams {
                quality: 6,
                lgwin: brotli_lgwin_for_len(raw.len(), 22),
                size_hint: raw.len(),
                ..Default::default()
            };
            (CompressionAlgo::Brotli, brotli_compress(raw, &params, KEEP_BROTLI_TABLE)?)
        }
    };

    if compressed.len() < raw.len() {
        Ok((algo, compressed))
    } else {
        Ok((CompressionAlgo::None, raw.to_vec()))
    }
}

/// Windows takes a block of this size from the system and back each time. Loads on 4 CPUs take up to 20%
/// less time if the threads keep it. Linux and macOS keep freed memory themselves.
const KEEP_BROTLI_TABLE: bool = cfg!(windows);

/// First output buffer for a length that a damaged file may have made up.
const MAX_FIRST_OUTPUT: usize = 16 * 1024 * 1024;

/// Brotli decoder that writes to the caller's buffer and can stop between two slices of input.
struct BrotliStream(Box<BrotliState<HeapAlloc<u8>, HeapAlloc<u32>, HeapAlloc<HuffmanCode>>>);

impl BrotliStream {
    fn new() -> Self {
        BrotliStream(Box::new(BrotliState::new(
            HeapAlloc::new(0),
            HeapAlloc::new(0),
            HeapAlloc::new(HuffmanCode::default()),
        )))
    }

    /// Decodes `input` from `*read` into `out` from `*written` and moves both.
    fn decode(&mut self, input: &[u8], read: &mut usize, out: &mut [u8], written: &mut usize) -> Result<BrotliResult> {
        let (mut available_in, mut available_out) = (input.len() - *read, out.len() - *written);
        let res = BrotliDecompressStream(
            &mut available_in,
            read,
            input,
            &mut available_out,
            written,
            out,
            &mut 0,
            &mut self.0,
        );
        match res {
            BrotliResult::ResultFailure => Err(Error::Corruption("Invalid Brotli data".into())),
            other => Ok(other),
        }
    }
}

fn decompress_brotli(data: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut stream = BrotliStream::new();
    let mut out = vec![0u8; expected_len.min(MAX_FIRST_OUTPUT)];
    let (mut read, mut written) = (0, 0);
    loop {
        match stream.decode(data, &mut read, &mut out, &mut written)? {
            BrotliResult::ResultSuccess if written == expected_len => {
                out.truncate(written);
                return Ok(out);
            }
            // One more byte than expected is enough to tell that the length is wrong.
            BrotliResult::NeedsMoreOutput if written <= expected_len => {
                out.resize((written * 2).clamp(1, expected_len.saturating_add(1)), 0);
            }
            _ => {
                return Err(Error::Corruption(format!(
                    "Brotli decompressed length mismatch: expected {}, got {}",
                    expected_len, written
                )))
            }
        }
    }
}

/// A stored chunk that decompresses as far as its reader needs.
pub(crate) struct ChunkReader {
    stored: Vec<u8>,
    read: usize,
    /// `None` once `raw` is complete.
    stream: Option<BrotliStream>,
    raw: Vec<u8>,
    written: usize,
}

impl ChunkReader {
    /// A good first `step` for `read_more`.
    pub const STEP: usize = 8 * 1024;

    /// The caller has checked the CRC32 of `stored`.
    pub fn new(stored: Vec<u8>, algo: CompressionAlgo, raw_len: usize) -> Result<Self> {
        let in_steps = algo == CompressionAlgo::Brotli && raw_len <= MAX_FIRST_OUTPUT;
        let (stream, raw) = if in_steps {
            (Some(BrotliStream::new()), vec![0u8; raw_len])
        } else {
            (None, decompress_bytes(&stored, algo, raw_len)?)
        };
        let written = if in_steps { 0 } else { raw_len };
        Ok(ChunkReader { stored, read: 0, stream, raw, written })
    }

    pub fn raw_len(&self) -> usize {
        self.raw.len()
    }

    /// The decompressed bytes so far.
    pub fn bytes(&self) -> &[u8] {
        &self.raw[..self.written]
    }

    /// Decompresses the next `step` stored bytes. Returns `false` if everything was there already.
    pub fn read_more(&mut self, step: usize) -> Result<bool> {
        let Some(stream) = &mut self.stream else { return Ok(false) };
        let end = self.stored.len().min(self.read.saturating_add(step));
        let res = stream.decode(&self.stored[..end], &mut self.read, &mut self.raw, &mut self.written)?;
        match res {
            BrotliResult::ResultSuccess if self.written == self.raw.len() => self.stream = None,
            BrotliResult::NeedsMoreInput if end < self.stored.len() => {}
            _ => {
                return Err(Error::Corruption(format!(
                    "Brotli decompressed length mismatch: expected {}, got {}",
                    self.raw.len(),
                    self.written
                )))
            }
        }
        Ok(true)
    }
}

pub fn decompress_bytes_cow<'a>(
    data: &'a [u8],
    algo: CompressionAlgo,
    expected_len: usize,
) -> Result<Cow<'a, [u8]>> {
    match algo {
        CompressionAlgo::None => {
            if data.len() != expected_len {
                return Err(Error::Corruption(format!(
                    "Uncompressed chunk length mismatch: expected {}, got {}",
                    expected_len,
                    data.len()
                )));
            }
            Ok(Cow::Borrowed(data))
        }
        CompressionAlgo::Deflate => {
            let cap = expected_len.min(MAX_FIRST_OUTPUT);
            let mut dec = DeflateDecoder::new(data).take((expected_len as u64).saturating_add(1));
            let mut out = Vec::with_capacity(cap);
            dec.read_to_end(&mut out)?;
            if out.len() != expected_len {
                return Err(Error::Corruption(format!(
                    "Deflate decompressed length mismatch: expected {}, got {}",
                    expected_len,
                    out.len()
                )));
            }
            Ok(Cow::Owned(out))
        }
        CompressionAlgo::Brotli => {
            Ok(Cow::Owned(decompress_brotli(data, expected_len)?))
        }
    }
}

pub fn decompress_bytes(
    data: &[u8],
    algo: CompressionAlgo,
    expected_len: usize,
) -> Result<Vec<u8>> {
    Ok(decompress_bytes_cow(data, algo, expected_len)?.into_owned())
}

/// The stored bytes and metadata of a column chunk. `meta.rel_offset` is not known yet.
struct EncodedChunk {
    stored: Vec<u8>,
    meta: ColumnChunkMeta,
    zone_map: ColumnZoneMap,
    bloom: Option<BloomFilter>,
}

/// The values of a column that are not NULL. Loops over them are shorter than over `Value`s.
enum ColumnValues<'a> {
    Ints(Cow<'a, [i64]>),
    Reals(Cow<'a, [f64]>),
    Texts(Vec<&'a str>),
    /// All values of a BLOB column, or of a column that has a value of another type.
    Any(&'a [&'a Value]),
}

impl<'a> ColumnValues<'a> {
    fn of_column(col_type: ColumnType, values: &'a [&'a Value]) -> Self {
        /// None if one of the values that are not NULL has another type.
        fn collect<'a, T>(values: &[&'a Value], get: impl Fn(&'a Value) -> Option<T>) -> Option<Vec<T>> {
            let mut out = Vec::with_capacity(values.len());
            for v in values.iter().filter(|v| !v.is_null()) {
                out.push(get(v)?);
            }
            Some(out)
        }
        match col_type {
            ColumnType::Integer => {
                collect(values, |v| if let Value::Integer(i) = v { Some(*i) } else { None }).map(|v| Self::Ints(v.into()))
            }
            ColumnType::Real => {
                collect(values, |v| if let Value::Real(r) = v { Some(*r) } else { None }).map(|v| Self::Reals(v.into()))
            }
            ColumnType::Text => {
                collect(values, |v| if let Value::Text(s) = v { Some(s.as_str()) } else { None }).map(Self::Texts)
            }
            ColumnType::Blob => None,
        }
        .unwrap_or(Self::Any(values))
    }

    /// The same as `ColumnZoneMap::from_value_refs`. `distinct` comes from `encode`.
    fn zone_map(&self, distinct: Option<&[&str]>, col_type: ColumnType, row_count: usize) -> ColumnZoneMap {
        let (count, bounds) = match self {
            Self::Ints(ints) => {
                let bounds = ints.iter().min().zip(ints.iter().max());
                (ints.len(), bounds.map(|(lo, hi)| (Value::Integer(*lo), Value::Integer(*hi))))
            }
            Self::Reals(reals) => {
                // Of -0.0 and 0.0 the first one stays, as they are equal.
                let bounds = reals.first().filter(|_| !reals.iter().any(|r| r.is_nan())).map(|&first| {
                    reals.iter().fold((first, first), |(lo, hi), &r| {
                        (if r < lo { r } else { lo }, if r > hi { r } else { hi })
                    })
                });
                (reals.len(), bounds.map(|(lo, hi)| (Value::Real(lo), Value::Real(hi))))
            }
            Self::Texts(texts) => {
                let count = texts.len();
                let texts = distinct.unwrap_or(texts);
                let long = texts.iter().any(|t| t.len() > MAX_BOUND_BYTES);
                let bounds = texts.iter().min().zip(texts.iter().max()).filter(|_| !long);
                (count, bounds.map(|(lo, hi)| (Value::Text(lo.to_string()), Value::Text(hi.to_string()))))
            }
            Self::Any(values) => return ColumnZoneMap::from_value_refs(col_type, values),
        };
        let (min_val, max_val) = bounds.unzip();
        ColumnZoneMap { null_count: (row_count - count) as u32, min_val, max_val }
    }

    /// The same as `encode_column_refs`. `valid` tells which rows are not NULL.
    /// Returns the distinct texts if the encoder had to find them.
    fn encode(
        &self,
        col_type: ColumnType,
        valid: impl ExactSizeIterator<Item = bool> + Clone,
        out: &mut Vec<u8>,
    ) -> Result<Option<Vec<&'a str>>> {
        if let Self::Any(values) = self {
            encode_column_refs(col_type, values, out)?;
            return Ok(None);
        }
        if encode_validity(valid, out) {
            match self {
                Self::Ints(ints) => {
                    encode_i64_stream(ints, out);
                }
                Self::Reals(reals) => encode_f64_stream(reals, out),
                Self::Texts(texts) => return Ok(encode_bytes_stream(texts, out)),
                Self::Any(_) => unreachable!(),
            }
        }
        Ok(None)
    }

    /// The Bloom filter of an INTEGER or TEXT column. Zone maps are enough for a sorted one.
    fn bloom(&self, distinct: Option<&[&str]>, max_bytes: usize) -> Option<BloomFilter> {
        fn is_sorted<T: PartialOrd>(values: &[T]) -> bool {
            values.is_sorted() || values.is_sorted_by(|a, b| a >= b)
        }
        match self {
            Self::Ints(ints) if !is_sorted(ints) => BloomFilter::build_for_ints_budgeted(ints, max_bytes),
            Self::Texts(texts) if !is_sorted(texts) => {
                BloomFilter::build_for_texts_budgeted(distinct.unwrap_or(texts), texts.len(), max_bytes)
            }
            _ => None,
        }
    }
}

/// Encodes and compresses the rowids of a page.
fn encode_rowids_chunk(rowids: impl Iterator<Item = i64>, profile: CompressionProfile) -> Result<EncodedChunk> {
    let rowids: Vec<i64> = rowids.collect();
    let mut raw = Vec::new();
    encode_i64_stream(&rowids, &mut raw);
    let (algo, stored) = compress_bytes(&raw, profile)?;
    let meta = ColumnChunkMeta {
        algo,
        raw_len: u32::try_from(raw.len())
            .map_err(|_| Error::InvalidData("PAX rowids raw chunk exceeds 4 GiB".into()))?,
        stored_len: u32::try_from(stored.len())
            .map_err(|_| Error::InvalidData("PAX rowids stored chunk exceeds 4 GiB".into()))?,
        crc32: crc32fast::hash(&stored),
        rel_offset: 0,
    };
    let zone_map = ColumnZoneMap { null_count: 0, min_val: None, max_val: None };
    Ok(EncodedChunk { stored, meta, zone_map, bloom: None })
}

/// Encodes and compresses column `c_idx` of a page (borrowing Values without cloning!).
fn encode_column_chunk(
    schema: &TableSchema,
    rows: &[Row],
    c_idx: usize,
    profile: CompressionProfile,
) -> Result<EncodedChunk> {
    let refs: Vec<&Value> = rows.iter().map(|r| &r.values[c_idx]).collect();
    let values = ColumnValues::of_column(schema.columns[c_idx].col_type, &refs);
    encode_values_chunk(schema, c_idx, refs.iter().map(|v| !v.is_null()), &values, profile, None)
}

/// `encode_column_chunk` for values that are together already. `valid` tells which rows are not NULL.
fn encode_values_chunk(
    schema: &TableSchema,
    c_idx: usize,
    valid: impl ExactSizeIterator<Item = bool> + Clone,
    values: &ColumnValues,
    profile: CompressionProfile,
    tries: Option<(&ColumnTries, usize)>,
) -> Result<EncodedChunk> {
    let (col_def, row_count) = (&schema.columns[c_idx], valid.len());
    if Some(c_idx) == schema.integer_pk_col() {
        let meta = ColumnChunkMeta {
            algo: CompressionAlgo::None,
            raw_len: 0,
            stored_len: 0,
            crc32: 0,
            rel_offset: 0,
        };
        let zone_map = values.zone_map(None, col_def.col_type, row_count);
        return Ok(EncodedChunk { stored: Vec::new(), meta, zone_map, bloom: None });
    }

    let mut raw = Vec::new();
    let distinct = values.encode(col_def.col_type, valid, &mut raw)?;
    let zone_map = values.zone_map(distinct.as_deref(), col_def.col_type, row_count);
    let (algo, stored) = compress_column(col_def.col_type, &mut raw, row_count, profile, tries)?;
    let meta = ColumnChunkMeta {
        algo,
        raw_len: u32::try_from(raw.len())
            .map_err(|_| Error::InvalidData("PAX column raw chunk exceeds 4 GiB".into()))?,
        stored_len: u32::try_from(stored.len())
            .map_err(|_| Error::InvalidData("PAX column stored chunk exceeds 4 GiB".into()))?,
        crc32: crc32fast::hash(&stored),
        rel_offset: 0,
    };

    // Bound per-column Bloom filter overhead to at most ~6.25% of the compressed column chunk
    // (with a 256-byte floor for small pages) so catalog metadata stays compact.
    let bloom = if col_def.primary_key { None } else { values.bloom(distinct.as_deref(), (stored.len() / 16).max(256)) };
    Ok(EncodedChunk { stored, meta, zone_map, bloom })
}

/// Encodes rows into a PAX-v4 page with **independently compressed column chunks**,
/// enabling true disk-level columnar projection (skip untouched columns with zero decompression!).
pub fn encode_pax_page(
    schema: &TableSchema,
    rows: &[Row],
    profile: CompressionProfile,
) -> Result<EncodedPaxPage> {
    let rowids = encode_rowids_chunk(rows.iter().map(|r| r.rowid), profile);
    assemble_pax_page(rowid_range(rows), rowids, (0..schema.columns.len()).map(|c| encode_column_chunk(schema, rows, c, profile)))
}

/// Pages with fewer values than this take less time than waking the workers.
const PARALLEL_VALUES: usize = if cfg!(debug_assertions) { 16 } else { 16_384 };

/// `encode_pax_page` for each of `pages`, on all workers.
pub(crate) fn encode_pax_pages(
    pool: &ParallelPool,
    schema: &TableSchema,
    pages: &[&[Row]],
    profile: CompressionProfile,
) -> Vec<Result<EncodedPaxPage>> {
    let ranges: Vec<_> = pages.iter().map(|rows| rowid_range(rows)).collect();
    encode_pages(pool, schema.columns.len(), &ranges, |page, column| match column {
        None => encode_rowids_chunk(pages[page].iter().map(|r| r.rowid), profile),
        Some(col) => encode_column_chunk(schema, pages[page], col, profile),
    })
}

/// The rows of a page as columns, without the rowids.
pub(crate) struct ColumnPage {
    pub rows: usize,
    pub columns: Vec<PageColumn>,
}

/// One flag for each row, and the values that are not NULL.
pub(crate) struct PageColumn {
    pub valid: Vec<bool>,
    pub values: PageValues,
}

pub(crate) enum PageValues {
    Ints(Vec<i64>),
    Reals(Vec<f64>),
    Texts(Vec<TextBlock>),
}

/// Texts one after another, and where each of them ends.
#[derive(Default)]
pub(crate) struct TextBlock {
    all: String,
    ends: Vec<usize>,
}

/// More texts than this go into another block, so that no large block grows and moves.
const TEXT_BLOCK_BYTES: usize = 1 << 20;

impl PageValues {
    pub fn push_text(blocks: &mut Vec<TextBlock>, text: &str) {
        if !blocks.last().is_some_and(|b| b.all.len() + text.len() <= TEXT_BLOCK_BYTES) {
            blocks.push(TextBlock::default());
        }
        let block = blocks.last_mut().expect("there is a block");
        block.all.push_str(text);
        block.ends.push(block.all.len());
    }

    /// `push_text` that does not copy a large text.
    pub fn push_owned_text(blocks: &mut Vec<TextBlock>, text: String) {
        if text.len() > TEXT_BLOCK_BYTES {
            blocks.push(TextBlock { ends: vec![text.len()], all: text });
        } else {
            Self::push_text(blocks, &text);
        }
    }

    fn as_column(&self) -> ColumnValues<'_> {
        match self {
            Self::Ints(ints) => ColumnValues::Ints(ints.into()),
            Self::Reals(reals) => ColumnValues::Reals(reals.into()),
            Self::Texts(blocks) => {
                let mut texts = Vec::with_capacity(blocks.iter().map(|b| b.ends.len()).sum());
                for TextBlock { all, ends } in blocks {
                    let starts = std::iter::once(0).chain(ends.iter().copied());
                    texts.extend(starts.zip(ends).map(|(start, &end)| &all[start..end]));
                }
                ColumnValues::Texts(texts)
            }
        }
    }
}

/// `encode_pax_pages` for pages whose rows have the rowids from `rowid` on. `tries` has one entry for
/// each column and goes from batch to batch of a load.
pub(crate) fn encode_column_pages(
    pool: &ParallelPool,
    schema: &TableSchema,
    pages: &[ColumnPage],
    mut rowid: i64,
    profile: CompressionProfile,
    tries: &mut [ColumnTries],
) -> Vec<Result<EncodedPaxPage>> {
    let range = |page: &ColumnPage| {
        let first = rowid;
        rowid += page.rows as i64;
        (page.rows, first, rowid - 1)
    };
    let ranges: Vec<_> = pages.iter().map(range).collect();
    let now = &*tries;
    let encoded = encode_pages(pool, schema.columns.len(), &ranges, |page, column| match column {
        None => encode_rowids_chunk(ranges[page].1..=ranges[page].2, profile),
        Some(col) => {
            let column = &pages[page].columns[col];
            // `Max` is for the smallest file.
            let tries = (profile != CompressionProfile::Max).then_some((&now[col], page));
            encode_values_chunk(schema, col, column.valid.iter().copied(), &column.values.as_column(), profile, tries)
        }
    });
    tries.iter_mut().for_each(|t| t.end_batch(pages.len()));
    encoded
}

/// The number of rows, and the smallest and the largest rowid.
fn rowid_range(rows: &[Row]) -> (usize, i64, i64) {
    let min_rowid = rows.iter().map(|r| r.rowid).min().unwrap_or(i64::MAX);
    let max_rowid = rows.iter().map(|r| r.rowid).max().unwrap_or(i64::MIN);
    (rows.len(), min_rowid, max_rowid)
}

/// Encodes pages with the `rowid_range`s of `pages`. `encode` gets a page and a column of it, or None
/// for its rowids. A worker takes one column of one page at a time, so even one page keeps all of them
/// busy.
fn encode_pages(
    pool: &ParallelPool,
    num_cols: usize,
    pages: &[(usize, i64, i64)],
    encode: impl Fn(usize, Option<usize>) -> Result<EncodedChunk> + Sync,
) -> Vec<Result<EncodedPaxPage>> {
    // The rowids come before the columns.
    let chunks_per_page = num_cols + 1;
    let chunks: Vec<(usize, Option<usize>)> = (0..pages.len())
        .flat_map(|page| (0..chunks_per_page).map(move |chunk| (page, chunk.checked_sub(1))))
        .collect();
    let encode = |&(page, column): &(usize, Option<usize>)| encode(page, column);
    let encoded: Vec<_> = if pages.iter().map(|page| page.0).sum::<usize>() * chunks_per_page < PARALLEL_VALUES {
        chunks.iter().map(encode).collect()
    } else {
        pool.execute_each(&chunks, encode)
    };
    let mut encoded = encoded.into_iter();
    pages
        .iter()
        .map(|&range| {
            let mut page = encoded.by_ref().take(chunks_per_page).collect::<Vec<_>>().into_iter();
            let rowids = page.next().expect("each page has rowids");
            assemble_pax_page(range, rowids, page)
        })
        .collect()
}

/// Joins the chunks of a page. Its first chunk with an error decides the error of the page.
fn assemble_pax_page(
    (row_count, min_rowid, max_rowid): (usize, i64, i64),
    rowids: Result<EncodedChunk>,
    columns: impl ExactSizeIterator<Item = Result<EncodedChunk>>,
) -> Result<EncodedPaxPage> {
    if row_count == 0 {
        return Err(Error::InvalidData("Cannot encode empty PAX page".into()));
    }
    let num_cols = columns.len();

    let rowids = rowids?;
    let rowids_chunk = rowids.meta;
    let mut raw_pax_total: u32 = rowids_chunk.raw_len;
    let mut rel_off = rowids_chunk.stored_len;
    let mut payload_chunks: Vec<Vec<u8>> = Vec::with_capacity(num_cols + 1);
    payload_chunks.push(rowids.stored);
    let mut zone_maps = Vec::with_capacity(num_cols);
    let mut blooms = Vec::with_capacity(num_cols);
    let mut col_chunks = Vec::with_capacity(num_cols);
    for column in columns {
        let column = column?;
        raw_pax_total = raw_pax_total.saturating_add(column.meta.raw_len);
        col_chunks.push(ColumnChunkMeta { rel_offset: rel_off, ..column.meta });
        rel_off = rel_off
            .checked_add(column.meta.stored_len)
            .ok_or_else(|| Error::InvalidData("PAX page payload exceeds 4 GiB".into()))?;
        zone_maps.push(column.zone_map);
        blooms.push(column.bloom);
        payload_chunks.push(column.stored);
    }

    // PAX-v4 frame: [header_len: u32][header_crc32: u32][header_bytes][chunks...]
    let header = PaxHeader {
        row_count,
        stored_col_count: num_cols,
        rowids_chunk,
        col_chunks,
    };
    let mut header_bytes = Vec::new();
    header.write_bytes(&mut header_bytes);
    let header_len_u32 = u32::try_from(header_bytes.len())
        .map_err(|_| Error::InvalidData("PAX header exceeds 4 GiB".into()))?;
    let header_crc = crc32fast::hash(&header_bytes);

    let total_payload: usize = payload_chunks.iter().map(|c| c.len()).sum();
    let total_frame = 8usize
        .checked_add(header_bytes.len())
        .and_then(|v| v.checked_add(total_payload))
        .ok_or_else(|| Error::InvalidData("PAX frame size overflow".into()))?;
    if u32::try_from(total_frame).is_err() {
        return Err(Error::InvalidData("PAX page exceeds 4 GiB".into()));
    }
    let mut stored_bytes = Vec::with_capacity(total_frame);
    stored_bytes.extend_from_slice(&header_len_u32.to_le_bytes());
    stored_bytes.extend_from_slice(&header_crc.to_le_bytes());
    stored_bytes.extend_from_slice(&header_bytes);
    for ch in payload_chunks {
        stored_bytes.extend_from_slice(&ch);
    }

    let page_crc = crc32fast::hash(&stored_bytes);

    Ok(EncodedPaxPage {
        stored_bytes,
        raw_pax_len: raw_pax_total,
        compression: CompressionAlgo::None, // Per-column compression is recorded in PaxHeader
        crc32: page_crc,
        row_count: row_count as u32,
        min_rowid,
        max_rowid,
        zone_maps,
        blooms,
    })
}

/// Checks the CRC32 of a chunk and decompresses it.
pub(crate) fn unpack_chunk<'a>(chunk_bytes: &'a [u8], meta: &ColumnChunkMeta, rowids: bool) -> Result<Cow<'a, [u8]>> {
    #[cfg(test)]
    count_decoded(rowids as usize, !rowids as usize);
    let actual_crc = crc32fast::hash(chunk_bytes);
    if actual_crc != meta.crc32 {
        return Err(Error::Corruption(format!(
            "PAX {} chunk CRC32 mismatch: expected {:08x}, got {:08x}",
            if rowids { "rowids" } else { "column" },
            meta.crc32,
            actual_crc
        )));
    }
    decompress_bytes_cow(chunk_bytes, meta.algo, meta.raw_len as usize)
}

/// Decodes a single compressed `rowids` chunk after CRC32 verification.
pub fn decode_rowids_chunk(chunk_bytes: &[u8], meta: &ColumnChunkMeta, row_count: usize) -> Result<Vec<i64>> {
    let raw = unpack_chunk(chunk_bytes, meta, true)?;
    let mut pos = 0usize;
    decode_i64_stream(&raw, &mut pos, row_count)
}

/// Decodes a single compressed user column chunk directly into a typed `ColumnVector`.
pub fn decode_column_chunk_vector(
    col_type: ColumnType,
    chunk_bytes: &[u8],
    meta: &ColumnChunkMeta,
    row_count: usize,
) -> Result<ColumnVector> {
    let raw = unpack_chunk(chunk_bytes, meta, false)?;
    let mut pos = 0usize;
    decode_column_vector(col_type, &raw, &mut pos, row_count)
}

/// Decodes a full PAX-v4 page buffer into rows (still only decompressing `needed_cols`!).
pub fn decode_pax_page(
    schema: &TableSchema,
    stored_bytes: &[u8],
    _algo: CompressionAlgo,
    _raw_pax_len: u32,
    expected_crc32: u32,
    needed_cols: Option<&[bool]>,
) -> Result<Vec<Row>> {
    let actual_crc = crc32fast::hash(stored_bytes);
    if actual_crc != expected_crc32 {
        return Err(Error::Corruption(format!(
            "PAX page CRC32 mismatch: expected {:08x}, got {:08x}",
            expected_crc32, actual_crc
        )));
    }
    if stored_bytes.len() < 8 {
        return Err(Error::Corruption("Truncated PAX-v4 page header".into()));
    }
    let hlen = u32::from_le_bytes(stored_bytes[0..4].try_into().unwrap()) as usize;
    let hcrc = u32::from_le_bytes(stored_bytes[4..8].try_into().unwrap());
    let header_end = 8usize
        .checked_add(hlen)
        .ok_or_else(|| Error::Corruption("PAX-v4 header length overflow".into()))?;
    if header_end > stored_bytes.len() {
        return Err(Error::Corruption("PAX-v4 header length out of bounds".into()));
    }
    let hbytes = &stored_bytes[8..header_end];
    if crc32fast::hash(hbytes) != hcrc {
        return Err(Error::Corruption("PAX-v4 header CRC32 mismatch".into()));
    }
    let header = PaxHeader::parse_bytes(hbytes)?;
    let data = &stored_bytes[header_end..];

    let rc = &header.rowids_chunk;
    let r_start = rc.rel_offset as usize;
    let r_end = r_start
        .checked_add(rc.stored_len as usize)
        .ok_or_else(|| Error::Corruption("PAX-v4 rowids chunk bounds overflow".into()))?;
    if r_end > data.len() {
        return Err(Error::Corruption("PAX-v4 rowids chunk out of bounds".into()));
    }
    #[cfg(test)]
    count_decoded(1, 0);
    // Whole-page CRC32 already verified above; decode rowids directly with zero-copy Cow.
    let raw_rowids = decompress_bytes_cow(&data[r_start..r_end], rc.algo, rc.raw_len as usize)?;
    let mut rpos = 0usize;
    let rowids = decode_i64_stream(&raw_rowids, &mut rpos, header.row_count)?;

    let num_cols = schema.columns.len();
    let int_pk_col = schema.integer_pk_col();
    let mut decoded_cols: Vec<Option<Vec<Value>>> = vec![None; num_cols];

    for (c_idx, col_def) in schema.columns.iter().enumerate() {
        let want = needed_cols
            .map(|m| m.get(c_idx).copied().unwrap_or(true))
            .unwrap_or(true);
        if !want {
            continue;
        }
        if c_idx >= header.stored_col_count {
            let fill = col_def.default_value.clone().unwrap_or(Value::Null);
            decoded_cols[c_idx] = Some(vec![fill; header.row_count]);
            continue;
        }
        let cm = &header.col_chunks[c_idx];
        if cm.stored_len == 0 && Some(c_idx) == int_pk_col {
            decoded_cols[c_idx] = Some(rowids.iter().map(|&id| Value::Integer(id)).collect());
            continue;
        }
        let start = cm.rel_offset as usize;
        let end = start
            .checked_add(cm.stored_len as usize)
            .ok_or_else(|| Error::Corruption("PAX-v4 column chunk bounds overflow".into()))?;
        if end > data.len() {
            return Err(Error::Corruption("PAX-v4 column chunk out of bounds".into()));
        }
        #[cfg(test)]
        count_decoded(0, 1);
        let chunk = &data[start..end];
        let raw = decompress_bytes_cow(chunk, cm.algo, cm.raw_len as usize)?;
        let mut cpos = 0usize;
        let vals = decode_column(col_def.col_type, &raw, &mut cpos, header.row_count)?;
        decoded_cols[c_idx] = Some(vals);
    }

    let mut rows = Vec::with_capacity(header.row_count);
    for r_idx in 0..header.row_count {
        let mut values = Vec::with_capacity(num_cols);
        for c_idx in 0..num_cols {
            if let Some(col_vec) = &mut decoded_cols[c_idx] {
                values.push(std::mem::replace(&mut col_vec[r_idx], Value::Null));
            } else {
                values.push(Value::Null);
            }
        }
        rows.push(Row {
            rowid: rowids[r_idx],
            values,
        });
    }

    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ColumnDef;

    /// Every worker count gives the bytes, zone maps, filters and errors of one page after another.
    #[test]
    fn pages_encoded_by_column_match_whole_pages() {
        let types = [ColumnType::Integer, ColumnType::Integer, ColumnType::Real, ColumnType::Text, ColumnType::Text, ColumnType::Blob];
        let columns = types.iter().enumerate().map(|(i, &col_type)| ColumnDef {
            name: format!("c{i}"),
            col_type,
            primary_key: i == 0,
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
        let row = |i: i64| {
            let n = i.wrapping_mul(7919) % 10_007;
            let null = |v: Value| if n % 11 == 0 { Value::Null } else { v };
            let real = [f64::NAN, -0.0, 0.1 * n as f64, f64::NEG_INFINITY][i as usize % 4];
            Row {
                rowid: i,
                values: vec![
                    Value::Integer(i),
                    null(Value::Integer(if n % 97 == 0 { i64::MIN } else { n })),
                    null(Value::Real(real)),
                    null(Value::Text(format!("name {n}"))),
                    Value::Text("long ".repeat(n as usize % 60)),
                    null(Value::Blob(n.to_le_bytes().to_vec())),
                ],
            }
        };
        let mut rows: Vec<Row> = (1..=9000).map(row).collect();
        let show = |pages: Vec<Result<EncodedPaxPage>>| -> Vec<String> {
            let page = |p: Result<EncodedPaxPage>| match p {
                Ok(p) => format!("{:?} {:?} {:?} {:?}", p.stored_bytes, (p.crc32, p.raw_pax_len, p.min_rowid, p.max_rowid), p.zone_maps, p.blooms),
                Err(e) => e.to_string(),
            };
            pages.into_iter().map(page).collect()
        };
        for with_errors in [false, true] {
            if with_errors {
                // Two pages have a value of another type, and the first of them has two.
                rows[2500].values[5] = Value::Integer(1);
                rows[2900].values[2] = Value::Text("x".into());
                rows[7000].values[1] = Value::Text("y".into());
            }
            let mut pages: Vec<&[Row]> = rows.chunks(2000).collect();
            pages.push(&[]);
            let want = show(pages.iter().map(|p| encode_pax_page(&schema, p, CompressionProfile::Balanced)).collect());
            assert_eq!(want.iter().filter(|p| p.len() < 200).count(), if with_errors { 3 } else { 1 });
            for workers in [1, 2, 4, 8] {
                let pool = ParallelPool::new(workers);
                assert!(show(encode_pax_pages(&pool, &schema, &pages, CompressionProfile::Balanced)) == want, "{workers} workers");
                assert!(show(encode_pax_pages(&pool, &schema, &pages[..1], CompressionProfile::Balanced)) == want[..1]);
            }
        }
    }

    #[test]
    fn only_unsorted_integers_get_a_filter() {
        let columns = vec![ColumnDef {
            name: "n".into(),
            col_type: ColumnType::Integer,
            primary_key: false,
            not_null: false,
            unique: false,
            default_value: None,
        }];
        let schema = TableSchema {
            id: 1,
            name: "t".into(),
            columns,
            cluster_by: Vec::new(),
            next_rowid: 1,
            check_constraints: Vec::new(),
            foreign_keys: Vec::new(),
        };
        let has_filter = |value: fn(i64) -> i64| {
            let rows: Vec<Row> =
                (0..500).map(|i| Row { rowid: i, values: vec![Value::Integer(value(i))] }).collect();
            encode_column_chunk(&schema, &rows, 0, CompressionProfile::Balanced).unwrap().bloom.is_some()
        };
        assert!(!has_filter(|i| i * 1000));
        assert!(!has_filter(|i| -i * 1000));
        assert!(has_filter(|i| i * 7 % 500 * 1000));
    }

    /// Loops over typed values give the zone maps, streams and filters of loops over `Value`s.
    #[test]
    fn typed_values_match_values() {
        let int = |i: i64| Value::Integer(i);
        let real = Value::Real;
        let text = |s: &str| Value::Text(s.into());
        let mix = |i: i64| i.wrapping_mul(0x5851_F42D_4C95_7F2D);
        let columns: Vec<(ColumnType, Vec<Value>)> = vec![
            (ColumnType::Integer, vec![]),
            (ColumnType::Integer, vec![Value::Null; 5]),
            (ColumnType::Integer, vec![Value::Null, int(i64::MAX), int(i64::MIN), Value::Null, int(3)]),
            (ColumnType::Integer, vec![int(i64::MIN); 3000]),
            (ColumnType::Integer, vec![int(i64::MAX); 3000]),
            (ColumnType::Integer, (0..3000).map(int).collect()),
            (ColumnType::Integer, (0..3000).map(|i| int(mix(i % 900))).collect()),
            (ColumnType::Integer, (0..3000).map(|i| if i % 7 == 0 { Value::Null } else { int(mix(i)) }).collect()),
            (ColumnType::Integer, (0..3000).map(|i| int(i % 40 * 1000)).collect()),
            (ColumnType::Integer, (0..3000).map(|i| int(i % 500 * 9)).collect()),
            (ColumnType::Real, vec![Value::Null; 5]),
            (ColumnType::Real, vec![real(f64::NAN); 3000]),
            (ColumnType::Real, vec![real(-0.0); 3000]),
            (ColumnType::Real, vec![real(1.5); 3000]),
            (ColumnType::Real, vec![real(0.0), real(-0.0), Value::Null]),
            (ColumnType::Real, vec![real(-0.0), real(0.0)]),
            (ColumnType::Real, vec![real(2.5), real(f64::NAN), real(1.0), Value::Null]),
            (ColumnType::Real, vec![real(2.5), real(f64::INFINITY), real(f64::NEG_INFINITY)]),
            (ColumnType::Real, (0..3000).map(|i| real(mix(i) as f64 / 7.0)).collect()),
            (ColumnType::Real, (0..3000).map(|i| real((i * 7919 % 1000) as f64 / 100.0)).collect()),
            (ColumnType::Text, vec![]),
            (ColumnType::Text, vec![Value::Null; 5]),
            (ColumnType::Text, vec![text("")]),
            (ColumnType::Text, vec![text("b"), Value::Null, text(""), text("\u{e9}"), text("a\0")]),
            (ColumnType::Text, vec![text(&"x".repeat(64)), text("y"), text("a")]),
            (ColumnType::Text, vec![text(&"x".repeat(65)), Value::Null, text("a")]),
            (ColumnType::Text, (0..3000).map(|i| text(&format!("{:05}", i))).collect()),
            (ColumnType::Text, (0..3000).map(|i| text(&format!("{:05}", 3000 - i))).collect()),
            (ColumnType::Text, (0..3000).map(|i| text(&format!("k{}", mix(i % 900)))).collect()),
            (ColumnType::Text, (0..3000).map(|i| text(&format!("k{}", mix(i % 40)))).collect()),
            (ColumnType::Text, (0..3000).map(|i| text(&"z".repeat((mix(i) & 63) as usize + 2))).collect()),
            (ColumnType::Text, (0..3000).map(|i| if i % 7 == 0 { Value::Null } else { text(&mix(i).to_string()) }).collect()),
        ];
        for (col_type, values) in &columns {
            let refs: Vec<&Value> = values.iter().collect();
            let typed = ColumnValues::of_column(*col_type, &refs);
            assert!(!matches!(typed, ColumnValues::Any(_)));
            let show = |z: ColumnZoneMap| format!("{:?}", z);
            let want = ColumnZoneMap::from_value_refs(*col_type, &refs);
            let (mut got, mut want_bytes) = (Vec::new(), Vec::new());
            encode_column_refs(*col_type, &refs, &mut want_bytes).unwrap();
            let distinct = typed.encode(*col_type, values.iter().map(|v| !v.is_null()), &mut got).unwrap();
            assert!(got == want_bytes, "{values:?}");
            assert_eq!(show(typed.zone_map(distinct.as_deref(), *col_type, values.len())), show(want));
            let present: Vec<&Value> = refs.iter().filter(|v| !v.is_null()).copied().collect();
            let sorted = present.is_sorted_by(|a, b| a.sql_cmp(b).is_le()) || present.is_sorted_by(|a, b| a.sql_cmp(b).is_ge());
            for budget in [256, 2000] {
                let want = BloomFilter::build_for_column_refs_budgeted(&refs, Some(budget))
                    .filter(|_| !sorted && *col_type != ColumnType::Real);
                assert_eq!(format!("{:?}", typed.bloom(distinct.as_deref(), budget)), format!("{want:?}"));
            }
        }
        let any = |col_type, value| matches!(ColumnValues::of_column(col_type, &[&value]), ColumnValues::Any(_));
        assert!(any(ColumnType::Real, int(1)) && any(ColumnType::Text, int(1)) && any(ColumnType::Blob, Value::Null));
    }

    #[test]
    fn a_kept_table_does_not_change_the_output() {
        let noise = |i: usize| crate::index::splitmix64(i as u64);
        let inputs: Vec<Vec<u8>> = vec![
            (0..200_000).map(|i| noise(i / 7 % 900) as u8).collect(),
            (0..40).map(|i| i as u8).collect(),
            (0..70_000).map(|i| noise(i) as u8 & 15).collect(),
            // This one takes a larger table.
            (0..1_100_000).map(|i| noise(i / 9 % 5000) as u8).collect(),
            (0..200_000).map(|i| noise(i / 7 % 900) as u8).collect(),
        ];
        for quality in [4, 6] {
            for raw in &inputs {
                let params = BrotliEncoderParams { quality, lgwin: 20, size_hint: raw.len(), ..Default::default() };
                let kept = brotli_compress(raw, &params, true).unwrap();
                assert!(kept == brotli_compress(raw, &params, false).unwrap(), "{} bytes", raw.len());
                assert!(decompress_brotli(&kept, raw.len()).unwrap() == *raw);
            }
            let table = TABLE.take();
            assert_eq!(table.as_ref().map(|t| t.slice().len()), Some(BROTLI_TABLE), "quality {quality}");
            TABLE.set(table);
        }
    }

    #[test]
    fn a_thread_can_compress_while_it_ends() {
        fn compress() {
            let raw = [7; 5000];
            let params = BrotliEncoderParams { quality: 4, size_hint: raw.len(), ..Default::default() };
            assert!(decompress_brotli(&brotli_compress(&raw, &params, true).unwrap(), raw.len()).unwrap() == raw);
        }
        struct AtEnd;
        impl Drop for AtEnd {
            fn drop(&mut self) {
                compress();
            }
        }
        thread_local! { static AT_END: AtEnd = const { AtEnd }; }
        // The system decides which of the two values goes first.
        std::thread::spawn(|| { AT_END.with(|_| ()); compress(); }).join().unwrap();
        std::thread::spawn(|| { compress(); AT_END.with(|_| ()); }).join().unwrap();
    }

    #[test]
    fn brotli_needs_the_exact_length() {
        for len in [32usize, 5000, 300_000, MAX_FIRST_OUTPUT + 70_000] {
            let raw: Vec<u8> = (0..len).map(|i| (i / 7 % 251) as u8).collect();
            let (algo, stored) = compress_bytes(&raw, CompressionProfile::Balanced).unwrap();
            assert!(algo == CompressionAlgo::Brotli);
            assert!(decompress_bytes(&stored, algo, len).unwrap() == raw);
            for wrong in [0, 1, len - 1, len + 1, len * 3] {
                assert!(decompress_bytes(&stored, algo, wrong).is_err(), "{wrong} for {len}");
            }
            assert!(decompress_bytes(&stored[..stored.len() / 2], algo, len).is_err());
            assert!(decompress_bytes(&[], algo, len).is_err());
        }
    }
}
