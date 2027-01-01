use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::index::{hash_value, splitmix64, BloomFilter, IndexKind, RangeBound};
use crate::aggregate::{adds_exactly, canonical, columns_after_join, may_fail, try_aggregate};
use crate::join_columns::{joined_schema, try_join_aggregate, Input, Side, Step};
use crate::join_scan::{JoinScan, Partners};
use crate::join_stats::distinct_keys;
use crate::pax::ColumnZoneMap;
use crate::memory::{parse_limit, value_rows_bytes, values_bytes, HeldRows, HASH_ENTRY_BYTES};
use crate::top_rows::try_top_rows;
use crate::types::{
    CheckConstraint, ColumnDef, ColumnType, Error, FkAction, ForeignKeyDef, Result, Row,
    TableSchema, Value,
};
use crate::vector::{integer_overflow, VecAggKind, VecFilter, VecGroupKey, VecIntOp};
use crate::{Database, QueryResult, ScanMetrics};

// ============================================================================
// SQL AST (with CTEs, Subqueries, Window Functions, UNIQUE/DEFAULT, ALTER ADD COLUMN)
// ============================================================================

#[derive(Debug, Clone)]
pub enum AggFunc {
    CountStar,
    Count(Box<Expr>, bool), // (expr, distinct)
    Sum(Box<Expr>),
    Avg(Box<Expr>),
    Min(Box<Expr>),
    Max(Box<Expr>),
    /// `FIRST(value, ts)` returns `value` from the row with the smallest non-NULL `ts`.
    First(Box<Expr>, Box<Expr>),
    /// `LAST(value, ts)` returns `value` from the row with the largest non-NULL `ts`.
    Last(Box<Expr>, Box<Expr>),
}

/// Built-in scalar functions. Names resolve at parse time so typos fail before execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarFunc {
    /// `TIME_BUCKET(width, ts [, unit])` floors an integer timestamp to the start of its bucket.
    TimeBucket,
    /// `NOW([unit])` returns the current Unix time as an integer.
    Now,
}

impl ScalarFunc {
    fn from_name(upper: &str) -> Option<Self> {
        match upper {
            "TIME_BUCKET" => Some(ScalarFunc::TimeBucket),
            "NOW" => Some(ScalarFunc::Now),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            ScalarFunc::TimeBucket => "TIME_BUCKET",
            ScalarFunc::Now => "NOW",
        }
    }
}

#[derive(Debug, Clone)]
pub enum WindowFunc {
    RowNumber,
    Rank,
    CountStar,
    Sum(Box<Expr>),
    Avg(Box<Expr>),
}

#[derive(Debug, Clone)]
pub struct WindowSpec {
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<(Expr, bool)>,
}

#[derive(Debug, Clone)]
pub enum Expr {
    Literal(Value),
    Column {
        table: Option<String>,
        name: String,
    },
    UnaryNot(Box<Expr>),
    UnaryNeg(Box<Expr>),
    Binary {
        left: Box<Expr>,
        op: BinOp,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<SelectStmt>,
        negated: bool,
    },
    Case {
        whens: Vec<(Expr, Expr)>,
        else_expr: Option<Box<Expr>>,
    },
    Cast {
        expr: Box<Expr>,
        target_type: ColumnType,
    },
    Aggregate(AggFunc),
    Window {
        func: WindowFunc,
        over: WindowSpec,
    },
    Function {
        func: ScalarFunc,
        args: Vec<Expr>,
    },
}

enum DropItem {
    Expr(Expr),
    Select(SelectStmt),
}

fn drain_drop_worklist(stack: &mut Vec<DropItem>) {
    while let Some(item) = stack.pop() {
        match item {
            DropItem::Expr(mut expr) => expr.take_drop_children(stack),
            DropItem::Select(mut sel) => sel.take_drop_children(stack),
        }
    }
}

impl Expr {
    #[inline]
    fn is_drop_leaf(&self) -> bool {
        matches!(self, Expr::Literal(_) | Expr::Column { .. })
    }

    fn take_drop_children(&mut self, stack: &mut Vec<DropItem>) {
        fn push_box(stack: &mut Vec<DropItem>, child: &mut Box<Expr>) {
            if !child.is_drop_leaf() {
                stack.push(DropItem::Expr(std::mem::replace(
                    child.as_mut(),
                    Expr::Literal(Value::Null),
                )));
            }
        }
        fn push_expr(stack: &mut Vec<DropItem>, child: Expr) {
            if !child.is_drop_leaf() {
                stack.push(DropItem::Expr(child));
            }
        }
        match self {
            Expr::Literal(_) | Expr::Column { .. } => {}
            Expr::UnaryNot(e)
            | Expr::UnaryNeg(e)
            | Expr::Cast { expr: e, .. }
            | Expr::IsNull { expr: e, .. } => {
                push_box(stack, e);
            }
            Expr::Binary { left, right, .. } => {
                push_box(stack, left);
                push_box(stack, right);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                push_box(stack, expr);
                push_box(stack, low);
                push_box(stack, high);
            }
            Expr::InList { expr, list, .. } => {
                push_box(stack, expr);
                for item in std::mem::take(list) {
                    push_expr(stack, item);
                }
            }
            Expr::InSubquery { expr, subquery, .. } => {
                push_box(stack, expr);
                if !subquery.is_drop_leaf() {
                    stack.push(DropItem::Select(std::mem::replace(
                        subquery.as_mut(),
                        SelectStmt::empty_drop_stub(),
                    )));
                }
            }
            Expr::Case { whens, else_expr } => {
                for (c, v) in std::mem::take(whens) {
                    push_expr(stack, c);
                    push_expr(stack, v);
                }
                if let Some(e) = else_expr.take() {
                    push_expr(stack, *e);
                }
            }
            Expr::Aggregate(agg) => match agg {
                AggFunc::CountStar => {}
                AggFunc::Count(e, _)
                | AggFunc::Sum(e)
                | AggFunc::Avg(e)
                | AggFunc::Min(e)
                | AggFunc::Max(e) => push_box(stack, e),
                AggFunc::First(value, ts) | AggFunc::Last(value, ts) => {
                    push_box(stack, value);
                    push_box(stack, ts);
                }
            },
            Expr::Function { args, .. } => {
                for arg in std::mem::take(args) {
                    push_expr(stack, arg);
                }
            }
            Expr::Window { func, over } => {
                match func {
                    WindowFunc::RowNumber | WindowFunc::Rank | WindowFunc::CountStar => {}
                    WindowFunc::Sum(e) | WindowFunc::Avg(e) => push_box(stack, e),
                }
                for e in std::mem::take(&mut over.partition_by) {
                    push_expr(stack, e);
                }
                for (e, _) in std::mem::take(&mut over.order_by) {
                    push_expr(stack, e);
                }
            }
        }
    }
}

impl Drop for Expr {
    fn drop(&mut self) {
        if self.is_drop_leaf() {
            return;
        }
        let mut stack = Vec::new();
        self.take_drop_children(&mut stack);
        drain_drop_worklist(&mut stack);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Like,
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Debug, Clone)]
pub enum SelectItem {
    Wildcard(Option<String>),
    Expr {
        expr: Expr,
        alias: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
}

#[derive(Debug, Clone)]
pub enum TableFactor {
    Table(String),
    Subquery(Box<SelectStmt>),
}

#[derive(Debug, Clone)]
pub struct TableRef {
    pub factor: TableFactor,
    pub alias: Option<String>,
}

#[derive(Debug, Clone)]
pub struct JoinClause {
    pub kind: JoinKind,
    pub table: TableRef,
    pub on: Expr,
}

#[derive(Debug, Clone)]
pub struct CteDef {
    pub name: String,
    pub query: SelectStmt,
}

#[derive(Debug, Clone)]
pub struct SelectStmt {
    pub ctes: Vec<CteDef>,
    pub distinct: bool,
    pub items: Vec<SelectItem>,
    pub from: TableRef,
    pub joins: Vec<JoinClause>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub order_by: Vec<(Expr, bool)>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

impl SelectStmt {
    #[inline]
    fn is_drop_leaf(&self) -> bool {
        self.ctes.is_empty()
            && self.items.is_empty()
            && matches!(self.from.factor, TableFactor::Table(_))
            && self.joins.is_empty()
            && self.where_clause.is_none()
            && self.group_by.is_empty()
            && self.having.is_none()
            && self.order_by.is_empty()
    }

    fn empty_drop_stub() -> Self {
        SelectStmt {
            ctes: Vec::new(),
            distinct: false,
            items: Vec::new(),
            from: TableRef {
                factor: TableFactor::Table(String::new()),
                alias: None,
            },
            joins: Vec::new(),
            where_clause: None,
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
        }
    }

    fn take_drop_children(&mut self, stack: &mut Vec<DropItem>) {
        for cte in std::mem::take(&mut self.ctes) {
            if !cte.query.is_drop_leaf() {
                stack.push(DropItem::Select(cte.query));
            }
        }
        for item in std::mem::take(&mut self.items) {
            if let SelectItem::Expr { expr, .. } = item {
                if !expr.is_drop_leaf() {
                    stack.push(DropItem::Expr(expr));
                }
            }
        }
        if matches!(self.from.factor, TableFactor::Subquery(_)) {
            if let TableFactor::Subquery(sub) =
                std::mem::replace(&mut self.from.factor, TableFactor::Table(String::new()))
            {
                if !sub.is_drop_leaf() {
                    stack.push(DropItem::Select(*sub));
                }
            }
        }
        for join in std::mem::take(&mut self.joins) {
            if let TableFactor::Subquery(sub) = join.table.factor {
                if !sub.is_drop_leaf() {
                    stack.push(DropItem::Select(*sub));
                }
            }
            if !join.on.is_drop_leaf() {
                stack.push(DropItem::Expr(join.on));
            }
        }
        if let Some(expr) = self.where_clause.take() {
            if !expr.is_drop_leaf() {
                stack.push(DropItem::Expr(expr));
            }
        }
        for expr in std::mem::take(&mut self.group_by) {
            if !expr.is_drop_leaf() {
                stack.push(DropItem::Expr(expr));
            }
        }
        if let Some(expr) = self.having.take() {
            if !expr.is_drop_leaf() {
                stack.push(DropItem::Expr(expr));
            }
        }
        for (expr, _) in std::mem::take(&mut self.order_by) {
            if !expr.is_drop_leaf() {
                stack.push(DropItem::Expr(expr));
            }
        }
    }
}

impl Drop for SelectStmt {
    fn drop(&mut self) {
        if self.is_drop_leaf() {
            return;
        }
        let mut stack = Vec::new();
        self.take_drop_children(&mut stack);
        drain_drop_worklist(&mut stack);
    }
}

#[derive(Debug, Clone)]
pub enum Statement {
    CreateTable {
        if_not_exists: bool,
        name: String,
        columns: Vec<ColumnDef>,
        cluster_by: Vec<String>,
        check_constraints: Vec<CheckConstraint>,
        foreign_keys: Vec<ForeignKeyDef>,
    },
    AlterClusterBy {
        table: String,
        cluster_by: Vec<String>,
    },
    AlterAddColumn {
        table: String,
        column: ColumnDef,
        check_constraints: Vec<CheckConstraint>,
        foreign_keys: Vec<ForeignKeyDef>,
    },
    AlterDropColumn {
        table: String,
        column: String,
        if_exists: bool,
    },
    AlterRenameColumn {
        table: String,
        old_name: String,
        new_name: String,
    },
    DropTable {
        if_exists: bool,
        name: String,
    },
    CreateIndex {
        if_not_exists: bool,
        name: String,
        table: String,
        columns: Vec<String>,
        desc: Vec<bool>,
        kind: IndexKind,
        unique: bool,
    },
    DropIndex {
        if_exists: bool,
        name: String,
    },
    Insert {
        table: String,
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Expr>>,
    },
    /// `INSERT INTO t [(cols)] SELECT ...`, used to materialize downsampled rollups.
    InsertSelect {
        table: String,
        columns: Option<Vec<String>>,
        query: Box<SelectStmt>,
    },
    Select(SelectStmt),
    Explain(SelectStmt),
    Update {
        table: String,
        assignments: Vec<(String, Expr)>,
        where_clause: Option<Expr>,
    },
    Delete {
        table: String,
        where_clause: Option<Expr>,
    },
    Begin,
    Commit,
    Rollback,
    Savepoint {
        name: String,
    },
    ReleaseSavepoint {
        name: String,
    },
    RollbackToSavepoint {
        name: String,
    },
    Vacuum {
        table_sort: Option<(String, Vec<String>)>,
    },
    Checkpoint,
    Backup {
        path: String,
    },
    PragmaStats,
    PragmaSet {
        key: String,
        value: String,
    },
    PragmaGet(String),
}

// ============================================================================
// Lexer
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    QuotedIdent(String),
    UInt(u64),
    Float(f64),
    Str(String),
    Blob(Vec<u8>),
    LParen,
    RParen,
    Comma,
    Dot,
    Semicolon,
    Star,
    Plus,
    Minus,
    Slash,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Question,
    DollarParam(usize),
    Eof,
}

/// Reads the text between two quotes and moves `i` from its first byte past the closing quote.
/// A doubled quote stands for one. `None` if the closing quote is missing.
fn read_quoted(input: &str, i: &mut usize, quote: char) -> Option<String> {
    let mut s = String::new();
    loop {
        let len = input[*i..].find(quote)?;
        s.push_str(&input[*i..*i + len]);
        *i += len + 1;
        if !input[*i..].starts_with(quote) {
            return Some(s);
        }
        s.push(quote);
        *i += 1;
    }
}

fn tokenize(input: &str) -> Result<Vec<Token>> {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut tokens = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        match b {
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            b'.' => {
                tokens.push(Token::Dot);
                i += 1;
            }
            b';' => {
                tokens.push(Token::Semicolon);
                i += 1;
            }
            b'*' => {
                tokens.push(Token::Star);
                i += 1;
            }
            b'+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            b'-' => {
                tokens.push(Token::Minus);
                i += 1;
            }
            b'/' => {
                tokens.push(Token::Slash);
                i += 1;
            }
            b'=' => {
                tokens.push(Token::Eq);
                i += 1;
            }
            b'?' => {
                tokens.push(Token::Question);
                i += 1;
            }
            b'$' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let idx: usize = input[start..i]
                    .parse()
                    .map_err(|_| Error::Sql(format!("Invalid parameter index: ${}", &input[start..i])))?;
                if idx == 0 {
                    return Err(Error::Sql("Parameter index $0 is invalid; parameters are 1-based".into()));
                }
                tokens.push(Token::DollarParam(idx));
            }
            b'!' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                tokens.push(Token::Ne);
                i += 2;
            }
            b'<' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    tokens.push(Token::Le);
                    i += 2;
                } else if i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                    tokens.push(Token::Ne);
                    i += 2;
                } else {
                    tokens.push(Token::Lt);
                    i += 1;
                }
            }
            b'>' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    tokens.push(Token::Ge);
                    i += 2;
                } else {
                    tokens.push(Token::Gt);
                    i += 1;
                }
            }
            b'\'' => {
                i += 1;
                let s = read_quoted(input, &mut i, '\'')
                    .ok_or_else(|| Error::Sql("Unterminated string literal".into()))?;
                tokens.push(Token::Str(s));
            }
            b'"' | b'`' => {
                i += 1;
                let s = read_quoted(input, &mut i, b as char)
                    .ok_or_else(|| Error::Sql("Unterminated quoted identifier".into()))?;
                tokens.push(Token::QuotedIdent(s));
            }
            b'x' | b'X' if i + 1 < bytes.len() && bytes[i + 1] == b'\'' => {
                i += 2;
                let start = i;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err(Error::Sql("Unterminated hex blob literal".into()));
                }
                let hex = &input[start..i];
                i += 1;
                if !hex.is_ascii() {
                    return Err(Error::Sql("Invalid hex digit in blob literal".into()));
                }
                if hex.len() % 2 != 0 {
                    return Err(Error::Sql("Hex blob literal must have even length".into()));
                }
                let mut blob = Vec::with_capacity(hex.len() / 2);
                for k in (0..hex.len()).step_by(2) {
                    let byte = u8::from_str_radix(&hex[k..k + 2], 16)
                        .map_err(|_| Error::Sql("Invalid hex digit in blob literal".into()))?;
                    blob.push(byte);
                }
                tokens.push(Token::Blob(blob));
            }
            c if c.is_ascii_digit() => {
                let start = i;
                let mut is_float = false;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'.' {
                    is_float = true;
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                    is_float = true;
                    i += 1;
                    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                        i += 1;
                    }
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let num_str = &input[start..i];
                if is_float {
                    let v: f64 = num_str
                        .parse()
                        .map_err(|_| Error::Sql(format!("Invalid float: {}", num_str)))?;
                    tokens.push(Token::Float(v));
                } else {
                    let v: u64 = num_str
                        .parse()
                        .map_err(|_| Error::Sql(format!("Invalid integer: {}", num_str)))?;
                    tokens.push(Token::UInt(v));
                }
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                {
                    i += 1;
                }
                tokens.push(Token::Ident(input[start..i].to_string()));
            }
            _ => {
                return Err(Error::Sql(format!(
                    "Unexpected character '{}' at byte {}",
                    b as char, i
                )));
            }
        }
    }
    tokens.push(Token::Eof);
    Ok(tokens)
}

// ============================================================================
// Recursive-Descent SQL Parser
// ============================================================================

const CLAUSE_KEYWORDS: &[&str] = &[
    "FROM", "WHERE", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "NATURAL", "OUTER", "ON",
    "GROUP", "HAVING", "ORDER", "LIMIT", "OFFSET", "SET", "VALUES", "UNION", "INTO", "OVER",
    "PARTITION", "AS", "AND", "OR", "ASC", "DESC", "CASE", "WHEN", "THEN", "ELSE", "END", "SELECT",
    "WITH",
];

/// Deepest expression tree or subquery nesting the parser accepts.
///
/// Both recursive descent and recursive expression evaluation (`eval_expr_ctx`,
/// `resolve_subqueries_in_expr`, `format_expr`, and filter planners) add stack
/// frames per level. Without a limit, nested expressions or long flat binary
/// chains (`OR`, `AND`, `+`, `-`, `*`, `/`) overflow a 2 MiB thread stack
/// (around 235 chained terms in Windows debug builds, and 79 inside deeply
/// nested queries) and abort the process. Queries (`SELECT` and `WITH`) count
/// as 2 levels each because `execute_select_with_ctes` uses larger debug
/// stack frames. Flat lists such as `x IN (1, 2, ...)` add only one tree level.
/// Past this limit the statement fails with a normal SQL error instead.
pub const MAX_EXPR_DEPTH: usize = 64;

struct Parser<'a> {
    tokens: Vec<Token>,
    pos: usize,
    params: &'a [Value],
    next_param: usize,
    used_params: Vec<bool>,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(tokens: Vec<Token>, params: &'a [Value]) -> Self {
        let n = params.len();
        Parser {
            tokens,
            pos: 0,
            params,
            next_param: 0,
            used_params: vec![false; n],
            depth: 0,
        }
    }

    /// Runs `f` with `cost` added to the nesting depth. Returns an error past MAX_EXPR_DEPTH.
    fn nested_by<T>(&mut self, cost: usize, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.depth + cost > MAX_EXPR_DEPTH {
            return Err(Error::Sql(format!(
                "Expression or subquery nested too deeply (limit is {} levels)",
                MAX_EXPR_DEPTH
            )));
        }
        self.depth += cost;
        let out = f(self);
        self.depth -= cost;
        out
    }

    /// Runs `f` one nesting level deeper. Returns an error past MAX_EXPR_DEPTH.
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.nested_by(1, f)
    }

    /// Checks that the current parser depth plus an AST subtree height fits in MAX_EXPR_DEPTH.
    fn check_expr_depth(&self, tree_depth: usize) -> Result<usize> {
        if self.depth + tree_depth > MAX_EXPR_DEPTH {
            return Err(Error::Sql(format!(
                "Expression or subquery nested too deeply (limit is {} levels)",
                MAX_EXPR_DEPTH
            )));
        }
        Ok(tree_depth)
    }

    /// Checks depth for an OR chain node and suggests `IN (...)` for long OR chains.
    fn check_or_depth(&self, tree_depth: usize) -> Result<usize> {
        if self.depth + tree_depth > MAX_EXPR_DEPTH {
            return Err(Error::Sql(format!(
                "Expression nested too deeply (limit is {} levels; use IN (...) instead of long OR chains)",
                MAX_EXPR_DEPTH
            )));
        }
        Ok(tree_depth)
    }

    fn bind_next_param(&mut self) -> Result<Value> {
        let idx = self.next_param;
        if idx >= self.params.len() {
            return Err(Error::Sql(format!(
                "Missing SQL parameter at position {} (only {} provided)",
                idx + 1,
                self.params.len()
            )));
        }
        self.next_param += 1;
        self.used_params[idx] = true;
        Ok(self.params[idx].clone())
    }

    fn bind_numbered_param(&mut self, one_based: usize) -> Result<Value> {
        let idx = one_based - 1;
        if idx >= self.params.len() {
            return Err(Error::Sql(format!(
                "Missing SQL parameter ${} (only {} provided)",
                one_based,
                self.params.len()
            )));
        }
        self.used_params[idx] = true;
        Ok(self.params[idx].clone())
    }

    fn verify_all_params_used(&self) -> Result<()> {
        if let Some(unused_idx) = self.used_params.iter().position(|&u| !u) {
            return Err(Error::Sql(format!(
                "Unused SQL parameter at position {} ({} provided)",
                unused_idx + 1,
                self.params.len()
            )));
        }
        Ok(())
    }

    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::Eof)
    }

    fn peek_n(&self, n: usize) -> &Token {
        self.tokens.get(self.pos + n).unwrap_or(&Token::Eof)
    }

    fn next(&mut self) -> Token {
        let t = self.peek().clone();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Token::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.next();
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(Error::Sql(format!(
                "Expected keyword '{}', got {:?}",
                kw,
                self.peek()
            )))
        }
    }

    fn is_ident_tok(&self) -> bool {
        matches!(self.peek(), Token::Ident(_) | Token::QuotedIdent(_))
    }

    fn expect_ident(&mut self) -> Result<String> {
        match self.next() {
            Token::Ident(s) | Token::QuotedIdent(s) => Ok(s),
            other => Err(Error::Sql(format!(
                "Expected identifier, got {:?}",
                other
            ))),
        }
    }

    fn expect_tok(&mut self, expected: Token) -> Result<()> {
        let got = self.next();
        if got == expected {
            Ok(())
        } else {
            Err(Error::Sql(format!(
                "Expected {:?}, got {:?}",
                expected, got
            )))
        }
    }

    fn is_clause_kw(&self) -> bool {
        if let Token::Ident(s) = self.peek() {
            CLAUSE_KEYWORDS.iter().any(|k| s.eq_ignore_ascii_case(k))
        } else {
            false
        }
    }

    fn parse_ident_list_parens(&mut self) -> Result<Vec<String>> {
        self.expect_tok(Token::LParen)?;
        let mut out = Vec::new();
        loop {
            out.push(self.expect_ident()?);
            if matches!(self.peek(), Token::Comma) {
                self.next();
            } else {
                break;
            }
        }
        self.expect_tok(Token::RParen)?;
        Ok(out)
    }

    fn parse_fk_action(&mut self) -> Result<FkAction> {
        if self.eat_kw("CASCADE") {
            Ok(FkAction::Cascade)
        } else if self.eat_kw("RESTRICT") {
            Ok(FkAction::Restrict)
        } else if self.eat_kw("SET") {
            if self.eat_kw("NULL") {
                Ok(FkAction::SetNull)
            } else if self.eat_kw("DEFAULT") {
                Ok(FkAction::SetDefault)
            } else {
                Err(Error::Sql(format!(
                    "Expected NULL or DEFAULT after SET, got {:?}",
                    self.peek()
                )))
            }
        } else if self.eat_kw("NO") {
            self.expect_kw("ACTION")?;
            Ok(FkAction::NoAction)
        } else {
            Err(Error::Sql(format!(
                "Expected referential action (CASCADE, RESTRICT, SET NULL, SET DEFAULT, NO ACTION), got {:?}",
                self.peek()
            )))
        }
    }

    fn parse_fk_references(
        &mut self,
        name: Option<String>,
        columns: Vec<String>,
    ) -> Result<ForeignKeyDef> {
        let ref_table = self.expect_ident()?;
        let ref_columns = if matches!(self.peek(), Token::LParen) {
            self.parse_ident_list_parens()?
        } else {
            Vec::new()
        };
        let mut on_delete = FkAction::NoAction;
        let mut on_update = FkAction::NoAction;
        while self.eat_kw("ON") {
            if self.eat_kw("DELETE") {
                on_delete = self.parse_fk_action()?;
            } else if self.eat_kw("UPDATE") {
                on_update = self.parse_fk_action()?;
            } else {
                return Err(Error::Sql(format!(
                    "Expected DELETE or UPDATE after ON in FOREIGN KEY, got {:?}",
                    self.peek()
                )));
            }
        }
        Ok(ForeignKeyDef {
            name,
            columns,
            ref_table,
            ref_columns,
            on_delete,
            on_update,
        })
    }

    fn parse_column_type(&mut self) -> Result<ColumnType> {
        let type_word = self.expect_ident()?;
        if type_word.eq_ignore_ascii_case("DOUBLE") {
            let _ = self.eat_kw("PRECISION");
        }
        if matches!(self.peek(), Token::LParen) {
            self.next();
            while !matches!(self.peek(), Token::RParen | Token::Eof) {
                self.next();
            }
            self.expect_tok(Token::RParen)?;
        }
        match type_word.to_ascii_uppercase().as_str() {
            "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BOOLEAN" | "BOOL" => {
                Ok(ColumnType::Integer)
            }
            "REAL" | "FLOAT" | "DOUBLE" | "NUMERIC" | "DECIMAL" => Ok(ColumnType::Real),
            "TEXT" | "VARCHAR" | "CHAR" | "STRING" | "CLOB" => Ok(ColumnType::Text),
            "BLOB" | "BYTES" | "BINARY" | "VARBINARY" => Ok(ColumnType::Blob),
            other => Err(Error::Sql(format!("Unsupported column type: {}", other))),
        }
    }

    fn parse_column_def(
        &mut self,
        checks_out: &mut Vec<CheckConstraint>,
        fks_out: &mut Vec<ForeignKeyDef>,
    ) -> Result<ColumnDef> {
        let col_name = self.expect_ident()?;
        let col_type = self.parse_column_type()?;
        let mut primary_key = false;
        let mut not_null = false;
        let mut unique = false;
        let mut default_value = None;
        loop {
            let constraint_name = if self.eat_kw("CONSTRAINT") {
                Some(self.expect_ident()?)
            } else {
                None
            };
            if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                primary_key = true;
                let _ = self.eat_kw("AUTOINCREMENT");
            } else if self.eat_kw("NOT") {
                self.expect_kw("NULL")?;
                not_null = true;
            } else if self.eat_kw("UNIQUE") {
                unique = true;
            } else if self.eat_kw("DEFAULT") {
                let lit = if matches!(self.peek(), Token::LParen) {
                    self.next();
                    let v = self.parse_literal_value()?;
                    self.expect_tok(Token::RParen)?;
                    v
                } else {
                    self.parse_literal_value()?
                };
                default_value = Some(lit);
            } else if self.eat_kw("CHECK") {
                self.expect_tok(Token::LParen)?;
                let expr = self.parse_expr()?;
                self.expect_tok(Token::RParen)?;
                checks_out.push(CheckConstraint {
                    name: constraint_name,
                    expr_sql: format_expr(&expr)?,
                });
            } else if self.eat_kw("REFERENCES") {
                let fk = self.parse_fk_references(constraint_name, vec![col_name.clone()])?;
                fks_out.push(fk);
            } else if self.eat_kw("NULL") {
            } else if constraint_name.is_some() {
                return Err(Error::Sql(format!(
                    "Expected constraint after CONSTRAINT name, got {:?}",
                    self.peek()
                )));
            } else {
                break;
            }
        }
        Ok(ColumnDef {
            name: col_name,
            col_type,
            primary_key,
            not_null,
            unique,
            default_value,
        })
    }

    fn parse_literal_value(&mut self) -> Result<Value> {
        match self.next() {
            Token::UInt(v) => i64::try_from(v)
                .map(Value::Integer)
                .map_err(|_| Error::Sql(format!("Integer literal out of range: {}", v))),
            Token::Float(v) => Ok(Value::Real(v)),
            Token::Str(s) => Ok(Value::Text(s)),
            Token::Blob(b) => Ok(Value::Blob(b)),
            Token::Minus => match self.next() {
                Token::UInt(v) => {
                    if v == (i64::MAX as u64) + 1 {
                        Ok(Value::Integer(i64::MIN))
                    } else {
                        i64::try_from(v)
                            .map(|x| Value::Integer(-x))
                            .map_err(|_| Error::Sql(format!("Integer literal out of range: -{}", v)))
                    }
                }
                Token::Float(v) => Ok(Value::Real(-v)),
                other => Err(Error::Sql(format!("Invalid negative literal: {:?}", other))),
            },
            Token::Ident(s) if s.eq_ignore_ascii_case("NULL") => Ok(Value::Null),
            Token::Ident(s) if s.eq_ignore_ascii_case("TRUE") => Ok(Value::Integer(1)),
            Token::Ident(s) if s.eq_ignore_ascii_case("FALSE") => Ok(Value::Integer(0)),
            other => Err(Error::Sql(format!("Expected literal value, got {:?}", other))),
        }
    }

    fn parse_statements(&mut self) -> Result<Vec<Statement>> {
        let mut stmts = Vec::new();
        while !matches!(self.peek(), Token::Eof) {
            while matches!(self.peek(), Token::Semicolon) {
                self.next();
            }
            if matches!(self.peek(), Token::Eof) {
                break;
            }
            stmts.push(self.parse_statement()?);
            match self.peek() {
                Token::Semicolon => {
                    self.next();
                }
                Token::Eof => {}
                other => {
                    return Err(Error::Sql(format!(
                        "Expected ';' or end of input after statement, got {:?}",
                        other
                    )));
                }
            }
        }
        Ok(stmts)
    }

    fn parse_statement(&mut self) -> Result<Statement> {
        if self.eat_kw("CREATE") {
            let unique_idx = self.eat_kw("UNIQUE");
            if unique_idx || self.is_kw("INDEX") {
                self.expect_kw("INDEX")?;
                let mut if_not_exists = false;
                if self.eat_kw("IF") {
                    self.expect_kw("NOT")?;
                    self.expect_kw("EXISTS")?;
                    if_not_exists = true;
                }
                let name = self.expect_ident()?;
                self.expect_kw("ON")?;
                let table = self.expect_ident()?;
                let mut kind = IndexKind::BTree;
                if self.eat_kw("USING") {
                    let method = self.expect_ident()?;
                    kind = match method.to_ascii_uppercase().as_str() {
                        "BTREE" | "B_TREE" => IndexKind::BTree,
                        "HASH" => IndexKind::Hash,
                        other => {
                            return Err(Error::Sql(format!(
                                "Unsupported index method '{}' (use BTREE or HASH)",
                                other
                            )))
                        }
                    };
                }
                self.expect_tok(Token::LParen)?;
                let mut columns: Vec<String> = Vec::new();
                let mut desc = Vec::new();
                loop {
                    columns.push(self.expect_ident()?);
                    let is_desc = if self.eat_kw("DESC") {
                        true
                    } else {
                        let _ = self.eat_kw("ASC");
                        false
                    };
                    desc.push(is_desc);
                    if matches!(self.peek(), Token::Comma) {
                        self.next();
                    } else {
                        break;
                    }
                }
                self.expect_tok(Token::RParen)?;
                return Ok(Statement::CreateIndex {
                    if_not_exists,
                    name,
                    table,
                    columns,
                    desc,
                    kind,
                    unique: unique_idx,
                });
            }
            self.expect_kw("TABLE")?;
            let mut if_not_exists = false;
            if self.eat_kw("IF") {
                self.expect_kw("NOT")?;
                self.expect_kw("EXISTS")?;
                if_not_exists = true;
            }
            let name = self.expect_ident()?;
            self.expect_tok(Token::LParen)?;
            let mut columns: Vec<ColumnDef> = Vec::new();
            let mut check_constraints = Vec::new();
            let mut foreign_keys = Vec::new();
            loop {
                if self.is_kw("CONSTRAINT")
                    || self.is_kw("CHECK")
                    || self.is_kw("FOREIGN")
                    || self.is_kw("PRIMARY")
                    || self.is_kw("UNIQUE")
                {
                    let cname = if self.eat_kw("CONSTRAINT") {
                        Some(self.expect_ident()?)
                    } else {
                        None
                    };
                    if self.eat_kw("CHECK") {
                        self.expect_tok(Token::LParen)?;
                        let expr = self.parse_expr()?;
                        self.expect_tok(Token::RParen)?;
                        check_constraints.push(CheckConstraint {
                            name: cname,
                            expr_sql: format_expr(&expr)?,
                        });
                    } else if self.eat_kw("FOREIGN") {
                        self.expect_kw("KEY")?;
                        let fk_cols = self.parse_ident_list_parens()?;
                        self.expect_kw("REFERENCES")?;
                        let fk = self.parse_fk_references(cname, fk_cols)?;
                        foreign_keys.push(fk);
                    } else if self.eat_kw("PRIMARY") {
                        self.expect_kw("KEY")?;
                        let pk_cols = self.parse_ident_list_parens()?;
                        if pk_cols.len() == 1 {
                            if let Some(c) = columns
                                .iter_mut()
                                .find(|c| c.name.eq_ignore_ascii_case(&pk_cols[0]))
                            {
                                c.primary_key = true;
                            } else {
                                return Err(Error::Schema(format!(
                                    "Unknown PRIMARY KEY column '{}'",
                                    pk_cols[0]
                                )));
                            }
                        } else {
                            return Err(Error::Sql(
                                "Composite PRIMARY KEY is not supported; use UNIQUE index on multiple columns".into(),
                            ));
                        }
                    } else if self.eat_kw("UNIQUE") {
                        let u_cols = self.parse_ident_list_parens()?;
                        if u_cols.len() == 1 {
                            if let Some(c) = columns
                                .iter_mut()
                                .find(|c| c.name.eq_ignore_ascii_case(&u_cols[0]))
                            {
                                c.unique = true;
                            } else {
                                return Err(Error::Schema(format!(
                                    "Unknown UNIQUE column '{}'",
                                    u_cols[0]
                                )));
                            }
                        } else {
                            return Err(Error::Sql(
                                "Use CREATE UNIQUE INDEX for multi-column uniqueness".into(),
                            ));
                        }
                    } else {
                        return Err(Error::Sql(format!(
                            "Unsupported table constraint starting with {:?}",
                            self.peek()
                        )));
                    }
                } else {
                    columns.push(self.parse_column_def(&mut check_constraints, &mut foreign_keys)?);
                }
                if matches!(self.peek(), Token::Comma) {
                    self.next();
                } else {
                    break;
                }
            }
            self.expect_tok(Token::RParen)?;
            let cluster_by = if self.eat_kw("CLUSTER") {
                self.expect_kw("BY")?;
                self.parse_ident_list_parens()?
            } else {
                Vec::new()
            };
            return Ok(Statement::CreateTable {
                if_not_exists,
                name,
                columns,
                cluster_by,
                check_constraints,
                foreign_keys,
            });
        }

        if self.eat_kw("ALTER") {
            self.expect_kw("TABLE")?;
            let table = self.expect_ident()?;
            if self.eat_kw("ADD") {
                let _ = self.eat_kw("COLUMN");
                let mut check_constraints = Vec::new();
                let mut foreign_keys = Vec::new();
                let column = self.parse_column_def(&mut check_constraints, &mut foreign_keys)?;
                return Ok(Statement::AlterAddColumn {
                    table,
                    column,
                    check_constraints,
                    foreign_keys,
                });
            }
            if self.eat_kw("DROP") {
                let _ = self.eat_kw("COLUMN");
                let mut if_exists = false;
                if self.eat_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    if_exists = true;
                }
                let column = self.expect_ident()?;
                return Ok(Statement::AlterDropColumn {
                    table,
                    column,
                    if_exists,
                });
            }
            if self.eat_kw("RENAME") {
                let _ = self.eat_kw("COLUMN");
                let old_name = self.expect_ident()?;
                self.expect_kw("TO")?;
                let new_name = self.expect_ident()?;
                return Ok(Statement::AlterRenameColumn {
                    table,
                    old_name,
                    new_name,
                });
            }
            self.expect_kw("CLUSTER")?;
            self.expect_kw("BY")?;
            let cluster_by = self.parse_ident_list_parens()?;
            return Ok(Statement::AlterClusterBy { table, cluster_by });
        }

        if self.eat_kw("DROP") {
            if self.eat_kw("INDEX") {
                let mut if_exists = false;
                if self.eat_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    if_exists = true;
                }
                let name = self.expect_ident()?;
                return Ok(Statement::DropIndex { if_exists, name });
            }
            self.expect_kw("TABLE")?;
            let mut if_exists = false;
            if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                if_exists = true;
            }
            let name = self.expect_ident()?;
            return Ok(Statement::DropTable { if_exists, name });
        }

        if self.eat_kw("INSERT") {
            self.expect_kw("INTO")?;
            let table = self.expect_ident()?;
            let columns = if matches!(self.peek(), Token::LParen) {
                Some(self.parse_ident_list_parens()?)
            } else {
                None
            };
            if self.is_kw("SELECT") || self.is_kw("WITH") {
                let query = self.parse_query()?;
                return Ok(Statement::InsertSelect {
                    table,
                    columns,
                    query: Box::new(query),
                });
            }
            self.expect_kw("VALUES")?;
            let mut rows = Vec::new();
            loop {
                self.expect_tok(Token::LParen)?;
                let mut vals = Vec::new();
                loop {
                    vals.push(self.parse_expr()?);
                    if matches!(self.peek(), Token::Comma) {
                        self.next();
                    } else {
                        break;
                    }
                }
                self.expect_tok(Token::RParen)?;
                rows.push(vals);
                if matches!(self.peek(), Token::Comma) {
                    self.next();
                } else {
                    break;
                }
            }
            return Ok(Statement::Insert {
                table,
                columns,
                rows,
            });
        }

        if self.eat_kw("EXPLAIN") {
            let sel = self.parse_query()?;
            return Ok(Statement::Explain(sel));
        }

        if self.is_kw("WITH") || self.is_kw("SELECT") {
            return Ok(Statement::Select(self.parse_query()?));
        }

        if self.eat_kw("UPDATE") {
            let table = self.expect_ident()?;
            self.expect_kw("SET")?;
            let mut assignments = Vec::new();
            loop {
                let col = self.expect_ident()?;
                self.expect_tok(Token::Eq)?;
                let val = self.parse_expr()?;
                assignments.push((col, val));
                if matches!(self.peek(), Token::Comma) {
                    self.next();
                } else {
                    break;
                }
            }
            let where_clause = if self.eat_kw("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            return Ok(Statement::Update {
                table,
                assignments,
                where_clause,
            });
        }

        if self.eat_kw("DELETE") {
            self.expect_kw("FROM")?;
            let table = self.expect_ident()?;
            let where_clause = if self.eat_kw("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            return Ok(Statement::Delete {
                table,
                where_clause,
            });
        }

        if self.eat_kw("BEGIN") {
            let _ = self.eat_kw("TRANSACTION");
            return Ok(Statement::Begin);
        }
        if self.eat_kw("COMMIT") {
            let _ = self.eat_kw("TRANSACTION");
            return Ok(Statement::Commit);
        }
        if self.eat_kw("ROLLBACK") {
            let _ = self.eat_kw("TRANSACTION");
            if self.eat_kw("TO") {
                let _ = self.eat_kw("SAVEPOINT");
                let name = self.expect_ident()?;
                return Ok(Statement::RollbackToSavepoint { name });
            }
            return Ok(Statement::Rollback);
        }
        if self.eat_kw("SAVEPOINT") {
            let name = self.expect_ident()?;
            return Ok(Statement::Savepoint { name });
        }
        if self.eat_kw("RELEASE") {
            let _ = self.eat_kw("SAVEPOINT");
            let name = self.expect_ident()?;
            return Ok(Statement::ReleaseSavepoint { name });
        }
        if self.eat_kw("SET") {
            let key = self.expect_ident()?;
            if matches!(self.peek(), Token::Eq) {
                self.next();
            } else {
                let _ = self.eat_kw("TO");
            }
            let value = match self.next() {
                Token::UInt(v) => v.to_string(),
                Token::Ident(s) | Token::QuotedIdent(s) | Token::Str(s) => s,
                other => {
                    return Err(Error::Sql(format!(
                        "Expected value after SET {}, got {:?}",
                        key, other
                    )))
                }
            };
            return Ok(Statement::PragmaSet { key, value });
        }
        if self.eat_kw("VACUUM") {
            let table_sort = if self.is_ident_tok() {
                let table = self.expect_ident()?;
                self.expect_kw("SORT")?;
                self.expect_kw("BY")?;
                let mut cols = Vec::new();
                loop {
                    cols.push(self.expect_ident()?);
                    if matches!(self.peek(), Token::Comma) {
                        self.next();
                    } else {
                        break;
                    }
                }
                Some((table, cols))
            } else {
                None
            };
            return Ok(Statement::Vacuum { table_sort });
        }
        if self.eat_kw("CHECKPOINT") {
            return Ok(Statement::Checkpoint);
        }
        if self.eat_kw("BACKUP") {
            self.expect_kw("TO")?;
            let path = match self.next() {
                Token::Str(s) => s,
                other => {
                    return Err(Error::Sql(format!(
                        "Expected backup path string literal, got {:?}",
                        other
                    )))
                }
            };
            return Ok(Statement::Backup { path });
        }
        if self.eat_kw("PRAGMA") {
            let key = self.expect_ident()?;
            if key.eq_ignore_ascii_case("STATS") {
                return Ok(Statement::PragmaStats);
            }
            if matches!(self.peek(), Token::Eq) {
                self.next();
                let value = match self.next() {
                    Token::UInt(v) => v.to_string(),
                    Token::Ident(s) | Token::QuotedIdent(s) | Token::Str(s) => s,
                    other => {
                        return Err(Error::Sql(format!(
                            "Expected value after PRAGMA {} =, got {:?}",
                            key, other
                        )))
                    }
                };
                return Ok(Statement::PragmaSet { key, value });
            }
            return Ok(Statement::PragmaGet(key));
        }

        Err(Error::Sql(format!(
            "Unsupported SQL statement starting with {:?}",
            self.peek()
        )))
    }

    fn parse_query(&mut self) -> Result<SelectStmt> {
        self.parse_query_with_depth().map(|(sel, _)| sel)
    }

    fn parse_query_with_depth(&mut self) -> Result<(SelectStmt, usize)> {
        self.nested_by(2, |p| {
            let (sel, child_depth) = p.parse_query_inner()?;
            p.check_expr_depth(child_depth)?;
            Ok((sel, 2 + child_depth))
        })
    }

    fn parse_query_inner(&mut self) -> Result<(SelectStmt, usize)> {
        let mut ctes = Vec::new();
        let mut max_cte_depth = 0usize;
        if self.eat_kw("WITH") {
            loop {
                let name = self.expect_ident()?;
                self.expect_kw("AS")?;
                self.expect_tok(Token::LParen)?;
                let (query, q_depth) = self.parse_query_with_depth()?;
                max_cte_depth = max_cte_depth.max(q_depth);
                self.expect_tok(Token::RParen)?;
                ctes.push(CteDef { name, query });
                if matches!(self.peek(), Token::Comma) {
                    self.next();
                } else {
                    break;
                }
            }
        }
        self.expect_kw("SELECT")?;
        let (mut sel, sel_depth) = self.parse_select_after_kw()?;
        sel.ctes = ctes;
        Ok((sel, max_cte_depth.max(sel_depth)))
    }

    fn parse_table_ref(&mut self) -> Result<(TableRef, usize)> {
        let (factor, depth) = if matches!(self.peek(), Token::LParen) {
            self.next();
            let (sub, sub_h) = self.parse_query_with_depth()?;
            self.expect_tok(Token::RParen)?;
            (TableFactor::Subquery(Box::new(sub)), sub_h)
        } else {
            (TableFactor::Table(self.expect_ident()?), 0)
        };
        let alias = if self.eat_kw("AS") {
            Some(self.expect_ident()?)
        } else if self.is_ident_tok() && !self.is_clause_kw() {
            Some(self.expect_ident()?)
        } else {
            None
        };
        Ok((TableRef { factor, alias }, depth))
    }

    /// A term of ORDER BY or GROUP BY. A bare integer literal there is the number of a result
    /// column, so a parameter gets a CAST around it, which keeps it a value.
    fn parse_term_with_depth(&mut self) -> Result<(Expr, usize)> {
        let start = self.pos;
        let (expr, h) = self.parse_expr_with_depth()?;
        let is_param = |t: &Token| matches!(t, Token::Question | Token::DollarParam(_));
        if column_number(&expr).is_none() || !self.tokens[start..self.pos].iter().any(is_param) {
            return Ok((expr, h));
        }
        let h = self.check_expr_depth(h + 1)?;
        Ok((Expr::Cast { expr: Box::new(expr), target_type: ColumnType::Integer }, h))
    }

    fn parse_order_by_list_with_depth(&mut self) -> Result<(Vec<(Expr, bool)>, usize)> {
        let mut order_by = Vec::new();
        let mut max_depth = 0usize;
        loop {
            let (e, h) = self.parse_term_with_depth()?;
            max_depth = max_depth.max(h);
            let asc = if self.eat_kw("DESC") {
                false
            } else {
                let _ = self.eat_kw("ASC");
                true
            };
            order_by.push((e, asc));
            if matches!(self.peek(), Token::Comma) {
                self.next();
            } else {
                break;
            }
        }
        Ok((order_by, max_depth))
    }

    fn parse_select_after_kw(&mut self) -> Result<(SelectStmt, usize)> {
        let distinct = self.eat_kw("DISTINCT");
        let mut items = Vec::new();
        let mut max_depth = 0usize;
        loop {
            if matches!(self.peek(), Token::Star) {
                self.next();
                items.push(SelectItem::Wildcard(None));
            } else if self.is_ident_tok()
                && matches!(self.peek_n(1), Token::Dot)
                && matches!(self.peek_n(2), Token::Star)
            {
                let tbl = self.expect_ident()?;
                self.next();
                self.next();
                items.push(SelectItem::Wildcard(Some(tbl)));
            } else {
                let (expr, h) = self.parse_expr_with_depth()?;
                max_depth = max_depth.max(h);
                let alias = if self.eat_kw("AS") {
                    Some(self.expect_ident()?)
                } else if self.is_ident_tok() && !self.is_clause_kw() {
                    Some(self.expect_ident()?)
                } else {
                    None
                };
                items.push(SelectItem::Expr { expr, alias });
            }
            if matches!(self.peek(), Token::Comma) {
                self.next();
            } else {
                break;
            }
        }

        self.expect_kw("FROM")?;
        let (from, from_h) = self.parse_table_ref()?;
        max_depth = max_depth.max(from_h);

        let mut joins = Vec::new();
        loop {
            let kind = if self.eat_kw("INNER") {
                self.expect_kw("JOIN")?;
                Some(JoinKind::Inner)
            } else if self.eat_kw("LEFT") {
                let _ = self.eat_kw("OUTER");
                self.expect_kw("JOIN")?;
                Some(JoinKind::Left)
            } else if self.eat_kw("JOIN") {
                Some(JoinKind::Inner)
            } else if self.eat_kw("RIGHT")
                || self.eat_kw("FULL")
                || self.eat_kw("CROSS")
                || self.eat_kw("NATURAL")
            {
                return Err(Error::Sql(
                    "Unsupported JOIN type (only INNER JOIN and LEFT [OUTER] JOIN are supported)"
                        .into(),
                ));
            } else {
                None
            };
            if let Some(kind) = kind {
                let (table, table_h) = self.parse_table_ref()?;
                max_depth = max_depth.max(table_h);
                self.expect_kw("ON")?;
                let (on, on_h) = self.parse_expr_with_depth()?;
                max_depth = max_depth.max(on_h);
                joins.push(JoinClause { kind, table, on });
            } else {
                break;
            }
        }

        let where_clause = if self.eat_kw("WHERE") {
            let (e, h) = self.parse_expr_with_depth()?;
            max_depth = max_depth.max(h);
            Some(e)
        } else {
            None
        };

        let mut group_by = Vec::new();
        if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            loop {
                let (e, h) = self.parse_term_with_depth()?;
                max_depth = max_depth.max(h);
                group_by.push(e);
                if matches!(self.peek(), Token::Comma) {
                    self.next();
                } else {
                    break;
                }
            }
        }

        let having = if self.eat_kw("HAVING") {
            let (e, h) = self.parse_expr_with_depth()?;
            max_depth = max_depth.max(h);
            Some(e)
        } else {
            None
        };

        let order_by = if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            let (list, h) = self.parse_order_by_list_with_depth()?;
            max_depth = max_depth.max(h);
            list
        } else {
            Vec::new()
        };

        let limit = if self.eat_kw("LIMIT") {
            match self.next() {
                Token::UInt(n) => {
                    let v = usize::try_from(n)
                        .map_err(|_| Error::Sql(format!("LIMIT out of range: {}", n)))?;
                    Some(v)
                }
                Token::Question => match self.bind_next_param()? {
                    Value::Integer(n) if n >= 0 => {
                        let v = usize::try_from(n)
                            .map_err(|_| Error::Sql(format!("LIMIT out of range: {}", n)))?;
                        Some(v)
                    }
                    other => return Err(Error::Sql(format!("Invalid LIMIT parameter: {:?}", other))),
                },
                Token::DollarParam(idx) => match self.bind_numbered_param(idx)? {
                    Value::Integer(n) if n >= 0 => {
                        let v = usize::try_from(n)
                            .map_err(|_| Error::Sql(format!("LIMIT out of range: {}", n)))?;
                        Some(v)
                    }
                    other => return Err(Error::Sql(format!("Invalid LIMIT parameter: {:?}", other))),
                },
                other => return Err(Error::Sql(format!("Invalid LIMIT: {:?}", other))),
            }
        } else {
            None
        };

        let offset = if self.eat_kw("OFFSET") {
            match self.next() {
                Token::UInt(n) => {
                    let v = usize::try_from(n)
                        .map_err(|_| Error::Sql(format!("OFFSET out of range: {}", n)))?;
                    Some(v)
                }
                Token::Question => match self.bind_next_param()? {
                    Value::Integer(n) if n >= 0 => {
                        let v = usize::try_from(n)
                            .map_err(|_| Error::Sql(format!("OFFSET out of range: {}", n)))?;
                        Some(v)
                    }
                    other => return Err(Error::Sql(format!("Invalid OFFSET parameter: {:?}", other))),
                },
                Token::DollarParam(idx) => match self.bind_numbered_param(idx)? {
                    Value::Integer(n) if n >= 0 => {
                        let v = usize::try_from(n)
                            .map_err(|_| Error::Sql(format!("OFFSET out of range: {}", n)))?;
                        Some(v)
                    }
                    other => return Err(Error::Sql(format!("Invalid OFFSET parameter: {:?}", other))),
                },
                other => return Err(Error::Sql(format!("Invalid OFFSET: {:?}", other))),
            }
        } else {
            None
        };

        Ok((
            SelectStmt {
                ctes: Vec::new(),
                distinct,
                items,
                from,
                joins,
                where_clause,
                group_by,
                having,
                order_by,
                limit,
                offset,
            },
            max_depth,
        ))
    }

    fn parse_window_over(&mut self) -> Result<(WindowSpec, usize)> {
        self.expect_tok(Token::LParen)?;
        let mut partition_by = Vec::new();
        let mut max_depth = 0usize;
        if self.eat_kw("PARTITION") {
            self.expect_kw("BY")?;
            loop {
                let (e, h) = self.parse_expr_with_depth()?;
                max_depth = max_depth.max(h);
                partition_by.push(e);
                if matches!(self.peek(), Token::Comma) {
                    self.next();
                } else {
                    break;
                }
            }
        }
        let order_by = if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            let (list, h) = self.parse_order_by_list_with_depth()?;
            max_depth = max_depth.max(h);
            list
        } else {
            Vec::new()
        };
        self.expect_tok(Token::RParen)?;
        Ok((
            WindowSpec {
                partition_by,
                order_by,
            },
            max_depth,
        ))
    }

    fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_expr_with_depth().map(|(e, _)| e)
    }

    fn parse_expr_with_depth(&mut self) -> Result<(Expr, usize)> {
        self.nested(|p| p.parse_or())
    }

    fn parse_or(&mut self) -> Result<(Expr, usize)> {
        let (mut left, mut left_h) = self.parse_and()?;
        while self.eat_kw("OR") {
            let (right, right_h) = self.parse_and()?;
            let h = self.check_or_depth(left_h.max(right_h) + 1)?;
            left = Expr::Binary {
                left: Box::new(left),
                op: BinOp::Or,
                right: Box::new(right),
            };
            left_h = h;
        }
        Ok((left, left_h))
    }

    fn parse_and(&mut self) -> Result<(Expr, usize)> {
        let (mut left, mut left_h) = self.parse_not()?;
        while self.eat_kw("AND") {
            let (right, right_h) = self.parse_not()?;
            let h = self.check_expr_depth(left_h.max(right_h) + 1)?;
            left = Expr::Binary {
                left: Box::new(left),
                op: BinOp::And,
                right: Box::new(right),
            };
            left_h = h;
        }
        Ok((left, left_h))
    }

    fn parse_not(&mut self) -> Result<(Expr, usize)> {
        if self.eat_kw("NOT") {
            let (inner, h) = self.nested(|p| p.parse_not())?;
            let depth = self.check_expr_depth(h + 1)?;
            return Ok((Expr::UnaryNot(Box::new(inner)), depth));
        }
        self.parse_comparison()
    }

    fn parse_comparison(&mut self) -> Result<(Expr, usize)> {
        let (left, left_h) = self.parse_additive()?;
        if self.eat_kw("IS") {
            let negated = self.eat_kw("NOT");
            self.expect_kw("NULL")?;
            let h = self.check_expr_depth(left_h + 1)?;
            return Ok((
                Expr::IsNull {
                    expr: Box::new(left),
                    negated,
                },
                h,
            ));
        }
        let not_prefix = self.eat_kw("NOT");
        if self.eat_kw("BETWEEN") {
            let (low, low_h) = self.parse_additive()?;
            self.expect_kw("AND")?;
            let (high, high_h) = self.parse_additive()?;
            let h = self.check_expr_depth(left_h.max(low_h).max(high_h) + 1)?;
            return Ok((
                Expr::Between {
                    expr: Box::new(left),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated: not_prefix,
                },
                h,
            ));
        }
        if self.eat_kw("IN") {
            self.expect_tok(Token::LParen)?;
            if self.is_kw("SELECT") || self.is_kw("WITH") {
                let (sub, sub_h) = self.parse_query_with_depth()?;
                self.expect_tok(Token::RParen)?;
                let h = self.check_expr_depth(left_h.max(sub_h) + 1)?;
                return Ok((
                    Expr::InSubquery {
                        expr: Box::new(left),
                        subquery: Box::new(sub),
                        negated: not_prefix,
                    },
                    h,
                ));
            }
            let mut list = Vec::new();
            let mut max_item_h = 0usize;
            loop {
                let (item, item_h) = self.parse_expr_with_depth()?;
                max_item_h = max_item_h.max(item_h);
                list.push(item);
                if matches!(self.peek(), Token::Comma) {
                    self.next();
                } else {
                    break;
                }
            }
            self.expect_tok(Token::RParen)?;
            let h = self.check_expr_depth(left_h.max(max_item_h) + 1)?;
            return Ok((
                Expr::InList {
                    expr: Box::new(left),
                    list,
                    negated: not_prefix,
                },
                h,
            ));
        }
        if self.eat_kw("LIKE") {
            let (right, right_h) = self.parse_additive()?;
            let h = self.check_expr_depth(left_h.max(right_h) + 1)?;
            let e = Expr::Binary {
                left: Box::new(left),
                op: BinOp::Like,
                right: Box::new(right),
            };
            return if not_prefix {
                let nh = self.check_expr_depth(h + 1)?;
                Ok((Expr::UnaryNot(Box::new(e)), nh))
            } else {
                Ok((e, h))
            };
        }
        if not_prefix {
            return Err(Error::Sql("Unexpected NOT in expression".into()));
        }

        let op = match self.peek() {
            Token::Eq => Some(BinOp::Eq),
            Token::Ne => Some(BinOp::Ne),
            Token::Lt => Some(BinOp::Lt),
            Token::Le => Some(BinOp::Le),
            Token::Gt => Some(BinOp::Gt),
            Token::Ge => Some(BinOp::Ge),
            _ => None,
        };
        if let Some(op) = op {
            self.next();
            let (right, right_h) = self.parse_additive()?;
            let h = self.check_expr_depth(left_h.max(right_h) + 1)?;
            return Ok((
                Expr::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                },
                h,
            ));
        }
        Ok((left, left_h))
    }

    fn parse_additive(&mut self) -> Result<(Expr, usize)> {
        let (mut left, mut left_h) = self.parse_multiplicative()?;
        loop {
            let op = match self.peek() {
                Token::Plus => BinOp::Add,
                Token::Minus => BinOp::Sub,
                _ => break,
            };
            self.next();
            let (right, right_h) = self.parse_multiplicative()?;
            let h = self.check_expr_depth(left_h.max(right_h) + 1)?;
            left = Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            };
            left_h = h;
        }
        Ok((left, left_h))
    }

    fn parse_multiplicative(&mut self) -> Result<(Expr, usize)> {
        let (mut left, mut left_h) = self.parse_primary()?;
        loop {
            let op = match self.peek() {
                Token::Star => BinOp::Mul,
                Token::Slash => BinOp::Div,
                _ => break,
            };
            self.next();
            let (right, right_h) = self.parse_primary()?;
            let h = self.check_expr_depth(left_h.max(right_h) + 1)?;
            left = Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            };
            left_h = h;
        }
        Ok((left, left_h))
    }

    // Keep call arguments off the stack when parsing nested parentheses and CHECK constraints.
    fn parse_first_last(&mut self, name: &str) -> Result<(Expr, usize)> {
        self.next(); // (
        let (value, value_h) = self.parse_expr_with_depth()?;
        self.expect_tok(Token::Comma)?;
        let (ts, ts_h) = self.parse_expr_with_depth()?;
        self.expect_tok(Token::RParen)?;
        let agg = if name == "FIRST" {
            AggFunc::First(Box::new(value), Box::new(ts))
        } else {
            AggFunc::Last(Box::new(value), Box::new(ts))
        };
        let h = self.check_expr_depth(value_h.max(ts_h) + 1)?;
        Ok((Expr::Aggregate(agg), h))
    }

    fn parse_scalar_call(&mut self, func: ScalarFunc) -> Result<(Expr, usize)> {
        self.next(); // (
        let mut args = Vec::new();
        let mut max_child = 0;
        if !matches!(self.peek(), Token::RParen) {
            loop {
                let (arg, h) = self.parse_expr_with_depth()?;
                max_child = max_child.max(h);
                args.push(arg);
                if matches!(self.peek(), Token::Comma) {
                    self.next();
                } else {
                    break;
                }
            }
        }
        self.expect_tok(Token::RParen)?;
        let (min, max) = match func {
            ScalarFunc::TimeBucket => (2, 3),
            ScalarFunc::Now => (0, 1),
        };
        if args.len() < min || args.len() > max {
            return Err(Error::Sql(format!(
                "{}() takes {} to {} arguments, got {}",
                func.name(),
                min,
                max,
                args.len()
            )));
        }
        let h = if args.is_empty() {
            0
        } else {
            self.check_expr_depth(max_child + 1)?
        };
        Ok((Expr::Function { func, args }, h))
    }

    fn parse_aggregate_call(&mut self, name: &str) -> Result<(Expr, usize)> {
        self.next(); // (
        let (agg, arg_h) = if name == "COUNT" && matches!(self.peek(), Token::Star) {
            self.next();
            (AggFunc::CountStar, 0)
        } else {
            let distinct = name == "COUNT" && self.eat_kw("DISTINCT");
            let (arg, h) = self.parse_expr_with_depth()?;
            let arg = Box::new(arg);
            let agg = match name {
                "COUNT" => AggFunc::Count(arg, distinct),
                "SUM" => AggFunc::Sum(arg),
                "AVG" => AggFunc::Avg(arg),
                "MIN" => AggFunc::Min(arg),
                "MAX" => AggFunc::Max(arg),
                _ => unreachable!(),
            };
            (agg, h)
        };
        self.expect_tok(Token::RParen)?;
        if self.eat_kw("OVER") {
            let (over, over_h) = self.parse_window_over()?;
            let wf = match agg {
                AggFunc::CountStar => WindowFunc::CountStar,
                AggFunc::Sum(e) => WindowFunc::Sum(e),
                AggFunc::Avg(e) => WindowFunc::Avg(e),
                _ => {
                    return Err(Error::Sql(
                        "Unsupported window function with OVER(...)".into(),
                    ))
                }
            };
            let h = self.check_expr_depth(arg_h.max(over_h) + 1)?;
            return Ok((Expr::Window { func: wf, over }, h));
        }
        let h = if matches!(agg, AggFunc::CountStar) {
            0
        } else {
            self.check_expr_depth(arg_h + 1)?
        };
        Ok((Expr::Aggregate(agg), h))
    }

    fn parse_primary(&mut self) -> Result<(Expr, usize)> {
        match self.next() {
            Token::UInt(v) => {
                let iv = i64::try_from(v)
                    .map_err(|_| Error::Sql(format!("Integer literal out of range: {}", v)))?;
                Ok((Expr::Literal(Value::Integer(iv)), 0))
            }
            Token::Float(v) => Ok((Expr::Literal(Value::Real(v)), 0)),
            Token::Str(s) => Ok((Expr::Literal(Value::Text(s)), 0)),
            Token::Blob(b) => Ok((Expr::Literal(Value::Blob(b)), 0)),
            Token::Question => Ok((Expr::Literal(self.bind_next_param()?), 0)),
            Token::DollarParam(idx) => Ok((Expr::Literal(self.bind_numbered_param(idx)?), 0)),
            Token::Minus => {
                match self.peek().clone() {
                    Token::UInt(v) => {
                        self.next();
                        if v == (i64::MAX as u64) + 1 {
                            return Ok((Expr::Literal(Value::Integer(i64::MIN)), 0));
                        }
                        let iv = i64::try_from(v).map_err(|_| {
                            Error::Sql(format!("Integer literal out of range: -{}", v))
                        })?;
                        return Ok((Expr::Literal(Value::Integer(-iv)), 0));
                    }
                    Token::Float(v) => {
                        self.next();
                        return Ok((Expr::Literal(Value::Real(-v)), 0));
                    }
                    _ => {}
                }
                let (inner, h) = self.nested(|p| p.parse_primary())?;
                let depth = self.check_expr_depth(h + 1)?;
                Ok((Expr::UnaryNeg(Box::new(inner)), depth))
            }
            Token::LParen => {
                let (e, h) = self.parse_expr_with_depth()?;
                self.expect_tok(Token::RParen)?;
                Ok((e, h))
            }
            Token::QuotedIdent(s) => {
                if matches!(self.peek(), Token::Dot) {
                    self.next();
                    let col = self.expect_ident()?;
                    return Ok((
                        Expr::Column {
                            table: Some(s),
                            name: col,
                        },
                        0,
                    ));
                }
                Ok((
                    Expr::Column {
                        table: None,
                        name: s,
                    },
                    0,
                ))
            }
            Token::Ident(s) => {
                if s.eq_ignore_ascii_case("NULL") {
                    return Ok((Expr::Literal(Value::Null), 0));
                }
                if s.eq_ignore_ascii_case("TRUE") {
                    return Ok((Expr::Literal(Value::Integer(1)), 0));
                }
                if s.eq_ignore_ascii_case("FALSE") {
                    return Ok((Expr::Literal(Value::Integer(0)), 0));
                }
                if s.eq_ignore_ascii_case("CASE") {
                    let mut whens = Vec::new();
                    let mut max_child = 0usize;
                    while self.eat_kw("WHEN") {
                        let (cond, ch) = self.parse_expr_with_depth()?;
                        max_child = max_child.max(ch);
                        self.expect_kw("THEN")?;
                        let (val, vh) = self.parse_expr_with_depth()?;
                        max_child = max_child.max(vh);
                        whens.push((cond, val));
                    }
                    let else_expr = if self.eat_kw("ELSE") {
                        let (e, eh) = self.parse_expr_with_depth()?;
                        max_child = max_child.max(eh);
                        Some(Box::new(e))
                    } else {
                        None
                    };
                    self.expect_kw("END")?;
                    let h = self.check_expr_depth(max_child + 1)?;
                    return Ok((Expr::Case { whens, else_expr }, h));
                }
                // CAST, Window & Aggregate functions
                if matches!(self.peek(), Token::LParen) {
                    let upper = s.to_ascii_uppercase();
                    if upper == "CAST" {
                        self.next(); // (
                        let (expr, child_h) = self.parse_expr_with_depth()?;
                        self.expect_kw("AS")?;
                        let target_type = self.parse_column_type()?;
                        self.expect_tok(Token::RParen)?;
                        let h = self.check_expr_depth(child_h + 1)?;
                        return Ok((
                            Expr::Cast {
                                expr: Box::new(expr),
                                target_type,
                            },
                            h,
                        ));
                    }
                    if matches!(upper.as_str(), "ROW_NUMBER" | "RANK") {
                        self.next();
                        self.expect_tok(Token::RParen)?;
                        self.expect_kw("OVER")?;
                        let (over, over_h) = self.parse_window_over()?;
                        let func = if upper == "ROW_NUMBER" {
                            WindowFunc::RowNumber
                        } else {
                            WindowFunc::Rank
                        };
                        let h = self.check_expr_depth(over_h + 1)?;
                        return Ok((Expr::Window { func, over }, h));
                    }
                    if matches!(upper.as_str(), "FIRST" | "LAST") {
                        return self.parse_first_last(&upper);
                    }
                    if let Some(func) = ScalarFunc::from_name(&upper) {
                        return self.parse_scalar_call(func);
                    }
                    if matches!(upper.as_str(), "COUNT" | "SUM" | "AVG" | "MIN" | "MAX") {
                        return self.parse_aggregate_call(&upper);
                    }
                }
                if matches!(self.peek(), Token::Dot) {
                    self.next();
                    let col = self.expect_ident()?;
                    return Ok((
                        Expr::Column {
                            table: Some(s),
                            name: col,
                        },
                        0,
                    ));
                }
                Ok((
                    Expr::Column {
                        table: None,
                        name: s,
                    },
                    0,
                ))
            }
            other => Err(Error::Sql(format!(
                "Unexpected token in expression: {:?}",
                other
            ))),
        }
    }
}

pub fn parse_sql(sql: &str) -> Result<Vec<Statement>> {
    parse_sql_with_params(sql, &[])
}

pub fn parse_sql_with_params(sql: &str, params: &[Value]) -> Result<Vec<Statement>> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser::new(tokens, params);
    let stmts = parser.parse_statements()?;
    parser.verify_all_params_used()?;
    Ok(stmts)
}

/// Parses a standalone SQL expression string (used for CHECK constraints).
pub fn parse_expr_str(sql: &str) -> Result<Expr> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser::new(tokens, &[]);
    let expr = parser.parse_expr()?;
    if !matches!(parser.peek(), Token::Eof) {
        return Err(Error::Sql(format!(
            "Unexpected trailing tokens in expression: {:?}",
            parser.peek()
        )));
    }
    Ok(expr)
}

/// Formats an `Expr` AST back into canonical SQL text (for persisting CHECK constraints).
/// Rejects subqueries, aggregates, and window expressions that are invalid inside CHECK.
pub fn format_expr(expr: &Expr) -> Result<String> {
    fn quote_ident(s: &str) -> String {
        format!("\"{}\"", s.replace('"', "\"\""))
    }
    fn fmt_val(v: &Value) -> Result<String> {
        match v {
            Value::Null => Ok("NULL".into()),
            Value::Integer(i) => Ok(i.to_string()),
            Value::Real(f) => {
                if !f.is_finite() {
                    return Err(Error::Sql(format!(
                        "Non-finite floating-point value ({}) is not valid in SQL expressions",
                        f
                    )));
                }
                let s = f.to_string();
                if !s.contains('.') && !s.contains('e') && !s.contains('E') {
                    Ok(format!("{}.0", s))
                } else {
                    Ok(s)
                }
            }
            Value::Text(s) => Ok(format!("'{}'", s.replace('\'', "''"))),
            Value::Blob(b) => {
                let mut out = String::from("X'");
                for byte in b {
                    out.push_str(&format!("{:02X}", byte));
                }
                out.push('\'');
                Ok(out)
            }
        }
    }
    match expr {
        Expr::Literal(v) => fmt_val(v),
        Expr::Column { table: None, name } => Ok(quote_ident(name)),
        Expr::Column {
            table: Some(t),
            name,
        } => Ok(format!("{}.{}", quote_ident(t), quote_ident(name))),
        Expr::UnaryNot(e) => Ok(format!("(NOT {})", format_expr(e)?)),
        Expr::UnaryNeg(e) => Ok(format!("(- {})", format_expr(e)?)),
        Expr::Binary { left, op, right } => {
            let op_s = match op {
                BinOp::Eq => "=",
                BinOp::Ne => "!=",
                BinOp::Lt => "<",
                BinOp::Le => "<=",
                BinOp::Gt => ">",
                BinOp::Ge => ">=",
                BinOp::And => "AND",
                BinOp::Or => "OR",
                BinOp::Like => "LIKE",
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
            };
            Ok(format!(
                "({} {} {})",
                format_expr(left)?,
                op_s,
                format_expr(right)?
            ))
        }
        Expr::IsNull { expr, negated } => {
            if *negated {
                Ok(format!("({} IS NOT NULL)", format_expr(expr)?))
            } else {
                Ok(format!("({} IS NULL)", format_expr(expr)?))
            }
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let kw = if *negated { "NOT BETWEEN" } else { "BETWEEN" };
            Ok(format!(
                "({} {} {} AND {})",
                format_expr(expr)?,
                kw,
                format_expr(low)?,
                format_expr(high)?
            ))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let kw = if *negated { "NOT IN" } else { "IN" };
            let mut items = Vec::with_capacity(list.len());
            for item in list {
                items.push(format_expr(item)?);
            }
            Ok(format!(
                "({} {} ({}))",
                format_expr(expr)?,
                kw,
                items.join(", ")
            ))
        }
        Expr::Case { whens, else_expr } => {
            let mut s = String::from("(CASE");
            for (c, v) in whens {
                s.push_str(&format!(" WHEN {} THEN {}", format_expr(c)?, format_expr(v)?));
            }
            if let Some(e) = else_expr {
                s.push_str(&format!(" ELSE {}", format_expr(e)?));
            }
            s.push_str(" END)");
            Ok(s)
        }
        Expr::Cast { expr, target_type } => Ok(format!(
            "CAST({} AS {})",
            format_expr(expr)?,
            target_type.as_str()
        )),
        Expr::InSubquery { .. } => Err(Error::Sql(
            "Subqueries are not allowed in CHECK constraints".into(),
        )),
        Expr::Aggregate(_) => Err(Error::Sql(
            "Aggregate functions are not allowed in CHECK constraints".into(),
        )),
        Expr::Window { .. } => Err(Error::Sql(
            "Window functions are not allowed in CHECK constraints".into(),
        )),
        Expr::Function { func, args } => {
            if *func == ScalarFunc::Now {
                return Err(Error::Sql(
                    "NOW() is not allowed in CHECK constraints".into(),
                ));
            }
            let mut parts = Vec::with_capacity(args.len());
            for a in args {
                parts.push(format_expr(a)?);
            }
            Ok(format!("{}({})", func.name(), parts.join(", ")))
        }
    }
}

/// Rewrites column references matching `old_name` (unqualified or qualified with `table_name`)
/// inside an `Expr` AST to `new_name` (used by `ALTER TABLE RENAME COLUMN` on CHECK constraints).
pub fn rename_column_in_expr(expr: &mut Expr, table_name: &str, old_name: &str, new_name: &str) {
    match expr {
        Expr::Literal(_) => {}
        Expr::Column { table, name } => {
            let tbl_ok = match table {
                None => true,
                Some(t) => t.eq_ignore_ascii_case(table_name),
            };
            if tbl_ok && name.eq_ignore_ascii_case(old_name) {
                *name = new_name.to_string();
            }
        }
        Expr::UnaryNot(e)
        | Expr::UnaryNeg(e)
        | Expr::IsNull { expr: e, .. }
        | Expr::Cast { expr: e, .. } => {
            rename_column_in_expr(e, table_name, old_name, new_name);
        }
        Expr::Binary { left, right, .. } => {
            rename_column_in_expr(left, table_name, old_name, new_name);
            rename_column_in_expr(right, table_name, old_name, new_name);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            rename_column_in_expr(expr, table_name, old_name, new_name);
            rename_column_in_expr(low, table_name, old_name, new_name);
            rename_column_in_expr(high, table_name, old_name, new_name);
        }
        Expr::Function { args, .. } => {
            for a in args {
                rename_column_in_expr(a, table_name, old_name, new_name);
            }
        }
        Expr::InList { expr, list, .. } => {
            rename_column_in_expr(expr, table_name, old_name, new_name);
            for item in list {
                rename_column_in_expr(item, table_name, old_name, new_name);
            }
        }
        Expr::Case { whens, else_expr } => {
            for (c, v) in whens {
                rename_column_in_expr(c, table_name, old_name, new_name);
                rename_column_in_expr(v, table_name, old_name, new_name);
            }
            if let Some(e) = else_expr {
                rename_column_in_expr(e, table_name, old_name, new_name);
            }
        }
        Expr::InSubquery { expr, .. } => {
            rename_column_in_expr(expr, table_name, old_name, new_name);
        }
        Expr::Aggregate(_) | Expr::Window { .. } => {}
    }
}

// ============================================================================
// Column analysis, Secondary Index Extraction, Zone-Map & Bloom Pruning
// ============================================================================

/// Conjunctive predicates extracted for a single column (for composite & range B-tree planning).
#[derive(Debug, Clone)]
pub struct ColumnPredicates {
    /// Equality values (`col = v` or `col IN (v1, v2, ...)`).
    pub eq_values: Option<Vec<Value>>,
    pub range_lo: RangeBound,
    pub range_hi: RangeBound,
}

impl Default for ColumnPredicates {
    fn default() -> Self {
        ColumnPredicates {
            eq_values: None,
            range_lo: RangeBound::Unbounded,
            range_hi: RangeBound::Unbounded,
        }
    }
}

impl ColumnPredicates {
    pub fn has_range(&self) -> bool {
        !matches!(self.range_lo, RangeBound::Unbounded)
            || !matches!(self.range_hi, RangeBound::Unbounded)
    }

    fn tighten_lo(&mut self, bound: RangeBound) {
        self.range_lo = match (&self.range_lo, bound) {
            (RangeBound::Unbounded, b) => b,
            (RangeBound::Included(cur), RangeBound::Included(new)) => {
                if new.sql_cmp(cur).is_gt() {
                    RangeBound::Included(new)
                } else {
                    RangeBound::Included(cur.clone())
                }
            }
            (RangeBound::Included(cur), RangeBound::Excluded(new)) => {
                if !new.sql_cmp(cur).is_lt() {
                    RangeBound::Excluded(new)
                } else {
                    RangeBound::Included(cur.clone())
                }
            }
            (RangeBound::Excluded(cur), RangeBound::Included(new)) => {
                if new.sql_cmp(cur).is_gt() {
                    RangeBound::Included(new)
                } else {
                    RangeBound::Excluded(cur.clone())
                }
            }
            (RangeBound::Excluded(cur), RangeBound::Excluded(new)) => {
                if new.sql_cmp(cur).is_gt() {
                    RangeBound::Excluded(new)
                } else {
                    RangeBound::Excluded(cur.clone())
                }
            }
            (cur, RangeBound::Unbounded) => cur.clone(),
        };
    }

    fn tighten_hi(&mut self, bound: RangeBound) {
        self.range_hi = match (&self.range_hi, bound) {
            (RangeBound::Unbounded, b) => b,
            (RangeBound::Included(cur), RangeBound::Included(new)) => {
                if new.sql_cmp(cur).is_lt() {
                    RangeBound::Included(new)
                } else {
                    RangeBound::Included(cur.clone())
                }
            }
            (RangeBound::Included(cur), RangeBound::Excluded(new)) => {
                if !new.sql_cmp(cur).is_gt() {
                    RangeBound::Excluded(new)
                } else {
                    RangeBound::Included(cur.clone())
                }
            }
            (RangeBound::Excluded(cur), RangeBound::Included(new)) => {
                if new.sql_cmp(cur).is_lt() {
                    RangeBound::Included(new)
                } else {
                    RangeBound::Excluded(cur.clone())
                }
            }
            (RangeBound::Excluded(cur), RangeBound::Excluded(new)) => {
                if new.sql_cmp(cur).is_lt() {
                    RangeBound::Excluded(new)
                } else {
                    RangeBound::Excluded(cur.clone())
                }
            }
            (cur, RangeBound::Unbounded) => cur.clone(),
        };
    }
}

/// Extracts conjunctive equality, IN-list, and range predicates per column (lowercase key).
pub fn extract_column_predicates(expr: &Expr) -> HashMap<String, ColumnPredicates> {
    let mut map: HashMap<String, ColumnPredicates> = HashMap::new();
    collect_col_preds(expr, &mut map);
    map
}

fn collect_col_preds(expr: &Expr, map: &mut HashMap<String, ColumnPredicates>) {
    match expr {
        Expr::Binary {
            left,
            op: BinOp::And,
            right,
        } => {
            collect_col_preds(left, map);
            collect_col_preds(right, map);
        }
        Expr::Binary { left, op, right } => {
            let (col_name, lit, cmp_op) = match (left.as_ref(), right.as_ref()) {
                (Expr::Column { name, .. }, Expr::Literal(v)) if !v.is_null() => (name, v, *op),
                (Expr::Literal(v), Expr::Column { name, .. }) if !v.is_null() => {
                    let flipped = match op {
                        BinOp::Eq => BinOp::Eq,
                        BinOp::Lt => BinOp::Gt,
                        BinOp::Le => BinOp::Ge,
                        BinOp::Gt => BinOp::Lt,
                        BinOp::Ge => BinOp::Le,
                        _ => return,
                    };
                    (name, v, flipped)
                }
                _ => return,
            };
            let entry = map.entry(col_name.to_ascii_lowercase()).or_default();
            match cmp_op {
                BinOp::Eq => {
                    match &mut entry.eq_values {
                        None => entry.eq_values = Some(vec![lit.clone()]),
                        Some(existing) => {
                            existing.retain(|v| v.sql_cmp(lit).is_eq());
                        }
                    }
                }
                BinOp::Gt => entry.tighten_lo(RangeBound::Excluded(lit.clone())),
                BinOp::Ge => entry.tighten_lo(RangeBound::Included(lit.clone())),
                BinOp::Lt => entry.tighten_hi(RangeBound::Excluded(lit.clone())),
                BinOp::Le => entry.tighten_hi(RangeBound::Included(lit.clone())),
                _ => {}
            }
        }
        Expr::Between {
            expr,
            low,
            high,
            negated: false,
        } => {
            if let (Expr::Column { name, .. }, Expr::Literal(lv), Expr::Literal(hv)) =
                (expr.as_ref(), low.as_ref(), high.as_ref())
            {
                if !lv.is_null() && !hv.is_null() {
                    let entry = map.entry(name.to_ascii_lowercase()).or_default();
                    entry.tighten_lo(RangeBound::Included(lv.clone()));
                    entry.tighten_hi(RangeBound::Included(hv.clone()));
                }
            }
        }
        Expr::InList {
            expr,
            list,
            negated: false,
        } => {
            if let Expr::Column { name, .. } = expr.as_ref() {
                let mut vals = Vec::new();
                let mut all_lit = true;
                for item in list {
                    if let Expr::Literal(v) = item {
                        if !v.is_null() {
                            vals.push(v.clone());
                        }
                    } else {
                        all_lit = false;
                        break;
                    }
                }
                if all_lit && !vals.is_empty() {
                    let entry = map.entry(name.to_ascii_lowercase()).or_default();
                    match &mut entry.eq_values {
                        None => entry.eq_values = Some(vals),
                        Some(existing) => {
                            existing.retain(|ev| vals.iter().any(|nv| ev.sql_cmp(nv).is_eq()));
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

pub fn extract_index_candidates(expr: &Expr) -> Vec<(String, Vec<Value>)> {
    let mut out = Vec::new();
    collect_index_cands(expr, &mut out);
    out
}

fn collect_index_cands(expr: &Expr, out: &mut Vec<(String, Vec<Value>)>) {
    match expr {
        Expr::Binary {
            left,
            op: BinOp::And,
            right,
        } => {
            collect_index_cands(left, out);
            collect_index_cands(right, out);
        }
        Expr::Binary {
            left,
            op: BinOp::Eq,
            right,
        } => match (left.as_ref(), right.as_ref()) {
            (Expr::Column { name, .. }, Expr::Literal(v))
            | (Expr::Literal(v), Expr::Column { name, .. })
                if !v.is_null() =>
            {
                out.push((name.clone(), vec![v.clone()]));
            }
            _ => {}
        },
        Expr::InList {
            expr,
            list,
            negated: false,
        } => {
            if let Expr::Column { name, .. } = expr.as_ref() {
                let mut vals = Vec::new();
                let mut all_lit = true;
                for item in list {
                    if let Expr::Literal(v) = item {
                        if !v.is_null() {
                            vals.push(v.clone());
                        }
                    } else {
                        all_lit = false;
                        break;
                    }
                }
                if all_lit && !vals.is_empty() {
                    out.push((name.clone(), vals));
                }
            }
        }
        _ => {}
    }
}

pub fn collect_expr_columns(expr: &Expr, schema: &TableSchema, mask: &mut [bool]) -> Result<()> {
    match expr {
        Expr::Literal(_) => Ok(()),
        Expr::Column { name, .. } => {
            if let Some(idx) = schema.col_index(name) {
                mask[idx] = true;
            }
            Ok(())
        }
        Expr::UnaryNot(inner) | Expr::UnaryNeg(inner) | Expr::Cast { expr: inner, .. } => {
            collect_expr_columns(inner, schema, mask)
        }
        Expr::Binary { left, right, .. } => {
            collect_expr_columns(left, schema, mask)?;
            collect_expr_columns(right, schema, mask)
        }
        Expr::IsNull { expr, .. } => collect_expr_columns(expr, schema, mask),
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_expr_columns(expr, schema, mask)?;
            collect_expr_columns(low, schema, mask)?;
            collect_expr_columns(high, schema, mask)
        }
        Expr::InList { expr, list, .. } => {
            collect_expr_columns(expr, schema, mask)?;
            for item in list {
                collect_expr_columns(item, schema, mask)?;
            }
            Ok(())
        }
        Expr::InSubquery { expr, .. } => collect_expr_columns(expr, schema, mask),
        Expr::Case { whens, else_expr } => {
            for (c, v) in whens {
                collect_expr_columns(c, schema, mask)?;
                collect_expr_columns(v, schema, mask)?;
            }
            if let Some(e) = else_expr {
                collect_expr_columns(e, schema, mask)?;
            }
            Ok(())
        }
        Expr::Aggregate(agg) => match agg {
            AggFunc::CountStar => Ok(()),
            AggFunc::Count(e, _)
            | AggFunc::Sum(e)
            | AggFunc::Avg(e)
            | AggFunc::Min(e)
            | AggFunc::Max(e) => collect_expr_columns(e, schema, mask),
            AggFunc::First(v, t) | AggFunc::Last(v, t) => {
                collect_expr_columns(v, schema, mask)?;
                collect_expr_columns(t, schema, mask)
            }
        },
        Expr::Function { args, .. } => {
            for a in args {
                collect_expr_columns(a, schema, mask)?;
            }
            Ok(())
        }
        Expr::Window { func, over } => {
            match func {
                WindowFunc::Sum(e) | WindowFunc::Avg(e) => collect_expr_columns(e, schema, mask)?,
                _ => {}
            }
            for p in &over.partition_by {
                collect_expr_columns(p, schema, mask)?;
            }
            for (o, _) in &over.order_by {
                collect_expr_columns(o, schema, mask)?;
            }
            Ok(())
        }
    }
}

pub fn page_might_match(
    expr: &Expr,
    schema: &TableSchema,
    min_rowid: i64,
    max_rowid: i64,
    row_count: u32,
    zone_maps: &[ColumnZoneMap],
    blooms: &[Option<BloomFilter>],
) -> (bool, bool) {
    match expr {
        Expr::Binary {
            left,
            op: BinOp::And,
            right,
        } => {
            let (lz, lb) = page_might_match(
                left, schema, min_rowid, max_rowid, row_count, zone_maps, blooms,
            );
            if !lz || !lb {
                return (lz, lb);
            }
            page_might_match(
                right, schema, min_rowid, max_rowid, row_count, zone_maps, blooms,
            )
        }
        Expr::Binary {
            left,
            op: BinOp::Or,
            right,
        } => {
            let (lz, lb) = page_might_match(
                left, schema, min_rowid, max_rowid, row_count, zone_maps, blooms,
            );
            let (rz, rb) = page_might_match(
                right, schema, min_rowid, max_rowid, row_count, zone_maps, blooms,
            );
            (lz || rz, (lz && lb) || (rz && rb))
        }
        Expr::Binary { left, op, right } => {
            let (col_name, lit, cmp_op) = match (left.as_ref(), right.as_ref()) {
                (Expr::Column { name, .. }, Expr::Literal(v)) => (name, v, *op),
                (Expr::Literal(v), Expr::Column { name, .. }) => {
                    let flipped = match op {
                        BinOp::Eq => BinOp::Eq,
                        BinOp::Ne => BinOp::Ne,
                        BinOp::Lt => BinOp::Gt,
                        BinOp::Le => BinOp::Ge,
                        BinOp::Gt => BinOp::Lt,
                        BinOp::Ge => BinOp::Le,
                        _ => return (true, true),
                    };
                    (name, v, flipped)
                }
                _ => return (true, true),
            };
            if lit.is_null() {
                return (false, true);
            }
            let zm_ok = if let Some(idx) = schema.col_index(col_name) {
                match zone_maps.get(idx).and_then(|zm| {
                    zm.min_val.as_ref().zip(zm.max_val.as_ref())
                }) {
                    Some((lo, hi)) => cmp_bounds(cmp_op, lit, lo, hi),
                    None => true,
                }
            } else if col_name.eq_ignore_ascii_case("rowid") {
                cmp_bounds(cmp_op, lit, &Value::Integer(min_rowid), &Value::Integer(max_rowid))
            } else {
                true
            };
            if !zm_ok {
                return (false, true);
            }
            if cmp_op == BinOp::Eq {
                if let Some(idx) = schema.col_index(col_name) {
                    if let Some(Some(bf)) = blooms.get(idx) {
                        if !bf.might_contain(lit) {
                            return (true, false);
                        }
                    }
                }
            }
            (true, true)
        }
        Expr::Between {
            expr,
            low,
            high,
            negated: false,
        } => {
            if let (Expr::Column { name, .. }, Expr::Literal(lv), Expr::Literal(hv)) =
                (expr.as_ref(), low.as_ref(), high.as_ref())
            {
                if lv.is_null() || hv.is_null() {
                    return (false, true);
                }
                let bounds = if let Some(idx) = schema.col_index(name) {
                    zone_maps
                        .get(idx)
                        .and_then(|zm| zm.min_val.clone().zip(zm.max_val.clone()))
                } else if name.eq_ignore_ascii_case("rowid") {
                    Some((Value::Integer(min_rowid), Value::Integer(max_rowid)))
                } else {
                    None
                };
                if let Some((lo, hi)) = bounds {
                    if hi.sql_cmp(lv).is_lt() || lo.sql_cmp(hv).is_gt() {
                        return (false, true);
                    }
                }
            }
            (true, true)
        }
        Expr::InList {
            expr,
            list,
            negated: false,
        } => {
            if let Expr::Column { name, .. } = expr.as_ref() {
                if let Some(idx) = schema.col_index(name) {
                    if let Some(Some(bf)) = blooms.get(idx) {
                        let mut any_lit = false;
                        let mut all_lit = true;
                        let mut any_hit = false;
                        for item in list {
                            if let Expr::Literal(v) = item {
                                any_lit = true;
                                if bf.might_contain(v) {
                                    any_hit = true;
                                    break;
                                }
                            } else {
                                all_lit = false;
                                break;
                            }
                        }
                        if all_lit && any_lit && !any_hit {
                            return (true, false);
                        }
                    }
                }
            }
            (true, true)
        }
        Expr::IsNull { expr, negated } => {
            if let Expr::Column { name, .. } = expr.as_ref() {
                if let Some(idx) = schema.col_index(name) {
                    if let Some(zm) = zone_maps.get(idx) {
                        if !negated && zm.null_count == 0 {
                            return (false, true);
                        }
                        if *negated && zm.null_count == row_count {
                            return (false, true);
                        }
                    }
                }
            }
            (true, true)
        }
        _ => (true, true),
    }
}

fn cmp_bounds(op: BinOp, lit: &Value, lo: &Value, hi: &Value) -> bool {
    match op {
        BinOp::Eq => !lit.sql_cmp(lo).is_lt() && !lit.sql_cmp(hi).is_gt(),
        BinOp::Lt => lo.sql_cmp(lit).is_lt(),
        BinOp::Le => !lo.sql_cmp(lit).is_gt(),
        BinOp::Gt => hi.sql_cmp(lit).is_gt(),
        BinOp::Ge => !hi.sql_cmp(lit).is_lt(),
        _ => true,
    }
}

// ============================================================================
// Multi-Table Row Context & Zero-Allocation Expression Evaluator
// ============================================================================

#[derive(Debug, Clone)]
pub struct EvalSchema {
    cols: Vec<(String, String)>,
    now: Option<std::time::SystemTime>,
}

impl EvalSchema {
    pub fn from_single(alias: &str, schema: &TableSchema) -> Self {
        let cols = schema
            .columns
            .iter()
            .map(|c| (alias.to_string(), c.name.clone()))
            .collect();
        EvalSchema { cols, now: None }
    }

    pub(crate) fn from_names(alias: &str, names: &[String]) -> Self {
        let cols = names
            .iter()
            .map(|n| (alias.to_string(), n.clone()))
            .collect();
        EvalSchema { cols, now: None }
    }

    pub fn with_now(mut self, now: Option<std::time::SystemTime>) -> Self {
        self.now = now;
        self
    }

    fn extend(&mut self, alias: &str, names: &[String]) {
        for n in names {
            self.cols.push((alias.to_string(), n.clone()));
        }
    }

    fn has_alias(&self, alias: &str) -> bool {
        self.cols.iter().any(|(ta, _)| ta.eq_ignore_ascii_case(alias))
    }

    #[inline]
    fn has_unqualified_col(&self, name: &str) -> bool {
        self.cols.iter().any(|(_, cn)| cn.eq_ignore_ascii_case(name))
    }

    #[inline]
    pub(crate) fn resolve(&self, table: Option<&str>, name: &str) -> Result<usize> {
        if let Some(t) = table {
            let mut found: Option<usize> = None;
            for (idx, (ta, cn)) in self.cols.iter().enumerate() {
                if ta.eq_ignore_ascii_case(t) && cn.eq_ignore_ascii_case(name) {
                    if found.is_some() {
                        return Err(Error::Sql(format!("Ambiguous column '{}.{}'", t, name)));
                    }
                    found = Some(idx);
                }
            }
            found.ok_or_else(|| Error::Sql(format!("Unknown column '{}.{}'", t, name)))
        } else {
            let mut found: Option<usize> = None;
            for (idx, (_, cn)) in self.cols.iter().enumerate() {
                if cn.eq_ignore_ascii_case(name) {
                    if found.is_some() {
                        return Err(Error::Sql(format!("Ambiguous column '{}'", name)));
                    }
                    found = Some(idx);
                }
            }
            found.ok_or_else(|| Error::Sql(format!("Unknown column '{}'", name)))
        }
    }
}

/// The SELECT list without the aliases that have the name of a GROUP BY column. In HAVING and in
/// ORDER BY expressions such a name is the column, as in SQLite.
/// shortcut: a column that is no key stays hidden by its alias, change it if the row that SQLite picks
/// from a group has to match.
pub(crate) fn items_over_groups(
    items: &[SelectItem],
    group_by: &[Expr],
    schema: &EvalSchema,
) -> Result<Vec<SelectItem>> {
    let mut kept = items.to_vec();
    for key in group_by {
        if let Expr::Column { name, .. } = &substitute_select_aliases(key, items, schema, false)? {
            let hidden = |item: &SelectItem| matches!(item, SelectItem::Expr { alias: Some(a), .. } if a.eq_ignore_ascii_case(name));
            kept.retain(|item| !hidden(item));
        }
    }
    Ok(kept)
}

pub(crate) fn substitute_select_aliases(
    expr: &Expr,
    items: &[SelectItem],
    schema: &EvalSchema,
    prefer_alias: bool,
) -> Result<Expr> {
    match expr {
        Expr::Column { table: None, name } => {
            if prefer_alias
                || (!name.eq_ignore_ascii_case("rowid") && !schema.has_unqualified_col(name))
            {
                let mut matched: Option<&Expr> = None;
                for item in items {
                    if let SelectItem::Expr {
                        expr: item_expr,
                        alias: Some(a),
                    } = item
                    {
                        if a.eq_ignore_ascii_case(name) {
                            if matched.is_some() {
                                return Err(Error::Sql(format!(
                                    "Ambiguous column alias '{}'",
                                    name
                                )));
                            }
                            matched = Some(item_expr);
                        }
                    }
                }
                if let Some(item_expr) = matched {
                    return Ok(item_expr.clone());
                }
            }
            Ok(expr.clone())
        }
        Expr::UnaryNot(e) => Ok(Expr::UnaryNot(Box::new(substitute_select_aliases(
            e,
            items,
            schema,
            prefer_alias,
        )?))),
        Expr::UnaryNeg(e) => Ok(Expr::UnaryNeg(Box::new(substitute_select_aliases(
            e,
            items,
            schema,
            prefer_alias,
        )?))),
        Expr::Cast {
            expr: e,
            target_type,
        } => Ok(Expr::Cast {
            expr: Box::new(substitute_select_aliases(e, items, schema, prefer_alias)?),
            target_type: *target_type,
        }),
        Expr::IsNull { expr: e, negated } => Ok(Expr::IsNull {
            expr: Box::new(substitute_select_aliases(e, items, schema, prefer_alias)?),
            negated: *negated,
        }),
        Expr::Between {
            expr: e,
            low,
            high,
            negated,
        } => Ok(Expr::Between {
            expr: Box::new(substitute_select_aliases(e, items, schema, prefer_alias)?),
            low: Box::new(substitute_select_aliases(low, items, schema, prefer_alias)?),
            high: Box::new(substitute_select_aliases(
                high,
                items,
                schema,
                prefer_alias,
            )?),
            negated: *negated,
        }),
        Expr::Binary { left, op, right } => Ok(Expr::Binary {
            left: Box::new(substitute_select_aliases(
                left,
                items,
                schema,
                prefer_alias,
            )?),
            op: *op,
            right: Box::new(substitute_select_aliases(
                right,
                items,
                schema,
                prefer_alias,
            )?),
        }),
        Expr::InList {
            expr: e,
            list,
            negated,
        } => {
            let mut mapped_list = Vec::with_capacity(list.len());
            for x in list {
                mapped_list.push(substitute_select_aliases(x, items, schema, prefer_alias)?);
            }
            Ok(Expr::InList {
                expr: Box::new(substitute_select_aliases(e, items, schema, prefer_alias)?),
                list: mapped_list,
                negated: *negated,
            })
        }
        Expr::Case { whens, else_expr } => {
            let mut mapped_whens = Vec::with_capacity(whens.len());
            for (c, v) in whens {
                mapped_whens.push((
                    substitute_select_aliases(c, items, schema, prefer_alias)?,
                    substitute_select_aliases(v, items, schema, prefer_alias)?,
                ));
            }
            let mapped_else = match else_expr.as_deref() {
                Some(e) => Some(Box::new(substitute_select_aliases(
                    e,
                    items,
                    schema,
                    prefer_alias,
                )?)),
                None => None,
            };
            Ok(Expr::Case {
                whens: mapped_whens,
                else_expr: mapped_else,
            })
        }
        Expr::Aggregate(agg) => {
            let mapped = match agg {
                AggFunc::CountStar => AggFunc::CountStar,
                AggFunc::Count(expr, distinct) => AggFunc::Count(
                    Box::new(substitute_select_aliases(expr, items, schema, false)?),
                    *distinct,
                ),
                AggFunc::Sum(e) => {
                    AggFunc::Sum(Box::new(substitute_select_aliases(e, items, schema, false)?))
                }
                AggFunc::Avg(e) => {
                    AggFunc::Avg(Box::new(substitute_select_aliases(e, items, schema, false)?))
                }
                AggFunc::Min(e) => {
                    AggFunc::Min(Box::new(substitute_select_aliases(e, items, schema, false)?))
                }
                AggFunc::Max(e) => {
                    AggFunc::Max(Box::new(substitute_select_aliases(e, items, schema, false)?))
                }
                AggFunc::First(v, t) => AggFunc::First(
                    Box::new(substitute_select_aliases(v, items, schema, false)?),
                    Box::new(substitute_select_aliases(t, items, schema, false)?),
                ),
                AggFunc::Last(v, t) => AggFunc::Last(
                    Box::new(substitute_select_aliases(v, items, schema, false)?),
                    Box::new(substitute_select_aliases(t, items, schema, false)?),
                ),
            };
            Ok(Expr::Aggregate(mapped))
        }
        Expr::Function { func, args } => {
            let mut mapped_args = Vec::with_capacity(args.len());
            for a in args {
                mapped_args.push(substitute_select_aliases(a, items, schema, prefer_alias)?);
            }
            Ok(Expr::Function {
                func: *func,
                args: mapped_args,
            })
        }
        other => Ok(other.clone()),
    }
}

pub(crate) fn validate_where_columns(expr: &Expr, schema: &EvalSchema) -> Result<()> {
    match expr {
        Expr::Literal(_) => Ok(()),
        Expr::Column { table, name } => {
            if table.is_none() && name.eq_ignore_ascii_case("rowid") {
                return Ok(());
            }
            schema.resolve(table.as_deref(), name)?;
            Ok(())
        }
        Expr::UnaryNot(e)
        | Expr::UnaryNeg(e)
        | Expr::IsNull { expr: e, .. }
        | Expr::Cast { expr: e, .. } => validate_where_columns(e, schema),
        Expr::Binary { left, right, .. } => {
            validate_where_columns(left, schema)?;
            validate_where_columns(right, schema)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_where_columns(expr, schema)?;
            validate_where_columns(low, schema)?;
            validate_where_columns(high, schema)
        }
        Expr::InList { expr, list, .. } => {
            validate_where_columns(expr, schema)?;
            for item in list {
                validate_where_columns(item, schema)?;
            }
            Ok(())
        }
        Expr::Case { whens, else_expr } => {
            for (c, v) in whens {
                validate_where_columns(c, schema)?;
                validate_where_columns(v, schema)?;
            }
            if let Some(e) = else_expr {
                validate_where_columns(e, schema)?;
            }
            Ok(())
        }
        Expr::Aggregate(agg) => match agg {
            AggFunc::CountStar => Ok(()),
            AggFunc::Count(e, _)
            | AggFunc::Sum(e)
            | AggFunc::Avg(e)
            | AggFunc::Min(e)
            | AggFunc::Max(e) => validate_where_columns(e, schema),
            AggFunc::First(v, t) | AggFunc::Last(v, t) => {
                validate_where_columns(v, schema)?;
                validate_where_columns(t, schema)
            }
        },
        Expr::Function { args, .. } => {
            for a in args {
                validate_where_columns(a, schema)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub fn eval_expr(expr: &Expr, schema: &TableSchema, row: Option<&Row>) -> Result<Value> {
    let es = EvalSchema::from_single(&schema.name, schema);
    let vals = row.map(|r| r.values.as_slice());
    let rid = row.map(|r| r.rowid);
    eval_expr_ctx(expr, &es, vals, rid, None)
}

pub fn eval_bool(expr: &Expr, schema: &TableSchema, row: Option<&Row>) -> Result<Option<bool>> {
    value_to_bool(eval_expr(expr, schema, row)?)
}

#[inline]
pub fn eval_expr_fast(expr: &Expr, es: &EvalSchema, row: &Row) -> Result<Value> {
    eval_expr_ctx(expr, es, Some(&row.values), Some(row.rowid), None)
}

#[inline]
pub fn eval_bool_fast(expr: &Expr, es: &EvalSchema, row: &Row) -> Result<Option<bool>> {
    value_to_bool(eval_expr_ctx(expr, es, Some(&row.values), Some(row.rowid), None)?)
}

/// Whether a WHERE or ON condition is true for a row.
///
/// An AND with a false or NULL side removes the row even if the other side fails, and an OR with a
/// true side keeps it. So the result does not depend on which condition an index, a zone map or a
/// join applies first.
pub(crate) fn keeps_row(
    expr: &Expr,
    es: &EvalSchema,
    values: &[Value],
    rowid: Option<i64>,
) -> Result<bool> {
    let eval = |e: &Expr| eval_expr_ctx(e, es, Some(values), rowid, None);
    // A name that does not resolve is always an error.
    let side = |e: &Expr| match keeps_row(e, es, values, rowid) {
        Err(err) if validate_where_columns(e, es).is_ok() => Ok(Err(err)),
        other => other.map(Ok),
    };
    match expr {
        Expr::Binary { left, op: op @ (BinOp::And | BinOp::Or), right } => {
            let decides = *op == BinOp::Or;
            let left = side(left)?;
            if matches!(left, Ok(keeps) if keeps == decides) {
                return Ok(decides);
            }
            let right = side(right)?;
            if matches!(right, Ok(keeps) if keeps == decides) {
                return Ok(decides);
            }
            left.and(right)
        }
        Expr::Between { expr, low, high, negated: false } => {
            let v = eval(expr)?;
            let (low, high) = (eval(low), eval(high));
            let above = low.map(|low| !v.is_null() && !low.is_null() && !v.sql_cmp(&low).is_lt());
            let below = high.map(|high| !v.is_null() && !high.is_null() && !v.sql_cmp(&high).is_gt());
            match (above, below) {
                (Ok(false), _) | (_, Ok(false)) => Ok(false),
                (above, below) => above.and(below),
            }
        }
        _ => Ok(value_to_bool(eval(expr)?)? == Some(true)),
    }
}

pub(crate) fn value_to_bool(v: Value) -> Result<Option<bool>> {
    match v {
        Value::Null => Ok(None),
        Value::Integer(i) => Ok(Some(i != 0)),
        Value::Real(f) => Ok(Some(f != 0.0)),
        Value::Text(s) => Ok(Some(!s.is_empty())),
        Value::Blob(b) => Ok(Some(!b.is_empty())),
    }
}

pub(crate) fn eval_expr_ctx(
    expr: &Expr,
    schema: &EvalSchema,
    row: Option<&[Value]>,
    rowid: Option<i64>,
    group_rows: Option<&[Vec<Value>]>,
) -> Result<Value> {
    match expr {
        Expr::Literal(v) => Ok(v.clone()),
        Expr::Column { table, name } => {
            // Check real schema columns first so a user column named `rowid` is not shadowed.
            if let Ok(idx) = schema.resolve(table.as_deref(), name) {
                let r = row.ok_or_else(|| {
                    Error::Sql(format!("Column '{}' not allowed in constant context", name))
                })?;
                return Ok(r[idx].clone());
            }
            if table.is_none() && name.eq_ignore_ascii_case("rowid") {
                if let Some(id) = rowid {
                    return Ok(Value::Integer(id));
                }
            }
            if row.is_none() {
                return Err(Error::Sql(format!(
                    "Column '{}' not allowed in constant context",
                    name
                )));
            }
            // Re-run resolve to produce the exact Unknown/Ambiguous column error.
            let _ = schema.resolve(table.as_deref(), name)?;
            unreachable!()
        }
        Expr::Aggregate(agg) => {
            let rows = group_rows
                .ok_or_else(|| Error::Sql("Aggregate used outside aggregate context".into()))?;
            eval_aggregate(agg, schema, rows)
        }
        Expr::Window { .. } => Err(Error::Sql(
            "Window function only allowed in SELECT projection".into(),
        )),
        Expr::InSubquery { .. } => Err(Error::Sql(
            "Unresolved IN (SELECT ...) subquery".into(),
        )),
        Expr::Function { func, args } => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval_expr_ctx(a, schema, row, rowid, group_rows)?);
            }
            eval_scalar_func(*func, &vals, schema.now)
        }
        Expr::UnaryNeg(inner) => match eval_expr_ctx(inner, schema, row, rowid, group_rows)? {
            Value::Null => Ok(Value::Null),
            Value::Integer(v) => v.checked_neg().map(Value::Integer).ok_or_else(integer_overflow),
            Value::Real(v) => Ok(Value::Real(-v)),
            other => Err(Error::Sql(format!("Cannot negate {:?}", other))),
        },
        Expr::UnaryNot(inner) => {
            match value_to_bool(eval_expr_ctx(inner, schema, row, rowid, group_rows)?)? {
                None => Ok(Value::Null),
                Some(b) => Ok(Value::Integer(if b { 0 } else { 1 })),
            }
        }
        Expr::IsNull { expr, negated } => {
            let v = eval_expr_ctx(expr, schema, row, rowid, group_rows)?;
            let res = if *negated { !v.is_null() } else { v.is_null() };
            Ok(Value::Integer(if res { 1 } else { 0 }))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = eval_expr_ctx(expr, schema, row, rowid, group_rows)?;
            let lo = eval_expr_ctx(low, schema, row, rowid, group_rows)?;
            let hi = eval_expr_ctx(high, schema, row, rowid, group_rows)?;
            let ge_lo: Option<bool> = if v.is_null() || lo.is_null() {
                None
            } else {
                Some(!v.sql_cmp(&lo).is_lt())
            };
            let le_hi: Option<bool> = if v.is_null() || hi.is_null() {
                None
            } else {
                Some(!v.sql_cmp(&hi).is_gt())
            };
            let inside: Option<bool> = match (ge_lo, le_hi) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            };
            let res = if *negated {
                inside.map(|b| !b)
            } else {
                inside
            };
            match res {
                None => Ok(Value::Null),
                Some(b) => Ok(Value::Integer(if b { 1 } else { 0 })),
            }
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let target = eval_expr_ctx(expr, schema, row, rowid, group_rows)?;
            if list.is_empty() {
                return Ok(Value::Integer(if *negated { 1 } else { 0 }));
            }
            if target.is_null() {
                return Ok(Value::Null);
            }
            let mut found = false;
            let mut saw_null = false;
            for item in list {
                if let Expr::Literal(v) = item {
                    if v.is_null() {
                        saw_null = true;
                    } else if target.sql_cmp(v) == Ordering::Equal {
                        found = true;
                        break;
                    }
                } else {
                    let v = eval_expr_ctx(item, schema, row, rowid, group_rows)?;
                    if v.is_null() {
                        saw_null = true;
                    } else if target.sql_cmp(&v) == Ordering::Equal {
                        found = true;
                        break;
                    }
                }
            }
            if found {
                Ok(Value::Integer(if *negated { 0 } else { 1 }))
            } else if saw_null {
                Ok(Value::Null)
            } else {
                Ok(Value::Integer(if *negated { 1 } else { 0 }))
            }
        }
        Expr::Case { whens, else_expr } => {
            for (cond, val) in whens {
                if value_to_bool(eval_expr_ctx(cond, schema, row, rowid, group_rows)?)?
                    == Some(true)
                {
                    return eval_expr_ctx(val, schema, row, rowid, group_rows);
                }
            }
            if let Some(e) = else_expr {
                eval_expr_ctx(e, schema, row, rowid, group_rows)
            } else {
                Ok(Value::Null)
            }
        }
        Expr::Cast { expr, target_type } => {
            let v = eval_expr_ctx(expr, schema, row, rowid, group_rows)?;
            Ok(cast_value(v, *target_type))
        }
        Expr::Binary { left, op, right } => match op {
            BinOp::And => {
                let l = value_to_bool(eval_expr_ctx(left, schema, row, rowid, group_rows)?)?;
                if l == Some(false) {
                    return Ok(Value::Integer(0));
                }
                let r = value_to_bool(eval_expr_ctx(right, schema, row, rowid, group_rows)?)?;
                match (l, r) {
                    (Some(true), Some(true)) => Ok(Value::Integer(1)),
                    (_, Some(false)) => Ok(Value::Integer(0)),
                    _ => Ok(Value::Null),
                }
            }
            BinOp::Or => {
                let l = value_to_bool(eval_expr_ctx(left, schema, row, rowid, group_rows)?)?;
                if l == Some(true) {
                    return Ok(Value::Integer(1));
                }
                let r = value_to_bool(eval_expr_ctx(right, schema, row, rowid, group_rows)?)?;
                match (l, r) {
                    (_, Some(true)) => Ok(Value::Integer(1)),
                    (Some(false), Some(false)) => Ok(Value::Integer(0)),
                    _ => Ok(Value::Null),
                }
            }
            BinOp::Like => {
                let lv = eval_expr_ctx(left, schema, row, rowid, group_rows)?;
                let rv = eval_expr_ctx(right, schema, row, rowid, group_rows)?;
                match (lv, rv) {
                    (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                    (Value::Text(s), Value::Text(pat)) => {
                        Ok(Value::Integer(if sql_like(&s, &pat) { 1 } else { 0 }))
                    }
                    _ => Ok(Value::Integer(0)),
                }
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
                let lv = eval_expr_ctx(left, schema, row, rowid, group_rows)?;
                let rv = eval_expr_ctx(right, schema, row, rowid, group_rows)?;
                eval_arith(lv, rv, *op)
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let lv = eval_expr_ctx(left, schema, row, rowid, group_rows)?;
                let rv = eval_expr_ctx(right, schema, row, rowid, group_rows)?;
                if lv.is_null() || rv.is_null() {
                    return Ok(Value::Null);
                }
                let b = cmp_matches(*op, &lv, &rv);
                Ok(Value::Integer(if b { 1 } else { 0 }))
            }
        },
    }
}

/// Applies a comparison operator to two non-NULL values.
pub(crate) fn cmp_matches(op: BinOp, l: &Value, r: &Value) -> bool {
    let ord = l.sql_cmp(r);
    match op {
        BinOp::Eq => ord == Ordering::Equal,
        BinOp::Ne => ord != Ordering::Equal,
        BinOp::Lt => ord == Ordering::Less,
        BinOp::Le => ord != Ordering::Greater,
        BinOp::Gt => ord == Ordering::Greater,
        BinOp::Ge => ord != Ordering::Less,
        _ => unreachable!(),
    }
}

/// Splits `column < constant` (also `<=`, `>`, `>=`, and the constant on the left) into the column
/// index, the operator as seen from the column, and the constant evaluated once.
/// Returns `None` for any other predicate, a NULL constant, or one that fails to evaluate.
pub(crate) fn column_cutoff(
    expr: &Expr,
    schema: &TableSchema,
    now: Option<std::time::SystemTime>,
) -> Option<(usize, BinOp, Value)> {
    let Expr::Binary { left, op, right } = expr else {
        return None;
    };
    let flipped = match op {
        BinOp::Lt => BinOp::Gt,
        BinOp::Le => BinOp::Ge,
        BinOp::Gt => BinOp::Lt,
        BinOp::Ge => BinOp::Le,
        _ => return None,
    };
    let (table, name, op, constant) = match (left.as_ref(), right.as_ref()) {
        (Expr::Column { table, name }, c) => (table, name, *op, c),
        (c, Expr::Column { table, name }) => (table, name, flipped, c),
        _ => return None,
    };
    if !alias_matches(table, &schema.name) {
        return None;
    }
    let col = schema.col_index(name)?;
    // Without a row, any column reference in the constant is an error.
    let es = EvalSchema::from_single(&schema.name, schema).with_now(now);
    let cutoff = eval_expr_ctx(constant, &es, None, None, None).ok()?;
    (!cutoff.is_null()).then_some((col, op, cutoff))
}

/// The value of an exact integer sum, or an error if it does not fit.
fn integer_sum(sum: i128) -> Result<Value> {
    i64::try_from(sum).map(Value::Integer).map_err(|_| integer_overflow())
}

fn eval_aggregate(agg: &AggFunc, schema: &EvalSchema, rows: &[Vec<Value>]) -> Result<Value> {
    match agg {
        AggFunc::CountStar => Ok(Value::Integer(rows.len() as i64)),
        AggFunc::Count(expr, distinct) => {
            if !distinct {
                let mut n = 0i64;
                for r in rows {
                    if !eval_expr_ctx(expr, schema, Some(r), None, None)?.is_null() {
                        n += 1;
                    }
                }
                Ok(Value::Integer(n))
            } else {
                let mut buckets: HashMap<u64, Vec<Value>> = HashMap::new();
                let mut count = 0i64;
                for r in rows {
                    let v = eval_expr_ctx(expr, schema, Some(r), None, None)?;
                    if let Some(h) = hash_value(&v) {
                        let bucket = buckets.entry(h).or_default();
                        if !bucket.iter().any(|s| s.sql_cmp(&v) == Ordering::Equal) {
                            bucket.push(v);
                            count += 1;
                        }
                    }
                }
                Ok(Value::Integer(count))
            }
        }
        AggFunc::Sum(expr) => {
            let mut has_val = false;
            let mut is_real = false;
            let mut sum_i = 0i128;
            let mut sum_f = 0.0f64;
            for r in rows {
                match eval_expr_ctx(expr, schema, Some(r), None, None)? {
                    Value::Null => {}
                    Value::Integer(i) => {
                        has_val = true;
                        sum_i += i as i128;
                        sum_f += i as f64;
                    }
                    Value::Real(f) => {
                        has_val = true;
                        is_real = true;
                        sum_f += f;
                    }
                    other => {
                        return Err(Error::Sql(format!(
                            "Cannot SUM non-numeric value {:?}",
                            other
                        )))
                    }
                }
            }
            if !has_val {
                Ok(Value::Null)
            } else if is_real {
                Ok(Value::Real(sum_f))
            } else {
                integer_sum(sum_i)
            }
        }
        AggFunc::Avg(expr) => {
            let mut cnt = 0u64;
            let mut sum = 0.0f64;
            for r in rows {
                match eval_expr_ctx(expr, schema, Some(r), None, None)? {
                    Value::Null => {}
                    Value::Integer(i) => {
                        cnt += 1;
                        sum += i as f64;
                    }
                    Value::Real(f) => {
                        cnt += 1;
                        sum += f;
                    }
                    other => {
                        return Err(Error::Sql(format!(
                            "Cannot AVG non-numeric value {:?}",
                            other
                        )))
                    }
                }
            }
            if cnt == 0 {
                Ok(Value::Null)
            } else {
                Ok(Value::Real(sum / (cnt as f64)))
            }
        }
        AggFunc::Min(expr) => {
            let mut best: Option<Value> = None;
            for r in rows {
                let v = eval_expr_ctx(expr, schema, Some(r), None, None)?;
                if v.is_null() {
                    continue;
                }
                match &best {
                    None => best = Some(v),
                    Some(cur) if v.sql_cmp(cur).is_lt() => best = Some(v),
                    _ => {}
                }
            }
            Ok(best.unwrap_or(Value::Null))
        }
        AggFunc::Max(expr) => {
            let mut best: Option<Value> = None;
            for r in rows {
                let v = eval_expr_ctx(expr, schema, Some(r), None, None)?;
                if v.is_null() {
                    continue;
                }
                match &best {
                    None => best = Some(v),
                    Some(cur) if v.sql_cmp(cur).is_gt() => best = Some(v),
                    _ => {}
                }
            }
            Ok(best.unwrap_or(Value::Null))
        }
        AggFunc::First(value, ts) | AggFunc::Last(value, ts) => {
            let want_last = matches!(agg, AggFunc::Last(..));
            // Ties keep scan order. FIRST takes the earliest row with the minimum ts and LAST
            // takes the latest row with the maximum ts, so duplicate tick timestamps resolve
            // to insertion order.
            let mut best: Option<(Value, &Vec<Value>)> = None;
            for r in rows {
                let t = eval_expr_ctx(ts, schema, Some(r), None, None)?;
                if t.is_null() {
                    continue;
                }
                let replace = match &best {
                    None => true,
                    Some((cur, _)) => {
                        let ord = t.sql_cmp(cur);
                        if want_last {
                            ord.is_ge()
                        } else {
                            ord.is_lt()
                        }
                    }
                };
                if replace {
                    best = Some((t, r));
                }
            }
            match best {
                Some((_, r)) => eval_expr_ctx(value, schema, Some(r), None, None),
                None => Ok(Value::Null),
            }
        }
    }
}

/// Parses a fixed-length duration such as `'5m'`, `'15 minutes'`, `'1h'` or `'500ms'` into
/// nanoseconds. Months and years are rejected because their length varies.
fn parse_duration_nanos(text: &str) -> Result<i128> {
    let t = text.trim();
    let split = t
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: i128 = num
        .parse()
        .map_err(|_| Error::Sql(format!("Invalid duration '{}': expected e.g. '5m' or '1 hour'", text)))?;
    let unit = unit.trim().to_ascii_lowercase();
    let mult: i128 = match unit.as_str() {
        "ns" | "nanosecond" | "nanoseconds" => 1,
        "us" | "microsecond" | "microseconds" => 1_000,
        "ms" | "millisecond" | "milliseconds" => 1_000_000,
        "s" | "sec" | "secs" | "second" | "seconds" => 1_000_000_000,
        "m" | "min" | "mins" | "minute" | "minutes" => 60 * 1_000_000_000,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600 * 1_000_000_000,
        "d" | "day" | "days" => 86_400 * 1_000_000_000,
        "w" | "week" | "weeks" => 7 * 86_400 * 1_000_000_000,
        _ => {
            return Err(Error::Sql(format!(
                "Invalid duration unit in '{}': use ns, us, ms, s, m, h, d or w",
                text
            )))
        }
    };
    n.checked_mul(mult)
        .ok_or_else(|| Error::Sql(format!("Duration '{}' is out of range", text)))
}

/// Nanoseconds per timestamp unit for `TIME_BUCKET` and `NOW` (`'s'`, `'ms'`, `'us'`, `'ns'`).
fn timestamp_unit_nanos(v: &Value) -> Result<i128> {
    match v {
        Value::Text(u) => match u.trim().to_ascii_lowercase().as_str() {
            "s" => Ok(1_000_000_000),
            "ms" => Ok(1_000_000),
            "us" => Ok(1_000),
            "ns" => Ok(1),
            _ => Err(Error::Sql(format!(
                "Invalid timestamp unit '{}': use 's', 'ms', 'us' or 'ns'",
                u
            ))),
        },
        other => Err(Error::Sql(format!(
            "Timestamp unit must be a string ('s', 'ms', 'us' or 'ns'), got {:?}",
            other
        ))),
    }
}

fn eval_scalar_func(
    func: ScalarFunc,
    args: &[Value],
    now: Option<std::time::SystemTime>,
) -> Result<Value> {
    match func {
        ScalarFunc::TimeBucket => {
            let unit_nanos = match args.get(2) {
                Some(u) => timestamp_unit_nanos(u)?,
                None => 1_000_000_000,
            };
            let width: i64 = match &args[0] {
                Value::Null => return Ok(Value::Null),
                Value::Integer(w) => *w,
                Value::Text(d) => {
                    let nanos = parse_duration_nanos(d)?;
                    if nanos % unit_nanos != 0 {
                        return Err(Error::Sql(format!(
                            "TIME_BUCKET width '{}' is not a whole number of timestamp units",
                            d
                        )));
                    }
                    i64::try_from(nanos / unit_nanos).map_err(|_| {
                        Error::Sql(format!("TIME_BUCKET width '{}' is out of range", d))
                    })?
                }
                other => {
                    return Err(Error::Sql(format!(
                        "TIME_BUCKET width must be an INTEGER or a duration string, got {:?}",
                        other
                    )))
                }
            };
            if width <= 0 {
                return Err(Error::Sql(format!(
                    "TIME_BUCKET width must be positive, got {}",
                    width
                )));
            }
            match &args[1] {
                Value::Null => Ok(Value::Null),
                // rem_euclid floors toward negative infinity, so pre-1970 timestamps land in
                // the bucket that starts before them.
                Value::Integer(ts) => ts
                    .checked_sub(ts.rem_euclid(width))
                    .map(Value::Integer)
                    .ok_or_else(|| {
                        Error::Sql(format!("TIME_BUCKET result for {} is out of range", ts))
                    }),
                other => Err(Error::Sql(format!(
                    "TIME_BUCKET expects an INTEGER Unix timestamp, got {:?}",
                    other
                ))),
            }
        }
        ScalarFunc::Now => {
            let unit_nanos = match args.first() {
                Some(u) => timestamp_unit_nanos(u)?,
                None => 1_000_000_000,
            };
            let ts = now.unwrap_or_else(std::time::SystemTime::now);
            let since = ts
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| Error::Sql("System clock is before 1970-01-01".into()))?;
            let v = i64::try_from(since.as_nanos() as i128 / unit_nanos)
                .map_err(|_| Error::Sql("NOW() is out of range".into()))?;
            Ok(Value::Integer(v))
        }
    }
}

fn expr_contains_aggregate(expr: &Expr) -> bool {
    match expr {
        Expr::Aggregate(_) => true,
        Expr::Literal(_) | Expr::Column { .. } | Expr::Window { .. } => false,
        Expr::UnaryNot(e)
        | Expr::UnaryNeg(e)
        | Expr::IsNull { expr: e, .. }
        | Expr::Cast { expr: e, .. } => expr_contains_aggregate(e),
        Expr::Binary { left, right, .. } => {
            expr_contains_aggregate(left) || expr_contains_aggregate(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_contains_aggregate(expr)
                || expr_contains_aggregate(low)
                || expr_contains_aggregate(high)
        }
        Expr::InList { expr, list, .. } => {
            expr_contains_aggregate(expr) || list.iter().any(expr_contains_aggregate)
        }
        Expr::InSubquery { expr, .. } => expr_contains_aggregate(expr),
        Expr::Function { args, .. } => args.iter().any(expr_contains_aggregate),
        Expr::Case { whens, else_expr } => {
            whens
                .iter()
                .any(|(c, v)| expr_contains_aggregate(c) || expr_contains_aggregate(v))
                || else_expr
                    .as_deref()
                    .map(expr_contains_aggregate)
                    .unwrap_or(false)
        }
    }
}

pub(crate) fn default_expr_label(expr: &Expr) -> String {
    match expr {
        Expr::Column { name, .. } => name.clone(),
        Expr::Aggregate(AggFunc::CountStar) => "COUNT(*)".into(),
        Expr::Aggregate(AggFunc::Count(e, d)) => {
            if *d {
                format!("COUNT(DISTINCT {})", default_expr_label(e))
            } else {
                format!("COUNT({})", default_expr_label(e))
            }
        }
        Expr::Aggregate(AggFunc::Sum(e)) => format!("SUM({})", default_expr_label(e)),
        Expr::Aggregate(AggFunc::Avg(e)) => format!("AVG({})", default_expr_label(e)),
        Expr::Aggregate(AggFunc::Min(e)) => format!("MIN({})", default_expr_label(e)),
        Expr::Aggregate(AggFunc::Max(e)) => format!("MAX({})", default_expr_label(e)),
        Expr::Aggregate(AggFunc::First(v, t)) => {
            format!("FIRST({}, {})", default_expr_label(v), default_expr_label(t))
        }
        Expr::Aggregate(AggFunc::Last(v, t)) => {
            format!("LAST({}, {})", default_expr_label(v), default_expr_label(t))
        }
        Expr::Function { func, args } => format!(
            "{}({})",
            func.name(),
            args.iter()
                .map(|a| match a {
                    Expr::Literal(_) => format_expr(a).unwrap_or_else(|_| default_expr_label(a)),
                    _ => default_expr_label(a),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expr::Window { func, .. } => match func {
            WindowFunc::RowNumber => "ROW_NUMBER()".into(),
            WindowFunc::Rank => "RANK()".into(),
            WindowFunc::CountStar => "COUNT(*) OVER".into(),
            WindowFunc::Sum(e) => format!("SUM({}) OVER", default_expr_label(e)),
            WindowFunc::Avg(e) => format!("AVG({}) OVER", default_expr_label(e)),
        },
        Expr::Cast { expr, target_type } => {
            format!("CAST({} AS {})", default_expr_label(expr), target_type.as_str())
        }
        _ => "expr".into(),
    }
}

fn eval_arith(lv: Value, rv: Value, op: BinOp) -> Result<Value> {
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    match (lv, rv) {
        (Value::Integer(a), Value::Integer(b)) => match op {
            BinOp::Add => a.checked_add(b).map(Value::Integer).ok_or_else(integer_overflow),
            BinOp::Sub => a.checked_sub(b).map(Value::Integer).ok_or_else(integer_overflow),
            BinOp::Mul => a.checked_mul(b).map(Value::Integer).ok_or_else(integer_overflow),
            BinOp::Div => {
                if b == 0 {
                    Ok(Value::Null)
                } else if a == i64::MIN && b == -1 {
                    Err(Error::Sql("Integer overflow in division".into()))
                } else {
                    Ok(Value::Integer(a / b))
                }
            }
            _ => unreachable!(),
        },
        (a, b) => {
            let fa = match a {
                Value::Integer(i) => i as f64,
                Value::Real(f) => f,
                other => return Err(Error::Sql(format!("Non-numeric operand: {:?}", other))),
            };
            let fb = match b {
                Value::Integer(i) => i as f64,
                Value::Real(f) => f,
                other => return Err(Error::Sql(format!("Non-numeric operand: {:?}", other))),
            };
            match op {
                BinOp::Add => Ok(Value::Real(fa + fb)),
                BinOp::Sub => Ok(Value::Real(fa - fb)),
                BinOp::Mul => Ok(Value::Real(fa * fb)),
                BinOp::Div => {
                    if fb == 0.0 {
                        Ok(Value::Null)
                    } else {
                        Ok(Value::Real(fa / fb))
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}

#[inline]
fn is_sql_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn cast_bytes_to_i64(bytes: &[u8]) -> i64 {
    let mut i = 0;
    while i < bytes.len() && is_sql_space(bytes[i]) {
        i += 1;
    }
    if i >= bytes.len() {
        return 0;
    }
    let mut neg = false;
    if bytes[i] == b'-' {
        neg = true;
        i += 1;
    } else if bytes[i] == b'+' {
        i += 1;
    }
    let digit_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == digit_start {
        return 0;
    }
    let limit: u64 = if neg {
        (i64::MAX as u64) + 1
    } else {
        i64::MAX as u64
    };
    let mut acc: u64 = 0;
    for &b in &bytes[digit_start..i] {
        let d = (b - b'0') as u64;
        if acc > limit / 10 || (acc == limit / 10 && d > limit % 10) {
            return if neg { i64::MIN } else { i64::MAX };
        }
        acc = acc * 10 + d;
    }
    if neg {
        if acc == (i64::MAX as u64) + 1 {
            i64::MIN
        } else {
            -(acc as i64)
        }
    } else {
        acc as i64
    }
}

fn cast_bytes_to_f64(bytes: &[u8]) -> f64 {
    let mut i = 0;
    while i < bytes.len() && is_sql_space(bytes[i]) {
        i += 1;
    }
    if i >= bytes.len() {
        return 0.0;
    }
    let start = i;
    if bytes[i] == b'+' || bytes[i] == b'-' {
        i += 1;
    }
    let mut has_digits = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        has_digits = true;
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            has_digits = true;
            i += 1;
        }
    }
    if !has_digits {
        return 0.0;
    }
    let mut end = i;
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let mut j = i + 1;
        if j < bytes.len() && (bytes[j] == b'+' || bytes[j] == b'-') {
            j += 1;
        }
        let exp_start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            end = j;
        }
    }
    let s = std::str::from_utf8(&bytes[start..end]).unwrap_or("");
    s.parse::<f64>().unwrap_or(0.0)
}

fn format_real_for_cast(r: f64) -> String {
    if r.is_nan() {
        return "NaN".to_string();
    }
    if r.is_infinite() {
        return if r.is_sign_positive() {
            "Inf".to_string()
        } else {
            "-Inf".to_string()
        };
    }
    let r = if r == 0.0 { 0.0 } else { r };
    let s = r.to_string();
    if !s.contains('.') && !s.contains('e') && !s.contains('E') {
        format!("{}.0", s)
    } else {
        s
    }
}

fn cast_value(v: Value, target_type: ColumnType) -> Value {
    if v.is_null() {
        return Value::Null;
    }
    match target_type {
        ColumnType::Integer => match v {
            Value::Null => Value::Null,
            Value::Integer(n) => Value::Integer(n),
            Value::Real(r) => {
                let i = if r.is_nan() {
                    0
                } else if r >= (i64::MAX as f64) {
                    i64::MAX
                } else if r <= (i64::MIN as f64) {
                    i64::MIN
                } else {
                    r.trunc() as i64
                };
                Value::Integer(i)
            }
            Value::Text(s) => Value::Integer(cast_bytes_to_i64(s.as_bytes())),
            Value::Blob(b) => Value::Integer(cast_bytes_to_i64(&b)),
        },
        ColumnType::Real => match v {
            Value::Null => Value::Null,
            Value::Real(r) => Value::Real(r),
            Value::Integer(n) => Value::Real(n as f64),
            Value::Text(s) => Value::Real(cast_bytes_to_f64(s.as_bytes())),
            Value::Blob(b) => Value::Real(cast_bytes_to_f64(&b)),
        },
        ColumnType::Text => match v {
            Value::Null => Value::Null,
            Value::Text(s) => Value::Text(s),
            Value::Integer(n) => Value::Text(n.to_string()),
            Value::Real(r) => Value::Text(format_real_for_cast(r)),
            Value::Blob(b) => match String::from_utf8(b) {
                Ok(s) => Value::Text(s),
                Err(e) => Value::Text(String::from_utf8_lossy(e.as_bytes()).into_owned()),
            },
        },
        ColumnType::Blob => match v {
            Value::Null => Value::Null,
            Value::Blob(b) => Value::Blob(b),
            Value::Text(s) => Value::Blob(s.into_bytes()),
            Value::Integer(n) => Value::Blob(n.to_string().into_bytes()),
            Value::Real(r) => Value::Blob(format_real_for_cast(r).into_bytes()),
        },
    }
}

/// Position after the first match of `part` in `text`, ignoring the case of ASCII letters.
fn find_ascii_case(text: &[u8], part: &[u8]) -> Option<usize> {
    let (Some(&first), Some(&last)) = (part.first(), part.last()) else {
        return Some(0);
    };
    let find = |from: usize, to: usize| {
        text[from..to]
            .windows(part.len())
            .position(|w| (w[0] ^ first) & !0x20 == 0 && w.eq_ignore_ascii_case(part))
            .map(|i| from + i + part.len())
    };
    // Looks for the first and the last byte at 16 places per round. A loop over one place took up
    // to 26% longer if it crossed a cache line (#269).
    let ends = text.get(part.len() - 1..)?;
    let mut from = 0;
    for (starts, ends) in text.chunks_exact(16).zip(ends.chunks_exact(16)) {
        let near = |any, (&a, &b): (&u8, &u8)| any | (((a ^ first) | (b ^ last)) & !0x20 == 0);
        if starts.iter().zip(ends).fold(false, near) {
            let found = find(from, from + 15 + part.len());
            if found.is_some() {
                return found;
            }
        }
        from += 16;
    }
    find(from, text.len())
}

pub(crate) fn sql_like(text: &str, pattern: &str) -> bool {
    if let (Some((prefix, rest)), false) = (pattern.split_once('%'), pattern.contains('_')) {
        // Only '%': the parts between them must follow each other. Taking the first match of each
        // part leaves the most text for the next one.
        let (middle, suffix) = rest.rsplit_once('%').unwrap_or(("", rest));
        let (text, prefix, suffix) = (text.as_bytes(), prefix.as_bytes(), suffix.as_bytes());
        if text.len() < prefix.len() + suffix.len() {
            return false;
        }
        let (head, tail) = text.split_at(prefix.len());
        let (mut body, end) = tail.split_at(tail.len() - suffix.len());
        return head.eq_ignore_ascii_case(prefix)
            && end.eq_ignore_ascii_case(suffix)
            && middle.split('%').all(|part| match find_ascii_case(body, part.as_bytes()) {
                Some(after) => {
                    body = &body[after..];
                    true
                }
                None => false,
            });
    }
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        // The wildcard comes first, because the text may hold a literal '%' too.
        if pi < p.len() && p[pi] == '%' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if pi < p.len() && (p[pi] == '_' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone)]
struct GroupKey(Vec<Value>);

impl PartialEq for GroupKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && self
                .0
                .iter()
                .zip(&other.0)
                .all(|(a, b)| a.sql_cmp(b) == Ordering::Equal)
    }
}
impl Eq for GroupKey {}
impl std::hash::Hash for GroupKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        for v in &self.0 {
            match hash_value(v) {
                Some(h) => {
                    1u8.hash(state);
                    h.hash(state);
                }
                None => 0u8.hash(state),
            }
        }
    }
}

// ============================================================================
// Vectorized Filter & GROUP BY Planner (fast path!)
// ============================================================================

#[inline]
pub(crate) fn alias_matches(table: &Option<String>, base_alias: &str) -> bool {
    match table {
        None => true,
        Some(t) => t.eq_ignore_ascii_case(base_alias),
    }
}

fn compile_vec_cmp(
    col_type: ColumnType,
    ci: usize,
    cmp: BinOp,
    lit: &Value,
) -> Option<VecFilter> {
    match (col_type, cmp, lit) {
        (ColumnType::Text, BinOp::Eq, Value::Text(s)) => Some(VecFilter::EqStr(ci, s.clone())),
        (ColumnType::Text, BinOp::Ge, Value::Text(s)) => Some(VecFilter::GeStr(ci, s.clone())),
        (ColumnType::Text, BinOp::Le, Value::Text(s)) => Some(VecFilter::LeStr(ci, s.clone())),
        (ColumnType::Integer, BinOp::Eq, Value::Integer(v)) => Some(VecFilter::EqInt(ci, *v)),
        (ColumnType::Integer, BinOp::Gt, Value::Integer(v)) => Some(VecFilter::GtInt(ci, *v)),
        (ColumnType::Integer, BinOp::Ge, Value::Integer(v)) => Some(VecFilter::GeInt(ci, *v)),
        (ColumnType::Integer, BinOp::Lt, Value::Integer(v)) => Some(VecFilter::LtInt(ci, *v)),
        (ColumnType::Integer, BinOp::Le, Value::Integer(v)) => Some(VecFilter::LeInt(ci, *v)),
        (ColumnType::Real, BinOp::Gt, Value::Real(v)) if !v.is_nan() => {
            Some(VecFilter::GtReal(ci, *v))
        }
        (ColumnType::Real, BinOp::Gt, Value::Integer(v))
            if Value::Integer(*v).sql_cmp(&Value::Real(*v as f64)).is_eq() =>
        {
            Some(VecFilter::GtReal(ci, *v as f64))
        }
        (ColumnType::Real, BinOp::Ge, Value::Real(v)) if !v.is_nan() => {
            Some(VecFilter::GeReal(ci, *v))
        }
        (ColumnType::Real, BinOp::Ge, Value::Integer(v))
            if Value::Integer(*v).sql_cmp(&Value::Real(*v as f64)).is_eq() =>
        {
            Some(VecFilter::GeReal(ci, *v as f64))
        }
        (ColumnType::Real, BinOp::Lt, Value::Real(v)) if !v.is_nan() => {
            Some(VecFilter::LtReal(ci, *v))
        }
        (ColumnType::Real, BinOp::Lt, Value::Integer(v))
            if Value::Integer(*v).sql_cmp(&Value::Real(*v as f64)).is_eq() =>
        {
            Some(VecFilter::LtReal(ci, *v as f64))
        }
        (ColumnType::Real, BinOp::Le, Value::Real(v)) if !v.is_nan() => {
            Some(VecFilter::LeReal(ci, *v))
        }
        (ColumnType::Real, BinOp::Le, Value::Integer(v))
            if Value::Integer(*v).sql_cmp(&Value::Real(*v as f64)).is_eq() =>
        {
            Some(VecFilter::LeReal(ci, *v as f64))
        }
        _ => None,
    }
}

fn compile_vec_filter(expr: &Expr, schema: &TableSchema, base_alias: &str) -> Option<VecFilter> {
    match expr {
        Expr::Binary {
            left,
            op: BinOp::And,
            right,
        } => Some(VecFilter::And(
            Box::new(compile_vec_filter(left, schema, base_alias)?),
            Box::new(compile_vec_filter(right, schema, base_alias)?),
        )),
        Expr::Binary { left, op, right } => {
            let (col_name, lit, cmp) = match (left.as_ref(), right.as_ref()) {
                (Expr::Column { table, name }, Expr::Literal(v))
                    if alias_matches(table, base_alias) =>
                {
                    (name, v, *op)
                }
                (Expr::Literal(v), Expr::Column { table, name })
                    if alias_matches(table, base_alias) =>
                {
                    let fl = match op {
                        BinOp::Eq => BinOp::Eq,
                        BinOp::Lt => BinOp::Gt,
                        BinOp::Le => BinOp::Ge,
                        BinOp::Gt => BinOp::Lt,
                        BinOp::Ge => BinOp::Le,
                        _ => return None,
                    };
                    (name, v, fl)
                }
                _ => return None,
            };
            let ci = schema.col_index(col_name)?;
            compile_vec_cmp(schema.columns[ci].col_type, ci, cmp, lit)
        }
        Expr::Between {
            expr,
            low,
            high,
            negated: false,
        } => {
            let (Expr::Column { table, name }, Expr::Literal(lv), Expr::Literal(hv)) =
                (expr.as_ref(), low.as_ref(), high.as_ref())
            else {
                return None;
            };
            if !alias_matches(table, base_alias) || lv.is_null() || hv.is_null() {
                return None;
            }
            let ci = schema.col_index(name)?;
            let col_type = schema.columns[ci].col_type;
            let lo = compile_vec_cmp(col_type, ci, BinOp::Ge, lv)?;
            let hi = compile_vec_cmp(col_type, ci, BinOp::Le, hv)?;
            Some(VecFilter::And(Box::new(lo), Box::new(hi)))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
enum VecSelectItem {
    GroupCol(usize),
    Agg(usize),
}

/// Compiles a GROUP BY or SELECT expression into a `VecGroupKey` for the vectorized engine.
/// Returns `None` for unsupported, non-literal, NULL-width, or invalid expressions so the
/// query falls back to the scalar hash aggregate path with identical error and NULL behavior.
fn compile_vec_group_key(
    expr: &Expr,
    schema: &TableSchema,
    base_alias: &str,
) -> Option<VecGroupKey> {
    match expr {
        Expr::Column { table, name } => {
            if !alias_matches(table, base_alias) {
                return None;
            }
            let ci = schema.col_index(name)?;
            Some(VecGroupKey::Column(ci))
        }
        Expr::Function {
            func: ScalarFunc::TimeBucket,
            args,
        } => {
            if args.len() < 2 || args.len() > 3 {
                return None;
            }
            let (table, name) = match &args[1] {
                Expr::Column { table, name } => (table, name),
                _ => return None,
            };
            if !alias_matches(table, base_alias) {
                return None;
            }
            let ci = schema.col_index(name)?;
            if schema.columns[ci].col_type != ColumnType::Integer {
                return None;
            }
            let unit_nanos = match args.get(2) {
                Some(Expr::Literal(u)) => timestamp_unit_nanos(u).ok()?,
                Some(_) => return None,
                None => 1_000_000_000,
            };
            let width: i64 = match &args[0] {
                Expr::Literal(Value::Integer(w)) => *w,
                Expr::Literal(Value::Text(d)) => {
                    let nanos = parse_duration_nanos(d).ok()?;
                    if nanos % unit_nanos != 0 {
                        return None;
                    }
                    i64::try_from(nanos / unit_nanos).ok()?
                }
                _ => return None,
            };
            if width <= 0 {
                return None;
            }
            Some(VecGroupKey::TimeBucket { col: ci, width })
        }
        Expr::Binary { left, op, right } => {
            let vec_op = match op {
                BinOp::Add => VecIntOp::Add,
                BinOp::Sub => VecIntOp::Sub,
                BinOp::Mul => VecIntOp::Mul,
                BinOp::Div => VecIntOp::Div,
                _ => return None,
            };
            let (ci, rhs) = match (left.as_ref(), right.as_ref()) {
                (Expr::Column { table, name }, Expr::Literal(Value::Integer(rhs)))
                    if alias_matches(table, base_alias) =>
                {
                    let ci = schema.col_index(name)?;
                    (ci, *rhs)
                }
                (Expr::Literal(Value::Integer(lhs)), Expr::Column { table, name })
                    if matches!(vec_op, VecIntOp::Add | VecIntOp::Mul)
                        && alias_matches(table, base_alias) =>
                {
                    let ci = schema.col_index(name)?;
                    (ci, *lhs)
                }
                _ => return None,
            };
            if schema.columns[ci].col_type != ColumnType::Integer {
                return None;
            }
            if matches!(vec_op, VecIntOp::Div) && rhs == 0 {
                return None;
            }
            Some(VecGroupKey::IntArith {
                col: ci,
                op: vec_op,
                rhs,
            })
        }
        _ => None,
    }
}

/// The number in a term of ORDER BY or GROUP BY that is only an integer literal.
fn column_number(term: &Expr) -> Option<i64> {
    match term {
        Expr::Literal(Value::Integer(n)) => Some(*n),
        Expr::UnaryNeg(e) => column_number(e).map(i64::wrapping_neg),
        _ => None,
    }
}

/// Position of the result column that a bare name in ORDER BY means. As in SQLite, that is the first
/// one with the name as its alias or from a `*`. Without one it is the only column of the tables in
/// the result with that name, or `None` if the name needs a lookup in the tables.
pub(crate) fn named_column<'c>(term: &Expr, columns: impl Iterator<Item = ColumnName<'c>>) -> Option<usize> {
    let Expr::Column { table: None, name } = term else { return None };
    let (mut only, mut matches) = (None, 0);
    for (at, column) in columns.enumerate() {
        match column {
            Some((label, first)) if label.eq_ignore_ascii_case(name) => {
                if first {
                    return Some(at);
                }
                only = Some(at);
                matches += 1;
            }
            _ => {}
        }
    }
    only.filter(|_| matches == 1)
}

/// Name of a result column, and whether it is an alias or comes from a `*`. `None` for an expression
/// without an alias, whose label is no name.
pub(crate) type ColumnName<'c> = Option<(&'c str, bool)>;

pub(crate) fn item_name<'c>(expr: &'c Expr, alias: &'c Option<String>) -> ColumnName<'c> {
    match (alias, expr) {
        (Some(alias), _) => Some((alias, true)),
        (None, Expr::Column { name, .. }) => Some((name, false)),
        _ => None,
    }
}

/// `item_name` of each item in a SELECT list without `*`.
pub(crate) fn item_names(items: &[SelectItem]) -> impl Iterator<Item = ColumnName<'_>> {
    items.iter().map(|item| match item {
        SelectItem::Expr { expr, alias } => item_name(expr, alias),
        SelectItem::Wildcard(_) => None,
    })
}

/// Position of the result column that an ORDER BY term names by its number.
pub(crate) fn numbered_column(term: &Expr) -> Option<usize> {
    usize::try_from(column_number(term)?).ok()?.checked_sub(1)
}

/// Fails if a term has the number of a column that the result does not have.
pub(crate) fn check_column_numbers<'e>(
    clause: &str,
    terms: impl Iterator<Item = &'e Expr>,
    columns: usize,
) -> Result<()> {
    for (at, term) in terms.enumerate() {
        if column_number(term).is_some() && !numbered_column(term).is_some_and(|c| c < columns) {
            return Err(Error::Sql(format!(
                "{clause} term {} is out of range: {} is not between 1 and {columns}",
                at + 1,
                column_number(term).unwrap_or(0),
            )));
        }
    }
    Ok(())
}

/// Puts the expressions of the result columns in the place of their numbers in GROUP BY, and checks
/// the numbers in ORDER BY. Must run once, because a column can be an integer literal itself.
fn resolve_column_numbers(sel: &mut SelectStmt, columns: &[Expr]) -> Result<()> {
    check_column_numbers("GROUP BY", sel.group_by.iter(), columns.len())?;
    check_column_numbers("ORDER BY", sel.order_by.iter().map(|(e, _)| e), columns.len())?;
    for term in &mut sel.group_by {
        if let Some(column) = numbered_column(term) {
            *term = columns[column].clone();
        }
    }
    Ok(())
}

fn find_explicit_select_alias(items: &[SelectItem], name: &str) -> Result<Option<usize>> {
    let mut found: Option<usize> = None;
    for (pos, item) in items.iter().enumerate() {
        if let SelectItem::Expr {
            alias: Some(a), ..
        } = item
        {
            if a.eq_ignore_ascii_case(name) {
                if found.is_some() {
                    return Err(Error::Sql(format!("Ambiguous column alias '{}'", name)));
                }
                found = Some(pos);
            }
        }
    }
    Ok(found)
}

/// Groups that a worker of the typed path may hold, or a quarter of them with one TEXT key.
/// `try_aggregate` is faster with more groups.
pub(crate) const MAX_TYPED_GROUPS: usize = 4096;

/// The rows that `ORDER BY`, `OFFSET` and `LIMIT` leave, in order. Equal rows keep their order.
///
/// Sorts only the rows up to the end of the limit, after it separates them from the others.
fn sort_and_limit<T: Default>(
    mut rows: Vec<T>,
    sel: &SelectStmt,
    by: impl Fn(&T, &T) -> Ordering,
) -> Vec<T> {
    let start = sel.offset.unwrap_or(0).min(rows.len());
    let end = sel.limit.map_or(rows.len(), |l| start.saturating_add(l).min(rows.len()));
    if !sel.order_by.is_empty() && start < end {
        if end < rows.len() {
            let mut order: Vec<usize> = (0..rows.len()).collect();
            let by_order = |&a: &usize, &b: &usize| by(&rows[a], &rows[b]).then(a.cmp(&b));
            order.select_nth_unstable_by(end - 1, by_order);
            order.truncate(end);
            order.sort_unstable_by(by_order);
            return order[start..].iter().map(|&i| std::mem::take(&mut rows[i])).collect();
        }
        rows.sort_by(by);
    }
    rows.truncate(end);
    rows.drain(..start);
    rows
}

/// Attempts to run a single-table GROUP BY query (0, 1, or N group keys) through the
/// zero-transposition parallel vectorized batch engine.
fn try_vectorized_group_by(
    db: &mut Database,
    sel: &SelectStmt,
    base_schema: &TableSchema,
    base_alias: &str,
) -> Result<Option<(Vec<String>, Vec<Vec<Value>>, String)>> {
    if !sel.joins.is_empty() {
        return Ok(None);
    }

    // Collect 0, 1, or N group-by keys on `base_schema`, resolving SELECT aliases
    // (real columns take precedence over aliases, matching SQLite and the hash path).
    let eval_schema = EvalSchema::from_single(base_alias, base_schema);
    let mut group_keys: Vec<VecGroupKey> = Vec::with_capacity(sel.group_by.len());
    for gexpr in &sel.group_by {
        let resolved = substitute_select_aliases(gexpr, &sel.items, &eval_schema, false)?;
        if expr_contains_aggregate(&resolved) {
            return Err(Error::Sql(
                "Aggregate functions are not allowed in GROUP BY".into(),
            ));
        }
        match compile_vec_group_key(&resolved, base_schema, base_alias) {
            Some(gk) => group_keys.push(gk),
            None => return Ok(None),
        }
    }

    // Optional WHERE must compile cleanly to VecFilter
    let vec_filter = match &sel.where_clause {
        None => None,
        Some(w) => match compile_vec_filter(w, base_schema, base_alias) {
            Some(vf) => Some(vf),
            None => return Ok(None),
        },
    };

    // Every SELECT item must be either one of the group_by keys or a supported direct aggregate
    let mut agg_kinds: Vec<VecAggKind> = Vec::new();
    let mut item_plan: Vec<VecSelectItem> = Vec::new();
    let mut out_cols = Vec::new();
    let mut needed = vec![false; base_schema.columns.len()];

    for &gk in &group_keys {
        needed[gk.col_idx()] = true;
    }
    if let Some(ref w) = sel.where_clause {
        collect_expr_columns(w, base_schema, &mut needed)?;
    }

    for item in &sel.items {
        let (expr, alias) = match item {
            SelectItem::Expr { expr, alias } => (expr, alias),
            SelectItem::Wildcard(_) => return Ok(None),
        };
        out_cols.push(alias.clone().unwrap_or_else(|| default_expr_label(expr)));
        match expr {
            Expr::Aggregate(agg) => {
                let kind = match agg {
                    AggFunc::CountStar => VecAggKind::CountStar,
                    AggFunc::Count(e, false) => {
                        if let Expr::Column { table, name } = e.as_ref() {
                            if !alias_matches(table, base_alias) {
                                return Ok(None);
                            }
                            let ci = match base_schema.col_index(name) {
                                Some(i) => i,
                                None => return Ok(None),
                            };
                            needed[ci] = true;
                            VecAggKind::Count(ci)
                        } else {
                            return Ok(None);
                        }
                    }
                    AggFunc::Sum(e) => {
                        if let Expr::Column { table, name } = e.as_ref() {
                            if !alias_matches(table, base_alias) {
                                return Ok(None);
                            }
                            let ci = match base_schema.col_index(name) {
                                Some(i) => i,
                                None => return Ok(None),
                            };
                            if !matches!(
                                base_schema.columns[ci].col_type,
                                ColumnType::Integer | ColumnType::Real
                            ) {
                                return Ok(None);
                            }
                            needed[ci] = true;
                            VecAggKind::Sum(ci)
                        } else {
                            return Ok(None);
                        }
                    }
                    AggFunc::Avg(e) => {
                        if let Expr::Column { table, name } = e.as_ref() {
                            if !alias_matches(table, base_alias) {
                                return Ok(None);
                            }
                            let ci = match base_schema.col_index(name) {
                                Some(i) => i,
                                None => return Ok(None),
                            };
                            if !matches!(
                                base_schema.columns[ci].col_type,
                                ColumnType::Integer | ColumnType::Real
                            ) {
                                return Ok(None);
                            }
                            needed[ci] = true;
                            VecAggKind::Avg(ci)
                        } else {
                            return Ok(None);
                        }
                    }
                    AggFunc::Min(e) => {
                        if let Expr::Column { table, name } = e.as_ref() {
                            if !alias_matches(table, base_alias) {
                                return Ok(None);
                            }
                            let ci = match base_schema.col_index(name) {
                                Some(i) => i,
                                None => return Ok(None),
                            };
                            needed[ci] = true;
                            VecAggKind::Min(ci)
                        } else {
                            return Ok(None);
                        }
                    }
                    AggFunc::Max(e) => {
                        if let Expr::Column { table, name } = e.as_ref() {
                            if !alias_matches(table, base_alias) {
                                return Ok(None);
                            }
                            let ci = match base_schema.col_index(name) {
                                Some(i) => i,
                                None => return Ok(None),
                            };
                            needed[ci] = true;
                            VecAggKind::Max(ci)
                        } else {
                            return Ok(None);
                        }
                    }
                    AggFunc::First(val_e, ts_e) | AggFunc::Last(val_e, ts_e) => {
                        let (val_ci, ts_ci) = match (val_e.as_ref(), ts_e.as_ref()) {
                            (
                                Expr::Column {
                                    table: vt,
                                    name: vn,
                                },
                                Expr::Column {
                                    table: tt,
                                    name: tn,
                                },
                            ) if alias_matches(vt, base_alias) && alias_matches(tt, base_alias) => {
                                let vci = match base_schema.col_index(vn) {
                                    Some(i) => i,
                                    None => return Ok(None),
                                };
                                let tci = match base_schema.col_index(tn) {
                                    Some(i) => i,
                                    None => return Ok(None),
                                };
                                (vci, tci)
                            }
                            _ => return Ok(None),
                        };
                        needed[val_ci] = true;
                        needed[ts_ci] = true;
                        if matches!(agg, AggFunc::First(..)) {
                            VecAggKind::First {
                                val_col: val_ci,
                                ts_col: ts_ci,
                            }
                        } else {
                            VecAggKind::Last {
                                val_col: val_ci,
                                ts_col: ts_ci,
                            }
                        }
                    }
                    _ => return Ok(None),
                };
                let ai = agg_kinds.len();
                agg_kinds.push(kind);
                item_plan.push(VecSelectItem::Agg(ai));
            }
            _ => {
                let gk = match compile_vec_group_key(expr, base_schema, base_alias) {
                    Some(k) => k,
                    None => return Ok(None),
                };
                let gpos = match group_keys.iter().position(|&g| g == gk) {
                    Some(p) => p,
                    None => return Ok(None),
                };
                item_plan.push(VecSelectItem::GroupCol(gpos));
            }
        }
    }

    // If HAVING is present, allow `COUNT(*) op lit`, `agg_alias op lit`, or `group_key op lit`
    let alias_items = items_over_groups(&sel.items, &sel.group_by, &eval_schema)?;
    let having_check: Option<(VecSelectItem, BinOp, Value)> = if let Some(ref h) = sel.having {
        if let Expr::Binary { left, op, right } = h {
            if !matches!(
                op,
                BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
            ) {
                return Ok(None);
            }
            if let Expr::Literal(lit) = right.as_ref() {
                match left.as_ref() {
                    Expr::Aggregate(AggFunc::CountStar) => {
                        let ai = agg_kinds.len();
                        agg_kinds.push(VecAggKind::CountStar);
                        Some((VecSelectItem::Agg(ai), *op, lit.clone()))
                    }
                    Expr::Column { table: None, name } => {
                        let key = compile_vec_group_key(left, base_schema, base_alias);
                        if let Some(gpos) = group_keys.iter().position(|&g| Some(g) == key) {
                            Some((VecSelectItem::GroupCol(gpos), *op, lit.clone()))
                        } else if let Some(pos) = find_explicit_select_alias(&sel.items, name)? {
                            Some((item_plan[pos], *op, lit.clone()))
                        } else {
                            return Ok(None);
                        }
                    }
                    other => {
                        let resolved =
                            substitute_select_aliases(other, &alias_items, &eval_schema, true)?;
                        let gk = match compile_vec_group_key(&resolved, base_schema, base_alias) {
                            Some(k) => k,
                            None => return Ok(None),
                        };
                        let gpos = match group_keys.iter().position(|&g| g == gk) {
                            Some(p) => p,
                            None => return Ok(None),
                        };
                        Some((VecSelectItem::GroupCol(gpos), *op, lit.clone()))
                    }
                }
            } else {
                return Ok(None);
            }
        } else {
            return Ok(None);
        }
    } else {
        None
    };

    // Pre-validate ORDER BY references before scanning
    let mut order_plan: Vec<(VecSelectItem, bool)> = Vec::with_capacity(sel.order_by.len());
    for (oexpr, asc) in &sel.order_by {
        if let Some(pos) = numbered_column(oexpr).or_else(|| named_column(oexpr, item_names(&sel.items))) {
            order_plan.push((item_plan[pos], *asc));
            continue;
        }
        let resolved = substitute_select_aliases(oexpr, &alias_items, &eval_schema, true)?;
        if let Some(gk) = compile_vec_group_key(&resolved, base_schema, base_alias) {
            if let Some(gpos) = group_keys.iter().position(|&g| g == gk) {
                order_plan.push((VecSelectItem::GroupCol(gpos), *asc));
                continue;
            }
        }
        return Ok(None);
    }

    let group_by = |db: &mut Database, limit| {
        let found = db.group_by_up_to(
            limit,
            &base_schema.name,
            &group_keys,
            &agg_kinds,
            vec_filter.as_ref(),
            sel.where_clause.as_ref(),
            &needed,
        );
        match found {
            // HAVING may remove the group that fails, so the row path decides.
            Err(Error::Sql(_)) => Ok(None),
            found => found.map(Some),
        }
    };
    // `try_aggregate` is faster with few groups too, except for texts with small dictionaries and time
    // buckets. It adds reals up in another order, which changes the last digits.
    let is_real = |c: usize| base_schema.columns[c].col_type == ColumnType::Real;
    let same_digits = |kind: &VecAggKind| match *kind {
        VecAggKind::CountStar | VecAggKind::Count(_) => true,
        VecAggKind::Sum(c) | VecAggKind::Min(c) | VecAggKind::Max(c) => !is_real(c),
        VecAggKind::Avg(c) => !is_real(c) && adds_exactly(db, base_schema, c),
        _ => false,
    };
    let other_path = !group_keys.iter().any(|key| matches!(key, VecGroupKey::TimeBucket { .. }))
        && agg_kinds.iter().all(same_digits);
    let limit = match group_keys.len() {
        // With few groups of one key, this path is the faster one.
        0 | 1 if !other_path => usize::MAX,
        0 | 1 => MAX_TYPED_GROUPS,
        _ if other_path => 0,
        _ => MAX_TYPED_GROUPS,
    };
    // Only texts have dictionaries.
    let is_text = |key: &VecGroupKey| matches!(*key, VecGroupKey::Column(c) if base_schema.columns[c].col_type == ColumnType::Text);
    let found = if limit > 0 || group_keys.iter().all(is_text) { group_by(db, limit)? } else { Some(None) };
    let Some(found) = found else {
        return Ok(None);
    };
    let (mut groups, m) = match found {
        Some(found) => found,
        None => {
            if let Some(res) = try_aggregate(db, sel, base_schema, base_alias)? {
                return Ok(Some(res));
            }
            match group_by(db, usize::MAX)? {
                Some(found) => found.expect("no limit on the groups"),
                None => return Ok(None),
            }
        }
    };

    let mut held = db.memory().hold();
    held.add("The GROUP BY result", || groups.mem_bytes())?;

    let value = |group: usize, item: VecSelectItem| match item {
        VecSelectItem::GroupCol(gp) => groups.key(group, gp),
        VecSelectItem::Agg(ai) => groups.agg(group, ai),
    };
    let passes = |&group: &usize| {
        let Some((target, op, lit)) = &having_check else { return true };
        let v = value(group, *target);
        if v.is_null() || lit.is_null() {
            return false;
        }
        let ord = v.sql_cmp(lit);
        match op {
            BinOp::Eq => ord == Ordering::Equal,
            BinOp::Ne => ord != Ordering::Equal,
            BinOp::Lt => ord == Ordering::Less,
            BinOp::Le => ord != Ordering::Greater,
            BinOp::Gt => ord == Ordering::Greater,
            BinOp::Ge => ord != Ordering::Less,
            _ => false,
        }
    };
    let passed: Vec<usize> = (0..groups.len()).filter(passes).collect();
    let order_values: Vec<(Vec<Cow<Value>>, bool)> = (order_plan.iter())
        .map(|&(item, asc)| (passed.iter().map(|&group| value(group, item)).collect(), asc))
        .collect();
    let picked = sort_and_limit((0..passed.len()).collect(), sel, |&a, &b| {
        for (values, asc) in &order_values {
            let o = values[a].sql_cmp(&values[b]);
            if o != Ordering::Equal {
                return if *asc { o } else { o.reverse() };
            }
        }
        Ordering::Equal
    });
    drop(order_values);

    // Values can be moved without cloning if no two items read the same one.
    let mut g_uses = vec![0usize; group_keys.len()];
    let mut a_uses = vec![0usize; agg_kinds.len()];
    for p in &item_plan {
        match *p {
            VecSelectItem::GroupCol(gp) => g_uses[gp] += 1,
            VecSelectItem::Agg(ai) => a_uses[ai] += 1,
        }
    }
    let can_move = g_uses.iter().chain(&a_uses).all(|&u| u <= 1);
    let mut final_rows: Vec<Vec<Value>> = Vec::with_capacity(picked.len());
    for at in picked {
        let (mut gkeys, mut agg_vals) = groups.take(passed[at]);
        let mut proj = Vec::with_capacity(item_plan.len());
        for p in &item_plan {
            let v = match *p {
                VecSelectItem::GroupCol(gp) => &mut gkeys[gp],
                VecSelectItem::Agg(ai) => &mut agg_vals[ai],
            };
            proj.push(if can_move { std::mem::replace(v, Value::Null) } else { v.clone() });
        }
        final_rows.push(proj);
    }

    let parallel_note = if m.parallel_workers > 1 {
        format!(" | PARALLEL (workers={})", m.parallel_workers)
    } else {
        String::new()
    };
    let gb_note = if group_keys.is_empty() {
        String::new()
    } else {
        let names: Vec<String> = group_keys
            .iter()
            .map(|gk| match *gk {
                VecGroupKey::Column(ci) => base_schema.columns[ci].name.clone(),
                VecGroupKey::TimeBucket { col, width } => {
                    format!("TIME_BUCKET({}, {})", width, base_schema.columns[col].name)
                }
                VecGroupKey::IntArith { col, op, rhs } => {
                    format!("{} {} {}", base_schema.columns[col].name, op.symbol(), rhs)
                }
            })
            .collect();
        format!(" GROUP BY ({})", names.join(", "))
    };
    let plan = format!(
        "VECTORIZED COLUMNAR SCAN + STREAMING HASH AGGREGATE '{}'{}'{} | total_pages={} | pruned: zonemap={} bloom={} | scanned={} -> {} groups",
        base_schema.name,
        gb_note,
        parallel_note,
        m.total_pages,
        m.pruned_by_zonemap,
        m.pruned_by_bloom,
        m.pages_scanned,
        final_rows.len()
    )
    .replace("''", "'");
    Ok(Some((out_cols, final_rows, plan)))
}

// ============================================================================
// Subquery resolution + Window Function Evaluation + Main SELECT Executor
// ============================================================================

type VirtualTables = HashMap<String, (Vec<String>, Vec<Vec<Value>>)>;

fn resolve_subqueries_in_expr(
    db: &mut Database,
    expr: &Expr,
    ctes: &VirtualTables,
) -> Result<Expr> {
    match expr {
        Expr::InSubquery {
            expr: inner,
            subquery,
            negated,
        } => {
            let resolved_inner = resolve_subqueries_in_expr(db, inner, ctes)?;
            let (sub_cols, sub_rows, _) = execute_select_with_ctes(db, subquery, ctes)?;
            if sub_cols.len() != 1 {
                return Err(Error::Sql(format!(
                    "Subquery in IN (...) must return exactly 1 column, got {}",
                    sub_cols.len()
                )));
            }
            db.memory().hold_for_statement("The IN (SELECT ...) list", || {
                value_rows_bytes(&sub_rows) + sub_rows.len() * std::mem::size_of::<Expr>()
            })?;
            let list = sub_rows
                .into_iter()
                .map(|r| Expr::Literal(r.into_iter().next().unwrap_or(Value::Null)))
                .collect();
            Ok(Expr::InList {
                expr: Box::new(resolved_inner),
                list,
                negated: *negated,
            })
        }
        Expr::UnaryNot(e) => Ok(Expr::UnaryNot(Box::new(resolve_subqueries_in_expr(
            db, e, ctes,
        )?))),
        Expr::UnaryNeg(e) => Ok(Expr::UnaryNeg(Box::new(resolve_subqueries_in_expr(
            db, e, ctes,
        )?))),
        Expr::Cast { expr, target_type } => Ok(Expr::Cast {
            expr: Box::new(resolve_subqueries_in_expr(db, expr, ctes)?),
            target_type: *target_type,
        }),
        Expr::IsNull { expr, negated } => Ok(Expr::IsNull {
            expr: Box::new(resolve_subqueries_in_expr(db, expr, ctes)?),
            negated: *negated,
        }),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Ok(Expr::Between {
            expr: Box::new(resolve_subqueries_in_expr(db, expr, ctes)?),
            low: Box::new(resolve_subqueries_in_expr(db, low, ctes)?),
            high: Box::new(resolve_subqueries_in_expr(db, high, ctes)?),
            negated: *negated,
        }),
        Expr::Binary { left, op, right } => Ok(Expr::Binary {
            left: Box::new(resolve_subqueries_in_expr(db, left, ctes)?),
            op: *op,
            right: Box::new(resolve_subqueries_in_expr(db, right, ctes)?),
        }),
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let mut new_list = Vec::with_capacity(list.len());
            for item in list {
                new_list.push(resolve_subqueries_in_expr(db, item, ctes)?);
            }
            Ok(Expr::InList {
                expr: Box::new(resolve_subqueries_in_expr(db, expr, ctes)?),
                list: new_list,
                negated: *negated,
            })
        }
        Expr::Case { whens, else_expr } => {
            let mut new_whens = Vec::with_capacity(whens.len());
            for (c, v) in whens {
                new_whens.push((
                    resolve_subqueries_in_expr(db, c, ctes)?,
                    resolve_subqueries_in_expr(db, v, ctes)?,
                ));
            }
            let new_else = match else_expr {
                Some(e) => Some(Box::new(resolve_subqueries_in_expr(db, e, ctes)?)),
                None => None,
            };
            Ok(Expr::Case {
                whens: new_whens,
                else_expr: new_else,
            })
        }
        Expr::Aggregate(agg) => {
            let new_agg = match agg {
                AggFunc::CountStar => AggFunc::CountStar,
                AggFunc::Count(e, d) => {
                    AggFunc::Count(Box::new(resolve_subqueries_in_expr(db, e, ctes)?), *d)
                }
                AggFunc::Sum(e) => AggFunc::Sum(Box::new(resolve_subqueries_in_expr(db, e, ctes)?)),
                AggFunc::Avg(e) => AggFunc::Avg(Box::new(resolve_subqueries_in_expr(db, e, ctes)?)),
                AggFunc::Min(e) => AggFunc::Min(Box::new(resolve_subqueries_in_expr(db, e, ctes)?)),
                AggFunc::Max(e) => AggFunc::Max(Box::new(resolve_subqueries_in_expr(db, e, ctes)?)),
                AggFunc::First(v, t) => AggFunc::First(
                    Box::new(resolve_subqueries_in_expr(db, v, ctes)?),
                    Box::new(resolve_subqueries_in_expr(db, t, ctes)?),
                ),
                AggFunc::Last(v, t) => AggFunc::Last(
                    Box::new(resolve_subqueries_in_expr(db, v, ctes)?),
                    Box::new(resolve_subqueries_in_expr(db, t, ctes)?),
                ),
            };
            Ok(Expr::Aggregate(new_agg))
        }
        Expr::Window { func, over } => {
            let new_func = match func {
                WindowFunc::RowNumber => WindowFunc::RowNumber,
                WindowFunc::Rank => WindowFunc::Rank,
                WindowFunc::CountStar => WindowFunc::CountStar,
                WindowFunc::Sum(e) => {
                    WindowFunc::Sum(Box::new(resolve_subqueries_in_expr(db, e, ctes)?))
                }
                WindowFunc::Avg(e) => {
                    WindowFunc::Avg(Box::new(resolve_subqueries_in_expr(db, e, ctes)?))
                }
            };
            let mut new_part = Vec::with_capacity(over.partition_by.len());
            for p in &over.partition_by {
                new_part.push(resolve_subqueries_in_expr(db, p, ctes)?);
            }
            let mut new_ord = Vec::with_capacity(over.order_by.len());
            for (o, asc) in &over.order_by {
                new_ord.push((resolve_subqueries_in_expr(db, o, ctes)?, *asc));
            }
            Ok(Expr::Window {
                func: new_func,
                over: WindowSpec {
                    partition_by: new_part,
                    order_by: new_ord,
                },
            })
        }
        Expr::Function { func, args } => {
            let mut new_args = Vec::with_capacity(args.len());
            for a in args {
                new_args.push(resolve_subqueries_in_expr(db, a, ctes)?);
            }
            Ok(Expr::Function {
                func: *func,
                args: new_args,
            })
        }
        other => Ok(other.clone()),
    }
}

fn eval_window_column(
    func: &WindowFunc,
    over: &WindowSpec,
    schema: &EvalSchema,
    rows: &[(Option<i64>, Vec<Value>)],
) -> Result<Vec<Value>> {
    let n = rows.len();
    let mut result = vec![Value::Null; n];
    if n == 0 {
        return Ok(result);
    }

    // Group row indices by PARTITION BY key
    let mut partitions: HashMap<GroupKey, Vec<usize>> = HashMap::new();
    for (idx, (rid, vals)) in rows.iter().enumerate() {
        let mut pkey = Vec::with_capacity(over.partition_by.len());
        for pexpr in &over.partition_by {
            pkey.push(eval_expr_ctx(pexpr, schema, Some(vals), *rid, None)?);
        }
        partitions.entry(GroupKey(pkey)).or_default().push(idx);
    }

    for (_, mut indices) in partitions {
        // Sort partition rows by window ORDER BY
        let mut sort_keys: Vec<(usize, Vec<Value>)> = Vec::with_capacity(indices.len());
        for &ri in &indices {
            let mut ks = Vec::with_capacity(over.order_by.len());
            for (oexpr, _) in &over.order_by {
                ks.push(eval_expr_ctx(
                    oexpr,
                    schema,
                    Some(&rows[ri].1),
                    rows[ri].0,
                    None,
                )?);
            }
            sort_keys.push((ri, ks));
        }
        if !over.order_by.is_empty() {
            let dirs: Vec<bool> = over.order_by.iter().map(|(_, asc)| *asc).collect();
            sort_keys.sort_by(|a, b| {
                for (i, &asc) in dirs.iter().enumerate() {
                    let o = a.1[i].sql_cmp(&b.1[i]);
                    if o != Ordering::Equal {
                        return if asc { o } else { o.reverse() };
                    }
                }
                Ordering::Equal
            });
        }
        indices = sort_keys.iter().map(|(ri, _)| *ri).collect();

        match func {
            WindowFunc::RowNumber => {
                for (pos, &ri) in indices.iter().enumerate() {
                    result[ri] = Value::Integer((pos + 1) as i64);
                }
            }
            WindowFunc::Rank => {
                let mut rank = 1i64;
                for (pos, (ri, ks)) in sort_keys.iter().enumerate() {
                    if pos > 0 && ks.iter().zip(&sort_keys[pos - 1].1).any(|(a, b)| a.sql_cmp(b) != Ordering::Equal) {
                        rank = (pos + 1) as i64;
                    }
                    result[*ri] = Value::Integer(rank);
                }
            }
            WindowFunc::CountStar => {
                if over.order_by.is_empty() {
                    let cnt = indices.len() as i64;
                    for &ri in &indices {
                        result[ri] = Value::Integer(cnt);
                    }
                } else {
                    // SQL default frame with ORDER BY is RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW (peers included together)
                    let mut start = 0usize;
                    while start < sort_keys.len() {
                        let mut end = start + 1;
                        while end < sort_keys.len()
                            && sort_keys[end]
                                .1
                                .iter()
                                .zip(&sort_keys[start].1)
                                .all(|(a, b)| a.sql_cmp(b) == Ordering::Equal)
                        {
                            end += 1;
                        }
                        for pos in start..end {
                            result[sort_keys[pos].0] = Value::Integer(end as i64);
                        }
                        start = end;
                    }
                }
            }
            WindowFunc::Sum(expr) => {
                if over.order_by.is_empty() {
                    let part_rows: Vec<Vec<Value>> =
                        indices.iter().map(|&ri| rows[ri].1.clone()).collect();
                    let total = eval_aggregate(&AggFunc::Sum(expr.clone()), schema, &part_rows)?;
                    for &ri in &indices {
                        result[ri] = total.clone();
                    }
                } else {
                    let mut sum = 0.0f64;
                    let mut has_val = false;
                    let mut is_real = false;
                    let mut sum_i = 0i128;
                    let mut start = 0usize;
                    while start < sort_keys.len() {
                        let mut end = start + 1;
                        while end < sort_keys.len()
                            && sort_keys[end]
                                .1
                                .iter()
                                .zip(&sort_keys[start].1)
                                .all(|(a, b)| a.sql_cmp(b) == Ordering::Equal)
                        {
                            end += 1;
                        }
                        for pos in start..end {
                            let ri = sort_keys[pos].0;
                            match eval_expr_ctx(expr, schema, Some(&rows[ri].1), rows[ri].0, None)?
                            {
                                Value::Null => {}
                                Value::Integer(v) => {
                                    has_val = true;
                                    sum_i += v as i128;
                                    sum += v as f64;
                                }
                                Value::Real(v) => {
                                    has_val = true;
                                    is_real = true;
                                    sum += v;
                                }
                                other => {
                                    return Err(Error::Sql(format!(
                                        "Cannot SUM non-numeric value {:?}",
                                        other
                                    )))
                                }
                            }
                        }
                        let peer_val = if !has_val {
                            Value::Null
                        } else if is_real {
                            Value::Real(sum)
                        } else {
                            integer_sum(sum_i)?
                        };
                        for pos in start..end {
                            result[sort_keys[pos].0] = peer_val.clone();
                        }
                        start = end;
                    }
                }
            }
            WindowFunc::Avg(expr) => {
                if over.order_by.is_empty() {
                    let part_rows: Vec<Vec<Value>> =
                        indices.iter().map(|&ri| rows[ri].1.clone()).collect();
                    let avg = eval_aggregate(&AggFunc::Avg(expr.clone()), schema, &part_rows)?;
                    for &ri in &indices {
                        result[ri] = avg.clone();
                    }
                } else {
                    let mut sum = 0.0f64;
                    let mut cnt = 0u64;
                    let mut start = 0usize;
                    while start < sort_keys.len() {
                        let mut end = start + 1;
                        while end < sort_keys.len()
                            && sort_keys[end]
                                .1
                                .iter()
                                .zip(&sort_keys[start].1)
                                .all(|(a, b)| a.sql_cmp(b) == Ordering::Equal)
                        {
                            end += 1;
                        }
                        for pos in start..end {
                            let ri = sort_keys[pos].0;
                            match eval_expr_ctx(expr, schema, Some(&rows[ri].1), rows[ri].0, None)?
                            {
                                Value::Null => {}
                                Value::Integer(v) => {
                                    cnt += 1;
                                    sum += v as f64;
                                }
                                Value::Real(v) => {
                                    cnt += 1;
                                    sum += v;
                                }
                                other => {
                                    return Err(Error::Sql(format!(
                                        "Cannot AVG non-numeric value {:?}",
                                        other
                                    )))
                                }
                            }
                        }
                        let peer_val = if cnt == 0 {
                            Value::Null
                        } else {
                            Value::Real(sum / (cnt as f64))
                        };
                        for pos in start..end {
                            result[sort_keys[pos].0] = peer_val.clone();
                        }
                        start = end;
                    }
                }
            }
        }
    }
    Ok(result)
}

// ============================================================================
// Cost-Based Join Reordering (Selinger DP + Single-Table Predicate Pushdown)
// ============================================================================

fn split_and_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::Binary {
            left,
            op: BinOp::And,
            right,
        } => {
            split_and_conjuncts(left, out);
            split_and_conjuncts(right, out);
        }
        other => out.push(other),
    }
}

fn combine_and_exprs(mut exprs: Vec<Expr>) -> Option<Expr> {
    if exprs.is_empty() {
        return None;
    }
    // Pairwise reduction keeps tree depth logarithmic when many AND conjuncts
    // are flattened and recombined.
    while exprs.len() > 1 {
        let mut next = Vec::with_capacity((exprs.len() + 1) / 2);
        let mut it = exprs.into_iter();
        while let Some(left) = it.next() {
            if let Some(right) = it.next() {
                next.push(Expr::Binary {
                    left: Box::new(left),
                    op: BinOp::And,
                    right: Box::new(right),
                });
            } else {
                next.push(left);
            }
        }
        exprs = next;
    }
    exprs.pop()
}

struct RelMeta {
    alias: String,
    col_names: Vec<String>,
    unique_cols: HashSet<usize>,
    base_row_count: usize,
    physical_table: Option<String>,
    /// The columns of `physical_table` behind `col_names`.
    kept_cols: Vec<usize>,
}

/// The columns of a joined table whose names appear in the query. Never empty, because the row
/// schema learns the alias from its columns.
fn join_columns(sel: &SelectStmt, alias: &str, schema: &TableSchema) -> Result<Vec<usize>> {
    let mut used = vec![false; schema.columns.len()];
    for item in &sel.items {
        match item {
            SelectItem::Wildcard(None) => used.fill(true),
            SelectItem::Wildcard(Some(t)) if t.eq_ignore_ascii_case(alias) => used.fill(true),
            SelectItem::Wildcard(Some(_)) => {}
            SelectItem::Expr { expr, .. } => collect_expr_columns(expr, schema, &mut used)?,
        }
    }
    let conditions = sel.joins.iter().map(|j| &j.on).chain(&sel.where_clause).chain(&sel.having);
    for expr in conditions.chain(&sel.group_by).chain(sel.order_by.iter().map(|(e, _)| e)) {
        collect_expr_columns(expr, schema, &mut used)?;
    }
    if let (false, Some(first)) = (used.contains(&true), used.first_mut()) {
        *first = true;
    }
    Ok((0..used.len()).filter(|&c| used[c]).collect())
}

/// The columns that `e` names, without those of a subquery.
fn collect_col_refs<'a>(
    e: &'a Expr,
    out: &mut Vec<(Option<&'a str>, &'a str)>,
) {
    match e {
        Expr::Column { table, name } => {
            out.push((table.as_deref(), name.as_str()));
        }
        Expr::UnaryNot(x)
        | Expr::UnaryNeg(x)
        | Expr::IsNull { expr: x, .. }
        | Expr::Cast { expr: x, .. } => collect_col_refs(x, out),
        Expr::Binary { left, right, .. } => {
            collect_col_refs(left, out);
            collect_col_refs(right, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_col_refs(expr, out);
            collect_col_refs(low, out);
            collect_col_refs(high, out);
        }
        Expr::InList { expr, list, .. } => {
            collect_col_refs(expr, out);
            for it in list {
                collect_col_refs(it, out);
            }
        }
        Expr::Function { args, .. } => {
            for a in args {
                collect_col_refs(a, out);
            }
        }
        Expr::Case { whens, else_expr } => {
            for (c, v) in whens {
                collect_col_refs(c, out);
                collect_col_refs(v, out);
            }
            if let Some(el) = else_expr {
                collect_col_refs(el, out);
            }
        }
        _ => {}
    }
}

/// What an `OR` says about one side of a join. `(a.x = 1 AND b.y = 2) OR a.x = 3` can only be true
/// if `a.x = 1 OR a.x = 3` is. `None` if `expr` is no `OR`, or if one of its parts has no condition
/// on that side alone.
fn implied_by_or(expr: &Expr, on_side: &dyn Fn(&Expr) -> bool) -> Option<Expr> {
    fn one_part(expr: &Expr, on_side: &dyn Fn(&Expr) -> bool) -> Option<Expr> {
        let mut conditions = Vec::new();
        split_and_conjuncts(expr, &mut conditions);
        combine_and_exprs(conditions.into_iter().filter(|c| on_side(c)).cloned().collect())
    }
    let Expr::Binary { left, op: BinOp::Or, right } = expr else {
        return None;
    };
    let side = |expr: &Expr| implied_by_or(expr, on_side).or_else(|| one_part(expr, on_side));
    Some(Expr::Binary { left: Box::new(side(left)?), op: BinOp::Or, right: Box::new(side(right)?) })
}

/// Whether no condition removes a row. Marks in `failed` the ones that end in an error, for the
/// caller to test again on the rows that all the others keep.
fn keeps_or_fails(conditions: &[Expr], failed: &mut [bool], es: &EvalSchema, values: &[Value]) -> bool {
    conditions.iter().zip(failed).all(|(condition, failed)| {
        keeps_row(condition, es, values, None).unwrap_or_else(|_| {
            *failed = true;
            true
        })
    })
}

/// Takes the conditions of a join that have all their tables in `active_mask`. Returns the pairs of
/// equal columns, one before `left_width` and one counted from there, and the other conditions.
fn take_join_conjuncts(
    conjuncts: &[(u64, Expr)],
    used: &mut [bool],
    active_mask: u64,
    names: &EvalSchema,
    left_width: usize,
) -> (Step, Vec<Expr>) {
    let mut equi_pairs = Vec::new();
    let mut residuals = Vec::new();
    for ((mask, expr), used) in conjuncts.iter().zip(used) {
        if *used || (*mask & !active_mask) != 0 {
            continue;
        }
        *used = true;
        let column = |e: &Expr| match e {
            Expr::Column { table, name } => names.resolve(table.as_deref(), name).ok(),
            _ => None,
        };
        let sides = match expr {
            Expr::Binary { left, op: BinOp::Eq, right } => (column(left), column(right)),
            _ => (None, None),
        };
        match sides {
            (Some(a), Some(b)) if a < left_width && b >= left_width => equi_pairs.push((a, b - left_width)),
            (Some(a), Some(b)) if b < left_width && a >= left_width => equi_pairs.push((b, a - left_width)),
            _ => residuals.push(expr.clone()),
        }
    }
    (equi_pairs, residuals)
}

/// Runs an inner join of tables with aggregates over columns, or returns `None` if the row path has
/// to run it. `rows` and `scans` hold the rows of each table.
fn join_over_columns(
    db: &Database,
    sel: &SelectStmt,
    metas: &[RelMeta],
    order: &[usize],
    conjuncts: &[(u64, Expr)],
    rows: &[Vec<Vec<Value>>],
    scans: &[Option<JoinScan>],
) -> Result<Option<(Vec<String>, Vec<Vec<Value>>, Vec<String>)>> {
    let mut sides = Vec::with_capacity(order.len());
    let mut names = EvalSchema { cols: Vec::new(), now: db.stmt_now() };
    let (mut steps, mut rest) = (Vec::new(), Vec::new());
    let (mut active_mask, mut used) = (0, vec![false; conjuncts.len()]);
    for &ri in order {
        let meta = &metas[ri];
        let Some(schema) = meta.physical_table.as_ref().and_then(|table| db.table_schema(table)) else {
            return Ok(None);
        };
        let left_width = names.cols.len();
        names.extend(&meta.alias, &meta.col_names);
        active_mask |= if ri < 64 { 1u64 << ri } else { 0 };
        if !sides.is_empty() {
            // A condition before the last join would change the number of rows, on which the side to
            // hash depends.
            if !rest.is_empty() {
                return Ok(None);
            }
            let step;
            (step, rest) = take_join_conjuncts(conjuncts, &mut used, active_mask, &names, left_width);
            steps.push(step);
        }
        sides.push(Side {
            alias: &meta.alias,
            columns: meta.kept_cols.iter().map(|&c| schema.columns[c].clone()).collect(),
            input: scans[ri].as_ref().map_or(Input::Rows(&rows[ri]), Input::Scan),
        });
    }
    match try_join_aggregate(db, sel, &sides, &steps, &names, combine_and_exprs(rest).as_ref(), false) {
        // The row path decides which statements fail, and with which message.
        Err(Error::Sql(_)) => Ok(None),
        other => other,
    }
}

fn columnar_note(sel: &SelectStmt, groups: usize) -> String {
    format!("COLUMNAR HASH AGGREGATE (group_by={}) -> {} groups", sel.group_by.len(), groups)
}

fn scan_note(schema: &TableSchema, alias: &str, m: &ScanMetrics, rows: usize) -> String {
    format!(
        "SCAN '{}' (as '{}') | total_pages={} | pruned: index={} zonemap={} bloom={} | scanned={} -> {} rows",
        schema.name,
        alias,
        m.total_pages,
        m.pruned_by_index,
        m.pruned_by_zonemap,
        m.pruned_by_bloom,
        m.pages_scanned,
        rows
    )
}

/// Runs a LEFT JOIN of two tables with aggregates over columns, or returns `None` if the row path
/// has to run it.
fn left_join_over_columns(
    db: &mut Database,
    sel: &SelectStmt,
    ctes: &VirtualTables,
) -> Result<Option<(Vec<String>, Vec<Vec<Value>>, Vec<String>)>> {
    let [join] = &sel.joins[..] else { return Ok(None) };
    let mut names = EvalSchema { cols: Vec::new(), now: db.stmt_now() };
    let (mut tables, mut left_width) = (Vec::new(), 0);
    for table in [&sel.from, &join.table] {
        let TableFactor::Table(name) = &table.factor else { return Ok(None) };
        let schema = db.table_schema(name).filter(|_| !ctes.contains_key(&name.to_ascii_lowercase()));
        let Some(schema) = schema.cloned() else { return Ok(None) };
        let alias = table.alias.clone().unwrap_or_else(|| schema.name.clone());
        if names.has_alias(&alias) {
            return Ok(None);
        }
        let kept = join_columns(sel, &alias, &schema)?;
        let columns: Vec<ColumnDef> = kept.iter().map(|&c| schema.columns[c].clone()).collect();
        left_width = names.cols.len();
        names.extend(&alias, &columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>());
        tables.push((schema, alias, kept, columns));
    }

    // Conditions that read one table remove its rows before the join. WHERE tests the others after
    // it.
    let on_side = |e: &Expr, side: std::ops::Range<usize>| {
        let mut refs = Vec::new();
        collect_col_refs(e, &mut refs);
        !refs.is_empty()
            && refs.iter().all(|(table, name)| names.resolve(*table, name).is_ok_and(|c| side.contains(&c)))
    };
    let mut on = Vec::new();
    split_and_conjuncts(&join.on, &mut on);
    let on: Vec<(u64, Expr)> = on.into_iter().map(|part| (0, part.clone())).collect();
    let (pairs, on_right) = take_join_conjuncts(&on, &mut vec![false; on.len()], 0, &names, left_width);
    let mut parts = Vec::new();
    sel.where_clause.iter().for_each(|w| split_and_conjuncts(w, &mut parts));
    let (on_left, rest): (Vec<Expr>, Vec<Expr>) =
        parts.into_iter().cloned().partition(|part| on_side(part, 0..left_width));
    let rest = combine_and_exprs(rest);
    let is_integer = |side: usize, c: usize| tables[side].3[c].col_type == ColumnType::Integer;
    if pairs.is_empty()
        || !pairs.iter().all(|&(l, r)| is_integer(0, l) && is_integer(1, r))
        || !on_right.iter().all(|part| on_side(part, left_width..names.cols.len()))
    {
        return Ok(None);
    }
    let schema = joined_schema(tables.iter().flat_map(|table| &table.3));
    let Some(needed) = columns_after_join(db, sel, &schema, &names, rest.as_ref())? else { return Ok(None) };

    let mut held = db.memory().hold();
    let (mut notes, mut inputs) = (Vec::new(), Vec::new());
    for (side, conditions) in [on_left, on_right].into_iter().enumerate() {
        let (schema, alias, kept, _) = &tables[side];
        let mut keys: Vec<usize> = pairs.iter().map(|&(l, r)| [l, r][side]).collect();
        keys.sort_unstable();
        keys.dedup();
        let filter = combine_and_exprs(conditions.clone());
        // A column that only the conditions name stays unread.
        let is_read = |c: &usize| needed[side * left_width + c] || keys.contains(c);
        let read: Vec<usize> = match conditions.iter().any(|c| may_fail(c, schema)) {
            true => kept.clone(),
            false => (0..kept.len()).filter(is_read).map(|c| kept[c]).collect(),
        };
        let scan = JoinScan::new(db, schema, alias, filter.as_ref(), kept, keys)?;
        let (rows, metrics) = match &scan {
            Some(scan) => (Vec::new(), scan.metrics.clone()),
            None => {
                let mut later = Vec::new();
                let (rows, metrics) = scan_join_input(db, schema, alias, conditions, &mut later, kept, &read)?;
                if !later.is_empty() {
                    return Ok(None);
                }
                (rows.into_iter().map(|row| row.values).collect(), metrics)
            }
        };
        held.add(&format!("JOIN input '{alias}'"), || value_rows_bytes(&rows))?;
        notes.push(scan_note(schema, alias, &metrics, scan.as_ref().map_or(rows.len(), |scan| scan.len)));
        inputs.push((scan, rows));
    }
    let sides: Vec<Side> = (tables.iter().zip(&inputs))
        .map(|((_, alias, _, columns), (scan, rows))| Side {
            alias,
            columns: columns.clone(),
            input: scan.as_ref().map_or(Input::Rows(rows), Input::Scan),
        })
        .collect();
    let found = try_join_aggregate(db, sel, &sides, &[pairs], &names, rest.as_ref(), true)?;
    Ok(found.map(|(labels, rows, joins)| (labels, rows, [notes, joins].concat())))
}

/// Calls `probe` for each row on all workers. The joined rows keep the order of `rows`, and the
/// first error is that of the first part.
fn join_in_parts<T: Sync>(
    db: &Database,
    rows: &[T],
    failed: &mut [bool],
    probe: impl Fn(&T, &mut HeldRows, &mut [bool]) -> Result<()> + Sync,
) -> Result<HeldRows> {
    let workers = db.pool.worker_count().min(rows.len() / 1024 + 1);
    let parts: Vec<&[T]> = rows.chunks(rows.len().div_ceil(workers).max(1)).collect();
    let conditions = failed.len();
    let parts = db.pool.execute_indexed(&parts, |_, part| -> Result<(HeldRows, Vec<bool>)> {
        let (mut joined, mut failed) = (HeldRows::new(&db.memory), vec![false; conditions]);
        for row in *part {
            probe(row, &mut joined, &mut failed)?;
        }
        Ok((joined, failed))
    });
    let mut joined = HeldRows::new(&db.memory);
    for part in parts {
        let (part, part_failed) = part?;
        joined.rows.extend(part.rows);
        joined.held.absorb(part.held);
        failed.iter_mut().zip(part_failed).for_each(|(failed, part)| *failed |= part);
    }
    Ok(joined)
}

/// Reads the rows of a joined table that `conditions` keep, with only the columns of `keep`, in
/// that order. Conditions that fail for some row go to `later`, because the join or another
/// condition may remove that row. The columns that are not in `read` may be NULL.
fn scan_join_input(
    db: &mut Database,
    schema: &TableSchema,
    alias: &str,
    conditions: Vec<Expr>,
    later: &mut Vec<Expr>,
    keep: &[usize],
    read: &[usize],
) -> Result<(Vec<Row>, ScanMetrics)> {
    let needed: Vec<bool> = (0..schema.columns.len()).map(|c| read.contains(&c)).collect();
    let mut scan = |conditions: &[Expr]| {
        let filter = combine_and_exprs(conditions.to_vec());
        db.scan_filtered_with_alias(&schema.name, Some(alias), filter.as_ref(), Some(&needed))
    };
    let (mut rows, metrics) = match scan(&conditions) {
        Err(Error::Sql(_)) => {
            let (risky, safe): (Vec<Expr>, Vec<Expr>) =
                conditions.into_iter().partition(|c| may_fail(c, schema));
            let (mut rows, metrics) = scan(&safe)?;
            let es = EvalSchema::from_single(alias, schema).with_now(db.stmt_now());
            let mut failed = vec![false; risky.len()];
            rows.retain(|row| keeps_or_fails(&risky, &mut failed, &es, &row.values));
            later.extend(risky.into_iter().zip(failed).filter_map(|(c, failed)| failed.then_some(c)));
            (rows, metrics)
        }
        scanned => scanned?,
    };
    if keep.len() < needed.len() {
        for row in &mut rows {
            row.values = keep.iter().map(|&c| std::mem::replace(&mut row.values[c], Value::Null)).collect();
        }
    }
    Ok((rows, metrics))
}

/// Computes the bitmask of relations in `0..inner_count` referenced by `expr`.
/// Returns `None` if `expr` references a relation outside `0..inner_count`, an ambiguous
/// unqualified column, or an unknown column (leaving it to normal post-join evaluation).
fn expr_inner_rel_mask(expr: &Expr, all_rels: &[RelMeta], inner_count: usize) -> Option<u64> {
    fn walk(expr: &Expr, all_rels: &[RelMeta], inner_count: usize, mask: &mut u64) -> Option<()> {
        match expr {
            Expr::Literal(_) => Some(()),
            Expr::Column { table: Some(t), name } => {
                let ri = all_rels
                    .iter()
                    .position(|r| r.alias.eq_ignore_ascii_case(t))?;
                if ri >= inner_count || ri >= 64 {
                    return None;
                }
                if !all_rels[ri]
                    .col_names
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(name))
                {
                    return None;
                }
                *mask |= 1u64 << ri;
                Some(())
            }
            Expr::Column { table: None, name } => {
                let mut found: Option<usize> = None;
                for (ri, rel) in all_rels.iter().enumerate() {
                    if rel.col_names.iter().any(|c| c.eq_ignore_ascii_case(name)) {
                        if found.is_some() {
                            return None; // Ambiguous across relations
                        }
                        found = Some(ri);
                    }
                }
                let ri = found?;
                if ri >= inner_count || ri >= 64 {
                    return None;
                }
                *mask |= 1u64 << ri;
                Some(())
            }
            Expr::UnaryNot(e)
            | Expr::UnaryNeg(e)
            | Expr::IsNull { expr: e, .. }
            | Expr::Cast { expr: e, .. } => walk(e, all_rels, inner_count, mask),
            Expr::Binary { left, right, .. } => {
                walk(left, all_rels, inner_count, mask)?;
                walk(right, all_rels, inner_count, mask)
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                walk(expr, all_rels, inner_count, mask)?;
                walk(low, all_rels, inner_count, mask)?;
                walk(high, all_rels, inner_count, mask)
            }
            Expr::InList { expr, list, .. } => {
                walk(expr, all_rels, inner_count, mask)?;
                for item in list {
                    walk(item, all_rels, inner_count, mask)?;
                }
                Some(())
            }
            Expr::Function { args, .. } => {
                for a in args {
                    walk(a, all_rels, inner_count, mask)?;
                }
                Some(())
            }
            Expr::Case { whens, else_expr } => {
                for (c, v) in whens {
                    walk(c, all_rels, inner_count, mask)?;
                    walk(v, all_rels, inner_count, mask)?;
                }
                if let Some(e) = else_expr {
                    walk(e, all_rels, inner_count, mask)?;
                }
                Some(())
            }
            Expr::InSubquery { .. } | Expr::Aggregate(_) | Expr::Window { .. } => None,
        }
    }
    let mut mask = 0u64;
    walk(expr, all_rels, inner_count, &mut mask)?;
    Some(mask)
}

fn resolve_col_in_rels(
    table: Option<&str>,
    name: &str,
    all_rels: &[RelMeta],
    inner_count: usize,
) -> Option<(usize, usize)> {
    if let Some(t) = table {
        let ri = all_rels
            .iter()
            .position(|r| r.alias.eq_ignore_ascii_case(t))?;
        if ri >= inner_count {
            return None;
        }
        let ci = all_rels[ri]
            .col_names
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))?;
        Some((ri, ci))
    } else {
        let mut found = None;
        for (ri, rel) in all_rels.iter().enumerate() {
            if let Some(ci) = rel.col_names.iter().position(|c| c.eq_ignore_ascii_case(name)) {
                if found.is_some() {
                    return None;
                }
                found = Some((ri, ci));
            }
        }
        let (ri, ci) = found?;
        if ri < inner_count {
            Some((ri, ci))
        } else {
            None
        }
    }
}

/// Computes the minimum-cost left-deep join order for `n` inner-joined relations using
/// Selinger-style subset DP (`n <= 10`) or greedy minimum-cost selection (`n > 10`).
fn plan_inner_join_order(
    rels: &[RelMeta],
    filtered_cards: &[usize],
    equi_edges: &[(usize, usize, usize, usize)], // (rel_a, col_a, rel_b, col_b)
    edge_keys: &[f64], // distinct keys on the side of each edge that has more of them
) -> Vec<usize> {
    let n = rels.len();
    if n <= 1 {
        return (0..n).collect();
    }

    let step_cost_and_out = |left_mask: u64, left_rows: f64, next: usize| -> (f64, f64) {
        let r = filtered_cards[next] as f64;
        let mut has_equi = false;
        let mut hits_right_unique = false;
        let mut hits_left_unique_rel: Option<usize> = None;
        let mut keys = 1.0f64;

        for (&(ra, ca, rb, cb), &distinct) in equi_edges.iter().zip(edge_keys) {
            if ra == next && ((left_mask & (1u64 << rb)) != 0) {
                has_equi = true;
                keys *= distinct;
                if rels[ra].unique_cols.contains(&ca) {
                    hits_right_unique = true;
                }
                if rels[rb].unique_cols.contains(&cb) {
                    hits_left_unique_rel = Some(rb);
                }
            } else if rb == next && ((left_mask & (1u64 << ra)) != 0) {
                has_equi = true;
                keys *= distinct;
                if rels[rb].unique_cols.contains(&cb) {
                    hits_right_unique = true;
                }
                if rels[ra].unique_cols.contains(&ca) {
                    hits_left_unique_rel = Some(ra);
                }
            }
        }

        if has_equi {
            let join_cost = 1.5 * left_rows.min(r) + 1.0 * left_rows.max(r);
            let mut out_rows = if left_rows == 0.0 || r == 0.0 {
                0.0
            } else if hits_right_unique {
                let sel = (r / (rels[next].base_row_count.max(1) as f64)).min(1.0);
                (left_rows * sel).max(1.0)
            } else if let Some(lrel) = hits_left_unique_rel {
                let sel = (left_rows / (rels[lrel].base_row_count.max(1) as f64)).min(1.0);
                (r * sel).max(1.0)
            } else {
                // The columns of a composite key often depend on each other, so their product counts
                // at most as many keys as the larger side has rows.
                ((left_rows * r) / keys.min(left_rows.max(r).max(10.0)).max(1.0)).max(1.0)
            };
            if left_rows == 0.0 || r == 0.0 {
                out_rows = 0.0;
            }
            (join_cost + 0.1 * out_rows, out_rows)
        } else {
            // Penalize Cartesian joins heavily so connected equi-joins are always preferred.
            let join_cost = 1e9 + left_rows * r * 50.0;
            let out_rows = left_rows * r * 0.25;
            (join_cost, out_rows)
        }
    };

    if n <= 10 {
        let total_states = 1usize << n;
        let mut best_cost = vec![f64::INFINITY; total_states];
        let mut best_rows = vec![0.0f64; total_states];
        let mut prev_state = vec![0usize; total_states];
        let mut last_rel = vec![0usize; total_states];

        for i in 0..n {
            let m = 1usize << i;
            best_cost[m] = filtered_cards[i] as f64;
            best_rows[m] = filtered_cards[i] as f64;
            last_rel[m] = i;
        }

        for mask in 1..total_states {
            if !best_cost[mask].is_finite() {
                continue;
            }
            let l_cost = best_cost[mask];
            let l_rows = best_rows[mask];
            for next in 0..n {
                if (mask & (1usize << next)) != 0 {
                    continue;
                }
                let next_mask = mask | (1usize << next);
                let (sc, out_r) = step_cost_and_out(mask as u64, l_rows, next);
                let cand = l_cost + sc;
                if cand < best_cost[next_mask] {
                    best_cost[next_mask] = cand;
                    best_rows[next_mask] = out_r;
                    prev_state[next_mask] = mask;
                    last_rel[next_mask] = next;
                }
            }
        }

        let mut order = Vec::with_capacity(n);
        let mut cur = total_states - 1;
        while cur != 0 {
            order.push(last_rel[cur]);
            cur = prev_state[cur];
        }
        order.reverse();
        order
    } else {
        // Greedy fallback for > 10 joined tables
        let mut remaining: Vec<usize> = (0..n).collect();
        let first_pos = remaining
            .iter()
            .enumerate()
            .min_by_key(|&(_, &ri)| filtered_cards[ri])
            .map(|(p, _)| p)
            .unwrap_or(0);
        let first = remaining.remove(first_pos);
        let mut order = vec![first];
        let mut mask = 1u64 << first;
        let mut cur_rows = filtered_cards[first] as f64;

        while !remaining.is_empty() {
            let mut best_pos = 0usize;
            let mut best_c = f64::INFINITY;
            let mut best_out = cur_rows;
            for (pos, &cand) in remaining.iter().enumerate() {
                let (c, out_r) = step_cost_and_out(mask, cur_rows, cand);
                if c < best_c {
                    best_c = c;
                    best_out = out_r;
                    best_pos = pos;
                }
            }
            let chosen = remaining.remove(best_pos);
            order.push(chosen);
            if chosen < 64 {
                mask |= 1u64 << chosen;
            }
            cur_rows = best_out;
        }
        order
    }
}

pub(crate) fn hash_row_keys(vals: &[Value], idxs: &[usize]) -> Option<u64> {
    if idxs.len() == 1 {
        return hash_value(&vals[idxs[0]]);
    }
    let mut acc = 0x517c_c1b7_2722_0a95u64;
    for &i in idxs {
        let h = hash_value(&vals[i])?;
        acc = acc.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ h;
        acc ^= acc >> 30;
    }
    Some(acc)
}

fn execute_select(
    db: &mut Database,
    sel: &SelectStmt,
) -> Result<(Vec<String>, Vec<Vec<Value>>, String)> {
    let empty = VirtualTables::new();
    execute_select_with_ctes(db, sel, &empty)
}

fn execute_select_with_ctes(
    db: &mut Database,
    sel: &SelectStmt,
    outer_ctes: &VirtualTables,
) -> Result<(Vec<String>, Vec<Vec<Value>>, String)> {
    // Rows of CTEs and subqueries, which stay until this SELECT returns.
    let mut held = db.memory().hold();
    held.add("The WITH clause", || outer_ctes.values().map(|(_, r)| value_rows_bytes(r)).sum())?;

    // 1. Materialize any CTEs (`WITH ...`) in order (reject duplicate CTE names)
    let mut ctes = outer_ctes.clone();
    let mut local_cte_names: HashSet<String> = HashSet::new();
    let mut plan_notes = Vec::new();
    for cte in &sel.ctes {
        let lower = cte.name.to_ascii_lowercase();
        if !local_cte_names.insert(lower.clone()) {
            return Err(Error::Sql(format!("Duplicate CTE name '{}'", cte.name)));
        }
        let (cols, rows, _) = execute_select_with_ctes(db, &cte.query, &ctes)?;
        plan_notes.push(format!("CTE '{}' ({} rows)", cte.name, rows.len()));
        held.add(&format!("CTE '{}'", cte.name), || value_rows_bytes(&rows))?;
        ctes.insert(lower, (cols, rows));
    }

    // Resolve any `IN (SELECT ...)` subqueries across WHERE, HAVING, JOIN ON, GROUP BY, ORDER BY, and SELECT items
    let mut sel_eff = sel.clone();
    sel_eff.where_clause = match &sel.where_clause {
        Some(w) => Some(resolve_subqueries_in_expr(db, w, &ctes)?),
        None => None,
    };
    sel_eff.having = match &sel.having {
        Some(h) => Some(resolve_subqueries_in_expr(db, h, &ctes)?),
        None => None,
    };
    for join in &mut sel_eff.joins {
        join.on = resolve_subqueries_in_expr(db, &join.on, &ctes)?;
    }
    for item in &mut sel_eff.items {
        if let SelectItem::Expr { expr, .. } = item {
            *expr = resolve_subqueries_in_expr(db, expr, &ctes)?;
        }
    }
    for g in &mut sel_eff.group_by {
        *g = resolve_subqueries_in_expr(db, g, &ctes)?;
    }
    for (o, _) in &mut sel_eff.order_by {
        *o = resolve_subqueries_in_expr(db, o, &ctes)?;
    }
    // With a wildcard, the columns are known once the tables are.
    let columns = sel_eff.items.iter().map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr.clone()),
        SelectItem::Wildcard(_) => None,
    });
    let columns: Option<Vec<Expr>> = columns.collect();
    if let Some(columns) = &columns {
        resolve_column_numbers(&mut sel_eff, columns)?;
    }

    // 2. Check if base FROM is a real physical table (enables fast paths: COUNT(*), Vectorized GROUP BY, Index/Bloom/ZM!)
    let physical_table = match &sel_eff.from.factor {
        TableFactor::Table(name) if !ctes.contains_key(&name.to_ascii_lowercase()) => {
            let idx = db
                .find_table_idx(name)
                .ok_or_else(|| Error::Schema(format!("No such table: '{}'", name)))?;
            Some(db.catalog.tables[idx].clone())
        }
        _ => None,
    };
    let physical_base: Option<&TableSchema> = physical_table.as_ref().map(|t| &t.schema);

    // Fast path A: SELECT COUNT(*) FROM physical_table
    if let Some(base_schema) = physical_base {
        let base_alias = sel_eff.from.alias.as_deref().unwrap_or(&base_schema.name);
        if sel_eff.joins.is_empty()
            && sel_eff.where_clause.is_none()
            && sel_eff.group_by.is_empty()
            && sel_eff.having.is_none()
            && sel_eff.items.len() == 1
        {
            if let SelectItem::Expr {
                expr: Expr::Aggregate(AggFunc::CountStar),
                alias,
            } = &sel_eff.items[0]
            {
                let col = alias.clone().unwrap_or_else(|| "COUNT(*)".into());
                // Validate ORDER BY expressions upfront so `SELECT COUNT(*) FROM t ORDER BY bogus` errors.
                let es = EvalSchema::from_single(base_alias, base_schema).with_now(db.stmt_now());
                for (oexpr, _) in &sel_eff.order_by {
                    let sub = substitute_select_aliases(oexpr, &sel_eff.items, &es, true)?;
                    validate_where_columns(&sub, &es)?;
                }
                let count = db.count_rows(&base_schema.name)?;
                let plan = format!(
                    "FAST METADATA COUNT(*) on '{}' -> 0 pages scanned ({} rows)",
                    base_schema.name, count
                );
                let out_rows = if sel_eff.offset.unwrap_or(0) >= 1 || sel_eff.limit == Some(0) {
                    Vec::new()
                } else {
                    vec![vec![Value::Integer(count as i64)]]
                };
                return Ok((vec![col], out_rows, plan));
            }
        }

        // Fast path B: Vectorized Columnar Streaming GROUP BY!
        let has_agg = !sel_eff.group_by.is_empty()
            || sel_eff.having.is_some()
            || sel_eff.items.iter().any(|it| match it {
                SelectItem::Expr { expr, .. } => expr_contains_aggregate(expr),
                SelectItem::Wildcard(_) => false,
            });
        if has_agg && !sel_eff.distinct {
            if let Some(res) = try_vectorized_group_by(db, &sel_eff, base_schema, base_alias)? {
                return Ok(res);
            }
            if let Some(res) = try_aggregate(db, &sel_eff, base_schema, base_alias)? {
                return Ok(res);
            }
        }
        if !has_agg {
            if let Some(res) = try_top_rows(db, &sel_eff, base_schema, base_alias)? {
                return Ok(res);
            }
        }

        // Fast path C: Zero-Clone Paged Indexed Point Lookup (`SELECT cols FROM t WHERE idx_col = lit`)!
        if !has_agg
            && sel_eff.joins.is_empty()
            && !sel_eff.distinct
            && sel_eff.having.is_none()
            && sel_eff.order_by.is_empty()
            && sel_eff.offset.is_none()
            && !sel_eff
                .items
                .iter()
                .any(|it| matches!(it, SelectItem::Expr { expr: Expr::Window { .. }, .. }))
        {
            if let Some(Expr::Binary {
                left,
                op: BinOp::Eq,
                right,
            }) = &sel_eff.where_clause
            {
                let eq_target = match (left.as_ref(), right.as_ref()) {
                    (Expr::Column { table, name }, Expr::Literal(v))
                    | (Expr::Literal(v), Expr::Column { table, name })
                        if alias_matches(table, base_alias) =>
                    {
                        base_schema.col_index(name).map(|ci| (ci, v))
                    }
                    _ => None,
                };
                if let Some((filter_ci, target_val)) = eq_target {
                    let mut proj_cols: Vec<Option<usize>> = Vec::new();
                    let mut out_cols: Vec<String> = Vec::new();
                    let mut simple_proj = true;
                    for item in &sel_eff.items {
                        match item {
                            SelectItem::Wildcard(tbl_opt) => {
                                if !alias_matches(tbl_opt, base_alias) {
                                    simple_proj = false;
                                    break;
                                }
                                for (i, c) in base_schema.columns.iter().enumerate() {
                                    proj_cols.push(Some(i));
                                    out_cols.push(c.name.clone());
                                }
                            }
                            SelectItem::Expr {
                                expr: Expr::Column { table, name },
                                alias,
                            } => {
                                if !alias_matches(table, base_alias) {
                                    simple_proj = false;
                                    break;
                                }
                                if let Some(ci) = base_schema.col_index(name) {
                                    proj_cols.push(Some(ci));
                                    out_cols.push(alias.clone().unwrap_or_else(|| name.clone()));
                                } else if table.is_none() && name.eq_ignore_ascii_case("rowid") {
                                    proj_cols.push(None);
                                    out_cols.push(alias.clone().unwrap_or_else(|| "rowid".into()));
                                } else {
                                    simple_proj = false;
                                    break;
                                }
                            }
                            _ => {
                                simple_proj = false;
                                break;
                            }
                        }
                    }
                    if simple_proj {
                        if let Some((mut found_rows, m)) = db.fast_indexed_point_lookup(
                            &base_schema.name,
                            filter_ci,
                            target_val,
                            &proj_cols,
                        )? {
                            if let Some(lim) = sel_eff.limit {
                                found_rows.truncate(lim);
                            }
                            let plan = if !db.explain { String::new() } else { format!(
                                "FAST INDEXED POINT LOOKUP '{}' | total_pages={} | pruned: index={} zonemap={} | scanned={} (cache_hits={}, idx_blocks={}){}",
                                base_schema.name,
                                m.total_pages,
                                m.pruned_by_index,
                                m.pruned_by_zonemap,
                                m.pages_scanned,
                                m.cache_hits,
                                m.index_blocks_read,
                                m.index_used
                                    .as_ref()
                                    .map(|ix| format!(" | index='{}'", ix))
                                    .unwrap_or_default()
                            ) };
                            return Ok((out_cols, found_rows, plan));
                        }
                    }
                }
            }
        }
    }

    // 3. Load base table / CTE / FROM-subquery and execute JOINs.
    //    When leading INNER JOINs are present, use cost-based join reordering (Selinger DP +
    //    single-table predicate pushdown + smaller-side multi-column hash build).
    let inner_prefix_len = sel_eff
        .joins
        .iter()
        .take_while(|j| j.kind == JoinKind::Inner)
        .count();

    let mut remaining_where_override: Option<Option<Expr>> = None;
    let mut syntactic_alias_order: Vec<String> = Vec::new();
    let (mut eval_schema, mut rows): (EvalSchema, Vec<(Option<i64>, Vec<Value>)>);
    let mut rows_held = db.memory().hold();

    let has_aggregate = |item: &SelectItem| matches!(item, SelectItem::Expr { expr, .. } if expr_contains_aggregate(expr));
    let has_groups =
        !sel_eff.group_by.is_empty() || sel_eff.having.is_some() || sel_eff.items.iter().any(has_aggregate);
    if has_groups && inner_prefix_len == 0 && !sel_eff.joins.is_empty() {
        let found = match left_join_over_columns(db, &sel_eff, &ctes) {
            // The row path decides which statements fail, and with which message.
            Err(Error::Sql(_)) => None,
            found => found?,
        };
        if let Some((labels, rows, notes)) = found {
            plan_notes.extend(notes);
            plan_notes.push(columnar_note(&sel_eff, rows.len()));
            return Ok((labels, rows, plan_notes.join("\n  -> ")));
        }
    }

    let mut cached_trailing_virtual: HashMap<usize, (Vec<String>, Vec<Vec<Value>>)> = HashMap::new();
    if inner_prefix_len >= 1 {
        // Gather metadata for all relations (leading INNER JOIN block + trailing joins) so
        // unqualified column ambiguity checks match full query scope.
        let inner_count = 1 + inner_prefix_len;
        let mut all_refs: Vec<&TableRef> = Vec::with_capacity(1 + sel_eff.joins.len());
        all_refs.push(&sel_eff.from);
        for j in &sel_eff.joins {
            all_refs.push(&j.table);
        }

        let mut all_metas: Vec<RelMeta> = Vec::with_capacity(all_refs.len());
        let mut cached_virtual: Vec<Option<Vec<Vec<Value>>>> = vec![None; all_refs.len()];
        let mut seen_aliases: HashSet<String> = HashSet::new();

        for (ri, tref) in all_refs.iter().enumerate() {
            let (meta, vrows) = match &tref.factor {
                TableFactor::Subquery(sub) => {
                    let (scols, srows, _) = execute_select_with_ctes(db, sub, &ctes)?;
                    let alias = tref.alias.clone().unwrap_or_else(|| "_sub".into());
                    let m = RelMeta {
                        alias,
                        col_names: scols,
                        unique_cols: HashSet::new(),
                        base_row_count: srows.len(),
                        physical_table: None,
                        kept_cols: Vec::new(),
                    };
                    (m, Some(srows))
                }
                TableFactor::Table(tname) => {
                    let lower = tname.to_ascii_lowercase();
                    if let Some((ccols, crows)) = ctes.get(&lower) {
                        let alias = tref.alias.clone().unwrap_or_else(|| tname.clone());
                        let m = RelMeta {
                            alias,
                            col_names: ccols.clone(),
                            unique_cols: HashSet::new(),
                            base_row_count: crows.len(),
                            physical_table: None,
                            kept_cols: Vec::new(),
                        };
                        (m, Some(crows.clone()))
                    } else {
                        let rs = db
                            .table_schema(tname)
                            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", tname)))?
                            .clone();
                        let alias = tref.alias.clone().unwrap_or_else(|| rs.name.clone());
                        let kept_cols = join_columns(&sel_eff, &alias, &rs)?;
                        let columns = || kept_cols.iter().map(|&c| &rs.columns[c]);
                        let unique_cols: HashSet<usize> = columns()
                            .enumerate()
                            .filter(|(_, c)| c.primary_key || c.unique)
                            .map(|(i, _)| i)
                            .collect();
                        let base_row_count = db.count_rows(&rs.name)? as usize;
                        let m = RelMeta {
                            alias,
                            col_names: columns().map(|c| c.name.clone()).collect(),
                            unique_cols,
                            base_row_count,
                            physical_table: Some(rs.name.clone()),
                            kept_cols,
                        };
                        (m, None)
                    }
                }
            };
            if let Some(vrows) = &vrows {
                held.add(&format!("Subquery '{}'", meta.alias), || value_rows_bytes(vrows))?;
            }
            let alias_l = meta.alias.to_ascii_lowercase();
            if !seen_aliases.insert(alias_l) {
                return Err(Error::Sql(format!(
                    "Duplicate table alias '{}' in FROM/JOIN clause",
                    meta.alias
                )));
            }
            syntactic_alias_order.push(meta.alias.clone());
            all_metas.push(meta);
            cached_virtual[ri] = vrows;
        }

        for ri in inner_count..all_refs.len() {
            if let Some(vrows) = cached_virtual[ri].take() {
                cached_trailing_virtual.insert(ri - 1, (all_metas[ri].col_names.clone(), vrows));
            }
        }

        // Partition ON clauses of the leading INNER JOIN block + top-level WHERE conjuncts into:
        //   - single_filters[i]: pushed directly into relation i's scan (indexes/Bloom/zonemaps!)
        //   - join_conjuncts: multi-table inner predicates evaluated as soon as their tables join
        //   - post_where: predicates referencing trailing LEFT JOIN tables or unresolved columns
        let mut single_filters: Vec<Vec<Expr>> = vec![Vec::new(); inner_count];
        let mut join_conjuncts: Vec<(u64, Expr)> = Vec::new();
        let mut post_where: Vec<Expr> = Vec::new();

        for j in &sel_eff.joins[..inner_prefix_len] {
            let mut parts = Vec::new();
            split_and_conjuncts(&j.on, &mut parts);
            for p in parts {
                match expr_inner_rel_mask(p, &all_metas, inner_count) {
                    Some(mask) if mask.count_ones() == 1 => {
                        let ri = mask.trailing_zeros() as usize;
                        single_filters[ri].push(p.clone());
                    }
                    Some(mask) if mask != 0 => {
                        join_conjuncts.push((mask, p.clone()));
                    }
                    _ => post_where.push(p.clone()),
                }
            }
        }
        if let Some(ref w) = sel_eff.where_clause {
            let mut parts = Vec::new();
            split_and_conjuncts(w, &mut parts);
            for p in parts {
                match expr_inner_rel_mask(p, &all_metas, inner_count) {
                    Some(mask) if mask.count_ones() == 1 => {
                        let ri = mask.trailing_zeros() as usize;
                        single_filters[ri].push(p.clone());
                    }
                    Some(mask) if mask != 0 => {
                        join_conjuncts.push((mask, p.clone()));
                    }
                    _ => post_where.push(p.clone()),
                }
            }
        }

        // Extract equi-join edges for Selinger DP cost estimation
        let mut equi_edges: Vec<(usize, usize, usize, usize)> = Vec::new();
        for (_, expr) in &join_conjuncts {
            if let Expr::Binary {
                left,
                op: BinOp::Eq,
                right,
            } = expr
            {
                if let (
                    Expr::Column {
                        table: lt,
                        name: ln,
                    },
                    Expr::Column {
                        table: rt,
                        name: rn,
                    },
                ) = (left.as_ref(), right.as_ref())
                {
                    if let (Some((ra, ca)), Some((rb, cb))) = (
                        resolve_col_in_rels(lt.as_deref(), ln, &all_metas, inner_count),
                        resolve_col_in_rels(rt.as_deref(), rn, &all_metas, inner_count),
                    ) {
                        if ra != rb {
                            equi_edges.push((ra, ca, rb, cb));
                        }
                    }
                }
            }
        }

        // Load each relation in 0..inner_count with its pushed single-table filters!
        let mut rel_rows: Vec<Vec<Vec<Value>>> = Vec::with_capacity(inner_count);
        // Tables whose rows are read when the join gets to them.
        let mut rel_scans: Vec<Option<JoinScan>> = Vec::with_capacity(inner_count);
        let mut rel_held = db.memory().hold();
        for ri in 0..inner_count {
            let pushed = std::mem::take(&mut single_filters[ri]);
            let mut scan = None;
            let loaded: Vec<Vec<Value>> = if let Some(ref tbl_name) = all_metas[ri].physical_table {
                let schema = db
                    .table_schema(tbl_name)
                    .ok_or_else(|| Error::Schema(format!("No such table: '{}'", tbl_name)))?
                    .clone();
                let (alias, kept) = (&all_metas[ri].alias, &all_metas[ri].kept_cols);
                let sides = equi_edges.iter().flat_map(|&(ra, ca, rb, cb)| [(ra, ca), (rb, cb)]);
                let mut keys: Vec<usize> = sides.filter(|&(r, _)| r == ri).map(|(_, c)| c).collect();
                keys.sort_unstable();
                keys.dedup();
                let filter = combine_and_exprs(pushed.clone());
                scan = match JoinScan::new(db, &schema, alias, filter.as_ref(), kept, keys) {
                    // `scan_join_input` finds the condition that fails.
                    Err(Error::Sql(_)) => None,
                    found => found?,
                };
                let (sc, m) = match &scan {
                    Some(scan) => (Vec::new(), scan.metrics.clone()),
                    None => scan_join_input(db, &schema, alias, pushed, &mut post_where, kept, kept)?,
                };
                plan_notes.push(scan_note(&schema, alias, &m, scan.as_ref().map_or(sc.len(), |scan| scan.len)));
                let loaded: Vec<Vec<Value>> = sc.into_iter().map(|r| r.values).collect();
                rel_held.add(&format!("JOIN input '{}'", all_metas[ri].alias), || {
                    value_rows_bytes(&loaded)
                })?;
                loaded
            } else {
                let mut vrows = cached_virtual[ri].take().unwrap_or_default();
                if !pushed.is_empty() {
                    let es = EvalSchema::from_names(&all_metas[ri].alias, &all_metas[ri].col_names)
                        .with_now(db.stmt_now());
                    let mut failed = vec![false; pushed.len()];
                    vrows.retain(|r| keeps_or_fails(&pushed, &mut failed, &es, r));
                    post_where.extend(
                        pushed.into_iter().zip(failed).filter_map(|(c, failed)| failed.then_some(c)),
                    );
                }
                plan_notes.push(format!(
                    "SCAN VIRTUAL '{}' -> {} rows",
                    all_metas[ri].alias,
                    vrows.len()
                ));
                vrows
            };
            rel_rows.push(loaded);
            rel_scans.push(scan);
        }

        let filtered_cards: Vec<usize> = rel_rows
            .iter()
            .zip(&rel_scans)
            .map(|(rows, scan)| scan.as_ref().map_or(rows.len(), |scan| scan.len))
            .collect();
        let distinct = |ri: usize, col: usize| {
            distinct_keys(filtered_cards[ri], |row| match &rel_scans[ri] {
                Some(scan) => scan.key_hash(row, col),
                None => hash_value(&rel_rows[ri][row][col]),
            })
        };

        let edge_keys: Vec<f64> =
            db.pool.execute_each(&equi_edges, |&(ra, ca, rb, cb)| distinct(ra, ca).max(distinct(rb, cb)));
        let join_order = plan_inner_join_order(
            &all_metas[..inner_count],
            &filtered_cards,
            &equi_edges,
            &edge_keys,
        );
        let order_desc: Vec<String> = join_order
            .iter()
            .map(|&ri| format!("{}({})", all_metas[ri].alias, filtered_cards[ri]))
            .collect();
        plan_notes.push(format!(
            "COST-BASED JOIN ORDER [{}]",
            order_desc.join(" -> ")
        ));

        if has_groups && inner_count == all_metas.len() && post_where.is_empty() {
            let found =
                join_over_columns(db, &sel_eff, &all_metas, &join_order, &join_conjuncts, &rel_rows, &rel_scans)?;
            if let Some((labels, rows, notes)) = found {
                plan_notes.extend(notes);
                plan_notes.push(columnar_note(&sel_eff, rows.len()));
                return Ok((labels, rows, plan_notes.join("\n  -> ")));
            }
        }

        // Execute left-deep joins in optimal cost order with multi-column smaller-side hash joins
        let first_ri = join_order[0];
        eval_schema =
            EvalSchema::from_names(&all_metas[first_ri].alias, &all_metas[first_ri].col_names)
                .with_now(db.stmt_now());
        // Reads the rows of a relation. `partners` lets a `JoinScan` leave out rows, and so does the
        // relation of the next join if its filter removed half of it. Also returns how many pairs
        // are missing because of the next join.
        let mut load = |db: &Database,
                        ri: usize,
                        partners: Option<Partners>,
                        next: Option<usize>|
         -> Result<(Vec<Vec<Value>>, usize)> {
            let Some(scan) = rel_scans[ri].take() else {
                return Ok((std::mem::take(&mut rel_rows[ri]), 0));
            };
            let mut hashes_held = db.memory.hold();
            let next = next.and_then(|next| {
                let len = filtered_cards[next];
                let (own, other) = equi_edges.iter().find_map(|&(ra, ca, rb, cb)| match (ra, rb) {
                    _ if (ra, rb) == (ri, next) => Some((ca, cb)),
                    _ if (rb, ra) == (ri, next) => Some((cb, ca)),
                    _ => None,
                })?;
                if len > all_metas[next].base_row_count / 2 {
                    return None;
                }
                hashes_held.add("The keys of the next JOIN", || len * HASH_ENTRY_BYTES).ok()?;
                let hash = |row: usize| match &rel_scans[next] {
                    Some(scan) => scan.key_hash(row, other),
                    None => hash_value(&rel_rows[next][row][other]),
                };
                Some((own, (0..len).filter_map(hash).collect()))
            });
            let (rows, skipped) = scan.rows(db, partners, next)?;
            rel_held.add(&format!("JOIN input '{}'", all_metas[ri].alias), || value_rows_bytes(&rows))?;
            Ok((rows, skipped))
        };
        rows = load(db, first_ri, None, None)?
            .0
            .into_iter()
            .map(|v| (None, v))
            .collect();
        let mut active_mask: u64 = if first_ri < 64 { 1u64 << first_ri } else { 0 };
        let mut used_conjunct = vec![false; join_conjuncts.len()];
        // Pairs of the last join that are missing because this one removes them.
        let mut skipped = 0;

        for (step, &next_ri) in join_order.iter().enumerate().skip(1) {
            // The side to hash decides the order of the result, so it depends on all pairs.
            let left_len = rows.len() + std::mem::take(&mut skipped);
            let right_alias = all_metas[next_ri].alias.clone();
            let right_col_names = all_metas[next_ri].col_names.clone();
            let right_len = filtered_cards[next_ri];
            let left_width = eval_schema.cols.len();
            let right_width = right_col_names.len();
            eval_schema.extend(&right_alias, &right_col_names);

            if next_ri < 64 {
                active_mask |= 1u64 << next_ri;
            }

            let (equi_pairs, residuals) =
                take_join_conjuncts(&join_conjuncts, &mut used_conjunct, active_mask, &eval_schema, left_width);

            let mut failed = vec![false; residuals.len()];
            let mut joined = HeldRows::new(db.memory());
            let mut hash_held = db.memory().hold();
            if !equi_pairs.is_empty() {
                hash_held.add("The JOIN hash table", || {
                    right_len.min(left_len) * HASH_ENTRY_BYTES
                })?;
                let l_idxs: Vec<usize> = equi_pairs.iter().map(|&(l, _)| l).collect();
                let r_idxs: Vec<usize> = equi_pairs.iter().map(|&(_, r)| r).collect();
                let build_right = right_len <= left_len;
                plan_notes.push(format!(
                    "HASH Inner JOIN '{}' (build={}, left={}, right={})",
                    right_alias,
                    if build_right { "right" } else { "left" },
                    left_len,
                    right_len
                ));

                // Rows that no pair can keep leave before the join. The side to hash stays the one
                // with fewer rows before that, because it decides the order of the result.
                let implied = |side: std::ops::Range<usize>| -> Vec<Expr> {
                    let on_side = |e: &Expr| {
                        let mut names = Vec::new();
                        collect_col_refs(e, &mut names);
                        !names.is_empty()
                            && names.iter().all(|(table, name)| {
                                eval_schema.resolve(*table, name).is_ok_and(|c| side.contains(&c))
                            })
                    };
                    residuals.iter().filter_map(|r| implied_by_or(r, &on_side)).collect()
                };
                let on_left = implied(0..left_width);
                let on_right = implied(left_width..left_width + right_width);
                // The join tests a condition that fails again.
                let mut ignored = vec![false; residuals.len()];
                if !on_left.is_empty() {
                    rows.retain(|(_, row)| keeps_or_fails(&on_left, &mut ignored, &eval_schema, row));
                }
                let right_schema =
                    EvalSchema::from_names(&right_alias, &right_col_names).with_now(db.stmt_now());
                let mut keep_right = |mut right_rows: Vec<Vec<Value>>| {
                    if !on_right.is_empty() {
                        right_rows.retain(|row| keeps_or_fails(&on_right, &mut ignored, &right_schema, row));
                    }
                    right_rows
                };

                if build_right {
                    let right_rows = keep_right(load(db, next_ri, None, None)?.0);
                    let mut ht: HashMap<u64, Vec<usize>> = HashMap::with_capacity(right_rows.len());
                    for (ri, rrow) in right_rows.iter().enumerate() {
                        if let Some(h) = hash_row_keys(rrow, &r_idxs) {
                            ht.entry(h).or_default().push(ri);
                        }
                    }
                    joined = join_in_parts(db, &rows, &mut failed, |(_, lvals), joined, failed| {
                        if let Some(h) = hash_row_keys(lvals, &l_idxs) {
                            if let Some(bucket) = ht.get(&h) {
                                for &ri in bucket {
                                    let rrow = &right_rows[ri];
                                    if equi_pairs
                                        .iter()
                                        .all(|&(li, ri_col)| lvals[li].sql_cmp(&rrow[ri_col]).is_eq())
                                    {
                                        let mut combined =
                                            Vec::with_capacity(left_width + right_width);
                                        combined.extend_from_slice(lvals);
                                        combined.extend_from_slice(rrow);
                                        if keeps_or_fails(&residuals, failed, &eval_schema, &combined) {
                                            joined.push(combined)?;
                                        }
                                    }
                                }
                            }
                        }
                        Ok(())
                    })?;
                } else {
                    let mut ht: HashMap<u64, Vec<usize>> = HashMap::with_capacity(rows.len());
                    for (li_pos, (_, lvals)) in rows.iter().enumerate() {
                        if let Some(h) = hash_row_keys(lvals, &l_idxs) {
                            ht.entry(h).or_default().push(li_pos);
                        }
                    }
                    // A condition over both sides may remove some of the missing pairs too.
                    let next = join_order.get(step + 1).copied().filter(|_| residuals.is_empty());
                    let right_rows;
                    (right_rows, skipped) = load(db, next_ri, Some((&ht, &r_idxs)), next)?;
                    let right_rows = keep_right(right_rows);
                    joined = join_in_parts(db, &right_rows, &mut failed, |rrow, joined, failed| {
                        if let Some(h) = hash_row_keys(rrow, &r_idxs) {
                            if let Some(bucket) = ht.get(&h) {
                                for &li_pos in bucket {
                                    let lvals = &rows[li_pos].1;
                                    if equi_pairs
                                        .iter()
                                        .all(|&(li, ri_col)| lvals[li].sql_cmp(&rrow[ri_col]).is_eq())
                                    {
                                        let mut combined =
                                            Vec::with_capacity(left_width + right_width);
                                        combined.extend_from_slice(lvals);
                                        combined.extend_from_slice(rrow);
                                        if keeps_or_fails(&residuals, failed, &eval_schema, &combined) {
                                            joined.push(combined)?;
                                        }
                                    }
                                }
                            }
                        }
                        Ok(())
                    })?;
                }
            } else {
                plan_notes.push(format!(
                    "NESTED-LOOP Inner JOIN '{}' (left={}, right={})",
                    right_alias,
                    rows.len(),
                    right_len
                ));
                let right_rows = load(db, next_ri, None, None)?.0;
                for (_, lvals) in rows {
                    for rrow in &right_rows {
                        let mut combined = Vec::with_capacity(left_width + right_width);
                        combined.extend_from_slice(&lvals);
                        combined.extend_from_slice(rrow);
                        if keeps_or_fails(&residuals, &mut failed, &eval_schema, &combined) {
                            joined.push(combined)?;
                        }
                    }
                }
            }
            rows = joined.rows;
            rows_held = joined.held;
            post_where
                .extend(residuals.into_iter().zip(failed).filter_map(|(c, failed)| failed.then_some(c)));
        }
        remaining_where_override = Some(combine_and_exprs(post_where));
    } else {
        // Single-table query or starts immediately with LEFT JOIN
        let (es, base_rows) = match &sel_eff.from.factor {
            TableFactor::Subquery(sub) => {
                let (scols, srows, _) = execute_select_with_ctes(db, sub, &ctes)?;
                let alias = sel_eff.from.alias.as_deref().unwrap_or("_sub");
                plan_notes.push(format!("SUBQUERY '{}' ({} rows)", alias, srows.len()));
                (
                    EvalSchema::from_names(alias, &scols).with_now(db.stmt_now()),
                    srows.into_iter().map(|v| (None, v)).collect(),
                )
            }
            TableFactor::Table(name) => {
                let lower = name.to_ascii_lowercase();
                if let Some((ccols, crows)) = ctes.get(&lower) {
                    let alias = sel_eff.from.alias.as_deref().unwrap_or(name);
                    plan_notes.push(format!("SCAN CTE '{}' ({} rows)", name, crows.len()));
                    (
                        EvalSchema::from_names(alias, ccols).with_now(db.stmt_now()),
                        crows.iter().cloned().map(|v| (None, v)).collect(),
                    )
                } else {
                    let base_schema = physical_base.unwrap();
                    let alias = sel_eff.from.alias.as_deref().unwrap_or(&base_schema.name);
                    let mut es = EvalSchema::from_single(alias, base_schema).with_now(db.stmt_now());
                    let scanned = if sel_eff.joins.is_empty() {
                        let mut needed = vec![false; base_schema.columns.len()];
                        let mut all_cols = false;
                        for item in &sel_eff.items {
                            match item {
                                SelectItem::Wildcard(_) => all_cols = true,
                                SelectItem::Expr { expr, .. } => {
                                    collect_expr_columns(expr, base_schema, &mut needed)?;
                                }
                            }
                        }
                        if let Some(ref w) = sel_eff.where_clause {
                            collect_expr_columns(w, base_schema, &mut needed)?;
                        }
                        for g in &sel_eff.group_by {
                            collect_expr_columns(g, base_schema, &mut needed)?;
                        }
                        if let Some(ref h) = sel_eff.having {
                            collect_expr_columns(h, base_schema, &mut needed)?;
                        }
                        for (o, _) in &sel_eff.order_by {
                            collect_expr_columns(o, base_schema, &mut needed)?;
                        }
                        let proj = if all_cols {
                            None
                        } else {
                            Some(needed.as_slice())
                        };
                        if let Some(ref w) = sel_eff.where_clause {
                            validate_where_columns(w, &es)?;
                        }
                        let (sc, m) = db.scan_filtered_with_alias(
                            &base_schema.name,
                            Some(alias),
                            sel_eff.where_clause.as_ref(),
                            proj,
                        )?;
                        let parallel_note = if m.parallel_workers > 1 {
                            format!(" | PARALLEL (workers={})", m.parallel_workers)
                        } else {
                            String::new()
                        };
                        plan_notes.push(format!(
                            "SCAN '{}'{} | total_pages={} | pruned: index={} zonemap={} bloom={} | scanned={} (cache_hits={}, idx_blocks={}){}",
                            base_schema.name,
                            parallel_note,
                            m.total_pages,
                            m.pruned_by_index,
                            m.pruned_by_zonemap,
                            m.pruned_by_bloom,
                            m.pages_scanned,
                            m.cache_hits,
                            m.index_blocks_read,
                            m.index_used
                                .as_ref()
                                .map(|ix| format!(" | index='{}'", ix))
                                .unwrap_or_default()
                        ));
                        sc
                    } else {
                        // Leading LEFT JOIN: safely push single-table WHERE conjuncts that ONLY
                        // reference the preserved left table so indexes, Bloom filters, and zone maps work!
                        let mut push_parts: Vec<Expr> = Vec::new();
                        let mut rem_parts: Vec<Expr> = Vec::new();
                        if let Some(ref w) = sel_eff.where_clause {
                            let mut parts = Vec::new();
                            split_and_conjuncts(w, &mut parts);
                            for p in parts {
                                let mut cols_ref = Vec::new();
                                collect_col_refs(p, &mut cols_ref);
                                let only_left = !cols_ref.is_empty()
                                    && cols_ref.iter().all(|(t, c)| {
                                        if let Some(tbl) = t {
                                            tbl.eq_ignore_ascii_case(alias)
                                                && base_schema.col_index(c).is_some()
                                        } else {
                                            base_schema.col_index(c).is_some()
                                                && !sel_eff.joins.iter().any(|j| match &j.table.factor {
                                                    TableFactor::Table(tn) => db
                                                        .table_schema(tn)
                                                        .is_some_and(|rs| rs.col_index(c).is_some()),
                                                    _ => true,
                                                })
                                        }
                                    });
                                if only_left {
                                    push_parts.push(p.clone());
                                } else {
                                    rem_parts.push(p.clone());
                                }
                            }
                        }
                        let keep = join_columns(&sel_eff, alias, base_schema)?;
                        let (sc, m) =
                            scan_join_input(db, base_schema, alias, push_parts, &mut rem_parts, &keep, &keep)?;
                        remaining_where_override = Some(combine_and_exprs(rem_parts));
                        es.cols = keep.iter().map(|&c| std::mem::take(&mut es.cols[c])).collect();
                        plan_notes.push(format!(
                            "SCAN '{}' | total_pages={} | scanned={} (cache_hits={})",
                            base_schema.name, m.total_pages, m.pages_scanned, m.cache_hits
                        ));
                        sc
                    };
                    (
                        es,
                        scanned
                            .into_iter()
                            .map(|r| (Some(r.rowid), r.values))
                            .collect(),
                    )
                }
            }
        };
        eval_schema = es;
        rows = base_rows;
        rows_held.add("The input rows", || rows.iter().map(|(_, v)| 40 + values_bytes(v)).sum())?;
    }

    // The WHERE conditions, and whether they still wait for a join that has all their columns.
    let where_clause = remaining_where_override.as_ref().unwrap_or(&sel_eff.where_clause).clone();
    let mut where_parts = Vec::new();
    if let Some(w) = &where_clause {
        split_and_conjuncts(w, &mut where_parts);
    }
    let mut waiting = vec![true; where_parts.len()];
    let mut passed = vec![false; where_parts.len()];
    let mut to_validate = 0;

    // 4. Execute any remaining JOINs starting at the first LEFT JOIN (preserves LEFT JOIN semantics)
    for (j_off, join) in sel_eff.joins[inner_prefix_len..].iter().enumerate() {
        let j_idx = inner_prefix_len + j_off;
        let mut on_parts: Vec<Expr> = Vec::new();
        let mut parts = Vec::new();
        split_and_conjuncts(&join.on, &mut parts);
        let (right_alias, right_col_names, right_rows): (String, Vec<String>, Vec<Vec<Value>>) =
            match &join.table.factor {
                TableFactor::Subquery(sub) => {
                    let a = join.table.alias.clone().unwrap_or_else(|| "_sub".into());
                    if let Some((scols, cached_rows)) = cached_trailing_virtual.remove(&j_idx) {
                        (a, scols, cached_rows)
                    } else {
                        let (scols, srows, _) = execute_select_with_ctes(db, sub, &ctes)?;
                        (a, scols, srows)
                    }
                }
                TableFactor::Table(tname) => {
                    let lower = tname.to_ascii_lowercase();
                    if let Some((ccols, crows)) = ctes.get(&lower) {
                        let a = join.table.alias.clone().unwrap_or_else(|| tname.clone());
                        (a, ccols.clone(), crows.clone())
                    } else {
                        let rs = db
                            .table_schema(tname)
                            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", tname)))?
                            .clone();
                        let a = join.table.alias.clone().unwrap_or_else(|| rs.name.clone());
                        let keep = join_columns(&sel_eff, &a, &rs)?;
                        let cnames = keep.iter().map(|&c| rs.columns[c].name.clone()).collect();
                        // Conditions that only read this table remove its rows before the join.
                        // An ambiguous name ends in an error below.
                        let pushed;
                        (pushed, on_parts) =
                            parts.drain(..).cloned().partition(|p| canonical(p, &rs, &a).is_some());
                        // A column that only those conditions name stays unread.
                        let read = if pushed.is_empty() || pushed.iter().any(|p| may_fail(p, &rs)) {
                            keep.clone()
                        } else {
                            let mut rest = sel_eff.clone();
                            rest.joins[j_idx].on = combine_and_exprs(on_parts.clone())
                                .unwrap_or(Expr::Literal(Value::Integer(1)));
                            join_columns(&rest, &a, &rs)?
                        };
                        let (rrows, _) =
                            scan_join_input(db, &rs, &a, pushed, &mut on_parts, &keep, &read)?;
                        let rrows = rrows.into_iter().map(|r| r.values).collect();
                        (a, cnames, rrows)
                    }
                }
            };

        let mut right_held = db.memory().hold();
        right_held.add(&format!("JOIN input '{}'", right_alias), || {
            value_rows_bytes(&right_rows) + right_rows.len() * HASH_ENTRY_BYTES
        })?;
        let right_width = right_col_names.len();
        let left_width = eval_schema.cols.len();
        if eval_schema.has_alias(&right_alias) {
            return Err(Error::Sql(format!(
                "Duplicate table alias '{}' in FROM/JOIN clause",
                right_alias
            )));
        }
        eval_schema.extend(&right_alias, &right_col_names);
        // Validate JOIN ON columns upfront even if left or right side has 0 rows!
        validate_where_columns(&join.on, &eval_schema)?;

        // ON must not fail for a row that WHERE removes. A condition that fails here runs again
        // after the joins.
        for (i, part) in where_parts.iter().enumerate() {
            let mut names = Vec::new();
            collect_col_refs(part, &mut names);
            let on_left = !names.is_empty()
                && names.iter().all(|(table, name)| {
                    eval_schema.resolve(*table, name).is_ok_and(|c| c < left_width)
                });
            if on_left && std::mem::take(&mut waiting[i]) {
                let before = rows.len();
                let mut failed = [false];
                rows.retain(|(_, row)| {
                    keeps_or_fails(std::slice::from_ref(*part), &mut failed, &eval_schema, row)
                });
                passed[i] = !failed[0];
                if rows.len() < before {
                    to_validate = to_validate.max(i + 1);
                }
            }
        }

        // Extract all AND-connected equi-join key pairs + residual ON predicates so multi-column
        // LEFT/INNER joins and `ON a.id = b.id AND b.flag = 1` still use Hash Join!
        on_parts.extend(parts.into_iter().cloned());
        let mut equi_pairs: Vec<(usize, usize)> = Vec::new();
        let mut residual_on: Vec<Expr> = Vec::new();
        for part in on_parts {
            let mut matched_eq = None;
            if let Expr::Binary {
                left,
                op: BinOp::Eq,
                right,
            } = &part
            {
                if let (
                    Expr::Column {
                        table: lt,
                        name: ln,
                    },
                    Expr::Column {
                        table: rt,
                        name: rn,
                    },
                ) = (left.as_ref(), right.as_ref())
                {
                    let li = eval_schema.resolve(lt.as_deref(), ln).ok();
                    let ri = eval_schema.resolve(rt.as_deref(), rn).ok();
                    matched_eq = match (li, ri) {
                        (Some(a), Some(b)) if a < left_width && b >= left_width => {
                            Some((a, b - left_width))
                        }
                        (Some(a), Some(b)) if b < left_width && a >= left_width => {
                            Some((b, a - left_width))
                        }
                        _ => None,
                    };
                }
            }
            if let Some(pair) = matched_eq {
                equi_pairs.push(pair);
            } else {
                residual_on.push(part);
            }
        }

        let residual_on = combine_and_exprs(residual_on);
        let mut joined = HeldRows::new(db.memory());
        if !equi_pairs.is_empty() {
            plan_notes.push(format!(
                "HASH {:?} JOIN '{}' ({} right rows, {} key(s))",
                join.kind,
                right_alias,
                right_rows.len(),
                equi_pairs.len()
            ));
            let hash_row_keys = |row: &[Value], idxs: &[usize]| -> Option<u64> {
                if idxs.len() == 1 {
                    return hash_value(&row[idxs[0]]);
                }
                let mut acc = 0x517c_c1b7_2722_0a95u64;
                for &ci in idxs {
                    let h = hash_value(&row[ci])?;
                    acc = crate::index::splitmix64(acc ^ h.wrapping_mul(0x9e37_79b9_7f4a_7c15));
                }
                Some(acc)
            };
            let l_idxs: Vec<usize> = equi_pairs.iter().map(|&(l, _)| l).collect();
            let r_idxs: Vec<usize> = equi_pairs.iter().map(|&(_, r)| r).collect();
            let mut ht: HashMap<u64, Vec<usize>> = HashMap::with_capacity(right_rows.len());
            for (ri, rrow) in right_rows.iter().enumerate() {
                if let Some(h) = hash_row_keys(rrow, &r_idxs) {
                    ht.entry(h).or_default().push(ri);
                }
            }
            joined = join_in_parts(db, &rows, &mut [], |(_, lvals), joined, _| {
                let mut matched_any = false;
                if let Some(h) = hash_row_keys(lvals, &l_idxs) {
                    if let Some(bucket) = ht.get(&h) {
                        for &ri in bucket {
                            let rrow = &right_rows[ri];
                            if equi_pairs
                                .iter()
                                .all(|&(li, r_i)| lvals[li].sql_cmp(&rrow[r_i]) == Ordering::Equal)
                            {
                                let mut combined = Vec::with_capacity(left_width + right_width);
                                combined.extend_from_slice(lvals);
                                combined.extend_from_slice(rrow);
                                let ok = match &residual_on {
                                    Some(on) => keeps_row(on, &eval_schema, &combined, None)?,
                                    None => true,
                                };
                                if ok {
                                    joined.push(combined)?;
                                    matched_any = true;
                                }
                            }
                        }
                    }
                }
                if !matched_any && join.kind == JoinKind::Left {
                    let mut combined = Vec::with_capacity(left_width + right_width);
                    combined.extend_from_slice(lvals);
                    combined.resize(left_width + right_width, Value::Null);
                    joined.push(combined)?;
                }
                Ok(())
            })?;
        } else {
            plan_notes.push(format!(
                "NESTED-LOOP {:?} JOIN '{}' ({} right rows)",
                join.kind,
                right_alias,
                right_rows.len()
            ));
            for (_, lvals) in rows {
                let mut matched_any = false;
                for rrow in &right_rows {
                    let mut combined = Vec::with_capacity(left_width + right_width);
                    combined.extend_from_slice(&lvals);
                    combined.extend_from_slice(rrow);
                    if residual_on.as_ref().map_or(Ok(true), |on| keeps_row(on, &eval_schema, &combined, None))? {
                        joined.push(combined)?;
                        matched_any = true;
                    }
                }
                if !matched_any && join.kind == JoinKind::Left {
                    let mut combined = Vec::with_capacity(left_width + right_width);
                    combined.extend_from_slice(&lvals);
                    combined.resize(left_width + right_width, Value::Null);
                    joined.push(combined)?;
                }
            }
        }
        rows = joined.rows;
        rows_held = joined.held;
    }

    // The removed rows do not hide a name that a later table makes ambiguous.
    for part in &where_parts[..to_validate] {
        validate_where_columns(part, &eval_schema)?;
    }
    if passed.contains(&true) {
        let again = where_parts.iter().zip(passed).filter(|(part, passed)| {
            !passed || validate_where_columns(part, &eval_schema).is_err()
        });
        remaining_where_override = Some(combine_and_exprs(again.map(|(part, _)| (*part).clone()).collect()));
    }

    // 5. Apply any remaining WHERE conjuncts not already pushed into single-table/join scans
    let effective_post_where = match remaining_where_override {
        Some(opt) => opt,
        None => {
            if !sel_eff.joins.is_empty() || physical_base.is_none() {
                sel_eff.where_clause.clone()
            } else {
                None
            }
        }
    };
    if let Some(ref w) = effective_post_where {
        let mut filtered = Vec::with_capacity(rows.len());
        for (rid, vals) in rows {
            if keeps_row(w, &eval_schema, &vals, rid)? {
                filtered.push((rid, vals));
            }
        }
        rows = filtered;
    }

    // Preserve syntactic FROM/JOIN column order for `SELECT *` even when joins were reordered.
    let wildcard_indices: Vec<usize> = if syntactic_alias_order.is_empty() {
        (0..eval_schema.cols.len()).collect()
    } else {
        let mut order = Vec::with_capacity(eval_schema.cols.len());
        let mut included = vec![false; eval_schema.cols.len()];
        for alias in &syntactic_alias_order {
            for (i, (ta, _)) in eval_schema.cols.iter().enumerate() {
                if !included[i] && ta.eq_ignore_ascii_case(alias) {
                    order.push(i);
                    included[i] = true;
                }
            }
        }
        for (i, &inc) in included.iter().enumerate() {
            if !inc {
                order.push(i);
            }
        }
        order
    };

    if columns.is_none() {
        let column = |i: usize| {
            let (table, name) = &eval_schema.cols[i];
            Expr::Column { table: Some(table.clone()), name: name.clone() }
        };
        let mut columns = Vec::new();
        for item in &sel_eff.items {
            match item {
                SelectItem::Wildcard(None) => columns.extend(wildcard_indices.iter().map(|&i| column(i))),
                SelectItem::Wildcard(Some(table)) => columns.extend(
                    (0..eval_schema.cols.len())
                        .filter(|&i| eval_schema.cols[i].0.eq_ignore_ascii_case(table))
                        .map(column),
                ),
                SelectItem::Expr { expr, .. } => columns.push(expr.clone()),
            }
        }
        resolve_column_numbers(&mut sel_eff, &columns)?;
    }

    // GROUP BY may name a SELECT alias (`SELECT TIME_BUCKET('1m', ts) AS b ... GROUP BY b`).
    // Real columns win over aliases, matching SQLite.
    if !sel_eff.group_by.is_empty() {
        let items = sel_eff.items.clone();
        for g in &mut sel_eff.group_by {
            *g = substitute_select_aliases(g, &items, &eval_schema, false)?;
            if expr_contains_aggregate(g) {
                return Err(Error::Sql(
                    "Aggregate functions are not allowed in GROUP BY".into(),
                ));
            }
        }
    }

    let has_agg = !sel_eff.group_by.is_empty()
        || sel_eff.having.is_some()
        || sel_eff.items.iter().any(|it| match it {
            SelectItem::Expr { expr, .. } => expr_contains_aggregate(expr),
            SelectItem::Wildcard(_) => false,
        });

    let mut out_cols = Vec::new();
    let mut out_names: Vec<ColumnName> = Vec::new();
    for item in &sel_eff.items {
        match item {
            SelectItem::Wildcard(None) => {
                for &wi in &wildcard_indices {
                    out_cols.push(eval_schema.cols[wi].1.clone());
                    out_names.push(Some((&eval_schema.cols[wi].1, true)));
                }
            }
            SelectItem::Wildcard(Some(tbl)) => {
                let mut matched_any = false;
                for (ta, cn) in &eval_schema.cols {
                    if ta.eq_ignore_ascii_case(tbl) {
                        out_cols.push(cn.clone());
                        out_names.push(Some((cn, true)));
                        matched_any = true;
                    }
                }
                if !matched_any {
                    return Err(Error::Sql(format!(
                        "Unknown table alias '{}' in '{}.*'",
                        tbl, tbl
                    )));
                }
            }
            SelectItem::Expr { expr, alias } => {
                out_cols.push(alias.clone().unwrap_or_else(|| default_expr_label(expr)));
                out_names.push(item_name(expr, alias));
            }
        }
    }
    enum OrderKey {
        Output(usize),
        Expr(Expr),
    }
    // Fails for unknown and ambiguous columns, even if no row matches.
    let order_keys = |items: &[SelectItem], prefer_alias| -> Result<Vec<OrderKey>> {
        let key = |(term, _): &(Expr, bool)| {
            let named = || named_column(term, out_names.iter().copied());
            if let Some(column) = numbered_column(term).or_else(named) {
                return Ok(OrderKey::Output(column));
            }
            let expr = substitute_select_aliases(term, items, &eval_schema, prefer_alias)?;
            validate_where_columns(&expr, &eval_schema)?;
            Ok(OrderKey::Expr(expr))
        };
        sel_eff.order_by.iter().map(key).collect()
    };

    let mut out_rows: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
    let mut out_held = db.memory().hold();
    // DISTINCT keeps a second copy of each row in a hash table.
    let out_bytes = |proj: &[Value], keys: &[Value]| {
        let row = values_bytes(proj);
        let distinct = if sel_eff.distinct { row + HASH_ENTRY_BYTES } else { 0 };
        std::mem::size_of::<(Vec<Value>, Vec<Value>)>() + row + values_bytes(keys) + distinct
    };

    if has_agg {
        plan_notes.push(format!("HASH AGGREGATE (group_by={})", sel_eff.group_by.len()));
        // The rows of each group, in the order of their first rows.
        let mut groups: Vec<Vec<Vec<Value>>> = Vec::new();
        // Row handles, which grow by doubling.
        rows_held.add("GROUP BY", || rows.len() * 2 * std::mem::size_of::<Vec<Value>>())?;

        if sel_eff.group_by.is_empty() {
            groups.push(rows.into_iter().map(|(_, v)| v).collect());
        } else {
            let columns: Option<Vec<usize>> = sel_eff
                .group_by
                .iter()
                .map(|g| match g {
                    Expr::Column { table, name } => eval_schema.resolve(table.as_deref(), name).ok(),
                    _ => None,
                })
                .collect();
            if let Some(columns) = columns {
                // The first row of a group holds its key.
                let mut numbers: HashMap<u64, Vec<usize>> = HashMap::new();
                for (_, vals) in rows {
                    let hash = columns.iter().fold(0, |acc, &c| {
                        splitmix64(acc ^ hash_value(&vals[c]).unwrap_or(1))
                    });
                    let same = numbers.entry(hash).or_default();
                    let found = same.iter().copied().find(|&n| {
                        columns.iter().all(|&c| groups[n][0][c].sql_cmp(&vals[c]).is_eq())
                    });
                    match found {
                        Some(n) => groups[n].push(vals),
                        None => {
                            rows_held.add("GROUP BY", || HASH_ENTRY_BYTES)?;
                            same.push(groups.len());
                            groups.push(vec![vals]);
                        }
                    }
                }
            } else {
                let mut numbers: HashMap<GroupKey, usize> = HashMap::new();
                for (rid, vals) in rows {
                    let mut gvals = Vec::with_capacity(sel_eff.group_by.len());
                    for gexpr in &sel_eff.group_by {
                        gvals.push(eval_expr_ctx(gexpr, &eval_schema, Some(&vals), rid, None)?);
                    }
                    let k = GroupKey(gvals);
                    match numbers.get(&k) {
                        Some(&n) => groups[n].push(vals),
                        None => {
                            rows_held.add("GROUP BY", || values_bytes(&k.0) + HASH_ENTRY_BYTES)?;
                            numbers.insert(k, groups.len());
                            groups.push(vec![vals]);
                        }
                    }
                }
            }
        }
        // A DISTINCT aggregate collects the values of one group at a time.
        rows_held.add("GROUP BY", || {
            groups.iter().map(Vec::len).max().unwrap_or(0) * HASH_ENTRY_BYTES
        })?;

        let alias_items = items_over_groups(&sel_eff.items, &sel_eff.group_by, &eval_schema)?;
        let having_resolved = sel_eff
            .having
            .as_ref()
            .map(|h| substitute_select_aliases(h, &alias_items, &eval_schema, true))
            .transpose()?;
        // Validate SELECT, GROUP BY, HAVING, and ORDER BY column references even when 0 rows match.
        for item in &sel_eff.items {
            if let SelectItem::Expr { expr, .. } = item {
                validate_where_columns(expr, &eval_schema)?;
            }
        }
        for gexpr in &sel_eff.group_by {
            validate_where_columns(gexpr, &eval_schema)?;
        }
        if let Some(ref h) = having_resolved {
            validate_where_columns(h, &eval_schema)?;
        }
        let order_keys = order_keys(&alias_items, true)?;

        for g_rows in &groups {
            let rep_row = g_rows.first().map(|v| v.as_slice());
            if let Some(ref h) = having_resolved {
                if value_to_bool(eval_expr_ctx(h, &eval_schema, rep_row, None, Some(g_rows))?)?
                    != Some(true)
                {
                    continue;
                }
            }
            let mut proj = Vec::with_capacity(out_cols.len());
            for item in &sel_eff.items {
                match item {
                    SelectItem::Wildcard(None) => {
                        if let Some(r) = rep_row {
                            for &wi in &wildcard_indices {
                                proj.push(r[wi].clone());
                            }
                        } else {
                            proj.resize(proj.len() + wildcard_indices.len(), Value::Null);
                        }
                    }
                    SelectItem::Wildcard(Some(tbl)) => {
                        if let Some(r) = rep_row {
                            for (i, (ta, _)) in eval_schema.cols.iter().enumerate() {
                                if ta.eq_ignore_ascii_case(tbl) {
                                    proj.push(r[i].clone());
                                }
                            }
                        } else {
                            for (ta, _) in &eval_schema.cols {
                                if ta.eq_ignore_ascii_case(tbl) {
                                    proj.push(Value::Null);
                                }
                            }
                        }
                    }
                    SelectItem::Expr { expr, .. } => {
                        proj.push(eval_expr_ctx(
                            expr,
                            &eval_schema,
                            rep_row,
                            None,
                            Some(g_rows),
                        )?);
                    }
                }
            }
            let mut skeys = Vec::with_capacity(order_keys.len());
            for key in &order_keys {
                skeys.push(match key {
                    OrderKey::Output(column) => proj[*column].clone(),
                    OrderKey::Expr(expr) => eval_expr_ctx(expr, &eval_schema, rep_row, None, Some(g_rows))?,
                });
            }
            out_held.add("The query result", || out_bytes(&proj, &skeys))?;
            out_rows.push((proj, skeys));
        }
    } else {
        // Validate SELECT and ORDER BY column references upfront even when 0 rows match.
        for item in &sel_eff.items {
            if let SelectItem::Expr { expr, .. } = item {
                validate_where_columns(expr, &eval_schema)?;
            }
        }
        let order_keys = order_keys(&sel_eff.items, false)?;

        // Pre-compute any Window Function columns across `rows`
        let mut win_cols: HashMap<usize, Vec<Value>> = HashMap::new();
        for (item_idx, item) in sel_eff.items.iter().enumerate() {
            if let SelectItem::Expr {
                expr: Expr::Window { func, over },
                ..
            } = item
            {
                // Partition keys, sort keys and results. The keys are usually columns of the row.
                rows_held.add("The window function", || {
                    rows.iter().map(|(_, v)| values_bytes(v) + HASH_ENTRY_BYTES).sum()
                })?;
                let col_vals = eval_window_column(func, over, &eval_schema, &rows)?;
                win_cols.insert(item_idx, col_vals);
            }
        }
        if !win_cols.is_empty() {
            plan_notes.push(format!("WINDOW ({} funcs)", win_cols.len()));
        }

        for (r_idx, (rid, vals)) in rows.iter().enumerate() {
            let mut proj = Vec::with_capacity(out_cols.len());
            for (item_idx, item) in sel_eff.items.iter().enumerate() {
                match item {
                    SelectItem::Wildcard(None) => {
                        for &wi in &wildcard_indices {
                            proj.push(vals[wi].clone());
                        }
                    }
                    SelectItem::Wildcard(Some(tbl)) => {
                        for (i, (ta, _)) in eval_schema.cols.iter().enumerate() {
                            if ta.eq_ignore_ascii_case(tbl) {
                                proj.push(vals[i].clone());
                            }
                        }
                    }
                    SelectItem::Expr { expr, .. } => {
                        if let Some(wvals) = win_cols.get(&item_idx) {
                            proj.push(wvals[r_idx].clone());
                        } else {
                            proj.push(eval_expr_ctx(expr, &eval_schema, Some(vals), *rid, None)?);
                        }
                    }
                }
            }
            let mut skeys = Vec::with_capacity(order_keys.len());
            for key in &order_keys {
                skeys.push(match key {
                    OrderKey::Output(column) => proj[*column].clone(),
                    OrderKey::Expr(expr) => eval_expr_ctx(expr, &eval_schema, Some(vals), *rid, None)?,
                });
            }
            out_held.add("The query result", || out_bytes(&proj, &skeys))?;
            out_rows.push((proj, skeys));
        }
    }

    if sel_eff.distinct {
        let mut seen: HashSet<GroupKey> = HashSet::new();
        out_rows.retain(|(proj, _)| seen.insert(GroupKey(proj.clone())));
    }

    let dirs: Vec<bool> = sel_eff.order_by.iter().map(|(_, asc)| *asc).collect();
    let out_rows = sort_and_limit(out_rows, &sel_eff, |a, b| {
        for (i, &asc) in dirs.iter().enumerate() {
            let o = a.1[i].sql_cmp(&b.1[i]);
            if o != Ordering::Equal {
                return if asc { o } else { o.reverse() };
            }
        }
        Ordering::Equal
    });
    let final_rows: Vec<Vec<Value>> = out_rows.into_iter().map(|(p, _)| p).collect();

    plan_notes.push(format!("OUTPUT -> {} rows", final_rows.len()));
    Ok((out_cols, final_rows, plan_notes.join("\n  -> ")))
}

pub fn execute_statement(db: &mut Database, stmt: Statement) -> Result<QueryResult> {
    let prev_now = db.set_stmt_now(Some(std::time::SystemTime::now()));
    let outer_bytes = db.memory().begin_statement();
    let res = execute_statement_inner(db, stmt);
    db.memory().end_statement(outer_bytes);
    db.set_stmt_now(prev_now);
    res
}

fn execute_statement_inner(db: &mut Database, stmt: Statement) -> Result<QueryResult> {
    match stmt {
        Statement::CreateTable {
            if_not_exists,
            name,
            columns,
            cluster_by,
            check_constraints,
            foreign_keys,
        } => {
            if if_not_exists && db.table_schema(&name).is_some() {
                return Ok(QueryResult::Message(format!(
                    "Table '{}' already exists.",
                    name
                )));
            }
            db.create_table_full(&name, columns, cluster_by, check_constraints, foreign_keys)?;
            Ok(QueryResult::Message(format!("Created table '{}'.", name)))
        }
        Statement::AlterClusterBy { table, cluster_by } => {
            db.set_cluster_by(&table, cluster_by.clone())?;
            Ok(QueryResult::Message(format!(
                "Set CLUSTER BY ({}) on '{}'. Run VACUUM to re-cluster existing pages.",
                cluster_by.join(", "),
                table
            )))
        }
        Statement::AlterAddColumn {
            table,
            column,
            check_constraints,
            foreign_keys,
        } => {
            let cname = column.name.clone();
            db.add_column_with_constraints(&table, column, check_constraints, foreign_keys)?;
            Ok(QueryResult::Message(format!(
                "Added column '{}' to '{}'.",
                cname, table
            )))
        }
        Statement::AlterDropColumn {
            table,
            column,
            if_exists,
        } => {
            let dropped = db.drop_column(&table, &column, if_exists)?;
            if dropped {
                Ok(QueryResult::Message(format!(
                    "Dropped column '{}' from '{}'.",
                    column, table
                )))
            } else {
                Ok(QueryResult::Message(format!(
                    "Column '{}' does not exist on '{}'.",
                    column, table
                )))
            }
        }
        Statement::AlterRenameColumn {
            table,
            old_name,
            new_name,
        } => {
            db.rename_column(&table, &old_name, &new_name)?;
            Ok(QueryResult::Message(format!(
                "Renamed column '{}' to '{}' on '{}'.",
                old_name, new_name, table
            )))
        }
        Statement::DropTable { if_exists, name } => {
            if if_exists && db.table_schema(&name).is_none() {
                return Ok(QueryResult::Message(format!(
                    "Table '{}' does not exist.",
                    name
                )));
            }
            db.drop_table(&name)?;
            Ok(QueryResult::Message(format!("Dropped table '{}'.", name)))
        }
        Statement::CreateIndex {
            if_not_exists,
            name,
            table,
            columns,
            desc,
            kind,
            unique,
        } => {
            let cols_display = columns.join(", ");
            db.create_index_full(&name, &table, columns, desc, kind, unique, if_not_exists)?;
            Ok(QueryResult::Message(format!(
                "Created index '{}' on {}({}).",
                name, table, cols_display
            )))
        }
        Statement::DropIndex { if_exists, name } => {
            db.drop_index(&name, if_exists)?;
            Ok(QueryResult::Message(format!("Dropped index '{}'.", name)))
        }
        Statement::Insert {
            table,
            columns,
            rows,
        } => {
            let schema = db
                .table_schema(&table)
                .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?
                .clone();

            let col_indices: Vec<usize> = if let Some(cols) = columns {
                let mut idxs = Vec::with_capacity(cols.len());
                let mut seen: HashSet<usize> = HashSet::with_capacity(cols.len());
                for c in cols {
                    let idx = schema
                        .col_index(&c)
                        .ok_or_else(|| Error::Schema(format!("Unknown column '{}'", c)))?;
                    if !seen.insert(idx) {
                        return Err(Error::Sql(format!(
                            "Duplicate column '{}' in INSERT column list",
                            c
                        )));
                    }
                    idxs.push(idx);
                }
                idxs
            } else {
                (0..schema.columns.len()).collect()
            };

            let empty_ctes = VirtualTables::new();
            let eval_schema = EvalSchema::from_single(&schema.name, &schema).with_now(db.stmt_now());
            let mut batch = Vec::with_capacity(rows.len());
            for expr_row in rows {
                if expr_row.len() != col_indices.len() {
                    return Err(Error::Sql(format!(
                        "INSERT column count mismatch: expected {}, got {}",
                        col_indices.len(),
                        expr_row.len()
                    )));
                }
                let mut full_vals: Vec<Value> = schema
                    .columns
                    .iter()
                    .map(|c| c.default_value.clone().unwrap_or(Value::Null))
                    .collect();
                for (val_expr, &c_idx) in expr_row.iter().zip(&col_indices) {
                    let resolved = resolve_subqueries_in_expr(db, val_expr, &empty_ctes)?;
                    full_vals[c_idx] = eval_expr_ctx(&resolved, &eval_schema, None, None, None)?;
                }
                batch.push(full_vals);
            }
            let inserted = db.insert_batch(&table, batch)?;
            Ok(QueryResult::Affected(inserted))
        }
        Statement::InsertSelect {
            table,
            columns,
            query,
        } => {
            let schema = db
                .table_schema(&table)
                .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?
                .clone();
            let col_indices: Vec<usize> = match columns {
                Some(cols) => {
                    let mut idxs = Vec::with_capacity(cols.len());
                    let mut seen: HashSet<usize> = HashSet::with_capacity(cols.len());
                    for c in cols {
                        let idx = schema
                            .col_index(&c)
                            .ok_or_else(|| Error::Schema(format!("Unknown column '{}'", c)))?;
                        if !seen.insert(idx) {
                            return Err(Error::Sql(format!(
                                "Duplicate column '{}' in INSERT column list",
                                c
                            )));
                        }
                        idxs.push(idx);
                    }
                    idxs
                }
                None => (0..schema.columns.len()).collect(),
            };
            // The SELECT runs to completion before the first insert, so
            // `INSERT INTO t SELECT ... FROM t` reads a fixed snapshot and cannot loop.
            let (sel_cols, sel_rows, _) = execute_select(db, &query)?;
            if sel_cols.len() != col_indices.len() {
                return Err(Error::Sql(format!(
                    "INSERT column count mismatch: expected {}, SELECT returns {}",
                    col_indices.len(),
                    sel_cols.len()
                )));
            }
            let mut held = db.memory().hold();
            held.add("INSERT ... SELECT", || 2 * value_rows_bytes(&sel_rows))?;
            let defaults: Vec<Value> = schema
                .columns
                .iter()
                .map(|c| c.default_value.clone().unwrap_or(Value::Null))
                .collect();
            let mut batch = Vec::with_capacity(sel_rows.len());
            for row in sel_rows {
                let mut full_vals = defaults.clone();
                for (v, &c_idx) in row.into_iter().zip(&col_indices) {
                    full_vals[c_idx] = v;
                }
                batch.push(full_vals);
            }
            let inserted = db.insert_batch(&table, batch)?;
            Ok(QueryResult::Affected(inserted))
        }
        Statement::Select(sel) => {
            let (columns, rows, _) = execute_select(db, &sel)?;
            Ok(QueryResult::Rows { columns, rows })
        }
        Statement::Explain(sel) => {
            db.explain = true;
            let res = execute_select(db, &sel);
            db.explain = false;
            let (_, _, plan) = res?;
            Ok(QueryResult::Message(format!("QUERY PLAN:\n  -> {}", plan)))
        }
        Statement::Update {
            table,
            assignments,
            where_clause,
        } => {
            let schema = db
                .table_schema(&table)
                .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?
                .clone();
            let es = EvalSchema::from_single(&schema.name, &schema);
            let empty_ctes = VirtualTables::new();
            let mut seen_cols: HashSet<String> = HashSet::with_capacity(assignments.len());
            let mut resolved_assigns = Vec::with_capacity(assignments.len());
            for (col, expr) in assignments {
                let lower = col.to_ascii_lowercase();
                if !seen_cols.insert(lower) {
                    return Err(Error::Sql(format!(
                        "Duplicate column '{}' in UPDATE SET clause",
                        col
                    )));
                }
                let re = resolve_subqueries_in_expr(db, &expr, &empty_ctes)?;
                validate_where_columns(&re, &es)?;
                resolved_assigns.push((col, re));
            }
            let resolved_where = match where_clause {
                Some(w) => {
                    let rw = resolve_subqueries_in_expr(db, &w, &empty_ctes)?;
                    validate_where_columns(&rw, &es)?;
                    Some(rw)
                }
                None => None,
            };
            let count = db.update_where(&table, &resolved_assigns, resolved_where.as_ref())?;
            Ok(QueryResult::Affected(count))
        }
        Statement::Delete {
            table,
            where_clause,
        } => {
            let schema = db
                .table_schema(&table)
                .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?
                .clone();
            let es = EvalSchema::from_single(&schema.name, &schema);
            let empty_ctes = VirtualTables::new();
            let resolved_where = match where_clause {
                Some(w) => {
                    let rw = resolve_subqueries_in_expr(db, &w, &empty_ctes)?;
                    validate_where_columns(&rw, &es)?;
                    Some(rw)
                }
                None => None,
            };
            let count = db.delete_where(&table, resolved_where.as_ref())?;
            Ok(QueryResult::Affected(count))
        }
        Statement::Begin => {
            db.begin()?;
            Ok(QueryResult::Message("Transaction started.".into()))
        }
        Statement::Commit => {
            db.commit()?;
            Ok(QueryResult::Message("Transaction committed.".into()))
        }
        Statement::Rollback => {
            db.rollback()?;
            Ok(QueryResult::Message("Transaction rolled back.".into()))
        }
        Statement::Savepoint { name } => {
            db.savepoint(&name)?;
            Ok(QueryResult::Message(format!(
                "Savepoint '{}' created.",
                name
            )))
        }
        Statement::ReleaseSavepoint { name } => {
            db.release_savepoint(&name)?;
            Ok(QueryResult::Message(format!(
                "Savepoint '{}' released.",
                name
            )))
        }
        Statement::RollbackToSavepoint { name } => {
            db.rollback_to_savepoint(&name)?;
            Ok(QueryResult::Message(format!(
                "Rolled back to savepoint '{}'.",
                name
            )))
        }
        Statement::Vacuum { table_sort } => {
            if let Some((tbl, cols)) = table_sort {
                db.set_cluster_by(&tbl, cols)?;
            }
            db.vacuum()?;
            Ok(QueryResult::Message("Database vacuumed.".into()))
        }
        Statement::Checkpoint => {
            db.checkpoint()?;
            Ok(QueryResult::Message("Checkpoint complete.".into()))
        }
        Statement::Backup { path } => {
            db.backup_to(&path)?;
            Ok(QueryResult::Message(format!(
                "Backed up database to '{}'.",
                path
            )))
        }
        Statement::PragmaStats => {
            let stats = db.stats()?;
            Ok(QueryResult::Message(stats.format_report()))
        }
        Statement::PragmaSet { key, value } => {
            let k = key.to_ascii_lowercase();
            match k.as_str() {
                "foreign_keys" => {
                    let on = matches!(
                        value.to_ascii_lowercase().as_str(),
                        "on" | "1" | "true" | "yes"
                    );
                    db.set_foreign_keys_enabled(on);
                    Ok(QueryResult::Message(format!(
                        "foreign_keys = {}",
                        if on { "ON" } else { "OFF" }
                    )))
                }
                "threads" | "max_parallel_workers" | "max_parallel_workers_per_gather" => {
                    let n: usize = value.parse().map_err(|_| {
                        Error::Sql(format!("Invalid integer for {}: '{}'", key, value))
                    })?;
                    db.set_parallel_workers(n);
                    Ok(QueryResult::Message(format!(
                        "parallel_workers = {}",
                        db.parallel_workers()
                    )))
                }
                "memory_limit" => {
                    db.set_memory_limit(parse_limit(&value)?);
                    Ok(QueryResult::Message(format!(
                        "memory_limit = {}",
                        db.memory_limit().unwrap_or(0)
                    )))
                }
                _ => Err(Error::Sql(format!("Unknown PRAGMA/SET option '{}'", key))),
            }
        }
        Statement::PragmaGet(key) => {
            let k = key.to_ascii_lowercase();
            match k.as_str() {
                "foreign_keys" => Ok(QueryResult::Rows {
                    columns: vec!["foreign_keys".into()],
                    rows: vec![vec![Value::Integer(if db.foreign_keys_enabled() {
                        1
                    } else {
                        0
                    })]],
                }),
                "threads" | "max_parallel_workers" | "max_parallel_workers_per_gather" => {
                    Ok(QueryResult::Rows {
                        columns: vec!["parallel_workers".into()],
                        rows: vec![vec![Value::Integer(db.parallel_workers() as i64)]],
                    })
                }
                "memory_limit" => Ok(QueryResult::Rows {
                    columns: vec!["memory_limit".into()],
                    rows: vec![vec![Value::Integer(db.memory_limit().unwrap_or(0) as i64)]],
                }),
                "format_version" => Ok(QueryResult::Rows {
                    columns: vec!["format_version".into()],
                    rows: vec![vec![Value::Integer(db.format_version() as i64)]],
                }),
                _ => Err(Error::Sql(format!("Unknown PRAGMA '{}'", key))),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_finds_a_part_at_every_place_of_a_block() {
        let plain = |text: &[u8], part: &[u8]| {
            (part.len()..=text.len()).find(|&end| text[end - part.len()..end].eq_ignore_ascii_case(part))
        };
        // '@' and '`', '[' and '{' differ in the bit of the case, and are no letters.
        let parts = ["", "k", "@", "Kq", "k[z", "ß", "日K", "kilobyteskilobytes", "kilobytes-kilobytes-kilobytes-KQ"];
        for part in parts {
            let middle = part.len() / 2;
            let (upper, lower) = (part.to_ascii_uppercase(), part.to_ascii_lowercase());
            let case_bit: Vec<u8> = part.bytes().map(|b| b ^ 0x20).collect();
            // Right at both ends and wrong between them.
            let mut wrong = part.as_bytes().to_vec();
            if part.len() > 2 {
                wrong[middle] = b'~';
            }
            for len in [0, 1, 15, 16, 17, 31, 32, 33, 50] {
                for fill in ["x", "K", "é"] {
                    let text = &fill.repeat(len).into_bytes()[..len];
                    assert_eq!(find_ascii_case(text, part.as_bytes()), plain(text, part.as_bytes()), "{part:?} in {len} {fill:?}");
                    for at in 0..(len + 1).saturating_sub(part.len()) {
                        for put in [upper.as_bytes(), lower.as_bytes(), &case_bit, &wrong] {
                            let mut text = text.to_vec();
                            text[at..at + put.len()].copy_from_slice(put);
                            let found = find_ascii_case(&text, part.as_bytes());
                            assert_eq!(found, plain(&text, part.as_bytes()), "{put:?} at {at} of {len} {fill:?}");
                        }
                    }
                }
            }
        }
        for at in 0..40 {
            let text = format!("{}日本KILO{}", "é".repeat(at), "ü".repeat(40 - at));
            assert!(sql_like(&text, "%本kilo%") && sql_like(&text, "%é%kilo%ü%") == (at > 0), "{text}");
            assert!(!sql_like(&text, "%kilo%本%") && !sql_like(&text, "%É%"), "{text}");
        }
    }
}
