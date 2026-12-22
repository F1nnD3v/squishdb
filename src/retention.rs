//! `DELETE ... WHERE <column> <op> <constant>` driven by page zone maps.
//!
//! A page whose bounds all satisfy the comparison is deleted after reading only its rowids. A page
//! whose bounds all fail is not read. Other pages decode the compared column and the rowids.

use crate::memory::DELETED_ROW_BYTES;
use crate::sql::{cmp_matches, column_cutoff};
use crate::storage::PageMeta;
use crate::types::{Result, Row, Value};
use crate::vector::ColumnVector;
use crate::wal::WalOp;
use crate::{Database, Expr};

/// Live slots to delete on one page. `None` means every slot.
type PageDeletes = (usize, Option<Vec<u32>>);

impl Database {
    /// Returns `None` when `delete_where` must evaluate full rows: the predicate is not a single
    /// `<`, `<=`, `>` or `>=` against a constant, or foreign keys need the deleted values.
    pub(crate) fn delete_by_zone_maps(
        &mut self,
        table_idx: usize,
        where_clause: Option<&Expr>,
    ) -> Result<Option<usize>> {
        let schema = &self.catalog.tables[table_idx].schema;
        let Some((col, op, cutoff)) =
            where_clause.and_then(|expr| column_cutoff(expr, schema, self.stmt_now))
        else {
            return Ok(None);
        };
        if self.foreign_keys_enabled && !self.find_referencing_fks(&schema.name).is_empty() {
            return Ok(None);
        }
        let schema = schema.clone();
        let matches = |v: &Value| !v.is_null() && cmp_matches(op, v, &cutoff);

        // Read everything first, so a corrupt page fails the statement before any row changes.
        let mut rowids: Vec<i64> = Vec::new();
        let mut page_deletes: Vec<PageDeletes> = Vec::new();
        let mut held = self.memory.hold();
        for (p_idx, page) in self.catalog.tables[table_idx].pages.iter().enumerate() {
            if page.live_rows() == 0 {
                continue;
            }
            let page_match = match_page(page, col, matches);
            if page_match == Some(false) {
                continue;
            }
            if page_match == Some(true) {
                held.add("DELETE", || page.row_count as usize * DELETED_ROW_BYTES)?;
                let ids = self.storage.read_pax_column(&schema, page, None)?;
                if let ColumnVector::Int64 { data, .. } = ids {
                    rowids.extend(live_slots(page).map(|slot| data[slot as usize]));
                }
                page_deletes.push((p_idx, None));
                continue;
            }
            let mut needed = vec![false; schema.columns.len()];
            needed[col] = true;
            let batch = self.storage.read_pax_batch(&schema, page, &needed, true)?;
            if let Some(values) = &batch.columns[col] {
                let slots: Vec<u32> = live_slots(page)
                    .filter(|&slot| matches(&values.get_value(slot as usize)))
                    .collect();
                if !slots.is_empty() {
                    held.add("DELETE", || slots.len() * DELETED_ROW_BYTES)?;
                    rowids.extend(slots.iter().map(|&slot| batch.rowids[slot as usize]));
                    page_deletes.push((p_idx, Some(slots)));
                }
            }
        }
        let key = schema.name.to_ascii_lowercase();
        if let Some(hot) = self.hot_buffers.get(&key) {
            let paged = rowids.len();
            rowids.extend(hot.iter().filter(|r| matches(&r.values[col])).map(|r| r.rowid));
            held.add("DELETE", || (rowids.len() - paged) * DELETED_ROW_BYTES)?;
        }
        if rowids.is_empty() {
            return Ok(Some(0));
        }

        let mut old_slots: Vec<(usize, Vec<u32>)> = Vec::with_capacity(page_deletes.len());
        for (p_idx, slots) in page_deletes {
            let page = &mut self.catalog.tables[table_idx].pages[p_idx];
            let merged = match slots {
                None => (0..page.row_count).collect(),
                Some(slots) => {
                    let mut merged = [page.deleted_slots.as_slice(), &slots].concat();
                    merged.sort_unstable();
                    merged
                }
            };
            old_slots.push((p_idx, std::mem::replace(&mut page.deleted_slots, merged)));
        }
        let mut old_hot: Vec<(usize, Row)> = Vec::new();
        if let Some(hot) = self.hot_buffers.get_mut(&key) {
            for (pos, row) in std::mem::take(hot).into_rows().into_iter().enumerate() {
                if matches(&row.values[col]) {
                    old_hot.push((pos, row));
                } else {
                    hot.extend([row]);
                }
            }
        }

        let count = rowids.len();
        if let Err(e) = self.record_wal_op(WalOp::DeleteRowIds {
            table_name: schema.name,
            rowids,
        }) {
            for (p_idx, slots) in old_slots {
                self.catalog.tables[table_idx].pages[p_idx].deleted_slots = slots;
            }
            let hot = self.hot_buffers.entry(key).or_default();
            let mut rows = std::mem::take(hot).into_rows();
            for (pos, row) in old_hot {
                rows.insert(pos, row);
            }
            *hot = rows.into();
            return Err(e);
        }
        self.keep_for_transaction(held);
        Ok(Some(count))
    }
}

/// `Some(true)` if every row on the page matches, `Some(false)` if none does, `None` if the zone
/// map cannot tell. Bounds include deleted rows, which can only turn an answer into `None`.
fn match_page(page: &PageMeta, col: usize, matches: impl Fn(&Value) -> bool) -> Option<bool> {
    // Pages written before ADD COLUMN have no zone map for the new column.
    let zone = page.zone_maps.get(col)?;
    let lo = matches(zone.min_val.as_ref()?);
    let hi = matches(zone.max_val.as_ref()?);
    match (lo, hi) {
        (true, true) if zone.null_count == 0 => Some(true),
        (false, false) => Some(false),
        _ => None,
    }
}

fn live_slots(page: &PageMeta) -> impl Iterator<Item = u32> + '_ {
    let mut deleted = page.deleted_slots.iter().peekable();
    (0..page.row_count).filter(move |slot| deleted.next_if_eq(&slot).is_none())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::pax::CHUNKS_DECODED;
    use crate::types::Value;
    use crate::wal::WalFile;
    use crate::{Database, DbOptions, QueryResult};

    const COLS: usize = 5;

    /// Ten pages of ten rows with `ts` equal to 0..100, reopened so no page is cached.
    fn open(name: &str) -> (PathBuf, Database) {
        let path = std::env::temp_dir().join(format!(
            "squishdb_retention_unit_{}_{}.sqdb",
            name,
            std::process::id()
        ));
        remove(&path);
        let options = DbOptions {
            page_rows: 10,
            parallel_workers: 1,
            ..DbOptions::default()
        };
        let mut db = Database::open_with_options(&path, options.clone()).unwrap();
        db.execute("CREATE TABLE r (ts INTEGER, a TEXT, b TEXT, c REAL, d INTEGER)")
            .unwrap();
        let rows = (0..100i64)
            .map(|i| {
                vec![
                    Value::Integer(i),
                    Value::Text(format!("a{i}")),
                    Value::Text(format!("b{i}")),
                    Value::Real(i as f64),
                    Value::Integer(i),
                ]
            })
            .collect();
        db.bulk_insert("r", rows).unwrap();
        db.checkpoint().unwrap();
        drop(db);
        let db = Database::open_with_options(&path, options).unwrap();
        assert_eq!(db.catalog.tables[0].pages.len(), 10);
        (path, db)
    }

    fn remove(path: &std::path::Path) {
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    /// Returns affected rows and the (rowid, column) chunks decoded by the delete.
    fn delete(db: &mut Database, filter: &str) -> (usize, (usize, usize)) {
        CHUNKS_DECODED.with(|c| c.set((0, 0)));
        let res = db.execute(&format!("DELETE FROM r WHERE {filter}")).unwrap();
        let QueryResult::Affected(n) = res[0] else {
            panic!("unexpected result: {res:?}");
        };
        (n, CHUNKS_DECODED.with(|c| c.get()))
    }

    #[test]
    fn expired_pages_decode_rowids_only_and_unaffected_pages_decode_nothing() {
        let (path, mut db) = open("chunks");
        assert_eq!(delete(&mut db, "ts < 0"), (0, (0, 0)));
        // Three expired pages, no mixed page.
        assert_eq!(delete(&mut db, "ts < 30"), (30, (3, 0)));
        // One expired page and one mixed page, which decodes `ts` and its rowids.
        assert_eq!(delete(&mut db, "45 > ts"), (15, (2, 1)));
        // The full-row path decodes every column of the same two pages, then the rowids again.
        assert_eq!(delete(&mut db, "ts < 55 AND 1 = 1"), (10, (4, 2 * COLS)));
        drop(db);
        remove(&path);
    }

    #[test]
    fn failed_wal_append_restores_every_row() {
        let (path, mut db) = open("wal_failure");
        db.execute("DELETE FROM r WHERE d = 3").unwrap();
        db.execute("INSERT INTO r VALUES (5, 'x', 'x', 0.0, 1), (500, 'y', 'y', 0.0, 2), (6, 'z', 'z', 0.0, 3)")
            .unwrap();
        let rows = |db: &mut Database| format!("{:?}", db.scan_all("r").unwrap());
        let before = rows(&mut db);

        let read_only = WalFile::open_readonly(&path).unwrap();
        let wal = std::mem::replace(&mut db.wal, read_only);
        assert!(db.execute("DELETE FROM r WHERE ts < 25").is_err());
        assert_eq!(rows(&mut db), before);

        db.wal = wal;
        assert_eq!(delete(&mut db, "ts < 25").0, 26);
        drop(db);
        remove(&path);
    }

    #[test]
    fn corrupt_page_fails_the_delete_before_any_row_changes() {
        let (path, mut db) = open("corrupt");
        let page = db.catalog.tables[0].pages[2].clone();
        let (data, header) = db.storage.read_pax_header(&page).unwrap();
        drop(db);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[data as usize + header.rowids_chunk.rel_offset as usize] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();

        let mut db = Database::open(&path).unwrap();
        assert!(db.execute("DELETE FROM r WHERE ts < 50").is_err());
        assert_eq!(db.count_rows("r").unwrap(), 100);
        drop(db);
        remove(&path);
    }
}
