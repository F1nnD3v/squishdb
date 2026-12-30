//! Working-memory accounting behind `DbOptions.memory_limit`.
//!
//! Operators that keep rows, keys or decoded pages hold their estimated size here. The first one
//! that passes the limit ends its statement with `Error::MemoryLimit`. Sizes are estimates of the
//! live heap, so the resident size of the process is larger. `docs/GUIDE.md` has the exemptions.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::types::{Error, Result, Row, Value};

/// Allocator overhead assumed for each heap block.
pub(crate) const ALLOC_BYTES: usize = 16;
/// Hash table of a join or a DISTINCT, per row: one map entry and a one-element bucket.
pub(crate) const HASH_ENTRY_BYTES: usize = 128;
/// A deleted row id in a set, in the WAL operation and in the WAL frame.
pub(crate) const DELETED_ROW_BYTES: usize = 48;
/// Rows that an import collects before it calls `bulk_insert`.
pub(crate) const LOAD_BATCH_BYTES: usize = 16 << 20;
/// Rows that `bulk_insert` buffers before it writes pages, and the most that one page takes.
pub(crate) const PAGE_BYTES: usize = 64 << 20;

pub(crate) fn value_heap_bytes(v: &Value) -> usize {
    match v {
        Value::Text(s) => s.len() + ALLOC_BYTES,
        Value::Blob(b) => b.len() + ALLOC_BYTES,
        _ => 0,
    }
}

/// The heap block of a row's values and the heap blocks of the values themselves.
pub(crate) fn values_bytes(values: &[Value]) -> usize {
    std::mem::size_of_val(values) + ALLOC_BYTES + values.iter().map(value_heap_bytes).sum::<usize>()
}

pub(crate) fn row_bytes(row: &Row) -> usize {
    std::mem::size_of::<Row>() + values_bytes(&row.values)
}

/// Rows without a rowid, as SELECT passes them on.
pub(crate) fn value_rows_bytes(rows: &[Vec<Value>]) -> usize {
    rows.iter().map(|r| std::mem::size_of_val(r) + values_bytes(r)).sum()
}

/// Cuts `rows` into pages of at most `page_rows` rows. A page also ends once its rows reach
/// `page_bytes`, so it passes that size by less than one row.
pub(crate) fn page_chunks(rows: &[Row], page_rows: usize, page_bytes: usize) -> Vec<&[Row]> {
    sized_page_chunks(rows, rows.iter().map(row_bytes), page_rows, page_bytes)
}

/// `page_chunks` for a caller that knows the `row_bytes` of each row.
pub(crate) fn sized_page_chunks(
    rows: &[Row],
    row_sizes: impl Iterator<Item = usize>,
    page_rows: usize,
    page_bytes: usize,
) -> Vec<&[Row]> {
    let mut chunks = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (i, row_size) in (0..rows.len()).zip(row_sizes) {
        bytes += row_size;
        if i + 1 - start == page_rows || bytes >= page_bytes {
            chunks.push(&rows[start..=i]);
            (start, bytes) = (i + 1, 0);
        }
    }
    if start < rows.len() {
        chunks.push(&rows[start..]);
    }
    chunks
}

/// Rows of a join, which grow one at a time.
pub(crate) struct HeldRows {
    pub rows: Vec<(Option<i64>, Vec<Value>)>,
    pub held: Held,
}

impl HeldRows {
    pub fn new(budget: &MemoryBudget) -> Self {
        HeldRows { rows: Vec::new(), held: budget.hold() }
    }

    #[inline]
    pub fn push(&mut self, row: Vec<Value>) -> Result<()> {
        self.held.add("The JOIN result", || values_bytes(&row) + std::mem::size_of::<(Option<i64>, Vec<Value>)>())?;
        self.rows.push((None, row));
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct MemoryBudget {
    pub limit: Option<usize>,
    used: Arc<AtomicUsize>,
    /// Bytes that stay in use until the current statement ends.
    statement: usize,
}

impl MemoryBudget {
    pub fn hold(&self) -> Held {
        Held {
            limit: self.limit,
            used: Arc::clone(&self.used),
            bytes: 0,
        }
    }

    /// Size of one internal buffer: `default`, or an eighth of the limit if that is less.
    pub fn share(&self, default: usize) -> usize {
        self.limit.map_or(default, |l| default.min(l / 8))
    }

    /// Workers that may decode pages of `page_bytes` side by side within a quarter of the limit.
    pub fn workers(&self, wanted: usize, page_bytes: impl FnOnce() -> usize) -> usize {
        match self.limit {
            Some(l) if wanted > 1 => (l / 4 / page_bytes().max(1)).clamp(1, wanted),
            _ => wanted,
        }
    }

    /// Keeps `bytes` in use until `end_statement`.
    pub fn hold_for_statement(&mut self, what: &str, bytes: impl FnOnce() -> usize) -> Result<()> {
        let mut held = self.hold();
        held.add(what, bytes)?;
        self.statement += std::mem::take(&mut held.bytes);
        Ok(())
    }

    /// Returns the bytes of the outer statement for `end_statement`.
    pub fn begin_statement(&mut self) -> usize {
        std::mem::take(&mut self.statement)
    }

    pub fn end_statement(&mut self, outer: usize) {
        self.used.fetch_sub(self.statement, Ordering::Relaxed);
        self.statement = outer;
    }
}

/// Bytes in use by one operator. Dropping it releases them.
pub(crate) struct Held {
    limit: Option<usize>,
    used: Arc<AtomicUsize>,
    bytes: usize,
}

impl Held {
    /// `bytes` runs only if there is a limit.
    #[inline]
    pub fn add(&mut self, what: &str, bytes: impl FnOnce() -> usize) -> Result<()> {
        let Some(limit) = self.limit else { return Ok(()) };
        let bytes = bytes();
        self.bytes += bytes;
        let total = self.used.fetch_add(bytes, Ordering::Relaxed).saturating_add(bytes);
        if total <= limit {
            return Ok(());
        }
        Err(Error::MemoryLimit(format!(
            "{} needs at least {} bytes of working memory and memory_limit is {} bytes. \
             Raise memory_limit, or select fewer rows or columns",
            what, total, limit
        )))
    }

    /// Replaces what this operator holds.
    pub fn set(&mut self, what: &str, bytes: impl FnOnce() -> usize) -> Result<()> {
        self.shrink_to(0);
        self.add(what, bytes)
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn shrink_to(&mut self, bytes: usize) {
        let freed = self.bytes.saturating_sub(bytes);
        self.used.fetch_sub(freed, Ordering::Relaxed);
        self.bytes -= freed;
    }

    pub fn absorb(&mut self, mut other: Held) {
        self.bytes += std::mem::take(&mut other.bytes);
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.shrink_to(0);
    }
}

/// `SET memory_limit` takes bytes or a number with `KB`, `MB` or `GB` (powers of 1024). 0 removes
/// the limit.
pub(crate) fn parse_limit(text: &str) -> Result<Option<usize>> {
    let upper = text.trim().to_ascii_uppercase();
    let digits = upper.trim_end_matches(|c: char| !c.is_ascii_digit());
    let shift = match upper[digits.len()..].trim() {
        "" | "B" => 0,
        "KB" => 10,
        "MB" => 20,
        "GB" => 30,
        _ => 64,
    };
    digits
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(1usize.checked_shl(shift)?))
        .map(|n| (n > 0).then_some(n))
        .ok_or_else(|| {
            Error::Sql(format!(
                "Invalid memory_limit '{}' (expected bytes, or a size such as '512MB')",
                text
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_or_replaced_hold_frees_its_bytes() {
        let mut budget = MemoryBudget { limit: Some(100), ..Default::default() };
        let mut a = budget.hold();
        a.add("a", || 60).unwrap();
        let mut b = budget.hold();
        assert!(matches!(b.add("b", || 41), Err(Error::MemoryLimit(_))));
        drop(b);
        a.set("a", || 90).unwrap();
        a.shrink_to(10);
        budget.hold_for_statement("list", || 80).unwrap();
        let mut c = budget.hold();
        assert!(c.add("c", || 11).is_err());
        drop(c);
        budget.end_statement(0);
        let mut tx = budget.hold();
        tx.absorb(a);
        assert_eq!(tx.bytes(), 10);
        tx.add("tx", || 90).unwrap();
        drop(tx);
        assert_eq!(budget.used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn pages_end_at_the_row_or_the_byte_limit() {
        let row = |len| Row { rowid: 0, values: vec![Value::Blob(vec![0; len])] };
        let sizes = |rows: &[Row], bytes| -> Vec<usize> {
            page_chunks(rows, 3, bytes).iter().map(|c| c.len()).collect()
        };
        let mut rows: Vec<Row> = (0..7).map(|_| row(10)).collect();
        assert_eq!(sizes(&rows, 1 << 20), [3, 3, 1]);
        rows[1] = row(5000);
        assert_eq!(sizes(&rows, 4000), [2, 3, 2]);
        assert!(sizes(&[], 4000).is_empty());
    }

    #[test]
    fn limit_text() {
        for (text, bytes) in [("4096", 4096), ("64kb", 64 << 10), (" 512 MB ", 512 << 20), ("2GB", 2 << 30)] {
            assert_eq!(parse_limit(text).unwrap(), Some(bytes));
        }
        assert_eq!(parse_limit("0").unwrap(), None);
        for bad in ["", "MB", "-1", "1.5GB", "12 parsecs", "99999999999999999999", "99999999999999GB"] {
            assert!(parse_limit(bad).is_err(), "{bad}");
        }
    }
}
