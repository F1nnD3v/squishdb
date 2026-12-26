use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::buffers::Buffers;
use crate::types::Row;
use crate::vector::ColumnVector;

struct LruNode<K, V> {
    key: K,
    value: V,
    prev: Option<usize>,
    next: Option<usize>,
}

/// O(1) bounded LRU map backed by a slab vector with an intrusive doubly-linked list.
pub struct LruMap<K, V> {
    cap: usize,
    map: HashMap<K, usize>,
    nodes: Vec<Option<LruNode<K, V>>>,
    free: Vec<usize>,
    head: Option<usize>, // least recently used
    tail: Option<usize>, // most recently used
}

impl<K: Eq + Hash + Copy, V> LruMap<K, V> {
    pub fn new(cap: usize) -> Self {
        LruMap {
            cap: cap.max(1),
            map: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    fn detach(&mut self, idx: usize) {
        let (prev, next) = {
            let n = self.nodes[idx].as_ref().unwrap();
            (n.prev, n.next)
        };
        if let Some(p) = prev {
            self.nodes[p].as_mut().unwrap().next = next;
        } else {
            self.head = next;
        }
        if let Some(nx) = next {
            self.nodes[nx].as_mut().unwrap().prev = prev;
        } else {
            self.tail = prev;
        }
        let n = self.nodes[idx].as_mut().unwrap();
        n.prev = None;
        n.next = None;
    }

    fn push_tail(&mut self, idx: usize) {
        let old_tail = self.tail;
        {
            let n = self.nodes[idx].as_mut().unwrap();
            n.prev = old_tail;
            n.next = None;
        }
        if let Some(t) = old_tail {
            self.nodes[t].as_mut().unwrap().next = Some(idx);
        } else {
            self.head = Some(idx);
        }
        self.tail = Some(idx);
    }

    #[inline]
    fn touch(&mut self, idx: usize) {
        if self.tail == Some(idx) {
            return;
        }
        self.detach(idx);
        self.push_tail(idx);
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        let &idx = self.map.get(key)?;
        self.touch(idx);
        self.nodes[idx].as_ref().map(|n| &n.value)
    }

    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let &idx = self.map.get(key)?;
        self.touch(idx);
        self.nodes[idx].as_mut().map(|n| &mut n.value)
    }

    #[inline]
    pub fn contains_key(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }

    pub fn insert(&mut self, key: K, value: V) -> Option<K> {
        if let Some(&idx) = self.map.get(&key) {
            self.nodes[idx].as_mut().unwrap().value = value;
            self.touch(idx);
            return None;
        }
        let mut evicted_key = None;
        if self.map.len() >= self.cap {
            if let Some(evict_idx) = self.head {
                self.detach(evict_idx);
                if let Some(old) = self.nodes[evict_idx].take() {
                    self.map.remove(&old.key);
                    evicted_key = Some(old.key);
                }
                self.free.push(evict_idx);
            }
        }
        let idx = if let Some(slot) = self.free.pop() {
            self.nodes[slot] = Some(LruNode {
                key,
                value,
                prev: None,
                next: None,
            });
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(LruNode {
                key,
                value,
                prev: None,
                next: None,
            }));
            slot
        };
        self.map.insert(key, idx);
        self.push_tail(idx);
        evicted_key
    }

    /// True if values of `bytes` each would pass `max_bytes` with one more. Never for an empty map.
    pub(crate) fn is_full_for(&self, bytes: usize, max_bytes: usize) -> bool {
        !self.map.is_empty() && self.map.len() >= max_bytes / bytes.max(1)
    }

    fn oldest(&self) -> Option<K> {
        Some(self.nodes[self.head?].as_ref()?.key)
    }

    pub(crate) fn pop_oldest(&mut self) -> Option<K> {
        let key = self.nodes[self.head?].as_ref()?.key;
        self.remove(&key);
        Some(key)
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        let idx = self.map.remove(key)?;
        self.detach(idx);
        let old = self.nodes[idx].take().map(|n| n.value);
        self.free.push(idx);
        old
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.nodes.clear();
        self.free.clear();
        self.head = None;
        self.tail = None;
    }
}

/// Bytes that unused column buffers may take.
const MAX_BUFFER_BYTES: usize = 16 << 20;

/// Page id and CRC32 of a page, and one of its columns or `None` for its rowids.
pub(crate) type ChunkKey = (u64, u32, Option<usize>);

/// Decompressed chunks that the workers of all scans share, with the bytes that they take.
///
/// shortcut: a scan of more than `max_bytes` finds nothing from the scan before it, because the
/// oldest chunk leaves first. Keep the chunks that are used most if such tables matter.
pub(crate) struct ChunkCache {
    chunks: Mutex<(LruMap<ChunkKey, Arc<Vec<u8>>>, usize)>,
    max_bytes: usize,
}

impl ChunkCache {
    fn new(max_bytes: usize) -> Self {
        ChunkCache { chunks: Mutex::new((LruMap::new(usize::MAX), 0)), max_bytes }
    }

    fn lock(&self) -> MutexGuard<'_, (LruMap<ChunkKey, Arc<Vec<u8>>>, usize)> {
        self.chunks.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn get(&self, key: &ChunkKey) -> Option<Arc<Vec<u8>>> {
        self.lock().0.get(key).cloned()
    }

    pub(crate) fn insert(&self, key: ChunkKey, chunk: Arc<Vec<u8>>) {
        // The entry itself takes memory too, about as much as this.
        let size = |chunk: &Vec<u8>| chunk.capacity() + 128;
        let added = size(&chunk);
        if added > self.max_bytes {
            return;
        }
        let (chunks, bytes) = &mut *self.lock();
        *bytes -= chunks.remove(&key).map_or(0, |old| size(&old));
        while *bytes + added > self.max_bytes {
            let Some(old) = chunks.oldest().and_then(|key| chunks.remove(&key)) else { break };
            *bytes -= size(&old);
        }
        chunks.insert(key, chunk);
        *bytes += added;
    }
}

/// Bounded in-memory O(1) LRU cache for decoded PAX pages (row form) and individual decoded
/// typed `ColumnVector`s keyed by `(page_id, col_key)` (`col_key = u32::MAX` for rowids).
pub struct PageCache {
    pages: LruMap<u64, Vec<Row>>,
    cols: LruMap<(u64, u32), ColumnVector>,
    /// Columns that always fit, whatever their size, and bytes up to which more of them fit.
    min_cols: usize,
    min_col_bytes: usize,
    col_bytes: usize,
    page_col_keys: HashMap<u64, Vec<u32>>,
    max_bytes: Option<usize>,
    pub(crate) chunks: ChunkCache,
    pub(crate) buffers: Arc<Buffers>,
    pub hits: u64,
    pub misses: u64,
}

impl PageCache {
    pub fn new(max_pages: usize) -> Self {
        let max_pages = max_pages.max(1);
        PageCache {
            pages: LruMap::new(max_pages),
            cols: LruMap::new(usize::MAX),
            min_cols: max_pages.saturating_mul(8).max(32),
            min_col_bytes: max_pages.saturating_mul(1 << 20),
            col_bytes: 0,
            page_col_keys: HashMap::new(),
            max_bytes: None,
            chunks: ChunkCache::new(max_pages.saturating_mul(1 << 20)),
            buffers: Arc::new(Buffers::new(MAX_BUFFER_BYTES)),
            hits: 0,
            misses: 0,
        }
    }

    pub fn get(&mut self, page_id: u64) -> Option<&[Row]> {
        if let Some(rows) = self.pages.get(&page_id) {
            self.hits += 1;
            Some(rows.as_slice())
        } else {
            self.misses += 1;
            None
        }
    }

    /// Limits the decoded pages, the decoded columns and the chunks to about `max_bytes` each.
    ///
    /// shortcut: assumes that the values in the cache have the size of the new one, so a mix of
    /// sizes can take twice as much. Store a size per entry if that matters.
    pub(crate) fn set_max_bytes(&mut self, max_bytes: Option<usize>) {
        self.max_bytes = max_bytes;
        self.chunks = ChunkCache::new(max_bytes.unwrap_or(self.min_col_bytes).min(self.min_col_bytes));
        self.buffers = Arc::new(Buffers::new(max_bytes.unwrap_or(MAX_BUFFER_BYTES).min(MAX_BUFFER_BYTES)));
        self.clear();
    }

    pub fn insert(&mut self, page_id: u64, rows: Vec<Row>) {
        if let Some(max) = self.max_bytes {
            let bytes = rows.iter().map(crate::memory::row_bytes).sum();
            if bytes > max {
                return;
            }
            while self.pages.is_full_for(bytes, max) {
                self.pages.pop_oldest();
            }
        }
        self.pages.insert(page_id, rows);
    }

    #[inline]
    pub fn get_col(&mut self, page_id: u64, col_key: u32) -> Option<&ColumnVector> {
        if let Some(cv) = self.cols.get(&(page_id, col_key)) {
            self.hits += 1;
            Some(cv)
        } else {
            self.misses += 1;
            None
        }
    }

    /// Looks up a column vector, loading and inserting it on cache miss with a single hit/miss count.
    pub fn get_or_load_col<F>(
        &mut self,
        page_id: u64,
        col_key: u32,
        loader: F,
    ) -> crate::types::Result<&ColumnVector>
    where
        F: FnOnce() -> crate::types::Result<ColumnVector>,
    {
        let key = (page_id, col_key);
        if self.cols.contains_key(&key) {
            self.hits += 1;
            return Ok(self.cols.get(&key).unwrap());
        }
        self.misses += 1;
        let cv = loader()?;
        self.insert_col(page_id, col_key, cv);
        Ok(self.cols.get(&key).unwrap())
    }

    pub fn insert_col(&mut self, page_id: u64, col_key: u32, vec: ColumnVector) {
        let bytes = vec.mem_bytes();
        self.remove_col(page_id, col_key);
        let is_full = |cache: &Self| match cache.max_bytes {
            Some(max) => cache.cols.is_full_for(bytes, max) || cache.cols.len() >= cache.min_cols,
            None => cache.cols.len() >= cache.min_cols && cache.col_bytes + bytes > cache.min_col_bytes,
        };
        while is_full(self) {
            let Some((page_id, col_key)) = self.cols.oldest() else { break };
            self.remove_col(page_id, col_key);
        }
        self.cols.insert((page_id, col_key), vec);
        self.col_bytes += bytes;
        self.page_col_keys.entry(page_id).or_default().push(col_key);
    }

    fn remove_col(&mut self, page_id: u64, col_key: u32) {
        let Some(old) = self.cols.remove(&(page_id, col_key)) else { return };
        self.col_bytes -= old.mem_bytes();
        if let Some(keys) = self.page_col_keys.get_mut(&page_id) {
            keys.retain(|&c| c != col_key);
            if keys.is_empty() {
                self.page_col_keys.remove(&page_id);
            }
        }
    }

    pub fn invalidate(&mut self, page_id: u64) {
        self.pages.remove(&page_id);
        if let Some(keys) = self.page_col_keys.remove(&page_id) {
            for col_key in keys {
                if let Some(old) = self.cols.remove(&(page_id, col_key)) {
                    self.col_bytes -= old.mem_bytes();
                }
            }
        }
    }

    pub fn clear(&mut self) {
        self.pages.clear();
        self.cols.clear();
        self.chunks = ChunkCache::new(self.chunks.max_bytes);
        self.page_col_keys.clear();
        self.col_bytes = 0;
    }

    pub fn len(&self) -> usize {
        self.pages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(rows: usize) -> ColumnVector {
        ColumnVector::Int64 { data: vec![7; rows], valid: None }
    }

    /// Compares the byte count and `page_col_keys` with the cached columns, without touching them.
    fn check(cache: &PageCache, columns: usize) {
        let mut keys: Vec<(u64, u32)> =
            cache.page_col_keys.iter().flat_map(|(&p, cols)| cols.iter().map(move |&c| (p, c))).collect();
        let mut cached: Vec<(u64, u32)> = cache.cols.nodes.iter().flatten().map(|n| n.key).collect();
        keys.sort_unstable();
        cached.sort_unstable();
        assert_eq!((keys, cached.len()), (cached.clone(), columns));
        let bytes: usize = cache.cols.nodes.iter().flatten().map(|n| n.value.mem_bytes()).sum();
        assert_eq!(cache.col_bytes, bytes);
    }

    #[test]
    fn small_columns_may_pass_the_column_count() {
        // One page gives 32 columns or 1 MiB, whichever is more.
        let mut cache = PageCache::new(1);
        for c in 0..256 {
            cache.insert_col(c as u64 / 100, c, column(512));
        }
        check(&cache, 256);
        assert!(cache.get_col(0, 0).is_some());
        // The cache is full. The least recently used column goes, and column 0 was just read.
        cache.insert_col(9, 0, column(512));
        check(&cache, 256);
        assert!(cache.get_col(0, 0).is_some() && cache.get_col(0, 1).is_none());

        cache.insert_col(9, 0, column(100));
        check(&cache, 256);
        cache.invalidate(1);
        check(&cache, 156);
        cache.clear();
        check(&cache, 0);
    }

    #[test]
    fn large_columns_keep_the_column_count() {
        let mut cache = PageCache::new(1);
        for c in 0..100 {
            cache.insert_col(0, c, column(16_384));
        }
        check(&cache, 32);
        assert!(cache.get_col(0, 68).is_some() && cache.get_col(0, 67).is_none());
    }

    #[test]
    fn a_memory_limit_keeps_both_bounds() {
        let mut cache = PageCache::new(1);
        cache.set_max_bytes(Some(10 * 8 * 512));
        for c in 0..100 {
            cache.insert_col(0, c, column(512));
        }
        check(&cache, 10);
        cache.set_max_bytes(Some(1 << 20));
        for c in 0..100 {
            cache.insert_col(0, c, column(1));
        }
        check(&cache, 32);
    }

    #[test]
    fn chunks_stay_within_their_bytes() {
        let chunk = |len: usize| Arc::new(vec![7u8; len]);
        let check = |cache: &ChunkCache, cols: &[usize]| {
            let (chunks, bytes) = &*cache.lock();
            let mut kept: Vec<usize> = chunks.nodes.iter().flatten().map(|n| n.key.2.unwrap()).collect();
            kept.sort_unstable();
            assert_eq!(kept, cols);
            assert_eq!(*bytes, chunks.nodes.iter().flatten().map(|n| n.value.capacity() + 128).sum::<usize>());
        };
        let cache = ChunkCache::new(3 * (1000 + 128));
        for col in 0..3 {
            cache.insert((1, 1, Some(col)), chunk(1000));
        }
        check(&cache, &[0, 1, 2]);
        // Two workers may read the same chunk.
        cache.insert((1, 1, Some(2)), chunk(1000));
        check(&cache, &[0, 1, 2]);
        // Column 0 was just read, so column 1 is the oldest.
        assert!(cache.get(&(1, 1, Some(0))).is_some());
        cache.insert((1, 1, Some(3)), chunk(1000));
        check(&cache, &[0, 2, 3]);
        cache.insert((1, 1, Some(4)), chunk(2000));
        check(&cache, &[3, 4]);
        cache.insert((1, 1, Some(5)), chunk(9000));
        check(&cache, &[3, 4]);
        for other in [(2, 1, Some(3)), (1, 2, Some(3)), (1, 1, Some(1)), (1, 1, None)] {
            assert!(cache.get(&other).is_none(), "{other:?}");
        }
    }

    #[test]
    fn the_limits_reach_the_chunks() {
        let mut cache = PageCache::new(3);
        assert_eq!(cache.chunks.max_bytes, 3 << 20);
        cache.set_max_bytes(Some(5000));
        assert_eq!(cache.chunks.max_bytes, 5000);
        cache.chunks.insert((1, 1, None), Arc::new(vec![7; 10]));
        cache.clear();
        assert!(cache.chunks.get(&(1, 1, None)).is_none());
        assert_eq!(cache.chunks.max_bytes, 5000);
        // A large limit does not raise what `cache_pages` allows.
        cache.set_max_bytes(Some(1 << 30));
        assert_eq!(cache.chunks.max_bytes, 3 << 20);
    }

    #[test]
    fn a_page_reader_unpacks_a_chunk_once() {
        use crate::pax::CHUNKS_DECODED;
        use crate::storage::PageReader;
        use crate::{Database, DbOptions};

        let path = std::env::temp_dir().join(format!("squishdb_chunk_cache_{}.sqdb", std::process::id()));
        for (limit, again) in [(None, (0, 0)), (Some(1), (1, 2))] {
            let options = DbOptions { page_rows: 100, ..Default::default() };
            let mut db = Database::open_with_options(&path, options).unwrap();
            db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT)").unwrap();
            for id in 0..100 {
                db.execute(&format!("INSERT INTO t VALUES ({id}, {}, 'text {id}')", id * 37 % 11)).unwrap();
            }
            db.checkpoint().unwrap();
            // The page does not store this column.
            db.execute("ALTER TABLE t ADD COLUMN c INTEGER DEFAULT 5").unwrap();
            db.set_memory_limit(limit);
            let table = &db.catalog.tables[0];
            let read = || {
                CHUNKS_DECODED.with(|c| c.set((0, 0)));
                let mut reader = PageReader::new(&path, &db.cache);
                let batch = reader.batch(&table.schema, &table.pages[0], &[true; 4], true).unwrap();
                let row = |r: usize| batch.columns.iter().map(|c| c.as_ref().unwrap().get_value(r)).collect::<Vec<_>>();
                let rows: Vec<_> = (0..batch.row_count).map(|r| format!("{:?}", row(r))).collect();
                (rows, batch.rowids, CHUNKS_DECODED.with(|c| c.get()))
            };
            let (first, second) = (read(), read());
            assert_eq!(first.0[99], "[Integer(99), Integer(0), Text(\"text 99\"), Integer(5)]");
            assert_eq!((&first.0, &first.1, (1, 2)), (&second.0, &second.1, first.2));
            assert_eq!(second.2, again);
            drop(db);
            for suffix in ["", "-wal", ".lock"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
            }
        }
    }
}
