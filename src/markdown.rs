//! CommonMark + GitHub Flavored Markdown parser, HTML exporter and Markdown editing helpers.
//!
//! Pure Rust, zero extra dependencies. Every parsed block carries its absolute byte range in the
//! document so the preview can synchronize scrolling with the text view, jump to source on click,
//! and toggle task-list checkboxes (`- [ ]` / `- [x]`) directly in the buffer.
//!
//! For huge files (larger than [`PREVIEW_MAX_BYTES`]), [`parse_window`] parses a line-aligned
//! slice around the current position so BigText stays responsive on gigabyte files.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, Write as IoWrite};
use std::ops::Range;

use crate::encoding::{Codec, Encoding};
use crate::jobs::{CancelToken, Progress};
use crate::lines::LineReader;
use crate::text::TextBuf;

/// Maximum bytes parsed for a live Markdown preview in one pass.
pub const PREVIEW_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum bytes decoded for a single rendered line in the preview (protects against gigabyte
/// single-line files from creating huge `LayoutJob`s).
pub const MAX_LINE_BYTES: usize = 32 * 1024;
/// Maximum top-level blocks kept in a single preview window.
pub const MAX_BLOCKS: usize = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl AlertKind {
    pub fn title(self) -> &'static str {
        match self {
            AlertKind::Note => "Note",
            AlertKind::Tip => "Tip",
            AlertKind::Important => "Important",
            AlertKind::Warning => "Warning",
            AlertKind::Caution => "Caution",
        }
    }

    pub fn css_class(self) -> &'static str {
        match self {
            AlertKind::Note => "note",
            AlertKind::Tip => "tip",
            AlertKind::Important => "important",
            AlertKind::Warning => "warning",
            AlertKind::Caution => "caution",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskBox {
    pub checked: bool,
    /// Absolute byte offset of the `' '` or `'x'`/`'X'` character inside `[ ]`/`[x]`.
    pub check_offset: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListItem {
    pub range: Range<u64>,
    pub task: Option<TaskBox>,
    pub blocks: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub kind: BlockKind,
    /// Absolute byte range in the document.
    pub range: Range<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockKind {
    Heading {
        level: u8,
        spans: Vec<Inline>,
        slug: String,
    },
    Paragraph(Vec<Inline>),
    CodeBlock {
        lang: String,
        code: String,
    },
    BlockQuote {
        alert: Option<AlertKind>,
        blocks: Vec<Block>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<ListItem>,
    },
    Table {
        alignments: Vec<Align>,
        header: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    ThematicBreak,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inline {
    Text(String),
    Strong(Vec<Inline>),
    Emphasis(Vec<Inline>),
    Strike(Vec<Inline>),
    Code(String),
    Link {
        label: Vec<Inline>,
        url: String,
        title: String,
    },
    Image {
        alt: String,
        url: String,
        title: String,
    },
    LineBreak,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heading {
    pub level: u8,
    pub text: String,
    pub slug: String,
    /// Absolute byte offset of the heading line.
    pub offset: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedDoc {
    pub blocks: Vec<Block>,
    pub headings: Vec<Heading>,
    /// Starting byte offset of the parsed slice in the document.
    pub base_offset: u64,
    /// True when the file exceeded [`PREVIEW_MAX_BYTES`] and only a window was parsed.
    pub truncated: bool,
    /// Total document length in bytes.
    pub total_bytes: u64,
}

/// Parses a Markdown string (starting at byte offset 0).
pub fn parse(src: &str) -> ParsedDoc {
    let cancel = CancelToken::new();
    parse_at(src, 0, src.len() as u64, false, &cancel).unwrap_or_default()
}

/// Parses a document (or a line-aligned window around `anchor` when the file is huge).
pub fn parse_window(buf: &TextBuf, anchor: u64) -> ParsedDoc {
    let cancel = CancelToken::new();
    parse_window_cancel(buf, anchor, &cancel).unwrap_or_default()
}

/// Cancellable version of [`parse_window`] for running on a worker thread.
/// Returns `None` if cancelled before finishing.
pub fn parse_window_cancel(buf: &TextBuf, anchor: u64, cancel: &CancelToken) -> Option<ParsedDoc> {
    if cancel.is_cancelled() {
        return None;
    }
    let total = buf.len();
    if total == 0 {
        return Some(ParsedDoc {
            total_bytes: 0,
            ..Default::default()
        });
    }
    let (start, end, truncated) = if total <= PREVIEW_MAX_BYTES {
        (0, total, false)
    } else {
        let before = PREVIEW_MAX_BYTES / 4;
        let raw_start = anchor.saturating_sub(before);
        let start = if raw_start == 0 {
            0
        } else {
            // Align to next line start so we don't slice mid-line or mid-UTF-8 char.
            let probe_end = (raw_start + 4096).min(total);
            buf.read(raw_start..probe_end)
                .and_then(|b| memchr::memchr(b'\n', &b).map(|p| raw_start + p as u64 + 1))
                .unwrap_or_else(|| buf.snap_char(raw_start))
        };
        let raw_end = (start + PREVIEW_MAX_BYTES).min(total);
        let end = if raw_end >= total {
            total
        } else {
            let probe_start = raw_end.saturating_sub(4096).max(start);
            buf.read(probe_start..raw_end)
                .and_then(|b| memchr::memrchr(b'\n', &b).map(|p| probe_start + p as u64 + 1))
                .unwrap_or_else(|| buf.snap_char(raw_end))
        };
        (start, end.max(start), true)
    };
    if cancel.is_cancelled() {
        return None;
    }
    let Some(bytes) = buf.read(start..end) else {
        return Some(ParsedDoc {
            total_bytes: total,
            truncated,
            base_offset: start,
            ..Default::default()
        });
    };
    if cancel.is_cancelled() {
        return None;
    }
    // The parser's offsets are bytes of the decoded text. They are the document's own only when
    // decoding changed nothing (valid UTF-8); otherwise they are mapped back below.
    let (decoded, map) = match std::str::from_utf8(&bytes) {
        Ok(s) if buf.codec.enc == Encoding::Utf8 => (s.to_string(), None),
        _ => {
            let (s, map) = decode_with_map(&buf.codec, &bytes, cancel)?;
            (s, Some(map))
        }
    };
    if let Some(map) = map {
        let (text, skip) = match decoded.strip_prefix('\u{FEFF}') {
            Some(rest) if start == 0 => (rest, 3u64),
            _ => (decoded.as_str(), 0u64),
        };
        let mut doc = parse_at(text, skip, total, truncated, cancel)?;
        map_offsets(&mut doc, &|o| start + map.source(o));
        return Some(doc);
    }
    // Strip a leading UTF-8 BOM when parsing from byte 0.
    let (text, bom_skip) = if start == 0 {
        if let Some(rest) = decoded.strip_prefix('\u{FEFF}') {
            (rest, 3u64)
        } else {
            (decoded.as_str(), 0u64)
        }
    } else {
        (decoded.as_str(), 0u64)
    };
    parse_at(text, start + bom_skip, total, truncated, cancel)
}

/// Where the characters of a decoded text come from in the source bytes.
struct OffsetMap {
    /// (decoded offset, source offset) at the start of every run of characters that are one
    /// byte long on both sides or of the same pair of lengths.
    runs: Vec<(u64, u64)>,
    /// The (decoded, source) length of a character in the run.
    widths: Vec<(u64, u64)>,
}

impl OffsetMap {
    /// The source offset of the character at (or around) decoded offset `o`.
    fn source(&self, o: u64) -> u64 {
        let i = self.runs.partition_point(|&(d, _)| d <= o);
        if i == 0 {
            return 0;
        }
        let ((d, s), (dw, sw)) = (self.runs[i - 1], self.widths[i - 1]);
        s + (o - d) / dw * sw
    }
}

/// Decodes `bytes` one character at a time, remembering where each one started. `None` when
/// cancelled.
fn decode_with_map(
    codec: &Codec,
    bytes: &[u8],
    cancel: &CancelToken,
) -> Option<(String, OffsetMap)> {
    let mut out = String::with_capacity(bytes.len());
    let mut map = OffsetMap {
        runs: Vec::new(),
        widths: Vec::new(),
    };
    let (mut i, mut n) = (0usize, 0usize);
    while i < bytes.len() {
        n += 1;
        if n & 0xFFFF == 0 && cancel.is_cancelled() {
            return None;
        }
        let l = codec.char_len(&bytes[i..]).clamp(1, bytes.len() - i);
        let from = out.len();
        codec.decode_into(&bytes[i..i + l], &mut out);
        let width = ((out.len() - from) as u64, l as u64);
        if width.0 > 0 && map.widths.last() != Some(&width) {
            map.runs.push((from as u64, i as u64));
            map.widths.push(width);
        }
        i += l;
    }
    // Past the last character: the end of the source.
    map.runs.push((out.len() as u64, bytes.len() as u64));
    map.widths.push((1, 0));
    Some((out, map))
}

/// Rewrites every offset of `doc` with `f`.
fn map_offsets(doc: &mut ParsedDoc, f: &dyn Fn(u64) -> u64) {
    fn blocks(list: &mut [Block], f: &dyn Fn(u64) -> u64) {
        for b in list {
            b.range = f(b.range.start)..f(b.range.end);
            match &mut b.kind {
                BlockKind::BlockQuote { blocks: inner, .. } => blocks(inner, f),
                BlockKind::List { items, .. } => {
                    for it in items {
                        it.range = f(it.range.start)..f(it.range.end);
                        if let Some(t) = &mut it.task {
                            t.check_offset = f(t.check_offset);
                        }
                        blocks(&mut it.blocks, f);
                    }
                }
                _ => {}
            }
        }
    }
    blocks(&mut doc.blocks, f);
    for h in &mut doc.headings {
        h.offset = f(h.offset);
    }
    doc.base_offset = f(doc.base_offset);
}

#[derive(Clone, Debug)]
struct Line<'a> {
    text: &'a str,
    /// Absolute byte offset of this line's start.
    start: u64,
    /// Absolute byte offset of this line's end (excluding trailing `\r\n` / `\n`).
    end: u64,
}

#[derive(Clone, Debug)]
struct LinkDef {
    url: String,
    title: String,
}

fn cap_str_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn split_lines<'a>(src: &'a str, base: u64) -> Vec<Line<'a>> {
    let mut lines = Vec::new();
    let mut off = 0usize;
    for raw in src.split_inclusive('\n') {
        let stripped = raw
            .strip_suffix('\n')
            .unwrap_or(raw)
            .strip_suffix('\r')
            .unwrap_or_else(|| raw.strip_suffix('\n').unwrap_or(raw));
        let start = base + off as u64;
        let end = start + stripped.len() as u64;
        lines.push(Line {
            text: cap_str_utf8(stripped, MAX_LINE_BYTES),
            start,
            end,
        });
        off += raw.len();
    }
    lines
}

fn parse_at(
    src: &str,
    base: u64,
    total_bytes: u64,
    truncated: bool,
    cancel: &CancelToken,
) -> Option<ParsedDoc> {
    let lines = split_lines(src, base);
    if cancel.is_cancelled() {
        return None;
    }
    let defs = collect_link_defs(&lines);
    let mut slug_counts: HashMap<String, usize> = HashMap::new();
    let mut headings = Vec::new();
    let blocks = parse_blocks(&lines, &defs, &mut slug_counts, &mut headings, cancel)?;
    Some(ParsedDoc {
        blocks,
        headings,
        base_offset: base,
        truncated,
        total_bytes,
    })
}

/// First pass: collect `[label]: url "title"` reference link definitions outside fenced code blocks.
fn collect_link_defs(lines: &[Line<'_>]) -> HashMap<String, LinkDef> {
    let mut defs = HashMap::new();
    let mut fence: Option<(u8, usize)> = None;
    for l in lines {
        let t = l.text.trim_start();
        if let Some((ch, n)) = fence {
            if is_closing_fence(t, ch, n) {
                fence = None;
            }
            continue;
        }
        if let Some((ch, n, _)) = parse_opening_fence(l.text) {
            fence = Some((ch, n));
            continue;
        }
        if let Some((key, def)) = parse_link_def(l.text) {
            defs.entry(key).or_insert(def);
        }
    }
    defs
}

fn parse_link_def(line: &str) -> Option<(String, LinkDef)> {
    let lead = leading_spaces(line);
    if lead > 3 {
        return None;
    }
    let rest = line[lead..].strip_prefix('[')?;
    let close = rest.find("]:")?;
    let label = rest[..close].trim();
    if label.is_empty() || label.contains('[') || label.contains(']') {
        return None;
    }
    let after = rest[close + 2..].trim();
    if after.is_empty() {
        return None;
    }
    let (url, title_part) = if let Some(r) = after.strip_prefix('<') {
        let end = r.find('>')?;
        (&r[..end], r[end + 1..].trim())
    } else {
        match after.find(char::is_whitespace) {
            Some(ws) => (&after[..ws], after[ws..].trim()),
            None => (after, ""),
        }
    };
    if url.is_empty() {
        return None;
    }
    let title = strip_title_quotes(title_part).unwrap_or("").to_string();
    Some((
        normalize_ref_label(label),
        LinkDef {
            url: unescape_md(url),
            title: unescape_md(&title),
        },
    ))
}

fn normalize_ref_label(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn strip_title_quotes(s: &str) -> Option<&str> {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"'))
            || (s.starts_with('\'') && s.ends_with('\''))
            || (s.starts_with('(') && s.ends_with(')')))
    {
        return Some(&s[1..s.len() - 1]);
    }
    None
}

fn leading_spaces(s: &str) -> usize {
    s.bytes().take_while(|&b| b == b' ').count()
}

/// Visual column indentation (tabs count as up to 4 spaces).
fn indent_cols(s: &str) -> usize {
    let mut col = 0;
    for b in s.bytes() {
        match b {
            b' ' => col += 1,
            b'\t' => col += 4 - (col % 4),
            _ => break,
        }
    }
    col
}

/// Strip up to `cols` visual columns of leading whitespace, returning `(stripped_slice, bytes_stripped)`.
fn strip_indent_cols(s: &str, cols: usize) -> (&str, usize) {
    let mut col = 0;
    let mut idx = 0;
    for b in s.bytes() {
        if col >= cols {
            break;
        }
        match b {
            b' ' => {
                col += 1;
                idx += 1;
            }
            b'\t' => {
                col += 4 - (col % 4);
                idx += 1;
            }
            _ => break,
        }
    }
    (&s[idx..], idx)
}

fn parse_opening_fence(line: &str) -> Option<(u8, usize, String)> {
    let lead = leading_spaces(line);
    if lead > 3 {
        return None;
    }
    let rest = &line[lead..];
    let first = *rest.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let n = rest.bytes().take_while(|&b| b == first).count();
    if n < 3 {
        return None;
    }
    let info = rest[n..].trim();
    // Backtick fences cannot contain backticks in the info string (CommonMark).
    if first == b'`' && info.contains('`') {
        return None;
    }
    let lang = info.split_whitespace().next().unwrap_or("").to_string();
    Some((first, n, lang))
}

fn is_closing_fence(trimmed: &str, ch: u8, min_n: usize) -> bool {
    let n = trimmed.bytes().take_while(|&b| b == ch).count();
    n >= min_n && trimmed[n..].trim().is_empty()
}

fn parse_atx_heading(line: &str) -> Option<(u8, &str)> {
    let lead = leading_spaces(line);
    if lead > 3 {
        return None;
    }
    let rest = &line[lead..];
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    if !after.is_empty() && !after.starts_with(' ') && !after.starts_with('\t') {
        return None;
    }
    let mut title = after.trim();
    // Optional closing sequence of `#` preceded by space/tab (or whole title is `#`s).
    let trimmed_hashes = title.trim_end_matches('#');
    if trimmed_hashes.is_empty() {
        title = "";
    } else if trimmed_hashes.len() < title.len() && trimmed_hashes.ends_with([' ', '\t']) {
        title = trimmed_hashes.trim_end();
    }
    Some((hashes as u8, title))
}

fn setext_underline(line: &str) -> Option<u8> {
    let lead = leading_spaces(line);
    if lead > 3 {
        return None;
    }
    let t = line[lead..].trim_end();
    if t.is_empty() {
        return None;
    }
    let first = *t.as_bytes().first()?;
    if first != b'=' && first != b'-' {
        return None;
    }
    if t.bytes().all(|b| b == first) {
        Some(if first == b'=' { 1 } else { 2 })
    } else {
        None
    }
}

fn is_thematic_break(line: &str) -> bool {
    let lead = leading_spaces(line);
    if lead > 3 {
        return false;
    }
    let t = line[lead..].trim_end();
    let mut ch = 0u8;
    let mut count = 0usize;
    for b in t.bytes() {
        if b == b' ' || b == b'\t' {
            continue;
        }
        if !matches!(b, b'-' | b'*' | b'_') {
            return false;
        }
        if ch == 0 {
            ch = b;
        } else if b != ch {
            return false;
        }
        count += 1;
    }
    count >= 3
}

/// Marker of a list item on `line`.
#[derive(Clone, Debug)]
struct ListMarker {
    ordered: bool,
    start: u64,
    delim: u8,
    /// Visual column width of indentation + marker + following spaces (content start column).
    content_col: usize,
    /// Byte offset inside `line` where item content begins.
    content_byte: usize,
    /// Indentation columns before the marker.
    indent: usize,
}

fn parse_list_marker(line: &str) -> Option<ListMarker> {
    let indent = indent_cols(line);
    let (_, ws_bytes) = strip_indent_cols(line, indent);
    let rest = &line[ws_bytes..];
    let bytes = rest.as_bytes();
    let first = *bytes.first()?;
    if matches!(first, b'-' | b'*' | b'+')
        && (bytes.len() == 1 || bytes[1] == b' ' || bytes[1] == b'\t')
    {
        let after_marker = &rest[1..];
        let spaces = after_marker
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        let space_cols = if spaces == 0 {
            1
        } else {
            indent_cols(&after_marker[..spaces]).min(4)
        };
        let used_bytes = if spaces == 0 { 0 } else { spaces.min(4) };
        return Some(ListMarker {
            ordered: false,
            start: 0,
            delim: first,
            content_col: indent + 1 + space_cols,
            content_byte: ws_bytes + 1 + used_bytes,
            indent,
        });
    }
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if (1..=9).contains(&digits) {
        let delim = *bytes.get(digits)?;
        if delim == b'.' || delim == b')' {
            let after_delim = digits + 1;
            if after_delim == bytes.len()
                || bytes[after_delim] == b' '
                || bytes[after_delim] == b'\t'
            {
                let start = rest[..digits].parse::<u64>().ok()?;
                let after = &rest[after_delim..];
                let spaces = after
                    .bytes()
                    .take_while(|&b| b == b' ' || b == b'\t')
                    .count();
                let space_cols = if spaces == 0 {
                    1
                } else {
                    indent_cols(&after[..spaces]).min(4)
                };
                let used_bytes = if spaces == 0 { 0 } else { spaces.min(4) };
                return Some(ListMarker {
                    ordered: true,
                    start,
                    delim,
                    content_col: indent + after_delim + space_cols,
                    content_byte: ws_bytes + after_delim + used_bytes,
                    indent,
                });
            }
        }
    }
    None
}

fn parse_table_delimiter(line: &str) -> Option<Vec<Align>> {
    let t = line.trim();
    if !t.contains('|') && !t.contains('-') {
        return None;
    }
    if !t.contains('-') {
        return None;
    }
    let cells = split_table_cells(t);
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for cell in cells {
        let c = cell.trim();
        if c.is_empty() {
            return None;
        }
        let left = c.starts_with(':');
        let right = c.ends_with(':');
        let inner = c
            .strip_prefix(':')
            .unwrap_or(c)
            .strip_suffix(':')
            .unwrap_or(c.strip_prefix(':').unwrap_or(c));
        if inner.is_empty() || !inner.bytes().all(|b| b == b'-') {
            return None;
        }
        aligns.push(match (left, right) {
            (true, true) => Align::Center,
            (false, true) => Align::Right,
            _ => Align::Left,
        });
    }
    Some(aligns)
}

/// Splits a GFM table row into cell strings, respecting escaped pipes `\|` and inline code `` `...` ``.
pub fn split_table_cells(line: &str) -> Vec<String> {
    let mut s = line.trim();
    if let Some(r) = s.strip_prefix('|') {
        s = r;
    }
    // Strip trailing unescaped `|`.
    if s.ends_with('|') {
        let backslashes = s[..s.len() - 1]
            .bytes()
            .rev()
            .take_while(|&b| b == b'\\')
            .count();
        if backslashes % 2 == 0 {
            s = &s[..s.len() - 1];
        }
    }
    let mut cells = Vec::new();
    let mut cur = String::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_code: usize = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'|' {
            cur.push('|');
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let n = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            for _ in 0..n {
                cur.push('`');
            }
            if in_code == 0 {
                in_code = n;
            } else if in_code == n {
                in_code = 0;
            }
            i += n;
            continue;
        }
        if bytes[i] == b'|' && in_code == 0 {
            cells.push(cur.trim().to_string());
            cur.clear();
            i += 1;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        cur.push(ch);
        i += ch.len_utf8();
    }
    cells.push(cur.trim().to_string());
    cells
}

fn parse_blockquote_line<'a>(line: &'a Line<'a>) -> Option<Line<'a>> {
    let lead = leading_spaces(line.text);
    if lead > 3 {
        return None;
    }
    let rest = line.text[lead..].strip_prefix('>')?;
    let skip_space = usize::from(rest.starts_with(' '));
    let byte_shift = lead + 1 + skip_space;
    Some(Line {
        text: &line.text[byte_shift..],
        start: line.start + byte_shift as u64,
        end: line.end,
    })
}

fn parse_alert_marker(line: &str) -> Option<AlertKind> {
    match line.trim() {
        "[!NOTE]" | "[!note]" => Some(AlertKind::Note),
        "[!TIP]" | "[!tip]" => Some(AlertKind::Tip),
        "[!IMPORTANT]" | "[!important]" => Some(AlertKind::Important),
        "[!WARNING]" | "[!warning]" => Some(AlertKind::Warning),
        "[!CAUTION]" | "[!caution]" => Some(AlertKind::Caution),
        _ => None,
    }
}

fn parse_blocks(
    lines: &[Line<'_>],
    defs: &HashMap<String, LinkDef>,
    slug_counts: &mut HashMap<String, usize>,
    headings: &mut Vec<Heading>,
    cancel: &CancelToken,
) -> Option<Vec<Block>> {
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if blocks.len() >= MAX_BLOCKS {
            break;
        }
        if i & 127 == 0 && cancel.is_cancelled() {
            return None;
        }
        let line = &lines[i];
        let trimmed = line.text.trim();

        // Blank line.
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // HTML comment block `<!-- ... -->`.
        if trimmed.starts_with("<!--") {
            let mut j = i;
            let mut closed = trimmed.contains("-->");
            while !closed && j + 1 < lines.len() {
                j += 1;
                if lines[j].text.contains("-->") {
                    closed = true;
                }
            }
            i = j + 1;
            continue;
        }

        // Reference link definition (hidden from rendered output).
        if parse_link_def(line.text).is_some() {
            i += 1;
            continue;
        }

        // Fenced code block.
        if let Some((ch, n, lang)) = parse_opening_fence(line.text) {
            let start = line.start;
            let fence_lead = leading_spaces(line.text);
            let mut code = String::new();
            let mut j = i + 1;
            let mut end = line.end;
            while j < lines.len() {
                if is_closing_fence(lines[j].text.trim_start(), ch, n)
                    && leading_spaces(lines[j].text) <= 3
                {
                    end = lines[j].end;
                    j += 1;
                    break;
                }
                let (stripped, _) = strip_indent_cols(lines[j].text, fence_lead);
                if !code.is_empty() {
                    code.push('\n');
                }
                code.push_str(stripped);
                end = lines[j].end;
                j += 1;
            }
            blocks.push(Block {
                kind: BlockKind::CodeBlock { lang, code },
                range: start..end,
            });
            i = j;
            continue;
        }

        // Indented code block (4+ visual columns).
        if indent_cols(line.text) >= 4 {
            let start = line.start;
            let mut code_lines = Vec::new();
            let mut j = i;
            let mut end = line.end;
            while j < lines.len() {
                if lines[j].text.trim().is_empty() {
                    code_lines.push("");
                    j += 1;
                } else if indent_cols(lines[j].text) >= 4 {
                    let (stripped, _) = strip_indent_cols(lines[j].text, 4);
                    code_lines.push(stripped);
                    end = lines[j].end;
                    j += 1;
                } else {
                    break;
                }
            }
            while code_lines.last().is_some_and(|s| s.is_empty()) {
                code_lines.pop();
            }
            blocks.push(Block {
                kind: BlockKind::CodeBlock {
                    lang: String::new(),
                    code: code_lines.join("\n"),
                },
                range: start..end,
            });
            i = j;
            continue;
        }

        // ATX Heading.
        if let Some((level, title)) = parse_atx_heading(line.text) {
            let spans = parse_inlines(title, defs);
            let plain = plain_text(&spans);
            let slug = unique_slug(&plain, slug_counts);
            headings.push(Heading {
                level,
                text: plain,
                slug: slug.clone(),
                offset: line.start,
            });
            blocks.push(Block {
                kind: BlockKind::Heading { level, spans, slug },
                range: line.start..line.end,
            });
            i += 1;
            continue;
        }

        // Thematic break (must be checked before unordered list because `- - -` starts with `- `).
        if is_thematic_break(line.text) {
            blocks.push(Block {
                kind: BlockKind::ThematicBreak,
                range: line.start..line.end,
            });
            i += 1;
            continue;
        }

        // Blockquote (and GitHub callout alerts `> [!NOTE]`).
        if parse_blockquote_line(line).is_some() {
            let start = line.start;
            let mut inner = Vec::new();
            let mut j = i;
            let mut end = line.end;
            while j < lines.len() {
                if let Some(q) = parse_blockquote_line(&lines[j]) {
                    end = lines[j].end;
                    inner.push(q);
                    j += 1;
                } else {
                    break;
                }
            }
            let alert = inner.first().and_then(|l| parse_alert_marker(l.text));
            let body_lines = if alert.is_some() {
                &inner[1..]
            } else {
                &inner[..]
            };
            let sub = parse_blocks(body_lines, defs, slug_counts, headings, cancel)?;
            blocks.push(Block {
                kind: BlockKind::BlockQuote { alert, blocks: sub },
                range: start..end,
            });
            i = j;
            continue;
        }

        // GFM Table: header row containing `|` followed by a valid delimiter row.
        if i + 1 < lines.len()
            && line.text.contains('|')
            && parse_table_delimiter(lines[i + 1].text).is_some()
        {
            let alignments = parse_table_delimiter(lines[i + 1].text).unwrap();
            let header_cells = split_table_cells(line.text);
            if header_cells.len() == alignments.len() {
                let start = line.start;
                let mut end = lines[i + 1].end;
                let ncols = alignments.len();
                let header: Vec<Vec<Inline>> = header_cells
                    .iter()
                    .map(|c| parse_inlines(c, defs))
                    .collect();
                let mut rows = Vec::new();
                let mut j = i + 2;
                while j < lines.len() {
                    let row_text = lines[j].text.trim();
                    if row_text.is_empty()
                        || !row_text.contains('|')
                        || parse_atx_heading(lines[j].text).is_some()
                        || parse_opening_fence(lines[j].text).is_some()
                        || parse_blockquote_line(&lines[j]).is_some()
                    {
                        break;
                    }
                    let mut cells = split_table_cells(row_text);
                    cells.resize(ncols, String::new());
                    cells.truncate(ncols);
                    rows.push(cells.iter().map(|c| parse_inlines(c, defs)).collect());
                    end = lines[j].end;
                    j += 1;
                }
                blocks.push(Block {
                    kind: BlockKind::Table {
                        alignments,
                        header,
                        rows,
                    },
                    range: start..end,
                });
                i = j;
                continue;
            }
        }

        // List (ordered or unordered, including GFM task lists).
        if let Some(first_m) = parse_list_marker(line.text) {
            if first_m.indent <= 3 {
                let start = line.start;
                let ordered = first_m.ordered;
                let list_start = first_m.start;
                let delim = first_m.delim;
                let base_indent = first_m.indent;
                let mut items = Vec::new();
                let mut j = i;
                let mut end = line.end;

                while j < lines.len() {
                    // Stop if another thematic break or blank lines end the list.
                    if is_thematic_break(lines[j].text) {
                        break;
                    }
                    let Some(m) = parse_list_marker(lines[j].text) else {
                        break;
                    };
                    if m.ordered != ordered
                        || m.delim != delim
                        || m.indent > base_indent + 3
                        || m.indent < base_indent
                    {
                        break;
                    }
                    let item_start = lines[j].start;
                    let mut item_end = lines[j].end;
                    let mut first_content = &lines[j].text[m.content_byte..];
                    let mut first_offset = lines[j].start + m.content_byte as u64;

                    // Detect GFM task list marker `[ ] ` or `[x] ` / `[X] `.
                    let task = parse_task_prefix(first_content, first_offset).map(|(tb, skip)| {
                        first_content = &first_content[skip..];
                        first_offset += skip as u64;
                        tb
                    });

                    let mut item_lines = vec![Line {
                        text: first_content,
                        start: first_offset,
                        end: lines[j].end,
                    }];
                    j += 1;

                    // Gather continuation / nested lines belonging to this list item.
                    while j < lines.len() {
                        if lines[j].text.trim().is_empty() {
                            // Look ahead to see if the list continues after blank line(s).
                            let mut k = j;
                            while k < lines.len() && lines[k].text.trim().is_empty() {
                                k += 1;
                            }
                            if k < lines.len() && indent_cols(lines[k].text) >= m.content_col {
                                item_lines.push(Line {
                                    text: "",
                                    start: lines[j].start,
                                    end: lines[j].end,
                                });
                                j += 1;
                                continue;
                            }
                            // Blank line before next sibling item: skip blank lines and let outer loop decide.
                            if k < lines.len() {
                                if let Some(nm) = parse_list_marker(lines[k].text) {
                                    if nm.ordered == ordered
                                        && nm.delim == delim
                                        && nm.indent == base_indent
                                        && !is_thematic_break(lines[k].text)
                                    {
                                        j = k;
                                    }
                                }
                            }
                            break;
                        }
                        if is_thematic_break(lines[j].text) {
                            break;
                        }
                        let col = indent_cols(lines[j].text);
                        if col >= m.content_col {
                            let (stripped, shifted) =
                                strip_indent_cols(lines[j].text, m.content_col);
                            item_end = lines[j].end;
                            item_lines.push(Line {
                                text: stripped,
                                start: lines[j].start + shifted as u64,
                                end: lines[j].end,
                            });
                            j += 1;
                        } else if parse_list_marker(lines[j].text).is_some()
                            || parse_atx_heading(lines[j].text).is_some()
                            || parse_opening_fence(lines[j].text).is_some()
                            || parse_blockquote_line(&lines[j]).is_some()
                        {
                            break;
                        } else {
                            // Lazy continuation line.
                            let trimmed_l = lines[j].text.trim_start();
                            let shift = lines[j].text.len() - trimmed_l.len();
                            item_end = lines[j].end;
                            item_lines.push(Line {
                                text: trimmed_l,
                                start: lines[j].start + shift as u64,
                                end: lines[j].end,
                            });
                            j += 1;
                        }
                    }

                    end = item_end;
                    let sub_blocks =
                        parse_blocks(&item_lines, defs, slug_counts, headings, cancel)?;
                    items.push(ListItem {
                        range: item_start..item_end,
                        task,
                        blocks: sub_blocks,
                    });
                }

                blocks.push(Block {
                    kind: BlockKind::List {
                        ordered,
                        start: list_start,
                        items,
                    },
                    range: start..end,
                });
                i = j;
                continue;
            }
        }

        // Paragraph (or Setext heading if underlined by `===` / `---`).
        let start = line.start;
        let mut para_lines: Vec<&str> = vec![line.text];
        let mut end = line.end;
        let mut j = i + 1;
        let mut setext_level: Option<u8> = None;

        while j < lines.len() {
            let next = &lines[j];
            if next.text.trim().is_empty() {
                break;
            }
            if let Some(lv) = setext_underline(next.text) {
                setext_level = Some(lv);
                end = next.end;
                j += 1;
                break;
            }
            if parse_atx_heading(next.text).is_some()
                || parse_opening_fence(next.text).is_some()
                || is_thematic_break(next.text)
                || parse_blockquote_line(next).is_some()
                || parse_link_def(next.text).is_some()
            {
                break;
            }
            // Start of a GFM table interrupts a paragraph.
            if j + 1 < lines.len()
                && next.text.contains('|')
                && parse_table_delimiter(lines[j + 1].text).is_some()
            {
                break;
            }
            // Start of a list interrupts a paragraph (for ordered lists, only `1.` interrupts).
            if let Some(lm) = parse_list_marker(next.text) {
                if lm.indent <= 3 && (!lm.ordered || lm.start == 1) {
                    break;
                }
            }
            para_lines.push(next.text);
            end = next.end;
            j += 1;
        }

        if let Some(level) = setext_level {
            let joined = para_lines
                .iter()
                .map(|l| l.trim())
                .collect::<Vec<_>>()
                .join(" ");
            let spans = parse_inlines(&joined, defs);
            let plain = plain_text(&spans);
            let slug = unique_slug(&plain, slug_counts);
            headings.push(Heading {
                level,
                text: plain,
                slug: slug.clone(),
                offset: start,
            });
            blocks.push(Block {
                kind: BlockKind::Heading { level, spans, slug },
                range: start..end,
            });
        } else {
            let spans = parse_paragraph_lines(&para_lines, defs);
            blocks.push(Block {
                kind: BlockKind::Paragraph(spans),
                range: start..end,
            });
        }
        i = j;
    }
    Some(blocks)
}

fn parse_task_prefix(content: &str, content_offset: u64) -> Option<(TaskBox, usize)> {
    let b = content.as_bytes();
    if b.len() >= 3
        && b[0] == b'['
        && b[2] == b']'
        && matches!(b[1], b' ' | b'x' | b'X')
        && (b.len() == 3 || b[3] == b' ' || b[3] == b'\t')
    {
        let skip = if b.len() >= 4 { 4 } else { 3 };
        return Some((
            TaskBox {
                checked: b[1] != b' ',
                check_offset: content_offset + 1,
            },
            skip,
        ));
    }
    None
}

fn parse_paragraph_lines(lines: &[&str], defs: &HashMap<String, LinkDef>) -> Vec<Inline> {
    let mut out = Vec::new();
    for (idx, raw) in lines.iter().enumerate() {
        let is_last = idx + 1 == lines.len();
        let hard_break = !is_last && (raw.ends_with("  ") || raw.ends_with('\\'));
        let piece = if hard_break {
            if let Some(r) = raw.strip_suffix('\\') {
                r.trim_start()
            } else {
                raw.trim()
            }
        } else {
            raw.trim()
        };
        let mut spans = parse_inlines(piece, defs);
        merge_inlines(&mut out, &mut spans);
        if !is_last {
            if hard_break {
                out.push(Inline::LineBreak);
            } else {
                push_text(&mut out, " ");
            }
        }
    }
    out
}

fn merge_inlines(dst: &mut Vec<Inline>, src: &mut Vec<Inline>) {
    for item in src.drain(..) {
        match (dst.last_mut(), item) {
            (Some(Inline::Text(a)), Inline::Text(b)) => a.push_str(&b),
            (_, x) => dst.push(x),
        }
    }
}

fn push_text(out: &mut Vec<Inline>, s: &str) {
    if s.is_empty() {
        return;
    }
    if let Some(Inline::Text(prev)) = out.last_mut() {
        prev.push_str(s);
    } else {
        out.push(Inline::Text(s.to_string()));
    }
}

/// Parses inline Markdown spans.
fn parse_inlines(text: &str, defs: &HashMap<String, LinkDef>) -> Vec<Inline> {
    parse_inlines_depth(text, defs, 0)
}

fn parse_inlines_depth(text: &str, defs: &HashMap<String, LinkDef>, depth: usize) -> Vec<Inline> {
    if depth > 8 {
        return vec![Inline::Text(text.to_string())];
    }
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            // Backslash escape of ASCII punctuation.
            b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => {
                let mut buf = [0u8; 1];
                buf[0] = bytes[i + 1];
                push_text(&mut out, std::str::from_utf8(&buf).unwrap());
                i += 2;
            }
            // Inline code span `` `code` ``.
            b'`' => {
                let n = bytes[i..].iter().take_while(|&&c| c == b'`').count();
                if let Some(close_rel) = find_closing_backticks(&bytes[i + n..], n) {
                    let raw = &text[i + n..i + n + close_rel];
                    let trimmed = if raw.len() >= 2
                        && raw.starts_with(' ')
                        && raw.ends_with(' ')
                        && !raw.bytes().all(|c| c == b' ')
                    {
                        &raw[1..raw.len() - 1]
                    } else {
                        raw
                    };
                    out.push(Inline::Code(trimmed.to_string()));
                    i = i + n + close_rel + n;
                } else {
                    push_text(&mut out, &text[i..i + n]);
                    i += n;
                }
            }
            // HTML comment inline `<!-- ... -->`.
            b'<' if text[i..].starts_with("<!--") => {
                if let Some(end) = text[i + 4..].find("-->") {
                    i = i + 4 + end + 3;
                } else {
                    push_text(&mut out, "<");
                    i += 1;
                }
            }
            // `<br>` / `<br/>` / `<br />` line break.
            b'<' if text[i..].len() >= 4
                && (text[i..].starts_with("<br>")
                    || text[i..].starts_with("<br/>")
                    || text[i..].starts_with("<br />")
                    || text[i..].starts_with("<BR>")) =>
            {
                let end = text[i..].find('>').unwrap();
                out.push(Inline::LineBreak);
                i += end + 1;
            }
            // Autolink `<https://...>` or `<mailto:...>`.
            b'<' => {
                if let Some((url, label, next)) = parse_angle_autolink(text, i) {
                    out.push(Inline::Link {
                        label: vec![Inline::Text(label)],
                        url,
                        title: String::new(),
                    });
                    i = next;
                } else {
                    push_text(&mut out, "<");
                    i += 1;
                }
            }
            // Image `![alt](url "title")` or reference image `![alt][ref]`.
            b'!' if bytes.get(i + 1) == Some(&b'[') => {
                if let Some((alt, url, title, next)) = parse_link_or_image(text, i + 1, defs) {
                    out.push(Inline::Image {
                        alt: plain_text(&parse_inlines_depth(&alt, defs, depth + 1)),
                        url,
                        title,
                    });
                    i = next;
                } else {
                    push_text(&mut out, "!");
                    i += 1;
                }
            }
            // Link `[label](url "title")` or `[label][ref]` or `[ref][]`.
            b'[' => {
                if let Some((label_raw, url, title, next)) = parse_link_or_image(text, i, defs) {
                    let label = parse_inlines_depth(&label_raw, defs, depth + 1);
                    out.push(Inline::Link { label, url, title });
                    i = next;
                } else {
                    push_text(&mut out, "[");
                    i += 1;
                }
            }
            // Strikethrough `~~text~~`.
            b'~' if bytes.get(i + 1) == Some(&b'~') => {
                if let Some(close) = find_delim(text, i + 2, "~~", false) {
                    let inner = parse_inlines_depth(&text[i + 2..close], defs, depth + 1);
                    out.push(Inline::Strike(inner));
                    i = close + 2;
                } else {
                    push_text(&mut out, "~~");
                    i += 2;
                }
            }
            // Bold / Italic (`*`, `**`, `***`, `_`, `__`, `___`).
            b'*' | b'_' => {
                let n = bytes[i..].iter().take_while(|&&c| c == b).count().min(3);
                let boundary_before = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
                let can_open = (b == b'*' || boundary_before)
                    && bytes.get(i + n).is_some_and(|&c| c != b' ' && c != b'\t');
                if can_open {
                    let delim = &text[i..i + n];
                    if let Some(close) = find_delim(text, i + n, delim, b == b'_') {
                        let inner = parse_inlines_depth(&text[i + n..close], defs, depth + 1);
                        let node = match n {
                            1 => Inline::Emphasis(inner),
                            2 => Inline::Strong(inner),
                            _ => Inline::Strong(vec![Inline::Emphasis(inner)]),
                        };
                        out.push(node);
                        i = close + n;
                        continue;
                    }
                }
                push_text(&mut out, &text[i..i + 1]);
                i += 1;
            }
            // HTML entity `&amp;`, `&#123;`, etc.
            b'&' => {
                if let Some((decoded, next)) = decode_entity(text, i) {
                    push_text(&mut out, &decoded);
                    i = next;
                } else {
                    push_text(&mut out, "&");
                    i += 1;
                }
            }
            // Bare GFM autolink `https://...` or `http://...`.
            b'h' if (text[i..].starts_with("https://") || text[i..].starts_with("http://"))
                && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) =>
            {
                let end = scan_bare_url(text, i);
                if end > i + 8 {
                    let url = text[i..end].to_string();
                    out.push(Inline::Link {
                        label: vec![Inline::Text(url.clone())],
                        url,
                        title: String::new(),
                    });
                    i = end;
                } else {
                    push_text(&mut out, "h");
                    i += 1;
                }
            }
            _ => {
                let ch = text[i..].chars().next().unwrap();
                let mut buf = [0u8; 4];
                push_text(&mut out, ch.encode_utf8(&mut buf));
                i += ch.len_utf8();
            }
        }
    }
    out
}

fn find_closing_backticks(bytes: &[u8], n: usize) -> Option<usize> {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&c| c == b'`').count();
            if run == n {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn find_delim(text: &str, start: usize, delim: &str, word_boundary: bool) -> Option<usize> {
    let bytes = text.as_bytes();
    let dlen = delim.len();
    let mut i = start;
    while i + dlen <= bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let n = bytes[i..].iter().take_while(|&&c| c == b'`').count();
            if let Some(rel) = find_closing_backticks(&bytes[i + n..], n) {
                i = i + n + rel + n;
                continue;
            }
            i += n;
            continue;
        }
        // Bytes, not `&text[..]`: `i` steps a byte at a time and may sit inside a multi-byte
        // character (`→`, `é`); the delimiters are ASCII, so a match is always on a boundary.
        if &bytes[i..i + dlen] == delim.as_bytes()
            && i > start
            && !matches!(bytes[i - 1], b' ' | b'\t')
            && (!word_boundary
                || bytes
                    .get(i + dlen)
                    .is_none_or(|b| !b.is_ascii_alphanumeric()))
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_angle_autolink(text: &str, start: usize) -> Option<(String, String, usize)> {
    let close = text[start + 1..].find('>')? + start + 1;
    let inner = &text[start + 1..close];
    if inner.contains(char::is_whitespace) || inner.contains('<') {
        return None;
    }
    if inner.starts_with("http://") || inner.starts_with("https://") {
        return Some((inner.to_string(), inner.to_string(), close + 1));
    }
    if let Some(addr) = inner.strip_prefix("mailto:") {
        return Some((inner.to_string(), addr.to_string(), close + 1));
    }
    if inner.contains('@')
        && !inner.starts_with('@')
        && !inner.ends_with('@')
        && inner.contains('.')
    {
        return Some((format!("mailto:{inner}"), inner.to_string(), close + 1));
    }
    None
}

fn scan_bare_url(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut parens = 0i32;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || matches!(b, b'<' | b'>' | b'"' | b'\'') {
            break;
        }
        if b == b'(' {
            parens += 1;
        } else if b == b')' {
            if parens == 0 {
                break;
            }
            parens -= 1;
        }
        i += 1;
    }
    while i > start && matches!(bytes[i - 1], b'.' | b',' | b';' | b':' | b'!' | b'?') {
        i -= 1;
    }
    i
}

/// Parses `[label](url "title")`, `[label][ref]`, `[ref][]`, or `[ref]` starting at `[`.
fn parse_link_or_image(
    text: &str,
    start: usize,
    defs: &HashMap<String, LinkDef>,
) -> Option<(String, String, String, usize)> {
    let bytes = text.as_bytes();
    let mut i = start + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'`' => {
                let n = bytes[i..].iter().take_while(|&&c| c == b'`').count();
                if let Some(rel) = find_closing_backticks(&bytes[i + n..], n) {
                    i = i + n + rel + n;
                } else {
                    i += n;
                }
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    if depth != 0 {
        return None;
    }
    let label = &text[start + 1..i];
    let after = i + 1;

    // Inline link: `[label](dest "title")`.
    if bytes.get(after) == Some(&b'(') {
        let (url, title, end) = parse_inline_dest(text, after + 1)?;
        return Some((label.to_string(), url, title, end));
    }

    // Reference link: `[label][ref]` or `[ref][]`.
    if bytes.get(after) == Some(&b'[') {
        if let Some(rel_close) = text[after + 1..].find(']') {
            let ref_label = &text[after + 1..after + 1 + rel_close];
            let key = if ref_label.is_empty() {
                normalize_ref_label(label)
            } else {
                normalize_ref_label(ref_label)
            };
            if let Some(def) = defs.get(&key) {
                return Some((
                    label.to_string(),
                    def.url.clone(),
                    def.title.clone(),
                    after + 1 + rel_close + 1,
                ));
            }
        }
    }

    // Shortcut reference link: `[ref]`.
    if let Some(def) = defs.get(&normalize_ref_label(label)) {
        return Some((label.to_string(), def.url.clone(), def.title.clone(), after));
    }

    None
}

fn parse_inline_dest(text: &str, start: usize) -> Option<(String, String, usize)> {
    let bytes = text.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let url_start = i;
    let url = if bytes[i] == b'<' {
        i += 1;
        let inner_start = i;
        while i < bytes.len() && bytes[i] != b'>' && bytes[i] != b'\n' {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
            } else {
                i += 1;
            }
        }
        if bytes.get(i) != Some(&b'>') {
            return None;
        }
        let u = unescape_md(&text[inner_start..i]);
        i += 1;
        u
    } else {
        let mut parens = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if i + 1 < bytes.len() => i += 2,
                b'(' => {
                    parens += 1;
                    i += 1;
                }
                b')' => {
                    if parens == 0 {
                        break;
                    }
                    parens -= 1;
                    i += 1;
                }
                b if b.is_ascii_whitespace() => break,
                _ => i += 1,
            }
        }
        unescape_md(&text[url_start..i])
    };
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let mut title = String::new();
    if i < bytes.len() && matches!(bytes[i], b'"' | b'\'') {
        let q = bytes[i];
        i += 1;
        let t_start = i;
        while i < bytes.len() && bytes[i] != q {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
            } else {
                i += 1;
            }
        }
        if bytes.get(i) != Some(&q) {
            return None;
        }
        title = unescape_md(&text[t_start..i]);
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
    }
    if bytes.get(i) != Some(&b')') {
        return None;
    }
    Some((url, title, i + 1))
}

fn unescape_md(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            out.push(bytes[i + 1] as char);
            i += 2;
        } else {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn decode_entity(text: &str, start: usize) -> Option<(String, usize)> {
    let rest = &text[start + 1..];
    let semi = rest.find(';')?;
    if semi == 0 || semi > 12 {
        return None;
    }
    let name = &rest[..semi];
    let decoded = match name {
        "amp" => "&".to_string(),
        "lt" => "<".to_string(),
        "gt" => ">".to_string(),
        "quot" => "\"".to_string(),
        "apos" => "'".to_string(),
        "nbsp" => "\u{00A0}".to_string(),
        "mdash" => "—".to_string(),
        "ndash" => "–".to_string(),
        "hellip" => "…".to_string(),
        "copy" => "©".to_string(),
        "reg" => "®".to_string(),
        "trade" => "™".to_string(),
        "times" => "×".to_string(),
        "rarr" => "→".to_string(),
        "larr" => "←".to_string(),
        _ if name.starts_with("#x") || name.starts_with("#X") => {
            let code = u32::from_str_radix(&name[2..], 16).ok()?;
            char::from_u32(code)?.to_string()
        }
        _ if name.starts_with('#') => {
            let code = name[1..].parse::<u32>().ok()?;
            char::from_u32(code)?.to_string()
        }
        _ => return None,
    };
    Some((decoded, start + 1 + semi + 1))
}

/// Extracts plain text from inline spans (for heading slugs, outline titles, image alt text).
pub fn plain_text(spans: &[Inline]) -> String {
    let mut out = String::new();
    for s in spans {
        match s {
            Inline::Text(t) | Inline::Code(t) => out.push_str(t),
            Inline::Strong(v) | Inline::Emphasis(v) | Inline::Strike(v) => {
                out.push_str(&plain_text(v));
            }
            Inline::Link { label, .. } => out.push_str(&plain_text(label)),
            Inline::Image { alt, .. } => out.push_str(alt),
            Inline::LineBreak => out.push(' '),
        }
    }
    out
}

/// GitHub-compatible heading anchor slug (`"Hello, World!"` -> `"hello-world"`).
pub fn slugify(title: &str) -> String {
    let mut out = String::new();
    for ch in title.trim().chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        } else if ch == ' ' || ch == '-' {
            out.push('-');
        }
    }
    out
}

fn unique_slug(title: &str, counts: &mut HashMap<String, usize>) -> String {
    let base = slugify(title);
    let n = counts.entry(base.clone()).or_insert(0);
    let slug = if *n == 0 {
        base
    } else {
        format!("{base}-{}", *n)
    };
    *n += 1;
    slug
}

// ---------------------------------------------------------------------------------------------
// Standalone HTML export.

/// Renders a parsed Markdown document to a self-contained HTML5 page with clean typography and
/// automatic dark/light styling.
pub fn to_html(doc: &ParsedDoc, title: &str) -> String {
    let mut out = String::with_capacity(4096);
    let _ = writeln!(out, "<!DOCTYPE html>");
    let _ = writeln!(out, "<html lang=\"en\">");
    let _ = writeln!(out, "<head>");
    let _ = writeln!(out, "<meta charset=\"utf-8\">");
    let _ = writeln!(
        out,
        "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">"
    );
    out.push_str("<title>");
    push_html_escaped(&mut out, title);
    out.push_str("</title>\n<style>\n");
    out.push_str(EXPORT_CSS);
    out.push_str("</style>\n</head>\n<body>\n<main class=\"markdown-body\">\n");
    write_blocks_html(&mut out, &doc.blocks);
    out.push_str("</main>\n</body>\n</html>\n");
    out
}

/// Streams a document of any size to a standalone HTML5 page in bounded chunks, reporting progress
/// and checking `cancel`. Returns `Ok(true)` if finished or `Ok(false)` if cancelled.
pub fn write_html_streaming<W: IoWrite>(
    buf: &TextBuf,
    title: &str,
    progress: &Progress,
    cancel: &CancelToken,
    out: &mut W,
) -> io::Result<bool> {
    const CHUNK_SOFT: usize = 256 * 1024;
    const CHUNK_HARD: usize = 512 * 1024;

    let mut head = String::with_capacity(2048);
    let _ = writeln!(head, "<!DOCTYPE html>");
    let _ = writeln!(head, "<html lang=\"en\">");
    let _ = writeln!(head, "<head>");
    let _ = writeln!(head, "<meta charset=\"utf-8\">");
    let _ = writeln!(
        head,
        "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">"
    );
    head.push_str("<title>");
    push_html_escaped(&mut head, title);
    head.push_str("</title>\n<style>\n");
    head.push_str(EXPORT_CSS);
    head.push_str("</style>\n</head>\n<body>\n<main class=\"markdown-body\">\n");
    out.write_all(head.as_bytes())?;

    let mut reader = LineReader::new(buf);
    let mut chunk = String::new();
    let mut html_buf = String::new();
    let mut slug_counts: HashMap<String, usize> = HashMap::new();
    let mut defs: HashMap<String, LinkDef> = HashMap::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut headings = Vec::new();
    let mut lines_seen = 0u64;

    let flush_chunk = |chunk: &mut String,
                       html_buf: &mut String,
                       defs: &mut HashMap<String, LinkDef>,
                       slug_counts: &mut HashMap<String, usize>,
                       headings: &mut Vec<Heading>,
                       cancel: &CancelToken,
                       out: &mut W|
     -> io::Result<bool> {
        if chunk.is_empty() {
            return Ok(true);
        }
        let lines = split_lines(chunk, 0);
        for (k, v) in collect_link_defs(&lines) {
            defs.entry(k).or_insert(v);
        }
        let Some(blocks) = parse_blocks(&lines, defs, slug_counts, headings, cancel) else {
            return Ok(false);
        };
        headings.clear();
        html_buf.clear();
        write_blocks_html(html_buf, &blocks);
        out.write_all(html_buf.as_bytes())?;
        chunk.clear();
        Ok(true)
    };

    while let Some((_off, raw)) = reader.next()? {
        let line = buf.codec.decode_lossy(raw);
        lines_seen += 1;
        if lines_seen & 255 == 0 {
            if cancel.is_cancelled() {
                return Ok(false);
            }
            progress.set_done(reader.taken());
        }
        let t = line.trim_start();
        if let Some((ch, n)) = fence {
            if is_closing_fence(t, ch, n) && leading_spaces(&line) <= 3 {
                fence = None;
            }
        } else if let Some((ch, n, _)) = parse_opening_fence(&line) {
            fence = Some((ch, n));
        }

        chunk.push_str(&line);
        chunk.push('\n');

        let safe_split = fence.is_none() && line.trim().is_empty() && chunk.len() >= CHUNK_SOFT;
        if safe_split || chunk.len() >= CHUNK_HARD {
            if !flush_chunk(
                &mut chunk,
                &mut html_buf,
                &mut defs,
                &mut slug_counts,
                &mut headings,
                cancel,
                out,
            )? {
                return Ok(false);
            }
            progress.set_done(reader.taken());
        }
    }

    if !flush_chunk(
        &mut chunk,
        &mut html_buf,
        &mut defs,
        &mut slug_counts,
        &mut headings,
        cancel,
        out,
    )? {
        return Ok(false);
    }

    out.write_all(b"</main>\n</body>\n</html>\n")?;
    progress.set_done(buf.len());
    Ok(true)
}

const EXPORT_CSS: &str = r#":root { color-scheme: light dark; }
body { font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; line-height: 1.6; margin: 0; padding: 2rem 1.25rem; color: #1f2328; background: #ffffff; }
@media (prefers-color-scheme: dark) {
  body { color: #e6edf3; background: #0d1117; }
  a { color: #58a6ff; }
  code, pre { background: #161b22; }
  blockquote { border-color: #3d444d; color: #9198a1; }
  table th, table td { border-color: #30363d; }
  table tr:nth-child(2n) { background: #161b22; }
  hr { border-color: #30363d; }
}
.markdown-body { max-width: 860px; margin: 0 auto; }
h1, h2, h3, h4, h5, h6 { margin-top: 1.5em; margin-bottom: .5em; font-weight: 600; line-height: 1.25; }
h1, h2 { padding-bottom: .3em; border-bottom: 1px solid #d0d7de33; }
code { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: .9em; padding: .15em .35em; border-radius: 4px; background: #f6f8fa; }
pre { padding: 1em; overflow-x: auto; border-radius: 6px; background: #f6f8fa; }
pre code { padding: 0; background: transparent; }
blockquote { margin: 1em 0; padding: .25em 1em; border-left: 4px solid #d0d7de; color: #59636e; }
.alert { border-left: 4px solid #0969da; padding: .5em 1em; margin: 1em 0; border-radius: 0 6px 6px 0; }
.alert-title { font-weight: 600; margin-bottom: .25em; }
.alert-tip { border-color: #1a7f37; }
.alert-important { border-color: #8250df; }
.alert-warning { border-color: #9a6700; }
.alert-caution { border-color: #cf222e; }
table { border-collapse: collapse; margin: 1em 0; width: auto; max-width: 100%; overflow: auto; }
th, td { border: 1px solid #d0d7de; padding: 6px 13px; }
th { font-weight: 600; }
tr:nth-child(2n) { background: #f6f8fa; }
hr { border: 0; border-top: 1px solid #d0d7de; margin: 1.5em 0; }
ul.task-list { list-style: none; padding-left: 1.25em; }
img { max-width: 100%; }
"#;

fn write_blocks_html(out: &mut String, blocks: &[Block]) {
    for b in blocks {
        match &b.kind {
            BlockKind::Heading { level, spans, slug } => {
                let lv = (*level).clamp(1, 6);
                out.push_str(&format!("<h{lv} id=\""));
                push_html_escaped(out, slug);
                out.push_str("\">");
                write_inlines_html(out, spans);
                let _ = writeln!(out, "</h{lv}>");
            }
            BlockKind::Paragraph(spans) => {
                out.push_str("<p>");
                write_inlines_html(out, spans);
                out.push_str("</p>\n");
            }
            BlockKind::CodeBlock { lang, code } => {
                if lang.is_empty() {
                    out.push_str("<pre><code>");
                } else {
                    out.push_str("<pre><code class=\"language-");
                    push_html_escaped(out, lang);
                    out.push_str("\">");
                }
                push_html_escaped(out, code);
                out.push_str("</code></pre>\n");
            }
            BlockKind::BlockQuote { alert, blocks } => {
                if let Some(a) = alert {
                    let _ = writeln!(
                        out,
                        "<div class=\"alert alert-{}\"><div class=\"alert-title\">{}</div>",
                        a.css_class(),
                        a.title()
                    );
                    write_blocks_html(out, blocks);
                    out.push_str("</div>\n");
                } else {
                    out.push_str("<blockquote>\n");
                    write_blocks_html(out, blocks);
                    out.push_str("</blockquote>\n");
                }
            }
            BlockKind::List {
                ordered,
                start,
                items,
            } => {
                let has_tasks = items.iter().any(|it| it.task.is_some());
                if *ordered {
                    if *start != 1 {
                        let _ = writeln!(out, "<ol start=\"{start}\">");
                    } else {
                        out.push_str("<ol>\n");
                    }
                } else if has_tasks {
                    out.push_str("<ul class=\"task-list\">\n");
                } else {
                    out.push_str("<ul>\n");
                }
                for it in items {
                    out.push_str("<li>");
                    if let Some(tb) = &it.task {
                        let checked = if tb.checked { " checked" } else { "" };
                        let _ = write!(out, "<input type=\"checkbox\" disabled{checked}> ");
                    }
                    if it.blocks.len() == 1 {
                        if let BlockKind::Paragraph(spans) = &it.blocks[0].kind {
                            write_inlines_html(out, spans);
                            out.push_str("</li>\n");
                            continue;
                        }
                    }
                    write_blocks_html(out, &it.blocks);
                    out.push_str("</li>\n");
                }
                out.push_str(if *ordered { "</ol>\n" } else { "</ul>\n" });
            }
            BlockKind::Table {
                alignments,
                header,
                rows,
            } => {
                out.push_str("<table>\n<thead>\n<tr>");
                for (col, cell) in header.iter().enumerate() {
                    write_align_attr(out, "th", alignments.get(col).copied());
                    write_inlines_html(out, cell);
                    out.push_str("</th>");
                }
                out.push_str("</tr>\n</thead>\n<tbody>\n");
                for row in rows {
                    out.push_str("<tr>");
                    for (col, cell) in row.iter().enumerate() {
                        write_align_attr(out, "td", alignments.get(col).copied());
                        write_inlines_html(out, cell);
                        out.push_str("</td>");
                    }
                    out.push_str("</tr>\n");
                }
                out.push_str("</tbody>\n</table>\n");
            }
            BlockKind::ThematicBreak => out.push_str("<hr>\n"),
        }
    }
}

fn write_align_attr(out: &mut String, tag: &str, align: Option<Align>) {
    match align {
        Some(Align::Center) => {
            let _ = write!(out, "<{tag} style=\"text-align:center\">");
        }
        Some(Align::Right) => {
            let _ = write!(out, "<{tag} style=\"text-align:right\">");
        }
        _ => {
            let _ = write!(out, "<{tag}>");
        }
    }
}

fn write_inlines_html(out: &mut String, spans: &[Inline]) {
    for s in spans {
        match s {
            Inline::Text(t) => push_html_escaped(out, t),
            Inline::Strong(v) => {
                out.push_str("<strong>");
                write_inlines_html(out, v);
                out.push_str("</strong>");
            }
            Inline::Emphasis(v) => {
                out.push_str("<em>");
                write_inlines_html(out, v);
                out.push_str("</em>");
            }
            Inline::Strike(v) => {
                out.push_str("<del>");
                write_inlines_html(out, v);
                out.push_str("</del>");
            }
            Inline::Code(c) => {
                out.push_str("<code>");
                push_html_escaped(out, c);
                out.push_str("</code>");
            }
            Inline::Link { label, url, title } => {
                out.push_str("<a href=\"");
                push_html_escaped(out, safe_url(url));
                out.push('"');
                if !title.is_empty() {
                    out.push_str(" title=\"");
                    push_html_escaped(out, title);
                    out.push('"');
                }
                out.push('>');
                write_inlines_html(out, label);
                out.push_str("</a>");
            }
            Inline::Image { alt, url, title } => {
                out.push_str("<img src=\"");
                push_html_escaped(out, safe_url(url));
                out.push_str("\" alt=\"");
                push_html_escaped(out, alt);
                out.push('"');
                if !title.is_empty() {
                    out.push_str(" title=\"");
                    push_html_escaped(out, title);
                    out.push('"');
                }
                out.push('>');
            }
            Inline::LineBreak => out.push_str("<br>\n"),
        }
    }
}

/// The address as written, or `#` for one that would run a script in the exported page.
fn safe_url(url: &str) -> &str {
    // Browsers skip control characters and spaces inside a scheme.
    let scheme: String = url
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .take_while(|&c| c != ':')
        .take(16)
        .collect::<String>()
        .to_ascii_lowercase();
    match scheme.as_str() {
        "javascript" | "vbscript" | "data" if url.contains(':') => "#",
        _ => url,
    }
}

fn push_html_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Markdown editing helpers (smart Enter, inline formatting, table formatting, heading folds).

/// Action taken when pressing Enter inside a Markdown document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SmartEnter {
    /// Normal newline with regular indentation.
    Default,
    /// Insert this continuation prefix after the newline (e.g. `"- "`, `"2. "`, `"- [ ] "`, `"> "`).
    Continue(String),
    /// The current line is an empty list/quote marker of `bytes` length: remove those bytes instead
    /// of inserting another empty marker.
    ClearLinePrefix(usize),
}

/// Decides what pressing Enter at the end of `line_before_caret` should do in Markdown.
/// `line_before_caret` is the text of the current line from column 0 up to the caret, and
/// `line_after_caret` is the text on the same line after the caret.
pub fn smart_enter(line_before_caret: &str, line_after_caret: &str) -> SmartEnter {
    let lead_bytes = line_before_caret
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    let indent = &line_before_caret[..lead_bytes];
    let rest = &line_before_caret[lead_bytes..];

    // Blockquote: `> ` (single or nested `> > `).
    if rest.starts_with('>') {
        let mut q = rest;
        let mut prefix = String::from(indent);
        while let Some(r) = q.strip_prefix('>') {
            prefix.push('>');
            if let Some(r2) = r.strip_prefix(' ') {
                prefix.push(' ');
                q = r2;
            } else {
                q = r;
            }
        }
        if q.trim().is_empty() && line_after_caret.trim().is_empty() {
            return SmartEnter::ClearLinePrefix(line_before_caret.len());
        }
        if !prefix.ends_with(' ') {
            prefix.push(' ');
        }
        return SmartEnter::Continue(prefix);
    }

    // Unordered list + optional task checkbox (`- `, `* `, `+ `, `- [ ] `, `- [x] `).
    if let Some(first) = rest.as_bytes().first().copied() {
        if matches!(first, b'-' | b'*' | b'+') && rest.as_bytes().get(1) == Some(&b' ') {
            let after = &rest[2..];
            // Task item: `- [ ] ` / `- [x] ` / `- [X] `
            if after.len() >= 3
                && after.as_bytes()[0] == b'['
                && after.as_bytes()[2] == b']'
                && matches!(after.as_bytes()[1], b' ' | b'x' | b'X')
                && (after.len() == 3 || after.as_bytes()[3] == b' ')
            {
                let item_body = if after.len() >= 4 { &after[4..] } else { "" };
                if item_body.trim().is_empty() && line_after_caret.trim().is_empty() {
                    return SmartEnter::ClearLinePrefix(line_before_caret.len());
                }
                return SmartEnter::Continue(format!("{indent}{} [ ] ", first as char));
            }
            if after.trim().is_empty() && line_after_caret.trim().is_empty() {
                return SmartEnter::ClearLinePrefix(line_before_caret.len());
            }
            return SmartEnter::Continue(format!("{indent}{} ", first as char));
        }
    }

    // Ordered list (`1. `, `2) `).
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=9).contains(&digits) {
        if let (Some(&delim), Some(&b' ')) =
            (rest.as_bytes().get(digits), rest.as_bytes().get(digits + 1))
        {
            if delim == b'.' || delim == b')' {
                let after = &rest[digits + 2..];
                if after.trim().is_empty() && line_after_caret.trim().is_empty() {
                    return SmartEnter::ClearLinePrefix(line_before_caret.len());
                }
                if let Ok(n) = rest[..digits].parse::<u64>() {
                    return SmartEnter::Continue(format!("{indent}{}{} ", n + 1, delim as char));
                }
            }
        }
    }

    SmartEnter::Default
}

/// Wraps or unwraps `selected` with symmetric Markdown markers (e.g. `**`, `*`, `~~`, `` ` ``).
/// Returns `(replacement_text, selection_start_in_replacement, selection_end_in_replacement)`.
pub fn toggle_inline_wrap(
    selected: &str,
    marker: &str,
    placeholder: &str,
) -> (String, usize, usize) {
    if selected.is_empty() {
        let out = format!("{marker}{placeholder}{marker}");
        let start = marker.len();
        let end = start + placeholder.len();
        return (out, start, end);
    }
    if selected.len() >= marker.len() * 2
        && selected.starts_with(marker)
        && selected.ends_with(marker)
    {
        let inner = &selected[marker.len()..selected.len() - marker.len()];
        return (inner.to_string(), 0, inner.len());
    }
    let out = format!("{marker}{selected}{marker}");
    let start = marker.len();
    let end = start + selected.len();
    (out, start, end)
}

/// Toggles an ATX heading of `level` (`1..=6`) on a single line.
/// If the line already starts with that exact level, removes the heading prefix; if it has another
/// heading level, replaces it; otherwise prepends `"### "`.
pub fn toggle_heading_line(line: &str, level: u8) -> String {
    let lv = level.clamp(1, 6) as usize;
    let lead = line.bytes().take_while(|&b| b == b' ').count();
    let rest = &line[lead..];
    let existing = rest.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&existing) && rest.as_bytes().get(existing) == Some(&b' ') {
        let body = &rest[existing + 1..];
        if existing == lv {
            format!("{}{body}", &line[..lead])
        } else {
            format!("{}{} {body}", &line[..lead], "#".repeat(lv))
        }
    } else {
        format!("{}{} {rest}", &line[..lead], "#".repeat(lv))
    }
}

/// Toggles a line prefix (`"- "`, `"> "`, `"- [ ] "`) across all selected lines, or numbers lines
/// (`"1. "`, `"2. "`, …) when `ordered` is true.
pub fn toggle_lines_prefix(text: &str, prefix: &str, ordered: bool) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    if ordered {
        let all_numbered = lines.iter().all(|l| {
            let t = l.trim_start();
            let d = t.bytes().take_while(|b| b.is_ascii_digit()).count();
            d > 0 && t.as_bytes().get(d) == Some(&b'.') && t.as_bytes().get(d + 1) == Some(&b' ')
        });
        let mut out = Vec::with_capacity(lines.len());
        for (idx, l) in lines.iter().enumerate() {
            let lead = l.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
            let rest = &l[lead..];
            if all_numbered {
                let d = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                out.push(format!("{}{}", &l[..lead], &rest[d + 2..]));
            } else {
                out.push(format!("{}{}. {rest}", &l[..lead], idx + 1));
            }
        }
        return out.join("\n");
    }
    let all_have = lines.iter().all(|l| l.trim_start().starts_with(prefix));
    let mut out = Vec::with_capacity(lines.len());
    for l in lines {
        let lead = l.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
        let rest = &l[lead..];
        if all_have {
            if let Some(stripped) = rest.strip_prefix(prefix) {
                out.push(format!("{}{stripped}", &l[..lead]));
            } else {
                out.push(l.to_string());
            }
        } else {
            out.push(format!("{}{prefix}{rest}", &l[..lead]));
        }
    }
    out.join("\n")
}

/// Pretty-formats a Markdown pipe table (aligning column widths and separator dashes).
/// Returns `None` if `table_text` is not a valid Markdown table (needs at least header + delimiter).
pub fn format_table(table_text: &str) -> Option<String> {
    let raw_lines: Vec<&str> = table_text
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if raw_lines.len() < 2 {
        return None;
    }
    let aligns = parse_table_delimiter(raw_lines[1])?;
    let ncols = aligns.len();
    let mut rows: Vec<Vec<String>> = Vec::with_capacity(raw_lines.len() - 1);
    for (idx, line) in raw_lines.iter().enumerate() {
        if idx == 1 {
            continue;
        }
        let mut cells = split_table_cells(line);
        cells.resize(ncols, String::new());
        cells.truncate(ncols);
        rows.push(cells);
    }
    let mut widths = vec![3usize; ncols];
    for row in &rows {
        for (c, cell) in row.iter().enumerate() {
            widths[c] = widths[c].max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for (r_idx, row) in rows.iter().enumerate() {
        out.push('|');
        for (c, cell) in row.iter().enumerate() {
            let pad = widths[c].saturating_sub(cell.chars().count());
            out.push(' ');
            match aligns[c] {
                Align::Right => {
                    for _ in 0..pad {
                        out.push(' ');
                    }
                    out.push_str(cell);
                }
                Align::Center => {
                    let left = pad / 2;
                    let right = pad - left;
                    for _ in 0..left {
                        out.push(' ');
                    }
                    out.push_str(cell);
                    for _ in 0..right {
                        out.push(' ');
                    }
                }
                Align::Left => {
                    out.push_str(cell);
                    for _ in 0..pad {
                        out.push(' ');
                    }
                }
            }
            out.push_str(" |");
        }
        if r_idx == 0 {
            out.push('\n');
            out.push('|');
            for (c, align) in aligns.iter().enumerate() {
                let w = widths[c];
                out.push(' ');
                match align {
                    Align::Left => {
                        for _ in 0..w {
                            out.push('-');
                        }
                    }
                    Align::Center => {
                        out.push(':');
                        for _ in 0..w.saturating_sub(2).max(1) {
                            out.push('-');
                        }
                        out.push(':');
                    }
                    Align::Right => {
                        for _ in 0..w.saturating_sub(1).max(2) {
                            out.push('-');
                        }
                        out.push(':');
                    }
                }
                out.push_str(" |");
            }
        }
        if r_idx + 1 < rows.len() {
            out.push('\n');
        }
    }
    Some(out)
}

/// Finds the byte range `(heading_start, section_end)` of the Markdown heading section containing
/// or starting at `caret` in `text`, suitable for code folding.
pub fn heading_fold_range(text: &str, caret: usize) -> Option<(usize, usize)> {
    let lines = split_lines(text, 0);
    let mut fence: Option<(u8, usize)> = None;
    let mut headings: Vec<(usize, u8, u64)> = Vec::new();
    for (idx, l) in lines.iter().enumerate() {
        let t = l.text.trim_start();
        if let Some((ch, n)) = fence {
            if is_closing_fence(t, ch, n) && leading_spaces(l.text) <= 3 {
                fence = None;
            }
            continue;
        }
        if let Some((ch, n, _)) = parse_opening_fence(l.text) {
            fence = Some((ch, n));
            continue;
        }
        if let Some((lv, _)) = parse_atx_heading(l.text) {
            headings.push((idx, lv, l.start));
        }
    }
    let caret_u64 = caret as u64;
    // Find the last heading at or before the caret.
    let pos = headings.partition_point(|&(_, _, start)| start <= caret_u64);
    if pos == 0 {
        return None;
    }
    let (h_line_idx, h_level, h_start) = headings[pos - 1];
    // Find the next heading with level <= h_level.
    let end_line_idx = headings[pos..]
        .iter()
        .find(|&&(_, lv, _)| lv <= h_level)
        .map(|&(idx, _, _)| idx)
        .unwrap_or(lines.len());
    // Trim trailing blank lines from the folded section.
    let mut last = end_line_idx;
    while last > h_line_idx + 1 && lines[last - 1].text.trim().is_empty() {
        last -= 1;
    }
    if last <= h_line_idx + 1 {
        return None;
    }
    let end = lines[last - 1].end as usize;
    Some((h_start as usize, end))
}

/// Streams a `TextBuf` line-by-line (never reading the whole file into memory) to find the fold
/// range `(heading_start, section_end)` for the Markdown heading section containing `caret`.
pub fn heading_fold_range_in_buf(
    buf: &TextBuf,
    caret: u64,
    cancel: &CancelToken,
) -> Option<(u64, u64)> {
    let mut reader = LineReader::new(buf);
    let mut fence: Option<(u8, usize)> = None;
    let mut target: Option<(u8, u64, u64)> = None; // (level, heading_start, heading_end)
    let mut last_non_blank_end: u64 = 0;
    let mut lines_seen = 0u64;

    while let Ok(Some((off, raw))) = reader.next() {
        lines_seen += 1;
        if lines_seen & 511 == 0 && cancel.is_cancelled() {
            return None;
        }
        let line_end = off + raw.len() as u64;
        // Only the leading bytes are needed for fence / ATX heading / blank checks.
        let prefix = &raw[..raw.len().min(256)];
        let text = buf.codec.decode_lossy(prefix);
        let trimmed = text.trim_start();
        if let Some((ch, n)) = fence {
            if is_closing_fence(trimmed, ch, n) && leading_spaces(&text) <= 3 {
                fence = None;
            }
            if target.is_some() && !text.trim().is_empty() {
                last_non_blank_end = line_end;
            }
            continue;
        }
        if let Some((ch, n, _)) = parse_opening_fence(&text) {
            fence = Some((ch, n));
            if target.is_some() {
                last_non_blank_end = line_end;
            }
            continue;
        }
        if let Some((lv, _)) = parse_atx_heading(&text) {
            if off <= caret {
                target = Some((lv, off, line_end));
                last_non_blank_end = line_end;
            } else if let Some((t_lv, t_start, t_end)) = target {
                if lv <= t_lv {
                    return (last_non_blank_end > t_end).then_some((t_start, last_non_blank_end));
                }
                last_non_blank_end = line_end;
            } else {
                // First heading is after caret.
                return None;
            }
        } else if target.is_some() && !text.trim().is_empty() {
            last_non_blank_end = line_end;
        }
    }
    let (_, t_start, t_end) = target?;
    (last_non_blank_end > t_end).then_some((t_start, last_non_blank_end))
}

/// Streams a `TextBuf` line-by-line to collect fold ranges for all Markdown headings of `level`
/// (`1` = `#`, `2` = `##`), bounded by `max_folds` and respecting `cancel`.
pub fn heading_folds_at_level(
    buf: &TextBuf,
    level: u8,
    max_folds: usize,
    cancel: &CancelToken,
) -> (Vec<(u64, u64)>, bool) {
    let mut reader = LineReader::new(buf);
    let mut fence: Option<(u8, usize)> = None;
    let mut open: Option<(u64, u64)> = None; // (heading_start, heading_end)
    let mut last_non_blank_end: u64 = 0;
    let mut out = Vec::new();
    let mut capped = false;
    let mut lines_seen = 0u64;

    while let Ok(Some((off, raw))) = reader.next() {
        lines_seen += 1;
        if lines_seen & 511 == 0 && cancel.is_cancelled() {
            return (Vec::new(), false);
        }
        let line_end = off + raw.len() as u64;
        let prefix = &raw[..raw.len().min(256)];
        let text = buf.codec.decode_lossy(prefix);
        let trimmed = text.trim_start();
        if let Some((ch, n)) = fence {
            if is_closing_fence(trimmed, ch, n) && leading_spaces(&text) <= 3 {
                fence = None;
            }
            if open.is_some() && !text.trim().is_empty() {
                last_non_blank_end = line_end;
            }
            continue;
        }
        if let Some((ch, n, _)) = parse_opening_fence(&text) {
            fence = Some((ch, n));
            if open.is_some() {
                last_non_blank_end = line_end;
            }
            continue;
        }
        if let Some((lv, _)) = parse_atx_heading(&text) {
            if lv <= level {
                if let Some((s, h_end)) = open.take() {
                    if last_non_blank_end > h_end {
                        if out.len() >= max_folds {
                            capped = true;
                            break;
                        }
                        out.push((s, last_non_blank_end));
                    }
                }
            }
            if lv == level {
                open = Some((off, line_end));
                last_non_blank_end = line_end;
            } else if open.is_some() {
                last_non_blank_end = line_end;
            }
        } else if open.is_some() && !text.trim().is_empty() {
            last_non_blank_end = line_end;
        }
    }
    if !capped {
        if let Some((s, h_end)) = open {
            if last_non_blank_end > h_end {
                if out.len() >= max_folds {
                    capped = true;
                } else {
                    out.push((s, last_non_blank_end));
                }
            }
        }
    }
    (out, capped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_and_slugs() {
        let md = "# Hello World\n## Sub Section\n## Sub Section\nSetext Title\n===\n";
        let doc = parse(md);
        assert_eq!(doc.headings.len(), 4);
        assert_eq!(doc.headings[0].level, 1);
        assert_eq!(doc.headings[0].slug, "hello-world");
        assert_eq!(doc.headings[1].slug, "sub-section");
        assert_eq!(doc.headings[2].slug, "sub-section-1");
        assert_eq!(doc.headings[3].level, 1);
        assert_eq!(doc.headings[3].text, "Setext Title");
    }

    #[test]
    fn inline_formatting_and_intraword_underscores() {
        let doc = parse("Some **bold**, *italic*, ~~strike~~, `code`, and snake_case_word.");
        assert_eq!(doc.blocks.len(), 1);
        let BlockKind::Paragraph(spans) = &doc.blocks[0].kind else {
            panic!("expected paragraph");
        };
        assert!(spans.iter().any(|s| matches!(s, Inline::Strong(_))));
        assert!(spans.iter().any(|s| matches!(s, Inline::Emphasis(_))));
        assert!(spans.iter().any(|s| matches!(s, Inline::Strike(_))));
        assert!(spans
            .iter()
            .any(|s| matches!(s, Inline::Code(c) if c == "code")));
        assert!(plain_text(spans).contains("snake_case_word"));
    }

    #[test]
    fn task_list_checkbox_offsets() {
        let md = "- [ ] todo\n- [x] done\n";
        let doc = parse(md);
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert_eq!(items.len(), 2);
        let t0 = items[0].task.as_ref().unwrap();
        let t1 = items[1].task.as_ref().unwrap();
        assert!(!t0.checked);
        assert!(t1.checked);
        assert_eq!(md.as_bytes()[t0.check_offset as usize], b' ');
        assert_eq!(md.as_bytes()[t1.check_offset as usize], b'x');
    }

    #[test]
    fn gfm_table_with_alignments_and_escaped_pipes() {
        let md = "| Name | Count | Ratio |\n|:---|:---:|---:|\n| a\\|b | 42 | 1.5 |\n";
        let doc = parse(md);
        let BlockKind::Table {
            alignments,
            header,
            rows,
        } = &doc.blocks[0].kind
        else {
            panic!("expected table");
        };
        assert_eq!(alignments, &[Align::Left, Align::Center, Align::Right]);
        assert_eq!(plain_text(&header[0]), "Name");
        assert_eq!(plain_text(&rows[0][0]), "a|b");
        assert_eq!(plain_text(&rows[0][2]), "1.5");
    }

    #[test]
    fn fenced_code_blocks_and_alerts() {
        let md = "> [!WARNING]\n> Watch out!\n\n```rust\n# not a heading\nfn main() {}\n```\n";
        let doc = parse(md);
        assert_eq!(doc.headings.len(), 0);
        assert!(matches!(
            doc.blocks[0].kind,
            BlockKind::BlockQuote {
                alert: Some(AlertKind::Warning),
                ..
            }
        ));
        assert!(matches!(
            &doc.blocks[1].kind,
            BlockKind::CodeBlock { lang, code } if lang == "rust" && code.contains("fn main()")
        ));
    }

    #[test]
    fn links_reference_and_autolinks() {
        let md = "See [BigText][bt] and <https://example.com> and https://rust-lang.org.\n\n[bt]: https://github.com \"GitHub\"\n";
        let doc = parse(md);
        assert_eq!(doc.blocks.len(), 1);
        let BlockKind::Paragraph(spans) = &doc.blocks[0].kind else {
            panic!("expected paragraph");
        };
        let urls: Vec<&str> = spans
            .iter()
            .filter_map(|s| match s {
                Inline::Link { url, .. } => Some(url.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://github.com",
                "https://example.com",
                "https://rust-lang.org"
            ]
        );
    }

    #[test]
    fn html_export_escapes_and_renders() {
        let doc = parse("# Title <1>\n\n**Bold** & `code`.\n\n- [x] Done\n");
        let html = to_html(&doc, "Test <doc>");
        assert!(html.contains("<title>Test &lt;doc&gt;</title>"));
        assert!(html.contains("<h1 id=\"title-1\">Title &lt;1&gt;</h1>"));
        assert!(html.contains("<strong>Bold</strong> &amp; <code>code</code>."));
        assert!(html.contains("<input type=\"checkbox\" disabled checked>"));
    }

    #[test]
    fn smart_enter_continuations() {
        assert_eq!(
            smart_enter("  - item", ""),
            SmartEnter::Continue("  - ".into())
        );
        assert_eq!(smart_enter("  - ", ""), SmartEnter::ClearLinePrefix(4));
        assert_eq!(
            smart_enter("- [x] done", ""),
            SmartEnter::Continue("- [ ] ".into())
        );
        assert_eq!(smart_enter("- [ ] ", ""), SmartEnter::ClearLinePrefix(6));
        assert_eq!(
            smart_enter("3. third", ""),
            SmartEnter::Continue("4. ".into())
        );
        assert_eq!(
            smart_enter("> quote", ""),
            SmartEnter::Continue("> ".into())
        );
        assert_eq!(smart_enter("plain text", ""), SmartEnter::Default);
    }

    #[test]
    fn formatting_helpers() {
        assert_eq!(
            toggle_inline_wrap("hello", "**", "bold"),
            ("**hello**".into(), 2, 7)
        );
        assert_eq!(
            toggle_inline_wrap("**hello**", "**", "bold"),
            ("hello".into(), 0, 5)
        );
        assert_eq!(toggle_heading_line("Title", 2), "## Title");
        assert_eq!(toggle_heading_line("## Title", 2), "Title");
        assert_eq!(toggle_heading_line("## Title", 3), "### Title");
        assert_eq!(toggle_lines_prefix("a\nb", "- ", false), "- a\n- b");
        assert_eq!(toggle_lines_prefix("- a\n- b", "- ", false), "a\nb");
        assert_eq!(toggle_lines_prefix("a\nb", "", true), "1. a\n2. b");
        let formatted = format_table("| a | longer |\n|---|---:|\n| 1234 | 5 |\n").unwrap();
        assert_eq!(
            formatted,
            "| a    | longer |\n| ---- | -----: |\n| 1234 |      5 |"
        );
    }

    #[test]
    fn heading_folding_skips_fences() {
        let md = "# One\ntext\n```sh\n# comment\n```\nmore\n## Sub\nchild\n# Two\nend\n";
        let (s, e) = heading_fold_range(md, 0).unwrap();
        assert_eq!(s, 0);
        assert_eq!(
            &md[s..e],
            "# One\ntext\n```sh\n# comment\n```\nmore\n## Sub\nchild"
        );
        let (s2, e2) = heading_fold_range(md, md.find("## Sub").unwrap()).unwrap();
        assert_eq!(&md[s2..e2], "## Sub\nchild");
    }

    #[test]
    fn giant_single_line_is_bounded() {
        let long = "a".repeat(MAX_LINE_BYTES * 3);
        let doc = parse(&long);
        assert_eq!(doc.blocks.len(), 1);
        let BlockKind::Paragraph(spans) = &doc.blocks[0].kind else {
            panic!("expected paragraph");
        };
        assert_eq!(plain_text(spans).len(), MAX_LINE_BYTES);
    }

    #[test]
    fn streaming_html_and_heading_folds() {
        use crate::encoding::Codec;
        use crate::file::{OpenMode, Source};
        use crate::index::LineIndex;
        use std::sync::Arc;

        let md = "# One\ntext\n```sh\n# comment\n```\nmore\n## Sub\nchild\n# Two\nend\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        std::fs::write(&path, md).unwrap();
        let src = Arc::new(Source::open(&path, OpenMode::Auto).unwrap());
        let buf = TextBuf::new(src, LineIndex::new(md.len() as u64), Codec::utf8());

        // Streaming HTML export.
        let mut out = Vec::new();
        let prog = Progress::new(buf.len());
        let cancel = CancelToken::new();
        assert!(write_html_streaming(&buf, "Doc", &prog, &cancel, &mut out).unwrap());
        let html = String::from_utf8(out).unwrap();
        assert!(html.contains("<h1 id=\"one\">One</h1>"));
        assert!(html.contains("<h2 id=\"sub\">Sub</h2>"));
        assert!(html.contains("<h1 id=\"two\">Two</h1>"));

        // Streaming heading fold at caret matches in-memory fold.
        let (s, e) = heading_fold_range_in_buf(&buf, 0, &cancel).unwrap();
        assert_eq!(
            &md[s as usize..e as usize],
            "# One\ntext\n```sh\n# comment\n```\nmore\n## Sub\nchild"
        );
        let (s2, e2) =
            heading_fold_range_in_buf(&buf, md.find("## Sub").unwrap() as u64, &cancel).unwrap();
        assert_eq!(&md[s2 as usize..e2 as usize], "## Sub\nchild");

        // Streaming fold-all at level 1 & 2.
        let (l1, capped1) = heading_folds_at_level(&buf, 1, 100, &cancel);
        assert!(!capped1);
        assert_eq!(l1.len(), 2);
        let (l2, capped2) = heading_folds_at_level(&buf, 2, 100, &cancel);
        assert!(!capped2);
        assert_eq!(l2.len(), 1);
    }

    #[test]
    fn emphasis_scan_steps_over_multibyte_characters() {
        // The scan for the closing `*`/`_`/`~~` used to slice the text at every byte and
        // panicked inside `→`, so the preview never got its parse and stayed blank.
        let doc = parse("*a → b*, **x → y**, _é_, ~~中 文~~ and * open → never closed");
        let Some(Block {
            kind: BlockKind::Paragraph(spans),
            ..
        }) = doc.blocks.first()
        else {
            panic!("expected a paragraph: {:?}", doc.blocks);
        };
        assert!(matches!(&spans[0], Inline::Emphasis(i) if plain_text(i) == "a → b"));
        assert!(spans
            .iter()
            .any(|s| matches!(s, Inline::Strong(i) if plain_text(i) == "x → y")));
        assert!(spans
            .iter()
            .any(|s| matches!(s, Inline::Strike(i) if plain_text(i) == "中 文")));
        for s in ["*→", "_x→é", "**a\\→b**", "~~→", "*`→`→*", "a*→*b"] {
            parse(s);
        }
    }

    /// The checkbox and heading offsets are the document's bytes in every encoding.
    #[test]
    fn offsets_are_source_bytes_in_every_encoding() {
        use crate::encoding::NlByte;
        use crate::file::{OpenMode, Source};
        use crate::index::LineIndex;
        use std::sync::Arc;
        let text = "# Привет\n\nмир мир\n\n- [ ] дело\n- [x] готово\n\n## Ещё\n";
        let cases = [
            (Encoding::Utf8, NlByte::Lf, vec![]),
            (Encoding::Utf8, NlByte::Lf, vec![0xEF, 0xBB, 0xBF]),
            (Encoding::Windows1251, NlByte::Lf, vec![]),
            (Encoding::Gbk, NlByte::Lf, vec![]),
            (Encoding::Gb18030, NlByte::Lf, vec![]),
            (Encoding::Utf16Le, NlByte::Lf, vec![0xFF, 0xFE]),
            (Encoding::Utf16Be, NlByte::Lf, vec![0xFE, 0xFF]),
        ];
        // An invalid byte before the list becomes three bytes of U+FFFD in the decoded text.
        let mut broken = b"a \xFF b\n\n".to_vec();
        broken.extend_from_slice(text.as_bytes());
        let mut inputs: Vec<(Codec, Vec<u8>)> = cases
            .into_iter()
            .map(|(enc, nl, bom)| {
                let codec = Codec::new(enc, nl, bom.len());
                let mut b = bom;
                b.extend(codec.encode(text));
                (codec, b)
            })
            .collect();
        inputs.push((Codec::utf8(), broken));
        let dir = tempfile::tempdir().unwrap();
        for (codec, bytes) in inputs {
            let path = dir.path().join("t.md");
            std::fs::write(&path, &bytes).unwrap();
            let src = Arc::new(Source::open(&path, OpenMode::Auto).unwrap());
            let idx = LineIndex::new(src.len());
            let buf = TextBuf::new(src, idx, codec);
            let doc = parse_window(&buf, 0);
            let at = |o: u64, s: &str| {
                let want = codec.encode(s);
                assert_eq!(
                    &bytes[o as usize..o as usize + want.len()],
                    &want[..],
                    "{:?} at {o}",
                    codec.enc
                );
            };
            assert_eq!(doc.headings.len(), 2, "{:?}", codec.enc);
            at(doc.headings[0].offset, "# Привет");
            at(doc.headings[1].offset, "## Ещё");
            let items = doc
                .blocks
                .iter()
                .find_map(|b| match &b.kind {
                    BlockKind::List { items, .. } => Some(items),
                    _ => None,
                })
                .unwrap();
            at(items[0].task.as_ref().unwrap().check_offset, " ] дело");
            at(items[1].task.as_ref().unwrap().check_offset, "x] готово");
        }
    }

    #[test]
    fn exported_links_run_no_script() {
        let html = to_html(
            &parse(
                "[a](javascript:alert(1)) [b](JavaScript:x) [c](https://e.org/a:b) [d](notes.md)\n",
            ),
            "t",
        );
        assert!(!html.to_ascii_lowercase().contains("javascript:"), "{html}");
        assert!(html.contains("https://e.org/a:b") && html.contains("\"notes.md\""));
    }
}
