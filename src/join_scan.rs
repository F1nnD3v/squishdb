//! The scan of a large table in an inner join.
//!
//! The first pass tests the filter and reads the join keys only. That is enough for the join
//! planner. The other columns are then read for the rows whose key has a partner on the other side.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use crate::aggregate::Plan;
use crate::index::hash_value;
use crate::join_columns::{concat, gather};
use crate::memory::{value_rows_bytes, Held};
use crate::scan::{decoded_bytes, pages_to_scan};
use crate::shared::Shared;
use crate::sql::{collect_expr_columns, extract_column_predicates, hash_row_keys, keeps_row, EvalSchema, Expr};
use crate::storage::{PageMeta, PageReader};
use crate::types::{Error, Result, TableSchema, Value};
use crate::vector::ColumnVector;
use crate::{Database, ScanMetrics};

struct KeptPage {
    page: Shared<PageMeta>,
    /// Rows that the filter keeps, or `None` for all rows.
    slots: Option<Vec<usize>>,
    /// Number of kept rows.
    len: usize,
    /// The join keys of the whole page, in the order of `JoinScan::keys`.
    keys: Vec<Option<ColumnVector>>,
    /// Kept rows on the pages before this one.
    before: usize,
}

impl KeptPage {
    /// Row of the page that is kept row `at` of it.
    #[inline]
    fn slot(&self, at: usize) -> usize {
        self.slots.as_ref().map_or(at, |slots| slots[at])
    }
}

pub(crate) struct JoinScan {
    schema: TableSchema,
    /// Columns of the result.
    kept: Vec<usize>,
    /// Positions in `kept` of the join keys.
    keys: Vec<usize>,
    pages: KeptPages,
    /// Buffered rows that the filter keeps, with the columns of `kept`.
    hot: Vec<Vec<Value>>,
    pub(crate) len: usize,
    pub(crate) metrics: ScanMetrics,
    _held: Held,
}

#[cfg(not(any(windows, debug_assertions)))]
type KeptPages = Vec<KeptPage>;

/// Pages whose buffers the next query uses again. On Windows that makes TPC-H 13% faster. The
/// allocator of Linux keeps the memory itself, and there Q5 got 20% slower.
/// Debug builds do it too, so that the tests cover it on every system.
#[cfg(any(windows, debug_assertions))]
struct KeptPages {
    pages: Vec<KeptPage>,
    buffers: std::sync::Arc<crate::buffers::Buffers>,
}

#[cfg(any(windows, debug_assertions))]
impl std::ops::Deref for KeptPages {
    type Target = [KeptPage];

    fn deref(&self) -> &[KeptPage] {
        &self.pages
    }
}

#[cfg(any(windows, debug_assertions))]
impl Drop for KeptPages {
    fn drop(&mut self) {
        for page in &mut self.pages {
            self.buffers.give_columns(std::mem::take(&mut page.keys));
            self.buffers.give(page.slots.take().unwrap_or_default());
        }
    }
}

/// Hash table of the other side, and the position in `JoinScan::kept` of each part of its key.
pub(crate) type Partners<'a> = (&'a HashMap<u64, Vec<usize>>, &'a [usize]);

/// Position in `JoinScan::kept` of a key of the join after this one, and the hashes of that key on
/// its other side.
pub(crate) type NextKeys = (usize, HashSet<u64>);

impl JoinScan {
    /// `None` if no page is left to read, an index matches, or the filter needs the row path.
    pub(crate) fn new(
        db: &Database,
        schema: &TableSchema,
        alias: &str,
        filter: Option<&Expr>,
        kept: &[usize],
        keys: Vec<usize>,
    ) -> Result<Option<Self>> {
        let what = format!("JOIN input '{alias}'");
        let memory = &db.memory;
        let mut plan = Plan::new(db, schema);
        if let Some(filter) = filter {
            let indexed = db.match_index_plan(&schema.name, &extract_column_predicates(filter));
            match Plan::for_filter(db, schema, alias, filter) {
                Some(typed) if indexed.is_none() => plan = typed,
                _ => return Ok(None),
            }
            collect_expr_columns(filter, schema, &mut plan.needed)?;
        }
        for &key in &keys {
            plan.needed[kept[key]] = true;
        }
        let idx = db
            .find_table_idx(&schema.name)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", schema.name)))?;
        let (pages, mut metrics) = pages_to_scan(&db.catalog.tables[idx].pages, schema, filter);
        if keys.is_empty() || pages.is_empty() {
            return Ok(None);
        }

        let page_bytes = |page: &PageMeta| decoded_bytes(page, schema, Some(&plan.needed));
        let largest = || pages.iter().map(|p| page_bytes(p)).max().unwrap_or(0);
        let workers = memory.workers(db.pool.worker_count().min(pages.len()), largest);
        metrics.parallel_workers = workers;
        let shards: Vec<_> = pages.chunks(pages.len().div_ceil(workers)).collect();
        let parts = db.pool.execute_indexed(&shards, |_, shard| -> Result<(Vec<KeptPage>, Held)> {
            let (mut page_held, mut held) = (memory.hold(), memory.hold());
            let mut reader = PageReader::new(&db.path, &db.cache);
            let mut kept_pages = Vec::new();
            for &page in *shard {
                page_held.set(&what, || page_bytes(page))?;
                let mut batch = reader.batch(schema, page, &plan.needed, false)?;
                let slots = match filter.is_none() && page.deleted_slots.is_empty() {
                    true => None,
                    false => Some(plan.prepare(&mut batch, &page.deleted_slots)?),
                };
                let len = slots.as_ref().map_or(batch.row_count, Vec::len);
                if len == 0 {
                    continue;
                }
                let keys: Vec<_> = keys.iter().map(|&key| batch.columns[kept[key]].take()).collect();
                plan.buffers.give_columns(batch.columns);
                held.add(&what, || {
                    let keys: usize = keys.iter().flatten().map(ColumnVector::mem_bytes).sum();
                    keys + slots.as_ref().map_or(0, Vec::len) * std::mem::size_of::<usize>()
                })?;
                kept_pages.push(KeptPage { page: page.clone(), slots, len, keys, before: 0 });
            }
            Ok((kept_pages, held))
        });
        let mut held = memory.hold();
        let mut pages: Vec<KeptPage> = Vec::new();
        for part in parts {
            let (part, part_held) = part?;
            pages.extend(part);
            held.absorb(part_held);
        }
        let mut len = 0;
        for page in &mut pages {
            page.before = len;
            len += page.len;
        }

        let names = EvalSchema::from_single(alias, schema).with_now(db.stmt_now());
        let mut hot = Vec::new();
        for row in db.hot_buffers.get(&schema.name.to_ascii_lowercase()).iter().flat_map(|hot| hot.iter()) {
            let keep = filter.map_or(Ok(true), |f| keeps_row(f, &names, &row.values, None))?;
            if keep {
                hot.push(kept.iter().map(|&c| row.values[c].clone()).collect());
            }
        }
        held.add(&what, || value_rows_bytes(&hot))?;
        len += hot.len();
        let (schema, kept) = (schema.clone(), kept.to_vec());
        #[cfg(any(windows, debug_assertions))]
        let pages = KeptPages { pages, buffers: db.cache.buffers.clone() };
        Ok(Some(JoinScan { schema, kept, keys, pages, hot, len, metrics, _held: held }))
    }

    /// Hash of a join key in row `row` of the kept rows, or `None` for NULL.
    pub(crate) fn key_hash(&self, row: usize, key: usize) -> Option<u64> {
        let at = self.pages.partition_point(|page| page.before + page.len <= row);
        let Some(page) = self.pages.get(at) else {
            let stored = self.len - self.hot.len();
            return hash_value(&self.hot[row - stored][key]);
        };
        let key = self.keys.iter().position(|&k| k == key)?;
        hash_value(&page.keys[key].as_ref()?.get_value(page.slot(row - page.before)))
    }

    /// The INTEGER join key in column `key` of every row. `None` if `key` is no join key.
    pub(crate) fn key_column(&self, db: &Database, key: usize) -> Option<ColumnVector> {
        let at = self.keys.iter().position(|&k| k == key)?;
        let ints = |page: &KeptPage| matches!(page.keys[at], Some(ColumnVector::Int64 { .. }));
        if !self.pages.iter().all(ints) {
            return None;
        }
        let mut data = vec![0; self.len];
        let mut valid = Vec::new();
        self.fill_key(db, at, &mut data, |key| match key {
            ColumnVector::Int64 { data, .. } => Some(data),
            _ => None,
        });
        let hot = &mut data[self.len - self.hot.len()..];
        for (value, row) in hot.iter_mut().zip(&self.hot) {
            *value = if let Value::Integer(v) = row[key] { v } else { 0 };
        }
        let has_null = |page: &KeptPage| matches!(&page.keys[at], Some(ColumnVector::Int64 { valid: Some(_), .. }));
        if self.pages.iter().any(has_null) || self.hot.iter().any(|row| row[key].is_null()) {
            valid = vec![true; self.len];
            self.fill_key(db, at, &mut valid, |key| match key {
                ColumnVector::Int64 { valid, .. } => valid.as_deref(),
                _ => None,
            });
            let hot = &mut valid[self.len - self.hot.len()..];
            hot.iter_mut().zip(&self.hot).for_each(|(valid, row)| *valid = !row[key].is_null());
        }
        Some(ColumnVector::Int64 { data, valid: (!valid.is_empty()).then_some(valid) })
    }

    /// Sets the values of the rows in pages, page by page on all workers. A page for which `of_page`
    /// returns `None` keeps its values.
    fn fill_key<T: Copy + Send>(
        &self,
        db: &Database,
        at: usize,
        mut values: &mut [T],
        of_page: impl Fn(&ColumnVector) -> Option<&[T]> + Sync,
    ) {
        let mut parts = Vec::with_capacity(self.pages.len());
        for page in self.pages.iter() {
            let (part, rest) = values.split_at_mut(page.len);
            parts.push((page, Mutex::new(part)));
            values = rest;
        }
        db.pool.execute_each(&parts, |(page, part)| {
            let mut part = part.lock().unwrap_or_else(|e| e.into_inner());
            match (page.keys[at].as_ref().and_then(&of_page), &page.slots) {
                (Some(values), None) => part.copy_from_slice(values),
                (Some(values), Some(slots)) => part.iter_mut().zip(slots).for_each(|(out, &slot)| *out = values[slot]),
                (None, _) => {}
            }
        });
    }

    /// The columns of the result that `needed` marks, for the ascending `rows` of the kept rows.
    pub(crate) fn columns(
        &self,
        db: &Database,
        needed: &[bool],
        rows: &[usize],
    ) -> Result<Vec<Option<ColumnVector>>> {
        let what = format!("The rows of '{}'", self.schema.name);
        let memory = &db.memory;
        let mut rest = vec![false; self.schema.columns.len()];
        self.kept.iter().zip(needed).for_each(|(&column, &needed)| rest[column] = needed);
        let page_bytes = |page: &PageMeta| decoded_bytes(page, &self.schema, Some(&rest));
        let largest = || self.pages.iter().map(|p| page_bytes(&p.page)).max().unwrap_or(0);
        let mut used = Vec::new();
        let mut left = rows;
        for page in self.pages.iter() {
            let end = left.partition_point(|&row| row < page.before + page.len);
            if end > 0 {
                used.push((page, &left[..end]));
            }
            left = &left[end..];
        }
        let workers = memory.workers(db.pool.worker_count(), largest).min(used.len()).max(1);
        let shards: Vec<&[(&KeptPage, &[usize])]> = used.chunks(used.len().div_ceil(workers).max(1)).collect();
        let read: Vec<usize> = (0..self.kept.len()).filter(|&at| needed[at]).collect();
        let parts = db.pool.execute_indexed(&shards, |_, shard| -> Result<Vec<Vec<ColumnVector>>> {
            let mut page_held = memory.hold();
            let mut reader = PageReader::new(&db.path, &db.cache);
            let mut parts: Vec<Vec<ColumnVector>> = read.iter().map(|_| Vec::new()).collect();
            for (page, rows) in *shard {
                page_held.set(&what, || page_bytes(&page.page))?;
                let batch = reader.batch(&self.schema, &page.page, &rest, false)?;
                let slots = rows.iter().map(|row| page.slot(row - page.before));
                for (part, &at) in parts.iter_mut().zip(&read) {
                    let column = &self.schema.columns[self.kept[at]];
                    part.push(match &batch.columns[self.kept[at]] {
                        Some(read) => gather(read, slots.clone(), &db.cache.buffers),
                        None => ColumnVector::filled(column.col_type, None, rows.len()),
                    });
                }
                db.cache.buffers.give_columns(batch.columns);
            }
            Ok(parts)
        });
        let mut parts = parts.into_iter().collect::<Result<Vec<_>>>()?;
        let stored = self.len - self.hot.len();
        let mut columns: Vec<Option<ColumnVector>> = self.kept.iter().map(|_| None).collect();
        for (n, &at) in read.iter().enumerate() {
            let col_type = self.schema.columns[self.kept[at]].col_type;
            let mut pages: Vec<ColumnVector> = parts.iter_mut().flat_map(|part| std::mem::take(&mut part[n])).collect();
            let hot: Vec<Value> = left.iter().map(|row| self.hot[row - stored][at].clone()).collect();
            if !hot.is_empty() || pages.is_empty() {
                pages.push(ColumnVector::from_values(col_type, hot));
            }
            columns[at] = Some(concat(col_type, pages));
        }
        Ok(columns)
    }

    /// The kept rows in scan order. With `partners`, rows without a partner may be missing. With
    /// `next` too, so may rows that the next join removes, and the second result counts their pairs.
    pub(crate) fn rows(
        self,
        db: &Database,
        partners: Option<Partners>,
        next: Option<NextKeys>,
    ) -> Result<(Vec<Vec<Value>>, usize)> {
        let what = format!("The rows of '{}'", self.schema.name);
        let memory = &db.memory;
        // Position in `self.keys` of each part of the key.
        let partners = partners.and_then(|(table, key)| {
            let parts = key.iter().map(|k| self.keys.iter().position(|own| own == k));
            Some((table, parts.collect::<Option<Vec<usize>>>()?))
        });
        let next = next.and_then(|(key, hashes)| Some((self.keys.iter().position(|&own| own == key)?, hashes)));
        let mut rest = vec![false; self.schema.columns.len()];
        for (at, &column) in self.kept.iter().enumerate() {
            rest[column] = !self.keys.contains(&at);
        }
        let page_bytes = |page: &PageMeta| decoded_bytes(page, &self.schema, Some(&rest));
        let largest = || self.pages.iter().map(|p| page_bytes(&p.page)).max().unwrap_or(0);
        let workers = memory.workers(db.pool.worker_count(), largest);
        let shards: Vec<&[KeptPage]> =
            self.pages.chunks(self.pages.len().div_ceil(workers).max(1)).collect();
        let parts = db.pool.execute_indexed(&shards, |_, shard| -> Result<(Vec<Vec<Value>>, usize, Held)> {
            let (mut page_held, mut held) = (memory.hold(), memory.hold());
            let mut reader = PageReader::new(&db.path, &db.cache);
            let mut rows: Vec<Vec<Value>> = Vec::new();
            let mut skipped = 0;
            for kept_page in *shard {
                let KeptPage { page, keys, .. } = kept_page;
                let slots = (0..kept_page.len).map(|at| kept_page.slot(at));
                let value = |column: &Option<ColumnVector>, slot| {
                    column.as_ref().map_or(Value::Null, |column| column.get_value(slot))
                };
                let slots: Vec<usize> = match &partners {
                    None => slots.collect(),
                    Some((table, parts)) => {
                        let mut key = vec![Value::Null; parts.len()];
                        let all: Vec<usize> = (0..parts.len()).collect();
                        slots.filter(|&slot| {
                            for (value_of, &part) in key.iter_mut().zip(parts) {
                                *value_of = value(&keys[part], slot);
                            }
                            let Some(pairs) = hash_row_keys(&key, &all).and_then(|h| table.get(&h)) else {
                                return false;
                            };
                            let stays = next.as_ref().is_none_or(|(part, hashes)| {
                                hash_value(&value(&keys[*part], slot)).is_some_and(|h| hashes.contains(&h))
                            });
                            if !stays {
                                skipped += pairs.len();
                            }
                            stays
                        })
                        .collect()
                    }
                };
                if slots.is_empty() {
                    continue;
                }
                page_held.set(&what, || page_bytes(page))?;
                let batch = match rest.contains(&true) {
                    true => Some(reader.batch(&self.schema, page, &rest, false)?),
                    false => None,
                };
                let columns: Vec<&Option<ColumnVector>> = (self.kept.iter().enumerate())
                    .map(|(at, &column)| match self.keys.iter().position(|&key| key == at) {
                        Some(key) => &keys[key],
                        None => batch.as_ref().map_or(&None, |batch| &batch.columns[column]),
                    })
                    .collect();
                let first = rows.len();
                rows.extend(slots.iter().map(|&slot| columns.iter().map(|c| value(c, slot)).collect()));
                held.add(&what, || value_rows_bytes(&rows[first..]))?;
            }
            Ok((rows, skipped, held))
        });
        let (mut rows, mut skipped) = (Vec::new(), 0);
        for part in parts {
            // The caller counts the rows from here on.
            let part = part?;
            rows.extend(part.0);
            skipped += part.1;
        }
        rows.extend(self.hot);
        Ok((rows, skipped))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, DbOptions};

    #[test]
    fn a_key_hash_belongs_to_the_row_with_that_number() {
        let path = std::env::temp_dir().join(format!("squishdb_join_scan_{}.sqdb", std::process::id()));
        let opts = DbOptions { page_rows: 8, ..DbOptions::default() };
        let mut db = Database::open_with_options(&path, opts).unwrap();
        db.execute("CREATE TABLE t (pad TEXT, id INTEGER, s TEXT)").unwrap();
        let null = |i: i64, v| if i % 5 == 0 { Value::Null } else { v };
        let row = |i: i64| vec![Value::Null, null(i, Value::Integer(i)), Value::Text(format!("s{}", i % 3))];
        db.bulk_insert("t", (0..64).map(row).collect()).unwrap();
        db.execute("DELETE FROM t WHERE id BETWEEN 7 AND 18; INSERT INTO t VALUES ('hot', 99, 's9')").unwrap();

        let schema = db.table_schema("t").unwrap().clone();
        let scan = JoinScan::new(&db, &schema, "t", None, &[2, 1], vec![0, 1]).unwrap().unwrap();
        let hashes: Vec<_> = (0..scan.len).map(|row| [scan.key_hash(row, 0), scan.key_hash(row, 1)]).collect();
        let rows = scan.rows(&db, None, None).unwrap().0;
        let want: Vec<_> = rows.iter().map(|row| [hash_value(&row[0]), hash_value(&row[1])]).collect();
        assert!(rows.len() > 50 && hashes.contains(&[hash_value(&Value::Text("s9".into())), hash_value(&Value::Integer(99))]));
        assert_eq!(hashes, want);

        drop(db);
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    /// Every buffer that the scan took is there again, also if the join after it panics.
    #[test]
    fn a_dropped_scan_gives_its_buffers_back() {
        let path = std::env::temp_dir().join(format!("squishdb_join_scan_buffers_{}.sqdb", std::process::id()));
        const ROWS: usize = 4096;
        let opts = DbOptions { page_rows: ROWS, ..DbOptions::default() };
        let mut db = Database::open_with_options(&path, opts).unwrap();
        db.execute("CREATE TABLE t (id INTEGER, n INTEGER)").unwrap();
        let row = |i: i64| vec![Value::Integer(i * 7919 % 10_007), Value::Integer(i % 5)];
        db.bulk_insert("t", (0..ROWS as i64).map(row).collect()).unwrap();
        db.execute("DELETE FROM t WHERE id = 0").unwrap();

        let schema = db.table_schema("t").unwrap().clone();
        let scan = JoinScan::new(&db, &schema, "t", None, &[0, 1], vec![0]).unwrap().unwrap();
        let Some(ColumnVector::Int64 { data, .. }) = &scan.pages[0].keys[0] else { panic!("no key") };
        let (key, slots) = (data.as_ptr(), scan.pages[0].slots.as_ref().unwrap().as_ptr());
        let join = std::panic::AssertUnwindSafe(move || {
            let _scan = scan;
            panic!("the join fails")
        });
        assert!(std::panic::catch_unwind(join).is_err());
        let ints: Vec<Vec<i64>> = (0..4).map(|_| db.cache.buffers.take(ROWS)).collect();
        let rows: Vec<Vec<usize>> = (0..4).map(|_| db.cache.buffers.take(ROWS)).collect();
        if cfg!(any(windows, debug_assertions)) {
            assert!(ints.iter().any(|b| b.as_ptr() == key) && rows.iter().any(|b| b.as_ptr() == slots));
        }
        assert!(ints.iter().all(Vec::is_empty) && rows.iter().all(Vec::is_empty));

        drop(db);
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }
}
