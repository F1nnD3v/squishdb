//! Single-table aggregates over decoded columns, for the shapes that `vector.rs` does not take:
//! `COUNT(DISTINCT x)`, `SUM(a * b)`, `WHERE x <> 0`, `GROUP BY` an expression, and so on.
//!
//! Only the groups stay in memory. Groups keep the order of their first row, and sums that round
//! add their rows in scan order, so results equal those of the row path in `sql.rs` bit for bit.
//! `Plan::new` returns `None` for a query where that is not certain, and the row path runs it.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::buffers::{Buffers, Reuse};
use crate::index::splitmix64;
use crate::memory::{values_bytes, Held, ALLOC_BYTES};
use crate::parallel::ParallelPool;
use crate::scan::{column_bytes, pages_to_scan, READ_AHEAD_BYTES};
use crate::shared::Shared;
use crate::sql::{
    alias_matches, cmp_matches, collect_expr_columns, default_expr_label, eval_expr_ctx,
    extract_column_predicates, item_names, items_over_groups, named_column, numbered_column,
    sql_like, substitute_select_aliases, value_to_bool, AggFunc, BinOp, EvalSchema, Expr,
    SelectItem, SelectStmt,
};
use crate::storage::{PageMeta, PageReader};
use crate::types::{ColumnType, Error, Result, TableSchema, Value};
use crate::vector::{
    flagged_rows, integer_overflow, keep_flags, ColumnBatch, ColumnVector, StrGroupMap, TextBuffer, VecAggCol,
    VecAggKind,
};
use crate::{Database, ScanMetrics};

/// Integers up to this size convert to `f64` and add up without rounding.
const EXACT_F64: u128 = 1 << 53;

/// Pages that are decoded before their rows are added up, for each worker.
const PAGES_PER_WORKER: usize = 4;

/// Whether some additions of a scan round.
enum Rounding {
    Some,
    /// None of them, if these REAL columns have whole numbers only.
    NoneIfWhole(Vec<usize>),
}

/// Whether a sum of such numbers is exact in every order up to `EXACT_F64`. -0.0 is not one of them,
/// because its sum can be 0.0 or -0.0.
fn is_whole(v: f64) -> bool {
    ((v as i64) as f64).to_bits() == v.to_bits()
}

/// Whether the rows `sel` have whole numbers only in the REAL columns `slots`.
fn are_whole(batch: &ColumnBatch, sel: &[usize], slots: &[usize]) -> bool {
    slots.iter().all(|&slot| match &batch.columns[slot] {
        Some(ColumnVector::Float64 { data, valid: None }) => sel.iter().all(|&row| is_whole(data[row])),
        Some(ColumnVector::Float64 { data, valid: Some(valid) }) => sel.iter().all(|&row| !valid[row] || is_whole(data[row])),
        _ => false,
    })
}

/// Keys or groups from which merging or ordering them on all workers beats one thread.
const MERGE_TOGETHER: usize = if cfg!(debug_assertions) { 64 } else { 16_384 };

/// A worker starts another part at this number of groups if they have few rows each. The maps of a
/// part then stay in the cache of a core.
const PART_GROUPS: usize = if cfg!(debug_assertions) { 48 } else { 16_384 };

/// Groups are not spread evenly over the shares, so each worker takes several.
const SHARES_PER_WORKER: usize = 4;

/// Besides the maps, `ValueMap::merge_all` holds up to four copies of each pair and ten numbers for it.
const MERGE_ENTRY_BYTES: usize = 4 * std::mem::size_of::<Pair>() + 10 * std::mem::size_of::<u32>();

// ============================================================================
// Plan
// ============================================================================

enum AggPlan {
    Plain(VecAggKind),
    /// `COUNT(DISTINCT column)`.
    Distinct(usize),
}

impl AggPlan {
    fn reads(&self, slot: usize) -> bool {
        match *self {
            AggPlan::Distinct(col) => col == slot,
            AggPlan::Plain(kind) => match kind {
                VecAggKind::CountStar => false,
                VecAggKind::Count(col)
                | VecAggKind::Sum(col)
                | VecAggKind::Avg(col)
                | VecAggKind::Min(col)
                | VecAggKind::Max(col) => col == slot,
                VecAggKind::First { val_col, ts_col } | VecAggKind::Last { val_col, ts_col } => {
                    val_col == slot || ts_col == slot
                }
            },
        }
    }
}

/// Columns are numbered as in the table. Computed columns follow them.
pub(crate) struct Plan<'a> {
    pub(crate) schema: &'a TableSchema,
    now: Option<std::time::SystemTime>,
    pub(crate) filter: Option<Expr>,
    computed: Vec<(Expr, ColumnType)>,
    keys: Vec<usize>,
    /// Keys `k<n> + number` over another key, which split no group.
    shifted: Vec<Expr>,
    aggs: Vec<AggPlan>,
    /// Debug text of the expressions behind `keys` and `aggs`, to find equal ones.
    key_names: Vec<String>,
    agg_names: Vec<String>,
    pub(crate) needed: Vec<bool>,
    pub(crate) buffers: Arc<Buffers>,
    /// Tables and names of the columns in the query, if `schema` is that of joined tables.
    joined: Option<&'a EvalSchema>,
}

/// Rebuilds `expr` with `f` applied to each child. `None` for aggregates, windows and subqueries.
fn map_children(expr: &Expr, f: &mut dyn FnMut(&Expr) -> Option<Expr>) -> Option<Expr> {
    let mut boxed = |e: &Expr| f(e).map(Box::new);
    Some(match expr {
        Expr::Literal(_) | Expr::Column { .. } => expr.clone(),
        Expr::UnaryNot(e) => Expr::UnaryNot(boxed(e)?),
        Expr::UnaryNeg(e) => Expr::UnaryNeg(boxed(e)?),
        Expr::Binary { left, op, right } => Expr::Binary {
            left: boxed(left)?,
            op: *op,
            right: boxed(right)?,
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: boxed(expr)?,
            negated: *negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: boxed(expr)?,
            low: boxed(low)?,
            high: boxed(high)?,
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: boxed(expr)?,
            list: list.iter().map(f).collect::<Option<_>>()?,
            negated: *negated,
        },
        Expr::Case { whens, else_expr } => Expr::Case {
            whens: whens
                .iter()
                .map(|(c, v)| Some((f(c)?, f(v)?)))
                .collect::<Option<_>>()?,
            else_expr: match else_expr {
                Some(e) => Some(Box::new(f(e)?)),
                None => None,
            },
        },
        Expr::Cast { expr, target_type } => Expr::Cast {
            expr: boxed(expr)?,
            target_type: *target_type,
        },
        Expr::Function { func, args } => Expr::Function {
            func: *func,
            args: args.iter().map(f).collect::<Option<_>>()?,
        },
        Expr::Aggregate(_) | Expr::Window { .. } | Expr::InSubquery { .. } => return None,
    })
}

fn column(name: String) -> Expr {
    Expr::Column { table: None, name }
}

/// Rewrites every column to its name in the schema, without the table alias. `None` if the
/// expression has a part that a row of this table cannot answer alone.
pub(crate) fn canonical(expr: &Expr, schema: &TableSchema, alias: &str) -> Option<Expr> {
    rename_columns(expr, schema, &|table, name| schema.col_index(name).filter(|_| alias_matches(table, alias)))
}

/// `canonical` with `find` for the number of a column.
fn rename_columns(
    expr: &Expr,
    schema: &TableSchema,
    find: &dyn Fn(&Option<String>, &str) -> Option<usize>,
) -> Option<Expr> {
    if let Expr::Column { table, name } = expr {
        return Some(column(schema.columns[find(table, name)?].name.clone()));
    }
    map_children(expr, &mut |e| rename_columns(e, schema, find))
}

/// The only type that a canonical expression returns besides NULL, or `None` if it varies.
fn static_type(expr: &Expr, schema: &TableSchema) -> Option<ColumnType> {
    let numeric = |e: &Expr| {
        static_type(e, schema).filter(|t| matches!(t, ColumnType::Integer | ColumnType::Real))
    };
    match expr {
        Expr::Literal(Value::Integer(_)) => Some(ColumnType::Integer),
        Expr::Literal(Value::Real(_)) => Some(ColumnType::Real),
        Expr::Literal(Value::Text(_)) => Some(ColumnType::Text),
        Expr::Column { name, .. } => Some(schema.columns[schema.col_index(name)?].col_type),
        Expr::UnaryNeg(e) => numeric(e),
        Expr::Binary {
            left,
            op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div,
            right,
        } => match (numeric(left)?, numeric(right)?) {
            (ColumnType::Integer, ColumnType::Integer) => Some(ColumnType::Integer),
            _ => Some(ColumnType::Real),
        },
        Expr::Binary { .. }
        | Expr::UnaryNot(_)
        | Expr::IsNull { .. }
        | Expr::Between { .. }
        | Expr::InList { .. }
        | Expr::Function { .. } => Some(ColumnType::Integer),
        Expr::Case { whens, else_expr } => {
            let mut types = whens
                .iter()
                .map(|(_, v)| v)
                .chain(else_expr.as_deref())
                .filter(|v| !matches!(v, Expr::Literal(Value::Null)))
                .map(|v| static_type(v, schema));
            let first = types.next()??;
            types.all(|t| t == Some(first)).then_some(first)
        }
        Expr::Cast { target_type, .. } => Some(*target_type),
        _ => None,
    }
}

/// Whether evaluating an expression over the columns of one table can end in an error.
pub(crate) fn may_fail(expr: &Expr, schema: &TableSchema) -> bool {
    match expr {
        Expr::Function { .. } => return true,
        Expr::UnaryNeg(_)
        | Expr::Binary {
            op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div,
            ..
        } if static_type(expr, schema) != Some(ColumnType::Real) => return true,
        _ => {}
    }
    let mut found = false;
    map_children(expr, &mut |e| {
        found |= may_fail(e, schema);
        Some(Expr::Literal(Value::Null))
    });
    found
}

impl<'a> Plan<'a> {
    pub(crate) fn new(db: &Database, schema: &'a TableSchema) -> Self {
        Plan {
            schema,
            now: db.stmt_now(),
            filter: None,
            computed: Vec::new(),
            keys: Vec::new(),
            shifted: Vec::new(),
            aggs: Vec::new(),
            key_names: Vec::new(),
            agg_names: Vec::new(),
            needed: vec![false; schema.columns.len()],
            buffers: Arc::clone(&db.cache.buffers),
            joined: None,
        }
    }

    /// Over the rows of an inner join. `schema` has a name of its own for each column of `names`.
    /// `None` if `filter` has a part that the joined row cannot answer.
    pub(crate) fn for_join(
        db: &Database,
        schema: &'a TableSchema,
        names: &'a EvalSchema,
        filter: Option<&Expr>,
    ) -> Result<Option<Self>> {
        let mut plan = Plan { joined: Some(names), ..Plan::new(db, schema) };
        if let Some(filter) = filter {
            let Some(filter) = plan.canonical(filter, "") else { return Ok(None) };
            collect_expr_columns(&filter, schema, &mut plan.needed)?;
            plan.filter = Some(filter);
        }
        Ok(Some(plan))
    }

    fn canonical(&self, expr: &Expr, alias: &str) -> Option<Expr> {
        match self.joined {
            Some(names) => rename_columns(expr, self.schema, &|table, name| names.resolve(table.as_deref(), name).ok()),
            None => canonical(expr, self.schema, alias),
        }
    }

    /// Only a filter over the columns of one table. `None` if the row path has to test it.
    pub(crate) fn for_filter(db: &Database, schema: &'a TableSchema, alias: &str, expr: &Expr) -> Option<Self> {
        let filter = Some(canonical(expr, schema, alias)?);
        Some(Plan { filter, ..Plan::new(db, schema) })
    }

    /// Takes the WHERE clause. False if the row path has to run it.
    pub(crate) fn set_filter(&mut self, db: &Database, sel: &SelectStmt, alias: &str) -> Result<bool> {
        let Some(expr) = &sel.where_clause else {
            return Ok(true);
        };
        let Some(filter) = canonical(expr, self.schema, alias) else {
            return Ok(false);
        };
        // An index reads fewer pages.
        let plan = db.match_index_plan(&self.schema.name, &extract_column_predicates(expr));
        if plan.is_some() {
            return Ok(false);
        }
        collect_expr_columns(&filter, self.schema, &mut self.needed)?;
        self.filter = Some(filter);
        Ok(true)
    }

    /// Number of the column that holds `expr`, which must be canonical.
    pub(crate) fn slot(&mut self, expr: &Expr) -> Option<(usize, ColumnType)> {
        let t = static_type(expr, self.schema)?;
        collect_expr_columns(expr, self.schema, &mut self.needed).ok()?;
        if let Expr::Column { name, .. } = expr {
            return Some((self.schema.col_index(name)?, t));
        }
        let name = format!("{:?}", expr);
        let pos = self
            .computed
            .iter()
            .position(|(e, _)| format!("{:?}", e) == name);
        let pos = pos.unwrap_or_else(|| {
            self.computed.push((expr.clone(), t));
            self.computed.len() - 1
        });
        Some((self.schema.columns.len() + pos, t))
    }

    fn add_aggregate(&mut self, agg: &AggFunc, alias: &str) -> Option<usize> {
        let mut arg = |e: &Expr| self.slot(&self.canonical(e, alias)?);
        let numeric =
            |(slot, t)| matches!(t, ColumnType::Integer | ColumnType::Real).then_some(slot);
        let plan = match agg {
            AggFunc::CountStar => AggPlan::Plain(VecAggKind::CountStar),
            AggFunc::Count(e, false) => AggPlan::Plain(VecAggKind::Count(arg(e)?.0)),
            AggFunc::Count(e, true) => {
                let (slot, t) = arg(e)?;
                if t == ColumnType::Blob {
                    return None;
                }
                AggPlan::Distinct(slot)
            }
            AggFunc::Sum(e) => AggPlan::Plain(VecAggKind::Sum(numeric(arg(e)?)?)),
            AggFunc::Avg(e) => AggPlan::Plain(VecAggKind::Avg(numeric(arg(e)?)?)),
            AggFunc::Min(e) => AggPlan::Plain(VecAggKind::Min(arg(e)?.0)),
            AggFunc::Max(e) => AggPlan::Plain(VecAggKind::Max(arg(e)?.0)),
            AggFunc::First(v, t) => AggPlan::Plain(VecAggKind::First {
                val_col: arg(v)?.0,
                ts_col: arg(t)?.0,
            }),
            AggFunc::Last(v, t) => AggPlan::Plain(VecAggKind::Last {
                val_col: arg(v)?.0,
                ts_col: arg(t)?.0,
            }),
        };
        let name = match &plan {
            AggPlan::Plain(kind) => format!("{:?}", kind),
            AggPlan::Distinct(slot) => format!("distinct {}", slot),
        };
        Some(
            self.agg_names
                .iter()
                .position(|n| *n == name)
                .unwrap_or_else(|| {
                    self.aggs.push(plan);
                    self.agg_names.push(name);
                    self.aggs.len() - 1
                }),
        )
    }

    /// Replaces `SUM(column + n)` by `SUM(column) + n * COUNT(column)`, so that many sums of one
    /// column need one pass. Keeps a sum if one of its rows or the total may be out of range.
    fn share_sums(&self, db: &Database, expr: &Expr, alias: &str) -> Option<Expr> {
        let Expr::Aggregate(agg) = expr else {
            return map_children(expr, &mut |e| self.share_sums(db, e, alias));
        };
        let shared = || {
            let AggFunc::Sum(arg) = agg else { return None };
            let Expr::Binary { left, op: op @ (BinOp::Add | BinOp::Sub), right } = &**arg else {
                return None;
            };
            let (col, n) = match (&**left, &**right) {
                (col @ Expr::Column { .. }, Expr::Literal(Value::Integer(n))) => (col, *n),
                (Expr::Literal(Value::Integer(n)), col @ Expr::Column { .. }) if *op == BinOp::Add => (col, *n),
                _ => return None,
            };
            let name = self.canonical(col, alias)?;
            let Expr::Column { name, .. } = &name else { return None };
            let slot = self.schema.col_index(name)?;
            if self.schema.columns[slot].col_type != ColumnType::Integer {
                return None;
            }
            let pages = &db.catalog.tables[db.find_table_idx(&self.schema.name)?].pages;
            let hot = db.hot_buffers.get(&self.schema.name.to_ascii_lowercase()).map_or(0, |hot| hot.len());
            let rows = pages.iter().map(|p| p.row_count as u128).sum::<u128>() + hot as u128;
            let largest = self.largest_sum(db, &pages.iter().collect::<Vec<_>>(), slot)?;
            if largest + n.unsigned_abs() as u128 * rows > i64::MAX as u128 {
                return None;
            }
            let binary = |left, op, right| Expr::Binary { left: Box::new(left), op, right: Box::new(right) };
            let count = Expr::Aggregate(AggFunc::Count(Box::new(col.clone()), false));
            let sum = Expr::Aggregate(AggFunc::Sum(Box::new(col.clone())));
            Some(binary(sum, *op, binary(Expr::Literal(Value::Integer(n)), BinOp::Mul, count)))
        };
        Some(shared().unwrap_or_else(|| expr.clone()))
    }

    /// Rewrites `SUM(CASE ... THEN real ELSE 0 END)`, whose rows have two types, to sums of one type
    /// each. The integer 0 adds what `0.0` adds, and the sum is an integer if no row has a real.
    /// shortcut: other integers keep the row path, sum them on their own if a query needs it.
    fn split_zeros(&self, agg: &AggFunc, alias: &str) -> Option<Expr> {
        let (AggFunc::Sum(arg) | AggFunc::Avg(arg)) = agg else { return None };
        let Expr::Case { whens, else_expr } = &**arg else { return None };
        let is_zero = |e: &Expr| matches!(e, Expr::Literal(Value::Integer(0)));
        let values = || whens.iter().map(|(_, v)| v).chain(else_expr.as_deref());
        let is_real = |e: &Expr| self.canonical(e, alias).and_then(|e| static_type(&e, self.schema)) == Some(ColumnType::Real);
        let is_null = |e: &Expr| matches!(e, Expr::Literal(Value::Null));
        if !values().any(is_zero) || !values().any(is_real) || !values().all(|e| is_zero(e) || is_real(e) || is_null(e)) {
            return None;
        }
        let with_zeros = |zero: Value| {
            let value = |e: &Expr| if is_zero(e) { Expr::Literal(zero.clone()) } else { e.clone() };
            Box::new(Expr::Case {
                whens: whens.iter().map(|(c, v)| (c.clone(), value(v))).collect(),
                else_expr: else_expr.as_deref().map(|e| Box::new(value(e))),
            })
        };
        if let AggFunc::Avg(_) = agg {
            return Some(Expr::Aggregate(AggFunc::Avg(with_zeros(Value::Real(0.0)))));
        }
        let has_rows = |arg| Expr::Binary {
            left: Box::new(Expr::Aggregate(AggFunc::Count(arg, false))),
            op: BinOp::Gt,
            right: Box::new(Expr::Literal(Value::Integer(0))),
        };
        let sum = Expr::Aggregate(AggFunc::Sum(with_zeros(Value::Real(0.0))));
        Some(Expr::Case {
            whens: vec![
                (has_rows(with_zeros(Value::Null)), sum),
                (has_rows(with_zeros(Value::Real(0.0))), Expr::Literal(Value::Integer(0))),
            ],
            else_expr: None,
        })
    }

    /// Rewrites an expression of the SELECT list, HAVING or ORDER BY to read `k<n>` for group key
    /// n and `a<n>` for aggregate n. `None` if it reads a column that is not a group key.
    fn over_groups(&mut self, expr: &Expr, alias: &str) -> Option<Expr> {
        if let Expr::Aggregate(agg) = expr {
            if let Some(split) = self.split_zeros(agg, alias) {
                return self.over_groups(&split, alias);
            }
            return Some(column(format!("a{}", self.add_aggregate(agg, alias)?)));
        }
        if let Some(e) = self.canonical(expr, alias) {
            let name = format!("{:?}", e);
            if let Some(pos) = self.key_names.iter().position(|k| *k == name) {
                return Some(column(format!("k{}", pos)));
            }
        }
        if matches!(expr, Expr::Column { .. }) {
            return None;
        }
        map_children(expr, &mut |e| self.over_groups(e, alias))
    }

    /// Keeps the buffers of a page for the next one.
    pub(crate) fn give(&self, batch: ColumnBatch, sel: Vec<usize>) {
        self.buffers.give_columns(batch.columns);
        self.buffers.give(sel);
    }

    fn key_maps(&self) -> Vec<ValueMap> {
        self.keys.iter().map(|&slot| ValueMap::with_buffers(slot, &self.buffers)).collect()
    }

    fn agg_states(&self) -> Vec<AggState> {
        let state = |agg: &AggPlan| match *agg {
            AggPlan::Plain(kind) => AggState::Plain(kind, VecAggCol::new(kind)),
            AggPlan::Distinct(slot) => AggState::Distinct(ValueMap::with_buffers(slot, &self.buffers), Vec::new()),
        };
        self.aggs.iter().map(state).collect()
    }

    /// Whether the result of a sum depends on the order of the additions, because some of them round.
    fn rounding(&self, db: &Database, pages: &[&Shared<PageMeta>]) -> Rounding {
        let columns = self.schema.columns.len();
        let slot_type = |slot: usize| match slot.checked_sub(columns) {
            Some(pos) => self.computed[pos].1,
            None => self.schema.columns[slot].col_type,
        };
        let mut whole = Vec::new();
        for agg in &self.aggs {
            let (slot, is_sum) = match *agg {
                AggPlan::Plain(VecAggKind::Sum(slot)) => (slot, true),
                AggPlan::Plain(VecAggKind::Avg(slot)) => (slot, false),
                _ => continue,
            };
            let is_real = slot_type(slot) == ColumnType::Real;
            if is_sum && !is_real {
                continue;
            }
            if slot >= columns || self.largest_sum(db, pages, slot).is_none_or(|sum| sum > EXACT_F64) {
                return Rounding::Some;
            }
            if is_real && !whole.contains(&slot) {
                whole.push(slot);
            }
        }
        Rounding::NoneIfWhole(whole)
    }

    /// Upper bound for the sum of the absolute values of a column. `None` if a value that the zone
    /// maps or the row buffer name is no whole number.
    fn largest_sum(&self, db: &Database, pages: &[&Shared<PageMeta>], col: usize) -> Option<u128> {
        let size = |value: &Value| match *value {
            Value::Integer(v) => Some(v.unsigned_abs() as u128),
            Value::Real(v) if is_whole(v) => Some(v.abs() as u128),
            _ => None,
        };
        let mut sum = 0u128;
        for page in pages {
            let zone = page.zone_maps.get(col)?;
            sum += size(zone.min_val.as_ref()?)?.max(size(zone.max_val.as_ref()?)?) * page.row_count as u128;
        }
        if let Some(hot) = db.hot_buffers.get(&self.schema.name.to_ascii_lowercase()) {
            for row in hot.iter().filter(|row| !row.values[col].is_null()) {
                sum += size(&row.values[col])?;
            }
        }
        Some(sum)
    }
}

// ============================================================================
// Expressions over a batch
// ============================================================================

enum Operand<'a, T: Reuse> {
    Rows(Cow<'a, [T]>),
    Const(T),
}

impl<T: Reuse> Operand<'_, T> {
    fn map<U: Reuse>(self, buffers: &Buffers, f: impl Fn(T) -> U) -> Operand<'static, U> {
        match self {
            Operand::Rows(ref v) => {
                let out = buffers.collect(v.iter().map(|&x| f(x)));
                self.give(buffers);
                Operand::Rows(Cow::Owned(out))
            }
            Operand::Const(x) => Operand::Const(f(x)),
        }
    }

    fn at(&self, row: usize) -> T {
        match self {
            Operand::Rows(v) => v[row],
            Operand::Const(x) => *x,
        }
    }

    fn give(self, buffers: &Buffers) {
        if let Operand::Rows(Cow::Owned(v)) = self {
            buffers.give(v);
        }
    }

    /// Gives both operands back.
    fn combine<U: Reuse>(self, other: Self, n: usize, buffers: &Buffers, mut f: impl FnMut(T, T) -> U) -> Vec<U> {
        let out = match (&self, &other) {
            (Operand::Rows(a), Operand::Rows(b)) => buffers.collect(a.iter().zip(b.iter()).map(|(&x, &y)| f(x, y))),
            (Operand::Rows(a), &Operand::Const(y)) => buffers.collect(a.iter().map(|&x| f(x, y))),
            (&Operand::Const(x), Operand::Rows(b)) => buffers.collect(b.iter().map(|&y| f(x, y))),
            (&Operand::Const(x), &Operand::Const(y)) => vec![f(x, y); n],
        };
        self.give(buffers);
        other.give(buffers);
        out
    }

    fn zip<U: Copy>(&self, other: &Self, n: usize, mut f: impl FnMut(T, T) -> U) -> Vec<U> {
        match (self, other) {
            (Operand::Rows(a), Operand::Rows(b)) => {
                a.iter().zip(b.iter()).map(|(&x, &y)| f(x, y)).collect()
            }
            (Operand::Rows(a), &Operand::Const(y)) => a.iter().map(|&x| f(x, y)).collect(),
            (&Operand::Const(x), Operand::Rows(b)) => b.iter().map(|&y| f(x, y)).collect(),
            (&Operand::Const(x), &Operand::Const(y)) => vec![f(x, y); n],
        }
    }
}

enum Numbers<'a> {
    Int(Operand<'a, i64>),
    Real(Operand<'a, f64>),
}

impl Numbers<'_> {
    fn value(&self, row: usize) -> Value {
        match self {
            Numbers::Int(v) => Value::Integer(v.at(row)),
            Numbers::Real(v) => Value::Real(v.at(row)),
        }
    }
}

/// One flag per row, or `None` if every row has a value.
type Valid<'a> = Option<Cow<'a, [bool]>>;

fn both<'a>(a: Valid<'a>, b: Valid<'a>) -> Valid<'a> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.iter().zip(b.iter()).map(|(&x, &y)| x && y).collect()),
        (a, b) => a.or(b),
    }
}

/// `column <op> literal`, with the operator as seen from the column.
fn column_and_literal(expr: &Expr) -> Option<(&str, BinOp, &Value)> {
    let Expr::Binary { left, op, right } = expr else {
        return None;
    };
    match (left.as_ref(), right.as_ref()) {
        (Expr::Column { name, .. }, Expr::Literal(v)) => Some((name, *op, v)),
        (Expr::Literal(v), Expr::Column { name, .. }) => {
            let flipped = match op {
                BinOp::Eq | BinOp::Ne => *op,
                BinOp::Lt => BinOp::Gt,
                BinOp::Le => BinOp::Ge,
                BinOp::Gt => BinOp::Lt,
                BinOp::Ge => BinOp::Le,
                _ => return None,
            };
            Some((name, flipped, v))
        }
        _ => None,
    }
}

fn is_comparison(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
    )
}

/// A test on the values of one TEXT column that rejects NULL.
fn text_test(expr: &Expr) -> Option<(&str, Box<dyn Fn(&str) -> bool + '_>)> {
    if let Expr::UnaryNot(inner) = expr {
        let (name, BinOp::Like, Value::Text(pattern)) = column_and_literal(inner)? else {
            return None;
        };
        return Some((name, Box::new(move |s| !sql_like(s, pattern))));
    }
    if let Expr::InList { expr, list, negated } = expr {
        let Expr::Column { name, .. } = expr.as_ref() else { return None };
        let text = |e: &Expr| matches!(e, Expr::Literal(Value::Text(_)));
        // `x NOT IN ()` is true for NULL.
        if list.is_empty() || !list.iter().all(text) {
            return None;
        }
        let is = |e: &Expr, s: &str| matches!(e, Expr::Literal(Value::Text(text)) if text.as_str() == s);
        return Some((name, Box::new(move |s| list.iter().any(|e| is(e, s)) != *negated)));
    }
    let (name, op, Value::Text(text)) = column_and_literal(expr)? else {
        return None;
    };
    match op {
        BinOp::Like => Some((name, Box::new(move |s| sql_like(s, text)))),
        op if is_comparison(op) => Some((
            name,
            Box::new(move |s| {
                let ord = s.cmp(text.as_str());
                match op {
                    BinOp::Eq => ord.is_eq(),
                    BinOp::Ne => ord.is_ne(),
                    BinOp::Lt => ord.is_lt(),
                    BinOp::Le => ord.is_le(),
                    BinOp::Gt => ord.is_gt(),
                    _ => ord.is_ge(),
                }
            }),
        )),
        _ => None,
    }
}

fn retain_valid(
    sel: &mut Vec<usize>,
    valid: &Option<Vec<bool>>,
    mut keep: impl FnMut(usize) -> bool,
) {
    match valid {
        Some(valid) => retain(sel, |row| valid[row] & keep(row)),
        None => retain(sel, keep),
    }
}

/// `Vec::retain` without a branch per row, which costs more than the test if the rows alternate.
fn retain(sel: &mut Vec<usize>, mut keep: impl FnMut(usize) -> bool) {
    let mut kept = 0;
    for i in 0..sel.len() {
        let row = sel[i];
        sel[kept] = row;
        kept += keep(row) as usize;
    }
    sel.truncate(kept);
}

/// The parts of an AND, from left to right.
fn conjuncts<'e>(expr: &'e Expr, out: &mut Vec<&'e Expr>) {
    match expr {
        Expr::Binary { left, op: BinOp::And, right } => {
            conjuncts(left, out);
            conjuncts(right, out);
        }
        _ => out.push(expr),
    }
}

/// `keep_flags` for a test on two operands.
fn keep_pairs(mask: &mut [bool], a: &Operand<i64>, b: &Operand<i64>, test: impl Fn(i64, i64) -> bool) {
    match (a, b) {
        (Operand::Rows(a), Operand::Rows(b)) => {
            mask.iter_mut().zip(a.iter().zip(b.iter())).for_each(|(m, (&x, &y))| *m &= test(x, y));
        }
        (Operand::Rows(a), &Operand::Const(y)) => keep_flags(mask, a, None, |&x| test(x, y)),
        (&Operand::Const(x), Operand::Rows(b)) => keep_flags(mask, b, None, |&y| test(x, y)),
        (&Operand::Const(x), &Operand::Const(y)) => mask.iter_mut().for_each(|m| *m &= test(x, y)),
    }
}

impl Plan<'_> {
    /// Clears the flags of the rows for which `expr` is not true. False, with `mask` as it was, if
    /// `expr` is not a simple test.
    fn mask(&self, expr: &Expr, batch: &ColumnBatch, mask: &mut [bool]) -> Result<bool> {
        if let Some((name, test)) = text_test(expr) {
            let column = self.schema.col_index(name).and_then(|c| batch.columns[c].as_ref());
            let Some(ColumnVector::DictText { dict, codes, valid }) = column else { return Ok(false) };
            // A few rows left need fewer tests than all texts.
            if dict.len() > mask.iter().filter(|&&m| m).count() {
                return Ok(false);
            }
            let passes: Vec<bool> = (0..dict.len()).map(|code| dict.get(code).is_some_and(&test)).collect();
            keep_flags(mask, codes, valid.as_deref(), |&code| passes.get(code as usize) == Some(&true));
            return Ok(true);
        }
        let simple = |e: &Expr| matches!(e, Expr::Column { .. } | Expr::Literal(_));
        let (left, tests) = match expr {
            Expr::Binary { left, op, right } if is_comparison(*op) => (left, vec![(*op, right)]),
            Expr::Between { expr, low, high, negated: false } => (expr, vec![(BinOp::Ge, low), (BinOp::Le, high)]),
            _ => return Ok(false),
        };
        if !simple(left) || !tests.iter().all(|(_, right)| simple(right)) {
            return Ok(false);
        }
        let Some((Numbers::Int(a), a_valid)) = self.numbers(left, batch)? else { return Ok(false) };
        let mut others = Vec::new();
        for (op, right) in tests {
            let Some((Numbers::Int(b), b_valid)) = self.numbers(right, batch)? else { return Ok(false) };
            others.push((op, b, b_valid));
        }
        a_valid.iter().for_each(|valid| keep_flags(mask, valid, None, |&ok| ok));
        for (op, b, b_valid) in others {
            b_valid.iter().for_each(|valid| keep_flags(mask, valid, None, |&ok| ok));
            match op {
                BinOp::Eq => keep_pairs(mask, &a, &b, |x, y| x == y),
                BinOp::Ne => keep_pairs(mask, &a, &b, |x, y| x != y),
                BinOp::Lt => keep_pairs(mask, &a, &b, |x, y| x < y),
                BinOp::Le => keep_pairs(mask, &a, &b, |x, y| x <= y),
                BinOp::Gt => keep_pairs(mask, &a, &b, |x, y| x > y),
                _ => keep_pairs(mask, &a, &b, |x, y| x >= y),
            }
        }
        Ok(true)
    }

    /// Keeps the rows of `sel` for which `expr` is true.
    fn filter(&self, expr: &Expr, batch: &ColumnBatch, mut sel: Vec<usize>) -> Result<Vec<usize>> {
        if sel.is_empty() {
            return Ok(sel);
        }
        let vector = |name: &str| batch.columns[self.schema.col_index(name)?].as_ref();
        match expr {
            Expr::Binary {
                left,
                op: BinOp::And,
                right,
            } => {
                let sel = self.filter(left, batch, sel)?;
                return self.filter(right, batch, sel);
            }
            Expr::Binary {
                left,
                op: BinOp::Or,
                right,
            } => {
                let mut kept = self.filter(left, batch, sel.clone())?;
                let mut taken = kept.iter().peekable();
                sel.retain(|row| taken.next_if_eq(&row).is_none());
                kept.extend(self.filter(right, batch, sel)?);
                kept.sort_unstable();
                return Ok(kept);
            }
            Expr::Between {
                expr,
                low,
                high,
                negated: false,
            } if matches!(**expr, Expr::Column { .. }) => {
                let bound = |op, bound: &Expr| Expr::Binary {
                    left: expr.clone(),
                    op,
                    right: Box::new(bound.clone()),
                };
                let sel = self.filter(&bound(BinOp::Ge, low), batch, sel)?;
                return self.filter(&bound(BinOp::Le, high), batch, sel);
            }
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                if let Expr::Column { name, .. } = expr.as_ref() {
                    let ints: Option<Vec<i64>> = list
                        .iter()
                        .map(|e| {
                            if let Expr::Literal(Value::Integer(v)) = e {
                                Some(*v)
                            } else {
                                None
                            }
                        })
                        .collect();
                    if let (Some(mut ints), Some(ColumnVector::Int64 { data, valid })) =
                        (ints, vector(name))
                    {
                        // `x NOT IN ()` is true for NULL.
                        if !ints.is_empty() {
                            ints.sort_unstable();
                            retain_valid(&mut sel, valid, |row| {
                                ints.binary_search(&data[row]).is_ok() != *negated
                            });
                            return Ok(sel);
                        }
                    }
                }
            }
            _ => {}
        }
        if let Some((name, test)) = text_test(expr) {
            match vector(name) {
                Some(ColumnVector::Text { data, valid }) => {
                    retain_valid(&mut sel, valid, |row| test(data.as_str_at(row)));
                    return Ok(sel);
                }
                Some(ColumnVector::DictText { dict, codes, valid }) => {
                    if dict.len() <= sel.len() {
                        let passes: Vec<bool> = (0..dict.len()).map(|code| dict.get(code).is_some_and(&test)).collect();
                        retain_valid(&mut sel, valid, |row| passes.get(codes[row] as usize) == Some(&true));
                        return Ok(sel);
                    }
                    let mut known: Vec<Option<bool>> = vec![None; dict.len()];
                    retain_valid(&mut sel, valid, |row| {
                        let code = codes[row] as usize;
                        match dict.get(code) {
                            Some(s) => *known[code].get_or_insert_with(|| test(s)),
                            None => false,
                        }
                    });
                    return Ok(sel);
                }
                _ => {}
            }
        }
        if let Some((name, op, literal)) = column_and_literal(expr) {
            match (vector(name), literal) {
                (Some(ColumnVector::Int64 { data, valid }), Value::Integer(v))
                    if is_comparison(op) =>
                {
                    match op {
                        BinOp::Eq => retain_valid(&mut sel, valid, |row| data[row] == *v),
                        BinOp::Ne => retain_valid(&mut sel, valid, |row| data[row] != *v),
                        BinOp::Lt => retain_valid(&mut sel, valid, |row| data[row] < *v),
                        BinOp::Le => retain_valid(&mut sel, valid, |row| data[row] <= *v),
                        BinOp::Gt => retain_valid(&mut sel, valid, |row| data[row] > *v),
                        _ => retain_valid(&mut sel, valid, |row| data[row] >= *v),
                    }
                    return Ok(sel);
                }
                (Some(ColumnVector::Int64 { data, valid }), Value::Real(_))
                    if is_comparison(op) =>
                {
                    retain_valid(&mut sel, valid, |row| {
                        cmp_matches(op, &Value::Integer(data[row]), literal)
                    });
                    return Ok(sel);
                }
                (
                    Some(ColumnVector::Float64 { data, valid }),
                    Value::Integer(_) | Value::Real(_),
                ) if is_comparison(op) => {
                    retain_valid(&mut sel, valid, |row| {
                        cmp_matches(op, &Value::Real(data[row]), literal)
                    });
                    return Ok(sel);
                }
                _ => {}
            }
        }
        if let Expr::Binary { left, op, right } = expr {
            if is_comparison(*op) && self.compare(left, *op, right, batch, &mut sel)? {
                return Ok(sel);
            }
        }
        self.filter_rows(expr, batch, sel)
    }

    /// Keeps the rows of `sel` for which the comparison of two numbers is true. False, with `sel` as
    /// it was, if `numbers` cannot compute one of them.
    fn compare(
        &self,
        left: &Expr,
        op: BinOp,
        right: &Expr,
        batch: &ColumnBatch,
        sel: &mut Vec<usize>,
    ) -> Result<bool> {
        let Some((a, a_valid)) = self.numbers(left, batch)? else { return Ok(false) };
        let Some((b, b_valid)) = self.numbers(right, batch)? else { return Ok(false) };
        let has_value = |row: usize| {
            a_valid.as_ref().map_or(true, |valid| valid[row]) && b_valid.as_ref().map_or(true, |valid| valid[row])
        };
        if let (Numbers::Int(a), Numbers::Int(b)) = (&a, &b) {
            let mut keep = |test: fn(&i64, &i64) -> bool| sel.retain(|&row| has_value(row) && test(&a.at(row), &b.at(row)));
            match op {
                BinOp::Eq => keep(i64::eq),
                BinOp::Ne => keep(i64::ne),
                BinOp::Lt => keep(i64::lt),
                BinOp::Le => keep(i64::le),
                BinOp::Gt => keep(i64::gt),
                _ => keep(i64::ge),
            }
        } else {
            sel.retain(|&row| has_value(row) && cmp_matches(op, &a.value(row), &b.value(row)));
        }
        for numbers in [a, b] {
            match numbers {
                Numbers::Int(v) => v.give(&self.buffers),
                Numbers::Real(v) => v.give(&self.buffers),
            }
        }
        Ok(true)
    }

    fn filter_rows(
        &self,
        expr: &Expr,
        batch: &ColumnBatch,
        mut sel: Vec<usize>,
    ) -> Result<Vec<usize>> {
        let kept = self.each_row(expr, batch, &sel, |v| Ok(value_to_bool(v)? == Some(true)))?;
        let mut kept = kept.into_iter();
        sel.retain(|_| kept.next() == Some(true));
        Ok(sel)
    }

    /// Evaluates any expression with the evaluator of the row path, once per row of `sel`, or once
    /// per distinct value if it reads a single dictionary column.
    fn each_row<T: Clone>(
        &self,
        expr: &Expr,
        batch: &ColumnBatch,
        sel: &[usize],
        convert: impl Fn(Value) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut used = vec![false; self.schema.columns.len()];
        collect_expr_columns(expr, self.schema, &mut used)?;
        let used: Vec<usize> = (0..used.len()).filter(|&c| used[c]).collect();
        let names: Vec<String> = used
            .iter()
            .map(|&c| self.schema.columns[c].name.clone())
            .collect();
        let schema = EvalSchema::from_names("", &names).with_now(self.now);
        let eval = |row: &[Value]| convert(eval_expr_ctx(expr, &schema, Some(row), None, None)?);
        let value = |col: usize, row: usize| {
            batch.columns[col]
                .as_ref()
                .map_or(Value::Null, |v| v.get_value(row))
        };

        if let [col] = used[..] {
            if let Some(ColumnVector::DictText { dict, codes, valid }) = &batch.columns[col] {
                let null = dict.len();
                let mut known: Vec<Option<T>> = vec![None; null + 1];
                return sel
                    .iter()
                    .map(|&row| {
                        let is_null = valid.as_ref().is_some_and(|v| !v[row]);
                        let code = if is_null {
                            null
                        } else {
                            null.min(codes[row] as usize)
                        };
                        if known[code].is_none() {
                            known[code] = Some(eval(&[value(col, row)])?);
                        }
                        Ok(known[code].clone().unwrap())
                    })
                    .collect();
            }
        }
        let mut values = vec![Value::Null; used.len()];
        sel.iter()
            .map(|&row| {
                for (v, &col) in values.iter_mut().zip(&used) {
                    *v = value(col, row);
                }
                eval(&values)
            })
            .collect()
    }

    /// Column, literal and arithmetic on them, for every row of the batch. `None` for the rest, and
    /// if some row overflows, because it may be a deleted, filtered or NULL one.
    fn numbers<'b>(
        &self,
        expr: &Expr,
        batch: &'b ColumnBatch,
    ) -> Result<Option<(Numbers<'b>, Valid<'b>)>> {
        let (n, buffers) = (batch.row_count, &*self.buffers);
        Ok(match expr {
            Expr::Literal(Value::Integer(v)) => Some((Numbers::Int(Operand::Const(*v)), None)),
            Expr::Literal(Value::Real(v)) => Some((Numbers::Real(Operand::Const(*v)), None)),
            Expr::Column { name, .. } => {
                let col = self
                    .schema
                    .col_index(name)
                    .and_then(|c| batch.columns[c].as_ref());
                match col {
                    Some(ColumnVector::Int64 { data, valid }) => Some((
                        Numbers::Int(Operand::Rows(Cow::Borrowed(data))),
                        valid.as_deref().map(Cow::Borrowed),
                    )),
                    Some(ColumnVector::Float64 { data, valid }) => Some((
                        Numbers::Real(Operand::Rows(Cow::Borrowed(data))),
                        valid.as_deref().map(Cow::Borrowed),
                    )),
                    _ => None,
                }
            }
            Expr::Binary {
                left,
                op: op @ (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div),
                right,
            } => {
                let (Some((a, a_valid)), Some((b, b_valid))) =
                    (self.numbers(left, batch)?, self.numbers(right, batch)?)
                else {
                    return Ok(None);
                };
                let mut valid = both(a_valid, b_valid);
                let out = match (a, b) {
                    (Numbers::Int(a), Numbers::Int(b)) => {
                        let mut overflows = false;
                        let mut check = |(v, overflow): (i64, bool)| {
                            overflows |= overflow;
                            v
                        };
                        let out = match op {
                            BinOp::Add => a.combine(b, n, buffers, |x, y| check(x.overflowing_add(y))),
                            BinOp::Sub => a.combine(b, n, buffers, |x, y| check(x.overflowing_sub(y))),
                            BinOp::Mul => a.combine(b, n, buffers, |x, y| check(x.overflowing_mul(y))),
                            _ => {
                                valid = both(valid, Some(Cow::Owned(a.zip(&b, n, |_, y| y != 0))));
                                a.combine(b, n, buffers, |x, y| match y {
                                    0 => 0,
                                    _ => check(x.overflowing_div(y)),
                                })
                            }
                        };
                        if overflows {
                            return Ok(None);
                        }
                        Numbers::Int(Operand::Rows(Cow::Owned(out)))
                    }
                    (a, b) => {
                        let real = |x: Numbers<'b>| match x {
                            Numbers::Int(x) => x.map(buffers, |v| v as f64),
                            Numbers::Real(x) => x,
                        };
                        let (a, b) = (real(a), real(b));
                        Numbers::Real(Operand::Rows(Cow::Owned(match op {
                            BinOp::Add => a.combine(b, n, buffers, |x, y| x + y),
                            BinOp::Sub => a.combine(b, n, buffers, |x, y| x - y),
                            BinOp::Mul => a.combine(b, n, buffers, |x, y| x * y),
                            _ => {
                                valid =
                                    both(valid, Some(Cow::Owned(a.zip(&b, n, |_, y| y != 0.0))));
                                a.combine(b, n, buffers, |x, y| x / y)
                            }
                        })))
                    }
                };
                Some((out, valid))
            }
            _ => None,
        })
    }

    /// The values of `expr` for the rows of `sel`. The other rows hold nothing useful.
    fn compute(
        &self,
        expr: &Expr,
        t: ColumnType,
        batch: &ColumnBatch,
        sel: &[usize],
    ) -> Result<ColumnVector> {
        let n = batch.row_count;
        if let Expr::Literal(v) = expr {
            return Ok(ColumnVector::filled(t, Some(v), n));
        }
        if let Some((numbers, valid)) = self.numbers(expr, batch)? {
            let valid = valid.map(Cow::into_owned);
            return Ok(match numbers {
                Numbers::Int(Operand::Rows(v)) => ColumnVector::Int64 {
                    data: v.into_owned(),
                    valid,
                },
                Numbers::Int(Operand::Const(v)) => ColumnVector::Int64 {
                    data: vec![v; n],
                    valid,
                },
                Numbers::Real(Operand::Rows(v)) => ColumnVector::Float64 {
                    data: v.into_owned(),
                    valid,
                },
                Numbers::Real(Operand::Const(v)) => ColumnVector::Float64 {
                    data: vec![v; n],
                    valid,
                },
            });
        }
        if let Some(cases) = self.cases(expr, t, batch, sel)? {
            return Ok(cases);
        }
        let mut values = vec![Value::Null; n];
        for (&row, v) in sel.iter().zip(self.each_row(expr, batch, sel, Ok)?) {
            values[row] = v;
        }
        Ok(ColumnVector::from_values(t, values))
    }

    /// The branches of a CASE that have rows, each with its rows. Rows without a branch are NULL.
    fn branches<'e>(
        &self,
        whens: &'e [(Expr, Expr)],
        else_expr: Option<&'e Expr>,
        batch: &ColumnBatch,
        sel: &[usize],
    ) -> Result<Vec<(&'e Expr, Vec<usize>)>> {
        let (mut branches, mut rest) = (Vec::new(), sel.to_vec());
        for (condition, value) in whens {
            let taken = self.filter(condition, batch, rest.clone())?;
            let mut next = taken.iter().peekable();
            rest.retain(|row| next.next_if_eq(&row).is_none());
            branches.push((value, taken));
        }
        branches.extend(else_expr.map(|value| (value, rest)));
        branches.retain(|(value, rows)| !rows.is_empty() && !matches!(value, Expr::Literal(Value::Null)));
        Ok(branches)
    }

    /// `compute` for a CASE whose values are text columns and literals. The dictionaries of the
    /// columns follow each other in a new one, so that no row copies a text.
    /// shortcut: other values take a row at a time, compute them first if a query needs it.
    fn text_cases(&self, expr: &Expr, batch: &ColumnBatch, sel: &[usize]) -> Result<Option<ColumnVector>> {
        let Expr::Case { whens, else_expr } = expr else { return Ok(None) };
        let mut values = whens.iter().map(|(_, value)| value).chain(else_expr.as_deref());
        if !values.all(|value| matches!(value, Expr::Column { .. } | Expr::Literal(_))) || may_fail(expr, self.schema) {
            return Ok(None);
        }
        let mut dict = TextBuffer::empty();
        let (mut codes, mut valid) = (vec![0; batch.row_count], vec![false; batch.row_count]);
        for (value, rows) in self.branches(whens, else_expr.as_deref(), batch, sel)? {
            let first = dict.len() as u32;
            let column = match value {
                Expr::Column { name, .. } => self.schema.col_index(name).and_then(|c| batch.columns[c].as_ref()),
                _ => None,
            };
            match (value, column) {
                (Expr::Literal(Value::Text(text)), _) => {
                    dict.push(text);
                    rows.iter().for_each(|&row| (codes[row], valid[row]) = (first, true));
                }
                (_, Some(column @ ColumnVector::DictText { dict: texts, codes: from, .. })) => {
                    dict.append(texts);
                    let known = |row| column.is_valid(row) && (from[row] as usize) < texts.len();
                    rows.iter().for_each(|&row| (codes[row], valid[row]) = (first.wrapping_add(from[row]), known(row)));
                }
                (_, Some(column @ ColumnVector::Text { data, .. })) => {
                    dict.append(data);
                    rows.iter().for_each(|&row| (codes[row], valid[row]) = (first + row as u32, column.is_valid(row)));
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(ColumnVector::DictText { dict, codes, valid: Some(valid) }))
    }

    /// `compute` for a CASE. `None` for other expressions, and if one may fail, because
    /// the first row that fails has to give the error.
    fn cases(&self, expr: &Expr, t: ColumnType, batch: &ColumnBatch, sel: &[usize]) -> Result<Option<ColumnVector>> {
        let Expr::Case { whens, else_expr } = expr else { return Ok(None) };
        if t == ColumnType::Text {
            return self.text_cases(expr, batch, sel);
        }
        if !matches!(t, ColumnType::Integer | ColumnType::Real) || may_fail(expr, self.schema) {
            return Ok(None);
        }
        let mut out = ColumnVector::filled(t, None, batch.row_count);
        for (value, rows) in self.branches(whens, else_expr.as_deref(), batch, sel)? {
            let values = self.compute(value, t, batch, &rows)?;
            match (&mut out, &values) {
                (ColumnVector::Int64 { data, valid: Some(valid) }, ColumnVector::Int64 { data: from, .. }) => {
                    rows.iter().for_each(|&row| (data[row], valid[row]) = (from[row], values.is_valid(row)));
                }
                (ColumnVector::Float64 { data, valid: Some(valid) }, ColumnVector::Float64 { data: from, .. }) => {
                    rows.iter().for_each(|&row| (data[row], valid[row]) = (from[row], values.is_valid(row)));
                }
                _ => return Err(Error::Sql("CASE has values of another type".into())),
            }
        }
        Ok(Some(out))
    }

    /// Filters a batch and adds the computed columns to it. Returns the rows to aggregate.
    pub(crate) fn prepare(&self, batch: &mut ColumnBatch, deleted: &[u32]) -> Result<Vec<usize>> {
        let mut mask = vec![true; batch.row_count];
        for &slot in deleted {
            // A damaged file can have slots after the last row.
            if let Some(row) = mask.get_mut(slot as usize) {
                *row = false;
            }
        }
        let mut parts = Vec::new();
        self.filter.iter().for_each(|filter| conjuncts(filter, &mut parts));
        // Simple tests look at whole columns first. The order of the parts does not matter, because one
        // that fails has no effect on a row that another one removes.
        let mut rest = Vec::new();
        for part in parts {
            if !self.mask(part, batch, &mut mask)? {
                rest.push(part);
            }
        }
        let mut sel = self.buffers.take(batch.row_count);
        flagged_rows(&mask, &mut sel);
        for part in rest {
            sel = self.filter(part, batch, sel)?;
        }
        if !sel.is_empty() {
            for (expr, t) in &self.computed {
                let computed = self.compute(expr, *t, batch, &sel)?;
                batch.columns.push(Some(computed));
            }
        }
        Ok(sel)
    }
}

// ============================================================================
// Groups
// ============================================================================

/// Numbers distinct `(prev, value)` pairs in the order of their first row. A chain of these maps
/// numbers keys of several columns, where `prev` is the number of the key without its last column.
#[derive(Default)]
struct PairMap {
    pairs: Vec<Pair>,
    /// The first pair with each `prev` from `FEW_PREVS` on, or `EMPTY`. The other `later` pairs are
    /// in `slots`. In many chains most keys have one value of the next column, which then needs no
    /// hashing. Empty if no pair with such a `prev` has come, or if each code has a slot.
    firsts: Vec<u32>,
    later: usize,
    slots: Vec<u32>,
    /// The code of the first slot, if the codes are close enough to have a slot each. Every `prev`
    /// is 0 then, and the last slot is the one of NULL.
    first_code: Option<i64>,
    buffers: Arc<Buffers>,
}

impl Drop for PairMap {
    fn drop(&mut self) {
        self.buffers.give(std::mem::take(&mut self.pairs));
        self.give_index();
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Pair {
    prev: u32,
    null: bool,
    /// An integer, the canonical bits of a REAL, or the number of a text.
    code: i64,
}

const EMPTY: u32 = u32::MAX;

/// Pairs whose `prev` is below this are always in the slots. So few keys mostly have many values each.
const FEW_PREVS: u32 = 1024;

impl Pair {
    #[inline]
    fn hash(self) -> u64 {
        splitmix64(self.code as u64 ^ splitmix64((self.prev as u64) << 1 | self.null as u64))
    }
}

impl PairMap {
    #[inline]
    fn slot_of(&self, pair: Pair) -> usize {
        let h = pair.hash();
        let mask = self.slots.len() - 1;
        let mut i = h as usize & mask;
        while self.slots[i] != EMPTY && self.pairs[self.slots[i] as usize] != pair {
            i = (i + 1) & mask;
        }
        i
    }

    fn give_index(&mut self) {
        self.buffers.give(std::mem::take(&mut self.firsts));
        self.buffers.give(std::mem::take(&mut self.slots));
    }

    fn set_slots(&mut self, len: usize) {
        self.buffers.give(std::mem::take(&mut self.slots));
        self.slots = self.buffers.take(len);
        self.slots.resize(len, EMPTY);
    }

    #[inline]
    fn push(&mut self, pair: Pair) {
        if self.pairs.len() == self.pairs.capacity() {
            self.buffers.grow(&mut self.pairs, 0);
        }
        self.pairs.push(pair);
    }

    fn resize_firsts(&mut self, len: usize) {
        if len > self.firsts.capacity() {
            self.buffers.grow(&mut self.firsts, len);
        }
        self.firsts.resize(len, EMPTY);
    }

    fn slots_for(pairs: usize) -> Vec<u32> {
        vec![EMPTY; (pairs.next_power_of_two() * 2).max(64)]
    }

    /// The slot of a pair if each code has one, and `None` if this pair has none.
    #[inline]
    fn direct_slot(&self, first_code: i64, pair: Pair) -> Option<usize> {
        let null = self.slots.len() - 1;
        let at = pair.code.wrapping_sub(first_code) as u64;
        match pair.null {
            _ if pair.prev != 0 => None,
            true => Some(null),
            false => (pair.code >= first_code && at < null as u64).then_some(at as usize),
        }
    }

    /// Gives each code a slot of its own before `more` pairs with these codes come, if that takes at
    /// most 8 slots per pair. All `prev` numbers must be 0. Returns whether each code has a slot.
    fn index_codes(&mut self, more: usize, low: i64, high: i64) -> bool {
        let covers = |first: i64, slots: usize| low >= first && high.abs_diff(first) < slots as u64 - 1;
        if self.first_code.is_some_and(|first| covers(first, self.slots.len())) {
            return true;
        }
        // Another visit of the old pairs must pay off.
        if self.first_code.is_none() && self.pairs.len() > 4 * more {
            return false;
        }
        let codes = self.pairs.iter().filter(|pair| !pair.null).map(|pair| pair.code);
        let (low, high) = codes.fold((low, high), |(low, high), code| (low.min(code), high.max(code)));
        let most = 8 * (self.pairs.len() + more) as u64;
        let span = high.abs_diff(low);
        if span >= most {
            return false;
        }
        // Sorted keys keep growing, so the free slots are above.
        let slots = (2 * (span + 1)).min(most) as usize + 1;
        self.set_slots(slots);
        self.later = 0;
        let len = self.pairs.len() + more;
        if len > self.pairs.capacity() {
            self.buffers.grow(&mut self.pairs, len);
        }
        self.first_code = Some(low);
        for (id, &pair) in self.pairs.iter().enumerate() {
            if let Some(slot) = self.direct_slot(low, pair) {
                self.slots[slot] = id as u32;
            }
        }
        true
    }

    /// Returns the number of the pair and whether it is new.
    #[inline]
    fn insert(&mut self, pair: Pair) -> (u32, bool) {
        if let Some(first_code) = self.first_code {
            if let Some(i) = self.direct_slot(first_code, pair) {
                if self.slots[i] != EMPTY {
                    return (self.slots[i], false);
                }
                self.slots[i] = self.pairs.len() as u32;
                self.push(pair);
                return (self.slots[i], true);
            }
            // Back to hashing.
            self.first_code = None;
            self.slots.clear();
        }
        if pair.prev >= FEW_PREVS {
            if let Some(found) = self.insert_first(pair) {
                return found;
            }
        }
        if (self.later + 1) * 3 > self.slots.len() * 2 {
            self.hash_later();
        }
        let i = self.slot_of(pair);
        if self.slots[i] != EMPTY {
            return (self.slots[i], false);
        }
        let id = self.pairs.len() as u32;
        self.slots[i] = id;
        self.later += 1;
        self.push(pair);
        (id, true)
    }

    /// `insert` if the pair is the first one with its `prev`, or becomes that.
    #[inline(never)]
    fn insert_first(&mut self, pair: Pair) -> Option<(u32, bool)> {
        if self.slots.is_empty() {
            self.hash_later();
        }
        let prev = pair.prev as usize;
        if prev >= self.firsts.len() {
            self.resize_firsts(prev + 1);
        }
        let first = self.firsts[prev];
        if first == EMPTY {
            let id = self.pairs.len() as u32;
            self.firsts[prev] = id;
            self.push(pair);
            return Some((id, true));
        }
        (self.pairs[first as usize] == pair).then_some((first, false))
    }

    /// Puts all pairs but the first ones into new slots, with room for one more.
    #[cold]
    #[inline(never)]
    fn hash_later(&mut self) {
        // `merge_all` leaves pairs without slots, so the first ones are not known yet.
        if self.slots.is_empty() {
            for id in 0..self.pairs.len() {
                let pair = self.pairs[id];
                let prev = pair.prev as usize;
                if pair.prev >= FEW_PREVS {
                    if prev >= self.firsts.len() {
                        self.resize_firsts(prev + 1);
                    }
                    if self.firsts[prev] == EMPTY {
                        self.firsts[prev] = id as u32;
                        continue;
                    }
                }
                self.later += 1;
            }
        }
        self.set_slots(((self.later + 1).next_power_of_two() * 2).max(64));
        for (id, &pair) in self.pairs.iter().enumerate() {
            if pair.prev < FEW_PREVS || self.firsts[pair.prev as usize] != id as u32 {
                let i = self.slot_of(pair);
                self.slots[i] = id as u32;
            }
        }
    }

    fn mem_bytes(&self) -> usize {
        self.pairs.len() * std::mem::size_of::<Pair>() + (self.firsts.len() + self.slots.len()) * 4
    }
}

/// Lists for the hashes and numbers of `entries` entries, with room for an equal part in each.
fn share_lists(entries: usize, shares: usize) -> Vec<Vec<(u64, u32)>> {
    // `vec!` would clone a list, and a clone has no room.
    (0..shares).map(|_| Vec::with_capacity(entries / shares * 5 / 4)).collect()
}

/// Numbers the different entries of all parts in the order of the parts, and of the entries in each,
/// on all workers. `lens` has the number of entries of each part, and an entry is `(part, id)`.
/// Returns the numbers of the entries of each part, and the first entry with each number.
fn number_all(
    pool: &ParallelPool,
    lens: &[usize],
    hash: impl Fn((usize, usize)) -> u64 + Sync,
    same: impl Fn((usize, usize), (usize, usize)) -> bool + Sync,
) -> (Vec<Vec<u32>>, Vec<(usize, usize)>) {
    let shares = pool.worker_count().next_power_of_two();
    let parts: Vec<usize> = (0..lens.len()).collect();

    // Each worker divides the entries of one part by their hash. The low bits choose the slot, so
    // the high ones choose the share.
    let split = pool.execute_each(&parts, |&part| {
        let mut by_share = share_lists(lens[part], shares);
        for id in 0..lens[part] {
            let h = hash((part, id));
            by_share[(h >> 32) as usize % shares].push((h, id as u32));
        }
        by_share
    });

    // Each worker numbers the entries of one share, and keeps the first place of each.
    let all_shares: Vec<usize> = (0..shares).collect();
    let numbered = pool.execute_each(&all_shares, |&share| {
        let most: usize = split.iter().map(|by_share| by_share[share].len()).sum();
        let mut slots = PairMap::slots_for(most);
        let mask = slots.len() - 1;
        let mut first: Vec<(u64, usize, u32)> = Vec::with_capacity(most);
        let locals = split.iter().enumerate().map(|(part, by_share)| {
            let ids = by_share[share].iter().map(|&(h, id)| {
                let mut i = h as usize & mask;
                loop {
                    if slots[i] == EMPTY {
                        slots[i] = first.len() as u32;
                        first.push((h, part, id));
                        return slots[i];
                    }
                    let (other, other_part, other_id) = first[slots[i] as usize];
                    if other == h && same((other_part, other_id as usize), (part, id as usize)) {
                        return slots[i];
                    }
                    i = (i + 1) & mask;
                }
            });
            ids.collect::<Vec<u32>>()
        });
        (locals.collect::<Vec<_>>(), first)
    });

    // New entries get their numbers in the order of the parts, and of the entries in each.
    let mut ids: Vec<Vec<u32>> = pool.execute_each(&parts, |&part| {
        let mut ids = vec![EMPTY; lens[part]];
        for (_, first) in &numbered {
            let from = first.partition_point(|&(_, p, _)| p < part);
            for &(_, _, id) in first[from..].iter().take_while(|&&(_, p, _)| p == part) {
                ids[id as usize] = 0;
            }
        }
        ids
    });
    let mut firsts = Vec::with_capacity(numbered.iter().map(|(_, first)| first.len()).sum());
    for (part, ids) in ids.iter_mut().enumerate() {
        for (id, number) in ids.iter_mut().enumerate().filter(|(_, number)| **number != EMPTY) {
            *number = firsts.len() as u32;
            firsts.push((part, id));
        }
    }
    let numbers = pool.execute_each(&numbered, |(_, first)| {
        first.iter().map(|&(_, part, id)| ids[part][id as usize]).collect::<Vec<u32>>()
    });
    let ids = pool.execute_each(&parts, |&part| {
        let mut out = vec![0; lens[part]];
        for (share, (locals, _)) in numbered.iter().enumerate() {
            for (&(_, id), &local) in split[part][share].iter().zip(&locals[part]) {
                out[id as usize] = numbers[share][local as usize];
            }
        }
        out
    });
    (ids, firsts)
}

/// Counts the different values of each group in all `parts`, whose groups have the numbers `gids`.
/// Each worker takes the values with hashes in one range.
fn count_distinct(pool: &ParallelPool, parts: &[&ValueMap], gids: &[Vec<u32>], counts: &mut [i64]) {
    let shares = pool.worker_count().next_power_of_two();
    let all: Vec<usize> = (0..parts.len()).collect();
    let split = pool.execute_each(&all, |&part| {
        let (values, gids) = (parts[part], &gids[part]);
        let mut by_share = share_lists(values.map.pairs.len(), shares);
        for (id, pair) in values.map.pairs.iter().enumerate() {
            let code = if values.is_text { values.texts.hash(pair.code as usize) } else { pair.code as u64 };
            let hash = splitmix64(code ^ splitmix64(gids[pair.prev as usize] as u64));
            by_share[(hash >> 32) as usize % shares].push((hash, id as u32));
        }
        by_share
    });
    let entry = |part: usize, id: u32| {
        let pair = parts[part].map.pairs[id as usize];
        let text = parts[part].is_text.then(|| parts[part].texts.key(pair.code as usize));
        // The number of a text means nothing in another part.
        (gids[part][pair.prev as usize], if text.is_some() { 0 } else { pair.code }, text)
    };
    let all: Vec<usize> = (0..shares).collect();
    let groups = counts.len();
    let new = pool.execute_each(&all, |&share| {
        let most: usize = split.iter().map(|by_share| by_share[share].len()).sum();
        let mut slots = PairMap::slots_for(most);
        let mask = slots.len() - 1;
        let mut firsts: Vec<(u64, u32, u32)> = Vec::with_capacity(most);
        for (part, by_share) in split.iter().enumerate() {
            for &(hash, id) in &by_share[share] {
                let mut i = hash as usize & mask;
                loop {
                    if slots[i] == EMPTY {
                        slots[i] = firsts.len() as u32;
                        firsts.push((hash, part as u32, id));
                        break;
                    }
                    let (other, other_part, other_id) = firsts[slots[i] as usize];
                    if other == hash && entry(other_part as usize, other_id) == entry(part, id) {
                        break;
                    }
                    i = (i + 1) & mask;
                }
            }
        }
        match groups {
            1 => (firsts.len(), Vec::new()),
            _ => (0, firsts.iter().map(|&(_, part, id)| entry(part as usize, id).0).collect()),
        }
    });
    for (values, gids) in new {
        counts[0] += values as i64;
        gids.iter().for_each(|&gid| counts[gid as usize] += 1);
    }
}

/// A set of `(prev, value)` pairs over one column.
struct ValueMap {
    slot: usize,
    texts: StrGroupMap,
    is_text: bool,
    is_real: bool,
    /// Pairs whose first row has `-0.0`, which has the code of `0.0`, and the key it is in. Both
    /// ascend. Only the last key of a group has them, since a group takes the values of its first row.
    negative_zeros: Vec<(u32, usize)>,
    map: PairMap,
}

impl ValueMap {
    fn new(slot: usize) -> Self {
        ValueMap {
            slot,
            texts: StrGroupMap::new(),
            is_text: false,
            is_real: false,
            negative_zeros: Vec::new(),
            map: PairMap::default(),
        }
    }

    fn with_buffers(slot: usize, buffers: &Arc<Buffers>) -> Self {
        let mut values = ValueMap::new(slot);
        values.map.buffers = Arc::clone(buffers);
        values
    }

    /// Calls `f` with the map, the position in `sel` and the code of each selected row.
    fn each_code(
        &mut self,
        batch: &ColumnBatch,
        sel: &[usize],
        mut f: impl FnMut(&mut PairMap, usize, Option<i64>),
    ) {
        let (texts, map) = (&mut self.texts, &mut self.map);
        let rows = sel.iter().copied().enumerate();
        let some = |valid: &Option<Vec<bool>>, row: usize| valid.as_ref().map_or(true, |v| v[row]);
        match &batch.columns[self.slot] {
            Some(ColumnVector::Int64 { data, valid }) => {
                rows.for_each(|(i, row)| f(map, i, some(valid, row).then(|| data[row])));
            }
            Some(ColumnVector::Float64 { data, valid }) => {
                self.is_real = true;
                rows.for_each(|(i, row)| {
                    let code = |v: f64| {
                        if v.is_nan() {
                            f64::NAN
                        } else if v == 0.0 {
                            0.0
                        } else {
                            v
                        }
                    };
                    f(
                        map,
                        i,
                        some(valid, row).then(|| code(data[row]).to_bits() as i64),
                    );
                });
            }
            Some(ColumnVector::Text { data, valid }) => {
                self.is_text = true;
                rows.for_each(|(i, row)| {
                    f(
                        map,
                        i,
                        some(valid, row).then(|| texts.get_or_insert(data.as_str_at(row)).0 as i64),
                    );
                });
            }
            Some(ColumnVector::DictText { dict, codes, valid }) => {
                self.is_text = true;
                let mut known: Vec<Option<i64>> = vec![None; dict.len()];
                rows.for_each(|(i, row)| {
                    let code = codes[row] as usize;
                    let text = dict.get(code).filter(|_| some(valid, row));
                    f(
                        map,
                        i,
                        text.map(|s| {
                            *known[code].get_or_insert_with(|| texts.get_or_insert(s).0 as i64)
                        }),
                    );
                });
            }
            Some(ColumnVector::Blob { .. }) | None => rows.for_each(|(i, _)| f(map, i, None)),
        }
    }

    /// The first row of `sel` with each text of the dictionary, if the column has one.
    fn first_rows(&self, batch: &ColumnBatch, sel: &[usize]) -> Option<Vec<usize>> {
        let Some(ColumnVector::DictText { dict, codes, valid }) = &batch.columns[self.slot] else { return None };
        let mut seen = vec![false; dict.len()];
        let mut is_first = |row: usize| {
            valid.as_ref().map_or(true, |v| v[row])
                && seen.get_mut(codes[row] as usize).is_some_and(|seen| !std::mem::replace(seen, true))
        };
        Some(sel.iter().copied().filter(|&row| is_first(row)).collect())
    }

    /// Adds the texts of `other` and returns their new numbers.
    fn merge_texts(&mut self, other: &ValueMap) -> Vec<u32> {
        self.is_text |= other.is_text;
        self.is_real |= other.is_real;
        let new = |id| self.texts.get_or_insert_with_hash(other.texts.key(id), other.texts.hash(id)).0;
        (0..other.texts.len()).map(new).map(|id| id as u32).collect()
    }

    /// `merge_texts` of one after another, on all workers.
    fn merge_all_texts(&mut self, pool: &ParallelPool, others: &[&ValueMap]) -> Vec<Vec<u32>> {
        if others.iter().map(|other| other.texts.len()).sum::<usize>() < MERGE_TOGETHER {
            return others.iter().map(|other| self.merge_texts(other)).collect();
        }
        self.is_text = true;
        // The old texts come first, so they keep their numbers.
        let old = std::mem::replace(&mut self.texts, StrGroupMap::new());
        let maps: Vec<&StrGroupMap> = std::iter::once(&old).chain(others.iter().map(|other| &other.texts)).collect();
        let lens: Vec<usize> = maps.iter().map(|map| map.len()).collect();
        let same = |a: (usize, usize), b: (usize, usize)| maps[a.0].key(a.1) == maps[b.0].key(b.1);
        let (mut ids, firsts) = number_all(pool, &lens, |(map, id)| maps[map].hash(id), same);
        self.texts = StrGroupMap::from_distinct(firsts.iter().map(|&(map, id)| (maps[map].key(id), maps[map].hash(id))));
        ids.remove(0);
        ids
    }

    /// Adds the pairs of `others` to an empty map, with the `prev` numbers of each translated by its
    /// `prevs`. Returns the new numbers of their pairs, which are those that one `merge` after
    /// another gives.
    fn merge_all(&mut self, pool: &ParallelPool, others: &[&ValueMap], prevs: &[Vec<u32>]) -> Vec<Vec<u32>> {
        let texts = self.merge_all_texts(pool, others);
        others.iter().for_each(|other| self.is_real |= other.is_real);
        let parts: Vec<usize> = (0..others.len()).collect();
        let pairs: Vec<Vec<Pair>> = pool.execute_each(&parts, |&part| {
            let translate = |p: &Pair| others[part].translate(p, &prevs[part], &texts[part]);
            others[part].map.pairs.iter().map(translate).collect()
        });
        let lens: Vec<usize> = pairs.iter().map(Vec::len).collect();
        let same = |a: (usize, usize), b: (usize, usize)| pairs[a.0][a.1] == pairs[b.0][b.1];
        let (ids, firsts) = number_all(pool, &lens, |(part, id)| pairs[part][id].hash(), same);
        self.map.pairs = firsts.iter().map(|&(part, id)| pairs[part][id]).collect();
        for (part, other) in others.iter().enumerate() {
            let zeros = other.negative_zeros.iter().map(|&(zero, key)| (ids[part][zero as usize], (part, zero as usize), key));
            // Only the first row of a group counts.
            self.negative_zeros.extend(zeros.filter(|&(id, at, _)| firsts[id as usize] == at).map(|(id, _, key)| (id, key)));
        }
        ids
    }

    /// `merge` of one after another if each code gets a slot, which is faster than `merge_all`. The
    /// `prev` numbers of all pairs must be 0. `None` if the codes lie too far apart.
    fn merge_all_codes(&mut self, pool: &ParallelPool, others: &[&ValueMap]) -> Option<Vec<Vec<u32>>> {
        if !self.index_codes(others.iter().copied()) {
            return None;
        }
        let texts = self.merge_all_texts(pool, others);
        let ids = others.iter().zip(texts).map(|(other, texts)| {
            self.is_real |= other.is_real;
            self.merge_pairs(other, &[0], texts).map(|(id, _)| id).collect()
        });
        Some(ids.collect())
    }

    /// A pair of this map with `prev` and the number of its text translated.
    fn translate(&self, pair: &Pair, prevs: &[u32], texts: &[u32]) -> Pair {
        Pair {
            prev: prevs[pair.prev as usize],
            null: pair.null,
            code: if self.is_text && !pair.null { texts[pair.code as usize] as i64 } else { pair.code },
        }
    }

    /// `PairMap::index_codes` for the pairs of `others`, whose `prev` numbers must all be 0.
    fn index_codes<'m>(&mut self, others: impl Iterator<Item = &'m ValueMap>) -> bool {
        let (mut more, mut texts, mut low, mut high) = (0, self.texts.len(), i64::MAX, i64::MIN);
        for other in others {
            more += other.map.pairs.len();
            texts += other.texts.len();
            for pair in other.map.pairs.iter().filter(|pair| !pair.null && !other.is_text) {
                (low, high) = (low.min(pair.code), high.max(pair.code));
            }
        }
        if texts > 0 {
            (low, high) = (0, texts as i64);
        }
        low <= high && self.map.index_codes(more, low, high)
    }

    /// Adds the pairs of `other`, with `prev` translated by `prevs`. Returns the new number of each
    /// pair and whether it is new.
    fn merge<'m>(
        &'m mut self,
        other: &'m ValueMap,
        prevs: &'m [u32],
    ) -> impl Iterator<Item = (u32, bool)> + 'm {
        let texts = self.merge_texts(other);
        self.merge_pairs(other, prevs, texts)
    }

    /// `merge` after `merge_texts`, which returned `texts`.
    fn merge_pairs<'m>(
        &'m mut self,
        other: &'m ValueMap,
        prevs: &'m [u32],
        texts: Vec<u32>,
    ) -> impl Iterator<Item = (u32, bool)> + 'm {
        let mut negative_zeros = other.negative_zeros.iter().peekable();
        other.map.pairs.iter().enumerate().map(move |(from, p)| {
            let (id, new) = self.map.insert(other.translate(p, prevs, &texts));
            while let Some(&(_, key)) = negative_zeros.next_if(|&&(zero, _)| zero as usize == from) {
                if new {
                    self.negative_zeros.push((id, key));
                }
            }
            (id, new)
        })
    }

    fn mem_bytes(&self) -> usize {
        self.map.mem_bytes() + self.texts.mem_bytes() + self.negative_zeros.len() * 16
    }
}

enum AggState {
    Plain(VecAggKind, VecAggCol),
    Distinct(ValueMap, Vec<i64>),
}

impl AggState {
    /// Adds the rows of `sel` to the groups `gids`.
    fn ingest(&mut self, batch: &ColumnBatch, sel: &[usize], gids: &[u32]) {
        match self {
            AggState::Plain(kind, col) => {
                let rows = (sel.len() < batch.row_count).then_some(sel);
                col.update_rows(*kind, batch, rows, gids, false, None)
            }
            AggState::Distinct(values, counts) => {
                let firsts = if counts.len() == 1 { values.first_rows(batch, sel) } else { None };
                // Neighbouring rows often have the same value.
                let mut last = None;
                values.each_code(batch, firsts.as_deref().unwrap_or(sel), |map, i, code| {
                    let pair = code.map(|code| Pair { prev: gids[i], null: false, code });
                    if pair == last {
                        return;
                    }
                    last = pair;
                    if let Some(pair) = pair {
                        counts[pair.prev as usize] += map.insert(pair).1 as i64;
                    }
                })
            }
        }
    }

    /// Adds the groups of later rows, whose numbers here are `gids`.
    fn merge(&mut self, other: &AggState, gids: &[u32]) {
        match (self, other) {
            (AggState::Plain(_, col), AggState::Plain(_, other_col)) => col.merge_from_mapped(other_col, gids),
            (AggState::Distinct(values, counts), AggState::Distinct(other_values, _)) => {
                if counts.len() == 1 {
                    values.index_codes(std::iter::once(other_values));
                }
                let owners = other_values.map.pairs.iter().map(|p| gids[p.prev as usize]);
                for (gid, (_, new)) in owners.zip(values.merge(other_values, gids)) {
                    counts[gid as usize] += new as i64;
                }
            }
            _ => {}
        }
    }
}

impl AggState {
    /// Bytes for `len` groups.
    fn mem_bytes(&self, len: usize) -> usize {
        match self {
            AggState::Plain(_, col) => len * std::mem::size_of::<Value>() + col.heap_bytes(),
            AggState::Distinct(values, counts) => values.mem_bytes() + counts.len() * 8,
        }
    }

    fn value(&self, gid: usize) -> Value {
        match self {
            AggState::Plain(_, col) => col.finalize_at(gid),
            AggState::Distinct(_, counts) => Value::Integer(counts[gid]),
        }
    }
}

/// The position of each row of `sel` among all combinations of the dictionary codes of its keys, and
/// the number of combinations. `None` if a key has no dictionary, or if there are more combinations
/// than an eighth of the rows.
fn combined_codes(keys: &[ValueMap], batch: &ColumnBatch, sel: &[usize]) -> Option<(Vec<u32>, usize)> {
    let mut count = 1usize;
    for key in keys {
        let Some(ColumnVector::DictText { dict, .. }) = &batch.columns[key.slot] else { return None };
        count = count.checked_mul(dict.len() + 1).filter(|&count| count <= sel.len() / 8)?;
    }
    let mut combined = vec![0u32; sel.len()];
    for key in keys {
        let Some(ColumnVector::DictText { dict, codes, valid }) = &batch.columns[key.slot] else { return None };
        let null = dict.len() as u32;
        let rows = combined.iter_mut().zip(sel);
        match valid {
            None => rows.for_each(|(at, &row)| *at = *at * (null + 1) + (codes[row] as u32).min(null)),
            Some(valid) => rows.for_each(|(at, &row)| {
                *at = *at * (null + 1) + if valid[row] { (codes[row] as u32).min(null) } else { null };
            }),
        }
    }
    Some((combined, count))
}

/// Adds the keys of the rows in `sel` to `keys` and sets `gids` to the group of each row.
fn number_groups(keys: &mut [ValueMap], batch: &ColumnBatch, sel: &[usize], gids: &mut Vec<u32>) {
    gids.clear();
    gids.resize(sel.len(), 0);
    if sel.is_empty() {
        // Such a batch has no computed columns.
        return;
    }
    if keys.len() > 1 {
        if let Some((combined, count)) = combined_codes(keys, batch, sel) {
            // Only the first row with each combination needs its keys looked up.
            let mut numbers = vec![EMPTY; count];
            let mut firsts = Vec::new();
            for (&at, &row) in combined.iter().zip(sel) {
                if numbers[at as usize] == EMPTY {
                    numbers[at as usize] = firsts.len() as u32;
                    firsts.push(row);
                }
            }
            let mut ids = Vec::new();
            number_rows(keys, batch, &firsts, &mut ids);
            gids.iter_mut().zip(&combined).for_each(|(gid, &at)| *gid = ids[numbers[at as usize] as usize]);
            return;
        }
    }
    number_rows(keys, batch, sel, gids);
}

/// `number_groups` with a lookup for each row.
fn number_rows(keys: &mut [ValueMap], batch: &ColumnBatch, sel: &[usize], gids: &mut Vec<u32>) {
    gids.clear();
    gids.resize(sel.len(), 0);
    let mut next = keys.last().map_or(0, |key| key.map.pairs.len() as u32);
    for key in keys.iter_mut() {
        // Neighbouring rows often have the same key.
        let mut last = (Pair { prev: EMPTY, null: false, code: 0 }, 0);
        key.each_code(batch, sel, |map, i, code| {
            let pair = Pair { prev: gids[i], null: code.is_none(), code: code.unwrap_or(0) };
            if pair != last.0 {
                last = (pair, map.insert(pair).0);
            }
            gids[i] = last.1;
        });
    }
    let columns = keys.iter().enumerate().map(|(k, key)| (k, &batch.columns[key.slot]));
    let reals: Vec<_> = columns.filter(|(_, c)| matches!(c, Some(ColumnVector::Float64 { .. }))).collect();
    if reals.is_empty() {
        return;
    }
    let mut zeros = Vec::new();
    for (&row, &gid) in sel.iter().zip(&*gids) {
        if gid == next {
            next += 1;
            // The value of a NULL does not matter, since its pair has no code.
            let negative = |c: &Option<ColumnVector>| {
                matches!(c, Some(ColumnVector::Float64 { data, .. }) if data[row].to_bits() == (-0.0f64).to_bits())
            };
            zeros.extend(reals.iter().filter(|(_, c)| negative(c)).map(|&(k, _)| (gid, k)));
        }
    }
    if let Some(last) = keys.last_mut() {
        last.negative_zeros.extend(zeros);
    }
}

/// A decoded page whose groups have numbers of their own.
struct NumberedPage {
    batch: ColumnBatch,
    sel: Vec<usize>,
    keys: Vec<ValueMap>,
    gids: Vec<u32>,
}

/// The groups of a query. Without GROUP BY there is always one group.
struct Groups {
    keys: Vec<ValueMap>,
    aggs: Vec<AggState>,
    gids: Vec<u32>,
}

impl Groups {
    fn new(plan: &Plan) -> Self {
        let mut groups = Groups {
            keys: plan.key_maps(),
            aggs: plan.agg_states(),
            gids: Vec::new(),
        };
        groups.resize();
        groups
    }

    fn len(&self) -> usize {
        self.keys.last().map_or(1, |k| k.map.pairs.len())
    }

    fn resize(&mut self) {
        let len = self.len();
        for agg in &mut self.aggs {
            match agg {
                AggState::Plain(_, col) => col.resize_empty(len),
                AggState::Distinct(_, counts) => counts.resize(len, 0),
            }
        }
    }

    fn ingest(&mut self, batch: &ColumnBatch, sel: &[usize]) {
        if sel.is_empty() {
            return;
        }
        let mut gids = std::mem::take(&mut self.gids);
        number_groups(&mut self.keys, batch, sel, &mut gids);
        self.resize();
        for agg in &mut self.aggs {
            agg.ingest(batch, sel, &gids);
        }
        self.gids = gids;
    }

    /// Like `ingest` for each page in turn. Every aggregate takes the rows in scan order, so each
    /// of them can have its own worker. The keys of all pages merge `together` or one after another.
    fn ingest_pages(&mut self, pool: &ParallelPool, pages: &mut [NumberedPage], together: bool) {
        if together {
            let keys: Vec<&[ValueMap]> = pages.iter().map(|page| &page.keys[..]).collect();
            let ids = self.merge_all_keys(pool, &keys);
            let pages: Vec<_> = pages.iter_mut().zip(&ids).map(Mutex::new).collect();
            pool.execute_each(&pages, |page| {
                let (page, ids) = &mut *page.lock().unwrap_or_else(|e| e.into_inner());
                page.gids.iter_mut().for_each(|gid| *gid = ids[*gid as usize]);
            });
        } else {
            for page in pages.iter_mut().filter(|p| !p.sel.is_empty()) {
                let ids = self.merge_keys(&page.keys);
                page.gids.iter_mut().for_each(|gid| *gid = ids[*gid as usize]);
            }
        }
        self.resize();
        let aggs: Vec<_> = self.aggs.iter_mut().map(Mutex::new).collect();
        pool.execute_each(&aggs, |agg| {
            let mut agg = agg.lock().unwrap_or_else(|e| e.into_inner());
            for page in pages.iter().filter(|p| !p.sel.is_empty()) {
                agg.ingest(&page.batch, &page.sel, &page.gids);
            }
        });
    }

    /// Adds the groups of later rows. Returns the new number of each of them.
    fn merge_keys(&mut self, keys: &[ValueMap]) -> Vec<u32> {
        let mut gids = vec![0u32];
        for (k, (key, other_key)) in self.keys.iter_mut().zip(keys).enumerate() {
            if k == 0 {
                key.index_codes(std::iter::once(other_key));
            }
            gids = key.merge(other_key, &gids).map(|(id, _)| id).collect();
        }
        gids
    }

    /// Adds groups from later rows.
    fn merge(&mut self, other: Groups) {
        if !self.keys.is_empty() && self.len() == 0 {
            *self = other;
            return;
        }
        let gids = self.merge_keys(&other.keys);
        self.resize();
        for (agg, other_agg) in self.aggs.iter_mut().zip(&other.aggs) {
            agg.merge(other_agg, &gids);
        }
    }

    /// `merge_keys` of all `parts`, on all workers.
    fn merge_all_keys(&mut self, pool: &ParallelPool, parts: &[&[ValueMap]]) -> Vec<Vec<u32>> {
        let mut gids = vec![vec![0u32]; parts.len() + 1];
        for (k, key) in self.keys.iter_mut().enumerate() {
            if k == 0 {
                let old = key.map.pairs.len() as u32;
                let others: Vec<&ValueMap> = parts.iter().map(|part| &part[0]).collect();
                if let Some(ids) = key.merge_all_codes(pool, &others) {
                    gids = std::iter::once((0..old).collect()).chain(ids).collect();
                    continue;
                }
            }
            // The old groups come first, so they keep their numbers.
            let empty = ValueMap::with_buffers(key.slot, &key.map.buffers);
            let old = std::mem::replace(key, empty);
            let others: Vec<&ValueMap> = std::iter::once(&old).chain(parts.iter().map(|part| &part[k])).collect();
            gids = key.merge_all(pool, &others, &gids);
        }
        gids.remove(0);
        gids
    }

    /// `merge` of all `parts` into empty groups, on all workers. The DISTINCT values stay in the parts,
    /// so no rows can follow.
    fn merge_all(&mut self, pool: &ParallelPool, parts: &[Groups]) {
        let keys: Vec<&[ValueMap]> = parts.iter().map(|part| &part.keys[..]).collect();
        let gids = self.merge_all_keys(pool, &keys);
        self.resize();
        // The values of one DISTINCT keep all workers busy. The other aggregates get a worker each.
        let mut aggs = Vec::new();
        for (a, agg) in self.aggs.iter_mut().enumerate() {
            let AggState::Distinct(values, counts) = agg else {
                aggs.push((a, Mutex::new(agg)));
                continue;
            };
            let others: Vec<&ValueMap> = (parts.iter())
                .filter_map(|part| if let AggState::Distinct(values, _) = &part.aggs[a] { Some(values) } else { None })
                .collect();
            // The merge of codes would copy the texts.
            let codes = counts.len() == 1 && !others.iter().any(|values| values.is_text);
            if codes && values.merge_all_codes(pool, &others).is_some() {
                counts[0] = values.map.pairs.len() as i64;
            } else {
                count_distinct(pool, &others, &gids, counts);
            }
        }
        pool.execute_each(&aggs, |(a, agg)| {
            let mut agg = agg.lock().unwrap_or_else(|e| e.into_inner());
            for (part, gids) in parts.iter().zip(&gids) {
                agg.merge(&part.aggs[*a], gids);
            }
        });
    }

    fn mem_bytes(&self) -> usize {
        let keys: usize = self.keys.iter().map(ValueMap::mem_bytes).sum();
        keys + self.aggs.iter().map(|agg| agg.mem_bytes(self.len())).sum::<usize>()
    }

    /// A hash of the keys of each group, which does not depend on the numbers in this map.
    fn hashes(&self) -> Vec<u64> {
        let mut hashes = vec![0u64];
        for key in &self.keys {
            let hash = |pair: &Pair| {
                let code = if key.is_text && !pair.null { key.texts.hash(pair.code as usize) } else { pair.code as u64 };
                splitmix64(code ^ splitmix64(hashes[pair.prev as usize] ^ pair.null as u64))
            };
            hashes = key.map.pairs.iter().map(hash).collect();
        }
        hashes
    }

    /// Whether group `gid` has the same keys as group `other_gid` of `other`.
    fn same_keys(&self, gid: u32, other: &Groups, other_gid: u32) -> bool {
        let (mut id, mut other_id) = (gid as usize, other_gid as usize);
        self.keys.iter().zip(&other.keys).rev().all(|(key, other_key)| {
            let (pair, other_pair) = (&key.map.pairs[id], &other_key.map.pairs[other_id]);
            (id, other_id) = (pair.prev as usize, other_pair.prev as usize);
            pair.null == other_pair.null
                && (pair.null
                    || if key.is_text {
                        key.texts.key(pair.code as usize) == other_key.texts.key(other_pair.code as usize)
                    } else {
                        pair.code == other_pair.code
                    })
        })
    }

    /// Code of group `gid` in key column `key`.
    fn key_code(&self, key: usize, gid: usize) -> Option<i64> {
        let mut id = gid;
        for later in self.keys[key + 1..].iter().rev() {
            id = later.map.pairs[id].prev as usize;
        }
        let pair = self.keys[key].map.pairs[id];
        (!pair.null).then_some(pair.code)
    }

    /// Value number `slot` of a group, counting the keys first and then the aggregates.
    fn value(&self, slot: usize, gid: usize) -> Value {
        match self.keys.get(slot) {
            Some(key) => match self.key_code(slot, gid) {
                None => Value::Null,
                Some(code) if key.is_text => Value::Text(key.texts.key(code as usize).to_owned()),
                Some(0) if key.is_real => {
                    let zeros = self.keys.last().map_or(&[][..], |last| &last.negative_zeros);
                    let negative = zeros.binary_search(&(gid as u32, slot)).is_ok();
                    Value::Real(if negative { -0.0 } else { 0.0 })
                }
                Some(code) if key.is_real => Value::Real(f64::from_bits(code as u64)),
                Some(code) => Value::Integer(code),
            },
            None => self.aggs[slot - self.keys.len()].value(gid),
        }
    }
}

/// A group of `Merged`, as the number of its share and its number there.
type Gid = (u32, u32);

/// Groups whose keys have hashes in one range.
struct Share {
    /// The first part with each group, and its number there. They ascend.
    firsts: Vec<Gid>,
    aggs: Vec<AggState>,
}

/// The groups of all parts. The keys stay in the parts.
struct Merged {
    parts: Vec<Groups>,
    /// Empty if there is one part, whose aggregates are those of the query.
    shares: Vec<Share>,
}

impl Merged {
    fn one(groups: Groups) -> Self {
        Merged { parts: vec![groups], shares: Vec::new() }
    }

    /// Merges parts with GROUP BY and no DISTINCT. Each worker takes the groups of one share from
    /// all parts, in the order of the parts.
    fn new(plan: &Plan, pool: &ParallelPool, mut parts: Vec<Groups>) -> Self {
        let count = (pool.worker_count() * SHARES_PER_WORKER).next_power_of_two();
        // The low bits choose the slot, so the high ones choose the share.
        let split = pool.execute_each(&parts, |part| {
            let mut by_share = share_lists(part.len(), count);
            for (id, hash) in part.hashes().into_iter().enumerate() {
                by_share[(hash >> 32) as usize % count].push((hash, id as u32));
            }
            by_share
        });
        let shares: Vec<usize> = (0..count).collect();
        let shares = pool.execute_each(&shares, |&share| {
            let most: usize = split.iter().map(|by_share| by_share[share].len()).sum();
            let mut slots = PairMap::slots_for(most);
            let mask = slots.len() - 1;
            let mut firsts: Vec<(u64, Gid)> = Vec::with_capacity(most);
            let ids: Vec<Vec<(u32, u32)>> = split.iter().enumerate().map(|(part, by_share)| {
                let number = |&(hash, id): &(u64, u32)| {
                    let mut i = hash as usize & mask;
                    loop {
                        if slots[i] == EMPTY {
                            slots[i] = firsts.len() as u32;
                            firsts.push((hash, (part as u32, id)));
                            return (id, slots[i]);
                        }
                        let (other, (first_part, first_id)) = firsts[slots[i] as usize];
                        if other == hash && parts[first_part as usize].same_keys(first_id, &parts[part], id) {
                            return (id, slots[i]);
                        }
                        i = (i + 1) & mask;
                    }
                };
                by_share[share].iter().map(number).collect()
            }).collect();
            let mut aggs = plan.agg_states();
            for (a, agg) in aggs.iter_mut().enumerate() {
                let AggState::Plain(_, col) = agg else { continue };
                col.resize_empty(firsts.len());
                for (part, ids) in parts.iter().zip(&ids) {
                    if let AggState::Plain(_, from) = &part.aggs[a] {
                        col.merge_rows(from, ids.iter().map(|&(from, to)| (from as usize, to as usize)));
                    }
                }
            }
            Share { firsts: firsts.into_iter().map(|(_, first)| first).collect(), aggs }
        });
        // Only the keys are read from now on.
        for part in &mut parts {
            part.aggs.clear();
            part.keys.iter_mut().for_each(|key| key.map.give_index());
        }
        // A part without rows, or with only NULLs in a key, does not know the type of the key.
        for k in 0..plan.keys.len() {
            let is_text = parts.iter().any(|part| part.keys[k].is_text);
            let is_real = parts.iter().any(|part| part.keys[k].is_real);
            parts.iter_mut().for_each(|part| (part.keys[k].is_text, part.keys[k].is_real) = (is_text, is_real));
        }
        Merged { parts, shares }
    }

    /// Number of groups in each share.
    fn lens(&self) -> Vec<usize> {
        match &self.shares[..] {
            [] => vec![self.parts[0].len()],
            shares => shares.iter().map(|share| share.firsts.len()).collect(),
        }
    }

    /// The first part with a group, and its number there. This order is the one of the first rows.
    fn first(&self, (share, id): Gid) -> Gid {
        self.shares.get(share as usize).map_or((0, id), |share| share.firsts[id as usize])
    }

    /// Sorts by `first`, with a place for each group of each part instead of comparisons.
    fn sort_by_first(&self, gids: &mut Vec<Gid>) {
        let mut starts = Vec::with_capacity(self.parts.len());
        let mut len = 0;
        for part in &self.parts {
            starts.push(len);
            len += part.len();
        }
        let mut places: Vec<Option<Gid>> = vec![None; len];
        for &gid in &*gids {
            let (part, id) = self.first(gid);
            places[starts[part as usize] + id as usize] = Some(gid);
        }
        gids.clear();
        gids.extend(places.into_iter().flatten());
    }

    fn overflowed(&self) -> bool {
        let overflowed = |agg: &AggState| matches!(agg, AggState::Plain(_, col) if col.overflowed());
        match &self.shares[..] {
            [] => self.parts[0].aggs.iter().any(overflowed),
            shares => shares.iter().flat_map(|share| &share.aggs).any(overflowed),
        }
    }

    fn mem_bytes(&self) -> usize {
        let shares = self.shares.iter().map(|share| {
            let aggs = share.aggs.iter().map(|agg| agg.mem_bytes(share.firsts.len()));
            share.firsts.len() * std::mem::size_of::<Gid>() + aggs.sum::<usize>()
        });
        self.parts.iter().map(Groups::mem_bytes).sum::<usize>() + shares.sum::<usize>()
    }

    /// Value number `slot` of a group, counting the keys first and then the aggregates.
    fn value(&self, slot: usize, gid: Gid) -> Value {
        let agg = slot.checked_sub(self.parts[0].keys.len());
        if let (Some(agg), Some(share)) = (agg, self.shares.get(gid.0 as usize)) {
            return share.aggs[agg].value(gid.1 as usize);
        }
        let (part, id) = self.first(gid);
        self.parts[part as usize].value(slot, id as usize)
    }

    fn is_integer_key(&self, slot: usize) -> bool {
        self.parts[0].keys.get(slot).is_some_and(|key| !key.is_text && !key.is_real)
    }

    /// The counts of the groups of a share, if value number `slot` is a count.
    #[inline]
    fn counts(&self, slot: usize, share: u32) -> Option<&[i64]> {
        let aggs = self.shares.get(share as usize).map_or(&self.parts[0].aggs, |share| &share.aggs);
        match aggs.get(slot.wrapping_sub(self.parts[0].keys.len())) {
            Some(AggState::Plain(_, VecAggCol::Count(counts))) => Some(counts),
            _ => None,
        }
    }

    #[inline]
    fn key_code(&self, slot: usize, gid: Gid) -> Option<i64> {
        let (part, id) = self.first(gid);
        self.parts[part as usize].key_code(slot, id as usize)
    }

    /// `Value::sql_cmp` of two groups on one value.
    fn cmp(&self, slot: usize, a: Gid, b: Gid) -> Ordering {
        let code = |gid| (&self.parts[self.first(gid).0 as usize].keys[slot], self.key_code(slot, gid));
        let keys = &self.parts[0].keys;
        // Without a `Value` for each count.
        if let (Some(x), Some(y)) = (self.counts(slot, a.0), self.counts(slot, b.0)) {
            return x[a.1 as usize].cmp(&y[b.1 as usize]);
        }
        match keys.get(slot) {
            Some(key) if key.is_text => {
                let text = |gid| {
                    let (key, code) = code(gid);
                    code.map(|code| key.texts.key(code as usize))
                };
                text(a).cmp(&text(b))
            }
            Some(key) if !key.is_real => self.key_code(slot, a).cmp(&self.key_code(slot, b)),
            _ => self.value(slot, a).sql_cmp(&self.value(slot, b)),
        }
    }
}

// ============================================================================
// Execution
// ============================================================================

impl Database {
    /// Adds the rows of all `pages` to `groups`. One worker takes each page, and then one each
    /// aggregate, which gets the rows in the order of the pages.
    #[allow(clippy::too_many_arguments)]
    fn group_in_order<P: Sync>(
        &self,
        plan: &Plan,
        groups: &mut Groups,
        groups_held: &mut Held,
        what: &str,
        pages: &[P],
        workers: usize,
        page_bytes: &dyn Fn(&P) -> usize,
        load: impl Fn(&P) -> Result<(ColumnBatch, Vec<usize>)> + Sync,
    ) -> Result<()> {
        let read_ahead = self.memory.share(READ_AHEAD_BYTES);
        let number = |page: &P| -> Result<NumberedPage> {
            let (mut batch, sel) = load(page)?;
            let (mut keys, mut gids) = (plan.key_maps(), plan.buffers.take(sel.len()));
            number_groups(&mut keys, &batch, &sel, &mut gids);
            for (slot, column) in batch.columns.iter_mut().enumerate() {
                if !plan.aggs.iter().any(|agg| agg.reads(slot)) {
                    plan.buffers.give_columns([column.take()]);
                }
            }
            Ok(NumberedPage { batch, sel, keys, gids })
        };
        let mut pages_held = self.memory.hold();
        let mut rest = pages;
        while !rest.is_empty() {
            let mut bytes = 0;
            let fits = rest.iter().take(workers * PAGES_PER_WORKER).take_while(|page| {
                bytes += page_bytes(page);
                bytes <= read_ahead
            });
            let (window, tail) = rest.split_at(fits.count().max(1));
            rest = tail;
            pages_held.set(what, || window.iter().map(page_bytes).sum())?;
            let numbered: Result<Vec<_>> = self.pool.execute_each(window, number).into_iter().collect();
            let mut numbered = numbered?;
            let new = key_entries(numbered.iter().map(|page| &page.keys[..]));
            let old = key_entries([&groups.keys[..]]);
            // The merge of all visits the old groups again.
            let mut merge_held = self.memory.hold();
            let together = new >= MERGE_TOGETHER
                && old <= 4 * new
                && merge_held.add(what, || (old + new) * MERGE_ENTRY_BYTES).is_ok();
            groups.ingest_pages(&self.pool, &mut numbered, together);
            drop(merge_held);
            for page in numbered {
                plan.give(page.batch, page.sel);
                plan.buffers.give(page.gids);
            }
            groups_held.set(what, || groups.mem_bytes())?;
        }
        Ok(())
    }

    fn aggregate(
        &mut self,
        plan: &Plan,
        where_clause: Option<&Expr>,
    ) -> Result<(Merged, ScanMetrics)> {
        let schema = plan.schema;
        let idx = self
            .find_table_idx(&schema.name)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", schema.name)))?;
        let (pages, mut metrics) = pages_to_scan(&self.catalog.tables[idx].pages, schema, where_clause);
        metrics.pages_scanned = pages.len();

        let what = format!("GROUP BY on '{}'", schema.name);
        let page_bytes = |page: &PageMeta| column_bytes(page, schema, &plan.needed, plan.computed.len());
        let load = |reader: &mut PageReader, page: &PageMeta| -> Result<(ColumnBatch, Vec<usize>)> {
            let mut batch = reader.batch(schema, page, &plan.needed, false)?;
            let sel = plan.prepare(&mut batch, &page.deleted_slots)?;
            Ok((batch, sel))
        };
        let rounding = plan.rounding(self, &pages);
        let (path, cache, memory) = (&self.path, &self.cache, &self.memory);
        let largest = || pages.iter().map(|p| page_bytes(p)).max().unwrap_or(0);
        let rows: usize = pages.iter().map(|p| p.row_count as usize).sum();
        let workers = if pages.len() >= 4 || rows >= 16_384 {
            memory.workers(self.pool.worker_count().min(pages.len()), largest)
        } else {
            1
        };
        metrics.parallel_workers = workers;

        let hot = self.hot_buffers.get(&schema.name.to_ascii_lowercase());
        let ingest_hot = |groups: &mut Groups| -> Result<()> {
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
                groups.ingest(&batch, &sel);
            }
            Ok(())
        };

        let in_order = |groups: &mut Groups, groups_held: &mut Held, pages: &[&Shared<PageMeta>]| {
            let load = |page: &&Shared<PageMeta>| load(&mut PageReader::new(path, cache), page);
            self.group_in_order(plan, groups, groups_held, &what, pages, workers, &|page| page_bytes(page), load)
        };

        let mut groups = Groups::new(plan);
        let mut groups_held = memory.hold();
        if workers == 1 {
            let mut page_held = memory.hold();
            let mut reader = PageReader::new(path, cache);
            for page in &pages {
                page_held.set(&what, || page_bytes(page))?;
                let (batch, sel) = load(&mut reader, page)?;
                groups.ingest(&batch, &sel);
                plan.give(batch, sel);
                groups_held.set(&what, || groups.mem_bytes())?;
            }
        } else if let Rounding::NoneIfWhole(whole) = &rounding {
            // The first page with a value that is not whole after all. The workers find it themselves
            // if the cache does not have the pages.
            let reader = PageReader::new(path, cache);
            let known = pages.iter().position(|page| whole.iter().any(|&slot| reader.has_fraction(page, slot)));
            // Too few pages before it leave workers without one.
            let end = known.map_or(pages.len(), |at| if at < workers { 0 } else { at });
            let fraction = AtomicUsize::new(end);
            let by_shares = !plan.keys.is_empty() && plan.aggs.iter().all(|agg| matches!(agg, AggPlan::Plain(_)));
            let shard_len = end.div_ceil(workers).max(1);
            let starts: Vec<usize> = (0..end).step_by(shard_len).collect();
            let runs = Runs::new(starts.iter().map(|&start| start..(start + shard_len).min(end)).collect());
            let parts = self
                .pool
                .execute_indexed(&starts, |run, _| -> std::result::Result<Vec<Part>, (usize, Error)> {
                    let (mut parts, mut run) = (Vec::new(), Some(run));
                    let mut page_held = memory.hold();
                    let mut reader = PageReader::new(path, cache);
                    while let Some(own) = run {
                        let (mut part, mut rows, mut held) = (Groups::new(plan), 0, memory.hold());
                        let mut first = None;
                        while let Some(at) = runs.next(own) {
                            let page = pages[at];
                            let mut add = || -> Result<()> {
                                page_held.set(&what, || page_bytes(page))?;
                                let (batch, sel) = load(&mut reader, page)?;
                                if !are_whole(&batch, &sel, whole) {
                                    fraction.fetch_min(at, Relaxed);
                                    runs.stop_at(at);
                                    return Ok(());
                                }
                                part.ingest(&batch, &sel);
                                rows += sel.len();
                                plan.give(batch, sel);
                                held.set(&what, || part.mem_bytes())
                            };
                            add().map_err(|err| (at, err))?;
                            let first_page = *first.get_or_insert(at);
                            if by_shares && part.len() >= PART_GROUPS && part.len() > rows / 2 {
                                let full = std::mem::replace(&mut part, Groups::new(plan));
                                parts.push((first_page, full, std::mem::replace(&mut held, memory.hold())));
                                (rows, first) = (0, None);
                            }
                        }
                        if let Some(first) = first {
                            parts.push((first, part, held));
                        }
                        run = runs.split();
                    }
                    Ok(parts)
                });
            let (mut found, mut failed): (Vec<Part>, Vec<(usize, Error)>) = (Vec::new(), Vec::new());
            for part in parts {
                match part {
                    Ok(parts) => found.extend(parts),
                    Err(err) => failed.push(err),
                }
            }
            let mut fraction = fraction.into_inner();
            // The pages in order need less memory than a part for each worker.
            if !whole.is_empty() && !failed.is_empty() {
                (found, failed, fraction) = (Vec::new(), Vec::new(), 0);
            }
            // The first page that fails decides the message, on any number of workers.
            if let Some((_, err)) = failed.into_iter().min_by_key(|&(page, _)| page) {
                return Err(err);
            }
            // The sums of the pages before a fraction are exact. The others follow in order.
            found.retain(|&(page, ..)| page < fraction);
            // Groups are in the order of their first row.
            found.sort_unstable_by_key(|&(page, ..)| page);
            let parts: Vec<(Groups, Held)> = found.into_iter().map(|(_, part, held)| (part, held)).collect();
            let distinct = |agg: &AggState| if let AggState::Distinct(values, _) = agg { values.map.pairs.len() } else { 0 };
            let entries = key_entries(parts.iter().map(|(part, _)| &part.keys[..]))
                + parts.iter().flat_map(|(part, _)| &part.aggs).map(distinct).sum::<usize>();
            let mut merge_held = memory.hold();
            let fits = merge_held.add(&what, || entries * MERGE_ENTRY_BYTES).is_ok();
            let together = entries >= MERGE_TOGETHER && fits;
            let before = if together && fraction == pages.len() {
                let (mut parts, held): (Vec<Groups>, Vec<Held>) = parts.into_iter().unzip();
                if hot.is_some_and(|hot| hot.len() > 0) {
                    let mut part = Groups::new(plan);
                    ingest_hot(&mut part)?;
                    parts.push(part);
                }
                let merged = if by_shares {
                    Merged::new(plan, &self.pool, parts)
                } else {
                    groups.merge_all(&self.pool, &parts);
                    Merged::one(groups)
                };
                drop((merge_held, held));
                groups_held.set(&what, || merged.mem_bytes())?;
                return Ok((merged, metrics));
            } else if together && plan.aggs.iter().all(|agg| matches!(agg, AggPlan::Plain(_))) {
                let (parts, _held): (Vec<Groups>, Vec<Held>) = parts.into_iter().unzip();
                groups.merge_all(&self.pool, &parts);
                groups_held.set(&what, || groups.mem_bytes())
            } else {
                merge_held.shrink_to(0);
                for (part, held) in parts {
                    groups.merge(part);
                    groups_held.absorb(held);
                }
                Ok(())
            };
            drop(merge_held);
            match before.and_then(|()| in_order(&mut groups, &mut groups_held, &pages[fraction..])) {
                // All pages in order need less memory.
                Err(Error::MemoryLimit(_)) if fraction > 0 && fraction < pages.len() => {
                    groups = Groups::new(plan);
                    groups_held.shrink_to(0);
                    in_order(&mut groups, &mut groups_held, &pages)?;
                }
                other => other?,
            }
        } else {
            in_order(&mut groups, &mut groups_held, &pages)?;
        }

        ingest_hot(&mut groups)?;
        groups_held.set(&what, || groups.mem_bytes())?;
        Ok((Merged::one(groups), metrics))
    }
}

/// Groups of some pages in a row, with the number of the first one.
type Part = (usize, Groups, Held);

/// Runs of pages, one for each worker. Pages differ in the time they take, so a worker without pages
/// takes the second half of the longest run that is left.
struct Runs(Mutex<Vec<Range<usize>>>);

impl Runs {
    fn new(runs: Vec<Range<usize>>) -> Self {
        Runs(Mutex::new(runs))
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Range<usize>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The next page of run `run`.
    fn next(&self, run: usize) -> Option<usize> {
        self.lock()[run].next()
    }

    /// Leaves out page `page` and all later ones.
    fn stop_at(&self, page: usize) {
        for run in self.lock().iter_mut() {
            run.end = run.end.min(page.max(run.start));
        }
    }

    /// Splits the longest run and returns the number of the new one, or `None` if no page is left.
    fn split(&self) -> Option<usize> {
        let mut runs = self.lock();
        let longest = runs.iter_mut().max_by_key(|run| run.len()).filter(|run| run.start < run.end)?;
        let half = longest.start + longest.len() / 2;
        let new = half..std::mem::replace(&mut longest.end, half);
        runs.push(new);
        Some(runs.len() - 1)
    }
}

fn key_entries<'k>(parts: impl IntoIterator<Item = &'k [ValueMap]>) -> usize {
    parts.into_iter().flatten().map(|key| key.map.pairs.len()).sum()
}

/// An output or sort column: a value of the group, or an expression over them for every group.
enum Output {
    Slot(usize),
    /// An INTEGER value of the group plus a number, in range for every group.
    Shifted(usize, i64),
    /// For each share.
    Values(Vec<Vec<Value>>),
}

impl Output {
    fn value(&self, groups: &Merged, gid: Gid) -> Value {
        match self {
            Output::Slot(slot) => groups.value(*slot, gid),
            Output::Shifted(slot, n) => match groups.value(*slot, gid) {
                Value::Integer(v) => Value::Integer(v + n),
                other => other,
            },
            Output::Values(values) => values[gid.0 as usize][gid.1 as usize].clone(),
        }
    }
}

/// `column + n` or `column - n` with an integer `n`.
fn column_plus(expr: &Expr) -> Option<(&Expr, i64)> {
    let Expr::Binary { left, op, right } = expr else { return None };
    match (&**left, op, &**right) {
        (Expr::Column { .. }, BinOp::Add, Expr::Literal(Value::Integer(n))) => Some((left, *n)),
        (Expr::Column { .. }, BinOp::Sub, Expr::Literal(Value::Integer(n))) => Some((left, n.checked_neg()?)),
        _ => None,
    }
}

/// Whether the sum of an INTEGER column has no rounding as `f64`, in whatever order it adds up.
pub(crate) fn adds_exactly(db: &Database, schema: &TableSchema, col: usize) -> bool {
    let Some(table) = db.find_table_idx(&schema.name) else { return false };
    let pages: Vec<_> = db.catalog.tables[table].pages.iter().collect();
    Plan::new(db, schema).largest_sum(db, &pages, col).is_some_and(|sum| sum <= EXACT_F64)
}

/// Runs a single-table aggregate, or returns `None` if the row path has to.
pub(crate) fn try_aggregate(
    db: &mut Database,
    sel: &SelectStmt,
    schema: &TableSchema,
    alias: &str,
) -> Result<Option<(Vec<String>, Vec<Vec<Value>>, String)>> {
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
) -> Result<Option<(Vec<String>, Vec<Vec<Value>>, String)>> {
    let mut plan = Plan::new(db, schema);
    if !sel.joins.is_empty() || !plan.set_filter(db, sel, alias)? {
        return Ok(None);
    }
    let names = EvalSchema::from_single(alias, schema);
    let Some(compiled) = compile(db, &mut plan, sel, &names, alias)? else {
        return Ok(None);
    };
    let (groups, metrics) = db.aggregate(&plan, plan.filter.as_ref())?;
    let (labels, rows) = output(db, sel, &plan, compiled, &groups)?;
    let parallel = match metrics.parallel_workers {
        0 | 1 => String::new(),
        n => format!(" | PARALLEL (workers={})", n),
    };
    let text = format!(
        "COLUMNAR SCAN + HASH AGGREGATE '{}' (group_by={}){} | total_pages={} | pruned: zonemap={} bloom={} | scanned={} -> {} groups",
        schema.name,
        sel.group_by.len(),
        parallel,
        metrics.total_pages,
        metrics.pruned_by_zonemap,
        metrics.pruned_by_bloom,
        metrics.pages_scanned,
        rows.len()
    );
    Ok(Some((labels, rows, text)))
}

/// Runs the aggregates of `sel` over joined rows. `prepare` gets the finished plan and returns the
/// batches, the bytes of each, and what makes the columns of one. Needs a plan from
/// `Plan::for_join`. `None` if the row path has to run it.
#[allow(clippy::type_complexity)]
pub(crate) fn aggregate_join<B: Sync, L>(
    db: &Database,
    sel: &SelectStmt,
    mut plan: Plan,
    prepare: impl FnOnce(&Plan) -> Result<Option<(Vec<B>, usize, L)>>,
) -> Result<Option<(Vec<String>, Vec<Vec<Value>>)>>
where
    L: Fn(&B, &Plan) -> ColumnBatch + Sync,
{
    let Some(names) = plan.joined else { return Ok(None) };
    let Some(compiled) = compile(db, &mut plan, sel, names, "")? else {
        return Ok(None);
    };
    let Some((batches, batch_bytes, make)) = prepare(&plan)? else {
        return Ok(None);
    };
    let (mut groups, mut held) = (Groups::new(&plan), db.memory.hold());
    let workers = db.memory.workers(db.pool.worker_count(), || batch_bytes);
    let load = |rows: &B| {
        let mut batch = make(rows, &plan);
        let sel = plan.prepare(&mut batch, &[])?;
        Ok((batch, sel))
    };
    db.group_in_order(&plan, &mut groups, &mut held, "GROUP BY after JOIN", &batches, workers, &|_| batch_bytes, load)?;
    output(db, sel, &plan, compiled, &Merged::one(groups)).map(Some)
}

/// The columns that `aggregate_join` reads, or `None` if the row path has to run the query.
pub(crate) fn columns_after_join(
    db: &Database,
    sel: &SelectStmt,
    schema: &TableSchema,
    names: &EvalSchema,
    filter: Option<&Expr>,
) -> Result<Option<Vec<bool>>> {
    let Some(mut plan) = Plan::for_join(db, schema, names, filter)? else { return Ok(None) };
    Ok(compile(db, &mut plan, sel, names, "")?.map(|_| plan.needed))
}

/// The labels and rows of the result.
fn output(
    db: &Database,
    sel: &SelectStmt,
    plan: &Plan,
    (items, having, order): Compiled,
    groups: &Merged,
) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
    if groups.overflowed() {
        return Err(integer_overflow());
    }

    let lens = groups.lens();
    let len: usize = lens.iter().sum();
    // Groups that one worker takes at a time.
    let step = if len < MERGE_TOGETHER { usize::MAX } else { len.div_ceil(db.pool.worker_count()) };
    let ranges = lens.iter().enumerate().flat_map(|(share, &len)| {
        (0..len).step_by(step).map(move |start| (share as u32, start..start.saturating_add(step).min(len)))
    });
    let ranges: Vec<(u32, std::ops::Range<usize>)> = ranges.collect();

    let slots = plan.keys.len() + plan.aggs.len();
    let names: Vec<String> = (0..plan.keys.len())
        .map(|k| format!("k{}", k))
        .chain((0..plan.aggs.len()).map(|a| format!("a{}", a)))
        .collect();
    let group_schema = EvalSchema::from_names("", &names).with_now(plan.now);
    let output = |expr: &Expr| -> Result<Output> {
        if let Expr::Column { name, .. } = expr {
            if let Some(slot) = names.iter().position(|n| n == name) {
                return Ok(Output::Slot(slot));
            }
        }
        if let Some((Expr::Column { name, .. }, n)) = column_plus(expr) {
            if let Some(slot) = names.iter().position(|c| c == name) {
                let fits = |value| match value {
                    Value::Integer(v) => v.checked_add(n).is_some(),
                    v => v.is_null(),
                };
                let fit = if slot < plan.keys.len() {
                    let fits = |pair: &Pair| pair.null || pair.code.checked_add(n).is_some();
                    let mut keys = groups.parts.iter().map(|part| &part.keys[slot]);
                    keys.all(|key| !key.is_text && !key.is_real && key.map.pairs.iter().all(fits))
                } else {
                    let mut gids = lens.iter().enumerate().flat_map(|(share, &len)| (0..len).map(move |id| (share as u32, id as u32)));
                    gids.all(|gid| fits(groups.value(slot, gid)))
                };
                if fit {
                    return Ok(Output::Shifted(slot, n));
                }
            }
        }
        let mut used = vec![false; slots];
        mark_slots(expr, &names, &mut used);
        let evaluate = |(share, ids): &(u32, std::ops::Range<usize>)| -> Result<Vec<Value>> {
            let mut row = vec![Value::Null; slots];
            let values = ids.clone().map(|id| {
                for slot in (0..slots).filter(|&s| used[s]) {
                    row[slot] = groups.value(slot, (*share, id as u32));
                }
                eval_expr_ctx(expr, &group_schema, Some(&row), None, None)
            });
            values.collect()
        };
        let mut values: Vec<Vec<Value>> = vec![Vec::new(); lens.len()];
        for ((share, _), part) in ranges.iter().zip(db.pool.execute_each(&ranges, evaluate)) {
            values[*share as usize].append(&mut part?);
        }
        Ok(Output::Values(values))
    };
    let mut held = db.memory.hold();
    let mut output = |expr: &Expr| -> Result<Output> {
        let out = output(expr)?;
        held.add("The GROUP BY result", || match &out {
            Output::Slot(_) | Output::Shifted(..) => 0,
            Output::Values(values) => values.iter().map(|values| values_bytes(values)).sum(),
        })?;
        Ok(out)
    };

    // Fails if one of them is out of range, as its key would.
    plan.shifted.iter().try_for_each(|key| output(key).map(drop))?;

    let number = |expr| match column_and_literal(expr) {
        Some((name, op, literal @ (Value::Integer(_) | Value::Real(_)))) if is_comparison(op) => {
            Some((names.iter().position(|n| n == name)?, op, literal))
        }
        _ => None,
    };
    let compared = having.as_ref().and_then(number);
    let having = having.as_ref().filter(|_| compared.is_none()).map(&mut output).transpose()?;
    let keep = |gid: Gid| -> Result<bool> {
        if let Some((slot, op, literal)) = compared {
            let v = groups.value(slot, gid);
            return Ok(!v.is_null() && cmp_matches(op, &v, literal));
        }
        having.as_ref().map_or(Ok(true), |having| Ok(value_to_bool(having.value(groups, gid))? == Some(true)))
    };
    let items = items.iter().map(&mut output).collect::<Result<Vec<_>>>()?;
    let order = order
        .iter()
        .map(|(expr, asc)| Ok((output(expr)?, *asc)))
        .collect::<Result<Vec<_>>>()?;

    // Ties keep the order of the first rows, as the stable sort of the row path does.
    let by_key = |(key, asc): &(Output, bool), a: Gid, b: Gid| {
        let ord = match key {
            Output::Slot(slot) | Output::Shifted(slot, _) => groups.cmp(*slot, a, b),
            Output::Values(values) => {
                let value = |gid: Gid| &values[gid.0 as usize][gid.1 as usize];
                value(a).sql_cmp(value(b))
            }
        };
        if *asc { ord } else { ord.reverse() }
    };
    let by_order = |&a: &Gid, &b: &Gid| {
        let ord = order.iter().map(|key| by_key(key, a, b)).find(|ord| ord.is_ne());
        ord.unwrap_or_else(|| groups.first(a).cmp(&groups.first(b)))
    };
    // Moves the groups of `gids` that come before `last` to `kept`. It compares one key of all groups
    // at a time, so the CPU loads the keys of several groups at once.
    let keep_before = |gids: &mut Vec<Gid>, last: Gid, kept: &mut Vec<Gid>| {
        for key in &order {
            let mut tied = |gid: Gid, ord: Ordering| {
                if ord.is_lt() {
                    kept.push(gid);
                }
                ord.is_eq()
            };
            match key {
                (Output::Slot(slot) | Output::Shifted(slot, _), asc) if groups.is_integer_key(*slot) => {
                    let last = groups.key_code(*slot, last);
                    gids.retain(|&gid| {
                        let ord = groups.key_code(*slot, gid).cmp(&last);
                        tied(gid, if *asc { ord } else { ord.reverse() })
                    });
                }
                _ => gids.retain(|&gid| tied(gid, by_key(key, gid, last))),
            }
        }
        // `last` may be of another range, whose groups can have later first rows. Those of one range
        // ascend.
        let earlier = gids.partition_point(|&gid| groups.first(gid) < groups.first(last));
        kept.extend(gids.drain(..earlier));
        gids.clear();
    };
    let offset = sel.offset.unwrap_or(0);
    let most = sel.limit.map_or(usize::MAX, |limit| offset.saturating_add(limit).max(1));
    // Every worker leaves out the groups that are too late in its own ranges. Most of them are later
    // than the last one of an earlier cut, which takes one comparison.
    let cut = |gids: &mut Vec<Gid>| {
        if most < gids.len() {
            gids.select_nth_unstable_by(most - 1, by_order);
            gids.truncate(most);
        }
    };
    // The earliest `last` of all ranges. Enough groups come up to it, whatever range they are in.
    let earliest: Mutex<Option<Gid>> = Mutex::new(None);
    let first = |(share, ids): &(u32, std::ops::Range<usize>)| -> Result<Vec<Gid>> {
        let (mut kept, mut block) = (Vec::new(), Vec::new());
        // Most groups are later than `last` by a first key that is a count.
        let counts = match order.first() {
            Some((Output::Slot(slot) | Output::Shifted(slot, _), asc)) => groups.counts(*slot, *share).map(|counts| (counts, *asc)),
            _ => None,
        };
        let count = |(share, id): Gid| match order.first() {
            Some((Output::Slot(slot) | Output::Shifted(slot, _), _)) => groups.counts(*slot, share).map(|counts| counts[id as usize]),
            _ => None,
        };
        // The first blocks are small, since `last` leaves out most groups once it is there.
        let (mut start, mut size) = (ids.start, 64);
        while start < ids.end {
            let end = (start + size).min(ids.end);
            let last = *earliest.lock().unwrap_or_else(|e| e.into_inner());
            let limit = last.and_then(count);
            for id in start..end {
                let gid = (*share, id as u32);
                let late = match (counts, limit) {
                    (Some((counts, true)), Some(limit)) => counts[id] > limit,
                    (Some((counts, false)), Some(limit)) => counts[id] < limit,
                    _ => false,
                };
                if keep(gid)? && !late {
                    block.push(gid);
                }
            }
            (start, size) = (end, (size * 2).min(1024));
            match last {
                Some(last) => keep_before(&mut block, last, &mut kept),
                None => kept.append(&mut block),
            }
            if kept.len() >= most.saturating_mul(2).max(64) {
                cut(&mut kept);
                if let Some(&last) = kept.get(most - 1) {
                    let mut earliest = earliest.lock().unwrap_or_else(|e| e.into_inner());
                    if earliest.is_none_or(|old| by_order(&last, &old).is_lt()) {
                        *earliest = Some(last);
                    }
                }
            }
        }
        cut(&mut kept);
        Ok(kept)
    };
    let mut gids = db.pool.execute_each(&ranges, first).into_iter().collect::<Result<Vec<_>>>()?.concat();
    cut(&mut gids);
    if !order.is_empty() || most < len {
        gids.sort_unstable_by(by_order);
    } else if lens.len() > 1 {
        groups.sort_by_first(&mut gids);
    }
    let start = offset.min(gids.len());
    let end = sel.limit.map_or(gids.len(), |limit| start.saturating_add(limit).min(gids.len()));
    let mut rows = Vec::with_capacity(end - start);
    for &gid in &gids[start..end] {
        let row: Vec<Value> = items.iter().map(|item| item.value(groups, gid)).collect();
        held.add("The GROUP BY result", || values_bytes(&row) + ALLOC_BYTES)?;
        rows.push(row);
    }

    let labels = sel.items.iter().filter_map(|item| match item {
        SelectItem::Expr { expr, alias } => {
            Some(alias.clone().unwrap_or_else(|| default_expr_label(expr)))
        }
        SelectItem::Wildcard(_) => None,
    });
    Ok((labels.collect(), rows))
}

fn mark_slots(expr: &Expr, names: &[String], used: &mut [bool]) {
    if let Expr::Column { name, .. } = expr {
        if let Some(slot) = names.iter().position(|n| n == name) {
            used[slot] = true;
        }
    }
    map_children(expr, &mut |e| {
        mark_slots(e, names, used);
        Some(e.clone())
    });
}

type Compiled = (Vec<Expr>, Option<Expr>, Vec<(Expr, bool)>);

/// Fills `plan` and returns the SELECT list, HAVING and ORDER BY over the groups.
fn compile(
    db: &Database,
    plan: &mut Plan,
    sel: &SelectStmt,
    names: &EvalSchema,
    alias: &str,
) -> Result<Option<Compiled>> {
    if sel.distinct {
        return Ok(None);
    }
    let mut keys = Vec::with_capacity(sel.group_by.len());
    for expr in &sel.group_by {
        let resolved = substitute_select_aliases(expr, &sel.items, names, false)?;
        let Some(key) = plan.canonical(&resolved, alias) else { return Ok(None) };
        keys.push(key);
    }
    let names_of_keys: Vec<String> = keys.iter().map(|key| format!("{:?}", key)).collect();
    let is_shifted = |key: &Expr| {
        let is_int = |col| static_type(col, plan.schema) == Some(ColumnType::Integer);
        column_plus(key).is_some_and(|(col, _)| is_int(col) && names_of_keys.contains(&format!("{:?}", col)))
    };
    let (shifted, keys): (Vec<Expr>, Vec<Expr>) = keys.into_iter().partition(is_shifted);
    for key in keys {
        let Some((slot, t)) = plan.slot(&key) else { return Ok(None) };
        if t == ColumnType::Blob {
            return Ok(None);
        }
        plan.keys.push(slot);
        plan.key_names.push(format!("{:?}", key));
    }
    for key in &shifted {
        let of_group = |e: &Expr| match e {
            Expr::Column { .. } => {
                let name = format!("{:?}", e);
                Some(column(format!("k{}", plan.key_names.iter().position(|k| *k == name)?)))
            }
            _ => Some(e.clone()),
        };
        let Some(key) = map_children(key, &mut |e| of_group(e)) else { return Ok(None) };
        plan.shifted.push(key);
    }

    let mut items = Vec::with_capacity(sel.items.len());
    for item in &sel.items {
        let SelectItem::Expr { expr, .. } = item else {
            return Ok(None);
        };
        // With many groups the extra expression per group costs more than a computed column.
        let shared = if plan.keys.is_empty() { plan.share_sums(db, expr, alias) } else { None };
        let Some(expr) = plan.over_groups(shared.as_ref().unwrap_or(expr), alias) else {
            return Ok(None);
        };
        items.push(expr);
    }
    let alias_items = items_over_groups(&sel.items, &sel.group_by, names)?;
    let mut over_groups = |expr: &Expr| -> Result<Option<Expr>> {
        let resolved = substitute_select_aliases(expr, &alias_items, names, true)?;
        Ok(plan.over_groups(&resolved, alias))
    };
    let having = match &sel.having {
        None => None,
        Some(expr) => match over_groups(expr)? {
            None => return Ok(None),
            some => some,
        },
    };
    let mut order = Vec::with_capacity(sel.order_by.len());
    for (expr, asc) in &sel.order_by {
        let item = numbered_column(expr).or_else(|| named_column(expr, item_names(&sel.items)));
        let resolved = match item {
            Some(pos) => items[pos].clone(),
            None => match over_groups(expr)? {
                Some(expr) => expr,
                None => return Ok(None),
            },
        };
        order.push((resolved, *asc));
    }
    Ok(Some((items, having, order)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DbOptions;

    #[test]
    fn runs_stop_before_a_page_and_keep_all_earlier_ones() {
        for stop in 0..=12 {
            let runs = Runs::new(vec![0..4, 4..8, 8..12]);
            let mut taken = vec![runs.next(1).unwrap(), runs.next(2).unwrap()];
            runs.stop_at(stop);
            runs.stop_at(12);
            let mut run = Some(0);
            while let Some(own) = run {
                taken.extend(runs.next(own));
                run = runs.split();
            }
            let count = runs.lock().len();
            for own in 0..count {
                taken.extend(std::iter::from_fn(|| runs.next(own)));
            }
            taken.sort_unstable();
            let want: Vec<usize> = (0..12).filter(|&page| page < stop || page == 4 || page == 8).collect();
            assert_eq!(taken, want, "stop at {stop}");
        }
    }

    #[test]
    fn entries_with_one_hash_keep_their_own_numbers() {
        let parts = [vec![7, 3, 9], vec![], vec![3, 8, 7]];
        let lens = parts.each_ref().map(Vec::len);
        let same = |(p, i): (usize, usize), (q, j): (usize, usize)| parts[p][i] == parts[q][j];
        let (ids, firsts) = number_all(&ParallelPool::new(4), &lens, |_| 5, same);
        assert_eq!(ids, [vec![0, 1, 2], vec![], vec![1, 3, 0]]);
        assert_eq!(firsts, [(0, 0), (0, 1), (0, 2), (2, 1)]);
    }

    #[test]
    fn groups_of_two_parts_are_equal_if_every_key_is() {
        // The texts have other numbers in the other part.
        let part = |keys: &[(Option<&str>, Option<i64>)]| {
            let (mut text, mut number) = (ValueMap::new(0), ValueMap::new(1));
            text.is_text = true;
            for (t, n) in keys {
                let code = t.map_or(0, |t| text.texts.get_or_insert(t).0 as i64);
                let prev = text.map.insert(Pair { prev: 0, null: t.is_none(), code }).0;
                number.map.insert(Pair { prev, null: n.is_none(), code: n.unwrap_or(0) });
            }
            Groups { keys: vec![text, number], aggs: Vec::new(), gids: Vec::new() }
        };
        let keys = [(Some("a"), Some(0)), (Some("b"), Some(0)), (Some("a"), None), (None, Some(0)), (Some("a"), Some(1))];
        let mut other_keys = keys;
        other_keys.reverse();
        let (one, other) = (part(&keys), part(&other_keys));
        let (hashes, other_hashes) = (one.hashes(), other.hashes());
        for (a, key) in keys.iter().enumerate() {
            for (b, other_key) in other_keys.iter().enumerate() {
                assert_eq!(one.same_keys(a as u32, &other, b as u32), key == other_key, "{key:?} {other_key:?}");
                assert_eq!(hashes[a] == other_hashes[b], key == other_key, "{key:?} {other_key:?}");
            }
        }
    }

    #[test]
    fn maps_merge_together_like_one_after_another() {
        for (workers, count, values) in [(1, 3, 50), (4, 1, 700), (4, 5, 700), (3, 9, 40), (8, 8, 5000)] {
            let pool = ParallelPool::new(workers);
            // Two levels of keys, a text and an integer. Texts and numbers repeat between the maps.
            let maps: Vec<[ValueMap; 2]> = (0..count)
                .map(|m| {
                    let (mut text, mut number) = (ValueMap::new(0), ValueMap::new(0));
                    text.is_text = true;
                    for i in 0..(values * m as u64) {
                        let n = splitmix64(i + 1000 * m as u64);
                        let null = n % 17 == 0;
                        let id = text.texts.get_or_insert(&format!("t{}", n % values)).0;
                        let (prev, _) = text.map.insert(Pair { prev: 0, null, code: if null { 0 } else { id as i64 } });
                        let null = n % 13 == 0;
                        number.map.insert(Pair { prev, null, code: if null { 0 } else { (n >> 20) as i64 % 3 - 1 } });
                    }
                    [text, number]
                })
                .collect();
            let (mut together, mut serial) = ([ValueMap::new(0), ValueMap::new(0)], [ValueMap::new(0), ValueMap::new(0)]);
            let mut ids = vec![vec![0u32]; count];
            let mut want = ids.clone();
            for level in 0..2 {
                let others: Vec<&ValueMap> = maps.iter().map(|m| &m[level]).collect();
                ids = together[level].merge_all(&pool, &others, &ids);
                want = others.iter().zip(&want).map(|(o, prevs)| serial[level].merge(o, prevs).map(|(id, _)| id).collect()).collect();
                assert_eq!(ids, want);
                assert!(together[level].map.pairs == serial[level].map.pairs);
                assert_eq!(together[level].texts.len(), serial[level].texts.len());
                // A later insert finds the merged texts and pairs.
                for id in 0..serial[level].texts.len() {
                    let text = serial[level].texts.key(id).to_owned();
                    assert_eq!(together[level].texts.get_or_insert(&text), (id, false));
                }
                let new = serial[level].texts.len();
                assert_eq!(together[level].texts.get_or_insert("new"), (new, true));
                for (id, &pair) in serial[level].map.pairs.iter().enumerate() {
                    assert_eq!(together[level].map.insert(pair), (id as u32, false));
                }
            }
        }
    }

    #[test]
    fn first_pairs_get_the_numbers_of_a_hash_map() {
        for prevs in [1, 1500, 40_000] {
            for merged in [false, true] {
                let (mut map, mut want) = (PairMap::default(), std::collections::HashMap::new());
                for i in 0..60_000u64 {
                    if merged && i == 20_000 {
                        // Like `merge_all`, which leaves only the pairs.
                        let pairs = std::mem::take(&mut map.pairs);
                        map = PairMap::default();
                        map.pairs = pairs;
                    }
                    let n = splitmix64(i);
                    let null = n % 5 == 0;
                    let code = if null { 0 } else { (n >> 40) as i64 % 3 };
                    let pair = Pair { prev: (n >> 8) as u32 % prevs, null, code };
                    let next = want.len() as u32;
                    let id = *want.entry((pair.prev, null, code)).or_insert(next);
                    assert_eq!(map.insert(pair), (id, id == next), "{prevs} {merged} {i}");
                }
                assert_eq!(map.pairs.len(), want.len());
            }
        }
    }

    #[test]
    fn a_slot_per_code_numbers_pairs_like_hashing() {
        // The start of the codes, the step between them, and whether each gets a slot.
        let cases = [
            (0, 1, true),
            (-300, 3, true),
            (i64::MIN, 1, true),
            (i64::MAX - 250, 1, true),
            (5, 1 << 40, false),
        ];
        for (start, step, direct) in cases {
            let (mut map, mut want) = (PairMap::default(), PairMap::default());
            for round in 0..40u64 {
                // The codes move up, and every fourth round goes back to the first ones.
                let from = if round % 4 == 3 { 0 } else { round % 10 * 20 };
                let code = |i: u64| start + (from + splitmix64(i + round * 100) % 60) as i64 * step;
                let codes: Vec<i64> = (0..100).map(code).collect();
                let (low, high) = (*codes.iter().min().unwrap(), *codes.iter().max().unwrap());
                assert_eq!(map.index_codes(codes.len(), low, high), direct, "{start} {step} {round}");
                for (i, code) in codes.into_iter().enumerate() {
                    let null = i % 9 == 0;
                    let pair = Pair { prev: 0, null, code: if null { 0 } else { code } };
                    assert_eq!(map.insert(pair), want.insert(pair));
                }
                assert_eq!(map.first_code.is_some(), direct);
                if round % 10 != 9 {
                    continue;
                }
                // A code without a slot, or another `prev`, turns the slots into a hash table.
                let end = map.first_code.map_or(0, |first| first.wrapping_add(map.slots.len() as i64 - 1));
                let pair = match round / 10 {
                    0 => Pair { prev: 0, null: false, code: end },
                    1 => Pair { prev: 0, null: false, code: start.wrapping_sub(1) },
                    2 => Pair { prev: 0, null: false, code: if start < 0 { i64::MAX } else { i64::MIN } },
                    _ => Pair { prev: 3, null: false, code: start },
                };
                assert_eq!(map.insert(pair), want.insert(pair));
                assert!(map.first_code.is_none());
                for (id, &pair) in want.pairs.iter().enumerate() {
                    assert_eq!(map.insert(pair), (id as u32, false));
                }
                (map, want) = (PairMap::default(), PairMap::default());
            }
        }
    }

    #[test]
    fn sums_are_shared_only_if_nothing_can_overflow() {
        let path = std::env::temp_dir().join(format!("squishdb_share_sums_{}.sqdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let opts = DbOptions { page_rows: 10, ..DbOptions::default() };
        let mut db = Database::open_with_options(&path, opts).unwrap();
        db.execute("CREATE TABLE t (i INTEGER, r REAL)").unwrap();
        let row = |i: i64| vec![Value::Integer(i % 10 - 9), Value::Real(1.0)];
        db.bulk_insert("t", (0..20).map(row).collect()).unwrap();
        // 20 rows in pages and one in the buffer, with absolute values of at most 9 and 5.
        db.execute("INSERT INTO t VALUES (5, 1.0)").unwrap();
        assert_eq!(db.catalog.tables[0].pages.len(), 2);
        let schema = db.catalog.tables[0].schema.clone();
        db.execute("CREATE TABLE buffered (r REAL); INSERT INTO buffered VALUES (0.1)").unwrap();
        let buffered = db.catalog.tables[1].schema.clone();
        let shared_in = |schema: &TableSchema, sum: Expr| {
            let expr = Expr::Aggregate(AggFunc::Sum(Box::new(sum)));
            let found = Plan::new(&db, schema).share_sums(&db, &expr, &schema.name).unwrap();
            !matches!(found, Expr::Aggregate(_))
        };
        let shared = |sum| shared_in(&schema, sum);
        let int = |n| Expr::Literal(Value::Integer(n));
        let binary = |a, op, b| Expr::Binary { left: Box::new(a), op, right: Box::new(b) };
        let i = || column("i".into());
        let most = (i64::MAX - 20 * 9 - 5) / 21;
        assert!(shared(binary(i(), BinOp::Add, int(most))));
        assert!(!shared(binary(i(), BinOp::Add, int(most + 1))));
        assert!(shared(binary(i(), BinOp::Sub, int(-most))));
        assert!(!shared(binary(i(), BinOp::Sub, int(i64::MIN))));
        assert!(shared(binary(int(3), BinOp::Add, i())));
        assert!(!shared(binary(int(3), BinOp::Sub, i())));
        assert!(!shared(binary(i(), BinOp::Mul, int(3))));
        let real = binary(column("r".into()), BinOp::Add, int(3));
        assert!(!shared(real.clone()) && !shared_in(&buffered, real));
        drop(db);
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn workers_take_every_page_once_in_runs() {
        for (pages, workers) in [(1, 1), (2, 4), (7, 3), (400, 4)] {
            let len = usize::div_ceil(pages, workers);
            let starts: Vec<usize> = (0..pages).step_by(len).collect();
            let runs = Runs::new(starts.iter().map(|&start| start..(start + len).min(pages)).collect());
            let taken: Vec<Vec<usize>> = std::thread::scope(|scope| {
                let worker = |run| {
                    let runs = &runs;
                    scope.spawn(move || {
                        let (mut taken, mut run) = (Vec::new(), Some(run));
                        while let Some(own) = run {
                            let part: Vec<usize> = std::iter::from_fn(|| {
                                let page = runs.next(own);
                                // The first pages are slow.
                                if page.is_some_and(|page| page < 50) {
                                    std::thread::sleep(std::time::Duration::from_millis(1));
                                }
                                page
                            })
                            .collect();
                            assert!(part.windows(2).all(|two| two[1] == two[0] + 1), "{part:?}");
                            taken.push(part);
                            run = runs.split();
                        }
                        taken
                    })
                };
                let threads: Vec<_> = (0..starts.len()).map(worker).collect();
                threads.into_iter().flat_map(|thread| thread.join().unwrap()).collect()
            });
            let mut all = taken.concat();
            all.sort_unstable();
            assert_eq!(all, (0..pages).collect::<Vec<_>>());
            assert!(pages < 400 || taken.len() > workers, "no worker took a part of another run");
        }
    }

    #[test]
    fn the_first_damaged_page_gives_the_error() {
        let path = std::env::temp_dir().join(format!("squishdb_first_damaged_{}.sqdb", std::process::id()));
        let opts = DbOptions { page_rows: 50, parallel_workers: 4, ..DbOptions::default() };
        let mut db = Database::open_with_options(&path, opts).unwrap();
        db.execute("CREATE TABLE t (id INTEGER, k INTEGER)").unwrap();
        let row = |id| vec![Value::Integer(id), Value::Integer(id % 7)];
        db.bulk_insert("t", (0..5000).map(row).collect()).unwrap();
        // The message names the number of rows, which differs from the one in the file.
        for (page, rows) in [(95, 41), (60, 42), (30, 43)] {
            db.catalog.tables[0].pages[page].row_count = rows;
        }
        for _ in 0..50 {
            let err = db.execute("SELECT k, id, COUNT(*) FROM t GROUP BY k, id").unwrap_err().to_string();
            assert!(err.contains("PageMeta (43)"), "{err}");
        }
        drop(db);
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
}
