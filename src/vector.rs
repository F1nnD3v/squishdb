use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};

use crate::index::{hash_blob, hash_f64, hash_i64, hash_str, hash_value, splitmix64};
use crate::memory::{value_heap_bytes, values_bytes, ALLOC_BYTES};
use crate::types::{ColumnType, Error, Result, Value};

// ============================================================================
// Fast Non-Cryptographic Hashing (for internal GROUP BY hash tables only)
// ============================================================================

#[inline]
fn fast_hash_bytes(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let len = bytes.len();
    let mut h = (len as u64).wrapping_mul(K);
    let mut i = 0;
    while i + 8 <= len {
        let word = u64::from_ne_bytes([
            bytes[i],
            bytes[i + 1],
            bytes[i + 2],
            bytes[i + 3],
            bytes[i + 4],
            bytes[i + 5],
            bytes[i + 6],
            bytes[i + 7],
        ]);
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        i += 8;
    }
    if i + 4 <= len {
        let word = u32::from_ne_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]) as u64;
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        i += 4;
    }
    if i + 2 <= len {
        let word = u16::from_ne_bytes([bytes[i], bytes[i + 1]]) as u64;
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        i += 2;
    }
    if i < len {
        h = (h.rotate_left(5) ^ (bytes[i] as u64)).wrapping_mul(K);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h
}

#[inline]
fn fast_hash_i64(v: i64) -> u64 {
    splitmix64(v as u64)
}

#[derive(Default, Clone, Copy)]
pub(crate) struct IdentityU64Hasher(u64);

impl Hasher for IdentityU64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.0 = fast_hash_bytes(bytes);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) struct IdentityBuildHasher;

impl BuildHasher for IdentityBuildHasher {
    type Hasher = IdentityU64Hasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        IdentityU64Hasher(0)
    }
}

// ============================================================================
// Contiguous Arrow-Style UTF-8 Text Buffer (zero per-string heap allocations)
// ============================================================================

#[derive(Debug, Clone)]
pub struct TextBuffer {
    data: String,
    offsets: Vec<usize>,
}

impl TextBuffer {
    pub fn empty() -> Self {
        TextBuffer {
            data: String::new(),
            offsets: vec![0],
        }
    }

    pub fn from_single(s: String) -> Self {
        let len = s.len();
        TextBuffer {
            data: s,
            offsets: vec![0, len],
        }
    }

    pub fn from_raw_parts(data: String, offsets: Vec<usize>) -> Self {
        debug_assert!(!offsets.is_empty() && offsets[0] == 0);
        debug_assert_eq!(*offsets.last().unwrap(), data.len());
        TextBuffer { data, offsets }
    }

    pub fn with_capacity(count: usize, bytes: usize) -> Self {
        let mut offsets = Vec::with_capacity(count + 1);
        offsets.push(0);
        TextBuffer {
            data: String::with_capacity(bytes),
            offsets,
        }
    }

    #[inline]
    pub fn push(&mut self, s: &str) {
        self.data.push_str(s);
        self.offsets.push(self.data.len());
    }

    /// Adds all texts of `other`.
    pub(crate) fn append(&mut self, other: &TextBuffer) {
        let start = self.data.len();
        self.data.push_str(&other.data);
        self.offsets.extend(other.offsets[1..].iter().map(|end| start + end));
    }

    #[inline]
    pub fn push_empty(&mut self) {
        self.offsets.push(self.data.len());
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn byte_len(&self) -> usize {
        self.data.len()
    }

    #[inline]
    pub fn get(&self, idx: usize) -> Option<&str> {
        let start = *self.offsets.get(idx)?;
        let end = *self.offsets.get(idx + 1)?;
        Some(&self.data[start..end])
    }

    /// Bytes of text `idx`, or 0 if there is none.
    #[inline]
    pub(crate) fn byte_len_at(&self, idx: usize) -> usize {
        self.offsets.get(idx + 1).map_or(0, |end| end - self.offsets[idx])
    }

    #[inline]
    pub fn as_str_at(&self, idx: usize) -> &str {
        let start = self.offsets[idx];
        let end = self.offsets[idx + 1];
        &self.data[start..end]
    }

    #[inline]
    pub fn position(&self, target: &str) -> Option<usize> {
        let target_bytes = target.as_bytes();
        let data_bytes = self.data.as_bytes();
        for i in 0..self.len() {
            let s = self.offsets[i];
            let e = self.offsets[i + 1];
            if &data_bytes[s..e] == target_bytes {
                return Some(i);
            }
        }
        None
    }
}

/// Typed columnar array for a single column inside a decoded PAX page.
/// Supports dictionary-native `DictText` and contiguous `TextBuffer` for zero per-row String allocations.
#[derive(Debug, Clone)]
pub enum ColumnVector {
    Int64 {
        data: Vec<i64>,
        valid: Option<Vec<bool>>,
    },
    Float64 {
        data: Vec<f64>,
        valid: Option<Vec<bool>>,
    },
    /// Native dictionary-encoded text vector backed by a contiguous `TextBuffer`.
    DictText {
        dict: TextBuffer,
        codes: Vec<u32>,
        valid: Option<Vec<bool>>,
    },
    /// Contiguous raw text vector backed by a single `TextBuffer`.
    Text {
        data: TextBuffer,
        valid: Option<Vec<bool>>,
    },
    Blob {
        data: Vec<Vec<u8>>,
        valid: Option<Vec<bool>>,
    },
}

impl ColumnVector {
    pub(crate) fn mem_bytes(&self) -> usize {
        let text = |t: &TextBuffer| t.byte_len() + t.len() * std::mem::size_of::<usize>();
        let (bytes, valid) = match self {
            ColumnVector::Int64 { data, valid } => (data.len() * 8, valid),
            ColumnVector::Float64 { data, valid } => (data.len() * 8, valid),
            ColumnVector::DictText { dict, codes, valid } => (text(dict) + codes.len() * 4, valid),
            ColumnVector::Text { data, valid } => (text(data), valid),
            ColumnVector::Blob { data, valid } => {
                let heap: usize = data.iter().map(|b| b.len() + ALLOC_BYTES).sum();
                (heap + std::mem::size_of_val(data.as_slice()), valid)
            }
        };
        bytes + valid.as_ref().map_or(0, |v| v.len())
    }

    pub fn from_values(col_type: ColumnType, values: Vec<Value>) -> Self {
        let n = values.len();
        let has_invalid = match col_type {
            ColumnType::Integer => values.iter().any(|v| !matches!(v, Value::Integer(_))),
            ColumnType::Real => values
                .iter()
                .any(|v| !matches!(v, Value::Real(_) | Value::Integer(_))),
            ColumnType::Text => values.iter().any(|v| !matches!(v, Value::Text(_))),
            ColumnType::Blob => values.iter().any(|v| !matches!(v, Value::Blob(_))),
        };
        match col_type {
            ColumnType::Integer => {
                let mut data = Vec::with_capacity(n);
                let mut valid = if has_invalid {
                    Some(Vec::with_capacity(n))
                } else {
                    None
                };
                for v in values {
                    match v {
                        Value::Integer(i) => {
                            data.push(i);
                            if let Some(ref mut bm) = valid {
                                bm.push(true);
                            }
                        }
                        _ => {
                            data.push(0);
                            if let Some(ref mut bm) = valid {
                                bm.push(false);
                            }
                        }
                    }
                }
                ColumnVector::Int64 { data, valid }
            }
            ColumnType::Real => {
                let mut data = Vec::with_capacity(n);
                let mut valid = if has_invalid {
                    Some(Vec::with_capacity(n))
                } else {
                    None
                };
                for v in values {
                    match v {
                        Value::Real(f) => {
                            data.push(f);
                            if let Some(ref mut bm) = valid {
                                bm.push(true);
                            }
                        }
                        Value::Integer(i) => {
                            data.push(i as f64);
                            if let Some(ref mut bm) = valid {
                                bm.push(true);
                            }
                        }
                        _ => {
                            data.push(0.0);
                            if let Some(ref mut bm) = valid {
                                bm.push(false);
                            }
                        }
                    }
                }
                ColumnVector::Float64 { data, valid }
            }
            ColumnType::Text => {
                let total_bytes: usize = values
                    .iter()
                    .map(|v| match v {
                        Value::Text(s) => s.len(),
                        _ => 0,
                    })
                    .sum();
                let mut data = TextBuffer::with_capacity(n, total_bytes);
                let mut valid = if has_invalid {
                    Some(Vec::with_capacity(n))
                } else {
                    None
                };
                for v in values {
                    match v {
                        Value::Text(s) => {
                            data.push(&s);
                            if let Some(ref mut bm) = valid {
                                bm.push(true);
                            }
                        }
                        _ => {
                            data.push_empty();
                            if let Some(ref mut bm) = valid {
                                bm.push(false);
                            }
                        }
                    }
                }
                ColumnVector::Text { data, valid }
            }
            ColumnType::Blob => {
                let mut data = Vec::with_capacity(n);
                let mut valid = if has_invalid {
                    Some(Vec::with_capacity(n))
                } else {
                    None
                };
                for v in values {
                    match v {
                        Value::Blob(b) => {
                            data.push(b);
                            if let Some(ref mut bm) = valid {
                                bm.push(true);
                            }
                        }
                        _ => {
                            data.push(Vec::new());
                            if let Some(ref mut bm) = valid {
                                bm.push(false);
                            }
                        }
                    }
                }
                ColumnVector::Blob { data, valid }
            }
        }
    }

    pub fn filled(col_type: ColumnType, default_val: Option<&Value>, row_count: usize) -> Self {
        match (col_type, default_val) {
            (ColumnType::Integer, Some(Value::Integer(i))) => ColumnVector::Int64 {
                data: vec![*i; row_count],
                valid: None,
            },
            (ColumnType::Integer, _) => ColumnVector::Int64 {
                data: vec![0; row_count],
                valid: Some(vec![false; row_count]),
            },
            (ColumnType::Real, Some(Value::Real(f))) => ColumnVector::Float64 {
                data: vec![*f; row_count],
                valid: None,
            },
            (ColumnType::Real, Some(Value::Integer(i))) => ColumnVector::Float64 {
                data: vec![*i as f64; row_count],
                valid: None,
            },
            (ColumnType::Real, _) => ColumnVector::Float64 {
                data: vec![0.0; row_count],
                valid: Some(vec![false; row_count]),
            },
            (ColumnType::Text, Some(Value::Text(s))) => ColumnVector::DictText {
                dict: TextBuffer::from_single(s.clone()),
                codes: vec![0; row_count],
                valid: None,
            },
            (ColumnType::Text, _) => ColumnVector::DictText {
                dict: TextBuffer::empty(),
                codes: vec![0; row_count],
                valid: Some(vec![false; row_count]),
            },
            (ColumnType::Blob, Some(Value::Blob(b))) => ColumnVector::Blob {
                data: vec![b.clone(); row_count],
                valid: None,
            },
            (ColumnType::Blob, _) => ColumnVector::Blob {
                data: vec![Vec::new(); row_count],
                valid: Some(vec![false; row_count]),
            },
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            ColumnVector::Int64 { data, .. } => data.len(),
            ColumnVector::Float64 { data, .. } => data.len(),
            ColumnVector::DictText { codes, .. } => codes.len(),
            ColumnVector::Text { data, .. } => data.len(),
            ColumnVector::Blob { data, .. } => data.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Adds a row with NULL.
    pub(crate) fn push_null(&mut self) {
        let len = self.len();
        let valid = match self {
            ColumnVector::Int64 { data, valid } => {
                data.push(0);
                valid
            }
            ColumnVector::Float64 { data, valid } => {
                data.push(0.0);
                valid
            }
            ColumnVector::DictText { codes, valid, .. } => {
                codes.push(0);
                valid
            }
            ColumnVector::Text { data, valid } => {
                data.push_empty();
                valid
            }
            ColumnVector::Blob { data, valid } => {
                data.push(Vec::new());
                valid
            }
        };
        valid.get_or_insert_with(|| vec![true; len]).push(false);
    }

    #[inline]
    pub fn is_valid(&self, row: usize) -> bool {
        match self {
            ColumnVector::Int64 { valid, .. }
            | ColumnVector::Float64 { valid, .. }
            | ColumnVector::DictText { valid, .. }
            | ColumnVector::Text { valid, .. }
            | ColumnVector::Blob { valid, .. } => match valid {
                None => true,
                Some(bm) => bm[row],
            },
        }
    }

    #[inline]
    pub fn get_value(&self, row: usize) -> Value {
        if !self.is_valid(row) {
            return Value::Null;
        }
        match self {
            ColumnVector::Int64 { data, .. } => Value::Integer(data[row]),
            ColumnVector::Float64 { data, .. } => Value::Real(data[row]),
            ColumnVector::DictText { dict, codes, .. } => dict
                .get(codes[row] as usize)
                .map(|s| Value::Text(s.to_owned()))
                .unwrap_or(Value::Null),
            ColumnVector::Text { data, .. } => Value::Text(data.as_str_at(row).to_owned()),
            ColumnVector::Blob { data, .. } => Value::Blob(data[row].clone()),
        }
    }

    /// Zero-allocation exact equality check consistent with `Value::sql_cmp`.
    #[inline]
    pub fn eq_value_at(&self, row: usize, target: &Value) -> bool {
        if !self.is_valid(row) {
            return false;
        }
        match (self, target) {
            (ColumnVector::Int64 { data, .. }, Value::Integer(v)) => data[row] == *v,
            (ColumnVector::Float64 { data, .. }, Value::Real(v)) => {
                Value::Real(data[row]).sql_cmp(&Value::Real(*v)).is_eq()
            }
            (ColumnVector::Float64 { data, .. }, Value::Integer(v)) => {
                Value::Real(data[row]).sql_cmp(&Value::Integer(*v)).is_eq()
            }
            (ColumnVector::DictText { dict, codes, .. }, Value::Text(s)) => dict
                .get(codes[row] as usize)
                .is_some_and(|d| d == s.as_str()),
            (ColumnVector::Text { data, .. }, Value::Text(s)) => data.as_str_at(row) == s.as_str(),
            (ColumnVector::Blob { data, .. }, Value::Blob(b)) => {
                data[row].as_slice() == b.as_slice()
            }
            _ => self.get_value(row).sql_cmp(target).is_eq(),
        }
    }

    /// Zero-allocation ordering check against an existing `Value` (for Min/Max without cloning).
    #[inline]
    pub(crate) fn cmp_value_at(&self, row: usize, other: &Value) -> std::cmp::Ordering {
        match (self, other) {
            (ColumnVector::Int64 { data, .. }, Value::Integer(b)) => data[row].cmp(b),
            (ColumnVector::Float64 { data, .. }, Value::Real(b)) => {
                Value::Real(data[row]).sql_cmp(&Value::Real(*b))
            }
            (ColumnVector::DictText { dict, codes, .. }, Value::Text(b)) => dict
                .get(codes[row] as usize)
                .map(|s| s.cmp(b.as_str()))
                .unwrap_or(std::cmp::Ordering::Less),
            (ColumnVector::Text { data, .. }, Value::Text(b)) => {
                data.as_str_at(row).cmp(b.as_str())
            }
            (ColumnVector::Blob { data, .. }, Value::Blob(b)) => {
                data[row].as_slice().cmp(b.as_slice())
            }
            _ => self.get_value(row).sql_cmp(other),
        }
    }

    /// Zero-allocation equality check that treats NULL == NULL (for GROUP BY key matching).
    #[inline]
    pub fn eq_or_null_at(&self, row: usize, target: &Value) -> bool {
        if !self.is_valid(row) {
            return target.is_null();
        }
        if target.is_null() {
            return false;
        }
        self.eq_value_at(row, target)
    }

    /// Zero-allocation deterministic hash matching `hash_value` (NULL hashes to a fixed sentinel).
    #[inline]
    pub fn hash_or_null_at(&self, row: usize) -> u64 {
        const NULL_HASH: u64 = 0x9e37_79b9_7f4a_7c15;
        if !self.is_valid(row) {
            return NULL_HASH;
        }
        match self {
            ColumnVector::Int64 { data, .. } => hash_i64(data[row]),
            ColumnVector::Float64 { data, .. } => hash_f64(data[row]),
            ColumnVector::DictText { dict, codes, .. } => dict
                .get(codes[row] as usize)
                .map(hash_str)
                .unwrap_or(NULL_HASH),
            ColumnVector::Text { data, .. } => hash_str(data.as_str_at(row)),
            ColumnVector::Blob { data, .. } => hash_blob(&data[row]),
        }
    }
}

#[inline]
fn combine_key_hash(acc: u64, h: u64) -> u64 {
    splitmix64(acc ^ h.wrapping_mul(0x9e37_79b9_7f4a_7c15))
}

#[inline]
fn hash_value_tuple(vals: &[Value]) -> u64 {
    const NULL_HASH: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut acc = 0x517c_c1b7_2722_0a95u64;
    for v in vals {
        let h = hash_value(v).unwrap_or(NULL_HASH);
        acc = combine_key_hash(acc, h);
    }
    acc
}

/// Decoded columnar batch for a single PAX page (zero row transposition).
#[derive(Debug)]
pub struct ColumnBatch {
    pub row_count: usize,
    pub rowids: Vec<i64>,
    pub columns: Vec<Option<ColumnVector>>,
}

// ============================================================================
// Vectorized Aggregate Accumulators (Scalar + Columnar Slab)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VecIntOp {
    Add,
    Sub,
    Mul,
    Div,
}

impl VecIntOp {
    pub fn symbol(self) -> &'static str {
        match self {
            VecIntOp::Add => "+",
            VecIntOp::Sub => "-",
            VecIntOp::Mul => "*",
            VecIntOp::Div => "/",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VecGroupKey {
    Column(usize),
    TimeBucket { col: usize, width: i64 },
    IntArith { col: usize, op: VecIntOp, rhs: i64 },
}

impl VecGroupKey {
    #[inline]
    pub fn col_idx(self) -> usize {
        match self {
            VecGroupKey::Column(ci)
            | VecGroupKey::TimeBucket { col: ci, .. }
            | VecGroupKey::IntArith { col: ci, .. } => ci,
        }
    }
}

#[inline]
pub fn eval_time_bucket_i64(ts: i64, width: i64) -> Result<i64> {
    if width <= 0 {
        return Err(Error::Sql(format!(
            "TIME_BUCKET width must be positive, got {}",
            width
        )));
    }
    ts.checked_sub(ts.rem_euclid(width))
        .ok_or_else(|| Error::Sql(format!("TIME_BUCKET result for {} is out of range", ts)))
}

#[cold]
pub(crate) fn integer_overflow() -> Error {
    Error::Sql("integer overflow".into())
}

/// Adds `v` to a sum that wraps. Returns the multiple of 2^64 that the exact sum has on top, if
/// it changed.
#[inline(always)]
fn add_wrapping(sum: &mut i64, v: i64) -> Option<f64> {
    let (next, wrapped) = sum.overflowing_add(v);
    *sum = next;
    wrapped.then(|| if v < 0 { -1.0 } else { 1.0 })
}

/// The exact sum behind a wrapped one and its multiple of 2^64.
fn exact_sum(sum: i64, wraps: f64) -> i128 {
    ((wraps as i128) << 64).wrapping_add(sum as i128)
}

/// The inverse of `exact_sum`.
fn wrapped_sum(exact: i128) -> (i64, f64) {
    let sum = exact as i64;
    (sum, ((exact - sum as i128) >> 64) as f64)
}

/// The smallest or largest value, as `pick` decides. `data` must not be empty. Eight values per
/// round, because a loop over one value took up to 50% longer if it crossed a cache line (#269).
fn fold_ints(data: &[i64], pick: impl Fn(i64, i64) -> i64) -> i64 {
    let mut best = [data[0]; 8];
    let blocks = data.chunks_exact(8);
    let rest = blocks.remainder();
    for block in blocks {
        for (b, &v) in best.iter_mut().zip(block) {
            *b = pick(*b, v);
        }
    }
    best.iter().chain(rest).fold(data[0], |m, &v| pick(m, v))
}

#[inline]
pub fn eval_int_arith_i64(v: i64, op: VecIntOp, rhs: i64) -> Result<i64> {
    match op {
        VecIntOp::Add => v.checked_add(rhs).ok_or_else(integer_overflow),
        VecIntOp::Sub => v.checked_sub(rhs).ok_or_else(integer_overflow),
        VecIntOp::Mul => v.checked_mul(rhs).ok_or_else(integer_overflow),
        VecIntOp::Div => {
            if rhs == 0 {
                Err(Error::Sql("Division by zero".into()))
            } else if v == i64::MIN && rhs == -1 {
                Err(Error::Sql("Integer overflow in division".into()))
            } else {
                Ok(v / rhs)
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum VecAggKind {
    CountStar,
    Count(usize),
    Sum(usize),
    Avg(usize),
    Min(usize),
    Max(usize),
    First { val_col: usize, ts_col: usize },
    Last { val_col: usize, ts_col: usize },
}

#[derive(Debug, Clone)]
pub enum VecAggAcc {
    Count(i64),
    Sum {
        has_val: bool,
        is_real: bool,
        /// Wraps on overflow.
        sum_i: i64,
        /// The sum if `is_real`, else the multiple of 2^64 that `sum_i` lacks.
        sum_f: f64,
    },
    Avg {
        cnt: u64,
        sum: f64,
    },
    Min(Option<Value>),
    Max(Option<Value>),
    /// Stores `(best_ts, best_val)`. Ties keep the earliest row in scan order.
    First(Option<(Value, Value)>),
    /// Stores `(best_ts, best_val)`. Ties keep the latest row in scan order.
    Last(Option<(Value, Value)>),
}

impl VecAggAcc {
    fn heap_bytes(&self) -> usize {
        match self {
            VecAggAcc::Min(Some(v)) | VecAggAcc::Max(Some(v)) => value_heap_bytes(v),
            VecAggAcc::First(Some((a, b))) | VecAggAcc::Last(Some((a, b))) => {
                value_heap_bytes(a) + value_heap_bytes(b)
            }
            _ => 0,
        }
    }

    #[inline]
    pub fn new(kind: VecAggKind) -> Self {
        match kind {
            VecAggKind::CountStar | VecAggKind::Count(_) => VecAggAcc::Count(0),
            VecAggKind::Sum(_) => VecAggAcc::Sum {
                has_val: false,
                is_real: false,
                sum_i: 0,
                sum_f: 0.0,
            },
            VecAggKind::Avg(_) => VecAggAcc::Avg { cnt: 0, sum: 0.0 },
            VecAggKind::Min(_) => VecAggAcc::Min(None),
            VecAggKind::Max(_) => VecAggAcc::Max(None),
            VecAggKind::First { .. } => VecAggAcc::First(None),
            VecAggKind::Last { .. } => VecAggAcc::Last(None),
        }
    }

    /// Merges `other` (strictly later in scan order) into `self`.
    #[inline]
    pub fn merge_from(&mut self, other: &VecAggAcc) {
        match (self, other) {
            (VecAggAcc::Count(a), VecAggAcc::Count(b)) => *a += *b,
            (
                VecAggAcc::Sum {
                    has_val: ha,
                    is_real: ra,
                    sum_i: ia,
                    sum_f: fa,
                },
                VecAggAcc::Sum {
                    has_val: hb,
                    is_real: rb,
                    sum_i: ib,
                    sum_f: fb,
                },
            ) => {
                if *hb {
                    let (a, b) = (exact_sum(*ia, *fa), exact_sum(*ib, *fb));
                    *ha = true;
                    if *ra || *rb {
                        let real = if *ra { *fa } else { a as f64 };
                        *fa = real + if *rb { *fb } else { b as f64 };
                        *ra = true;
                    } else {
                        (*ia, *fa) = wrapped_sum(a + b);
                    }
                }
            }
            (VecAggAcc::Avg { cnt: ca, sum: sa }, VecAggAcc::Avg { cnt: cb, sum: sb }) => {
                *ca += *cb;
                *sa += *sb;
            }
            (VecAggAcc::Min(a), VecAggAcc::Min(Some(b))) => match a {
                None => *a = Some(b.clone()),
                Some(cur) if b.sql_cmp(cur).is_lt() => *a = Some(b.clone()),
                _ => {}
            },
            (VecAggAcc::Max(a), VecAggAcc::Max(Some(b))) => match a {
                None => *a = Some(b.clone()),
                Some(cur) if b.sql_cmp(cur).is_gt() => *a = Some(b.clone()),
                _ => {}
            },
            // `other` is strictly later in scan order. FIRST keeps `self` on ties,
            // while LAST replaces with `other` on ties.
            (VecAggAcc::First(a), VecAggAcc::First(Some((bt, bv)))) => match a {
                None => *a = Some((bt.clone(), bv.clone())),
                Some((at, _)) if bt.sql_cmp(at).is_lt() => *a = Some((bt.clone(), bv.clone())),
                _ => {}
            },
            (VecAggAcc::Last(a), VecAggAcc::Last(Some((bt, bv)))) => match a {
                None => *a = Some((bt.clone(), bv.clone())),
                Some((at, _)) if bt.sql_cmp(at).is_ge() => *a = Some((bt.clone(), bv.clone())),
                _ => {}
            },
            _ => {}
        }
    }

    #[inline]
    pub fn update_batch(&mut self, kind: VecAggKind, batch: &ColumnBatch, row: usize) {
        match (self, kind) {
            (VecAggAcc::Count(c), VecAggKind::CountStar) => *c += 1,
            (VecAggAcc::Count(c), VecAggKind::Count(ci)) => {
                if let Some(ref cv) = batch.columns[ci] {
                    if cv.is_valid(row) {
                        *c += 1;
                    }
                }
            }
            (
                VecAggAcc::Sum {
                    has_val,
                    is_real,
                    sum_i,
                    sum_f,
                },
                VecAggKind::Sum(ci),
            ) => {
                if let Some(ref cv) = batch.columns[ci] {
                    match cv {
                        ColumnVector::Float64 { data, valid: None } => {
                            if *has_val && !*is_real {
                                *sum_f = exact_sum(*sum_i, *sum_f) as f64;
                            }
                            *has_val = true;
                            *is_real = true;
                            *sum_f += data[row];
                        }
                        ColumnVector::Int64 { data, valid: None } => {
                            *has_val = true;
                            let wraps = add_wrapping(sum_i, data[row]);
                            if *is_real {
                                *sum_f += data[row] as f64;
                            } else if let Some(wraps) = wraps {
                                *sum_f += wraps;
                            }
                        }
                        ColumnVector::Float64 {
                            data,
                            valid: Some(bm),
                        } => {
                            if bm[row] {
                                if *has_val && !*is_real {
                                    *sum_f = exact_sum(*sum_i, *sum_f) as f64;
                                }
                                *has_val = true;
                                *is_real = true;
                                *sum_f += data[row];
                            }
                        }
                        ColumnVector::Int64 {
                            data,
                            valid: Some(bm),
                        } => {
                            if bm[row] {
                                *has_val = true;
                                let wraps = add_wrapping(sum_i, data[row]);
                                if *is_real {
                                    *sum_f += data[row] as f64;
                                } else if let Some(wraps) = wraps {
                                    *sum_f += wraps;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            (VecAggAcc::Avg { cnt, sum }, VecAggKind::Avg(ci)) => {
                if let Some(ref cv) = batch.columns[ci] {
                    match cv {
                        ColumnVector::Float64 { data, valid: None } => {
                            *cnt += 1;
                            *sum += data[row];
                        }
                        ColumnVector::Int64 { data, valid: None } => {
                            *cnt += 1;
                            *sum += data[row] as f64;
                        }
                        ColumnVector::Float64 {
                            data,
                            valid: Some(bm),
                        } => {
                            if bm[row] {
                                *cnt += 1;
                                *sum += data[row];
                            }
                        }
                        ColumnVector::Int64 {
                            data,
                            valid: Some(bm),
                        } => {
                            if bm[row] {
                                *cnt += 1;
                                *sum += data[row] as f64;
                            }
                        }
                        _ => {}
                    }
                }
            }
            (VecAggAcc::Min(best), VecAggKind::Min(ci)) => {
                if let Some(ref cv) = batch.columns[ci] {
                    if !cv.is_valid(row) {
                        return;
                    }
                    match best {
                        None => *best = Some(cv.get_value(row)),
                        Some(cur) if cv.cmp_value_at(row, cur).is_lt() => {
                            *best = Some(cv.get_value(row))
                        }
                        _ => {}
                    }
                }
            }
            (VecAggAcc::Max(best), VecAggKind::Max(ci)) => {
                if let Some(ref cv) = batch.columns[ci] {
                    if !cv.is_valid(row) {
                        return;
                    }
                    match best {
                        None => *best = Some(cv.get_value(row)),
                        Some(cur) if cv.cmp_value_at(row, cur).is_gt() => {
                            *best = Some(cv.get_value(row))
                        }
                        _ => {}
                    }
                }
            }
            (VecAggAcc::First(best), VecAggKind::First { val_col, ts_col }) => {
                if let Some(ref ts_cv) = batch.columns[ts_col] {
                    if !ts_cv.is_valid(row) {
                        return;
                    }
                    let replace = match best {
                        None => true,
                        Some((cur_ts, _)) => ts_cv.cmp_value_at(row, cur_ts).is_lt(),
                    };
                    if replace {
                        let val = batch.columns[val_col]
                            .as_ref()
                            .map(|cv| cv.get_value(row))
                            .unwrap_or(Value::Null);
                        *best = Some((ts_cv.get_value(row), val));
                    }
                }
            }
            (VecAggAcc::Last(best), VecAggKind::Last { val_col, ts_col }) => {
                if let Some(ref ts_cv) = batch.columns[ts_col] {
                    if !ts_cv.is_valid(row) {
                        return;
                    }
                    let replace = match best {
                        None => true,
                        Some((cur_ts, _)) => ts_cv.cmp_value_at(row, cur_ts).is_ge(),
                    };
                    if replace {
                        let val = batch.columns[val_col]
                            .as_ref()
                            .map(|cv| cv.get_value(row))
                            .unwrap_or(Value::Null);
                        *best = Some((ts_cv.get_value(row), val));
                    }
                }
            }
            _ => {}
        }
    }

    /// Column-major dense range aggregation over `start..end` (auto-vectorizable over &[i64]/&[f64]).
    pub fn update_batch_range(
        &mut self,
        kind: VecAggKind,
        batch: &ColumnBatch,
        start: usize,
        end: usize,
    ) {
        if start >= end {
            return;
        }
        let n = end - start;
        match kind {
            VecAggKind::CountStar => {
                if let VecAggAcc::Count(c) = self {
                    *c += n as i64;
                }
            }
            VecAggKind::Count(ci) => {
                if let (VecAggAcc::Count(c), Some(cv)) = (self, &batch.columns[ci]) {
                    match cv {
                        ColumnVector::Int64 { valid: None, .. }
                        | ColumnVector::Float64 { valid: None, .. }
                        | ColumnVector::DictText { valid: None, .. }
                        | ColumnVector::Text { valid: None, .. }
                        | ColumnVector::Blob { valid: None, .. } => *c += n as i64,
                        ColumnVector::Int64 { valid: Some(bm), .. }
                        | ColumnVector::Float64 { valid: Some(bm), .. }
                        | ColumnVector::DictText { valid: Some(bm), .. }
                        | ColumnVector::Text { valid: Some(bm), .. }
                        | ColumnVector::Blob { valid: Some(bm), .. } => {
                            *c += bm[start..end].iter().filter(|&&b| b).count() as i64;
                        }
                    }
                }
            }
            VecAggKind::Sum(ci) => {
                if let Some(cv) = &batch.columns[ci] {
                    match (self, cv) {
                        (
                            VecAggAcc::Sum {
                                has_val,
                                is_real,
                                sum_i,
                                sum_f,
                            },
                            ColumnVector::Int64 { data, valid: None },
                        ) if n >= 8 => {
                            // Two sums of 32-bit halves cannot overflow, and the loop stays
                            // vectorized.
                            let (mut low, mut high) = (0u64, 0i64);
                            for &v in &data[start..end] {
                                low += v as u32 as u64;
                                high += v >> 32;
                            }
                            let acc = ((high as i128) << 32) + low as i128;
                            *has_val = true;
                            if *is_real {
                                *sum_f += acc as f64;
                            } else {
                                (*sum_i, *sum_f) = wrapped_sum(exact_sum(*sum_i, *sum_f) + acc);
                            }
                        }
                        (
                            VecAggAcc::Sum {
                                has_val,
                                is_real,
                                sum_i,
                                sum_f,
                            },
                            ColumnVector::Float64 { data, valid: None },
                        ) => {
                            if *has_val && !*is_real {
                                *sum_f = exact_sum(*sum_i, *sum_f) as f64;
                            }
                            let mut acc = 0.0f64;
                            for &v in &data[start..end] {
                                acc += v;
                            }
                            *has_val = true;
                            *is_real = true;
                            *sum_f += acc;
                        }
                        (acc, _) => {
                            for row in start..end {
                                acc.update_batch(kind, batch, row);
                            }
                        }
                    }
                }
            }
            VecAggKind::Avg(ci) => {
                if let Some(cv) = &batch.columns[ci] {
                    match (self, cv) {
                        (VecAggAcc::Avg { cnt, sum }, ColumnVector::Int64 { data, valid: None }) => {
                            let mut acc = 0.0f64;
                            for &v in &data[start..end] {
                                acc += v as f64;
                            }
                            *cnt += n as u64;
                            *sum += acc;
                        }
                        (
                            VecAggAcc::Avg { cnt, sum },
                            ColumnVector::Float64 { data, valid: None },
                        ) => {
                            let mut acc = 0.0f64;
                            for &v in &data[start..end] {
                                acc += v;
                            }
                            *cnt += n as u64;
                            *sum += acc;
                        }
                        (acc, _) => {
                            for row in start..end {
                                acc.update_batch(kind, batch, row);
                            }
                        }
                    }
                }
            }
            VecAggKind::Min(ci) => {
                if let (VecAggAcc::Min(best), Some(cv)) = (self, &batch.columns[ci]) {
                    match cv {
                        ColumnVector::Int64 { data, valid: None } => {
                            let m = fold_ints(&data[start..end], i64::min);
                            match best {
                                None => *best = Some(Value::Integer(m)),
                                Some(Value::Integer(cur)) if m < *cur => {
                                    *best = Some(Value::Integer(m))
                                }
                                Some(cur) if Value::Integer(m).sql_cmp(cur).is_lt() => {
                                    *best = Some(Value::Integer(m))
                                }
                                _ => {}
                            }
                        }
                        ColumnVector::Float64 { data, valid: None } => {
                            let mut m = data[start];
                            for &v in &data[start + 1..end] {
                                if v < m || (m.is_nan() && !v.is_nan()) {
                                    m = v;
                                }
                            }
                            match best {
                                None => *best = Some(Value::Real(m)),
                                Some(cur) if Value::Real(m).sql_cmp(cur).is_lt() => {
                                    *best = Some(Value::Real(m))
                                }
                                _ => {}
                            }
                        }
                        _ => {
                            for row in start..end {
                                if !cv.is_valid(row) {
                                    continue;
                                }
                                match best {
                                    None => *best = Some(cv.get_value(row)),
                                    Some(cur) if cv.cmp_value_at(row, cur).is_lt() => {
                                        *best = Some(cv.get_value(row))
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
            VecAggKind::Max(ci) => {
                if let (VecAggAcc::Max(best), Some(cv)) = (self, &batch.columns[ci]) {
                    match cv {
                        ColumnVector::Int64 { data, valid: None } => {
                            let m = fold_ints(&data[start..end], i64::max);
                            match best {
                                None => *best = Some(Value::Integer(m)),
                                Some(Value::Integer(cur)) if m > *cur => {
                                    *best = Some(Value::Integer(m))
                                }
                                Some(cur) if Value::Integer(m).sql_cmp(cur).is_gt() => {
                                    *best = Some(Value::Integer(m))
                                }
                                _ => {}
                            }
                        }
                        ColumnVector::Float64 { data, valid: None } => {
                            let mut m = data[start];
                            for &v in &data[start + 1..end] {
                                if v > m || (v.is_nan() && !m.is_nan()) {
                                    m = v;
                                }
                            }
                            match best {
                                None => *best = Some(Value::Real(m)),
                                Some(cur) if Value::Real(m).sql_cmp(cur).is_gt() => {
                                    *best = Some(Value::Real(m))
                                }
                                _ => {}
                            }
                        }
                        _ => {
                            for row in start..end {
                                if !cv.is_valid(row) {
                                    continue;
                                }
                                match best {
                                    None => *best = Some(cv.get_value(row)),
                                    Some(cur) if cv.cmp_value_at(row, cur).is_gt() => {
                                        *best = Some(cv.get_value(row))
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
            VecAggKind::First { val_col, ts_col } => {
                if let (VecAggAcc::First(best), Some(ts_cv)) = (&mut *self, &batch.columns[ts_col]) {
                    if let ColumnVector::Int64 { data, valid } = ts_cv {
                        if matches!(best, None | Some((Value::Integer(_), _))) {
                            let mut cur_ts = match best {
                                Some((Value::Integer(t), _)) => Some(*t),
                                _ => None,
                            };
                            let mut best_row: Option<usize> = None;
                            match valid {
                                None => {
                                    for row in start..end {
                                        let t = data[row];
                                        if cur_ts.map_or(true, |ct| t < ct) {
                                            cur_ts = Some(t);
                                            best_row = Some(row);
                                        }
                                    }
                                }
                                Some(bm) => {
                                    for row in start..end {
                                        if !bm[row] {
                                            continue;
                                        }
                                        let t = data[row];
                                        if cur_ts.map_or(true, |ct| t < ct) {
                                            cur_ts = Some(t);
                                            best_row = Some(row);
                                        }
                                    }
                                }
                            }
                            if let Some(r) = best_row {
                                let val = batch.columns[val_col]
                                    .as_ref()
                                    .map(|cv| cv.get_value(r))
                                    .unwrap_or(Value::Null);
                                *best = Some((Value::Integer(cur_ts.unwrap()), val));
                            }
                            return;
                        }
                    }
                    for row in start..end {
                        self.update_batch(kind, batch, row);
                    }
                }
            }
            VecAggKind::Last { val_col, ts_col } => {
                if let (VecAggAcc::Last(best), Some(ts_cv)) = (&mut *self, &batch.columns[ts_col]) {
                    if let ColumnVector::Int64 { data, valid } = ts_cv {
                        if matches!(best, None | Some((Value::Integer(_), _))) {
                            let mut cur_ts = match best {
                                Some((Value::Integer(t), _)) => Some(*t),
                                _ => None,
                            };
                            let mut best_row: Option<usize> = None;
                            match valid {
                                None => {
                                    for row in start..end {
                                        let t = data[row];
                                        if cur_ts.map_or(true, |ct| t >= ct) {
                                            cur_ts = Some(t);
                                            best_row = Some(row);
                                        }
                                    }
                                }
                                Some(bm) => {
                                    for row in start..end {
                                        if !bm[row] {
                                            continue;
                                        }
                                        let t = data[row];
                                        if cur_ts.map_or(true, |ct| t >= ct) {
                                            cur_ts = Some(t);
                                            best_row = Some(row);
                                        }
                                    }
                                }
                            }
                            if let Some(r) = best_row {
                                let val = batch.columns[val_col]
                                    .as_ref()
                                    .map(|cv| cv.get_value(r))
                                    .unwrap_or(Value::Null);
                                *best = Some((Value::Integer(cur_ts.unwrap()), val));
                            }
                            return;
                        }
                    }
                    for row in start..end {
                        self.update_batch(kind, batch, row);
                    }
                }
            }
        }
    }

    /// Column-major aggregation over an explicit row selection slice.
    pub fn update_batch_rows(&mut self, kind: VecAggKind, batch: &ColumnBatch, rows: &[usize]) {
        if rows.is_empty() {
            return;
        }
        match kind {
            VecAggKind::CountStar => {
                if let VecAggAcc::Count(c) = self {
                    *c += rows.len() as i64;
                }
            }
            VecAggKind::First { val_col, ts_col } => {
                if let (VecAggAcc::First(best), Some(ColumnVector::Int64 { data, valid })) =
                    (&mut *self, &batch.columns[ts_col])
                {
                    if matches!(best, None | Some((Value::Integer(_), _))) {
                        let mut cur_ts = match best {
                            Some((Value::Integer(t), _)) => Some(*t),
                            _ => None,
                        };
                        let mut best_row: Option<usize> = None;
                        match valid {
                            None => {
                                for &row in rows {
                                    let t = data[row];
                                    if cur_ts.map_or(true, |ct| t < ct) {
                                        cur_ts = Some(t);
                                        best_row = Some(row);
                                    }
                                }
                            }
                            Some(bm) => {
                                for &row in rows {
                                    if !bm[row] {
                                        continue;
                                    }
                                    let t = data[row];
                                    if cur_ts.map_or(true, |ct| t < ct) {
                                        cur_ts = Some(t);
                                        best_row = Some(row);
                                    }
                                }
                            }
                        }
                        if let Some(r) = best_row {
                            let val = batch.columns[val_col]
                                .as_ref()
                                .map(|cv| cv.get_value(r))
                                .unwrap_or(Value::Null);
                            *best = Some((Value::Integer(cur_ts.unwrap()), val));
                        }
                        return;
                    }
                }
                for &row in rows {
                    self.update_batch(kind, batch, row);
                }
            }
            VecAggKind::Last { val_col, ts_col } => {
                if let (VecAggAcc::Last(best), Some(ColumnVector::Int64 { data, valid })) =
                    (&mut *self, &batch.columns[ts_col])
                {
                    if matches!(best, None | Some((Value::Integer(_), _))) {
                        let mut cur_ts = match best {
                            Some((Value::Integer(t), _)) => Some(*t),
                            _ => None,
                        };
                        let mut best_row: Option<usize> = None;
                        match valid {
                            None => {
                                for &row in rows {
                                    let t = data[row];
                                    if cur_ts.map_or(true, |ct| t >= ct) {
                                        cur_ts = Some(t);
                                        best_row = Some(row);
                                    }
                                }
                            }
                            Some(bm) => {
                                for &row in rows {
                                    if !bm[row] {
                                        continue;
                                    }
                                    let t = data[row];
                                    if cur_ts.map_or(true, |ct| t >= ct) {
                                        cur_ts = Some(t);
                                        best_row = Some(row);
                                    }
                                }
                            }
                        }
                        if let Some(r) = best_row {
                            let val = batch.columns[val_col]
                                .as_ref()
                                .map(|cv| cv.get_value(r))
                                .unwrap_or(Value::Null);
                            *best = Some((Value::Integer(cur_ts.unwrap()), val));
                        }
                        return;
                    }
                }
                for &row in rows {
                    self.update_batch(kind, batch, row);
                }
            }
            VecAggKind::Avg(ci) | VecAggKind::Min(ci) | VecAggKind::Max(ci) => match &batch.columns[ci] {
                Some(ColumnVector::Int64 { data, valid }) => {
                    self.update_numbers(kind, batch, data, valid, rows, |v| v as f64, |a, b| a < b)
                }
                // NaN is the largest number.
                Some(ColumnVector::Float64 { data, valid }) => {
                    self.update_numbers(kind, batch, data, valid, rows, |v| v, |a, b| a < b || (b.is_nan() && !a.is_nan()))
                }
                _ => rows.iter().for_each(|&row| self.update_batch(kind, batch, row)),
            },
            _ => {
                for &row in rows {
                    self.update_batch(kind, batch, row);
                }
            }
        }
    }

    /// AVG, MIN or MAX of the chosen rows of a column of numbers.
    #[allow(clippy::too_many_arguments)]
    fn update_numbers<T: Copy>(
        &mut self,
        kind: VecAggKind,
        batch: &ColumnBatch,
        data: &[T],
        valid: &Option<Vec<bool>>,
        rows: &[usize],
        real: impl Fn(T) -> f64,
        less: impl Fn(T, T) -> bool,
    ) {
        let rows = rows.iter().copied().filter(|&row| valid.as_ref().map_or(true, |v| v[row]));
        if let VecAggAcc::Avg { cnt, sum } = self {
            // In the order of the rows, which decides the last digits.
            (*cnt, *sum) = rows.fold((*cnt, *sum), |(cnt, sum), row| (cnt + 1, sum + real(data[row])));
            return;
        }
        let is_min = matches!(kind, VecAggKind::Min(_));
        let best = rows.reduce(|a, b| {
            let better = if is_min { less(data[b], data[a]) } else { less(data[a], data[b]) };
            if better { b } else { a }
        });
        if let Some(row) = best {
            self.update_batch(kind, batch, row);
        }
    }

    /// Column-major dense batch aggregation for global aggregates (auto-vectorizable over &[i64]/&[f64]).
    pub fn update_batch_dense(&mut self, kind: VecAggKind, batch: &ColumnBatch) {
        self.update_batch_range(kind, batch, 0, batch.row_count);
    }

    /// The value of the aggregate. An integer SUM that does not fit in an `i64` is a REAL.
    pub fn finalize(&self) -> Value {
        match self {
            VecAggAcc::Count(c) => Value::Integer(*c),
            VecAggAcc::Sum {
                has_val,
                is_real,
                sum_i,
                sum_f,
            } => {
                if !*has_val {
                    Value::Null
                } else if *is_real {
                    Value::Real(*sum_f)
                } else if *sum_f != 0.0 {
                    Value::Real(exact_sum(*sum_i, *sum_f) as f64)
                } else {
                    Value::Integer(*sum_i)
                }
            }
            VecAggAcc::Avg { cnt, sum } => {
                if *cnt == 0 {
                    Value::Null
                } else {
                    Value::Real(*sum / (*cnt as f64))
                }
            }
            VecAggAcc::Min(v) | VecAggAcc::Max(v) => v.clone().unwrap_or(Value::Null),
            VecAggAcc::First(pair) | VecAggAcc::Last(pair) => {
                pair.as_ref().map(|(_, v)| v.clone()).unwrap_or(Value::Null)
            }
        }
    }
}

// ============================================================================
// Columnar Accumulator Storage (eliminates per-group Vec<VecAggAcc> heap allocs)
// ============================================================================

#[inline]
fn f64_sql_lt(v: f64, cur: f64) -> bool {
    if v < cur {
        true
    } else {
        cur.is_nan() && !v.is_nan()
    }
}

#[inline]
fn f64_sql_gt(v: f64, cur: f64) -> bool {
    if v > cur {
        true
    } else {
        v.is_nan() && !cur.is_nan()
    }
}

#[derive(Debug, Clone)]
pub(crate) enum SumCol {
    Empty(usize),
    Int {
        has: Vec<u8>,
        /// Wraps on overflow.
        sum: Vec<i64>,
        /// The multiple of 2^64 that each sum lacks. Ends at the last group that has one.
        wraps: Vec<f64>,
    },
    Real {
        has: Vec<u8>,
        sum: Vec<f64>,
    },
    Mixed {
        has: Vec<u8>,
        is_real: Vec<u8>,
        sum_i: Vec<i64>,
        /// As in `VecAggAcc::Sum`.
        sum_f: Vec<f64>,
    },
}

#[cold]
fn add_wraps(wraps: &mut Vec<f64>, gid: usize, n: f64) {
    if wraps.len() <= gid {
        wraps.resize(gid + 1, 0.0);
    }
    wraps[gid] += n;
}

impl SumCol {
    #[inline]
    fn resize_empty(&mut self, new_len: usize) {
        match self {
            SumCol::Empty(n) => *n = new_len,
            SumCol::Int { has, sum, .. } => {
                has.resize(new_len, 0);
                sum.resize(new_len, 0);
            }
            SumCol::Real { has, sum } => {
                has.resize(new_len, 0);
                sum.resize(new_len, 0.0);
            }
            SumCol::Mixed {
                has,
                is_real,
                sum_i,
                sum_f,
            } => {
                has.resize(new_len, 0);
                is_real.resize(new_len, 0);
                sum_i.resize(new_len, 0);
                sum_f.resize(new_len, 0.0);
            }
        }
    }

    fn ensure_int(&mut self) {
        match self {
            SumCol::Empty(n) => {
                let len = *n;
                *self = SumCol::Int {
                    has: vec![0; len],
                    sum: vec![0; len],
                    wraps: Vec::new(),
                };
            }
            SumCol::Real { has, sum } => {
                let len = has.len();
                let mut is_real = Vec::with_capacity(len);
                for &h in has.iter() {
                    is_real.push(h);
                }
                let has_owned = std::mem::take(has);
                let sum_f = std::mem::take(sum);
                *self = SumCol::Mixed {
                    has: has_owned,
                    is_real,
                    sum_i: vec![0; len],
                    sum_f,
                };
            }
            SumCol::Int { .. } | SumCol::Mixed { .. } => {}
        }
    }

    fn ensure_real(&mut self) {
        match self {
            SumCol::Empty(n) => {
                let len = *n;
                *self = SumCol::Real {
                    has: vec![0; len],
                    sum: vec![0.0; len],
                };
            }
            SumCol::Int { has, sum, wraps } => {
                let len = has.len();
                let has_owned = std::mem::take(has);
                let sum_i = std::mem::take(sum);
                let mut sum_f = std::mem::take(wraps);
                sum_f.resize(len, 0.0);
                *self = SumCol::Mixed {
                    has: has_owned,
                    is_real: vec![0; len],
                    sum_i,
                    sum_f,
                };
            }
            SumCol::Real { .. } | SumCol::Mixed { .. } => {}
        }
    }

    fn ensure_mixed(&mut self) {
        match self {
            SumCol::Empty(n) => {
                let len = *n;
                *self = SumCol::Mixed {
                    has: vec![0; len],
                    is_real: vec![0; len],
                    sum_i: vec![0; len],
                    sum_f: vec![0.0; len],
                };
            }
            SumCol::Int { has, sum, wraps } => {
                let len = has.len();
                let has_owned = std::mem::take(has);
                let sum_i = std::mem::take(sum);
                let mut sum_f = std::mem::take(wraps);
                sum_f.resize(len, 0.0);
                *self = SumCol::Mixed {
                    has: has_owned,
                    is_real: vec![0; len],
                    sum_i,
                    sum_f,
                };
            }
            SumCol::Real { has, sum } => {
                let len = has.len();
                let is_real = has.clone();
                let has_owned = std::mem::take(has);
                let sum_f = std::mem::take(sum);
                *self = SumCol::Mixed {
                    has: has_owned,
                    is_real,
                    sum_i: vec![0; len],
                    sum_f,
                };
            }
            SumCol::Mixed { .. } => {}
        }
    }

    /// Whether an integer sum does not fit in an `i64`.
    fn overflowed(&self) -> bool {
        match self {
            SumCol::Empty(_) | SumCol::Real { .. } => false,
            SumCol::Int { wraps, .. } => wraps.iter().any(|&n| n != 0.0),
            SumCol::Mixed { is_real, sum_f, .. } => {
                is_real.iter().zip(sum_f).any(|(&real, &n)| real == 0 && n != 0.0)
            }
        }
    }

    #[inline]
    fn finalize_at(&self, gid: usize) -> Value {
        match self {
            SumCol::Empty(_) => Value::Null,
            SumCol::Int { has, sum, wraps } => {
                if has[gid] == 0 {
                    Value::Null
                } else {
                    match wraps.get(gid) {
                        Some(&n) if n != 0.0 => Value::Real(exact_sum(sum[gid], n) as f64),
                        _ => Value::Integer(sum[gid]),
                    }
                }
            }
            SumCol::Real { has, sum } => {
                if has[gid] == 0 {
                    Value::Null
                } else {
                    Value::Real(sum[gid])
                }
            }
            SumCol::Mixed {
                has,
                is_real,
                sum_i,
                sum_f,
            } => {
                if has[gid] == 0 {
                    Value::Null
                } else if is_real[gid] != 0 {
                    Value::Real(sum_f[gid])
                } else if sum_f[gid] != 0.0 {
                    Value::Real(exact_sum(sum_i[gid], sum_f[gid]) as f64)
                } else {
                    Value::Integer(sum_i[gid])
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum MinMaxCol {
    Empty(usize),
    Int64 { has: Vec<u8>, val: Vec<i64> },
    Float64 { has: Vec<u8>, val: Vec<f64> },
    General(Vec<Option<Value>>),
}

impl MinMaxCol {
    #[inline]
    fn resize_empty(&mut self, new_len: usize) {
        match self {
            MinMaxCol::Empty(n) => *n = new_len,
            MinMaxCol::Int64 { has, val } => {
                has.resize(new_len, 0);
                val.resize(new_len, 0);
            }
            MinMaxCol::Float64 { has, val } => {
                has.resize(new_len, 0);
                val.resize(new_len, 0.0);
            }
            MinMaxCol::General(v) => v.resize(new_len, None),
        }
    }

    fn upgrade_to_general(&mut self) {
        match self {
            MinMaxCol::Empty(n) => {
                *self = MinMaxCol::General(vec![None; *n]);
            }
            MinMaxCol::Int64 { has, val } => {
                let mut g = Vec::with_capacity(has.len());
                for (&h, &v) in has.iter().zip(val.iter()) {
                    g.push(if h != 0 { Some(Value::Integer(v)) } else { None });
                }
                *self = MinMaxCol::General(g);
            }
            MinMaxCol::Float64 { has, val } => {
                let mut g = Vec::with_capacity(has.len());
                for (&h, &v) in has.iter().zip(val.iter()) {
                    g.push(if h != 0 { Some(Value::Real(v)) } else { None });
                }
                *self = MinMaxCol::General(g);
            }
            MinMaxCol::General(_) => {}
        }
    }

    #[inline]
    fn finalize_at(&self, gid: usize) -> Value {
        match self {
            MinMaxCol::Empty(_) => Value::Null,
            MinMaxCol::Int64 { has, val } => {
                if has[gid] == 0 {
                    Value::Null
                } else {
                    Value::Integer(val[gid])
                }
            }
            MinMaxCol::Float64 { has, val } => {
                if has[gid] == 0 {
                    Value::Null
                } else {
                    Value::Real(val[gid])
                }
            }
            MinMaxCol::General(v) => v[gid].clone().unwrap_or(Value::Null),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum VecAggCol {
    Count(Vec<i64>),
    Sum(SumCol),
    Avg { cnt: Vec<u64>, sum: Vec<f64> },
    Min(MinMaxCol),
    Max(MinMaxCol),
    Timed(VecAggKind, Vec<VecAggAcc>),
}

const NULL_GID: u32 = u32::MAX;

impl VecAggCol {
    pub(crate) fn new(kind: VecAggKind) -> Self {
        match kind {
            VecAggKind::CountStar | VecAggKind::Count(_) => VecAggCol::Count(Vec::new()),
            VecAggKind::Sum(_) => VecAggCol::Sum(SumCol::Empty(0)),
            VecAggKind::Avg(_) => VecAggCol::Avg {
                cnt: Vec::new(),
                sum: Vec::new(),
            },
            VecAggKind::Min(_) => VecAggCol::Min(MinMaxCol::Empty(0)),
            VecAggKind::Max(_) => VecAggCol::Max(MinMaxCol::Empty(0)),
            VecAggKind::First { .. } | VecAggKind::Last { .. } => VecAggCol::Timed(kind, Vec::new()),
        }
    }

    #[inline]
    pub(crate) fn resize_empty(&mut self, new_len: usize) {
        match self {
            VecAggCol::Count(c) => c.resize(new_len, 0),
            VecAggCol::Sum(s) => s.resize_empty(new_len),
            VecAggCol::Avg { cnt, sum } => {
                cnt.resize(new_len, 0);
                sum.resize(new_len, 0.0);
            }
            VecAggCol::Min(m) | VecAggCol::Max(m) => m.resize_empty(new_len),
            VecAggCol::Timed(kind, v) => v.resize_with(new_len, || VecAggAcc::new(*kind)),
        }
    }

    #[inline]
    pub(crate) fn finalize_at(&self, gid: usize) -> Value {
        match self {
            VecAggCol::Count(c) => Value::Integer(c[gid]),
            VecAggCol::Sum(s) => s.finalize_at(gid),
            VecAggCol::Avg { cnt, sum } => {
                let c = cnt[gid];
                if c == 0 {
                    Value::Null
                } else {
                    Value::Real(sum[gid] / (c as f64))
                }
            }
            VecAggCol::Min(m) | VecAggCol::Max(m) => m.finalize_at(gid),
            VecAggCol::Timed(_, v) => v[gid].finalize(),
        }
    }

    /// Whether an integer SUM of some group does not fit in an `i64`.
    pub(crate) fn overflowed(&self) -> bool {
        matches!(self, VecAggCol::Sum(sums) if sums.overflowed())
    }

    /// Heap behind the values, which only MIN, MAX, FIRST and LAST have.
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            VecAggCol::Min(MinMaxCol::General(v)) | VecAggCol::Max(MinMaxCol::General(v)) => {
                v.iter().flatten().map(value_heap_bytes).sum()
            }
            VecAggCol::Timed(_, accs) => accs.iter().map(VecAggAcc::heap_bytes).sum(),
            _ => 0,
        }
    }

    pub(crate) fn update_rows(
        &mut self,
        kind: VecAggKind,
        batch: &ColumnBatch,
        sel: Option<&[usize]>,
        row_gids: &[u32],
        has_null: bool,
        mut null_acc: Option<&mut VecAggAcc>,
    ) {
        match (self, kind) {
            (VecAggCol::Count(counts), VecAggKind::CountStar) => {
                if !has_null {
                    count_rows(counts, row_gids);
                } else {
                    let mut nc = 0i64;
                    for &gid in row_gids {
                        if gid == NULL_GID {
                            nc += 1;
                        } else {
                            counts[gid as usize] += 1;
                        }
                    }
                    if let Some(VecAggAcc::Count(c)) = null_acc {
                        *c += nc;
                    }
                }
            }
            (VecAggCol::Count(counts), VecAggKind::Count(ci)) => {
                let Some(ref cv) = batch.columns[ci] else {
                    return;
                };
                let valid = match cv {
                    ColumnVector::Int64 { valid, .. }
                    | ColumnVector::Float64 { valid, .. }
                    | ColumnVector::DictText { valid, .. }
                    | ColumnVector::Text { valid, .. }
                    | ColumnVector::Blob { valid, .. } => valid.as_deref(),
                };
                match (valid, sel, has_null) {
                    (None, _, false) => count_rows(counts, row_gids),
                    (None, _, true) => {
                        let mut nc = 0i64;
                        for &gid in row_gids {
                            if gid == NULL_GID {
                                nc += 1;
                            } else {
                                counts[gid as usize] += 1;
                            }
                        }
                        if let Some(VecAggAcc::Count(c)) = null_acc {
                            *c += nc;
                        }
                    }
                    (Some(bm), None, false) => {
                        for (&ok, &gid) in bm.iter().zip(row_gids) {
                            if ok {
                                counts[gid as usize] += 1;
                            }
                        }
                    }
                    (Some(bm), None, true) => {
                        let mut nc = 0i64;
                        for (&ok, &gid) in bm.iter().zip(row_gids) {
                            if ok {
                                if gid == NULL_GID {
                                    nc += 1;
                                } else {
                                    counts[gid as usize] += 1;
                                }
                            }
                        }
                        if let Some(VecAggAcc::Count(c)) = null_acc {
                            *c += nc;
                        }
                    }
                    (Some(bm), Some(rows), false) => {
                        for (&row, &gid) in rows.iter().zip(row_gids) {
                            if bm[row] {
                                counts[gid as usize] += 1;
                            }
                        }
                    }
                    (Some(bm), Some(rows), true) => {
                        let mut nc = 0i64;
                        for (&row, &gid) in rows.iter().zip(row_gids) {
                            if bm[row] {
                                if gid == NULL_GID {
                                    nc += 1;
                                } else {
                                    counts[gid as usize] += 1;
                                }
                            }
                        }
                        if let Some(VecAggAcc::Count(c)) = null_acc {
                            *c += nc;
                        }
                    }
                }
            }
            (VecAggCol::Sum(sum_col), VecAggKind::Sum(ci)) => {
                let Some(ref cv) = batch.columns[ci] else {
                    return;
                };
                match cv {
                    ColumnVector::Int64 { data, valid } => {
                        sum_col.ensure_int();
                        match sum_col {
                            SumCol::Int { has, sum, wraps } => {
                                let mut add = |g: usize, v: i64| {
                                    has[g] = 1;
                                    if let Some(n) = add_wrapping(&mut sum[g], v) {
                                        add_wraps(wraps, g, n);
                                    }
                                };
                                macro_rules! run_int_sum {
                                    ($iter:expr) => {
                                        for (row, &gid) in $iter {
                                            let v = data[row];
                                            if gid == NULL_GID {
                                                if let Some(ref mut na) = null_acc {
                                                    na.update_batch(kind, batch, row);
                                                }
                                            } else {
                                                add(gid as usize, v);
                                            }
                                        }
                                    };
                                }
                                match (valid.as_deref(), sel, has_null) {
                                    (None, None, false) => {
                                        for (&v, &gid) in data.iter().zip(row_gids) {
                                            add(gid as usize, v);
                                        }
                                    }
                                    (Some(bm), None, false) => {
                                        for ((&v, &ok), &gid) in
                                            data.iter().zip(bm.iter()).zip(row_gids)
                                        {
                                            if ok {
                                                add(gid as usize, v);
                                            }
                                        }
                                    }
                                    (None, Some(rows), false) => {
                                        for (&row, &gid) in rows.iter().zip(row_gids) {
                                            add(gid as usize, data[row]);
                                        }
                                    }
                                    (Some(bm), Some(rows), false) => {
                                        for (&row, &gid) in rows.iter().zip(row_gids) {
                                            if bm[row] {
                                                add(gid as usize, data[row]);
                                            }
                                        }
                                    }
                                    (None, None, true) => run_int_sum!(row_gids.iter().enumerate()),
                                    (Some(bm), None, true) => {
                                        run_int_sum!(row_gids
                                            .iter()
                                            .enumerate()
                                            .filter(|&(r, _)| bm[r]));
                                    }
                                    (None, Some(rows), true) => {
                                        run_int_sum!(rows.iter().copied().zip(row_gids));
                                    }
                                    (Some(bm), Some(rows), true) => {
                                        run_int_sum!(rows
                                            .iter()
                                            .copied()
                                            .zip(row_gids)
                                            .filter(|&(r, _)| bm[r]));
                                    }
                                }
                            }
                            SumCol::Mixed {
                                has,
                                is_real,
                                sum_i,
                                sum_f,
                            } => {
                                let iter_len = row_gids.len();
                                for i in 0..iter_len {
                                    let row = sel.map(|s| s[i]).unwrap_or(i);
                                    if valid.as_ref().is_some_and(|bm| !bm[row]) {
                                        continue;
                                    }
                                    let gid = row_gids[i];
                                    if gid == NULL_GID {
                                        if let Some(ref mut na) = null_acc {
                                            na.update_batch(kind, batch, row);
                                        }
                                    } else {
                                        let g = gid as usize;
                                        let v = data[row];
                                        has[g] = 1;
                                        let wraps = add_wrapping(&mut sum_i[g], v);
                                        if is_real[g] != 0 {
                                            sum_f[g] += v as f64;
                                        } else if let Some(n) = wraps {
                                            sum_f[g] += n;
                                        }
                                    }
                                }
                            }
                            _ => unreachable!(),
                        }
                    }
                    ColumnVector::Float64 { data, valid } => {
                        sum_col.ensure_real();
                        match sum_col {
                            SumCol::Real { has, sum } => {
                                match (valid.as_deref(), sel, has_null) {
                                    (None, None, false) => {
                                        row_gids.iter().for_each(|&gid| has[gid as usize] = 1);
                                        add_reals(sum, data.iter().copied(), row_gids);
                                    }
                                    (Some(bm), None, false) => {
                                        for ((&v, &ok), &gid) in
                                            data.iter().zip(bm.iter()).zip(row_gids)
                                        {
                                            if ok {
                                                let g = gid as usize;
                                                has[g] = 1;
                                                sum[g] += v;
                                            }
                                        }
                                    }
                                    (None, Some(rows), false) => {
                                        row_gids.iter().for_each(|&gid| has[gid as usize] = 1);
                                        add_reals(sum, rows.iter().map(|&row| data[row]), row_gids);
                                    }
                                    (Some(bm), Some(rows), false) => {
                                        for (&row, &gid) in rows.iter().zip(row_gids) {
                                            if bm[row] {
                                                let g = gid as usize;
                                                has[g] = 1;
                                                sum[g] += data[row];
                                            }
                                        }
                                    }
                                    _ => {
                                        for i in 0..row_gids.len() {
                                            let row = sel.map(|s| s[i]).unwrap_or(i);
                                            if valid.as_ref().is_some_and(|bm| !bm[row]) {
                                                continue;
                                            }
                                            let gid = row_gids[i];
                                            if gid == NULL_GID {
                                                if let Some(ref mut na) = null_acc {
                                                    na.update_batch(kind, batch, row);
                                                }
                                            } else {
                                                let g = gid as usize;
                                                has[g] = 1;
                                                sum[g] += data[row];
                                            }
                                        }
                                    }
                                }
                            }
                            SumCol::Mixed {
                                has,
                                is_real,
                                sum_i,
                                sum_f,
                            } => {
                                for i in 0..row_gids.len() {
                                    let row = sel.map(|s| s[i]).unwrap_or(i);
                                    if valid.as_ref().is_some_and(|bm| !bm[row]) {
                                        continue;
                                    }
                                    let gid = row_gids[i];
                                    if gid == NULL_GID {
                                        if let Some(ref mut na) = null_acc {
                                            na.update_batch(kind, batch, row);
                                        }
                                    } else {
                                        let g = gid as usize;
                                        if has[g] != 0 && is_real[g] == 0 {
                                            sum_f[g] = exact_sum(sum_i[g], sum_f[g]) as f64;
                                        }
                                        has[g] = 1;
                                        is_real[g] = 1;
                                        sum_f[g] += data[row];
                                    }
                                }
                            }
                            _ => unreachable!(),
                        }
                    }
                    _ => {}
                }
            }
            (VecAggCol::Avg { cnt, sum }, VecAggKind::Avg(ci)) => {
                let Some(ref cv) = batch.columns[ci] else {
                    return;
                };
                match cv {
                    ColumnVector::Float64 { data, valid } => match (valid.as_deref(), sel, has_null)
                    {
                        (None, None, false) => {
                            count_rows(cnt, row_gids);
                            add_reals(sum, data.iter().copied(), row_gids);
                        }
                        (Some(bm), None, false) => {
                            for ((&v, &ok), &gid) in data.iter().zip(bm.iter()).zip(row_gids) {
                                if ok {
                                    let g = gid as usize;
                                    cnt[g] += 1;
                                    sum[g] += v;
                                }
                            }
                        }
                        (None, Some(rows), false) => {
                            count_rows(cnt, row_gids);
                            add_reals(sum, rows.iter().map(|&row| data[row]), row_gids);
                        }
                        (Some(bm), Some(rows), false) => {
                            for (&row, &gid) in rows.iter().zip(row_gids) {
                                if bm[row] {
                                    let g = gid as usize;
                                    cnt[g] += 1;
                                    sum[g] += data[row];
                                }
                            }
                        }
                        _ => {
                            for i in 0..row_gids.len() {
                                let row = sel.map(|s| s[i]).unwrap_or(i);
                                if valid.as_ref().is_some_and(|bm| !bm[row]) {
                                    continue;
                                }
                                let gid = row_gids[i];
                                if gid == NULL_GID {
                                    if let Some(ref mut na) = null_acc {
                                        na.update_batch(kind, batch, row);
                                    }
                                } else {
                                    let g = gid as usize;
                                    cnt[g] += 1;
                                    sum[g] += data[row];
                                }
                            }
                        }
                    },
                    ColumnVector::Int64 { data, valid } => match (valid.as_deref(), sel, has_null) {
                        (None, None, false) => {
                            count_rows(cnt, row_gids);
                            for (&v, &gid) in data.iter().zip(row_gids) {
                                sum[gid as usize] += v as f64;
                            }
                        }
                        (Some(bm), None, false) => {
                            for ((&v, &ok), &gid) in data.iter().zip(bm.iter()).zip(row_gids) {
                                if ok {
                                    let g = gid as usize;
                                    cnt[g] += 1;
                                    sum[g] += v as f64;
                                }
                            }
                        }
                        (None, Some(rows), false) => {
                            for (&row, &gid) in rows.iter().zip(row_gids) {
                                let g = gid as usize;
                                cnt[g] += 1;
                                sum[g] += data[row] as f64;
                            }
                        }
                        (Some(bm), Some(rows), false) => {
                            for (&row, &gid) in rows.iter().zip(row_gids) {
                                if bm[row] {
                                    let g = gid as usize;
                                    cnt[g] += 1;
                                    sum[g] += data[row] as f64;
                                }
                            }
                        }
                        _ => {
                            for i in 0..row_gids.len() {
                                let row = sel.map(|s| s[i]).unwrap_or(i);
                                if valid.as_ref().is_some_and(|bm| !bm[row]) {
                                    continue;
                                }
                                let gid = row_gids[i];
                                if gid == NULL_GID {
                                    if let Some(ref mut na) = null_acc {
                                        na.update_batch(kind, batch, row);
                                    }
                                } else {
                                    let g = gid as usize;
                                    cnt[g] += 1;
                                    sum[g] += data[row] as f64;
                                }
                            }
                        }
                    },
                    _ => {}
                }
            }
            (VecAggCol::Timed(_, v), _) => {
                for (i, &gid) in row_gids.iter().enumerate() {
                    let row = sel.map_or(i, |rows| rows[i]);
                    let acc = if gid == NULL_GID {
                        null_acc.as_deref_mut().expect("NULL group")
                    } else {
                        &mut v[gid as usize]
                    };
                    acc.update_batch(kind, batch, row);
                }
            }
            (VecAggCol::Min(mm), VecAggKind::Min(ci)) => {
                Self::update_minmax(mm, true, kind, ci, batch, sel, row_gids, has_null, null_acc);
            }
            (VecAggCol::Max(mm), VecAggKind::Max(ci)) => {
                Self::update_minmax(mm, false, kind, ci, batch, sel, row_gids, has_null, null_acc);
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn update_minmax(
        mm: &mut MinMaxCol,
        is_min: bool,
        kind: VecAggKind,
        ci: usize,
        batch: &ColumnBatch,
        sel: Option<&[usize]>,
        row_gids: &[u32],
        has_null: bool,
        mut null_acc: Option<&mut VecAggAcc>,
    ) {
        let Some(ref cv) = batch.columns[ci] else {
            return;
        };
        match cv {
            ColumnVector::Int64 { data, valid } => {
                if let MinMaxCol::Empty(n) = *mm {
                    *mm = MinMaxCol::Int64 {
                        has: vec![0; n],
                        val: vec![0; n],
                    };
                }
                if !matches!(mm, MinMaxCol::Int64 { .. }) {
                    mm.upgrade_to_general();
                }
                if let MinMaxCol::Int64 { has, val } = mm {
                    if !has_null && valid.is_none() && sel.is_none() {
                        if is_min {
                            for (&v, &gid) in data.iter().zip(row_gids) {
                                let g = gid as usize;
                                if has[g] == 0 || v < val[g] {
                                    has[g] = 1;
                                    val[g] = v;
                                }
                            }
                        } else {
                            for (&v, &gid) in data.iter().zip(row_gids) {
                                let g = gid as usize;
                                if has[g] == 0 || v > val[g] {
                                    has[g] = 1;
                                    val[g] = v;
                                }
                            }
                        }
                        return;
                    }
                    for i in 0..row_gids.len() {
                        let row = sel.map(|s| s[i]).unwrap_or(i);
                        if valid.as_ref().is_some_and(|bm| !bm[row]) {
                            continue;
                        }
                        let gid = row_gids[i];
                        if gid == NULL_GID {
                            if let Some(ref mut na) = null_acc {
                                na.update_batch(kind, batch, row);
                            }
                        } else {
                            let g = gid as usize;
                            let v = data[row];
                            if has[g] == 0 || if is_min { v < val[g] } else { v > val[g] } {
                                has[g] = 1;
                                val[g] = v;
                            }
                        }
                    }
                    return;
                }
            }
            ColumnVector::Float64 { data, valid } => {
                if let MinMaxCol::Empty(n) = *mm {
                    *mm = MinMaxCol::Float64 {
                        has: vec![0; n],
                        val: vec![0.0; n],
                    };
                }
                if !matches!(mm, MinMaxCol::Float64 { .. }) {
                    mm.upgrade_to_general();
                }
                if let MinMaxCol::Float64 { has, val } = mm {
                    if !has_null && valid.is_none() && sel.is_none() {
                        if is_min {
                            for (&v, &gid) in data.iter().zip(row_gids) {
                                let g = gid as usize;
                                if has[g] == 0 || f64_sql_lt(v, val[g]) {
                                    has[g] = 1;
                                    val[g] = v;
                                }
                            }
                        } else {
                            for (&v, &gid) in data.iter().zip(row_gids) {
                                let g = gid as usize;
                                if has[g] == 0 || f64_sql_gt(v, val[g]) {
                                    has[g] = 1;
                                    val[g] = v;
                                }
                            }
                        }
                        return;
                    }
                    for i in 0..row_gids.len() {
                        let row = sel.map(|s| s[i]).unwrap_or(i);
                        if valid.as_ref().is_some_and(|bm| !bm[row]) {
                            continue;
                        }
                        let gid = row_gids[i];
                        if gid == NULL_GID {
                            if let Some(ref mut na) = null_acc {
                                na.update_batch(kind, batch, row);
                            }
                        } else {
                            let g = gid as usize;
                            let v = data[row];
                            let better = if is_min {
                                f64_sql_lt(v, val[g])
                            } else {
                                f64_sql_gt(v, val[g])
                            };
                            if has[g] == 0 || better {
                                has[g] = 1;
                                val[g] = v;
                            }
                        }
                    }
                    return;
                }
            }
            _ => {
                mm.upgrade_to_general();
            }
        }

        if let MinMaxCol::General(best_vec) = mm {
            for i in 0..row_gids.len() {
                let row = sel.map(|s| s[i]).unwrap_or(i);
                if !cv.is_valid(row) {
                    continue;
                }
                let gid = row_gids[i];
                if gid == NULL_GID {
                    if let Some(ref mut na) = null_acc {
                        na.update_batch(kind, batch, row);
                    }
                } else {
                    let best = &mut best_vec[gid as usize];
                    match best {
                        None => *best = Some(cv.get_value(row)),
                        Some(cur) => {
                            let ord = cv.cmp_value_at(row, cur);
                            if (is_min && ord.is_lt()) || (!is_min && ord.is_gt()) {
                                *best = Some(cv.get_value(row));
                            }
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn merge_from_mapped(&mut self, other: &VecAggCol, dst_gids: &[u32]) {
        self.merge_rows(other, dst_gids.iter().map(|&gid| gid as usize).enumerate());
    }

    /// Adds groups of `other` to groups of this column. `rows` has the numbers of both.
    pub(crate) fn merge_rows(&mut self, other: &VecAggCol, rows: impl Iterator<Item = (usize, usize)> + Clone) {
        match (self, other) {
            (VecAggCol::Count(dst), VecAggCol::Count(src)) => {
                for (s, d) in rows {
                    dst[d] += src[s];
                }
            }
            (
                VecAggCol::Avg {
                    cnt: d_cnt,
                    sum: d_sum,
                },
                VecAggCol::Avg {
                    cnt: s_cnt,
                    sum: s_sum,
                },
            ) => {
                for (s, d) in rows {
                    let (sc, ss) = (s_cnt[s], s_sum[s]);
                    d_cnt[d] += sc;
                    d_sum[d] += ss;
                }
            }
            (VecAggCol::Sum(dst), VecAggCol::Sum(src)) => match src {
                SumCol::Empty(_) => {}
                SumCol::Int {
                    has: s_has,
                    sum: s_sum,
                    wraps: s_wraps,
                } => {
                    dst.ensure_int();
                    match dst {
                        SumCol::Int {
                            has: d_has,
                            sum: d_sum,
                            wraps: d_wraps,
                        } => {
                            for (s, d) in rows.clone() {
                                let (sh, sv) = (s_has[s], s_sum[s]);
                                if sh != 0 {
                                    d_has[d] = 1;
                                    if let Some(n) = add_wrapping(&mut d_sum[d], sv) {
                                        add_wraps(d_wraps, d, n);
                                    }
                                }
                            }
                            for (s, d) in rows.filter(|_| !s_wraps.is_empty()) {
                                if let Some(&n) = s_wraps.get(s).filter(|&&n| n != 0.0) {
                                    add_wraps(d_wraps, d, n);
                                }
                            }
                        }
                        SumCol::Mixed {
                            has: d_has,
                            is_real: d_real,
                            sum_i: d_i,
                            sum_f: d_f,
                        } => {
                            for (s, d) in rows {
                                if s_has[s] != 0 {
                                    let v = exact_sum(s_sum[s], s_wraps.get(s).map_or(0.0, |&n| n));
                                    d_has[d] = 1;
                                    if d_real[d] != 0 {
                                        d_f[d] += v as f64;
                                    } else {
                                        (d_i[d], d_f[d]) = wrapped_sum(exact_sum(d_i[d], d_f[d]) + v);
                                    }
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                SumCol::Real {
                    has: s_has,
                    sum: s_sum,
                } => {
                    dst.ensure_real();
                    match dst {
                        SumCol::Real {
                            has: d_has,
                            sum: d_sum,
                        } => {
                            for (s, d) in rows {
                                let (sh, sv) = (s_has[s], s_sum[s]);
                                if sh != 0 {
                                    d_has[d] = 1;
                                    d_sum[d] += sv;
                                }
                            }
                        }
                        SumCol::Mixed {
                            has: d_has,
                            is_real: d_real,
                            sum_i: d_i,
                            sum_f: d_f,
                        } => {
                            for (s, d) in rows {
                                let (sh, sv) = (s_has[s], s_sum[s]);
                                if sh != 0 {
                                    if d_has[d] != 0 && d_real[d] == 0 {
                                        d_f[d] = exact_sum(d_i[d], d_f[d]) as f64;
                                    }
                                    d_has[d] = 1;
                                    d_real[d] = 1;
                                    d_f[d] += sv;
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                SumCol::Mixed {
                    has: s_has,
                    is_real: s_real,
                    sum_i: s_i,
                    sum_f: s_f,
                } => {
                    dst.ensure_mixed();
                    if let SumCol::Mixed {
                        has: d_has,
                        is_real: d_real,
                        sum_i: d_i,
                        sum_f: d_f,
                    } = dst
                    {
                        for (s, d) in rows {
                            if s_has[s] == 0 {
                                continue;
                            }
                            let prev_dr = d_real[d] != 0;
                            let sr = s_real[s] != 0;
                            let total = exact_sum(d_i[d], d_f[d]);
                            let v = exact_sum(s_i[s], s_f[s]);
                            d_has[d] = 1;
                            if prev_dr || sr {
                                if !prev_dr {
                                    d_f[d] = total as f64;
                                }
                                d_real[d] = 1;
                                d_f[d] += if sr { s_f[s] } else { v as f64 };
                            } else {
                                (d_i[d], d_f[d]) = wrapped_sum(total + v);
                            }
                        }
                    }
                }
            },
            (VecAggCol::Timed(_, dst), VecAggCol::Timed(_, src)) => {
                for (s, d) in rows {
                    dst[d].merge_from(&src[s]);
                }
            }
            (VecAggCol::Min(dst), VecAggCol::Min(src)) => {
                Self::merge_minmax(dst, src, rows, true);
            }
            (VecAggCol::Max(dst), VecAggCol::Max(src)) => {
                Self::merge_minmax(dst, src, rows, false);
            }
            _ => {}
        }
    }

    fn merge_minmax(dst: &mut MinMaxCol, src: &MinMaxCol, rows: impl Iterator<Item = (usize, usize)> + Clone, is_min: bool) {
        match src {
            MinMaxCol::Empty(_) => {}
            MinMaxCol::Int64 {
                has: s_has,
                val: s_val,
            } => {
                if let MinMaxCol::Empty(n) = *dst {
                    *dst = MinMaxCol::Int64 {
                        has: vec![0; n],
                        val: vec![0; n],
                    };
                }
                if let MinMaxCol::Int64 {
                    has: d_has,
                    val: d_val,
                } = dst
                {
                    if is_min {
                        for (s, d) in rows {
                            let (sh, sv) = (s_has[s], s_val[s]);
                            if sh != 0 {
                                if d_has[d] == 0 || sv < d_val[d] {
                                    d_has[d] = 1;
                                    d_val[d] = sv;
                                }
                            }
                        }
                    } else {
                        for (s, d) in rows {
                            let (sh, sv) = (s_has[s], s_val[s]);
                            if sh != 0 {
                                if d_has[d] == 0 || sv > d_val[d] {
                                    d_has[d] = 1;
                                    d_val[d] = sv;
                                }
                            }
                        }
                    }
                    return;
                }
                dst.upgrade_to_general();
                if let MinMaxCol::General(d_vec) = dst {
                    for (s, d) in rows {
                        let (sh, sv) = (s_has[s], s_val[s]);
                        if sh != 0 {
                            let val = Value::Integer(sv);
                            let slot = &mut d_vec[d];
                            match slot {
                                None => *slot = Some(val),
                                Some(cur)
                                    if (is_min && val.sql_cmp(cur).is_lt())
                                        || (!is_min && val.sql_cmp(cur).is_gt()) =>
                                {
                                    *slot = Some(val)
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            MinMaxCol::Float64 {
                has: s_has,
                val: s_val,
            } => {
                if let MinMaxCol::Empty(n) = *dst {
                    *dst = MinMaxCol::Float64 {
                        has: vec![0; n],
                        val: vec![0.0; n],
                    };
                }
                if let MinMaxCol::Float64 {
                    has: d_has,
                    val: d_val,
                } = dst
                {
                    if is_min {
                        for (s, d) in rows {
                            let (sh, sv) = (s_has[s], s_val[s]);
                            if sh != 0 {
                                if d_has[d] == 0 || f64_sql_lt(sv, d_val[d]) {
                                    d_has[d] = 1;
                                    d_val[d] = sv;
                                }
                            }
                        }
                    } else {
                        for (s, d) in rows {
                            let (sh, sv) = (s_has[s], s_val[s]);
                            if sh != 0 {
                                if d_has[d] == 0 || f64_sql_gt(sv, d_val[d]) {
                                    d_has[d] = 1;
                                    d_val[d] = sv;
                                }
                            }
                        }
                    }
                    return;
                }
                dst.upgrade_to_general();
                if let MinMaxCol::General(d_vec) = dst {
                    for (s, d) in rows {
                        let (sh, sv) = (s_has[s], s_val[s]);
                        if sh != 0 {
                            let val = Value::Real(sv);
                            let slot = &mut d_vec[d];
                            match slot {
                                None => *slot = Some(val),
                                Some(cur)
                                    if (is_min && val.sql_cmp(cur).is_lt())
                                        || (!is_min && val.sql_cmp(cur).is_gt()) =>
                                {
                                    *slot = Some(val)
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            MinMaxCol::General(s_vec) => {
                dst.upgrade_to_general();
                if let MinMaxCol::General(d_vec) = dst {
                    for (s, d) in rows {
                        if let Some(sv) = &s_vec[s] {
                            let slot = &mut d_vec[d];
                            match slot {
                                None => *slot = Some(sv.clone()),
                                Some(cur)
                                    if (is_min && sv.sql_cmp(cur).is_lt())
                                        || (!is_min && sv.sql_cmp(cur).is_gt()) =>
                                {
                                    *slot = Some(sv.clone())
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }
}

// ============================================================================
// Arena-Backed Open-Addressing String & Integer Group Key Maps
// ============================================================================

const EMPTY_SLOT: u32 = u32::MAX;
const EMPTY_STR_ENTRY: u64 = u64::MAX;
const STR_TAG_MASK: u64 = 0xFFFF_FFFF_0000_0000;
const STR_GID_MASK: u64 = 0x0000_0000_FFFF_FFFF;

#[derive(Debug, Clone)]
pub(crate) struct StrGroupMap {
    key_bytes: String,
    offsets: Vec<usize>,
    hashes: Vec<u64>,
    /// Packed open-addressing table: `(hash & STR_TAG_MASK) | gid`, or `EMPTY_STR_ENTRY`.
    /// Eliminates random `hashes[gid]` lookups on probe collisions.
    slots: Vec<u64>,
    mask: usize,
}

impl StrGroupMap {
    pub(crate) fn new() -> Self {
        StrGroupMap {
            key_bytes: String::new(),
            offsets: Vec::new(),
            hashes: Vec::new(),
            slots: Vec::new(),
            mask: 0,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.hashes.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }

    #[inline]
    pub(crate) fn key(&self, gid: usize) -> &str {
        let s = self.offsets[gid];
        let e = self.offsets[gid + 1];
        &self.key_bytes[s..e]
    }

    #[inline]
    pub(crate) fn hash(&self, gid: usize) -> u64 {
        self.hashes[gid]
    }

    pub(crate) fn mem_bytes(&self) -> usize {
        self.key_bytes.len() + (self.offsets.len() + self.hashes.len() + self.slots.len()) * 8
    }

    fn reserve_for(&mut self, expected_total: usize, extra_bytes: usize) {
        self.reserve_slots_for(expected_total);
        if self.hashes.len() < expected_total {
            let add = expected_total - self.hashes.len();
            self.hashes.reserve(add);
            self.offsets.reserve(add + 1);
            if self.key_bytes.len() < extra_bytes {
                self.key_bytes.reserve(extra_bytes - self.key_bytes.len());
            }
        }
    }

    fn reserve_slots_for(&mut self, expected_total: usize) {
        let needed = (expected_total.saturating_mul(3) / 2 + 1)
            .max(64)
            .next_power_of_two();
        if self.slots.len() >= needed {
            return;
        }
        self.rehash_to(needed);
    }

    /// A map of texts that all differ, with their hashes. The next insert fills the slots.
    pub(crate) fn from_distinct<'t>(texts: impl ExactSizeIterator<Item = (&'t str, u64)> + Clone) -> Self {
        let mut map = StrGroupMap::new();
        map.key_bytes.reserve_exact(texts.clone().map(|(text, _)| text.len()).sum());
        map.offsets.reserve_exact(texts.len() + 1);
        map.hashes.reserve_exact(texts.len());
        map.offsets.push(0);
        for (text, hash) in texts {
            map.key_bytes.push_str(text);
            map.offsets.push(map.key_bytes.len());
            map.hashes.push(hash);
        }
        map
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        // `from_distinct` leaves texts without slots.
        self.rehash_to((self.hashes.len() + 1).next_power_of_two().max(32) * 2);
    }

    fn rehash_to(&mut self, new_cap: usize) {
        if self.offsets.is_empty() {
            self.offsets.push(0);
        }
        let mut new_slots = vec![EMPTY_STR_ENTRY; new_cap];
        let new_mask = new_cap - 1;
        for (gid, &h) in self.hashes.iter().enumerate() {
            let mut idx = (h as usize) & new_mask;
            while new_slots[idx] != EMPTY_STR_ENTRY {
                idx = (idx + 1) & new_mask;
            }
            new_slots[idx] = (h & STR_TAG_MASK) | (gid as u64);
        }
        self.slots = new_slots;
        self.mask = new_mask;
    }

    #[inline]
    pub(crate) fn get_or_insert(&mut self, key: &str) -> (usize, bool) {
        let h = fast_hash_bytes(key.as_bytes());
        self.get_or_insert_with_hash(key, h)
    }

    #[inline]
    pub(crate) fn get_or_insert_with_hash(&mut self, key: &str, h: u64) -> (usize, bool) {
        if (self.hashes.len() + 1) * 3 > self.slots.len() * 2 {
            self.grow();
        }
        let tag = h & STR_TAG_MASK;
        let key_b = key.as_bytes();
        let arena_b = self.key_bytes.as_bytes();
        let mask = self.mask;
        let mut idx = (h as usize) & mask;
        loop {
            let entry = self.slots[idx];
            if entry == EMPTY_STR_ENTRY {
                let gid = self.hashes.len();
                self.key_bytes.push_str(key);
                self.offsets.push(self.key_bytes.len());
                self.hashes.push(h);
                self.slots[idx] = tag | (gid as u64);
                return (gid, true);
            }
            if (entry & STR_TAG_MASK) == tag {
                let gid = (entry & STR_GID_MASK) as usize;
                let s = self.offsets[gid];
                let e = self.offsets[gid + 1];
                if &arena_b[s..e] == key_b {
                    return (gid, false);
                }
            }
            idx = (idx + 1) & mask;
        }
    }
}

#[derive(Debug, Clone)]
struct IntGroupMap {
    keys: Vec<i64>,
    slots: Vec<u32>,
    mask: usize,
}

impl IntGroupMap {
    fn new() -> Self {
        IntGroupMap {
            keys: Vec::new(),
            slots: Vec::new(),
            mask: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.keys.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    fn reserve_slots_for(&mut self, expected_total: usize) {
        let needed = (expected_total.saturating_mul(3) / 2 + 1)
            .max(64)
            .next_power_of_two();
        if self.slots.len() >= needed {
            return;
        }
        self.rehash_to(needed);
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let new_cap = if self.slots.is_empty() {
            64
        } else {
            self.slots.len() * 2
        };
        self.rehash_to(new_cap);
    }

    fn rehash_to(&mut self, new_cap: usize) {
        let mut new_slots = vec![EMPTY_SLOT; new_cap];
        let new_mask = new_cap - 1;
        for (gid, &k) in self.keys.iter().enumerate() {
            let mut idx = (fast_hash_i64(k) as usize) & new_mask;
            while new_slots[idx] != EMPTY_SLOT {
                idx = (idx + 1) & new_mask;
            }
            new_slots[idx] = gid as u32;
        }
        self.slots = new_slots;
        self.mask = new_mask;
    }

    #[inline]
    fn get_or_insert(&mut self, key: i64) -> (usize, bool) {
        if (self.keys.len() + 1) * 3 > self.slots.len() * 2 {
            self.grow();
        }
        let h = fast_hash_i64(key);
        let mask = self.mask;
        let mut idx = (h as usize) & mask;
        loop {
            let slot = self.slots[idx];
            if slot == EMPTY_SLOT {
                let gid = self.keys.len();
                self.keys.push(key);
                self.slots[idx] = gid as u32;
                return (gid, true);
            }
            let gid = slot as usize;
            if self.keys[gid] == key {
                return (gid, false);
            }
            idx = (idx + 1) & mask;
        }
    }
}

/// Appends the number of each key's group. Keys in a small range look up a table of the page instead
/// of the hash map, once `keys` has them.
fn number_ints(keys: impl Iterator<Item = i64> + Clone, rows: usize, map: &mut IntGroupMap, table: &mut Vec<u32>, gids: &mut Vec<u32>) {
    let (low, high) = keys.clone().fold((i64::MAX, i64::MIN), |(low, high), k| (low.min(k), high.max(k)));
    let range = high.wrapping_sub(low) as u64;
    if rows == 0 || range >= rows as u64 / 4 {
        gids.extend(keys.map(|k| map.get_or_insert(k).0 as u32));
        return;
    }
    table.clear();
    table.resize(range as usize + 1, EMPTY_SLOT);
    gids.extend(keys.map(|k| {
        let gid = &mut table[k.wrapping_sub(low) as usize];
        if *gid == EMPTY_SLOT {
            *gid = map.get_or_insert(k).0 as u32;
        }
        *gid
    }));
}

/// Adds each value to the sum of its group, in the order of the rows.
fn add_reals(sums: &mut [f64], values: impl Iterator<Item = f64>, gids: &[u32]) {
    // Rows of one group wait for each other, and longer for a sum in memory than for one in a register.
    let sample = &gids[..gids.len().min(256)];
    let same = || sample.windows(2).filter(|pair| pair[0] == pair[1]).count() * 2 > sample.len();
    match sums.len() {
        0..=4 => add_in_registers::<4>(sums, values, gids),
        5..=8 if same() => add_in_registers::<8>(sums, values, gids),
        _ => values.zip(gids).for_each(|(v, &gid)| sums[gid as usize] += v),
    }
}

/// `add_reals` for up to `N` groups. Every row adds -0.0 to the other groups, which changes no number.
#[inline(never)]
#[allow(clippy::needless_range_loop)]
fn add_in_registers<const N: usize>(sums: &mut [f64], values: impl Iterator<Item = f64>, gids: &[u32]) {
    const SIGN: u64 = 1 << 63;
    let masks: [[u64; N]; N] = std::array::from_fn(|gid| std::array::from_fn(|lane| if lane == gid { u64::MAX } else { 0 }));
    let mut lanes = [0.0; N];
    lanes[..sums.len()].copy_from_slice(sums);
    for (v, &gid) in values.zip(gids) {
        let bits = v.to_bits() ^ SIGN;
        let mask = &masks[gid as usize];
        // The compiler makes SIMD code of this loop, but not of one over iterators.
        for lane in 0..N {
            lanes[lane] += f64::from_bits(bits & mask[lane] ^ SIGN);
        }
    }
    sums.iter_mut().zip(lanes).for_each(|(sum, lane)| *sum = lane);
}

/// Counts the rows of each group. Neighbours often belong to one group, and each addition to a
/// counter waits for the one before, so four counters share the rows.
fn count_rows<T: Copy + std::ops::AddAssign + From<u32>>(counts: &mut [T], gids: &[u32]) {
    let mut lanes = vec![[0u32; 4]; if gids.len() / 8 >= counts.len() { counts.len() } else { 0 }];
    let mut rest = gids;
    if !lanes.is_empty() {
        let fours = gids.chunks_exact(4);
        rest = fours.remainder();
        for four in fours {
            for (lane, &gid) in four.iter().enumerate() {
                lanes[gid as usize][lane] += 1;
            }
        }
    }
    for (count, lanes) in counts.iter_mut().zip(&lanes) {
        *count += T::from(lanes.iter().sum());
    }
    for &gid in rest {
        counts[gid as usize] += T::from(1);
    }
}

// ============================================================================
// Vectorized Filter Predicate (resolves DictText codes once per batch)
// ============================================================================

#[derive(Debug, Clone)]
pub enum VecFilter {
    EqStr(usize, String),
    GeStr(usize, String),
    LeStr(usize, String),
    EqInt(usize, i64),
    GtInt(usize, i64),
    GeInt(usize, i64),
    LtInt(usize, i64),
    LeInt(usize, i64),
    GtReal(usize, f64),
    GeReal(usize, f64),
    LtReal(usize, f64),
    LeReal(usize, f64),
    And(Box<VecFilter>, Box<VecFilter>),
}

/// Resolve dictionary comparisons once per batch before filtering rows.
enum BoundFilter<'a> {
    AlwaysFalse,
    EqDictCode(usize, u32),
    DictCodeMask(usize, Vec<bool>),
    EqStrRaw(usize, &'a str),
    GeStrRaw(usize, &'a str),
    LeStrRaw(usize, &'a str),
    /// From the first to the second number, both included.
    IntRange(usize, i64, i64),
    GtReal(usize, f64),
    GeReal(usize, f64),
    LtReal(usize, f64),
    LeReal(usize, f64),
    And(Box<BoundFilter<'a>>, Box<BoundFilter<'a>>),
}

impl VecFilter {
    fn bind<'a>(&'a self, batch: &ColumnBatch) -> BoundFilter<'a> {
        match self {
            VecFilter::EqStr(ci, target) => match &batch.columns[*ci] {
                Some(ColumnVector::DictText { dict, .. }) => match dict.position(target) {
                    Some(code) => BoundFilter::EqDictCode(*ci, code as u32),
                    None => BoundFilter::AlwaysFalse,
                },
                _ => BoundFilter::EqStrRaw(*ci, target.as_str()),
            },
            VecFilter::GeStr(ci, target) => match &batch.columns[*ci] {
                Some(ColumnVector::DictText { dict, .. }) => {
                    let mask: Vec<bool> = (0..dict.len())
                        .map(|i| dict.as_str_at(i) >= target.as_str())
                        .collect();
                    if mask.iter().any(|&m| m) {
                        BoundFilter::DictCodeMask(*ci, mask)
                    } else {
                        BoundFilter::AlwaysFalse
                    }
                }
                _ => BoundFilter::GeStrRaw(*ci, target.as_str()),
            },
            VecFilter::LeStr(ci, target) => match &batch.columns[*ci] {
                Some(ColumnVector::DictText { dict, .. }) => {
                    let mask: Vec<bool> = (0..dict.len())
                        .map(|i| dict.as_str_at(i) <= target.as_str())
                        .collect();
                    if mask.iter().any(|&m| m) {
                        BoundFilter::DictCodeMask(*ci, mask)
                    } else {
                        BoundFilter::AlwaysFalse
                    }
                }
                _ => BoundFilter::LeStrRaw(*ci, target.as_str()),
            },
            VecFilter::EqInt(ci, v) => BoundFilter::IntRange(*ci, *v, *v),
            VecFilter::GtInt(ci, v) => match v.checked_add(1) {
                Some(low) => BoundFilter::IntRange(*ci, low, i64::MAX),
                None => BoundFilter::AlwaysFalse,
            },
            VecFilter::GeInt(ci, v) => BoundFilter::IntRange(*ci, *v, i64::MAX),
            VecFilter::LtInt(ci, v) => match v.checked_sub(1) {
                Some(high) => BoundFilter::IntRange(*ci, i64::MIN, high),
                None => BoundFilter::AlwaysFalse,
            },
            VecFilter::LeInt(ci, v) => BoundFilter::IntRange(*ci, i64::MIN, *v),
            VecFilter::GtReal(ci, v) => BoundFilter::GtReal(*ci, *v),
            VecFilter::GeReal(ci, v) => BoundFilter::GeReal(*ci, *v),
            VecFilter::LtReal(ci, v) => BoundFilter::LtReal(*ci, *v),
            VecFilter::LeReal(ci, v) => BoundFilter::LeReal(*ci, *v),
            VecFilter::And(a, b) => {
                let ba = a.bind(batch);
                let bb = b.bind(batch);
                match (ba, bb) {
                    (BoundFilter::AlwaysFalse, _) | (_, BoundFilter::AlwaysFalse) => {
                        BoundFilter::AlwaysFalse
                    }
                    (
                        BoundFilter::DictCodeMask(ci1, mut m1),
                        BoundFilter::DictCodeMask(ci2, m2),
                    ) if ci1 == ci2 && m1.len() == m2.len() => {
                        let mut any = false;
                        for (a, b) in m1.iter_mut().zip(m2.iter()) {
                            *a = *a && *b;
                            if *a {
                                any = true;
                            }
                        }
                        if any {
                            BoundFilter::DictCodeMask(ci1, m1)
                        } else {
                            BoundFilter::AlwaysFalse
                        }
                    }
                    (BoundFilter::IntRange(ci1, low1, high1), BoundFilter::IntRange(ci2, low2, high2)) if ci1 == ci2 => {
                        BoundFilter::IntRange(ci1, low1.max(low2), high1.min(high2))
                    }
                    (ba, bb) => BoundFilter::And(Box::new(ba), Box::new(bb)),
                }
            }
        }
    }
}

/// Clears the flags of the rows whose value is NULL or fails `test`. There is no branch per row,
/// which costs more than the test if the rows alternate.
pub(crate) fn keep_flags<T>(mask: &mut [bool], values: &[T], valid: Option<&[bool]>, test: impl Fn(&T) -> bool) {
    mask.iter_mut().zip(values).for_each(|(m, v)| *m &= test(v));
    if let Some(valid) = valid {
        mask.iter_mut().zip(valid).for_each(|(m, &ok)| *m &= ok);
    }
}

/// Appends the numbers of the rows whose flag is set.
pub(crate) fn flagged_rows(mask: &[bool], sel: &mut Vec<usize>) {
    for (c, chunk) in mask.chunks(64).enumerate() {
        let start = c * 64;
        // Tables are often sorted by time, so most chunks have all rows or none.
        match chunk.iter().map(|&m| m as u8).sum::<u8>() as usize {
            0 => {}
            n if n == chunk.len() => sel.extend(start..start + n),
            n => {
                let (mut rows, mut kept) = ([0; 64], 0);
                for (row, &m) in chunk.iter().enumerate() {
                    rows[kept & 63] = start + row;
                    kept += m as usize;
                }
                sel.extend_from_slice(&rows[..n]);
            }
        }
    }
}

impl<'a> BoundFilter<'a> {
    /// Clears the flags of the rows that do not pass.
    fn mask(&self, batch: &ColumnBatch, mask: &mut [bool]) {
        let texts = |ci: &usize, mask: &mut [bool], test: &dyn Fn(&str) -> bool| match &batch.columns[*ci] {
            Some(column @ ColumnVector::Text { data, .. }) => {
                mask.iter_mut().enumerate().for_each(|(row, m)| *m = *m && column.is_valid(row) && test(data.as_str_at(row)));
            }
            _ => mask.fill(false),
        };
        let reals = |ci: &usize, target: &f64, mask: &mut [bool], test: fn(Ordering) -> bool| match &batch.columns[*ci] {
            Some(ColumnVector::Float64 { data, valid }) => {
                keep_flags(mask, data, valid.as_deref(), |v| test(Value::Real(*v).sql_cmp(&Value::Real(*target))));
            }
            _ => mask.fill(false),
        };
        match self {
            BoundFilter::AlwaysFalse => mask.fill(false),
            BoundFilter::EqDictCode(ci, target) => match &batch.columns[*ci] {
                Some(ColumnVector::DictText { codes, valid, .. }) => {
                    keep_flags(mask, codes, valid.as_deref(), |code| code == target);
                }
                _ => mask.fill(false),
            },
            BoundFilter::DictCodeMask(ci, passes) => match &batch.columns[*ci] {
                Some(ColumnVector::DictText { codes, valid, .. }) => {
                    keep_flags(mask, codes, valid.as_deref(), |&code| passes.get(code as usize) == Some(&true));
                }
                _ => mask.fill(false),
            },
            BoundFilter::EqStrRaw(ci, target) => texts(ci, mask, &|s| s == *target),
            BoundFilter::GeStrRaw(ci, target) => texts(ci, mask, &|s| s >= *target),
            BoundFilter::LeStrRaw(ci, target) => texts(ci, mask, &|s| s <= *target),
            BoundFilter::IntRange(ci, low, high) => match &batch.columns[*ci] {
                Some(ColumnVector::Int64 { data, valid }) => {
                    keep_flags(mask, data, valid.as_deref(), |v| (low <= v) & (v <= high));
                }
                _ => mask.fill(false),
            },
            BoundFilter::GtReal(ci, target) => reals(ci, target, mask, Ordering::is_gt),
            BoundFilter::GeReal(ci, target) => reals(ci, target, mask, Ordering::is_ge),
            BoundFilter::LtReal(ci, target) => reals(ci, target, mask, Ordering::is_lt),
            BoundFilter::LeReal(ci, target) => reals(ci, target, mask, Ordering::is_le),
            BoundFilter::And(a, b) => {
                a.mask(batch, mask);
                b.mask(batch, mask);
            }
        }
    }
}

// ============================================================================
// Streaming Vectorized GROUP BY Table (Arena Hash + Columnar Accumulators)
// ============================================================================

/// Streaming vectorized GROUP BY accumulator (single-column and multi-column).
/// - Single `DictText` / `Text` column: resolves page dictionary codes once per distinct code into
///   an arena-backed open-addressing hash map (`StrGroupMap`), then updates contiguous columnar
///   accumulators (`VecAggCol`) with zero per-group heap allocations and zero rehashing on merge.
/// - Single `Int64` column: open-addressing integer group map + columnar accumulators.
/// - Multi-column keys: flat multi-dimensional code array when combined DictText cardinality <= 4096,
///   otherwise direct `ColumnVector` hash + probe.
pub struct VectorGroupTable {
    pub group_keys: Vec<VecGroupKey>,
    pub agg_kinds: Vec<VecAggKind>,
    str_keys: StrGroupMap,
    str_aggs: Vec<VecAggCol>,
    int_groups: HashMap<i64, Vec<VecAggAcc>>,
    int_keys: IntGroupMap,
    int_aggs: Vec<VecAggCol>,
    null_group: Option<Vec<VecAggAcc>>,
    global_group: Option<Vec<VecAggAcc>>,
    multi_groups: HashMap<u64, Vec<(Vec<Value>, Vec<VecAggAcc>)>, IdentityBuildHasher>,
    /// `is_full` says that rows are missing, because a page whose keys are not all texts with small
    /// dictionaries found more entries than this in `multi_groups`.
    pub(crate) max_groups: usize,
    pub(crate) is_full: bool,
    // Reusable per-worker scratch buffers (zero per-page allocations)
    scratch_code_to_gid: Vec<u32>,
    scratch_code_used: Vec<u8>,
    scratch_row_gids: Vec<u32>,
    scratch_sel: Vec<usize>,
}

impl VectorGroupTable {
    pub fn new(group_keys: Vec<VecGroupKey>, agg_kinds: Vec<VecAggKind>) -> Self {
        let global_group = if group_keys.is_empty() {
            Some(agg_kinds.iter().map(|&k| VecAggAcc::new(k)).collect())
        } else {
            None
        };
        let str_aggs = if group_keys.len() == 1 {
            agg_kinds.iter().map(|&k| VecAggCol::new(k)).collect()
        } else {
            Vec::new()
        };
        let int_aggs = if group_keys.len() == 1 {
            agg_kinds.iter().map(|&k| VecAggCol::new(k)).collect()
        } else {
            Vec::new()
        };
        VectorGroupTable {
            group_keys,
            agg_kinds,
            str_keys: StrGroupMap::new(),
            str_aggs,
            int_groups: HashMap::new(),
            int_keys: IntGroupMap::new(),
            int_aggs,
            null_group: None,
            global_group,
            multi_groups: HashMap::with_hasher(IdentityBuildHasher),
            max_groups: usize::MAX,
            is_full: false,
            scratch_code_to_gid: Vec::new(),
            scratch_code_used: Vec::new(),
            scratch_row_gids: Vec::new(),
            scratch_sel: Vec::new(),
        }
    }

    /// Estimated size of the groups as the rows that `into_groups` returns, which take more than
    /// the hash tables here.
    ///
    /// shortcut: visits every group for composite keys and for MIN, MAX, FIRST and LAST. Track the
    /// heap bytes on insert if a limited GROUP BY with millions of groups is too slow.
    pub(crate) fn mem_bytes(&self) -> usize {
        let accs_heap = |accs: &[VecAggAcc]| -> usize { accs.iter().map(VecAggAcc::heap_bytes).sum() };
        let row = 2 * (std::mem::size_of::<Vec<Value>>() + ALLOC_BYTES)
            + self.group_keys.len() * std::mem::size_of::<Value>()
            + self.agg_kinds.len() * std::mem::size_of::<VecAggAcc>();
        let mut groups = self.str_keys.len() + self.int_keys.len() + self.int_groups.len();
        let mut heap = self.str_keys.key_bytes.len();
        for (key, accs) in self.multi_groups.values().flatten() {
            groups += 1;
            heap += key.iter().map(value_heap_bytes).sum::<usize>() + accs_heap(accs);
        }
        let numeric = |k: &VecAggKind| {
            matches!(k, VecAggKind::CountStar | VecAggKind::Count(_) | VecAggKind::Sum(_) | VecAggKind::Avg(_))
        };
        if !self.agg_kinds.iter().all(numeric) {
            let single = self.null_group.iter().chain(&self.global_group);
            heap += self.int_groups.values().chain(single).map(|a| accs_heap(a)).sum::<usize>();
            for col in self.str_aggs.iter().chain(&self.int_aggs) {
                heap += col.heap_bytes();
            }
        }
        groups * row + heap
    }

    /// Number of groups to compare with a limit. Groups with several keys whose hashes collide count
    /// once. Four texts count once, because pages with dictionaries make them faster here.
    pub(crate) fn group_count(&self) -> usize {
        self.multi_groups.len() + self.int_keys.len() + self.str_keys.len() / 4
    }

    fn merge_multi_entry(&mut self, key: Vec<Value>, accs: Vec<VecAggAcc>) {
        let h = hash_value_tuple(&key);
        let bucket = self.multi_groups.entry(h).or_default();
        for (ek, eaccs) in bucket.iter_mut() {
            if ek.len() == key.len() && ek.iter().zip(&key).all(|(a, b)| a.sql_cmp(b).is_eq()) {
                for (ga, la) in eaccs.iter_mut().zip(&accs) {
                    ga.merge_from(la);
                }
                return;
            }
        }
        bucket.push((key, accs));
    }

    fn ingest_single_int_dense(
        &mut self,
        batch: &ColumnBatch,
        data: &[i64],
        valid: Option<&[bool]>,
    ) {
        let n = batch.row_count;
        let mut i = 0usize;
        while i < n {
            if let Some(bm) = valid {
                if !bm[i] {
                    let start = i;
                    i += 1;
                    while i < n && !bm[i] {
                        i += 1;
                    }
                    let accs = self.null_group.get_or_insert_with(|| {
                        self.agg_kinds.iter().map(|&ak| VecAggAcc::new(ak)).collect()
                    });
                    for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                        acc.update_batch_range(kind, batch, start, i);
                    }
                    continue;
                }
            }
            let k = data[i];
            let start = i;
            i += 1;
            match valid {
                None => {
                    while i < n && data[i] == k {
                        i += 1;
                    }
                }
                Some(bm) => {
                    while i < n && bm[i] && data[i] == k {
                        i += 1;
                    }
                }
            }
            let accs = self.int_groups.entry(k).or_insert_with(|| {
                self.agg_kinds.iter().map(|&ak| VecAggAcc::new(ak)).collect()
            });
            for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                acc.update_batch_range(kind, batch, start, i);
            }
        }
    }

    fn ingest_single_int_sel(
        &mut self,
        batch: &ColumnBatch,
        data: &[i64],
        valid: Option<&[bool]>,
    ) {
        let sel = &self.scratch_sel;
        let n = sel.len();
        let mut p = 0usize;
        while p < n {
            if let Some(bm) = valid {
                if !bm[sel[p]] {
                    let start = p;
                    p += 1;
                    while p < n && !bm[sel[p]] {
                        p += 1;
                    }
                    let accs = self.null_group.get_or_insert_with(|| {
                        self.agg_kinds.iter().map(|&ak| VecAggAcc::new(ak)).collect()
                    });
                    for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                        acc.update_batch_rows(kind, batch, &sel[start..p]);
                    }
                    continue;
                }
            }
            let k = data[sel[p]];
            let start = p;
            p += 1;
            match valid {
                None => {
                    while p < n && data[sel[p]] == k {
                        p += 1;
                    }
                }
                Some(bm) => {
                    while p < n && bm[sel[p]] && data[sel[p]] == k {
                        p += 1;
                    }
                }
            }
            let accs = self.int_groups.entry(k).or_insert_with(|| {
                self.agg_kinds.iter().map(|&ak| VecAggAcc::new(ak)).collect()
            });
            for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                acc.update_batch_rows(kind, batch, &sel[start..p]);
            }
        }
    }

    fn ingest_time_bucket_dense(
        &mut self,
        batch: &ColumnBatch,
        data: &[i64],
        valid: Option<&[bool]>,
        width: i64,
    ) -> Result<()> {
        let n = batch.row_count;
        let mut i = 0usize;
        while i < n {
            if let Some(bm) = valid {
                if !bm[i] {
                    let start = i;
                    i += 1;
                    while i < n && !bm[i] {
                        i += 1;
                    }
                    let accs = self.null_group.get_or_insert_with(|| {
                        self.agg_kinds.iter().map(|&ak| VecAggAcc::new(ak)).collect()
                    });
                    for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                        acc.update_batch_range(kind, batch, start, i);
                    }
                    continue;
                }
            }
            let bucket = eval_time_bucket_i64(data[i], width)?;
            let bucket_end = bucket.checked_add(width);
            let start = i;
            i += 1;
            // Consecutive timestamps inside [bucket, bucket + width) share the same bucket
            // without repeating integer division.
            match (valid, bucket_end) {
                (None, Some(end_ts)) => {
                    while i < n {
                        let ts = data[i];
                        if ts >= bucket && ts < end_ts {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
                (None, None) => {
                    while i < n && data[i] >= bucket {
                        i += 1;
                    }
                }
                (Some(bm), Some(end_ts)) => {
                    while i < n && bm[i] {
                        let ts = data[i];
                        if ts >= bucket && ts < end_ts {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
                (Some(bm), None) => {
                    while i < n && bm[i] && data[i] >= bucket {
                        i += 1;
                    }
                }
            }
            let accs = self.int_groups.entry(bucket).or_insert_with(|| {
                self.agg_kinds.iter().map(|&ak| VecAggAcc::new(ak)).collect()
            });
            for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                acc.update_batch_range(kind, batch, start, i);
            }
        }
        Ok(())
    }

    fn ingest_time_bucket_sel(
        &mut self,
        batch: &ColumnBatch,
        data: &[i64],
        valid: Option<&[bool]>,
        width: i64,
    ) -> Result<()> {
        let sel = &self.scratch_sel;
        let n = sel.len();
        let mut p = 0usize;
        while p < n {
            if let Some(bm) = valid {
                if !bm[sel[p]] {
                    let start = p;
                    p += 1;
                    while p < n && !bm[sel[p]] {
                        p += 1;
                    }
                    let accs = self.null_group.get_or_insert_with(|| {
                        self.agg_kinds.iter().map(|&ak| VecAggAcc::new(ak)).collect()
                    });
                    for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                        acc.update_batch_rows(kind, batch, &sel[start..p]);
                    }
                    continue;
                }
            }
            let bucket = eval_time_bucket_i64(data[sel[p]], width)?;
            let bucket_end = bucket.checked_add(width);
            let start = p;
            p += 1;
            match (valid, bucket_end) {
                (None, Some(end_ts)) => {
                    while p < n {
                        let ts = data[sel[p]];
                        if ts >= bucket && ts < end_ts {
                            p += 1;
                        } else {
                            break;
                        }
                    }
                }
                (None, None) => {
                    while p < n && data[sel[p]] >= bucket {
                        p += 1;
                    }
                }
                (Some(bm), Some(end_ts)) => {
                    while p < n && bm[sel[p]] {
                        let ts = data[sel[p]];
                        if ts >= bucket && ts < end_ts {
                            p += 1;
                        } else {
                            break;
                        }
                    }
                }
                (Some(bm), None) => {
                    while p < n && bm[sel[p]] && data[sel[p]] >= bucket {
                        p += 1;
                    }
                }
            }
            let accs = self.int_groups.entry(bucket).or_insert_with(|| {
                self.agg_kinds.iter().map(|&ak| VecAggAcc::new(ak)).collect()
            });
            for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                acc.update_batch_rows(kind, batch, &sel[start..p]);
            }
        }
        Ok(())
    }

    fn ingest_int_arith_dense(
        &mut self,
        batch: &ColumnBatch,
        data: &[i64],
        valid: Option<&[bool]>,
        op: VecIntOp,
        rhs: i64,
    ) -> Result<()> {
        let n = batch.row_count;
        let mut i = 0usize;
        let mut next_key: Option<i64> = None;
        while i < n {
            if let Some(bm) = valid {
                if !bm[i] {
                    next_key = None;
                    let start = i;
                    i += 1;
                    while i < n && !bm[i] {
                        i += 1;
                    }
                    let accs = self.null_group.get_or_insert_with(|| {
                        self.agg_kinds.iter().map(|&ak| VecAggAcc::new(ak)).collect()
                    });
                    for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                        acc.update_batch_range(kind, batch, start, i);
                    }
                    continue;
                }
            }
            let key = match next_key.take() {
                Some(k) => k,
                None => eval_int_arith_i64(data[i], op, rhs)?,
            };
            let start = i;
            i += 1;
            while i < n && valid.map_or(true, |bm| bm[i]) {
                let k = eval_int_arith_i64(data[i], op, rhs)?;
                if k == key {
                    i += 1;
                } else {
                    next_key = Some(k);
                    break;
                }
            }
            let accs = self.int_groups.entry(key).or_insert_with(|| {
                self.agg_kinds.iter().map(|&ak| VecAggAcc::new(ak)).collect()
            });
            for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                acc.update_batch_range(kind, batch, start, i);
            }
        }
        Ok(())
    }

    fn ingest_int_arith_sel(
        &mut self,
        batch: &ColumnBatch,
        data: &[i64],
        valid: Option<&[bool]>,
        op: VecIntOp,
        rhs: i64,
    ) -> Result<()> {
        let sel = &self.scratch_sel;
        let n = sel.len();
        let mut p = 0usize;
        let mut next_key: Option<i64> = None;
        while p < n {
            if let Some(bm) = valid {
                if !bm[sel[p]] {
                    next_key = None;
                    let start = p;
                    p += 1;
                    while p < n && !bm[sel[p]] {
                        p += 1;
                    }
                    let accs = self.null_group.get_or_insert_with(|| {
                        self.agg_kinds.iter().map(|&ak| VecAggAcc::new(ak)).collect()
                    });
                    for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                        acc.update_batch_rows(kind, batch, &sel[start..p]);
                    }
                    continue;
                }
            }
            let key = match next_key.take() {
                Some(k) => k,
                None => eval_int_arith_i64(data[sel[p]], op, rhs)?,
            };
            let start = p;
            p += 1;
            while p < n && valid.map_or(true, |bm| bm[sel[p]]) {
                let k = eval_int_arith_i64(data[sel[p]], op, rhs)?;
                if k == key {
                    p += 1;
                } else {
                    next_key = Some(k);
                    break;
                }
            }
            let accs = self.int_groups.entry(key).or_insert_with(|| {
                self.agg_kinds.iter().map(|&ak| VecAggAcc::new(ak)).collect()
            });
            for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                acc.update_batch_rows(kind, batch, &sel[start..p]);
            }
        }
        Ok(())
    }

    pub fn ingest_batch(
        &mut self,
        batch: &ColumnBatch,
        deleted_slots: &[u32],
        filter: Option<&VecFilter>,
    ) -> Result<()> {
        if batch.row_count == 0 {
            return Ok(());
        }
        let bound_filter = filter.map(|f| f.bind(batch));
        if matches!(bound_filter, Some(BoundFilter::AlwaysFalse)) {
            return Ok(());
        }

        let unfiltered = bound_filter.is_none() && deleted_slots.is_empty();

        // Fast dense global aggregation: zero SelectionVector allocation, column-major loops.
        if self.group_keys.is_empty() && unfiltered {
            let accs = self.global_group.as_mut().unwrap();
            for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                acc.update_batch_dense(kind, batch);
            }
            return Ok(());
        }

        // Build selection vector only when filtered or when deleted_slots is non-empty.
        let use_sel = !unfiltered;
        if use_sel {
            self.scratch_sel.clear();
            match &bound_filter {
                Some(filter) => {
                    let mut mask = vec![true; batch.row_count];
                    filter.mask(batch, &mut mask);
                    flagged_rows(&mask, &mut self.scratch_sel);
                }
                None => self.scratch_sel.extend(0..batch.row_count),
            }
            if !deleted_slots.is_empty() {
                let mut deleted = deleted_slots.iter().map(|&slot| slot as usize).peekable();
                self.scratch_sel.retain(|&row| {
                    while deleted.next_if(|&slot| slot < row).is_some() {}
                    deleted.peek() != Some(&row)
                });
            }
            if self.scratch_sel.is_empty() {
                return Ok(());
            }
        }

        // GLOBAL GROUPING (0 group columns, filtered or with deleted_slots)
        if self.group_keys.is_empty() {
            let accs = self.global_group.as_mut().unwrap();
            for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                acc.update_batch_rows(kind, batch, &self.scratch_sel);
            }
            return Ok(());
        }

        if let [key] = self.group_keys[..] {
            let gc = key.col_idx();
            let is_timed = |k: &VecAggKind| matches!(k, VecAggKind::First { .. } | VecAggKind::Last { .. });
            // The keys of the chosen rows. Pages without a filter add up runs of equal keys instead,
            // which decides the last digits of a REAL sum, and one query must not do both.
            let mut computed = None;
            match &batch.columns[gc] {
                Some(ColumnVector::Int64 { data, valid })
                    if filter.is_some() && !matches!(key, VecGroupKey::Column(_)) && !self.agg_kinds.iter().any(is_timed) =>
                {
                    let mut keys = vec![0; batch.row_count];
                    for &row in self.scratch_sel.iter().filter(|&&row| valid.as_ref().map_or(true, |v| v[row])) {
                        keys[row] = match key {
                            VecGroupKey::TimeBucket { width, .. } => eval_time_bucket_i64(data[row], width)?,
                            VecGroupKey::IntArith { op, rhs, .. } => eval_int_arith_i64(data[row], op, rhs)?,
                            VecGroupKey::Column(_) => data[row],
                        };
                    }
                    computed = Some(keys);
                }
                Some(ColumnVector::Int64 { data, valid }) => {
                    let valid = valid.as_deref();
                    match key {
                        VecGroupKey::TimeBucket { width, .. } => {
                            if use_sel {
                                self.ingest_time_bucket_sel(batch, data, valid, width)?;
                            } else {
                                self.ingest_time_bucket_dense(batch, data, valid, width)?;
                            }
                            return Ok(());
                        }
                        VecGroupKey::IntArith { op, rhs, .. } => {
                            if use_sel {
                                self.ingest_int_arith_sel(batch, data, valid, op, rhs)?;
                            } else {
                                self.ingest_int_arith_dense(batch, data, valid, op, rhs)?;
                            }
                            return Ok(());
                        }
                        VecGroupKey::Column(_) => {
                            // FIRST and LAST can compare timestamps across an entire run.
                            if self.agg_kinds.iter().any(is_timed) {
                                if use_sel {
                                    self.ingest_single_int_sel(batch, data, valid);
                                } else {
                                    self.ingest_single_int_dense(batch, data, valid);
                                }
                                return Ok(());
                            }
                        }
                    }
                }
                Some(_) => match key {
                    VecGroupKey::TimeBucket { .. } => {
                        return Err(Error::Sql("TIME_BUCKET expects an INTEGER Unix timestamp".into()));
                    }
                    VecGroupKey::IntArith { .. } => {
                        return Err(Error::Sql("Expected INTEGER column for arithmetic key".into()));
                    }
                    VecGroupKey::Column(_) => {}
                },
                None => {}
            }
            match &batch.columns[gc] {
                None => {
                    let accs = self.null_group.get_or_insert_with(|| {
                        self.agg_kinds.iter().map(|&k| VecAggAcc::new(k)).collect()
                    });
                    if use_sel {
                        for &row in &self.scratch_sel {
                            for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                                acc.update_batch(kind, batch, row);
                            }
                        }
                    } else {
                        for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                            acc.update_batch_dense(kind, batch);
                        }
                    }
                    return Ok(());
                }
                Some(ColumnVector::DictText { dict, codes, valid }) => {
                    let dlen = dict.len();
                    if self.str_keys.is_empty() && dlen > 0 {
                        self.str_keys.reserve_for(dlen, dict.byte_len());
                    }
                    let row_n = if use_sel {
                        self.scratch_sel.len()
                    } else {
                        batch.row_count
                    };
                    self.scratch_row_gids.clear();
                    self.scratch_row_gids.reserve(row_n);

                    let mut has_null = false;
                    let code_to_gid = &mut self.scratch_code_to_gid;
                    let code_used = &mut self.scratch_code_used;
                    let row_gids = &mut self.scratch_row_gids;
                    let str_keys = &mut self.str_keys;

                    match (valid.as_deref(), use_sel) {
                        (None, false) => {
                            // Unfiltered non-null DictText: mark used codes, resolve dict sequentially
                            // (eliminates per-code branch mispredictions), then map codes -> row_gids.
                            code_used.clear();
                            code_used.resize(dlen, 0);
                            for &raw_code in &codes[..batch.row_count] {
                                let c = raw_code as usize;
                                if c < dlen {
                                    code_used[c] = 1;
                                } else {
                                    has_null = true;
                                }
                            }
                            code_to_gid.clear();
                            code_to_gid.resize(dlen, EMPTY_SLOT);
                            for code in 0..dlen {
                                if code_used[code] != 0 {
                                    let (g, _) = str_keys.get_or_insert(dict.as_str_at(code));
                                    code_to_gid[code] = g as u32;
                                }
                            }
                            if !has_null {
                                for &raw_code in &codes[..batch.row_count] {
                                    row_gids.push(code_to_gid[raw_code as usize]);
                                }
                            } else {
                                for &raw_code in &codes[..batch.row_count] {
                                    let c = raw_code as usize;
                                    if c < dlen {
                                        row_gids.push(code_to_gid[c]);
                                    } else {
                                        row_gids.push(NULL_GID);
                                    }
                                }
                            }
                        }
                        (Some(bm), false) => {
                            code_used.clear();
                            code_used.resize(dlen, 0);
                            for (&raw_code, &ok) in
                                codes[..batch.row_count].iter().zip(&bm[..batch.row_count])
                            {
                                let c = raw_code as usize;
                                if ok && c < dlen {
                                    code_used[c] = 1;
                                } else {
                                    has_null = true;
                                }
                            }
                            code_to_gid.clear();
                            code_to_gid.resize(dlen, EMPTY_SLOT);
                            for code in 0..dlen {
                                if code_used[code] != 0 {
                                    let (g, _) = str_keys.get_or_insert(dict.as_str_at(code));
                                    code_to_gid[code] = g as u32;
                                }
                            }
                            for (&raw_code, &ok) in
                                codes[..batch.row_count].iter().zip(&bm[..batch.row_count])
                            {
                                let c = raw_code as usize;
                                if ok && c < dlen {
                                    row_gids.push(code_to_gid[c]);
                                } else {
                                    row_gids.push(NULL_GID);
                                }
                            }
                        }
                        (None, true) => {
                            code_to_gid.clear();
                            code_to_gid.resize(dlen, EMPTY_SLOT);
                            for &row in &self.scratch_sel {
                                let code = codes[row] as usize;
                                if code < dlen {
                                    let mut gid = code_to_gid[code];
                                    if gid == EMPTY_SLOT {
                                        let (g, _) = str_keys.get_or_insert(dict.as_str_at(code));
                                        gid = g as u32;
                                        code_to_gid[code] = gid;
                                    }
                                    row_gids.push(gid);
                                } else {
                                    has_null = true;
                                    row_gids.push(NULL_GID);
                                }
                            }
                        }
                        (Some(bm), true) => {
                            code_to_gid.clear();
                            code_to_gid.resize(dlen, EMPTY_SLOT);
                            for &row in &self.scratch_sel {
                                let code = codes[row] as usize;
                                if bm[row] && code < dlen {
                                    let mut gid = code_to_gid[code];
                                    if gid == EMPTY_SLOT {
                                        let (g, _) = str_keys.get_or_insert(dict.as_str_at(code));
                                        gid = g as u32;
                                        code_to_gid[code] = gid;
                                    }
                                    row_gids.push(gid);
                                } else {
                                    has_null = true;
                                    row_gids.push(NULL_GID);
                                }
                            }
                        }
                    }

                    let new_group_count = self.str_keys.len();
                    for col in &mut self.str_aggs {
                        col.resize_empty(new_group_count);
                    }
                    if has_null && self.null_group.is_none() {
                        self.null_group = Some(
                            self.agg_kinds.iter().map(|&k| VecAggAcc::new(k)).collect(),
                        );
                    }
                    let sel_opt = if use_sel {
                        Some(self.scratch_sel.as_slice())
                    } else {
                        None
                    };
                    for (ai, (agg_col, &kind)) in
                        self.str_aggs.iter_mut().zip(&self.agg_kinds).enumerate()
                    {
                        let null_acc = self.null_group.as_mut().map(|v| &mut v[ai]);
                        agg_col.update_rows(
                            kind,
                            batch,
                            sel_opt,
                            &self.scratch_row_gids,
                            has_null,
                            null_acc,
                        );
                    }
                    return Ok(());
                }
                Some(ColumnVector::Text { data, valid }) => {
                    if self.str_keys.is_empty() && batch.row_count > 0 {
                        self.str_keys
                            .reserve_for(batch.row_count / 2, data.byte_len() / 2);
                    }
                    let row_n = if use_sel {
                        self.scratch_sel.len()
                    } else {
                        batch.row_count
                    };
                    self.scratch_row_gids.clear();
                    self.scratch_row_gids.reserve(row_n);

                    let mut has_null = false;
                    let row_gids = &mut self.scratch_row_gids;
                    let str_keys = &mut self.str_keys;

                    match (valid.as_deref(), use_sel) {
                        (None, false) => {
                            for row in 0..batch.row_count {
                                let (g, _) = str_keys.get_or_insert(data.as_str_at(row));
                                row_gids.push(g as u32);
                            }
                        }
                        (Some(bm), false) => {
                            for (row, &ok) in bm[..batch.row_count].iter().enumerate() {
                                if ok {
                                    let (g, _) = str_keys.get_or_insert(data.as_str_at(row));
                                    row_gids.push(g as u32);
                                } else {
                                    has_null = true;
                                    row_gids.push(NULL_GID);
                                }
                            }
                        }
                        (None, true) => {
                            for &row in &self.scratch_sel {
                                let (g, _) = str_keys.get_or_insert(data.as_str_at(row));
                                row_gids.push(g as u32);
                            }
                        }
                        (Some(bm), true) => {
                            for &row in &self.scratch_sel {
                                if bm[row] {
                                    let (g, _) = str_keys.get_or_insert(data.as_str_at(row));
                                    row_gids.push(g as u32);
                                } else {
                                    has_null = true;
                                    row_gids.push(NULL_GID);
                                }
                            }
                        }
                    }

                    let new_group_count = self.str_keys.len();
                    for col in &mut self.str_aggs {
                        col.resize_empty(new_group_count);
                    }
                    if has_null && self.null_group.is_none() {
                        self.null_group = Some(
                            self.agg_kinds.iter().map(|&k| VecAggAcc::new(k)).collect(),
                        );
                    }
                    let sel_opt = if use_sel {
                        Some(self.scratch_sel.as_slice())
                    } else {
                        None
                    };
                    for (ai, (agg_col, &kind)) in
                        self.str_aggs.iter_mut().zip(&self.agg_kinds).enumerate()
                    {
                        let null_acc = self.null_group.as_mut().map(|v| &mut v[ai]);
                        agg_col.update_rows(
                            kind,
                            batch,
                            sel_opt,
                            &self.scratch_row_gids,
                            has_null,
                            null_acc,
                        );
                    }
                    return Ok(());
                }
                Some(ColumnVector::Int64 { data, valid }) => {
                    let data = computed.as_ref().unwrap_or(data);
                    let row_n = if use_sel {
                        self.scratch_sel.len()
                    } else {
                        batch.row_count
                    };
                    self.scratch_row_gids.clear();
                    self.scratch_row_gids.reserve(row_n);

                    let mut has_null = false;
                    let row_gids = &mut self.scratch_row_gids;
                    let int_keys = &mut self.int_keys;

                    match (valid.as_deref(), use_sel) {
                        (None, false) => {
                            let keys = data[..batch.row_count].iter().copied();
                            number_ints(keys, row_n, int_keys, &mut self.scratch_code_to_gid, row_gids);
                        }
                        (Some(bm), false) => {
                            for (&k, &ok) in
                                data[..batch.row_count].iter().zip(&bm[..batch.row_count])
                            {
                                if ok {
                                    let (g, _) = int_keys.get_or_insert(k);
                                    row_gids.push(g as u32);
                                } else {
                                    has_null = true;
                                    row_gids.push(NULL_GID);
                                }
                            }
                        }
                        (None, true) => {
                            let keys = self.scratch_sel.iter().map(|&row| data[row]);
                            number_ints(keys, row_n, int_keys, &mut self.scratch_code_to_gid, row_gids);
                        }
                        (Some(bm), true) => {
                            for &row in &self.scratch_sel {
                                if bm[row] {
                                    let (g, _) = int_keys.get_or_insert(data[row]);
                                    row_gids.push(g as u32);
                                } else {
                                    has_null = true;
                                    row_gids.push(NULL_GID);
                                }
                            }
                        }
                    }

                    let new_group_count = self.int_keys.len();
                    for col in &mut self.int_aggs {
                        col.resize_empty(new_group_count);
                    }
                    if has_null && self.null_group.is_none() {
                        self.null_group = Some(
                            self.agg_kinds.iter().map(|&k| VecAggAcc::new(k)).collect(),
                        );
                    }
                    let sel_opt = if use_sel {
                        Some(self.scratch_sel.as_slice())
                    } else {
                        None
                    };
                    for (ai, (agg_col, &kind)) in
                        self.int_aggs.iter_mut().zip(&self.agg_kinds).enumerate()
                    {
                        let null_acc = self.null_group.as_mut().map(|v| &mut v[ai]);
                        agg_col.update_rows(
                            kind,
                            batch,
                            sel_opt,
                            &self.scratch_row_gids,
                            has_null,
                            null_acc,
                        );
                    }
                    return Ok(());
                }
                Some(_) => {
                    // Float64 / Blob single-column grouping falls through to multi_groups below.
                }
            }
        }

        // Build scratch_sel for multi-column path if it wasn't populated yet.
        if !use_sel {
            self.scratch_sel.clear();
            self.scratch_sel.extend(0..batch.row_count);
        }

        // MULTI-COLUMN (or Float64/Blob single-column) VECTORIZED GROUPING
        // Fast path: all group keys are plain DictText columns with small combined cardinality <= 4096
        let mut dict_dims: Option<Vec<(&TextBuffer, &[u32], Option<&[bool]>, usize)>> =
            Some(Vec::with_capacity(self.group_keys.len()));
        let mut total_slots = 1usize;
        for &gk in &self.group_keys {
            if let VecGroupKey::Column(gc) = gk {
                if let Some(ColumnVector::DictText { dict, codes, valid }) = &batch.columns[gc] {
                    let stride = dict.len() + 1; // last slot reserved for NULL
                    match total_slots.checked_mul(stride) {
                        Some(next) if next <= 4096 => {
                            total_slots = next;
                            dict_dims.as_mut().unwrap().push((
                                dict,
                                codes.as_slice(),
                                valid.as_deref(),
                                stride,
                            ));
                        }
                        _ => {
                            dict_dims = None;
                            break;
                        }
                    }
                } else {
                    dict_dims = None;
                    break;
                }
            } else {
                dict_dims = None;
                break;
            }
        }

        if let Some(dims) = dict_dims {
            let mut local: Vec<Option<Vec<VecAggAcc>>> = vec![None; total_slots];
            let mut touched: Vec<usize> = Vec::new();
            for &row in &self.scratch_sel {
                let mut flat_idx = 0usize;
                for &(dict, codes, valid, stride) in &dims {
                    let raw_c = codes[row] as usize;
                    let c = if valid.map(|bm| !bm[row]).unwrap_or(false) || raw_c >= dict.len() {
                        stride - 1
                    } else {
                        raw_c
                    };
                    flat_idx = flat_idx * stride + c;
                }
                if flat_idx >= total_slots {
                    continue;
                }
                let slot = &mut local[flat_idx];
                if slot.is_none() {
                    touched.push(flat_idx);
                    *slot = Some(self.agg_kinds.iter().map(|&k| VecAggAcc::new(k)).collect());
                }
                let accs = slot.as_mut().unwrap();
                for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                    acc.update_batch(kind, batch, row);
                }
            }
            for flat_idx in touched {
                let accs = local[flat_idx].take().unwrap();
                let mut rem = flat_idx;
                let mut key = vec![Value::Null; dims.len()];
                for d_i in (0..dims.len()).rev() {
                    let (dict, _, _, stride) = dims[d_i];
                    let c = rem % stride;
                    rem /= stride;
                    if c < dict.len() {
                        key[d_i] = Value::Text(dict.as_str_at(c).to_owned());
                    }
                }
                self.merge_multi_entry(key, accs);
            }
            return Ok(());
        }

        // General multi-column path. Materialize any derived expression keys on surviving rows,
        // then hash and probe directly from ColumnVector slices.
        let mut derived: Vec<Option<ColumnVector>> = Vec::with_capacity(self.group_keys.len());
        for &gk in &self.group_keys {
            match gk {
                VecGroupKey::Column(_) => derived.push(None),
                VecGroupKey::TimeBucket { col, width } => match &batch.columns[col] {
                    None => derived.push(None),
                    Some(ColumnVector::Int64 { data, valid }) => {
                        let mut out = vec![0i64; batch.row_count];
                        for &row in &self.scratch_sel {
                            if valid.as_ref().map_or(true, |bm| bm[row]) {
                                out[row] = eval_time_bucket_i64(data[row], width)?;
                            }
                        }
                        derived.push(Some(ColumnVector::Int64 {
                            data: out,
                            valid: valid.clone(),
                        }));
                    }
                    Some(_) => {
                        return Err(Error::Sql(
                            "TIME_BUCKET expects an INTEGER Unix timestamp".into(),
                        ));
                    }
                },
                VecGroupKey::IntArith { col, op, rhs } => match &batch.columns[col] {
                    None => derived.push(None),
                    Some(ColumnVector::Int64 { data, valid }) => {
                        let mut out = vec![0i64; batch.row_count];
                        for &row in &self.scratch_sel {
                            if valid.as_ref().map_or(true, |bm| bm[row]) {
                                out[row] = eval_int_arith_i64(data[row], op, rhs)?;
                            }
                        }
                        derived.push(Some(ColumnVector::Int64 {
                            data: out,
                            valid: valid.clone(),
                        }));
                    }
                    Some(_) => {
                        return Err(Error::Sql("Expected INTEGER column for arithmetic key".into()));
                    }
                },
            }
        }

        let key_vecs: Vec<Option<&ColumnVector>> = self
            .group_keys
            .iter()
            .enumerate()
            .map(|(i, &gk)| match gk {
                VecGroupKey::Column(gc) => batch.columns[gc].as_ref(),
                VecGroupKey::TimeBucket { .. } | VecGroupKey::IntArith { .. } => {
                    derived[i].as_ref()
                }
            })
            .collect();

        for &row in &self.scratch_sel {
            if self.multi_groups.len() > self.max_groups {
                self.is_full = true;
                return Ok(());
            }
            let mut h = 0x517c_c1b7_2722_0a95u64;
            for kv in &key_vecs {
                let ch = kv
                    .map(|cv| cv.hash_or_null_at(row))
                    .unwrap_or(0x9e37_79b9_7f4a_7c15);
                h = combine_key_hash(h, ch);
            }
            let bucket = self.multi_groups.entry(h).or_default();
            let mut found_idx: Option<usize> = None;
            for (bi, (ek, _)) in bucket.iter().enumerate() {
                let mut eq = true;
                for (k_pos, kv) in key_vecs.iter().enumerate() {
                    let matched = match kv {
                        Some(cv) => cv.eq_or_null_at(row, &ek[k_pos]),
                        None => ek[k_pos].is_null(),
                    };
                    if !matched {
                        eq = false;
                        break;
                    }
                }
                if eq {
                    found_idx = Some(bi);
                    break;
                }
            }
            let accs = if let Some(bi) = found_idx {
                &mut bucket[bi].1
            } else {
                let mut key = Vec::with_capacity(key_vecs.len());
                for kv in &key_vecs {
                    let v = kv.map(|cv| cv.get_value(row)).unwrap_or(Value::Null);
                    key.push(v);
                }
                let fresh: Vec<VecAggAcc> =
                    self.agg_kinds.iter().map(|&k| VecAggAcc::new(k)).collect();
                bucket.push((key, fresh));
                &mut bucket.last_mut().unwrap().1
            };
            for (acc, &kind) in accs.iter_mut().zip(&self.agg_kinds) {
                acc.update_batch(kind, batch, row);
            }
        }
        Ok(())
    }

    pub fn merge_from(&mut self, other: VectorGroupTable) {
        if let (Some(ref mut g_self), Some(ref g_other)) =
            (&mut self.global_group, &other.global_group)
        {
            for (a, b) in g_self.iter_mut().zip(g_other) {
                a.merge_from(b);
            }
        }
        if !other.str_keys.is_empty() {
            if self.str_keys.is_empty() {
                self.str_keys = other.str_keys;
                self.str_aggs = other.str_aggs;
            } else {
                let other_len = other.str_keys.len();
                self.str_keys
                    .reserve_slots_for(self.str_keys.len().max(other_len));
                let mut dst_gids: Vec<u32> = Vec::with_capacity(other_len);
                for src_gid in 0..other_len {
                    let k = other.str_keys.key(src_gid);
                    let h = other.str_keys.hash(src_gid);
                    let (dg, _) = self.str_keys.get_or_insert_with_hash(k, h);
                    dst_gids.push(dg as u32);
                }
                let new_total = self.str_keys.len();
                for (dst_col, src_col) in self.str_aggs.iter_mut().zip(&other.str_aggs) {
                    dst_col.resize_empty(new_total);
                    dst_col.merge_from_mapped(src_col, &dst_gids);
                }
            }
        }
        for (k, accs) in other.int_groups {
            if let Some(existing) = self.int_groups.get_mut(&k) {
                for (a, b) in existing.iter_mut().zip(&accs) {
                    a.merge_from(b);
                }
            } else {
                self.int_groups.insert(k, accs);
            }
        }
        if !other.int_keys.is_empty() {
            if self.int_keys.is_empty() {
                self.int_keys = other.int_keys;
                self.int_aggs = other.int_aggs;
            } else {
                let other_len = other.int_keys.len();
                self.int_keys
                    .reserve_slots_for(self.int_keys.len().max(other_len));
                let mut dst_gids: Vec<u32> = Vec::with_capacity(other_len);
                for &k in &other.int_keys.keys {
                    let (dg, _) = self.int_keys.get_or_insert(k);
                    dst_gids.push(dg as u32);
                }
                let new_total = self.int_keys.len();
                for (dst_col, src_col) in self.int_aggs.iter_mut().zip(&other.int_aggs) {
                    dst_col.resize_empty(new_total);
                    dst_col.merge_from_mapped(src_col, &dst_gids);
                }
            }
        }
        if let Some(o_null) = other.null_group {
            if let Some(ref mut s_null) = self.null_group {
                for (a, b) in s_null.iter_mut().zip(&o_null) {
                    a.merge_from(b);
                }
            } else {
                self.null_group = Some(o_null);
            }
        }
        for (_, entries) in other.multi_groups {
            for (key, accs) in entries {
                self.merge_multi_entry(key, accs);
            }
        }
    }

    /// The keys and values of the groups, where an integer SUM that does not fit in an `i64` is a
    /// REAL.
    pub fn into_groups(self) -> Vec<(Vec<Value>, Vec<Value>)> {
        if let Some(g) = self.global_group {
            return vec![(Vec::new(), g.iter().map(|a| a.finalize()).collect())];
        }
        let approx = self.str_keys.len()
            + self.int_keys.len()
            + self.int_groups.len()
            + usize::from(self.null_group.is_some())
            + self.multi_groups.len();
        let mut out = Vec::with_capacity(approx);
        let num_aggs = self.agg_kinds.len();

        for gid in 0..self.str_keys.len() {
            let mut vals = Vec::with_capacity(num_aggs);
            for col in &self.str_aggs {
                vals.push(col.finalize_at(gid));
            }
            out.push((vec![Value::Text(self.str_keys.key(gid).to_owned())], vals));
        }
        for (k, accs) in self.int_groups {
            out.push((
                vec![Value::Integer(k)],
                accs.iter().map(|a| a.finalize()).collect(),
            ));
        }
        for gid in 0..self.int_keys.len() {
            let mut vals = Vec::with_capacity(num_aggs);
            for col in &self.int_aggs {
                vals.push(col.finalize_at(gid));
            }
            out.push((vec![Value::Integer(self.int_keys.keys[gid])], vals));
        }
        if let Some(accs) = self.null_group {
            if self.multi_groups.is_empty() {
                out.push((
                    vec![Value::Null],
                    accs.iter().map(|a| a.finalize()).collect(),
                ));
            } else {
                // Merge into multi_groups so [Value::Null] can never be emitted twice.
                let mut merged = self.multi_groups;
                let h = hash_value_tuple(&[Value::Null]);
                let bucket = merged.entry(h).or_default();
                if let Some((_, existing)) = bucket
                    .iter_mut()
                    .find(|(ek, _)| ek.len() == 1 && ek[0].is_null())
                {
                    for (ea, na) in existing.iter_mut().zip(&accs) {
                        ea.merge_from(na);
                    }
                } else {
                    bucket.push((vec![Value::Null], accs));
                }
                for (_, entries) in merged {
                    for (key, accs) in entries {
                        out.push((key, accs.iter().map(|a| a.finalize()).collect()));
                    }
                }
                return out;
            }
        }
        for (_, entries) in self.multi_groups {
            for (key, accs) in entries {
                out.push((key, accs.iter().map(|a| a.finalize()).collect()));
            }
        }
        out
    }
}

/// The groups of a `VectorGroupTable`. Those with one key stay in columns, so that only the groups
/// of the result become values.
pub(crate) enum TypedGroups {
    Columns(VectorGroupTable),
    Rows(Vec<(Vec<Value>, Vec<Value>)>),
}

impl TypedGroups {
    pub(crate) fn new(table: VectorGroupTable) -> Self {
        if table.group_keys.len() == 1 && table.multi_groups.is_empty() && table.int_groups.is_empty() {
            TypedGroups::Columns(table)
        } else {
            TypedGroups::Rows(table.into_groups())
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            TypedGroups::Columns(t) => t.str_keys.len() + t.int_keys.len() + usize::from(t.null_group.is_some()),
            TypedGroups::Rows(rows) => rows.len(),
        }
    }

    /// Key `k` of a group. The groups have the order of `into_groups`.
    pub(crate) fn key(&self, group: usize, k: usize) -> Cow<'_, Value> {
        match self {
            TypedGroups::Rows(rows) => Cow::Borrowed(&rows[group].0[k]),
            TypedGroups::Columns(t) if group < t.str_keys.len() => {
                Cow::Owned(Value::Text(t.str_keys.key(group).to_owned()))
            }
            TypedGroups::Columns(t) => {
                Cow::Owned(t.int_keys.keys.get(group - t.str_keys.len()).map_or(Value::Null, |&key| Value::Integer(key)))
            }
        }
    }

    /// Aggregate `a` of a group.
    pub(crate) fn agg(&self, group: usize, a: usize) -> Cow<'_, Value> {
        let t = match self {
            TypedGroups::Rows(rows) => return Cow::Borrowed(&rows[group].1[a]),
            TypedGroups::Columns(t) => t,
        };
        let texts = t.str_keys.len();
        Cow::Owned(match &t.null_group {
            _ if group < texts => t.str_aggs[a].finalize_at(group),
            Some(null) if group == texts + t.int_keys.len() => null[a].finalize(),
            _ => t.int_aggs[a].finalize_at(group - texts),
        })
    }

    /// Whether the integer SUM `a` of some group does not fit in an `i64`.
    pub(crate) fn overflowed(&self, a: usize) -> bool {
        let is_real = |v: &Value| matches!(v, Value::Real(_));
        match self {
            TypedGroups::Rows(rows) => rows.iter().any(|(_, aggs)| is_real(&aggs[a])),
            TypedGroups::Columns(t) => {
                t.str_aggs[a].overflowed()
                    || t.int_aggs[a].overflowed()
                    || t.null_group.as_ref().is_some_and(|null| is_real(&null[a].finalize()))
            }
        }
    }

    pub(crate) fn mem_bytes(&self) -> usize {
        match self {
            TypedGroups::Columns(t) => t.mem_bytes(),
            TypedGroups::Rows(rows) => rows.iter().map(|(k, a)| 2 * (values_bytes(k) + values_bytes(a))).sum(),
        }
    }

    /// Moves the values of a group out.
    pub(crate) fn take(&mut self, group: usize) -> (Vec<Value>, Vec<Value>) {
        match self {
            TypedGroups::Rows(rows) => std::mem::take(&mut rows[group]),
            TypedGroups::Columns(t) => {
                let aggs = 0..t.agg_kinds.len();
                (vec![self.key(group, 0).into_owned()], aggs.map(|a| self.agg(group, a).into_owned()).collect())
            }
        }
    }

    pub(crate) fn into_rows(mut self) -> Vec<(Vec<Value>, Vec<Value>)> {
        (0..self.len()).map(|group| self.take(group)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_and_max_of_blocks_match_a_plain_loop() {
        // The extreme value stands at every row, and a NULL at every row or at none.
        for len in [1, 2, 7, 8, 9, 15, 16, 17, 27] {
            for (at, null) in (0..len).flat_map(|at| (0..=len).map(move |null| (at, null))) {
                for extreme in [i64::MIN, i64::MAX, -1000, 1000] {
                    // Values that must not count surround the range.
                    let mut data = vec![i64::MIN; len + 2];
                    data[len + 1] = i64::MAX;
                    for i in 0..len {
                        data[i + 1] = (i as i64 * 37) % 23 - 11;
                    }
                    data[at + 1] = extreme;
                    let valid: Option<Vec<bool>> = (null < len).then(|| (0..len + 2).map(|i| i != null + 1).collect());
                    let (mut low, mut high) = (None::<i64>, None::<i64>);
                    for i in 1..=len {
                        if valid.as_ref().map_or(true, |v| v[i]) {
                            low = Some(low.map_or(data[i], |m| if data[i] < m { data[i] } else { m }));
                            high = Some(high.map_or(data[i], |m| if data[i] > m { data[i] } else { m }));
                        }
                    }
                    let batch = ColumnBatch {
                        row_count: len + 2,
                        rowids: Vec::new(),
                        columns: vec![Some(ColumnVector::Int64 { data, valid })],
                    };
                    let (mut min, mut max) = (VecAggAcc::Min(None), VecAggAcc::Max(None));
                    min.update_batch_range(VecAggKind::Min(0), &batch, 1, len + 1);
                    max.update_batch_range(VecAggKind::Max(0), &batch, 1, len + 1);
                    // An empty range changes nothing.
                    min.update_batch_range(VecAggKind::Min(0), &batch, 0, 0);
                    max.update_batch_range(VecAggKind::Max(0), &batch, len + 2, len + 2);
                    let result = |acc| match acc {
                        VecAggAcc::Min(v) | VecAggAcc::Max(v) => v.map(|v| match v {
                            Value::Integer(i) => i,
                            v => panic!("{v:?}"),
                        }),
                        _ => unreachable!(),
                    };
                    assert_eq!((result(min), result(max)), (low, high), "len {len}, {extreme} at {at}, NULL at {null}");
                }
            }
        }
    }

    #[test]
    fn sums_in_registers_have_the_digits_of_sums_in_memory() {
        let special = [0.0, -0.0, 0.1, -0.7, 1e300, -1e300, 5e-324, f64::INFINITY, f64::NEG_INFINITY, f64::NAN];
        let digits = |sums: &[f64]| sums.iter().map(|v| if v.is_nan() { 1 } else { v.to_bits() }).collect::<Vec<_>>();
        let random = |i: u64, n: u64| crate::index::hash_i64((i * 7 + n) as i64) >> 16;
        for groups in 1..=10u64 {
            for (rows, most_in_one) in [(0, false), (1, false), (255, true), (3000, true), (3000, false)] {
                for specials in [0, 1, special.len() as u64] {
                    let gid = |i| if most_in_one && random(i, 0) % 10 < 9 { groups - 1 } else { random(i, 1) % groups };
                    let gids: Vec<u32> = (0..rows).map(|i| gid(i) as u32).collect();
                    let value = |i| match random(i, 2) % 500 {
                        n if n < specials => special[n as usize],
                        _ => random(i, 3) as f64 / 1000.0 - 1e11,
                    };
                    let values: Vec<f64> = (0..rows).map(value).collect();
                    let start: Vec<f64> = (0..groups).map(|g| special[g as usize % 6]).collect();
                    let (mut sums, mut want) = (start.clone(), start);
                    add_reals(&mut sums, values.iter().copied(), &gids);
                    values.iter().zip(&gids).for_each(|(v, &gid)| want[gid as usize] += v);
                    assert_eq!(digits(&sums), digits(&want), "{groups} groups, {rows} rows");
                }
            }
        }
    }
}
