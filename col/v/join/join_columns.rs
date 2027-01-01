//! Joins with aggregates, over columns.
//!
//! A joined row is one row number for each table. The join reads the key columns only, and the
//! other columns follow for the rows that are left. `src/aggregate.rs` gets them in batches.
//!
//! The rows have the order of the row path in `src/sql.rs`, on which sums of reals and the order of
//! groups depend.

use std::borrow::Cow;
use std::ops::Range;

use crate::aggregate::{aggregate_join, Plan};
use crate::buffers::Buffers;
use crate::index::splitmix64;
use crate::join_scan::JoinScan;
use crate::memory::Held;
use crate::sql::{EvalSchema, Expr, SelectStmt};
use crate::types::{ColumnDef, ColumnType, Result, TableSchema, Value};
use crate::vector::{ColumnBatch, ColumnVector, TextBuffer};
use crate::Database;

/// Joined rows that `src/aggregate.rs` gets at once.
const BATCH_ROWS: usize = 16_384;

/// Rows for each worker below which one worker does it all.
const MIN_SHARE: usize = if cfg!(debug_assertions) { 16 } else { 8_192 };

/// Dictionaries up to this size stay dictionaries in every batch.
const SMALL_DICTIONARY: usize = 1_024;

/// Joined rows between two looks at `memory_limit`.
const HELD_ROWS: usize = 65_536;

/// Slots that a table with a slot for each key may have beyond 4 for each row.
const WIDE_SLOTS: usize = 65_536;

/// Pairs that `single_matches` collects before it adds them to the result.
const BLOCK: usize = 1_024;

const NONE: u32 = u32::MAX;

pub(crate) enum Input<'a> {
    Scan(&'a JoinScan),
    Rows(&'a [Vec<Value>]),
}

/// A table of the join, with the rows that its own conditions keep.
pub(crate) struct Side<'a> {
    pub alias: &'a str,
    /// The columns that the query names.
    pub columns: Vec<ColumnDef>,
    pub input: Input<'a>,
}

/// How a side joins the ones before it: pairs of a column of theirs, counted over all of them, and
/// one of its own.
pub(crate) type Step = Vec<(usize, usize)>;

impl Side<'_> {
    fn len(&self) -> usize {
        match self.input {
            Input::Scan(scan) => scan.len,
            Input::Rows(rows) => rows.len(),
        }
    }

    /// An INTEGER join key of every row.
    fn key(&self, db: &Database, column: usize) -> Option<ColumnVector> {
        if self.columns[column].col_type != ColumnType::Integer {
            return None;
        }
        match self.input {
            Input::Scan(scan) => scan.key_column(db, column),
            Input::Rows(rows) => {
                let values = rows.iter().map(|row| row[column].clone()).collect();
                Some(ColumnVector::from_values(ColumnType::Integer, values))
            }
        }
    }
}

/// Calls `f` for equal parts of `0..len` on all workers.
fn in_parts<R: Send>(db: &Database, len: usize, f: impl Fn(Range<usize>) -> R + Sync) -> Vec<R> {
    let shares = db.pool.worker_count().min(len / MIN_SHARE + 1);
    let size = len.div_ceil(shares).max(1);
    let parts: Vec<Range<usize>> = (0..shares).map(|i| (i * size).min(len)..((i + 1) * size).min(len)).collect();
    db.pool.execute_indexed(&parts, |_, part| f(part.clone()))
}

fn collect_in_parts<T: Copy + Send + Sync>(db: &Database, len: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let mut parts = in_parts(db, len, |part| part.map(&f).collect::<Vec<T>>());
    match parts.len() {
        1 => parts.remove(0),
        _ => parts.concat(),
    }
}

/// One part of a join key for each row.
struct Keys<'a> {
    data: Cow<'a, [i64]>,
    valid: Option<Cow<'a, [bool]>>,
}

fn keys(column: &ColumnVector) -> Option<Keys> {
    match column {
        ColumnVector::Int64 { data, valid } => {
            Some(Keys { data: data.into(), valid: valid.as_deref().map(Cow::Borrowed) })
        }
        _ => None,
    }
}

fn has_value(keys: &[Keys], row: usize) -> bool {
    keys.iter().all(|k| k.valid.as_ref().is_none_or(|valid| valid[row]))
}

/// The rows of one side by key. Rows with the same key are in the order of the side.
struct HashTable<'a> {
    keys: &'a [Keys<'a>],
    /// First row of each slot.
    first: Vec<u32>,
    /// Next row in the slot of each row.
    next: Vec<u32>,
    /// The smallest key, if every key has a slot of its own.
    lowest: Option<i64>,
    /// No slot has two rows.
    single: bool,
}

impl<'a> HashTable<'a> {
    fn bytes(rows: usize, probed: usize) -> usize {
        (rows * 5 + probed.min(WIDE_SLOTS)) * std::mem::size_of::<u32>()
    }

    /// The table for `probed` lookups.
    fn new(keys: &'a [Keys<'a>], probed: usize) -> Self {
        let rows = keys[0].data.len();
        let mut slots = (rows * 2).next_power_of_two().max(64);
        let mut lowest = None;
        if let ([key], Some(&min), Some(&max)) = (keys, keys[0].data.iter().min(), keys[0].data.iter().max()) {
            // The value of a NULL is only a wider range here.
            debug_assert_eq!(key.data.len(), rows);
            let widest = (4 * rows).max(probed.min(WIDE_SLOTS)) as i64;
            if let Some(range) = max.checked_sub(min).filter(|&range| range < widest) {
                (slots, lowest) = (range as usize + 1, Some(min));
            }
        }
        let mut table = HashTable { keys, first: vec![NONE; slots], next: vec![NONE; rows], lowest, single: true };
        for row in (0..rows).rev() {
            if let Some(slot) = table.slot(keys, row) {
                table.next[row] = std::mem::replace(&mut table.first[slot], row as u32);
                table.single &= table.next[row] == NONE;
            }
        }
        table
    }

    #[inline]
    fn slot(&self, keys: &[Keys], row: usize) -> Option<usize> {
        if !has_value(keys, row) {
            return None;
        }
        if let Some(lowest) = self.lowest {
            let slot = keys[0].data[row].checked_sub(lowest)?;
            return usize::try_from(slot).ok().filter(|&slot| slot < self.first.len());
        }
        let hash = keys.iter().fold(0, |hash, k| splitmix64(hash ^ k.data[row] as u64));
        Some(hash as usize & (self.first.len() - 1))
    }

    /// Calls `f` for the rows with the key of row `row` in `probe`.
    #[inline]
    fn each_match(&self, probe: &[Keys], row: usize, mut f: impl FnMut(u32)) {
        let Some(slot) = self.slot(probe, row) else { return };
        let mut found = self.first[slot];
        while found != NONE {
            if self.keys.iter().zip(probe).all(|(a, b)| a.data[found as usize] == b.data[row]) {
                f(found);
            }
            found = self.next[found as usize];
        }
    }
}

/// The rows of `probe` with a partner, and that partner, if every key has one row in a slot of its
/// own. With `all`, a row without a partner has `NONE`. Has no branch on whether a row matches.
fn single_matches(
    table: &HashTable,
    lowest: i64,
    probe: &Keys,
    rows: Range<usize>,
    all: bool,
    out: (&mut Vec<u32>, &mut Vec<u32>),
) {
    let (mut probed, mut found) = ([0; BLOCK], [0; BLOCK]);
    let mut len = 0;
    for row in rows {
        // The difference wraps to a slot of the table only for a key in its range.
        let slot = probe.data[row].wrapping_sub(lowest) as u64 as usize;
        let mut partner = table.first.get(slot).copied().unwrap_or(NONE);
        if probe.valid.as_ref().is_some_and(|valid| !valid[row]) {
            partner = NONE;
        }
        probed[len] = row as u32;
        found[len] = partner;
        len += usize::from(all || partner != NONE);
        if len == BLOCK {
            out.0.extend_from_slice(&probed);
            out.1.extend_from_slice(&found);
            len = 0;
        }
    }
    out.0.extend_from_slice(&probed[..len]);
    out.1.extend_from_slice(&found[..len]);
}

fn texts<'t>(rows: impl ExactSizeIterator<Item = usize> + Clone, text: impl Fn(usize) -> &'t str) -> TextBuffer {
    let mut out = TextBuffer::with_capacity(rows.len(), rows.clone().map(|row| text(row).len()).sum());
    rows.for_each(|row| out.push(text(row)));
    out
}

/// The values of `rows`, in that order.
pub(crate) fn gather(
    column: &ColumnVector,
    rows: impl ExactSizeIterator<Item = usize> + Clone,
    buffers: &Buffers,
) -> ColumnVector {
    let pick = |valid: &Option<Vec<bool>>| valid.as_ref().map(|valid| rows.clone().map(|row| valid[row]).collect());
    match column {
        ColumnVector::Int64 { data, valid } => {
            ColumnVector::Int64 { data: buffers.collect(rows.clone().map(|row| data[row])), valid: pick(valid) }
        }
        ColumnVector::Float64 { data, valid } => {
            ColumnVector::Float64 { data: buffers.collect(rows.clone().map(|row| data[row])), valid: pick(valid) }
        }
        ColumnVector::DictText { dict, codes, valid } if dict.len() <= rows.len().min(SMALL_DICTIONARY) => {
            let codes = buffers.collect(rows.clone().map(|row| codes[row]));
            ColumnVector::DictText { dict: dict.clone(), codes, valid: pick(valid) }
        }
        ColumnVector::DictText { dict, codes, valid } => {
            // A NULL has any code, also with an empty dictionary.
            let text = |row: usize| dict.get(codes[row] as usize).unwrap_or("");
            ColumnVector::Text { data: texts(rows.clone(), text), valid: pick(valid) }
        }
        ColumnVector::Text { data, valid } => {
            ColumnVector::Text { data: texts(rows.clone(), |row| data.as_str_at(row)), valid: pick(valid) }
        }
        ColumnVector::Blob { data, valid } => {
            ColumnVector::Blob { data: rows.clone().map(|row| data[row].clone()).collect(), valid: pick(valid) }
        }
    }
}

/// One column from the `parts` of it.
pub(crate) fn concat(col_type: ColumnType, parts: Vec<ColumnVector>) -> ColumnVector {
    let len = parts.iter().map(ColumnVector::len).sum();
    let mut all_valid: Option<Vec<bool>> = None;
    let mut before = 0;
    for part in &parts {
        let (ColumnVector::Int64 { valid, .. }
        | ColumnVector::Float64 { valid, .. }
        | ColumnVector::DictText { valid, .. }
        | ColumnVector::Text { valid, .. }
        | ColumnVector::Blob { valid, .. }) = part;
        if let Some(valid) = valid {
            let all = all_valid.get_or_insert_with(|| vec![true; len]);
            all[before..][..valid.len()].copy_from_slice(valid);
        }
        before += part.len();
    }
    let valid = all_valid;
    match col_type {
        ColumnType::Integer => {
            let mut data = Vec::with_capacity(len);
            for part in parts {
                if let ColumnVector::Int64 { data: part, .. } = part {
                    data.extend(part);
                }
            }
            ColumnVector::Int64 { data, valid }
        }
        ColumnType::Real => {
            let mut data = Vec::with_capacity(len);
            for part in parts {
                if let ColumnVector::Float64 { data: part, .. } = part {
                    data.extend(part);
                }
            }
            ColumnVector::Float64 { data, valid }
        }
        ColumnType::Blob => {
            let mut data = Vec::with_capacity(len);
            for part in parts {
                if let ColumnVector::Blob { data: part, .. } = part {
                    data.extend(part);
                }
            }
            ColumnVector::Blob { data, valid }
        }
        ColumnType::Text => {
            let is_dict = |part: &ColumnVector| matches!(part, ColumnVector::DictText { dict, .. } if dict.len() <= SMALL_DICTIONARY);
            if parts.iter().all(is_dict) {
                let mut numbers = std::collections::HashMap::new();
                let mut dict = TextBuffer::empty();
                let mut codes = Vec::with_capacity(len);
                for part in &parts {
                    let ColumnVector::DictText { dict: own, codes: own_codes, .. } = part else { continue };
                    let new: Vec<u32> = (0..own.len())
                        .map(|code| {
                            let text = own.as_str_at(code);
                            *numbers.entry(text).or_insert_with(|| {
                                dict.push(text);
                                dict.len() as u32 - 1
                            })
                        })
                        .collect();
                    // A NULL has any code.
                    codes.extend(own_codes.iter().map(|&code| new.get(code as usize).copied().unwrap_or(0)));
                }
                return ColumnVector::DictText { dict, codes, valid };
            }
            let text = |part: &ColumnVector, row: usize| match part {
                ColumnVector::Text { data, .. } => data.byte_len_at(row),
                ColumnVector::DictText { dict, codes, .. } => dict.byte_len_at(codes[row] as usize),
                _ => 0,
            };
            let bytes = parts.iter().map(|part| (0..part.len()).map(|row| text(part, row)).sum::<usize>()).sum();
            let mut data = TextBuffer::with_capacity(len, bytes);
            for part in &parts {
                for row in 0..part.len() {
                    data.push(match part {
                        ColumnVector::Text { data, .. } => data.as_str_at(row),
                        ColumnVector::DictText { dict, codes, .. } => dict.get(codes[row] as usize).unwrap_or(""),
                        _ => "",
                    });
                }
            }
            ColumnVector::Text { data, valid }
        }
    }
}

/// The columns of all sides in one schema, with names of their own.
pub(crate) fn joined_schema<'c>(columns: impl Iterator<Item = &'c ColumnDef>) -> TableSchema {
    let rename = |(at, column): (usize, &ColumnDef)| ColumnDef { name: format!("{at}.{}", column.name), ..column.clone() };
    TableSchema {
        id: 0,
        name: String::new(),
        columns: columns.enumerate().map(rename).collect(),
        next_rowid: 0,
        cluster_by: Vec::new(),
        check_constraints: Vec::new(),
        foreign_keys: Vec::new(),
    }
}

/// Runs the aggregates of `sel` over the join of `sides`, where `steps[i]` joins side `i + 1`. With
/// `outer`, a row without a partner stays, with a NULL in each column of the other side.
/// `names` has the columns of all sides, and `filter` the conditions that need the last side.
/// Returns the labels, the rows and a note for each join. `None` if the row path has to run it.
#[allow(clippy::type_complexity)]
pub(crate) fn try_join_aggregate(
    db: &Database,
    sel: &SelectStmt,
    sides: &[Side],
    steps: &[Step],
    names: &EvalSchema,
    filter: Option<&Expr>,
    outer: bool,
) -> Result<Option<(Vec<String>, Vec<Vec<Value>>, Vec<String>)>> {
    // The side and the column in it of each column of `names`.
    let places: Vec<(usize, usize)> =
        sides.iter().enumerate().flat_map(|(s, side)| (0..side.columns.len()).map(move |c| (s, c))).collect();
    let mut key_columns: Vec<Vec<Option<ColumnVector>>> =
        sides.iter().map(|side| side.columns.iter().map(|_| None).collect()).collect();
    let mut held = db.memory.hold();
    for (step, pairs) in steps.iter().enumerate() {
        for (s, c) in pairs.iter().flat_map(|&(left, right)| [places[left], (step + 1, right)]) {
            if key_columns[s][c].is_none() {
                held.add("The JOIN keys", || sides[s].len() * 9)?;
                let Some(key) = sides[s].key(db, c) else { return Ok(None) };
                key_columns[s][c] = Some(key);
            }
        }
    }
    if pairs_are_missing(steps) || sides.iter().any(|side| side.len() >= NONE as usize) {
        return Ok(None);
    }

    let schema = joined_schema(sides.iter().flat_map(|side| &side.columns));
    let Some(plan) = Plan::for_join(db, &schema, names, filter)? else { return Ok(None) };
    let mut notes = Vec::new();
    let result = aggregate_join(db, sel, plan, |plan| {
        let Some(rows) = join(db, sides, steps, &places, &key_columns, outer, &mut held, &mut notes)? else {
            return Ok(None);
        };
        // The columns that the plan reads, for the rows that have a partner.
        let mut columns: Vec<Option<ColumnVector>> = Vec::with_capacity(places.len());
        let mut numbers = Vec::with_capacity(sides.len());
        let mut needed = &plan.needed[..];
        let len = rows[0].len();
        for ((side, rows), keys) in sides.iter().zip(rows).zip(&mut key_columns) {
            let (own, rest) = needed.split_at(side.columns.len());
            needed = rest;
            if !own.contains(&true) {
                db.cache.buffers.give_columns(std::mem::take(keys));
                columns.extend(own.iter().map(|_| None));
                numbers.push(Vec::new());
                continue;
            }
            let (used, number, missing) = number_rows(db, rows, side.len());
            let mut own = side_columns(db, side, own, keys, &used, &mut held)?;
            if missing {
                // The rows without a partner share one more row.
                own.iter_mut().flatten().for_each(ColumnVector::push_null);
            }
            columns.extend(own);
            numbers.push(number);
        }
        let row_bytes: usize =
            columns.iter().flatten().map(|column| column.mem_bytes() / column.len().max(1) + 1).sum();
        let batches: Vec<Range<usize>> =
            (0..len).step_by(BATCH_ROWS).map(|start| start..(start + BATCH_ROWS).min(len)).collect();
        let places = &places;
        let make = move |rows: &Range<usize>, plan: &Plan| -> ColumnBatch {
            let pick = |(at, column): (usize, &Option<ColumnVector>)| {
                let numbers = || numbers[places[at].0][rows.clone()].iter().map(|&n| n as usize);
                column.as_ref().map(|column| gather(column, numbers(), &plan.buffers))
            };
            ColumnBatch { row_count: rows.len(), rowids: Vec::new(), columns: columns.iter().enumerate().map(pick).collect() }
        };
        Ok(Some((batches, row_bytes * len.min(BATCH_ROWS), make)))
    })?;
    Ok(result.map(|(labels, rows)| (labels, rows, notes)))
}

/// The rows of a side that are in `rows`, and the position among them of each of `rows`. A row
/// without a partner gets the position after the last one, and sets the third result.
fn number_rows(db: &Database, mut rows: Vec<u32>, side_len: usize) -> (Vec<usize>, Vec<u32>, bool) {
    let mut used: Vec<usize> = Vec::new();
    if rows.is_sorted() && rows.last() != Some(&NONE) {
        for row in &mut rows {
            if used.last() != Some(&(*row as usize)) {
                used.push(*row as usize);
            }
            *row = used.len() as u32 - 1;
        }
        return (used, rows, false);
    }
    let mut number = vec![NONE; side_len];
    let mut missing = false;
    for &row in &rows {
        match number.get_mut(row as usize) {
            Some(number) => *number = 0,
            None => missing = true,
        }
    }
    for (row, number) in number.iter_mut().enumerate().filter(|(_, number)| **number == 0) {
        *number = used.len() as u32;
        used.push(row);
    }
    let after = used.len() as u32;
    let numbers = collect_in_parts(db, rows.len(), |at| number.get(rows[at] as usize).copied().unwrap_or(after));
    (used, numbers, missing)
}

/// A join without a pair of keys compares every row with every row.
fn pairs_are_missing(steps: &[Step]) -> bool {
    steps.iter().any(Vec::is_empty)
}

/// The rows of each side in the joined rows. `None` if there are too many of them.
fn join(
    db: &Database,
    sides: &[Side],
    steps: &[Step],
    places: &[(usize, usize)],
    key_columns: &[Vec<Option<ColumnVector>>],
    outer: bool,
    held: &mut Held,
    notes: &mut Vec<String>,
) -> Result<Option<Vec<Vec<u32>>>> {
    let mut joined: Vec<Vec<u32>> = vec![(0..sides[0].len() as u32).collect()];
    for (step, pairs) in steps.iter().enumerate() {
        let side = &sides[step + 1];
        let (left_len, right_len) = (joined[0].len(), side.len());
        if left_len >= NONE as usize {
            return Ok(None);
        }
        let mut step_held = db.memory.hold();
        let build_right = outer || right_len <= left_len;
        step_held.add("The JOIN hash table", || {
            let (build, probe) = if build_right { (right_len, left_len) } else { (left_len, right_len) };
            HashTable::bytes(build, probe) + left_len * 9 * pairs.len()
        })?;
        let left: Option<Vec<Keys>> = (pairs.iter())
            .map(|&(column, _)| {
                let (s, c) = places[column];
                let (own, rows) = (keys(key_columns[s][c].as_ref()?)?, &joined[s]);
                Some(Keys {
                    data: collect_in_parts(db, left_len, |at| own.data[rows[at] as usize]).into(),
                    valid: own.valid.map(|valid| collect_in_parts(db, left_len, |at| valid[rows[at] as usize]).into()),
                })
            })
            .collect();
        let right: Option<Vec<Keys>> =
            pairs.iter().map(|&(_, c)| keys(key_columns[step + 1][c].as_ref()?)).collect();
        let (Some(left), Some(right)) = (left, right) else { return Ok(None) };
        notes.push(format!(
            "HASH {} JOIN '{}' (build={}, left={left_len}, right={right_len})",
            if outer { "Left" } else { "Inner" },
            side.alias,
            if build_right { "right" } else { "left" },
        ));

        let (build, probe) = if build_right { (&right, &left) } else { (&left, &right) };
        let table = HashTable::new(build, probe[0].data.len());
        let row_bytes = (joined.len() + 3) * std::mem::size_of::<u32>();
        let parts = in_parts(db, probe[0].data.len(), |rows| -> Result<(Vec<u32>, Vec<u32>, Held)> {
            let (mut probed, mut found, mut held) = (Vec::new(), Vec::new(), db.memory.hold());
            let mut counted = 0;
            if let (Some(lowest), true) = (table.lowest, table.single) {
                for start in rows.clone().step_by(HELD_ROWS) {
                    let rows = start..rows.end.min(start + HELD_ROWS);
                    single_matches(&table, lowest, &probe[0], rows, outer, (&mut probed, &mut found));
                    held.add("The JOIN result", || (probed.len() - counted) * row_bytes)?;
                    counted = probed.len();
                }
                return Ok((probed, found, held));
            }
            for row in rows {
                let before = probed.len();
                table.each_match(probe, row, |partner| {
                    probed.push(row as u32);
                    found.push(partner);
                });
                if outer && probed.len() == before {
                    probed.push(row as u32);
                    found.push(NONE);
                }
                if probed.len() - counted >= HELD_ROWS {
                    held.add("The JOIN result", || (probed.len() - counted) * row_bytes)?;
                    counted = probed.len();
                }
            }
            held.add("The JOIN result", || (probed.len() - counted) * row_bytes)?;
            Ok((probed, found, held))
        });
        let (mut probed, mut found) = (Vec::new(), Vec::new());
        for part in parts {
            let (part_probed, part_found, part_held) = part?;
            probed.push(part_probed);
            found.push(part_found);
            held.absorb(part_held);
        }
        let (probed, found) = (probed.concat(), found.concat());
        let (from_left, from_right) = if build_right { (probed, found) } else { (found, probed) };
        for rows in &mut joined {
            *rows = collect_in_parts(db, from_left.len(), |at| rows[from_left[at] as usize]);
        }
        joined.push(from_right);
    }
    Ok(Some(joined))
}

/// The `needed` columns of a side, for the ascending `rows`.
fn side_columns(
    db: &Database,
    side: &Side,
    needed: &[bool],
    keys: &mut [Option<ColumnVector>],
    rows: &[usize],
    held: &mut Held,
) -> Result<Vec<Option<ColumnVector>>> {
    let mut columns: Vec<Option<ColumnVector>> = side.columns.iter().map(|_| None).collect();
    let mut rest = needed.to_vec();
    for (c, key) in keys.iter_mut().enumerate() {
        let Some(key) = key.take() else { continue };
        if needed[c] {
            rest[c] = false;
            if rows.len() == key.len() {
                columns[c] = Some(key);
                continue;
            }
            columns[c] = Some(gather(&key, rows.iter().copied(), &db.cache.buffers));
        }
        db.cache.buffers.give_columns([Some(key)]);
    }
    let read = match side.input {
        _ if !rest.contains(&true) => return Ok(columns),
        Input::Scan(scan) => scan.columns(db, &rest, rows)?,
        Input::Rows(values) => (side.columns.iter().enumerate())
            .map(|(c, column)| {
                let values = || rows.iter().map(|&row| values[row][c].clone()).collect();
                rest[c].then(|| ColumnVector::from_values(column.col_type, values()))
            })
            .collect(),
    };
    for (column, read) in columns.iter_mut().zip(read) {
        if let Some(read) = read {
            held.add(&format!("The rows of '{}'", side.alias), || read.mem_bytes())?;
            *column = Some(read);
        }
    }
    Ok(columns)
}
