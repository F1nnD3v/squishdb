//! Column buffers that scans use again for the next page.
//!
//! The system takes a freed block of this size back, at least on Windows, and clears it before it
//! hands it out again. For a simple scan that costs more than the scan itself.

use std::sync::Mutex;

use crate::aggregate::Pair;
use crate::vector::ColumnVector;

/// Smaller buffers go to the allocator, which keeps them. Debug builds also reuse the buffers of the
/// small pages that tests have.
const MIN_BYTES: usize = if cfg!(debug_assertions) { 64 } else { 16 << 10 };

#[derive(Default)]
pub(crate) struct Lists {
    ints: Vec<Vec<i64>>,
    reals: Vec<Vec<f64>>,
    codes: Vec<Vec<u32>>,
    rows: Vec<Vec<usize>>,
    pairs: Vec<Vec<Pair>>,
    bytes: usize,
}

/// A value that a column buffer can hold.
pub(crate) trait Reuse: Copy {
    fn list(lists: &mut Lists) -> &mut Vec<Vec<Self>>;
}

macro_rules! reuse {
    ($($t:ty: $list:ident),*) => {
        $(impl Reuse for $t {
            fn list(lists: &mut Lists) -> &mut Vec<Vec<Self>> {
                &mut lists.$list
            }
        })*
    };
}
reuse!(i64: ints, f64: reals, u32: codes, usize: rows, Pair: pairs);

fn pop<T>(list: &mut Vec<Vec<T>>) -> Option<(Vec<T>, usize)> {
    let buffer = list.pop()?;
    let bytes = buffer.capacity() * std::mem::size_of::<T>();
    Some((buffer, bytes))
}

/// Unused buffers of all workers, with at most `max_bytes` in total.
#[derive(Default)]
pub(crate) struct Buffers {
    lists: Mutex<Lists>,
    max_bytes: usize,
}

/// Keeps nothing.
pub(crate) static NO_BUFFERS: Buffers = Buffers {
    lists: Mutex::new(Lists { ints: Vec::new(), reals: Vec::new(), codes: Vec::new(), rows: Vec::new(), pairs: Vec::new(), bytes: 0 }),
    max_bytes: 0,
};

impl Buffers {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Buffers { lists: Mutex::default(), max_bytes }
    }

    /// An empty vector with room for `len` values.
    pub(crate) fn take<T: Reuse>(&self, len: usize) -> Vec<T> {
        let bytes = len.saturating_mul(std::mem::size_of::<T>());
        if (MIN_BYTES..=self.max_bytes).contains(&bytes) {
            let mut lists = self.lists.lock().unwrap_or_else(|e| e.into_inner());
            // The smallest one that is large enough, so columns of other sizes keep theirs. If there
            // is none, the smallest one makes room for a larger one.
            let list = T::list(&mut lists);
            let fits = (0..list.len()).filter(|&i| list[i].capacity() >= len);
            let best = fits.min_by_key(|&i| (list[i].capacity(), std::cmp::Reverse(i)));
            if let Some(i) = best.or_else(|| (0..list.len()).min_by_key(|&i| list[i].capacity())) {
                let buffer = list.remove(i);
                lists.bytes -= buffer.capacity() * std::mem::size_of::<T>();
                if best.is_some() {
                    return buffer;
                }
            }
        }
        Vec::with_capacity(len)
    }

    /// Moves `values` to a buffer with room for at least `len` values.
    #[cold]
    #[inline(never)]
    pub(crate) fn grow<T: Reuse>(&self, values: &mut Vec<T>, len: usize) {
        let mut larger = self.take(len.max(2 * values.capacity()).max(4));
        larger.extend_from_slice(values);
        self.give(std::mem::replace(values, larger));
    }

    pub(crate) fn collect<T: Reuse>(&self, values: impl ExactSizeIterator<Item = T>) -> Vec<T> {
        let mut out = self.take(values.len());
        out.extend(values);
        out
    }

    /// Keeps `buffer` for `take`, if there is space.
    pub(crate) fn give<T: Reuse>(&self, mut buffer: Vec<T>) {
        let bytes = buffer.capacity() * std::mem::size_of::<T>();
        if bytes < MIN_BYTES || bytes > self.max_bytes {
            return;
        }
        buffer.clear();
        let mut lists = self.lists.lock().unwrap_or_else(|e| e.into_inner());
        let mut same = std::mem::take(T::list(&mut lists));
        // Buffers of a type that no query needs any more must not fill the space.
        while lists.bytes + bytes > self.max_bytes {
            let Lists { ints, reals, codes, rows, pairs, .. } = &mut *lists;
            let dropped = pop(ints).map(|b| b.1).or_else(|| pop(reals).map(|b| b.1));
            let dropped = dropped.or_else(|| pop(codes).map(|b| b.1)).or_else(|| pop(rows).map(|b| b.1));
            let dropped = dropped.or_else(|| pop(pairs).map(|b| b.1));
            let Some(dropped) = dropped else { break };
            lists.bytes -= dropped;
        }
        if lists.bytes + bytes <= self.max_bytes {
            lists.bytes += bytes;
            same.push(buffer);
        }
        *T::list(&mut lists) = same;
    }

    pub(crate) fn give_columns(&self, columns: impl IntoIterator<Item = Option<ColumnVector>>) {
        for column in columns.into_iter().flatten() {
            match column {
                ColumnVector::Int64 { data, .. } => self.give(data),
                ColumnVector::Float64 { data, .. } => self.give(data),
                ColumnVector::DictText { codes, .. } => self.give(codes),
                ColumnVector::Text { .. } | ColumnVector::Blob { .. } => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEN: usize = MIN_BYTES / 8;

    fn held(buffers: &Buffers) -> usize {
        let lists = buffers.lists.lock().unwrap();
        let sum = |sizes: Vec<usize>, size| sizes.iter().sum::<usize>() * size;
        let bytes = sum(lists.ints.iter().map(Vec::capacity).collect(), 8)
            + sum(lists.reals.iter().map(Vec::capacity).collect(), 8)
            + sum(lists.codes.iter().map(Vec::capacity).collect(), 4)
            + sum(lists.rows.iter().map(Vec::capacity).collect(), std::mem::size_of::<usize>());
        assert_eq!(bytes, lists.bytes);
        assert!(bytes <= buffers.max_bytes);
        bytes
    }

    #[test]
    fn a_buffer_comes_back_empty_and_large_enough() {
        let buffers = Buffers::new(4 * MIN_BYTES);
        buffers.give(vec![7i64; LEN]);
        assert_eq!(held(&buffers), MIN_BYTES);
        let small = buffers.take::<i64>(LEN - 1);
        assert!(small.is_empty() && small.capacity() < LEN, "a small request leaves the buffer");
        let again = buffers.take::<i64>(LEN);
        assert!(again.is_empty() && again.capacity() >= LEN);
        assert_eq!(held(&buffers), 0);

        // A buffer that is too small makes room for a larger one.
        buffers.give(again);
        assert!(buffers.take::<i64>(LEN + 1).capacity() > LEN);
        assert_eq!(held(&buffers), 0);
        assert_eq!(buffers.collect((0..LEN).map(|v| v as i64)), (0..LEN as i64).collect::<Vec<_>>());
    }

    #[test]
    fn unused_buffers_stay_below_the_limit_and_give_way() {
        let buffers = Buffers::new(4 * MIN_BYTES);
        for _ in 0..9 {
            buffers.give(vec![0i64; LEN]);
            buffers.give(vec![0i64; LEN - 1]);
        }
        buffers.give(vec![0u32; 9 * LEN]);
        assert_eq!(held(&buffers), 4 * MIN_BYTES);
        // Four pages with columns of another type take their place.
        for _ in 0..4 {
            buffers.give(vec![0f64; LEN]);
            assert_eq!(held(&buffers), 4 * MIN_BYTES);
        }
        let lists = buffers.lists.lock().unwrap();
        assert_eq!((lists.ints.len(), lists.reals.len()), (0, 4));

        NO_BUFFERS.give(vec![0i64; LEN]);
        assert_eq!(held(&NO_BUFFERS), 0);
    }
}
