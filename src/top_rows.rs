//! `ORDER BY ... LIMIT` over one table without grouping.
//!
//! Each worker reads the columns of the filter and the sort keys, and keeps the keys of its first
//! rows only. The other columns are read for the rows of the result. Ties keep scan order, as the
//! stable sort of the row path in `sql.rs` does.

use std::cmp::Ordering;

use crate::aggregate::{canonical, may_fail, Plan};
use crate::memory::{values_bytes, Held, ALLOC_BYTES};
use crate::scan::{decoded_bytes, pages_to_scan};
use crate::sql::{
    alias_matches, check_column_numbers, collect_expr_columns, default_expr_label, eval_expr_ctx,
    item_name, named_column, numbered_column, substitute_select_aliases, EvalSchema, Expr,
    SelectItem, SelectStmt,
};
use crate::shared::Shared;
use crate::storage::{PageMeta, PageReader};
use crate::types::{Error, Result, TableSchema, Value};
use crate::vector::{ColumnBatch, ColumnVector};
use crate::{Database, ScanMetrics};

/// A row that may be in the result. `page` counts the scanned pages, and the buffered rows come
/// after them as one more page.
struct Candidate {
    keys: Vec<Value>,
    page: usize,
    slot: usize,
}

struct Top<'a> {
    /// Column and direction of each sort key.
    order: &'a [(usize, bool)],
    limit: usize,
    rows: Vec<Candidate>,
    /// Keys of the last row that was in the result when `rows` was last cut. Later rows need
    /// smaller ones.
    bound: Option<Vec<Value>>,
    bytes: usize,
}

fn directed(ord: Ordering, asc: bool) -> Ordering {
    if asc {
        ord
    } else {
        ord.reverse()
    }
}

impl<'a> Top<'a> {
    fn new(order: &'a [(usize, bool)], limit: usize) -> Self {
        Top { order, limit, rows: Vec::new(), bound: None, bytes: 0 }
    }

    fn cmp(&self, a: &Candidate, b: &Candidate) -> Ordering {
        let keys = self.order.iter().zip(a.keys.iter().zip(&b.keys));
        keys.map(|(&(_, asc), (a, b))| directed(a.sql_cmp(b), asc))
            .find(|ord| ord.is_ne())
            .unwrap_or_else(|| (a.page, a.slot).cmp(&(b.page, b.slot)))
    }

    /// Adds rows that come after all earlier ones in scan order. `first` is the slot of the first
    /// row of the batch.
    fn push(&mut self, batch: &ColumnBatch, sel: &[usize], page: usize, first: usize) {
        let columns: Vec<Option<&ColumnVector>> =
            self.order.iter().map(|&(slot, _)| batch.columns[slot].as_ref()).collect();
        let before = self.before_bound(columns[0], sel);
        for &slot in before.as_deref().unwrap_or(sel) {
            if let Some(bound) = &self.bound {
                let smaller = columns.iter().zip(bound).zip(self.order).find_map(|((column, bound), &(_, asc))| {
                    let ord = match column {
                        Some(column) if column.is_valid(slot) => column.cmp_value_at(slot, bound),
                        _ => Value::Null.sql_cmp(bound),
                    };
                    ord.is_ne().then(|| directed(ord, asc).is_lt())
                });
                if smaller != Some(true) {
                    continue;
                }
            }
            let keys: Vec<Value> =
                columns.iter().map(|c| c.map_or(Value::Null, |c| c.get_value(slot))).collect();
            self.bytes += Self::candidate_bytes(&keys);
            self.rows.push(Candidate { keys, page, slot: first + slot });
            if self.rows.len() >= self.limit.saturating_mul(2).max(64) {
                self.cut();
            }
        }
    }

    /// The rows of `sel` that may come before the bound by their first key. `None` if a pass over the
    /// column does not pay off. A text of a dictionary is compared once.
    fn before_bound(&self, column: Option<&ColumnVector>, sel: &[usize]) -> Option<Vec<usize>> {
        let (column, bound) = (column?, self.bound.as_ref()?.first()?);
        let asc = self.order[0].1;
        // The other keys decide between equal first keys. Without them the earlier row wins.
        let ties = self.order.len() > 1;
        let fits = |ord: Ordering| directed(ord, asc).is_lt() || ties && ord.is_eq();
        let fits_at = |row: usize| {
            fits(if column.is_valid(row) { column.cmp_value_at(row, bound) } else { Value::Null.sql_cmp(bound) })
        };
        // Pages full of ties keep all their rows.
        if fits_at(*sel.first()?) && fits_at(*sel.last()?) {
            return None;
        }
        // NULL is the smallest value, and here the bound is another one.
        let rows = |valid: &Option<Vec<bool>>, fits: &dyn Fn(usize) -> bool| match valid {
            None => sel.iter().copied().filter(|&row| fits(row)).collect(),
            Some(valid) => sel.iter().copied().filter(|&row| if valid[row] { fits(row) } else { asc }).collect(),
        };
        match (column, bound) {
            (ColumnVector::Int64 { data, valid }, &Value::Integer(bound)) => Some(match (asc, ties) {
                (true, true) => rows(valid, &|row| data[row] <= bound),
                (true, false) => rows(valid, &|row| data[row] < bound),
                (false, true) => rows(valid, &|row| data[row] >= bound),
                (false, false) => rows(valid, &|row| data[row] > bound),
            }),
            (ColumnVector::DictText { dict, codes, valid }, Value::Text(bound)) if dict.len() <= sel.len() => {
                let near: Vec<bool> = (0..dict.len())
                    .map(|code| dict.get(code).map_or(true, |text| fits(text.cmp(bound.as_str()))))
                    .collect();
                Some(rows(valid, &|row| near.get(codes[row] as usize).copied().unwrap_or(true)))
            }
            _ => None,
        }
    }

    fn candidate_bytes(keys: &[Value]) -> usize {
        std::mem::size_of::<Candidate>() + values_bytes(keys) + ALLOC_BYTES
    }

    /// Drops the rows after the limit.
    fn cut(&mut self) {
        if self.rows.len() <= self.limit {
            return;
        }
        let mut rows = std::mem::take(&mut self.rows);
        rows.select_nth_unstable_by(self.limit - 1, |a, b| self.cmp(a, b));
        rows.truncate(self.limit);
        self.bound = Some(rows[self.limit - 1].keys.clone());
        self.bytes = rows.iter().map(|row| Self::candidate_bytes(&row.keys)).sum();
        self.rows = rows;
    }

    /// Whether every row of a page comes after the bound, by the zone map of the first key.
    fn skips(&self, page: &PageMeta) -> bool {
        let (&(slot, asc), Some(bound)) = (&self.order[0], &self.bound) else {
            return false;
        };
        // A computed key has no zone map.
        let Some(zone) = page.zone_maps.get(slot) else {
            return false;
        };
        // NULL is the smallest value, and a page that holds NaN has no bounds.
        match (asc, &zone.min_val, &zone.max_val) {
            (true, Some(min), _) => zone.null_count == 0 && min.sql_cmp(&bound[0]).is_gt(),
            (false, _, Some(max)) => max.sql_cmp(&bound[0]).is_lt(),
            _ => false,
        }
    }
}

type Selected = (Vec<String>, Vec<Vec<Value>>, String);

/// Runs a query with ORDER BY and LIMIT, or returns `None` if the row path has to.
pub(crate) fn try_top_rows(
    db: &mut Database,
    sel: &SelectStmt,
    schema: &TableSchema,
    alias: &str,
) -> Result<Option<Selected>> {
    match run(db, sel, schema, alias) {
        // The row path decides which statements fail, and with which message.
        Err(Error::Sql(_)) => Ok(None),
        other => other,
    }
}

fn run(
    db: &mut Database,
    sel: &SelectStmt,
    schema: &TableSchema,
    alias: &str,
) -> Result<Option<Selected>> {
    let start = sel.offset.unwrap_or(0);
    let end = match sel.limit {
        Some(limit) if limit > 0 => start.saturating_add(limit),
        _ => return Ok(None),
    };
    if sel.order_by.is_empty() || !sel.joins.is_empty() || sel.distinct {
        return Ok(None);
    }
    let mut plan = Plan::new(db, schema);
    if !plan.set_filter(db, sel, alias)? {
        return Ok(None);
    }

    // The row path computes every item for every row, so an item that may fail stays there.
    let safe = |expr: &Expr| canonical(expr, schema, alias).filter(|e| !may_fail(e, schema));
    let (mut labels, mut item_names) = (Vec::new(), Vec::new());
    let mut items = Vec::new();
    for item in &sel.items {
        match item {
            SelectItem::Wildcard(table) => {
                if !alias_matches(table, alias) {
                    return Ok(None);
                }
                for column in &schema.columns {
                    labels.push(column.name.clone());
                    item_names.push(Some((column.name.as_str(), true)));
                    items.push(Expr::Column { table: None, name: column.name.clone() });
                }
            }
            SelectItem::Expr { expr, alias: label } => {
                let Some(safe) = safe(expr) else {
                    return Ok(None);
                };
                item_names.push(item_name(expr, label));
                labels.push(label.clone().unwrap_or_else(|| default_expr_label(expr)));
                items.push(safe);
            }
        }
    }
    let mut read = vec![false; schema.columns.len()];
    for item in &items {
        collect_expr_columns(item, schema, &mut read)?;
    }

    check_column_numbers("ORDER BY", sel.order_by.iter().map(|(e, _)| e), items.len())?;
    let names = EvalSchema::from_single(alias, schema);
    let mut order = Vec::with_capacity(sel.order_by.len());
    for (expr, asc) in &sel.order_by {
        let item = numbered_column(expr).or_else(|| named_column(expr, item_names.iter().copied()));
        let key = match item {
            Some(item) => Some(items[item].clone()),
            None => safe(&substitute_select_aliases(expr, &sel.items, &names, false)?),
        };
        let Some((slot, _)) = key.and_then(|key| plan.slot(&key)) else {
            return Ok(None);
        };
        order.push((slot, *asc));
    }

    let (rows, metrics) = db.top_rows(&plan, sel.where_clause.as_ref(), &order, end, start, &read)?;
    let row_schema = EvalSchema::from_single(schema.name.as_str(), schema).with_now(db.stmt_now());
    let mut held = db.memory().hold();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let values = items.iter().map(|item| eval_expr_ctx(item, &row_schema, Some(&row), None, None));
        let values = values.collect::<Result<Vec<Value>>>()?;
        held.add("The query result", || values_bytes(&values) + ALLOC_BYTES)?;
        out.push(values);
    }
    let parallel = match metrics.parallel_workers {
        0 | 1 => String::new(),
        n => format!(" | PARALLEL (workers={})", n),
    };
    let text = format!(
        "COLUMNAR SCAN + TOP {} '{}'{} | total_pages={} | pruned: zonemap={} bloom={} | scanned={} -> {} rows",
        end,
        schema.name,
        parallel,
        metrics.total_pages,
        metrics.pruned_by_zonemap,
        metrics.pruned_by_bloom,
        metrics.pages_scanned,
        out.len()
    );
    Ok(Some((labels, out, text)))
}

impl Database {
    /// Rows `start..end` in the given order, with the columns of `read`. The others are NULL.
    fn top_rows(
        &self,
        plan: &Plan,
        where_clause: Option<&Expr>,
        order: &[(usize, bool)],
        end: usize,
        start: usize,
        read: &[bool],
    ) -> Result<(Vec<Vec<Value>>, ScanMetrics)> {
        let schema = plan.schema;
        let idx = self
            .find_table_idx(&schema.name)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", schema.name)))?;
        let (pages, mut metrics) = pages_to_scan(&self.catalog.tables[idx].pages, schema, where_clause);
        metrics.pages_scanned = 0;

        let what = format!("ORDER BY on '{}'", schema.name);
        let memory = &self.memory;
        let page_bytes = |page: &PageMeta| decoded_bytes(page, schema, Some(&plan.needed));
        let largest = || pages.iter().map(|p| page_bytes(p)).max().unwrap_or(0);
        let rows: usize = pages.iter().map(|p| p.row_count as usize).sum();
        let workers = if pages.len() >= 4 || (pages.len() >= 2 && rows >= 16_384) {
            memory.workers(self.pool.worker_count().min(pages.len()), largest)
        } else {
            1
        };
        metrics.parallel_workers = workers;

        // A page whose filter fails must be read, because the statement then fails.
        let may_skip = plan.filter.as_ref().map_or(true, |f| !may_fail(f, schema));
        let numbered: Vec<(usize, &Shared<PageMeta>)> = pages.iter().copied().enumerate().collect();
        let shards: Vec<&[(usize, &Shared<PageMeta>)]> =
            numbered.chunks(numbered.len().div_ceil(workers).max(1)).collect();
        let parts = self.pool.execute_indexed(&shards, |_, shard| -> Result<(Top, usize, Held)> {
            let mut top = Top::new(order, end);
            let (mut page_held, mut held) = (memory.hold(), memory.hold());
            let mut reader = PageReader::new(&self.path, &self.cache);
            let mut scanned = 0;
            for &(number, page) in *shard {
                if may_skip && top.skips(page) {
                    continue;
                }
                scanned += 1;
                page_held.set(&what, || page_bytes(page))?;
                let mut batch = reader.batch(schema, page, &plan.needed, false)?;
                let sel = plan.prepare(&mut batch, &page.deleted_slots)?;
                if !sel.is_empty() {
                    top.push(&batch, &sel, number, 0);
                }
                plan.give(batch, sel);
                held.set(&what, || top.bytes)?;
            }
            Ok((top, scanned, held))
        });
        let mut top = Top::new(order, end);
        let mut top_held = memory.hold();
        for part in parts {
            let (part, scanned, held) = part?;
            top.bytes += part.bytes;
            top.rows.extend(part.rows);
            top_held.absorb(held);
            metrics.pages_scanned += scanned;
        }
        metrics.pruned_by_zonemap += pages.len() - metrics.pages_scanned;
        top.cut();

        let hot = self.hot_buffers.get(&schema.name.to_ascii_lowercase());
        let mut first = 0;
        for rows in hot.iter().flat_map(|hot| hot.chunks()) {
            let columns = schema.columns.iter().enumerate().map(|(c, col)| {
                let values = || rows.iter().map(|r| r.values[c].clone()).collect();
                plan.needed[c].then(|| ColumnVector::from_values(col.col_type, values()))
            });
            let mut batch = ColumnBatch {
                row_count: rows.len(),
                rowids: Vec::new(),
                columns: columns.collect(),
            };
            let sel = plan.prepare(&mut batch, &[])?;
            if !sel.is_empty() {
                top.push(&batch, &sel, pages.len(), first);
            }
            first += rows.len();
        }
        top_held.set(&what, || top.bytes)?;
        top.cut();
        let mut found = std::mem::take(&mut top.rows);
        found.sort_unstable_by(|a, b| top.cmp(a, b));
        found.drain(..start.min(found.len()));

        // Read the other columns, one page at a time.
        let mut by_place: Vec<usize> = (0..found.len()).collect();
        by_place.sort_unstable_by_key(|&i| (found[i].page, found[i].slot));
        let groups: Vec<&[usize]> =
            by_place.chunk_by(|&a, &b| found[a].page == found[b].page).collect();
        let bytes = |group: &[usize]| {
            pages.get(found[group[0]].page).map_or(0, |page| decoded_bytes(page, schema, Some(read)))
        };
        let batch_len = memory.workers(self.pool.worker_count(), || {
            groups.iter().map(|group| bytes(group)).max().unwrap_or(0)
        });
        let mut rows: Vec<Vec<Value>> = vec![Vec::new(); found.len()];
        let mut rows_held = memory.hold();
        for groups in groups.chunks(batch_len.max(1)) {
            let mut pages_held = memory.hold();
            pages_held.set(&what, || groups.iter().map(|group| bytes(group)).sum())?;
            let read_group = |_: usize, group: &&[usize]| -> Result<Vec<Vec<Value>>> {
                let Some(page) = pages.get(found[group[0]].page) else {
                    return Ok(Vec::new());
                };
                let mut reader = PageReader::new(&self.path, &self.cache);
                let batch = reader.batch(schema, page, read, false)?;
                let value = |c: &Option<ColumnVector>, slot| c.as_ref().map_or(Value::Null, |c| c.get_value(slot));
                let row = |&i: &usize| batch.columns.iter().map(|c| value(c, found[i].slot)).collect();
                Ok(group.iter().map(row).collect())
            };
            for (group, values) in groups.iter().zip(self.pool.execute_indexed(groups, read_group)) {
                for (&i, row) in group.iter().zip(values?) {
                    rows_held.add(&what, || values_bytes(&row) + ALLOC_BYTES)?;
                    rows[i] = row;
                }
            }
        }
        // The last group may be the buffered rows.
        if let (Some(hot), Some(group)) = (hot, groups.last()) {
            let mut wanted = group.iter().filter(|&&i| found[i].page == pages.len()).peekable();
            for (slot, row) in hot.iter().enumerate() {
                if let Some(&i) = wanted.next_if(|&&i| found[i].slot == slot) {
                    rows[i] = row.values.clone();
                }
            }
        }
        Ok((rows, metrics))
    }
}
