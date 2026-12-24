//! Copy-on-write state that MVCC snapshots, transactions, and savepoints share.

use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use crate::types::Row;

/// A value that clones by reference count. Mutable access copies the value first if another
/// clone still points to it, so a change never reaches the other clones.
#[derive(Debug, Default)]
pub struct Shared<T>(Arc<T>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Shared(Arc::clone(&self.0))
    }
}

impl<T> From<T> for Shared<T> {
    fn from(value: T) -> Self {
        Shared(Arc::new(value))
    }
}

impl<T> Deref for Shared<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Clone> DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T {
        Arc::make_mut(&mut self.0)
    }
}

/// Rows per chunk. A write to a shared chunk copies at most this many rows.
const CHUNK_ROWS: usize = 64;

/// Buffered rows of one table in insertion order, split into shared chunks. No chunk is empty.
#[derive(Debug, Clone, Default)]
pub(crate) struct HotRows {
    chunks: Vec<Shared<Vec<Row>>>,
    len: usize,
}

impl HotRows {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = &Row> {
        self.chunks.iter().flat_map(|c| c.iter())
    }

    /// The rows in order, one non-empty slice per chunk.
    pub fn chunks(&self) -> impl Iterator<Item = &[Row]> {
        self.chunks.iter().map(|c| c.as_slice())
    }

    /// Maps each row in order into a `Vec` allocated once.
    pub fn map_to_vec<T>(&self, mut f: impl FnMut(&Row) -> T) -> Vec<T> {
        let mut out = Vec::with_capacity(self.len);
        for chunk in &self.chunks {
            out.extend(chunk.iter().map(&mut f));
        }
        out
    }

    /// Copies every chunk that another clone shares.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Row> {
        self.chunks.iter_mut().flat_map(|c| c.iter_mut())
    }

    /// Calls `keep` once per row in order. Copies only shared chunks that lose a row.
    pub fn retain(&mut self, mut keep: impl FnMut(&Row) -> bool) {
        let mut len = 0;
        self.chunks.retain_mut(|chunk| {
            if let Some(first) = chunk.iter().position(|r| !keep(r)) {
                let mut slot = 0;
                chunk.retain(|r| {
                    let kept = slot < first || (slot > first && keep(r));
                    slot += 1;
                    kept
                });
            }
            len += chunk.len();
            !chunk.is_empty()
        });
        self.len = len;
        // Deletes leave short chunks. Repack once the rows fit in half as many. At least half
        // of the rows were removed or added since the last repack, so the copies stay amortized.
        if self.chunks.len() > 2 * (self.len / CHUNK_ROWS + 1) {
            *self = std::mem::take(self).into_rows().into();
        }
    }

    /// Keeps the first `len` rows.
    pub fn truncate(&mut self, len: usize) {
        let mut seen = 0;
        self.retain(|_| {
            seen += 1;
            seen <= len
        });
    }

    /// Returns the rows as one `Vec`. Moves rows out of unshared chunks and copies the rest.
    pub fn into_rows(self) -> Vec<Row> {
        let mut rows = Vec::with_capacity(self.len);
        for chunk in self.chunks {
            match Arc::try_unwrap(chunk.0) {
                Ok(owned) => rows.extend(owned),
                Err(shared) => rows.extend_from_slice(&shared),
            }
        }
        rows
    }
}

impl Extend<Row> for HotRows {
    fn extend<I: IntoIterator<Item = Row>>(&mut self, rows: I) {
        for row in rows {
            match self.chunks.last_mut() {
                Some(tail) if tail.len() < CHUNK_ROWS => tail.push(row),
                _ => self.chunks.push(vec![row].into()),
            }
            self.len += 1;
        }
    }
}

impl From<Vec<Row>> for HotRows {
    fn from(rows: Vec<Row>) -> Self {
        let mut hot = HotRows::default();
        hot.extend(rows);
        hot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Value;

    fn row(id: i64) -> Row {
        Row {
            rowid: id,
            values: vec![Value::Integer(id)],
        }
    }

    fn dump(rows: &HotRows) -> Vec<(i64, i64)> {
        rows.iter()
            .map(|r| match r.values[0] {
                Value::Integer(v) => (r.rowid, v),
                _ => unreachable!(),
            })
            .collect()
    }

    /// Runs random edits next to a plain `Vec` and checks that no edit reaches an older clone.
    #[test]
    fn edits_match_a_vec_and_never_reach_older_clones() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut rand = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let mut hot = HotRows::default();
        let mut model: Vec<(i64, i64)> = Vec::new();
        let mut clones = Vec::new();
        let mut next = 0i64;
        for step in 0..600 {
            match rand(8) {
                0..=3 => {
                    let ids = next..next + rand(150) as i64;
                    next = ids.end;
                    model.extend(ids.clone().map(|id| (id, id)));
                    hot.extend(ids.map(row));
                }
                4..=5 => {
                    let (m, r) = (rand(9) as i64 + 2, rand(2) as i64);
                    let mut seen = Vec::new();
                    hot.retain(|row| {
                        seen.push(row.rowid);
                        row.rowid % m != r
                    });
                    let ids: Vec<i64> = model.iter().map(|x| x.0).collect();
                    assert_eq!(seen, ids, "retain visits each row once, in order");
                    model.retain(|x| x.0 % m != r);
                }
                6 => {
                    for r in hot.iter_mut() {
                        r.values[0] = Value::Integer(step);
                    }
                    model.iter_mut().for_each(|x| x.1 = step);
                }
                _ => {
                    if rand(4) == 0 {
                        hot = hot.into_rows().into();
                    }
                }
            }
            if rand(3) == 0 {
                clones.push((hot.clone(), model.clone()));
            }
            assert_eq!(dump(&hot), model);
            assert_eq!((hot.len(), hot.is_empty()), (model.len(), model.is_empty()));
            assert!(hot.chunks.iter().all(|c| (1..=CHUNK_ROWS).contains(&c.len())));
            assert!(hot.chunks.len() <= 2 * (hot.len() / CHUNK_ROWS + 1) + 3);
        }
        for (clone, expected) in &clones {
            assert_eq!(&dump(clone), expected);
        }
    }

    #[test]
    fn a_write_copies_only_the_chunks_it_changes() {
        let mut hot: HotRows = (0..640).map(row).collect::<Vec<_>>().into();
        let old = hot.clone();
        let shared = |hot: &HotRows| {
            hot.chunks
                .iter()
                .filter(|c| old.chunks.iter().any(|o| Arc::ptr_eq(&c.0, &o.0)))
                .count()
        };
        assert_eq!(shared(&hot), 10);
        hot.extend([row(640)]);
        assert_eq!(shared(&hot), 10, "a full tail chunk stays shared");
        hot.retain(|r| r.rowid != 5);
        assert_eq!(shared(&hot), 9);
        hot.retain(|r| r.rowid != 5);
        assert_eq!(shared(&hot), 9, "a delete without a match copies nothing");
        assert_eq!(old.len(), 640);
        hot.truncate(100);
        assert_eq!(dump(&hot), dump(&old).into_iter().filter(|r| r.0 != 5).take(100).collect::<Vec<_>>());
        hot.truncate(200);
        assert_eq!(hot.len(), 100);
    }
}
