//! Experiment for issue #33: immutable text dictionaries shared by a group of pages.
//!
//! Nothing here ships. The prototype rewrites a vacuumed database into its own file, so every
//! size below is the length of a real file with pages, dictionary blocks and catalog.
//! Decision and results: `docs/experiments/33-shared-dictionaries.md`.
//!
//! Measure with
//! `cargo test --release --test experiment_33_shared_dictionaries -- --ignored --nocapture`.
//! Set `SQUISHDB_EXP33_FLIGHTS` to a folder with the nycflights13 CSV files to include real data.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::hint::black_box;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use squishdb::encoding::{decode_column_vector, decode_i64_stream, encode_i64_stream};
use squishdb::pax::{
    compress_bytes, decompress_bytes, encode_pax_page, CompressionAlgo, CompressionProfile,
    PaxHeader,
};
use squishdb::shared::Shared;
use squishdb::storage::{read_pax_header_from_file, Catalog, PageMeta, StorageFile};
use squishdb::types::{
    read_exact, read_slice, read_u8, read_uvarint, write_uvarint, ColumnType, Error, Result, Value,
};
use squishdb::vector::{ColumnVector, TextBuffer};
use squishdb::{Database, DbOptions};

const PROFILE: CompressionProfile = CompressionProfile::Balanced;
const PAGE_ROWS: usize = 16_384;
const DATA_START: u64 = 1024;
const DICT_TAG: u8 = 1;
const RAW_TAG: u8 = 2;
/// Text codec tag that no release assigns. Prototype files only.
const SHARED_TAG: u8 = 3;
/// Codes index the shared dictionary followed by the page's exceptions.
const DIRECT: u8 = 0;
/// The page lists the shared entries it uses, so its codes stay as narrow as today.
const SUBSET: u8 = 1;

// ---------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------

fn write_front_coded(entries: &[&str], out: &mut Vec<u8>) {
    write_uvarint(entries.len() as u64, out);
    let mut prev: &[u8] = &[];
    for entry in entries {
        let entry = entry.as_bytes();
        let prefix = prev.iter().zip(entry).take_while(|(a, b)| a == b).count();
        write_uvarint(prefix as u64, out);
        write_uvarint((entry.len() - prefix) as u64, out);
        out.extend_from_slice(&entry[prefix..]);
        prev = entry;
    }
}

fn read_front_coded(buf: &[u8], pos: &mut usize) -> Result<TextBuffer> {
    let corrupt = |what: &str| Error::Corruption(format!("Shared dictionary: {what}"));
    let count = read_uvarint(buf, pos)? as usize;
    if count > (buf.len() - *pos) / 2 {
        return Err(corrupt("entry count exceeds remaining bytes"));
    }
    let mut out = TextBuffer::with_capacity(count, count * 8);
    let mut prev: Vec<u8> = Vec::new();
    for _ in 0..count {
        let prefix = read_uvarint(buf, pos)? as usize;
        let suffix_len = read_uvarint(buf, pos)? as usize;
        if prefix > prev.len() {
            return Err(corrupt("prefix exceeds previous entry"));
        }
        prev.truncate(prefix);
        prev.extend_from_slice(read_slice(buf, pos, suffix_len)?);
        out.push(std::str::from_utf8(&prev).map_err(|_| corrupt("invalid UTF-8"))?);
    }
    Ok(out)
}

/// Length of the validity prefix in an encoded column chunk.
fn validity_len(raw: &[u8], rows: usize) -> usize {
    if raw[0] == 2 { 1 + rows.div_ceil(8) } else { 1 }
}

/// Encodes one page against a shared vocabulary. `ids` maps a shared value to its entry number.
fn encode_shared(
    validity: &[u8],
    values: &[&str],
    dict_id: u64,
    ids: &HashMap<&str, usize>,
    mode: u8,
) -> Vec<u8> {
    let mut used: Vec<usize> = Vec::new();
    let mut local: Vec<&str> = Vec::new();
    for v in values.iter().copied().collect::<HashSet<_>>() {
        match ids.get(v) {
            Some(&id) => used.push(id),
            None => local.push(v),
        }
    }
    used.sort_unstable();
    local.sort_unstable();
    let base = if mode == DIRECT { ids.len() } else { used.len() };
    let local_code: HashMap<&str, usize> =
        local.iter().enumerate().map(|(i, &v)| (v, base + i)).collect();
    let subset_code: HashMap<usize, usize> =
        used.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    let codes: Vec<i64> = values
        .iter()
        .map(|v| match ids.get(v) {
            Some(id) if mode == DIRECT => *id as i64,
            Some(id) => subset_code[id] as i64,
            None => local_code[v] as i64,
        })
        .collect();

    let mut out = validity.to_vec();
    out.push(SHARED_TAG);
    write_uvarint(dict_id, &mut out);
    out.push(mode);
    write_front_coded(&local, &mut out);
    if mode == SUBSET {
        write_uvarint(used.len() as u64, &mut out);
        let used: Vec<i64> = used.iter().map(|&u| u as i64).collect();
        encode_i64_stream(&used, &mut out);
    }
    encode_i64_stream(&codes, &mut out);
    out
}

fn encode_raw(validity: &[u8], values: &[&str]) -> Vec<u8> {
    let mut out = validity.to_vec();
    out.push(RAW_TAG);
    let lengths: Vec<i64> = values.iter().map(|v| v.len() as i64).collect();
    encode_i64_stream(&lengths, &mut out);
    values.iter().for_each(|v| out.extend_from_slice(v.as_bytes()));
    out
}

/// The released dictionary layout, without the encoder's limit of 3 distinct values in 4 rows.
fn encode_local_dict(validity: &[u8], values: &[&str]) -> Vec<u8> {
    let mut entries = values.to_vec();
    entries.sort_unstable();
    entries.dedup();
    let ids: HashMap<&str, i64> = entries.iter().zip(0..).map(|(&v, i)| (v, i)).collect();
    let mut out = validity.to_vec();
    out.push(DICT_TAG);
    write_front_coded(&entries, &mut out);
    encode_i64_stream(&values.iter().map(|v| ids[v]).collect::<Vec<_>>(), &mut out);
    out
}

/// Decodes a text chunk. `dict` loads the shared dictionary if the chunk references one.
fn decode_chunk(
    raw: &[u8],
    rows: usize,
    dict: &mut dyn FnMut(u64) -> Result<Rc<TextBuffer>>,
) -> Result<ColumnVector> {
    let corrupt = |what: &str| Error::Corruption(format!("Shared chunk: {what}"));
    let mut pos = 0;
    let valid: Option<Vec<bool>> = match read_u8(raw, &mut pos)? {
        2 => {
            let bits = read_slice(raw, &mut pos, rows.div_ceil(8))?;
            Some((0..rows).map(|i| bits[i / 8] & (1 << (i % 8)) != 0).collect())
        }
        _ => None,
    };
    if raw.get(pos) != Some(&SHARED_TAG) || raw[0] == 1 {
        return decode_column_vector(ColumnType::Text, raw, &mut 0, rows);
    }
    pos += 1;
    let shared = dict(read_uvarint(raw, &mut pos)?)?;
    let mode = read_u8(raw, &mut pos)?;
    let local = read_front_coded(raw, &mut pos)?;
    let mut page_dict = match mode {
        DIRECT => (*shared).clone(),
        SUBSET => {
            let count = read_uvarint(raw, &mut pos)? as usize;
            if count > shared.len() {
                return Err(corrupt("subset is larger than the dictionary"));
            }
            let mut subset = TextBuffer::with_capacity(count + local.len(), count * 8);
            for id in decode_i64_stream(raw, &mut pos, count)? {
                let entry = usize::try_from(id).ok().and_then(|id| shared.get(id));
                subset.push(entry.ok_or_else(|| corrupt("subset entry out of bounds"))?);
            }
            subset
        }
        _ => return Err(corrupt("unknown mode")),
    };
    (0..local.len()).for_each(|i| page_dict.push(local.as_str_at(i)));

    let non_null = valid.as_ref().map_or(rows, |v| v.iter().filter(|&&ok| ok).count());
    let mut next = decode_i64_stream(raw, &mut pos, non_null)?.into_iter();
    let mut codes = vec![0u32; rows];
    for (i, code) in codes.iter_mut().enumerate() {
        if valid.as_ref().map_or(true, |v| v[i]) {
            let c = next.next().unwrap();
            if c < 0 || c as usize >= page_dict.len() {
                return Err(corrupt("code out of bounds"));
            }
            *code = c as u32;
        }
    }
    Ok(ColumnVector::DictText { dict: page_dict, codes, valid })
}

fn vector_values(v: &ColumnVector) -> Vec<Option<String>> {
    let (text, codes, valid) = match v {
        ColumnVector::DictText { dict, codes, valid } => (dict, Some(codes), valid),
        ColumnVector::Text { data, valid } => (data, None, valid),
        other => panic!("not a text column: {other:?}"),
    };
    let rows = codes.map_or(text.len(), |c| c.len());
    (0..rows)
        .map(|i| {
            let ok = valid.as_ref().map_or(true, |v| v[i]);
            ok.then(|| text.as_str_at(codes.map_or(i, |c| c[i] as usize)).to_string())
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Prototype file: 1,024-byte header, pages, dictionary blocks, catalog with a directory
// ---------------------------------------------------------------------------

/// One directory entry in the catalog.
#[derive(Clone, Debug)]
struct DictEntry {
    id: u64,
    offset: u64,
    stored_len: u32,
    raw_len: u32,
    algo: CompressionAlgo,
    crc: u32,
}

struct SourcePage {
    meta: PageMeta,
    header: PaxHeader,
    chunks: Vec<Vec<u8>>, // rowids first
    text: HashMap<usize, (Vec<u8>, ColumnVector)>,
}

struct Source {
    len: u64,
    catalog: Catalog,
    pages: Vec<SourcePage>,
    text_cols: Vec<usize>,
}

impl Source {
    fn load(path: &Path) -> Source {
        let (_storage, catalog) = StorageFile::open_readonly(path).unwrap();
        assert_eq!(catalog.tables.len(), 1);
        assert!(catalog.indexes.is_empty());
        let columns = &catalog.tables[0].schema.columns;
        let text_cols: Vec<usize> =
            (0..columns.len()).filter(|&i| columns[i].col_type == ColumnType::Text).collect();
        let mut file = File::open(path).unwrap();
        let mut pages = Vec::new();
        for meta in &catalog.tables[0].pages {
            let (base, header) = read_pax_header_from_file(&mut file, meta).unwrap();
            file.seek(SeekFrom::Start(base)).unwrap();
            let mut chunks = Vec::new();
            for cm in std::iter::once(&header.rowids_chunk).chain(&header.col_chunks) {
                let mut chunk = vec![0; cm.stored_len as usize];
                file.read_exact(&mut chunk).unwrap();
                chunks.push(chunk);
            }
            let mut text = HashMap::new();
            for &c in &text_cols {
                let cm = &header.col_chunks[c];
                let raw = decompress_bytes(&chunks[c + 1], cm.algo, cm.raw_len as usize).unwrap();
                let v = decode_column_vector(ColumnType::Text, &raw, &mut 0, header.row_count);
                text.insert(c, (raw, v.unwrap()));
            }
            pages.push(SourcePage { meta: (**meta).clone(), header, chunks, text });
        }
        Source { len: std::fs::metadata(path).unwrap().len(), catalog, pages, text_cols }
    }

    fn non_null(&self, page: usize, col: usize) -> Vec<&str> {
        let (text, codes, valid) = match &self.pages[page].text[&col].1 {
            ColumnVector::DictText { dict, codes, valid } => (dict, Some(codes), valid),
            ColumnVector::Text { data, valid } => (data, None, valid),
            other => panic!("not a text column: {other:?}"),
        };
        (0..self.pages[page].header.row_count)
            .filter(|&i| valid.as_ref().map_or(true, |v| v[i]))
            .map(|i| text.as_str_at(codes.map_or(i, |c| c[i] as usize)))
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Variant {
    /// The chunks the current encoder wrote.
    Local,
    /// Every text chunk uses the lengths-and-bytes codec.
    Raw,
    /// Control without sharing: also try a page dictionary where the encoder gives up on one.
    /// Uses the released dictionary tag, so it separates that gain from the gain of sharing.
    LocalDict,
    /// `VACUUM` sees the whole group. Every page references the dictionary, even at a loss.
    Forced,
    /// `VACUUM` sees the whole group. Pages and groups keep local chunks if those are smaller.
    Chosen,
    /// The first checkpoint of a group (2 pages) fixes the dictionary. Later pages add exceptions.
    Append,
}

const ALL_VARIANTS: [Variant; 6] = [
    Variant::Local,
    Variant::Raw,
    Variant::LocalDict,
    Variant::Forced,
    Variant::Chosen,
    Variant::Append,
];

type Chunk = (Vec<u8>, CompressionAlgo, Vec<u8>); // raw, algorithm, stored

fn compress(raw: Vec<u8>) -> Chunk {
    let (algo, stored) = compress_bytes(&raw, PROFILE).unwrap();
    (raw, algo, stored)
}

/// Encodes one column of one page group. Returns the dictionary block and the replaced chunks.
fn encode_group(
    src: &Source,
    col: usize,
    group: &[usize],
    variant: Variant,
    dict_id: u64,
) -> Option<(Chunk, Vec<(usize, Chunk)>)> {
    let values: Vec<Vec<&str>> = group.iter().map(|&p| src.non_null(p, col)).collect();
    let mut page_count: BTreeMap<&str, usize> = BTreeMap::new();
    let vocabulary_pages = if variant == Variant::Append { 2 } else { group.len() };
    for page in &values[..vocabulary_pages.min(group.len())] {
        for v in page.iter().copied().collect::<HashSet<_>>() {
            *page_count.entry(v).or_default() += 1;
        }
    }
    // With the whole group in view, a value on one page is cheaper as that page's exception.
    let min_pages = if variant == Variant::Append { 1 } else { 2 };
    let shared: Vec<&str> =
        page_count.iter().filter(|(_, &n)| n >= min_pages).map(|(&v, _)| v).collect();
    let ids: HashMap<&str, usize> = shared.iter().enumerate().map(|(i, &v)| (v, i)).collect();
    let mut block = Vec::new();
    write_front_coded(&shared, &mut block);
    let block = compress(block);

    let mut replaced = Vec::new();
    let mut saved = 0i64;
    for (page, values) in group.iter().zip(&values) {
        if values.is_empty() {
            continue;
        }
        let sp = &src.pages[*page];
        let raw = &sp.text[&col].0;
        let validity = &raw[..validity_len(raw, sp.header.row_count)];
        let best = [DIRECT, SUBSET]
            .map(|mode| compress(encode_shared(validity, values, dict_id, &ids, mode)))
            .into_iter()
            .min_by_key(|c| c.2.len())
            .unwrap();
        let gain = sp.chunks[col + 1].len() as i64 - best.2.len() as i64;
        if gain > 0 || variant == Variant::Forced {
            saved += gain;
            replaced.push((*page, best));
        }
    }
    // A directory entry takes about 24 bytes in the raw catalog.
    if variant == Variant::Chosen && saved <= block.2.len() as i64 + 24 {
        return None;
    }
    Some((block, replaced))
}

struct Built {
    len: u64,
    dict_blocks: usize,
    dict_bytes: u64,
    catalog_bytes: u64,
}

fn build(src: &Source, variant: Variant, group_pages: usize, path: &Path) -> Built {
    let mut catalog = src.catalog.clone();
    let mut chunks: Vec<Vec<Vec<u8>>> = src.pages.iter().map(|p| p.chunks.clone()).collect();
    let mut headers: Vec<PaxHeader> = src.pages.iter().map(|p| p.header.clone()).collect();
    let mut blocks: Vec<Chunk> = Vec::new();
    let mut replace = |page: usize, col: usize, (raw, algo, stored): Chunk| {
        let cm = &mut headers[page].col_chunks[col];
        cm.algo = algo;
        cm.raw_len = raw.len() as u32;
        cm.stored_len = stored.len() as u32;
        cm.crc32 = crc32fast::hash(&stored);
        chunks[page][col + 1] = stored;
    };
    let all_pages: Vec<usize> = (0..src.pages.len()).collect();
    for &col in &src.text_cols {
        if matches!(variant, Variant::Raw | Variant::LocalDict) {
            for &p in &all_pages {
                let (raw, _) = &src.pages[p].text[&col];
                let validity = &raw[..validity_len(raw, src.pages[p].header.row_count)];
                if validity[0] == 1 {
                    continue;
                }
                let values = src.non_null(p, col);
                if variant == Variant::Raw {
                    replace(p, col, compress(encode_raw(validity, &values)));
                } else {
                    let chunk = compress(encode_local_dict(validity, &values));
                    if chunk.2.len() < src.pages[p].chunks[col + 1].len() {
                        replace(p, col, chunk);
                    }
                }
            }
        } else if variant != Variant::Local {
            for group in all_pages.chunks(group_pages) {
                let id = blocks.len() as u64;
                if let Some((block, pages)) = encode_group(src, col, group, variant, id) {
                    blocks.push(block);
                    pages.into_iter().for_each(|(p, chunk)| replace(p, col, chunk));
                }
            }
        }
    }

    let mut out = vec![0u8; DATA_START as usize];
    for (i, meta) in catalog.tables[0].pages.iter_mut().enumerate() {
        let mut hbytes = Vec::new();
        headers[i].write_bytes(&mut hbytes);
        let mut page = (hbytes.len() as u32).to_le_bytes().to_vec();
        page.extend_from_slice(&crc32fast::hash(&hbytes).to_le_bytes());
        page.extend_from_slice(&hbytes);
        chunks[i].iter().for_each(|c| page.extend_from_slice(c));
        meta.offset = out.len() as u64;
        meta.stored_len = page.len() as u32;
        meta.raw_pax_len = headers[i].rowids_chunk.raw_len
            + headers[i].col_chunks.iter().map(|c| c.raw_len).sum::<u32>();
        meta.crc32 = crc32fast::hash(&page);
        out.extend_from_slice(&page);
    }
    let mut directory = Vec::new();
    let mut dict_bytes = 0;
    for (id, (raw, algo, stored)) in blocks.iter().enumerate() {
        write_uvarint(id as u64, &mut directory);
        write_uvarint(out.len() as u64, &mut directory);
        write_uvarint(stored.len() as u64, &mut directory);
        write_uvarint(raw.len() as u64, &mut directory);
        directory.push(*algo as u8);
        directory.extend_from_slice(&crc32fast::hash(stored).to_le_bytes());
        out.extend_from_slice(stored);
        dict_bytes += stored.len() as u64;
    }
    // Without a directory, the catalog and the file are byte for byte what `VACUUM` wrote.
    let mut raw_catalog = catalog.serialize();
    let catalog_len = raw_catalog.len() as u64;
    raw_catalog.extend_from_slice(&directory);
    let (algo, stored) = compress_bytes(&raw_catalog, CompressionProfile::Max).unwrap();
    let fields = [
        out.len() as u64,
        stored.len() as u64,
        raw_catalog.len() as u64,
        algo as u64,
        crc32fast::hash(&stored) as u64,
        catalog_len,
    ];
    for (i, f) in fields.iter().enumerate() {
        out[i * 8..i * 8 + 8].copy_from_slice(&f.to_le_bytes());
    }
    out.extend_from_slice(&stored);
    std::fs::write(path, &out).unwrap();
    Built {
        len: out.len() as u64,
        dict_blocks: blocks.len(),
        dict_bytes,
        catalog_bytes: stored.len() as u64,
    }
}

/// Reads a prototype file and counts its I/O.
struct Reader {
    file: File,
    pages: Vec<Shared<PageMeta>>,
    dicts: HashMap<u64, DictEntry>,
    cache: HashMap<u64, Rc<TextBuffer>>,
    reads: usize,
    bytes: u64,
}

impl Reader {
    fn open(path: &Path) -> Result<Reader> {
        let mut file = File::open(path)?;
        let mut head = [0u8; DATA_START as usize];
        file.read_exact(&mut head)?;
        let f = |i: usize| u64::from_le_bytes(head[i * 8..i * 8 + 8].try_into().unwrap());
        let mut stored = vec![0u8; f(1) as usize];
        file.seek(SeekFrom::Start(f(0)))?;
        file.read_exact(&mut stored)?;
        if crc32fast::hash(&stored) as u64 != f(4) {
            return Err(Error::Corruption("Prototype catalog CRC32 mismatch".into()));
        }
        let raw = decompress_bytes(&stored, CompressionAlgo::from_u8(f(3) as u8)?, f(2) as usize)?;
        let (catalog, directory) = raw.split_at(f(5) as usize);
        let catalog = Catalog::deserialize(catalog)?;
        let mut dicts = HashMap::new();
        let mut pos = 0;
        while pos < directory.len() {
            let entry = DictEntry {
                id: read_uvarint(directory, &mut pos)?,
                offset: read_uvarint(directory, &mut pos)?,
                stored_len: read_uvarint(directory, &mut pos)? as u32,
                raw_len: read_uvarint(directory, &mut pos)? as u32,
                algo: CompressionAlgo::from_u8(read_u8(directory, &mut pos)?)?,
                crc: u32::from_le_bytes(read_exact::<4>(directory, &mut pos)?),
            };
            dicts.insert(entry.id, entry);
        }
        Ok(Reader {
            file,
            pages: catalog.tables[0].pages.clone(),
            dicts,
            cache: HashMap::new(),
            reads: 2,
            bytes: DATA_START + stored.len() as u64,
        })
    }

    fn read_column(&mut self, page: usize, col: usize) -> Result<ColumnVector> {
        let meta = &self.pages[page];
        let (base, header) = read_pax_header_from_file(&mut self.file, meta)?;
        let cm = &header.col_chunks[col];
        let mut stored = vec![0u8; cm.stored_len as usize];
        self.file.seek(SeekFrom::Start(base + cm.rel_offset as u64))?;
        self.file.read_exact(&mut stored)?;
        self.reads += 3;
        self.bytes += base - meta.offset + stored.len() as u64;
        if crc32fast::hash(&stored) != cm.crc32 {
            return Err(Error::Corruption("Prototype chunk CRC32 mismatch".into()));
        }
        let raw = decompress_bytes(&stored, cm.algo, cm.raw_len as usize)?;
        let (file, dicts, cache) = (&mut self.file, &self.dicts, &mut self.cache);
        let (reads, bytes) = (&mut self.reads, &mut self.bytes);
        decode_chunk(&raw, header.row_count, &mut |id| {
            if let Some(d) = cache.get(&id) {
                return Ok(d.clone());
            }
            let e = dicts
                .get(&id)
                .ok_or_else(|| Error::Corruption(format!("Missing shared dictionary {id}")))?;
            let mut stored = vec![0u8; e.stored_len as usize];
            file.seek(SeekFrom::Start(e.offset))?;
            file.read_exact(&mut stored)?;
            *reads += 1;
            *bytes += stored.len() as u64;
            if crc32fast::hash(&stored) != e.crc {
                return Err(Error::Corruption(format!("Shared dictionary {id} CRC32 mismatch")));
            }
            let raw = decompress_bytes(&stored, e.algo, e.raw_len as usize)?;
            let dict = Rc::new(read_front_coded(&raw, &mut 0)?);
            cache.insert(id, dict.clone());
            Ok(dict)
        })
    }

    fn cached_dict_bytes(&self) -> usize {
        self.cache.values().map(|d| d.byte_len() + 8 * (d.len() + 1)).sum()
    }
}

// ---------------------------------------------------------------------------
// Data
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 11) % n as u64) as usize
    }
    /// Skewed towards 0, like product or customer popularity.
    fn skewed(&mut self, n: usize) -> usize {
        let u = (self.next() >> 11) as f64 / (1u64 << 53) as f64;
        ((n as f64).powf(u) as usize).min(n) - 1
    }
}

/// A product-like name. The same `id` always gives the same text.
fn name(id: usize) -> String {
    const A: [&str; 8] = ["steel", "oak", "blue", "compact", "garden", "travel", "kids", "pro"];
    const B: [&str; 8] = ["lamp", "chair", "bottle", "router", "drill", "jacket", "helmet", "desk"];
    let h = Rng((id as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)).next();
    format!("{} {} {:06x}", A[id % 8], B[id / 8 % 8], h >> 40)
}

const CASES: [&str; 7] = [
    "8 stable categories",
    "5,000 stable names, skewed",
    "5,000 stable names, uniform",
    "slow drift",
    "disjoint pages",
    "rare new values",
    "near-unique",
];

/// The text for one row, or NULL for 1 row in 20.
fn case_value(case: usize, row: usize, page_rows: usize, rng: &mut Rng) -> Value {
    if rng.below(20) == 0 {
        return Value::Null;
    }
    let page = row / page_rows;
    let id = match case {
        0 => rng.below(8),
        1 => rng.skewed(5_000),
        2 => rng.below(5_000),
        3 => page * 125 + rng.below(2_000), // 2,000 live values, 125 replaced per page
        4 => page * 2_000 + rng.below(2_000),
        5 if rng.below(100) == 0 => 1_000_000 + row,
        5 => rng.below(200),
        _ if rng.below(10) == 0 => rng.below(1_000),
        _ => 1_000_000 + row,
    };
    Value::Text(name(id))
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("squishdb_exp33_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_db(path: &Path, ddl: &str, rows: Vec<Vec<Value>>, page_rows: usize) -> Source {
    let options = DbOptions { page_rows, compression: PROFILE, ..Default::default() };
    let mut db = Database::open_with_options(path, options).unwrap();
    db.execute(ddl).unwrap();
    db.bulk_insert("t", rows).unwrap();
    db.vacuum().unwrap();
    drop(db);
    Source::load(path)
}

fn case_source(dir: &Path, case: usize, pages: usize, page_rows: usize) -> Source {
    case_source_stored(dir, case, pages, page_rows, page_rows)
}

/// The rows of `pages` pages of `page_rows`, stored with another page size.
fn case_source_stored(
    dir: &Path,
    case: usize,
    pages: usize,
    page_rows: usize,
    stored_page_rows: usize,
) -> Source {
    let mut rng = Rng(0x5EED + case as u64);
    let rows = (0..pages * page_rows)
        .map(|r| vec![Value::Integer(r as i64 + 1), case_value(case, r, page_rows, &mut rng)])
        .collect();
    let path = dir.join(format!("case{case}-{stored_page_rows}.sqdb"));
    write_db(&path, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)", rows, stored_page_rows)
}

// ---------------------------------------------------------------------------
// Correctness
// ---------------------------------------------------------------------------

#[test]
fn shared_dictionaries_round_trip_across_groups_and_reopen() {
    let dir = TempDir::new("roundtrip");
    for case in 0..CASES.len() {
        // 7 pages in groups of 3 leave a last group with a single page.
        let src = case_source(&dir.0, case, 7, 256);
        let path = dir.0.join("proto");
        for variant in ALL_VARIANTS {
            let built = build(&src, variant, 3, &path);
            if variant == Variant::Local {
                assert_eq!(built.len, src.len, "the baseline must match the VACUUM file");
            }
            if variant == Variant::Forced {
                assert_eq!(built.dict_blocks, 3);
            }
            // Every read uses a fresh handle, so nothing survives from the writer.
            for page in 0..src.pages.len() {
                let got = Reader::open(&path).unwrap().read_column(page, 1).unwrap();
                let want = vector_values(&src.pages[page].text[&1].1);
                assert!(want.iter().any(|v| v.is_none()) && want.iter().any(|v| v.is_some()));
                assert_eq!(vector_values(&got), want, "{} {variant:?} page {page}", CASES[case]);
            }
        }
    }
}

#[test]
fn all_null_and_constant_pages_and_awkward_text_round_trip() {
    let dir = TempDir::new("edges");
    let texts = ["", "é", "êa", "a", "aa", "a\0b", "日本", "日本語"];
    let rows = (0..64 * 4)
        .map(|r| {
            let v = match r / 64 {
                0 => Value::Null,
                1 => Value::Text("same".into()),
                _ if r % 9 == 0 => Value::Null,
                _ => Value::Text(texts[r % 8].into()),
            };
            vec![Value::Integer(r as i64), v]
        })
        .collect();
    let ddl = "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)";
    let src = write_db(&dir.0.join("e.sqdb"), ddl, rows, 64);
    let path = dir.0.join("proto");
    for &variant in &ALL_VARIANTS[1..] {
        build(&src, variant, 4, &path);
        let mut reader = Reader::open(&path).unwrap();
        for page in 0..4 {
            let got = vector_values(&reader.read_column(page, 1).unwrap());
            assert_eq!(got, vector_values(&src.pages[page].text[&1].1), "{variant:?} {page}");
        }
    }
}

#[test]
fn missing_or_corrupt_dictionary_fails() {
    let dir = TempDir::new("corrupt");
    let src = case_source(&dir.0, 1, 4, 256);
    let path = dir.0.join("proto");
    build(&src, Variant::Forced, 4, &path);
    let good = std::fs::read(&path).unwrap();
    let entry = Reader::open(&path).unwrap().dicts[&0].clone();

    // Any changed byte in the dictionary block.
    for i in 0..entry.stored_len as usize {
        let mut bad = good.clone();
        bad[entry.offset as usize + i] ^= 0x40;
        std::fs::write(&path, &bad).unwrap();
        let err = Reader::open(&path).unwrap().read_column(0, 1).unwrap_err();
        assert!(err.to_string().contains("Shared dictionary 0 CRC32"), "{err}");
    }
    std::fs::write(&path, &good).unwrap();

    // No directory entry, and an entry that points past the end of the file.
    let mut reader = Reader::open(&path).unwrap();
    reader.dicts.clear();
    let err = reader.read_column(0, 1).unwrap_err();
    assert!(err.to_string().contains("Missing shared dictionary 0"), "{err}");
    let mut reader = Reader::open(&path).unwrap();
    reader.dicts.get_mut(&0).unwrap().offset = good.len() as u64;
    assert!(reader.read_column(0, 1).is_err());

    // A valid dictionary with fewer entries than the page expects.
    let (raw, _) = &src.pages[0].text[&1];
    let values = src.non_null(0, 1);
    let mut shared = values.clone();
    shared.sort_unstable();
    shared.dedup();
    let ids = shared.iter().enumerate().map(|(i, &v)| (v, i)).collect();
    for mode in [DIRECT, SUBSET] {
        let chunk = encode_shared(&raw[..validity_len(raw, 256)], &values, 0, &ids, mode);
        let mut full = TextBuffer::empty();
        shared.iter().for_each(|v| full.push(v));
        let full = Rc::new(full);
        assert!(decode_chunk(&chunk, 256, &mut |_| Ok(full.clone())).is_ok());
        let short = Rc::new(TextBuffer::from_single(shared[0].to_string()));
        assert!(decode_chunk(&chunk, 256, &mut |_| Ok(short.clone())).is_err());
        // Truncated chunks fail, they never return wrong rows.
        for cut in 0..chunk.len() {
            assert!(decode_chunk(&chunk[..cut], 256, &mut |_| Ok(full.clone())).is_err());
        }
        // The released decoder refuses the tag.
        let err = decode_column_vector(ColumnType::Text, &chunk, &mut 0, 256).unwrap_err();
        assert!(err.to_string().contains("Unknown bytes codec tag: 3"), "{err}");
    }
}

// ---------------------------------------------------------------------------
// Measurement
// ---------------------------------------------------------------------------

fn pct(new: u64, old: u64) -> f64 {
    (new as f64 / old as f64 - 1.0) * 100.0
}

fn median(mut v: Vec<f64>) -> (f64, f64, f64) {
    v.sort_by(|a, b| a.total_cmp(b));
    (v[v.len() / 2], v[0], v[v.len() - 1])
}

/// Stored bytes a page's own dictionary costs: the chunk minus the same chunk without it.
fn dictionary_overhead(src: &Source, page: usize, col: usize) -> Option<(usize, usize)> {
    let p = &src.pages[page];
    let (raw, _) = &p.text[&col];
    let v = validity_len(raw, p.header.row_count);
    if raw[0] == 1 || raw[v] != DICT_TAG {
        return None;
    }
    let mut pos = v + 1;
    read_front_coded(raw, &mut pos).unwrap();
    let mut rest = raw[..v].to_vec();
    rest.extend_from_slice(&raw[pos..]);
    let stored = p.chunks[col + 1].len();
    Some((stored.saturating_sub(compress(rest).2.len()), stored))
}

fn report_overhead(src: &Source) {
    println!("  column | pages dict/raw/const | entries/page | also on previous page | dictionary bytes | of column | per page min..max | of file");
    for &col in &src.text_cols {
        let mut tags = [0usize; 3];
        let (mut dict, mut chunk) = (0, 0);
        let mut per_page = Vec::new();
        let (mut entries, mut seen_before) = (0usize, 0usize);
        let mut prev: HashSet<&str> = HashSet::new();
        for page in 0..src.pages.len() {
            let raw = &src.pages[page].text[&col].0;
            if raw[0] != 1 {
                tags[raw[validity_len(raw, src.pages[page].header.row_count)] as usize] += 1;
            }
            chunk += src.pages[page].chunks[col + 1].len();
            if let Some((d, _)) = dictionary_overhead(src, page, col) {
                dict += d;
                per_page.push(d);
            }
            let cur: HashSet<&str> = src.non_null(page, col).into_iter().collect();
            if page > 0 {
                entries += cur.len();
                seen_before += cur.intersection(&prev).count();
            }
            prev = cur;
        }
        println!(
            "  {:<15} | {:>4}/{}/{} | {:>6} | {:>5.1}% | {:>8} | {:>5.1}% | {}..{} | {:.1}%",
            src.catalog.tables[0].schema.columns[col].name,
            tags[1],
            tags[2],
            tags[0],
            entries / (src.pages.len() - 1).max(1),
            100.0 * seen_before as f64 / entries.max(1) as f64,
            dict,
            100.0 * dict as f64 / chunk as f64,
            per_page.iter().min().unwrap_or(&0),
            per_page.iter().max().unwrap_or(&0),
            100.0 * dict as f64 / src.len as f64,
        );
    }
}

fn report_sizes(src: &Source, group: usize, path: &Path) {
    let local = build(src, Variant::Local, group, path);
    assert_eq!(local.len, src.len, "the baseline must match the VACUUM file");
    println!("  file size: local {} (catalog {})", local.len, local.catalog_bytes);
    for &variant in &ALL_VARIANTS[1..] {
        let b = build(src, variant, group, path);
        println!(
            "  {:<9} group {group:>2}: {:>9} ({:+.2}%, saves {:>7}) dictionaries {} = {} bytes, catalog {:+}",
            format!("{variant:?}"),
            b.len,
            pct(b.len, local.len),
            local.len as i64 - b.len as i64,
            b.dict_blocks,
            b.dict_bytes,
            b.catalog_bytes as i64 - local.catalog_bytes as i64,
        );
    }
}

/// Drops this file from the Windows cache, so the next read goes to the drive.
fn evict(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
        drop(std::fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_NO_BUFFERING).open(path));
    }
    #[cfg(not(windows))]
    let _ = path;
}

fn report_reads(src: &Source, col: usize, group: usize, dir: &Path) {
    let paths = [dir.join("read_local"), dir.join("read_shared")];
    build(src, Variant::Local, group, &paths[0]);
    build(src, Variant::Chosen, group, &paths[1]);
    let pages = src.pages.len();
    let mut rng = Rng(77);
    let (mut lookup, mut scan) = ([Vec::new(), Vec::new()], [Vec::new(), Vec::new()]);
    let mut io = [[(0, 0); 2]; 2];
    let mut cache = 0;
    for round in 0..81 {
        let page = rng.below(pages);
        for i in 0..2 {
            let i = (i + round) % 2;
            evict(&paths[i]);
            let t = Instant::now();
            let mut r = Reader::open(&paths[i]).unwrap();
            let open = (r.reads, r.bytes);
            black_box(r.read_column(page, col).unwrap());
            lookup[i].push(t.elapsed().as_secs_f64() * 1e6);
            io[i][0] = (r.reads - open.0, r.bytes - open.1);

            if round % 4 != 0 {
                continue;
            }
            evict(&paths[i]);
            let t = Instant::now();
            let mut r = Reader::open(&paths[i]).unwrap();
            let open = (r.reads, r.bytes);
            (0..pages).for_each(|p| drop(black_box(r.read_column(p, col).unwrap())));
            scan[i].push(t.elapsed().as_secs_f64() * 1e6);
            io[i][1] = (r.reads - open.0, r.bytes - open.1);
            cache = r.cached_dict_bytes();
        }
    }
    let page_dicts: usize = (0..pages)
        .map(|p| match &src.pages[p].text[&col].1 {
            ColumnVector::DictText { dict, .. } => dict.byte_len() + 8 * (dict.len() + 1),
            _ => 0,
        })
        .sum();
    for (what, times, k) in [("cold lookup", &lookup, 0), ("cold scan", &scan, 1)] {
        let ratios = times[0].iter().zip(&times[1]).map(|(l, s)| s / l).collect();
        let (mid, lo, hi) = median(ratios);
        println!(
            "  {what:<11}: local {:.0} us, {} reads, {} bytes; shared {:.0} us, {} reads, {} bytes; ratio {mid:.2} ({lo:.2}..{hi:.2}), ratio of fastest {:.2}",
            median(times[0].clone()).0, io[0][k].0, io[0][k].1,
            median(times[1].clone()).0, io[1][k].0, io[1][k].1,
            median(times[1].clone()).1 / median(times[0].clone()).1,
        );
    }
    println!("  decoded dictionaries: {page_dicts} bytes in all pages today, {cache} bytes shared");
}

/// Checkpoint encoding: whole pages today, and the extra work to also try a shared dictionary.
fn report_append(src: &Source, group: usize) {
    let schema = &src.catalog.tables[0].schema;
    let rows: Vec<Vec<squishdb::types::Row>> = (0..src.pages.len().min(group))
        .map(|p| {
            let sp = &src.pages[p];
            let cols: Vec<Vec<Value>> = (0..schema.columns.len())
                .map(|c| {
                    if Some(c) == schema.integer_pk_col() {
                        return (0..sp.header.row_count)
                            .map(|r| Value::Integer(sp.meta.min_rowid + r as i64))
                            .collect();
                    }
                    let cm = &sp.header.col_chunks[c];
                    let raw = decompress_bytes(&sp.chunks[c + 1], cm.algo, cm.raw_len as usize);
                    let t = schema.columns[c].col_type;
                    squishdb::encoding::decode_column(t, &raw.unwrap(), &mut 0, sp.header.row_count)
                        .unwrap()
                })
                .collect();
            (0..sp.header.row_count)
                .map(|r| squishdb::types::Row {
                    rowid: sp.meta.min_rowid + r as i64,
                    values: cols.iter().map(|c| c[r].clone()).collect(),
                })
                .collect()
        })
        .collect();
    let pages: Vec<usize> = (0..rows.len()).collect();
    let total: usize = rows.iter().map(|r| r.len()).sum();
    let (mut local, mut ratio) = (Vec::new(), Vec::new());
    for _ in 0..5 {
        let t = Instant::now();
        rows.iter().for_each(|r| drop(black_box(encode_pax_page(schema, r, PROFILE).unwrap())));
        let base = t.elapsed().as_secs_f64();
        let t = Instant::now();
        for &col in &src.text_cols {
            black_box(encode_group(src, col, &pages, Variant::Append, 0));
        }
        let extra = t.elapsed().as_secs_f64();
        local.push(total as f64 / base);
        ratio.push(base / (base + extra));
    }
    let (rps, _, _) = median(local);
    let (mid, lo, hi) = median(ratio);
    println!("  append encoding: local {rps:.0} rows/s on one thread; with shared candidates {mid:.2} of that ({lo:.2}..{hi:.2})");
}

#[test]
#[ignore = "measurement, run in release mode"]
fn measure_synthetic() {
    let dir = TempDir::new("synthetic");
    for (case, label) in CASES.iter().enumerate() {
        println!("\n== {label}, 16 pages of {PAGE_ROWS} rows");
        let src = case_source(&dir.0, case, 16, PAGE_ROWS);
        report_overhead(&src);
        report_sizes(&src, 16, &dir.0.join("proto"));
        let big = case_source_stored(&dir.0, case, 16, PAGE_ROWS, 4 * PAGE_ROWS);
        let change = pct(big.len, src.len);
        println!("  current encoder, {} rows per page: {} ({change:+.2}%)", 4 * PAGE_ROWS, big.len);
        report_reads(&src, 1, 16, &dir.0);
        report_append(&src, 16);
    }
}

type Table = (Vec<String>, Vec<Vec<String>>);

/// The nycflights13 files have no quoted fields.
fn read_csv(path: PathBuf) -> Table {
    let text = std::fs::read_to_string(path).unwrap();
    let mut lines = text.lines().map(|l| l.split(',').map(String::from).collect());
    (lines.next().unwrap(), lines.collect())
}

fn flights_source(dir: &Path, (names, rows): &Table, page_rows: usize) -> Source {
    const INTEGERS: [&str; 14] = [
        "year", "month", "day", "dep_time", "sched_dep_time", "dep_delay", "arr_time",
        "sched_arr_time", "arr_delay", "flight", "air_time", "distance", "hour", "minute",
    ];
    let integer: Vec<bool> = names.iter().map(|n| INTEGERS.contains(&n.as_str())).collect();
    let columns: Vec<String> = names
        .iter()
        .zip(&integer)
        .map(|(n, &int)| format!("{n} {}", if int { "INTEGER" } else { "TEXT" }))
        .collect();
    let rows = rows
        .iter()
        .map(|row| {
            row.iter()
                .zip(&integer)
                .map(|(f, &int)| match f.as_str() {
                    "NA" | "" => Value::Null,
                    f if int => Value::Integer(f.parse().unwrap()),
                    f => Value::Text(f.into()),
                })
                .collect()
        })
        .collect();
    let path = dir.join(format!("flights-{}-{page_rows}.sqdb", names.len()));
    let src = write_db(&path, &format!("CREATE TABLE t ({})", columns.join(", ")), rows, page_rows);
    println!("\n== {} columns, {} pages of {page_rows} rows, {} bytes", names.len(), src.pages.len(), src.len);
    src
}

fn flights_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("SQUISHDB_EXP33_FLIGHTS").map(PathBuf::from);
    if dir.is_none() {
        println!("SQUISHDB_EXP33_FLIGHTS is not set, skipping real data");
    }
    dir
}

#[test]
#[ignore = "measurement, run in release mode"]
fn measure_flights() {
    let Some(data) = flights_dir() else { return };
    let table = read_csv(data.join("flights.csv"));
    let dir = TempDir::new("flights");
    for page_rows in [PAGE_ROWS, 4_096, 65_536] {
        let src = flights_source(&dir.0, &table, page_rows);
        report_overhead(&src);
        for group in [4, 16, 64] {
            report_sizes(&src, group, &dir.0.join("proto"));
        }
        if page_rows == PAGE_ROWS {
            for col in ["tailnum", "dest"] {
                println!("  reads of {col}");
                let col = table.0.iter().position(|n| n == col).unwrap();
                report_reads(&src, col, 16, &dir.0);
            }
            report_append(&src, 16);
        }
    }
}

/// The same flights as a denormalized export, with the names from the three lookup tables.
#[test]
#[ignore = "measurement, run in release mode"]
fn measure_flights_joined() {
    let Some(data) = flights_dir() else { return };
    let (mut names, mut rows) = read_csv(data.join("flights.csv"));
    for (file, key, on, take) in [
        ("airlines.csv", "carrier", "carrier", vec!["name"]),
        ("airports.csv", "faa", "origin", vec!["name"]),
        ("airports.csv", "faa", "dest", vec!["name", "tzone"]),
        ("planes.csv", "tailnum", "tailnum", vec!["type", "manufacturer", "model", "engine"]),
    ] {
        let (cols, lookup) = read_csv(data.join(file));
        let at = |n: &str| cols.iter().position(|c| c == n).unwrap();
        let by_key: HashMap<&str, &Vec<String>> =
            lookup.iter().map(|r| (r[at(key)].as_str(), r)).collect();
        let on_col = names.iter().position(|n| n == on).unwrap();
        for col in take {
            names.push(format!("{on}_{col}"));
            for row in &mut rows {
                let v = by_key.get(row[on_col].as_str()).map_or(String::new(), |r| r[at(col)].clone());
                row.push(v);
            }
        }
    }
    let table = (names, rows);
    let dir = TempDir::new("joined");
    for page_rows in [PAGE_ROWS, 65_536] {
        let src = flights_source(&dir.0, &table, page_rows);
        report_overhead(&src);
        report_sizes(&src, 16, &dir.0.join("proto"));
    }
}
