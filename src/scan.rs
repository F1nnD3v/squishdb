//! Page-at-a-time table scan for work that must not hold a whole table in memory.

use std::fs::File;

use crate::aggregate::Plan;
use crate::shared::Shared;
use crate::sql::{collect_expr_columns, keeps_row, page_might_match, EvalSchema, Expr};
use crate::storage::{read_pax_page_from_file, PageMeta};
use crate::types::{ColumnType, Error, Result, Row, TableSchema, Value};
use crate::vector::ColumnBatch;
use crate::{Database, ScanMetrics};

/// Limit on the estimated decoded size of the pages read ahead by one scan.
pub(crate) const READ_AHEAD_BYTES: usize = 32 << 20;

/// Decoded size of a page in memory, estimated from its metadata. With `needed`, only those
/// columns are decoded.
///
/// shortcut: counts a repeated TEXT value once, because pages store it once. Upgrade when page
/// metadata records the decoded size.
pub(crate) fn decoded_bytes(
    meta: &PageMeta,
    schema: &TableSchema,
    needed: Option<&[bool]>,
) -> usize {
    let row = std::mem::size_of::<Row>() + schema.columns.len() * std::mem::size_of::<Value>();
    let raw = needed.map_or(true, |needed| {
        let wide = |t| matches!(t, ColumnType::Text | ColumnType::Blob);
        schema.columns.iter().zip(needed).any(|(c, &n)| n && wide(c.col_type))
    });
    meta.row_count as usize * row + if raw { meta.raw_pax_len as usize } else { 0 }
}

/// Size in memory of the `needed` columns of a page, with `computed` columns that a query adds.
///
/// shortcut: counts a repeated TEXT value once, like `decoded_bytes`.
pub(crate) fn column_bytes(meta: &PageMeta, schema: &TableSchema, needed: &[bool], computed: usize) -> usize {
    let mut text = 0;
    let mut row = std::mem::size_of::<usize>() + computed * std::mem::size_of::<Value>();
    for (column, _) in schema.columns.iter().zip(needed).filter(|&(_, &needed)| needed) {
        // Eight bytes for the value or the end of a text, and one that says if it is NULL.
        row += 9;
        match column.col_type {
            ColumnType::Text => text = meta.raw_pax_len as usize,
            ColumnType::Blob => {
                row += std::mem::size_of::<Vec<u8>>();
                text = meta.raw_pax_len as usize;
            }
            _ => {}
        }
    }
    meta.row_count as usize * row + text
}

/// The live rows of a page for which `filter` is true, with the columns in `needed`.
///
/// Reads the columns of the filter first, and the rowids and the others only if some row
/// matches. `read` returns the given columns, with rowids if the second argument is true. `typed` tests a page column by
/// column, and is `None` if the filter needs the row path.
pub(crate) fn matching_rows(
    filter: &Expr,
    typed: Option<&Plan>,
    names: &EvalSchema,
    schema: &TableSchema,
    meta: &PageMeta,
    needed: Option<&[bool]>,
    mut read: impl FnMut(&[bool], bool) -> Result<ColumnBatch>,
) -> Result<Vec<Row>> {
    let count = schema.columns.len();
    let mut tested = vec![false; count];
    collect_expr_columns(filter, schema, &mut tested)?;
    let mut batch = read(&tested, false)?;
    let tested: Vec<usize> = (0..count).filter(|&c| tested[c]).collect();
    let value = |batch: &ColumnBatch, col: usize, slot: usize| {
        batch.columns[col].as_ref().map_or(Value::Null, |v| v.get_value(slot))
    };

    let slots = match typed.map(|plan| plan.prepare(&mut batch, &meta.deleted_slots)) {
        Some(Ok(slots)) => slots,
        // One row at a time decides whether the statement fails.
        None | Some(Err(Error::Sql(_))) => {
            batch.rowids = read(&vec![false; count], true)?.rowids;
            let mut row = Row { rowid: 0, values: vec![Value::Null; count] };
            let mut slots = Vec::new();
            for slot in (0..batch.row_count).filter(|&slot| !meta.is_deleted(slot as u32)) {
                row.rowid = batch.rowids[slot];
                for &col in &tested {
                    row.values[col] = value(&batch, col, slot);
                }
                if keeps_row(filter, names, &row.values, Some(row.rowid))? {
                    slots.push(slot);
                }
            }
            slots
        }
        Some(Err(err)) => return Err(err),
    };
    if slots.is_empty() {
        if let Some(plan) = typed {
            plan.give(batch, slots);
        }
        return Ok(Vec::new());
    }

    let wanted = |c: usize| needed.map_or(true, |n| n.get(c).copied().unwrap_or(true));
    let rest: Vec<bool> = (0..count).map(|c| wanted(c) && batch.columns[c].is_none()).collect();
    if batch.rowids.is_empty() || rest.contains(&true) {
        let mut others = read(&rest, batch.rowids.is_empty())?;
        if batch.rowids.is_empty() {
            batch.rowids = others.rowids;
        }
        for c in (0..count).filter(|&c| rest[c]) {
            batch.columns[c] = others.columns[c].take();
        }
    }
    let columns: Vec<usize> = (0..count).filter(|&c| wanted(c)).collect();
    let mut rows: Vec<Row> = slots
        .iter()
        .map(|&slot| Row { rowid: batch.rowids[slot], values: vec![Value::Null; count] })
        .collect();
    for c in columns {
        for (row, &slot) in rows.iter_mut().zip(&slots) {
            row.values[c] = value(&batch, c, slot);
        }
    }
    if let Some(plan) = typed {
        plan.give(batch, slots);
    }
    Ok(rows)
}

/// The pages with live rows that may match, by their zone maps and Bloom filters.
pub(crate) fn pages_to_scan<'a>(
    all_pages: &'a [Shared<PageMeta>],
    schema: &TableSchema,
    filter: Option<&Expr>,
) -> (Vec<&'a Shared<PageMeta>>, ScanMetrics) {
    let mut metrics = ScanMetrics { total_pages: all_pages.len(), ..Default::default() };
    let mut pages = Vec::with_capacity(all_pages.len());
    for page in all_pages.iter().filter(|p| p.live_rows() > 0) {
        let (zones, blooms) = filter.map_or((true, true), |expr| {
            page_might_match(
                expr,
                schema,
                page.min_rowid,
                page.max_rowid,
                page.row_count,
                &page.zone_maps,
                &page.blooms,
            )
        });
        if !zones {
            metrics.pruned_by_zonemap += 1;
        } else if !blooms {
            metrics.pruned_by_bloom += 1;
        } else {
            pages.push(page);
        }
    }
    metrics.pages_scanned = pages.len();
    (pages, metrics)
}

impl Database {
    /// Calls `visit` with the visible rows of `table`, one stored page at a time, then with the
    /// buffered hot rows in chunks. Row order matches `scan_all`.
    ///
    /// The slice is valid only during the call, and batches are never empty. Workers decode up
    /// to `parallel_workers` pages ahead while their estimated size stays within
    /// 32 MiB, or an eighth of `DbOptions.memory_limit` if that is less. A page above that is
    /// decoded alone, and one above the memory limit is an error. An error from `visit` or from a
    /// page read ends the scan, and no page past the current read-ahead is read.
    pub fn scan_batches(
        &self,
        table: &str,
        mut visit: impl FnMut(&[Row]) -> Result<()>,
    ) -> Result<()> {
        let idx = self
            .find_table_idx(table)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;
        let entry = &self.catalog.tables[idx];
        let schema = &entry.schema;
        let path = &self.path;
        let pages: Vec<&PageMeta> = entry
            .pages
            .iter()
            .map(|m| &**m)
            .filter(|m| m.live_rows() > 0)
            .collect();

        let read_ahead = self.memory.share(READ_AHEAD_BYTES);
        let mut held = self.memory.hold();

        let mut rest = &pages[..];
        while !rest.is_empty() {
            let mut bytes = 0;
            let fits = rest
                .iter()
                .take(self.pool.worker_count())
                .take_while(|m| {
                    bytes += decoded_bytes(m, schema, None);
                    bytes <= read_ahead
                })
                .count();
            let (window, tail) = rest.split_at(fits.max(1));
            rest = tail;
            held.set(&format!("Reading a page of '{}'", schema.name), || {
                window.iter().map(|m| decoded_bytes(m, schema, None)).sum()
            })?;
            let decoded = self.pool.execute_indexed(window, |_, meta| -> Result<Vec<Row>> {
                let mut rows = read_pax_page_from_file(&mut File::open(path)?, schema, meta, None)?;
                let mut slot = 0;
                rows.retain(|_| {
                    slot += 1;
                    !meta.is_deleted(slot - 1)
                });
                Ok(rows)
            });
            for rows in decoded {
                visit(&rows?)?;
            }
        }
        if let Some(hot) = self.hot_buffers.get(&schema.name.to_ascii_lowercase()) {
            for rows in hot.chunks() {
                visit(rows)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DbOptions;

    #[test]
    fn column_bytes_covers_the_columns_of_a_batch() {
        let path = std::env::temp_dir().join(format!("squishdb_column_bytes_{}.sqdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let opts = DbOptions { page_rows: 1000, ..DbOptions::default() };
        let mut db = Database::open_with_options(&path, opts).unwrap();
        db.execute("CREATE TABLE t (i INTEGER, r REAL, d TEXT, u TEXT, b BLOB)").unwrap();
        let row = |i: i64| {
            let (text, blob) = (Value::Text(format!("text number {i}")), Value::Blob(format!("blob {i:15}").into_bytes()));
            let real = if i % 3 == 0 { Value::Null } else { Value::Real(i as f64) };
            vec![Value::Integer(i), real, Value::Text((i % 4).to_string()), text, blob]
        };
        db.bulk_insert("t", (0..1000).map(row).collect()).unwrap();
        let entry = db.catalog.tables[0].clone();
        let page = &entry.pages[0];
        for col in 0..5 {
            let needed: Vec<bool> = (0..5).map(|c| c == col).collect();
            let batch = db.storage.read_pax_batch(&entry.schema, page, &needed, false).unwrap();
            let used = batch.columns[col].as_ref().unwrap().mem_bytes() + 1000 * std::mem::size_of::<usize>();
            let estimate = column_bytes(page, &entry.schema, &needed, 0);
            assert!(estimate >= used, "column {col}: {estimate} for {used}");
            // Without text the estimate is close, so that a window has as many pages as it can.
            assert!(col > 1 || estimate < used * 3 / 2, "column {col}: {estimate} for {used}");
        }
        let one = |computed| column_bytes(page, &entry.schema, &[true, false, false, false, false], computed);
        assert_eq!(one(2) - one(0), 2 * 1000 * std::mem::size_of::<Value>());
        drop(db);
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn batches_follow_pages_and_an_error_ends_the_scan() {
        let path = std::env::temp_dir().join(format!("squishdb_scan_{}.sqdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let opts = DbOptions {
            page_rows: 4,
            parallel_workers: 3,
            ..DbOptions::default()
        };
        let mut db = Database::open_with_options(&path, opts).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY);").unwrap();
        db.scan_batches("t", |_| panic!("empty table")).unwrap();
        db.bulk_insert("t", (0..18).map(|i| vec![Value::Integer(i)]).collect())
            .unwrap();
        // Page 1 (ids 4 to 7) loses every row, page 2 loses id 9. Ids 16 to 19 are hot rows.
        db.execute("DELETE FROM t WHERE id BETWEEN 4 AND 7 OR id = 9; INSERT INTO t VALUES (18), (19);")
            .unwrap();

        let mut batches = Vec::new();
        db.scan_batches("T", |rows| {
            batches.push(rows.iter().map(|r| r.rowid).collect::<Vec<_>>());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            batches,
            [vec![0, 1, 2, 3], vec![8, 10, 11], vec![12, 13, 14, 15], vec![16, 17, 18, 19]]
        );

        let mut calls = 0;
        let res = db.scan_batches("t", |_| {
            calls += 1;
            if calls == 2 { Err(Error::Sql("stop".into())) } else { Ok(()) }
        });
        assert!(matches!(res, Err(Error::Sql(_))));
        assert_eq!(calls, 2);
        assert!(db.scan_batches("missing", |_| Ok(())).is_err());

        // More hot rows than one chunk holds.
        db.execute("CREATE TABLE h (id INTEGER PRIMARY KEY);").unwrap();
        db.hot_buffers.insert(
            "h".into(),
            (0..150)
                .map(|i| Row { rowid: i, values: vec![Value::Integer(i)] })
                .collect::<Vec<_>>()
                .into(),
        );
        let mut hot = Vec::new();
        let mut calls = 0;
        db.scan_batches("h", |rows| {
            calls += 1;
            hot.extend(rows.iter().map(|r| r.rowid));
            Ok(())
        })
        .unwrap();
        assert!(calls > 1);
        assert_eq!(hot, (0..150).collect::<Vec<_>>());

        drop(db);
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }
}
