//! The rows of a SQL dump's table, split into columns: the values of its INSERT statements (a
//! row per parenthesised tuple) or the lines of its COPY block, named by its CREATE TABLE (or by
//! the INSERT's or COPY's column list). One pass over the table's own statements, so a preview
//! stops after its first rows and an export streams; nothing is executed.

use std::io::{self, Write};

use super::{classify, clean_head, Dialect, Dump, Stmt, Words};
use crate::jobs::{CancelToken, Progress};
use crate::lines::LineReader;
use crate::text::TextBuf;

/// A statement's start kept to tell what it is; a CREATE TABLE is kept whole up to this.
const KEEP: usize = 1 << 20;

/// A value of a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cell {
    Null,
    /// A quoted string without its quotes and escapes, or a COPY field.
    Text(String),
    /// Anything else as written: a number, `TRUE`, `0x1F`, `X'1F'`, a function call.
    Raw(String),
}

impl Cell {
    /// As text; NULL is empty.
    pub fn as_str(&self) -> &str {
        match self {
            Cell::Null => "",
            Cell::Text(s) | Cell::Raw(s) => s,
        }
    }
}

/// What a column's type says about its values, for JSON.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    Number,
    Bool,
    #[default]
    Other,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Between statements.
    Idle,
    /// A statement's start, kept in `head`.
    Head,
    /// To the end of a statement of no interest.
    Skip,
    /// An INSERT's tuples.
    Values,
    /// After `COPY … FROM stdin;`, until the line ends.
    CopyNext,
    /// The lines of a COPY block.
    Copy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lex {
    Code,
    Quote(u8),
    Block,
    Dollar,
}

/// Where the INSERT tuple parser is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Val {
    /// Between tuples.
    Between,
    /// In a tuple, between or in unquoted values.
    Cell,
    /// In a quoted string; `esc`: backslash escapes.
    Str { q: u8, esc: bool },
    /// In parentheses inside a value (a function call), kept as written.
    Nested { depth: u32, quote: Option<u8> },
}

struct Parser<'a> {
    dialect: Dialect,
    table: &'a str,
    mode: Mode,
    lex: Lex,
    exec: bool,
    dollar: Vec<u8>,
    delimiter: Vec<u8>,
    head: Vec<u8>,
    depth: i32,
    /// From the CREATE TABLE, and the ones in use (an INSERT's or COPY's list).
    created: Vec<Column>,
    columns: Vec<Column>,
    val: Val,
    /// A backslash at the end of a line inside a string: it escapes the line break.
    escaped: bool,
    cells: Vec<Cell>,
    raw: Vec<u8>,
    prefix: Vec<u8>,
    text: Option<Vec<u8>>,
    nested_esc: bool,
    copy: Vec<u8>,
    /// A COPY line is being read.
    copy_open: bool,
    rows: u64,
    stop: bool,
}

/// Unescapes a COPY field (`\N` is NULL).
fn copy_cell(f: &[u8]) -> Cell {
    if f == b"\\N" {
        return Cell::Null;
    }
    let mut out = Vec::with_capacity(f.len());
    let mut i = 0;
    while i < f.len() {
        let c = f[i];
        if c != b'\\' || i + 1 == f.len() {
            out.push(c);
            i += 1;
            continue;
        }
        let e = f[i + 1];
        i += 2;
        match e {
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(11),
            b'0'..=b'7' => {
                let mut v = (e - b'0') as u32;
                for _ in 0..2 {
                    match f.get(i) {
                        Some(&d @ b'0'..=b'7') => {
                            v = v * 8 + (d - b'0') as u32;
                            i += 1;
                        }
                        _ => break,
                    }
                }
                out.push(v as u8);
            }
            b'x' => {
                let mut v = 0u32;
                let s = i;
                while i < f.len() && i < s + 2 && f[i].is_ascii_hexdigit() {
                    v = v * 16 + (f[i] as char).to_digit(16).unwrap_or(0);
                    i += 1;
                }
                if i == s {
                    out.push(b'x');
                } else {
                    out.push(v as u8);
                }
            }
            other => out.push(other),
        }
    }
    Cell::Text(String::from_utf8_lossy(&out).into_owned())
}

/// The character a backslash escape in a MySQL string (or a PostgreSQL `E'…'`) stands for.
fn unescape(e: u8) -> &'static [u8] {
    match e {
        b'0' => b"\0",
        b'b' => b"\x08",
        b'n' => b"\n",
        b'r' => b"\r",
        b't' => b"\t",
        b'Z' => b"\x1a",
        // MySQL keeps the backslash of `\%` and `\_` (LIKE patterns).
        b'%' => b"\\%",
        b'_' => b"\\_",
        _ => b"",
    }
}

/// Text from bytes, without copying them when they are UTF-8.
fn owned(b: Vec<u8>) -> String {
    String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

/// The names in a parenthesised list at `w`'s position (`(a, "b", `c`)`).
fn name_list(w: &mut Words) -> Vec<String> {
    let mut out = Vec::new();
    if !w.next_is(b'(') {
        return out;
    }
    w.i += 1;
    while let Some(n) = w.name() {
        out.push(n);
        if !w.next_is(b',') {
            break;
        }
        w.i += 1;
    }
    out
}

/// The column list of an INSERT or COPY statement's start.
fn listed_columns(head: &[u8]) -> Vec<String> {
    let head = clean_head(head);
    let mut w = Words::new(&head);
    match w.word().as_deref() {
        Some("COPY") => {}
        Some("INSERT") | Some("REPLACE") => {
            if !w.find("INTO") {
                return Vec::new();
            }
        }
        _ => return Vec::new(),
    }
    if w.name().is_none() {
        return Vec::new();
    }
    name_list(&mut w)
}

/// The kind of a column's type (its first word).
fn kind_of(t: &str) -> Kind {
    match t {
        "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "MEDIUMINT" | "INT2" | "INT4"
        | "INT8" | "DECIMAL" | "NUMERIC" | "DEC" | "REAL" | "DOUBLE" | "FLOAT" | "FLOAT4"
        | "FLOAT8" | "SERIAL" | "BIGSERIAL" | "SMALLSERIAL" => Kind::Number,
        "BOOLEAN" | "BOOL" => Kind::Bool,
        _ => Kind::Other,
    }
}

/// The columns of a CREATE TABLE statement (kept whole, without MySQL's version comments).
fn created_columns(stmt: &[u8]) -> Vec<Column> {
    // The body: from the first parenthesis outside quotes to the one that closes it.
    let (mut i, mut q, mut start) = (0, None, None);
    let mut depth = 0;
    let mut defs: Vec<&[u8]> = Vec::new();
    let mut from = 0;
    while i < stmt.len() {
        let c = stmt[i];
        match q {
            Some(x) if c == x => q = None,
            Some(_) => {}
            None => match c {
                b'\'' | b'"' | b'`' => q = Some(c),
                b'(' => {
                    depth += 1;
                    if depth == 1 && start.is_none() {
                        start = Some(i + 1);
                        from = i + 1;
                    }
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 && start.is_some() {
                        defs.push(&stmt[from..i]);
                        break;
                    }
                }
                b',' if depth == 1 => {
                    defs.push(&stmt[from..i]);
                    from = i + 1;
                }
                _ => {}
            },
        }
        i += 1;
    }
    let mut out = Vec::new();
    for d in defs {
        let mut w = Words::new(d);
        let save = w.i;
        if let Some(first) = w.word() {
            if matches!(
                first.as_str(),
                "PRIMARY"
                    | "KEY"
                    | "UNIQUE"
                    | "INDEX"
                    | "CONSTRAINT"
                    | "FOREIGN"
                    | "CHECK"
                    | "FULLTEXT"
                    | "SPATIAL"
                    | "EXCLUDE"
                    | "LIKE"
                    | "PERIOD"
            ) {
                continue;
            }
        }
        w.i = save;
        let Some(name) = w.name() else { continue };
        let kind = w.word().map_or(Kind::Other, |t| kind_of(&t));
        out.push(Column { name, kind });
    }
    out
}

impl<'a> Parser<'a> {
    fn new(dialect: Dialect, table: &'a str) -> Self {
        Parser {
            dialect,
            table,
            mode: Mode::Idle,
            lex: Lex::Code,
            exec: false,
            dollar: Vec::new(),
            delimiter: b";".to_vec(),
            head: Vec::new(),
            depth: 0,
            created: Vec::new(),
            columns: Vec::new(),
            val: Val::Between,
            escaped: false,
            cells: Vec::new(),
            raw: Vec::new(),
            prefix: Vec::new(),
            text: None,
            nested_esc: false,
            copy: Vec::new(),
            copy_open: false,
            rows: 0,
            stop: false,
        }
    }

    /// The table's statement `head` is, if it is this table's.
    fn ours(&self) -> Option<Stmt> {
        let s = classify(&self.head);
        let mine = matches!(&s, Stmt::Table { name, .. } if name == self.table);
        mine.then_some(s)
    }

    /// `names` with the CREATE TABLE's kinds.
    fn use_columns(&mut self, names: Vec<String>) {
        self.columns = if names.is_empty() {
            self.created.clone()
        } else {
            names
                .into_iter()
                .map(|name| {
                    let kind = self
                        .created
                        .iter()
                        .find(|c| c.name == name)
                        .map_or(Kind::Other, |c| c.kind);
                    Column { name, kind }
                })
                .collect()
        };
    }

    fn emit(&mut self, row: &mut impl FnMut(&[Column], &[Cell]) -> bool) {
        self.rows += 1;
        if !row(&self.columns, &self.cells) {
            self.stop = true;
        }
        self.cells.clear();
    }

    /// A line break between two lines.
    fn line_break(&mut self, row: &mut impl FnMut(&[Column], &[Cell]) -> bool) {
        match self.mode {
            Mode::CopyNext => {
                self.mode = Mode::Copy;
                self.copy.clear();
                self.copy_open = true;
            }
            Mode::Copy => self.end_copy_line(row),
            Mode::Values => match self.val {
                Val::Str { .. } => {
                    self.escaped = false;
                    if let Some(t) = self.text.as_mut() {
                        t.push(b'\n');
                    }
                }
                Val::Nested { .. } => self.raw.push(b'\n'),
                Val::Cell if !self.raw.is_empty() => self.raw.push(b' '),
                _ => {}
            },
            Mode::Head => self.head.push(b' '),
            _ => {}
        }
    }

    fn end_copy_line(&mut self, row: &mut impl FnMut(&[Column], &[Cell]) -> bool) {
        if !self.copy_open {
            return;
        }
        if self.copy == b"\\." {
            self.mode = Mode::Idle;
            self.copy_open = false;
            return;
        }
        self.cells.clear();
        self.cells
            .extend(self.copy.split(|&c| c == b'\t').map(copy_cell));
        self.copy.clear();
        self.emit(row);
    }

    /// The statement ends here.
    fn finish(&mut self) {
        if self.mode == Mode::Head {
            match self.ours() {
                Some(Stmt::Table { create: true, .. }) => {
                    self.created = created_columns(&clean_head(&self.head));
                    self.columns = self.created.clone();
                }
                Some(Stmt::Table { copy: true, .. }) => {
                    let names = listed_columns(&self.head);
                    self.use_columns(names);
                    self.mode = Mode::CopyNext;
                    self.lex = Lex::Code;
                    return;
                }
                _ => {}
            }
        }
        self.mode = Mode::Idle;
        self.lex = Lex::Code;
    }

    /// After the word VALUES of this table's INSERT: its rows follow.
    fn at_values(&mut self) -> bool {
        let h = self.head.trim_ascii_end();
        if h.len() < 6 || !h[h.len() - 6..].eq_ignore_ascii_case(b"VALUES") {
            return false;
        }
        if h.len() > 6 && is_ident(h[h.len() - 7]) {
            return false;
        }
        match self.ours() {
            Some(Stmt::Table { insert: true, .. }) => {
                let names = listed_columns(&self.head);
                self.use_columns(names);
                self.mode = Mode::Values;
                self.val = Val::Between;
                true
            }
            _ => {
                self.mode = Mode::Skip;
                true
            }
        }
    }

    fn line(&mut self, l: &[u8], row: &mut impl FnMut(&[Column], &[Cell]) -> bool) {
        if self.mode == Mode::Copy {
            self.copy.extend_from_slice(l);
            return;
        }
        if self.mode == Mode::CopyNext {
            return;
        }
        if self.mode == Mode::Idle && self.lex == Lex::Code {
            let t = l.trim_ascii_start();
            // psql's backslash commands are a line each.
            if t.starts_with(b"\\") {
                return;
            }
            if t.len() >= 10 && t[..10].eq_ignore_ascii_case(b"DELIMITER ") {
                let d = t[10..].trim_ascii();
                if !d.is_empty() {
                    self.delimiter = d.to_vec();
                }
                return;
            }
        }
        let n = l.len();
        let mut i = 0;
        while i < n && !self.stop {
            if self.mode == Mode::Values {
                i = self.values(l, i, row);
                continue;
            }
            if matches!(self.mode, Mode::Copy | Mode::CopyNext) {
                return;
            }
            let keep = self.mode == Mode::Head && self.head.len() < KEEP;
            let b = l[i];
            match self.lex {
                Lex::Block => match memchr::memmem::find(&l[i..], b"*/") {
                    Some(k) => {
                        self.lex = Lex::Code;
                        i += k + 2;
                    }
                    None => i = n,
                },
                Lex::Dollar => match memchr::memmem::find(&l[i..], &self.dollar) {
                    Some(k) => {
                        if keep {
                            self.head
                                .extend_from_slice(&l[i..i + k + self.dollar.len()]);
                        }
                        i += k + self.dollar.len();
                        self.lex = Lex::Code;
                    }
                    None => {
                        if keep {
                            self.head.extend_from_slice(&l[i..]);
                        }
                        i = n;
                    }
                },
                Lex::Quote(q) => {
                    let escapes = self.dialect == Dialect::MySql && q != b'`';
                    let rest = &l[i..];
                    let hit = if escapes {
                        memchr::memchr2(q, b'\\', rest)
                    } else {
                        memchr::memchr(q, rest)
                    };
                    let next = match hit {
                        None => n,
                        Some(k) => {
                            let at = i + k;
                            if l[at] == b'\\' || l.get(at + 1) == Some(&q) {
                                (at + 2).min(n)
                            } else {
                                self.lex = Lex::Code;
                                at + 1
                            }
                        }
                    };
                    if keep {
                        self.head.extend_from_slice(&l[i..next]);
                    }
                    i = next;
                }
                Lex::Code => {
                    let next = l.get(i + 1).copied();
                    if b.is_ascii_whitespace() {
                        if self.mode == Mode::Head && self.depth == 0 && self.at_values() {
                            i += 1;
                            continue;
                        }
                        if keep && self.head.last() != Some(&b' ') {
                            self.head.push(b' ');
                        }
                        i += 1;
                        continue;
                    }
                    if b == b'-' && next == Some(b'-') {
                        return;
                    }
                    if b == b'/' && next == Some(b'*') && l.get(i + 2) != Some(&b'!') {
                        self.lex = Lex::Block;
                        i += 2;
                        continue;
                    }
                    if self.mode == Mode::Idle {
                        self.mode = Mode::Head;
                        self.head.clear();
                        self.depth = 0;
                    }
                    let keep = self.mode == Mode::Head && self.head.len() < KEEP;
                    if b == b'/' && next == Some(b'*') {
                        // MySQL's `/*!40101 `: what is inside runs.
                        self.exec = true;
                        i += 3;
                        while i < n && l[i].is_ascii_digit() {
                            i += 1;
                        }
                        continue;
                    }
                    if b == b'*' && self.exec && next == Some(b'/') {
                        self.exec = false;
                        i += 2;
                        continue;
                    }
                    if b == self.delimiter[0] && l[i..].starts_with(&self.delimiter) {
                        i += self.delimiter.len();
                        self.finish();
                        continue;
                    }
                    match b {
                        b'\'' | b'"' | b'`' => self.lex = Lex::Quote(b),
                        b'$' if self.dialect != Dialect::MySql => {
                            let tag = l[i + 1..]
                                .iter()
                                .take_while(|c| c.is_ascii_alphanumeric() || **c == b'_')
                                .count();
                            if l.get(i + 1 + tag) == Some(&b'$')
                                && !l.get(i + 1).is_some_and(u8::is_ascii_digit)
                            {
                                self.dollar = l[i..i + 2 + tag].to_vec();
                                self.lex = Lex::Dollar;
                                if keep {
                                    self.head.extend_from_slice(&self.dollar);
                                }
                                i += 2 + tag;
                                continue;
                            }
                        }
                        b'(' => {
                            if self.mode == Mode::Head && self.depth == 0 && self.at_values() {
                                // The '(' starts the first tuple.
                                continue;
                            }
                            self.depth += 1;
                        }
                        b')' => self.depth -= 1,
                        _ => {}
                    }
                    if keep {
                        self.head.push(b);
                    } else if self.mode == Mode::Head {
                        self.mode = Mode::Skip;
                    }
                    i += 1;
                }
            }
        }
    }

    /// The end of a value inside a tuple.
    fn end_cell(&mut self) {
        let mut raw = std::mem::take(&mut self.raw);
        while raw.last().is_some_and(u8::is_ascii_whitespace) {
            raw.pop();
        }
        let cell = match self.text.take() {
            Some(t) => {
                let p = std::mem::take(&mut self.prefix);
                let p = p.trim_ascii();
                if p.eq_ignore_ascii_case(b"x") || p.eq_ignore_ascii_case(b"b") {
                    Cell::Raw(format!(
                        "{}'{}'",
                        String::from_utf8_lossy(p),
                        String::from_utf8_lossy(&t)
                    ))
                } else {
                    Cell::Text(owned(t))
                }
            }
            None if raw.eq_ignore_ascii_case(b"NULL") => Cell::Null,
            None => Cell::Raw(owned(raw)),
        };
        self.prefix.clear();
        self.cells.push(cell);
    }

    /// Reads tuples from `l[i..]`; returns where it stopped.
    fn values(
        &mut self,
        l: &[u8],
        mut i: usize,
        row: &mut impl FnMut(&[Column], &[Cell]) -> bool,
    ) -> usize {
        let n = l.len();
        while i < n {
            let b = l[i];
            match self.val {
                Val::Between => {
                    if b.is_ascii_whitespace() || b == b',' {
                        i += 1;
                    } else if b == b'(' {
                        self.val = Val::Cell;
                        self.cells.clear();
                        self.raw.clear();
                        self.prefix.clear();
                        self.text = None;
                        i += 1;
                    } else if l[i..].starts_with(&self.delimiter) {
                        i += self.delimiter.len();
                        self.finish();
                        return i;
                    } else if b == b'-' && l.get(i + 1) == Some(&b'-') {
                        return n;
                    } else {
                        // ON DUPLICATE KEY UPDATE, RETURNING, ON CONFLICT: to the end.
                        self.mode = Mode::Skip;
                        return i;
                    }
                }
                Val::Cell => match b {
                    b'\'' | b'"' => {
                        let esc = self.dialect == Dialect::MySql || {
                            let p = self.raw.trim_ascii();
                            p.eq_ignore_ascii_case(b"e")
                        };
                        if self.text.is_none() {
                            self.prefix = std::mem::take(&mut self.raw);
                            self.text = Some(Vec::new());
                        }
                        self.val = Val::Str { q: b, esc };
                        i += 1;
                    }
                    b'(' => {
                        self.raw.push(b);
                        self.val = Val::Nested {
                            depth: 1,
                            quote: None,
                        };
                        i += 1;
                    }
                    b',' => {
                        self.end_cell();
                        i += 1;
                    }
                    b')' => {
                        self.end_cell();
                        self.val = Val::Between;
                        i += 1;
                        self.emit(row);
                        if self.stop {
                            return n;
                        }
                    }
                    _ if b.is_ascii_whitespace() => {
                        if !self.raw.is_empty() {
                            self.raw.push(b' ');
                        }
                        i += 1;
                    }
                    _ => {
                        // To the next character that means something here.
                        let run = l[i..]
                            .iter()
                            .position(|&c| {
                                matches!(c, b'\'' | b'"' | b'(' | b',' | b')')
                                    || c.is_ascii_whitespace()
                            })
                            .unwrap_or(n - i);
                        self.raw.extend_from_slice(&l[i..i + run]);
                        i += run;
                    }
                },
                Val::Str { q, esc } => {
                    let t = self.text.get_or_insert_with(Vec::new);
                    if self.escaped {
                        // The character after a backslash that ended the previous piece.
                        self.escaped = false;
                        let u = unescape(b);
                        if u.is_empty() {
                            t.push(b);
                        } else {
                            t.extend_from_slice(u);
                        }
                        i += 1;
                        continue;
                    }
                    let rest = &l[i..];
                    let hit = if esc {
                        memchr::memchr2(q, b'\\', rest)
                    } else {
                        memchr::memchr(q, rest)
                    };
                    match hit {
                        None => {
                            t.extend_from_slice(rest);
                            i = n;
                        }
                        Some(k) => {
                            let at = i + k;
                            t.extend_from_slice(&l[i..at]);
                            if l[at] == b'\\' {
                                match l.get(at + 1) {
                                    Some(&e) => {
                                        let u = unescape(e);
                                        if u.is_empty() {
                                            t.push(e);
                                        } else {
                                            t.extend_from_slice(u);
                                        }
                                        i = at + 2;
                                    }
                                    None => {
                                        self.escaped = true;
                                        i = n;
                                    }
                                }
                            } else if l.get(at + 1) == Some(&q) {
                                t.push(q);
                                i = at + 2;
                            } else {
                                self.val = Val::Cell;
                                i = at + 1;
                            }
                        }
                    }
                }
                Val::Nested { depth, quote } => {
                    self.raw.push(b);
                    i += 1;
                    match quote {
                        Some(_) if self.nested_esc => self.nested_esc = false,
                        Some(_) if b == b'\\' && self.dialect == Dialect::MySql => {
                            self.nested_esc = true
                        }
                        Some(x) if b == x => {
                            self.val = Val::Nested { depth, quote: None };
                        }
                        Some(_) => {}
                        None => match b {
                            b'\'' | b'"' => {
                                self.val = Val::Nested {
                                    depth,
                                    quote: Some(b),
                                }
                            }
                            b'(' => {
                                self.val = Val::Nested {
                                    depth: depth + 1,
                                    quote: None,
                                }
                            }
                            b')' if depth == 1 => self.val = Val::Cell,
                            b')' => {
                                self.val = Val::Nested {
                                    depth: depth - 1,
                                    quote: None,
                                }
                            }
                            _ => {}
                        },
                    }
                }
            }
        }
        n
    }
}

/// Reads the rows of `dump.tables[t]` in the dump's order. `row` gets the columns known so far
/// (none when the dump names them nowhere) and a row's values, and returns false to stop.
/// Returns how many rows were read and the columns, `None` when cancelled.
pub fn read_rows(
    buf: &TextBuf,
    dump: &Dump,
    t: usize,
    cancel: &CancelToken,
    progress: Option<&Progress>,
    mut row: impl FnMut(&[Column], &[Cell]) -> bool,
) -> io::Result<Option<(u64, Vec<Column>)>> {
    let table = &dump.tables[t];
    let mut p = Parser::new(dump.dialect, &table.name);
    if let Some(pr) = progress {
        pr.set_total(table.bytes());
    }
    let (mut done, mut n) = (0u64, 0u64);
    let mut prev_end: Option<u64> = None;
    for part in &table.parts {
        let mut lines = LineReader::at(buf, part.range.start);
        while let Some((off, l)) = lines.next()? {
            if off >= part.range.end {
                break;
            }
            let l = &l[..l.len().min((part.range.end - off) as usize)];
            if prev_end.is_some_and(|e| off > e) {
                p.line_break(&mut row);
            }
            prev_end = Some(off + l.len() as u64);
            if !p.stop {
                p.line(l, &mut row);
            }
            if p.stop {
                return Ok(Some((p.rows, p.columns)));
            }
            done += l.len() as u64 + 1;
            n += 1;
            if n.is_multiple_of(4096) {
                if cancel.is_cancelled() {
                    return Ok(None);
                }
                if let Some(pr) = progress {
                    pr.set_done(done);
                }
            }
        }
        // A trigger that changed the delimiter: the dump puts it back after it.
        if part.tail.is_some() {
            p.delimiter = b";".to_vec();
        }
    }
    if p.mode == Mode::Copy && !p.copy.is_empty() {
        p.end_copy_line(&mut row);
    }
    Ok(Some((p.rows, p.columns)))
}

/// The name of each value of a row of `width` values: the column's, or `column_N`.
pub fn names(columns: &[Column], width: usize) -> Vec<String> {
    (0..width.max(columns.len()))
        .map(|i| {
            columns
                .get(i)
                .map_or_else(|| format!("column_{}", i + 1), |c| c.name.clone())
        })
        .collect()
}

/// The first rows of a table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preview {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
    /// The table has more rows than these.
    pub more: bool,
}

/// The first `limit` rows of `dump.tables[t]`; `None` when cancelled.
pub fn preview(
    buf: &TextBuf,
    dump: &Dump,
    t: usize,
    limit: usize,
    cancel: &CancelToken,
) -> io::Result<Option<Preview>> {
    let mut out = Preview::default();
    let mut cols: Vec<Column> = Vec::new();
    let r = read_rows(buf, dump, t, cancel, None, |c, cells| {
        if out.rows.len() == limit {
            out.more = true;
            return false;
        }
        if c.len() > cols.len() {
            cols = c.to_vec();
        }
        out.rows.push(cells.to_vec());
        true
    })?;
    let Some((_, last)) = r else { return Ok(None) };
    if cols.is_empty() {
        cols = last;
    }
    let width = out.rows.iter().map(Vec::len).max().unwrap_or(0);
    out.columns = names(&cols, width);
    Ok(Some(out))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowFormat {
    Csv,
    Jsonl,
}

fn csv_field<W: Write + ?Sized>(out: &mut W, s: &str) -> io::Result<()> {
    let b = s.as_bytes();
    let quote = b.iter().any(|&c| matches!(c, b',' | b'"' | b'\n' | b'\r'))
        || b.first().is_some_and(u8::is_ascii_whitespace)
        || b.last().is_some_and(u8::is_ascii_whitespace);
    if !quote {
        return out.write_all(b);
    }
    out.write_all(b"\"")?;
    for (i, part) in b.split(|&c| c == b'"').enumerate() {
        if i > 0 {
            out.write_all(b"\"\"")?;
        }
        out.write_all(part)?;
    }
    out.write_all(b"\"")
}

fn csv_line<W: Write + ?Sized>(out: &mut W, fields: &[&str]) -> io::Result<()> {
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            out.write_all(b",")?;
        }
        csv_field(out, f)?;
    }
    out.write_all(b"\n")
}

/// `s` is a number as JSON writes it.
fn json_number(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    if b.first() == Some(&b'-') {
        i += 1;
    }
    let digits = |i: &mut usize| {
        let s = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - s
    };
    let int_start = i;
    let n = digits(&mut i);
    if n == 0 || (n > 1 && b[int_start] == b'0') {
        return false;
    }
    if b.get(i) == Some(&b'.') {
        i += 1;
        if digits(&mut i) == 0 {
            return false;
        }
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return false;
        }
    }
    i == b.len()
}

/// A value as JSON: numbers written without quotes are numbers, and so are the values of a
/// number column; `t` / `f` of a boolean column (PostgreSQL) are true and false.
pub fn json_value(cell: &Cell, kind: Kind) -> String {
    let s = match cell {
        Cell::Null => return "null".into(),
        Cell::Raw(s) => {
            if json_number(s) {
                return s.clone();
            }
            if s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("false") {
                return s.to_ascii_lowercase();
            }
            s
        }
        Cell::Text(s) => {
            if kind == Kind::Number && json_number(s) {
                return s.clone();
            }
            s
        }
    };
    if kind == Kind::Bool {
        match s.as_str() {
            "t" | "true" | "TRUE" | "1" => return "true".into(),
            "f" | "false" | "FALSE" | "0" => return "false".into(),
            _ => {}
        }
    }
    serde_json::to_string(s).unwrap_or_else(|_| "null".into())
}

/// The columns a row was named by (where they are, how many, the row's width), the names and
/// the names as JSON keys.
type Named = (*const Column, usize, usize, Vec<String>, Vec<String>);

/// Writes the rows of `dump.tables[t]` (the first `limit`) as CSV (a header, NULL empty) or JSON
/// Lines (an object per row). Returns how many rows, `None` when cancelled.
#[allow(clippy::too_many_arguments)]
pub fn write_rows<W: Write + ?Sized>(
    buf: &TextBuf,
    dump: &Dump,
    t: usize,
    format: RowFormat,
    limit: Option<u64>,
    out: &mut W,
    cancel: &CancelToken,
    progress: Option<&Progress>,
) -> io::Result<Option<u64>> {
    let mut header = false;
    let mut err = None;
    let mut written = 0u64;
    // The names (and JSON keys) of the last columns and row width.
    let mut named: Option<Named> = None;
    let r = read_rows(buf, dump, t, cancel, progress, |cols, cells| {
        if limit.is_some_and(|l| written >= l) {
            return false;
        }
        written += 1;
        let fresh = matches!(&named, Some((p, n, w, _, _)) if *p == cols.as_ptr() && *n == cols.len() && *w == cells.len());
        if !fresh {
            let names = names(cols, cells.len());
            let keys = names
                .iter()
                .map(|n| serde_json::to_string(n).unwrap_or_default())
                .collect();
            named = Some((cols.as_ptr(), cols.len(), cells.len(), names, keys));
        }
        let Some((_, _, _, names, keys)) = &named else {
            return false;
        };
        let res = match format {
            RowFormat::Csv => (|| {
                if !header {
                    header = true;
                    let h: Vec<&str> = names.iter().map(String::as_str).collect();
                    csv_line(out, &h)?;
                }
                let f: Vec<&str> = cells.iter().map(Cell::as_str).collect();
                csv_line(out, &f)
            })(),
            RowFormat::Jsonl => (|| {
                out.write_all(b"{")?;
                for (i, c) in cells.iter().enumerate() {
                    if i > 0 {
                        out.write_all(b",")?;
                    }
                    let kind = cols.get(i).map_or(Kind::Other, |c| c.kind);
                    out.write_all(keys[i].as_bytes())?;
                    out.write_all(b":")?;
                    out.write_all(json_value(c, kind).as_bytes())?;
                }
                out.write_all(b"}\n")
            })(),
        };
        match res {
            Ok(()) => true,
            Err(e) => {
                err = Some(e);
                false
            }
        }
    })?;
    if let Some(e) = err {
        return Err(e);
    }
    let Some((_, cols)) = r else { return Ok(None) };
    // A table without rows: its header still.
    if written == 0 && format == RowFormat::Csv && !cols.is_empty() {
        let h: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
        csv_line(out, &h)?;
    }
    Ok(Some(written))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding;
    use crate::file::{OpenMode, Source};
    use crate::index::LineIndex;
    use std::sync::Arc;

    fn read(text: &str) -> (tempfile::TempDir, TextBuf, Dump) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.sql");
        std::fs::write(&path, text).unwrap();
        let src = Arc::new(Source::open(&path, OpenMode::Auto).unwrap());
        let det = encoding::detect(&src.read(0..src.len()).unwrap(), true);
        let len = src.len();
        let b = TextBuf::new(src, LineIndex::new(len), det.codec);
        let dump = super::super::scan(&b, &CancelToken::new(), None, |_| {})
            .unwrap()
            .unwrap();
        (dir, b, dump)
    }

    fn rows(b: &TextBuf, d: &Dump, name: &str) -> Preview {
        preview(b, d, d.find(name).unwrap(), 100, &CancelToken::new())
            .unwrap()
            .unwrap()
    }

    fn out(b: &TextBuf, d: &Dump, name: &str, f: RowFormat) -> String {
        let mut o = Vec::new();
        write_rows(
            b,
            d,
            d.find(name).unwrap(),
            f,
            None,
            &mut o,
            &CancelToken::new(),
            None,
        )
        .unwrap()
        .unwrap();
        String::from_utf8(o).unwrap()
    }

    fn t(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    fn r(s: &str) -> Cell {
        Cell::Raw(s.into())
    }

    const MYSQL: &str = "-- MySQL dump 10.13
/*!40101 SET NAMES utf8mb4 */;
DROP TABLE IF EXISTS `customers`;
CREATE TABLE `customers` (
  `id` int NOT NULL AUTO_INCREMENT,
  `name` varchar(100) DEFAULT NULL COMMENT 'a, tricky (comment)',
  `key` varchar(10),
  `paid` decimal(10,2),
  PRIMARY KEY (`id`),
  KEY `by_name` (`name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
LOCK TABLES `customers` WRITE;
/*!40000 ALTER TABLE `customers` DISABLE KEYS */;
INSERT INTO `customers` VALUES (1,'Ann; (the first)','a',10.50),(2,'Bob\\'s \\\\ shop\\nline 2',NULL,0x1F),(3,'it''s','c',-2.5e3);
INSERT INTO `customers` VALUES (4,_binary 'Dan','d',CONCAT('x', ')'));
/*!40000 ALTER TABLE `customers` ENABLE KEYS */;
UNLOCK TABLES;
CREATE TABLE `orders` (`id` int, `customer_id` int);
INSERT INTO `orders` (`customer_id`, `id`) VALUES (1,10),(2,11) ON DUPLICATE KEY UPDATE id=id;
DELIMITER ;;
/*!50003 CREATE*/ /*!50003 TRIGGER `orders_bi` BEFORE INSERT ON `orders` FOR EACH ROW BEGIN INSERT INTO `orders` VALUES (99, 99); END */;;
DELIMITER ;
INSERT INTO `orders` VALUES (12,3);
";

    #[test]
    fn mysql_insert_values_split_into_columns() {
        let (_d, b, d) = read(MYSQL);
        let p = rows(&b, &d, "customers");
        assert_eq!(p.columns, ["id", "name", "key", "paid"]);
        assert_eq!(
            p.rows,
            [
                vec![r("1"), t("Ann; (the first)"), t("a"), r("10.50")],
                vec![r("2"), t("Bob's \\ shop\nline 2"), Cell::Null, r("0x1F")],
                vec![r("3"), t("it's"), t("c"), r("-2.5e3")],
                vec![r("4"), t("Dan"), t("d"), r("CONCAT('x', ')')")],
            ]
        );
        assert!(!p.more);
        // The INSERT's column list names the values; the trigger's INSERT is not a row.
        let o = rows(&b, &d, "orders");
        assert_eq!(o.columns, ["customer_id", "id"]);
        assert_eq!(
            o.rows,
            [
                vec![r("1"), r("10")],
                vec![r("2"), r("11")],
                vec![r("12"), r("3")]
            ]
        );
        let first = preview(&b, &d, 0, 2, &CancelToken::new()).unwrap().unwrap();
        assert_eq!((first.rows.len(), first.more), (2, true));
    }

    #[test]
    fn csv_and_json_lines() {
        let (_d, b, d) = read(MYSQL);
        assert_eq!(
            out(&b, &d, "customers", RowFormat::Csv),
            "id,name,key,paid\n1,Ann; (the first),a,10.50\n2,\"Bob's \\ shop\nline 2\",,0x1F\n3,it's,c,-2.5e3\n4,Dan,d,\"CONCAT('x', ')')\"\n"
        );
        let j = out(&b, &d, "customers", RowFormat::Jsonl);
        let first: Vec<&str> = j.lines().take(2).collect();
        assert_eq!(
            first,
            [
                r#"{"id":1,"name":"Ann; (the first)","key":"a","paid":10.50}"#,
                r#"{"id":2,"name":"Bob's \\ shop\nline 2","key":null,"paid":"0x1F"}"#
            ]
        );
        for l in j.lines() {
            serde_json::from_str::<serde_json::Value>(l).unwrap();
        }
    }

    const PG: &str = "--
-- PostgreSQL database dump
--

SET client_encoding = 'UTF8';

CREATE TABLE public.orders (
    id integer NOT NULL,
    note text,
    done boolean,
    CONSTRAINT positive CHECK ((id > 0))
);

COPY public.orders (id, note, done) FROM stdin;
1\tfirst; with a semicolon\tt
2\ttab\\there\\nand a line\tf
3\t\\N\t\\N
\\.

CREATE TABLE public.\"Items\" (
    \"Id\" integer,
    name text
);

INSERT INTO public.\"Items\" VALUES (7, 'multi
line');
INSERT INTO public.\"Items\" VALUES (8, E'esc\\'aped\\n');
";

    #[test]
    fn pg_copy_and_inserts() {
        let (_d, b, d) = read(PG);
        let p = rows(&b, &d, "public.orders");
        assert_eq!(p.columns, ["id", "note", "done"]);
        assert_eq!(
            p.rows,
            [
                vec![t("1"), t("first; with a semicolon"), t("t")],
                vec![t("2"), t("tab\there\nand a line"), t("f")],
                vec![t("3"), Cell::Null, Cell::Null],
            ]
        );
        assert_eq!(
            out(&b, &d, "public.orders", RowFormat::Jsonl),
            "{\"id\":1,\"note\":\"first; with a semicolon\",\"done\":true}\n{\"id\":2,\"note\":\"tab\\there\\nand a line\",\"done\":false}\n{\"id\":3,\"note\":null,\"done\":null}\n"
        );
        let i = rows(&b, &d, "public.Items");
        assert_eq!(i.columns, ["Id", "name"]);
        assert_eq!(
            i.rows,
            [
                vec![r("7"), t("multi\nline")],
                vec![r("8"), t("esc'aped\n")]
            ]
        );
    }

    #[test]
    fn sqlite_dump_and_unnamed_columns() {
        let (_d, b, d) = read(
            "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nCREATE TABLE t(id INTEGER PRIMARY KEY, \"full name\" TEXT, blob BLOB);\nINSERT INTO t VALUES(1,'a\\b',X'00FF');\nINSERT INTO \"t\" VALUES(2,'it''s',NULL);\nINSERT INTO loose VALUES(1,2,3);\nCOMMIT;\n",
        );
        let p = rows(&b, &d, "t");
        assert_eq!(p.columns, ["id", "full name", "blob"]);
        assert_eq!(
            p.rows,
            [
                vec![r("1"), t("a\\b"), r("X'00FF'")],
                vec![r("2"), t("it's"), Cell::Null]
            ]
        );
        // No CREATE TABLE and no column list: numbered columns.
        let l = rows(&b, &d, "loose");
        assert_eq!(l.columns, ["column_1", "column_2", "column_3"]);
        assert_eq!(
            out(&b, &d, "loose", RowFormat::Csv),
            "column_1,column_2,column_3\n1,2,3\n"
        );
    }

    #[test]
    fn a_table_without_rows_has_its_header() {
        let (_d, b, d) = read("CREATE TABLE `e` (`a` int, `b` text);\n");
        assert_eq!(out(&b, &d, "e", RowFormat::Csv), "a,b\n");
        assert_eq!(out(&b, &d, "e", RowFormat::Jsonl), "");
        assert_eq!(rows(&b, &d, "e").columns, ["a", "b"]);
    }

    #[test]
    fn json_numbers() {
        for s in ["0", "-1", "10.50", "1e5", "-2.5E-3"] {
            assert!(json_number(s), "{s}");
        }
        for s in ["", "01", "1.", ".5", "+1", "0x1F", "1e", "NaN"] {
            assert!(!json_number(s), "{s}");
        }
    }
}
