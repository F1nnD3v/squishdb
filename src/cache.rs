use std::collections::HashMap;
use std::hash::Hash;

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

/// Bounded in-memory O(1) LRU cache for decoded PAX pages (row form) and individual decoded
/// typed `ColumnVector`s keyed by `(page_id, col_key)` (`col_key = u32::MAX` for rowids).
pub struct PageCache {
    pages: LruMap<u64, Vec<Row>>,
    cols: LruMap<(u64, u32), ColumnVector>,
    page_col_keys: HashMap<u64, Vec<u32>>,
    max_bytes: Option<usize>,
    pub hits: u64,
    pub misses: u64,
}

impl PageCache {
    pub fn new(max_pages: usize) -> Self {
        let max_pages = max_pages.max(1);
        let max_cols = max_pages.saturating_mul(8).max(32);
        PageCache {
            pages: LruMap::new(max_pages),
            cols: LruMap::new(max_cols),
            page_col_keys: HashMap::new(),
            max_bytes: None,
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

    /// Limits the decoded pages and the decoded columns to about `max_bytes` each.
    ///
    /// shortcut: assumes that the values in the cache have the size of the new one, so a mix of
    /// sizes can take twice as much. Store a size per entry if that matters.
    pub(crate) fn set_max_bytes(&mut self, max_bytes: Option<usize>) {
        self.clear();
        self.max_bytes = max_bytes;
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
        let key = (page_id, col_key);
        if let Some(max) = self.max_bytes {
            let bytes = vec.mem_bytes();
            while self.cols.is_full_for(bytes, max) {
                let evicted = self.cols.pop_oldest();
                self.forget_col(evicted);
            }
        }
        let existed = self.cols.contains_key(&key);
        let evicted = self.cols.insert(key, vec);
        self.forget_col(evicted);
        if !existed {
            self.page_col_keys.entry(page_id).or_default().push(col_key);
        }
    }

    fn forget_col(&mut self, evicted: Option<(u64, u32)>) {
        let Some((page_id, col_key)) = evicted else { return };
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
                self.cols.remove(&(page_id, col_key));
            }
        }
    }

    pub fn clear(&mut self) {
        self.pages.clear();
        self.cols.clear();
        self.page_col_keys.clear();
    }

    pub fn len(&self) -> usize {
        self.pages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }
}
