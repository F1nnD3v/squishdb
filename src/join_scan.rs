//! The scan of a large table in an inner join.
//!
//! The first pass tests the filter and reads the join keys only. That is enough for the join
//! planner. The other columns are then read for the rows whose key has a partner on the other side.

use std::collections::{HashMap, HashSet};
use std::fs::File;

use crate::aggregate::Plan;
use crate::index::hash_value;
use crate::memory::{value_rows_bytes, Held};
use crate::scan::{decoded_bytes, pages_to_scan};
use crate::shared::Shared;
use crate::sql::{collect_expr_columns, extract_column_predicates, hash_row_keys, keeps_row, EvalSchema, Expr};
use crate::storage::{read_pax_batch_from_file, PageMeta};
use crate::types::{Error, Result, TableSchema, Value};
use crate::vector::ColumnVector;
use crate::{Database, ScanMetrics};

/// Smaller tables are read in one pass.
const MIN_PAGES: usize = 4;

struct KeptPage {
    page: Shared<PageMeta>,
    /// Rows that the filter keeps.
    slots: Vec<usize>,
    /// The join keys of the whole page, in the order of `JoinScan::keys`.
    keys: Vec<Option<ColumnVector>>,
    /// Kept rows on the pages before this one.
    before: usize,
}

pub(crate) struct JoinScan {
    schema: TableSchema,
    /// Columns of the result.
    kept: Vec<usize>,
    /// Positions in `kept` of the join keys.
    keys: Vec<usize>,
    pages: Vec<KeptPage>,
    /// Buffered rows that the filter keeps, with the columns of `kept`.
    hot: Vec<Vec<Value>>,
    pub(crate) len: usize,
    pub(crate) metrics: ScanMetrics,
    _held: Held,
}

/// Hash table of the other side, and the position in `JoinScan::kept` of each part of its key.
pub(crate) type Partners<'a> = (&'a HashMap<u64, Vec<usize>>, &'a [usize]);

/// Position in `JoinScan::kept` of a key of the join after this one, and the hashes of that key on
/// its other side.
pub(crate) type NextKeys = (usize, HashSet<u64>);

impl JoinScan {
    /// `None` if the table is small, an index matches, or the filter needs the row path.
    pub(crate) fn new(
        db: &Database,
        schema: &TableSchema,
        alias: &str,
        filter: Option<&Expr>,
        kept: &[usize],
        keys: Vec<usize>,
    ) -> Result<Option<Self>> {
        let what = format!("JOIN input '{alias}'");
        let (memory, path) = (&db.memory, &db.path);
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
        if keys.is_empty() || pages.len() < MIN_PAGES {
            return Ok(None);
        }

        let page_bytes = |page: &PageMeta| decoded_bytes(page, schema, Some(&plan.needed));
        let largest = || pages.iter().map(|p| page_bytes(p)).max().unwrap_or(0);
        let workers = memory.workers(db.pool.worker_count().min(pages.len()), largest);
        metrics.parallel_workers = workers;
        let shards: Vec<_> = pages.chunks(pages.len().div_ceil(workers)).collect();
        let parts = db.pool.execute_indexed(&shards, |_, shard| -> Result<(Vec<KeptPage>, Held)> {
            let (mut page_held, mut held) = (memory.hold(), memory.hold());
            let mut file = File::open(path)?;
            let mut kept_pages = Vec::new();
            for &page in *shard {
                page_held.set(&what, || page_bytes(page))?;
                let mut batch = read_pax_batch_from_file(&mut file, schema, page, &plan.needed, false)?;
                let slots = plan.prepare(&mut batch, &page.deleted_slots)?;
                if slots.is_empty() {
                    continue;
                }
                let keys: Vec<_> = keys.iter().map(|&key| batch.columns[kept[key]].clone()).collect();
                held.add(&what, || {
                    let keys: usize = keys.iter().flatten().map(ColumnVector::mem_bytes).sum();
                    keys + slots.len() * std::mem::size_of::<usize>()
                })?;
                kept_pages.push(KeptPage { page: page.clone(), slots, keys, before: 0 });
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
            len += page.slots.len();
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
        Ok(Some(JoinScan { schema, kept, keys, pages, hot, len, metrics, _held: held }))
    }

    /// Hash of a join key in row `row` of the kept rows, or `None` for NULL.
    pub(crate) fn key_hash(&self, row: usize, key: usize) -> Option<u64> {
        let at = self.pages.partition_point(|page| page.before + page.slots.len() <= row);
        let Some(page) = self.pages.get(at) else {
            let stored = self.len - self.hot.len();
            return hash_value(&self.hot[row - stored][key]);
        };
        let key = self.keys.iter().position(|&k| k == key)?;
        hash_value(&page.keys[key].as_ref()?.get_value(page.slots[row - page.before]))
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
        let (memory, path) = (&db.memory, &db.path);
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
            let mut file = File::open(path)?;
            let mut rows: Vec<Vec<Value>> = Vec::new();
            let mut skipped = 0;
            for KeptPage { page, slots, keys, .. } in *shard {
                let value = |column: &Option<ColumnVector>, slot| {
                    column.as_ref().map_or(Value::Null, |column| column.get_value(slot))
                };
                let mut found = Vec::new();
                let slots = match &partners {
                    None => slots,
                    Some((table, parts)) => {
                        let mut key = vec![Value::Null; parts.len()];
                        let all: Vec<usize> = (0..parts.len()).collect();
                        found.extend(slots.iter().copied().filter(|&slot| {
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
                        }));
                        &found
                    }
                };
                if slots.is_empty() {
                    continue;
                }
                page_held.set(&what, || page_bytes(page))?;
                let batch = match rest.contains(&true) {
                    true => Some(read_pax_batch_from_file(&mut file, &self.schema, page, &rest, false)?),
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
}
