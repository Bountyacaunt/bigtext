//! Distributed traces: spans read from OpenTelemetry's OTLP/JSON (the collector's file exporter
//! writes one export request per line), Jaeger's JSON (`{"data": [...]}`), Zipkin's v2 JSON (an
//! array of spans) and JSON log lines that carry a trace id, a span id and a duration or an end
//! time; grouped into traces, each span under its parent, for a waterfall.
//!
//! Plain text logs are not guessed at: a line without a parent span id and a duration says
//! nothing about which call made which (Follow an id filters such lines).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;

use serde::de::{Deserializer, Visitor};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::jobs::{CancelToken, Progress};
use crate::lines::LineReader;
use crate::text::TextBuf;

/// A span whose record could not be placed in the text.
pub const NO_OFFSET: u64 = u64::MAX;
/// Spans kept; the rest of a larger file is counted, not kept.
pub const SPANS_MAX: usize = 4_000_000;
/// A file that is one JSON document (not one record per line) is read whole up to this size.
pub const WHOLE_MAX: u64 = 256 << 20;

/// The error for a file in UTF-16 or another encoding of more than a byte per character.
pub const NOT_UTF8: &str = "Traces are read from UTF-8 JSON files";

/// Where the spans came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Otlp,
    Jaeger,
    Zipkin,
    /// JSON log lines with trace and span ids and a duration.
    Fields,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Format::Otlp => "OpenTelemetry (OTLP JSON)",
            Format::Jaeger => "Jaeger JSON",
            Format::Zipkin => "Zipkin JSON",
            Format::Fields => "JSON log lines",
        }
    }
}

/// A span or parent span id: up to 16 hex digits kept as their number (with the count of
/// digits, to write it back), any other text as a hash of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SpanId {
    pub v: u64,
    /// Hex digits; 0 for a hash.
    pub digits: u8,
}

impl SpanId {
    /// `None` for an empty id or one of zeros (no parent, in several exporters).
    pub fn of(s: &str) -> Option<SpanId> {
        let s = s.trim();
        if s.is_empty() || s.bytes().all(|b| b == b'0') {
            return None;
        }
        if s.len() <= 16 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return u64::from_str_radix(s, 16).ok().map(|v| SpanId {
                v,
                digits: s.len() as u8,
            });
        }
        // FNV-1a.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in s.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        Some(SpanId { v: h, digits: 0 })
    }

    /// The id as the file writes it (lowercase), when it was hex.
    pub fn text(&self) -> Option<String> {
        (self.digits > 0).then(|| format!("{:0w$x}", self.v, w = self.digits as usize))
    }
}

const ERROR: u8 = 1;
const HAS_PARENT: u8 = 2;

/// One span, 56 bytes.
#[derive(Clone, Debug)]
pub struct Span {
    /// Its trace in [`Traces::traces`].
    pub trace: u32,
    /// Its name and service in [`Traces::names`] (0 is "").
    pub name: u32,
    pub service: u32,
    /// Nanoseconds since 1970 (UTC when the file says the zone).
    pub start: i64,
    /// Nanoseconds.
    pub dur: i64,
    /// Where its record starts in the text ([`NO_OFFSET`] when unknown).
    pub offset: u64,
    id: u64,
    parent: u64,
    id_digits: u8,
    parent_digits: u8,
    flags: u8,
}

impl Span {
    pub fn id(&self) -> SpanId {
        SpanId {
            v: self.id,
            digits: self.id_digits,
        }
    }

    pub fn parent(&self) -> Option<SpanId> {
        (self.flags & HAS_PARENT != 0).then_some(SpanId {
            v: self.parent,
            digits: self.parent_digits,
        })
    }

    pub fn error(&self) -> bool {
        self.flags & ERROR != 0
    }

    pub fn end(&self) -> i64 {
        self.start.saturating_add(self.dur)
    }
}

/// A trace: its spans and what the list of traces shows.
#[derive(Clone, Debug)]
pub struct Trace {
    pub id: String,
    /// Its spans in [`Traces::spans`], by start time.
    pub spans: std::ops::Range<usize>,
    pub start: i64,
    pub end: i64,
    pub errors: u32,
    /// Spans whose parent span is not in the file.
    pub orphans: u32,
    pub services: u32,
    /// The first span without a parent, else the earliest one.
    pub root: usize,
}

impl Trace {
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub fn dur(&self) -> i64 {
        self.end - self.start
    }
}

/// How the list of traces is ordered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    Slowest,
    Errors,
    Spans,
    Start,
}

/// The spans of a file, grouped into traces.
#[derive(Debug, Default)]
pub struct Traces {
    /// The format of the first span read.
    pub format: Option<Format>,
    pub spans: Vec<Span>,
    pub traces: Vec<Trace>,
    /// Span names and services; 0 is "".
    pub names: Vec<String>,
    /// JSON records with a trace id and a span id but no duration or end time: log lines
    /// written inside a span, not spans.
    pub log_lines: u64,
    /// Spans past [`SPANS_MAX`], not kept.
    pub dropped: u64,
    /// Lines that are not JSON.
    pub other_lines: u64,
}

/// A row of a trace's waterfall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub span: usize,
    pub depth: u32,
    /// Its parent span is not in the file.
    pub orphan: bool,
    /// Spans right under it.
    pub children: u32,
}

impl Traces {
    pub fn name(&self, i: u32) -> &str {
        self.names.get(i as usize).map_or("", String::as_str)
    }

    /// "service: name", or the name alone.
    pub fn label(&self, s: &Span) -> String {
        match (self.name(s.service), self.name(s.name)) {
            ("", n) => n.to_string(),
            (svc, n) => format!("{svc}: {n}"),
        }
    }

    /// The trace with this id (case and leading zeros of hex ids do not matter).
    pub fn find(&self, id: &str) -> Option<usize> {
        let id = id.trim();
        let norm = |s: &str| s.trim_start_matches('0').to_ascii_lowercase();
        let want = norm(id);
        self.traces.iter().position(|t| norm(&t.id) == want)
    }

    /// The traces in this order, only those whose id, span names or services contain
    /// `filter` (any case).
    pub fn sorted(&self, by: Sort, filter: &str) -> Vec<usize> {
        let f = filter.trim().to_lowercase();
        let names_hit: Vec<bool> = if f.is_empty() {
            Vec::new()
        } else {
            self.names
                .iter()
                .map(|n| n.to_lowercase().contains(&f))
                .collect()
        };
        let mut v: Vec<usize> = (0..self.traces.len())
            .filter(|&i| {
                let t = &self.traces[i];
                f.is_empty()
                    || t.id.to_lowercase().contains(&f)
                    || self.spans[t.spans.clone()].iter().any(|s| {
                        let hit = |i: u32| names_hit.get(i as usize).copied().unwrap_or(false);
                        hit(s.name) || hit(s.service)
                    })
            })
            .collect();
        let t = &self.traces;
        match by {
            Sort::Slowest => v.sort_by_key(|&i| (std::cmp::Reverse(t[i].dur()), t[i].start)),
            Sort::Errors => v.sort_by_key(|&i| {
                (
                    std::cmp::Reverse(t[i].errors),
                    std::cmp::Reverse(t[i].dur()),
                )
            }),
            Sort::Spans => v.sort_by_key(|&i| (std::cmp::Reverse(t[i].len()), t[i].start)),
            Sort::Start => v.sort_by_key(|&i| (t[i].start, i)),
        }
        v
    }

    /// The waterfall of trace `t`: each span right before the spans under it, those by start
    /// time. A span whose parent is not in the file starts a tree of its own, marked; spans
    /// caught in a loop of parents are shown that way too.
    pub fn tree(&self, t: usize) -> Vec<Row> {
        let Some(tr) = self.traces.get(t) else {
            return Vec::new();
        };
        let r = tr.spans.clone();
        let spans = &self.spans[r.clone()];
        let mut at: HashMap<SpanId, usize> = HashMap::with_capacity(spans.len());
        for (i, s) in spans.iter().enumerate() {
            at.entry(s.id()).or_insert(i);
        }
        // Children lists, in start order since the spans are sorted by start.
        let mut kids: Vec<Vec<usize>> = vec![Vec::new(); spans.len()];
        let mut tops: Vec<(usize, bool)> = Vec::new();
        for (i, s) in spans.iter().enumerate() {
            match s.parent().map(|p| at.get(&p).copied()) {
                Some(Some(p)) if p != i => kids[p].push(i),
                Some(_) => tops.push((i, true)),
                None => tops.push((i, false)),
            }
        }
        let mut rows = Vec::with_capacity(spans.len());
        let mut seen = vec![false; spans.len()];
        let walk = |top: usize, orphan: bool, rows: &mut Vec<Row>, seen: &mut Vec<bool>| {
            let mut stack = vec![(top, 0u32, orphan)];
            while let Some((i, depth, orphan)) = stack.pop() {
                if std::mem::replace(&mut seen[i], true) {
                    continue;
                }
                rows.push(Row {
                    span: r.start + i,
                    depth,
                    orphan,
                    children: kids[i].len() as u32,
                });
                for &k in kids[i].iter().rev() {
                    stack.push((k, depth + 1, false));
                }
            }
        };
        for &(i, orphan) in &tops {
            walk(i, orphan, &mut rows, &mut seen);
        }
        // A loop of parents has no top: start it at its earliest span.
        for i in 0..spans.len() {
            if !seen[i] {
                walk(i, true, &mut rows, &mut seen);
            }
        }
        rows
    }

    /// The waterfall of trace `t` as text: when each span starts after the trace, how long it
    /// took, and its name under its parent.
    pub fn waterfall_text(&self, t: usize) -> String {
        let Some(tr) = self.traces.get(t) else {
            return String::new();
        };
        let mut s = format!(
            "trace {}  {} spans, {} services, {}, {} errors, starts {}\n",
            tr.id,
            tr.len(),
            tr.services,
            dur_text(tr.dur()),
            tr.errors,
            time_text(tr.start)
        );
        for row in self.tree(t) {
            let sp = &self.spans[row.span];
            let mut marks = String::new();
            if sp.error() {
                marks.push_str("  ERROR");
            }
            if row.orphan {
                marks.push_str("  (parent not in the file)");
            }
            s.push_str(&format!(
                "{:>12} {:>12}  {}{}{marks}\n",
                format!("+{}", dur_text(sp.start - tr.start)),
                dur_text(sp.dur),
                "  ".repeat(row.depth.min(40) as usize),
                self.label(sp)
            ));
        }
        s
    }
}

impl Traces {
    /// The traces `order` names as CSV: id, start (UTC), duration, spans, errors, spans whose
    /// parent is not in the file, services and the root span.
    pub fn to_csv<W: std::io::Write>(&self, order: &[usize], out: &mut W) -> io::Result<()> {
        let q = |s: &str| {
            if s.contains([',', '"', '\n', '\r']) {
                format!("\"{}\"", s.replace('"', "\"\""))
            } else {
                s.to_string()
            }
        };
        writeln!(
            out,
            "trace_id,start_utc,duration_ms,spans,errors,orphans,services,root"
        )?;
        for &i in order {
            let t = &self.traces[i];
            writeln!(
                out,
                "{},{},{:.3},{},{},{},{},{}",
                q(&t.id),
                time_text(t.start),
                t.dur() as f64 / 1e6,
                t.len(),
                t.errors,
                t.orphans,
                t.services,
                q(&self.label(&self.spans[t.root]))
            )?;
        }
        Ok(())
    }
}

/// "850 ns", "12.5 µs", "340.2 ms", "2.31 s", "4 min 3 s".
pub fn dur_text(ns: i64) -> String {
    let a = ns.unsigned_abs() as f64;
    let sign = if ns < 0 { "−" } else { "" };
    if a < 1e3 {
        format!("{sign}{a:.0} ns")
    } else if a < 1e6 {
        format!("{sign}{:.1} µs", a / 1e3)
    } else if a < 1e9 {
        format!("{sign}{:.1} ms", a / 1e6)
    } else if a < 60e9 {
        format!("{sign}{:.2} s", a / 1e9)
    } else {
        let s = (a / 1e9) as u64;
        format!("{sign}{} min {} s", s / 60, s % 60)
    }
}

/// "2026-12-08 09:00:00.123", the time in UTC.
pub fn time_text(ns: i64) -> String {
    let ms = ns.div_euclid(1_000_000);
    let secs = ms.div_euclid(1000);
    let (y, m, d) = crate::timestamp::civil_from_days(secs.div_euclid(86_400) + epoch_days());
    let t = secs.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{:03}",
        t / 3600,
        t / 60 % 60,
        t % 60,
        ms.rem_euclid(1000)
    )
}

/// Days from 0000-03-01 (where [`crate::timestamp`] counts from) to 1970-01-01.
fn epoch_days() -> i64 {
    crate::timestamp::days_from_civil(1970, 1, 1)
}

/// Reads the spans of `buf` (UTF-8 JSON). `Ok(None)` when cancelled.
pub fn read(
    buf: &TextBuf,
    cancel: &CancelToken,
    progress: Option<&Progress>,
) -> io::Result<Option<Traces>> {
    if buf.codec.unit() != 1 {
        return Err(io::Error::other(NOT_UTF8));
    }
    if let Some(p) = progress {
        p.set_total(buf.len());
    }
    let mut b = Builder::default();
    let mut r = LineReader::new(buf);
    let mut n = 0u64;
    let mut first_json: Option<u8> = None;
    let mut broken = 0u64;
    while let Some((off, line)) = r.next()? {
        n += 1;
        if n.is_multiple_of(256) {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            if let Some(p) = progress {
                p.set_done(off);
            }
        }
        let t = line.trim_ascii();
        match t.first() {
            None => continue,
            Some(&c @ (b'{' | b'[')) => {
                first_json.get_or_insert(c);
                if b.record(t, off).is_err() {
                    broken += 1;
                }
            }
            Some(_) => b.out.other_lines += 1,
        }
    }
    // One JSON document over many lines (a pretty-printed export): read it whole.
    if b.out.spans.is_empty() && broken > 0 && first_json.is_some() && buf.len() <= WHOLE_MAX {
        if let Some(all) = buf.read(0..buf.len()) {
            let text = all
                .strip_prefix(b"\xEF\xBB\xBF".as_slice())
                .unwrap_or(&all[..]);
            let skip = (all.len() - text.len()) as u64;
            let mut whole = Builder::default();
            if whole.record(text.trim_ascii(), NO_OFFSET).is_ok() && !whole.out.spans.is_empty() {
                place(&mut whole.out.spans, text, skip);
                b = whole;
                broken = 0;
            }
        }
    }
    b.out.other_lines += broken;
    if let Some(p) = progress {
        p.set_done(buf.len());
    }
    Ok(Some(b.finish()))
}

/// Gives the spans of a document read whole the offsets of their ids' first appearance.
fn place(spans: &mut [Span], text: &[u8], base: u64) {
    let re = regex_automata::meta::Regex::new(
        r#""(?:spanID|spanId|span_id|id)"\s*:\s*"([0-9A-Za-z+/=_\-]{1,64})""#,
    )
    .expect("span id pattern");
    let mut first: HashMap<SpanId, u64> = HashMap::new();
    for caps in re.captures_iter(text) {
        let (Some(all), Some(v)) = (caps.get_match(), caps.get_group(1)) else {
            continue;
        };
        let Ok(s) = std::str::from_utf8(&text[v.range()]) else {
            continue;
        };
        if let Some(id) = SpanId::of(s) {
            // The line the id is on.
            let line = memchr::memrchr(b'\n', &text[..all.start()]).map_or(0, |i| i + 1);
            first.entry(id).or_insert(base + line as u64);
        }
    }
    for s in spans {
        if let Some(&o) = first.get(&s.id()) {
            s.offset = o;
        }
    }
}

#[derive(Default)]
struct Builder {
    out: Traces,
    trace_ids: HashMap<String, u32>,
    names: HashMap<String, u32>,
}

/// What a span is made from, before it is interned.
struct Raw<'a> {
    trace: &'a str,
    id: &'a str,
    parent: Option<&'a str>,
    name: &'a str,
    service: &'a str,
    start: i64,
    dur: i64,
    error: bool,
}

impl Builder {
    fn intern(&mut self, s: &str) -> u32 {
        if s.is_empty() {
            return 0;
        }
        if self.out.names.is_empty() {
            self.out.names.push(String::new());
        }
        if let Some(&i) = self.names.get(s) {
            return i;
        }
        let i = self.out.names.len() as u32;
        self.out.names.push(s.to_string());
        self.names.insert(s.to_string(), i);
        i
    }

    fn add(&mut self, format: Format, r: Raw, offset: u64) {
        let (Some(id), trace) = (SpanId::of(r.id), r.trace.trim()) else {
            return;
        };
        if trace.is_empty() {
            return;
        }
        if self.out.spans.len() >= SPANS_MAX {
            self.out.dropped += 1;
            return;
        }
        self.out.format.get_or_insert(format);
        let t = match self.trace_ids.get(trace) {
            Some(&t) => t,
            None => {
                let t = self.trace_ids.len() as u32;
                self.trace_ids.insert(trace.to_string(), t);
                t
            }
        };
        let parent = r.parent.and_then(SpanId::of);
        let (name, service) = (self.intern(r.name.trim()), self.intern(r.service.trim()));
        self.out.spans.push(Span {
            trace: t,
            name,
            service,
            start: r.start,
            dur: r.dur.max(0),
            offset,
            id: id.v,
            parent: parent.map_or(0, |p| p.v),
            id_digits: id.digits,
            parent_digits: parent.map_or(0, |p| p.digits),
            flags: (ERROR * r.error as u8) | (HAS_PARENT * parent.is_some() as u8),
        });
    }

    /// The spans of one JSON record (a line, or the whole file). `Err` when it is not JSON.
    fn record(&mut self, text: &[u8], offset: u64) -> Result<(), serde_json::Error> {
        let has = |k: &[u8]| memchr::memmem::find(text, k).is_some();
        if has(b"\"resourceSpans\"") {
            let doc: OtlpDoc = serde_json::from_slice(text)?;
            self.otlp(&doc, offset);
            return Ok(());
        }
        if text.first() == Some(&b'[') {
            let spans: Vec<ZipkinSpan> = serde_json::from_slice(text)?;
            for s in &spans {
                self.zipkin(s, offset);
            }
            return Ok(());
        }
        if has(b"\"operationName\"") {
            let doc: JaegerDoc = serde_json::from_slice(text)?;
            if doc.data.is_empty() {
                let one: JaegerTrace = serde_json::from_slice(text)?;
                self.jaeger(&one, offset);
            }
            for t in &doc.data {
                self.jaeger(t, offset);
            }
            return Ok(());
        }
        if has(b"\"localEndpoint\"") || (has(b"\"traceId\"") && has(b"\"id\"")) {
            if let Ok(s) = serde_json::from_slice::<ZipkinSpan>(text) {
                if !s.trace_id.is_empty() && !s.id.is_empty() {
                    self.zipkin(&s, offset);
                    return Ok(());
                }
            }
        }
        let v: Value = serde_json::from_slice(text)?;
        if let Value::Object(m) = &v {
            self.fields(m, offset);
        }
        Ok(())
    }

    fn otlp(&mut self, doc: &OtlpDoc, offset: u64) {
        for rs in &doc.resource_spans {
            let service = rs
                .resource
                .as_ref()
                .and_then(|r| r.attributes.iter().find(|a| a.key == "service.name"))
                .and_then(|a| a.value.as_ref()?.string_value.as_deref())
                .unwrap_or("");
            for ss in &rs.scope_spans {
                for s in &ss.spans {
                    let (Some(start), end) = (s.start, s.end) else {
                        continue;
                    };
                    let raw = Raw {
                        trace: &s.trace_id,
                        id: &s.span_id,
                        parent: s.parent_span_id.as_deref(),
                        name: &s.name,
                        service,
                        start,
                        dur: end.map_or(0, |e| e - start),
                        error: s.status.as_ref().and_then(|x| x.code) == Some(2),
                    };
                    self.add(Format::Otlp, raw, offset);
                }
            }
        }
    }

    fn jaeger(&mut self, t: &JaegerTrace, offset: u64) {
        for s in &t.spans {
            let Some(start) = s.start else { continue };
            let parent = s
                .parent_span_id
                .as_deref()
                .filter(|p| !p.is_empty())
                .or_else(|| {
                    s.references
                        .iter()
                        .find(|r| r.ref_type == "CHILD_OF")
                        .or(s.references.first())
                        .map(|r| &*r.span_id)
                });
            let service = s
                .process
                .as_ref()
                .map(|p| &*p.service_name)
                .or_else(|| {
                    let id = s.process_id.as_deref()?;
                    t.processes.get(id).map(|p| &*p.service_name)
                })
                .unwrap_or("");
            let error = s.tags.iter().any(|tag| match &*tag.key {
                "error" => {
                    matches!(&tag.value, Value::Bool(true)) || tag.value.as_str() == Some("true")
                }
                "otel.status_code" => tag
                    .value
                    .as_str()
                    .is_some_and(|v| v.eq_ignore_ascii_case("error")),
                _ => false,
            });
            let raw = Raw {
                trace: &s.trace_id,
                id: &s.span_id,
                parent,
                name: &s.operation_name,
                service,
                start: start.saturating_mul(1000),
                dur: s.duration.unwrap_or(0).saturating_mul(1000),
                error,
            };
            self.add(Format::Jaeger, raw, offset);
        }
    }

    fn zipkin(&mut self, s: &ZipkinSpan, offset: u64) {
        let Some(start) = s.timestamp else { return };
        let raw = Raw {
            trace: &s.trace_id,
            id: &s.id,
            parent: s.parent_id.as_deref(),
            name: s.name.as_deref().unwrap_or(""),
            service: s
                .local
                .as_ref()
                .and_then(|e| e.service_name.as_deref())
                .unwrap_or(""),
            start: start.saturating_mul(1000),
            dur: s.duration.unwrap_or(0).saturating_mul(1000),
            error: s.tags.contains_key("error"),
        };
        self.add(Format::Zipkin, raw, offset);
    }

    fn fields(&mut self, m: &Map<String, Value>, offset: u64) {
        let text = |keys: &[&str]| -> Option<String> {
            keys.iter().find_map(|k| match get(m, k)? {
                Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
        };
        let (Some(trace), Some(id)) = (text(TRACE_KEYS), text(SPAN_KEYS)) else {
            return;
        };
        let start = START_KEYS.iter().find_map(|k| get(m, k).and_then(time_of));
        let end = END_KEYS.iter().find_map(|k| get(m, k).and_then(time_of));
        let dur = DURATION_KEYS
            .iter()
            .find_map(|(k, unit)| get(m, k).and_then(|v| duration_of(v, *unit)));
        let (start, dur) = match (start, end, dur) {
            (Some(s), Some(e), _) => (s, e - s),
            (Some(s), None, Some(d)) => (s, d),
            // Only an end and a duration: the span started that long before.
            (None, Some(e), Some(d)) => (e - d, d),
            _ => {
                self.out.log_lines += 1;
                return;
            }
        };
        let parent = text(PARENT_KEYS);
        let name = text(NAME_KEYS).unwrap_or_default();
        let service = text(SERVICE_KEYS).unwrap_or_default();
        let raw = Raw {
            trace: &trace,
            id: &id,
            parent: parent.as_deref(),
            name: &name,
            service: &service,
            start,
            dur,
            error: is_error(m),
        };
        self.add(Format::Fields, raw, offset);
    }

    fn finish(mut self) -> Traces {
        let mut ids: Vec<(String, u32)> = self.trace_ids.into_iter().collect();
        ids.sort_by_key(|x| x.1);
        let out = &mut self.out;
        out.spans
            .sort_by_key(|s| (s.trace, s.start, std::cmp::Reverse(s.dur)));
        let mut seen: HashSet<SpanId> = HashSet::new();
        let mut services: Vec<u32> = Vec::new();
        let mut i = 0;
        for (id, t) in ids {
            let from = i;
            while i < out.spans.len() && out.spans[i].trace == t {
                i += 1;
            }
            let spans = &out.spans[from..i];
            if spans.is_empty() {
                continue;
            }
            seen.clear();
            seen.extend(spans.iter().map(Span::id));
            services.clear();
            services.extend(spans.iter().map(|s| s.service).filter(|&s| s != 0));
            services.sort_unstable();
            services.dedup();
            let root = spans.iter().position(|s| s.parent().is_none()).unwrap_or(0);
            out.traces.push(Trace {
                id,
                spans: from..i,
                start: spans.iter().map(|s| s.start).min().unwrap_or(0),
                end: spans.iter().map(Span::end).max().unwrap_or(0),
                errors: spans.iter().filter(|s| s.error()).count() as u32,
                orphans: spans
                    .iter()
                    .filter(|s| s.parent().is_some_and(|p| !seen.contains(&p)))
                    .count() as u32,
                services: services.len() as u32,
                root: from + root,
            });
        }
        // Trace numbers of the spans follow the traces kept.
        for (n, t) in out.traces.iter().enumerate() {
            for s in &mut out.spans[t.spans.clone()] {
                s.trace = n as u32;
            }
        }
        self.out
    }
}

const TRACE_KEYS: &[&str] = &[
    "trace_id",
    "traceId",
    "traceID",
    "trace.id",
    "traceid",
    "TraceId",
    "dd.trace_id",
];
const SPAN_KEYS: &[&str] = &[
    "span_id",
    "spanId",
    "spanID",
    "span.id",
    "spanid",
    "SpanId",
    "dd.span_id",
];
const PARENT_KEYS: &[&str] = &[
    "parent_span_id",
    "parentSpanId",
    "parentSpanID",
    "parent_id",
    "parentId",
    "parentID",
    "parent.id",
    "ParentSpanId",
];
const NAME_KEYS: &[&str] = &[
    "name",
    "span_name",
    "spanName",
    "span.name",
    "operation_name",
    "operationName",
    "operation",
    "msg",
    "message",
];
const SERVICE_KEYS: &[&str] = &[
    "service.name",
    "service_name",
    "serviceName",
    "service",
    "resource.service.name",
];
const START_KEYS: &[&str] = &[
    "start_time",
    "startTime",
    "start",
    "startTimeUnixNano",
    "start_time_unix_nano",
    "timestamp",
    "@timestamp",
    "time",
    "ts",
];
const END_KEYS: &[&str] = &[
    "end_time",
    "endTime",
    "end",
    "endTimeUnixNano",
    "end_time_unix_nano",
];

/// The unit of a duration field's number.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Unit {
    Ns,
    Us,
    Ms,
    S,
}

/// A bare `duration` number is milliseconds; the others say their unit.
const DURATION_KEYS: &[(&str, Unit)] = &[
    ("duration_ns", Unit::Ns),
    ("durationNanos", Unit::Ns),
    ("duration_nanos", Unit::Ns),
    ("duration_us", Unit::Us),
    ("duration_micros", Unit::Us),
    ("duration_ms", Unit::Ms),
    ("durationMs", Unit::Ms),
    ("duration_millis", Unit::Ms),
    ("elapsed_ms", Unit::Ms),
    ("latency_ms", Unit::Ms),
    ("duration_s", Unit::S),
    ("duration_sec", Unit::S),
    ("duration", Unit::Ms),
    ("elapsed", Unit::Ms),
    ("latency", Unit::Ms),
];

/// `key` in `m`, or a dotted key through nested objects (`trace.id` in `{"trace":{"id":…}}`).
fn get<'a>(m: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    if let Some(v) = m.get(key) {
        return Some(v);
    }
    let (head, rest) = key.split_once('.')?;
    match m.get(head)? {
        Value::Object(inner) => get(inner, rest),
        _ => None,
    }
}

fn is_error(m: &Map<String, Value>) -> bool {
    let word = |v: &Value| {
        v.as_str().is_some_and(|s| {
            let s = s.trim();
            s.eq_ignore_ascii_case("error")
                || s.eq_ignore_ascii_case("STATUS_CODE_ERROR")
                || s.eq_ignore_ascii_case("fatal")
        })
    };
    let http = |v: &Value| {
        v.as_u64()
            .or_else(|| v.as_str()?.trim().parse().ok())
            .is_some_and(|c| (500..600).contains(&c))
    };
    ["status", "status.code", "status_code", "otel.status_code"]
        .iter()
        .any(|k| {
            get(m, k).is_some_and(|v| word(v) || (v.as_i64() == Some(2) && *k != "status_code"))
        })
        || ["error", "err"]
            .iter()
            .any(|k| matches!(get(m, k), Some(Value::Bool(true))))
        || ["level", "severity", "severity_text"]
            .iter()
            .any(|k| get(m, k).is_some_and(word))
        || ["http.status_code", "status_code", "status"]
            .iter()
            .any(|k| get(m, k).is_some_and(http))
}

/// A time as nanoseconds since 1970: a number (its size tells seconds, ms, µs or ns) or text
/// (RFC 3339 with up to nine fraction digits, or any form [`crate::timestamp`] reads).
fn time_of(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return Some(epoch_ns(i as f64, Some(i)));
            }
            n.as_f64().map(|f| epoch_ns(f, None))
        }
        Value::String(s) => {
            let s = s.trim();
            if let Ok(i) = s.parse::<i64>() {
                return Some(epoch_ns(i as f64, Some(i)));
            }
            if let Ok(f) = s.parse::<f64>() {
                return Some(epoch_ns(f, None));
            }
            rfc3339_ns(s).or_else(|| {
                crate::timestamp::parse(s)
                    .filter(|st| st.has_date)
                    .map(|st| (st.utc_ms() - epoch_days() * 86_400_000).saturating_mul(1_000_000))
            })
        }
        _ => None,
    }
}

/// A Unix time by its size: below 1e11 seconds, then ms, µs, ns.
fn epoch_ns(f: f64, exact: Option<i64>) -> i64 {
    let a = f.abs();
    let scale: i64 = if a >= 1e17 {
        1
    } else if a >= 1e14 {
        1_000
    } else if a >= 1e11 {
        1_000_000
    } else {
        1_000_000_000
    };
    match exact {
        Some(i) => i.saturating_mul(scale),
        // Whole units and the fraction apart, so the fraction keeps its digits.
        None => (f.trunc() as i64)
            .saturating_mul(scale)
            .saturating_add((f.fract() * scale as f64).round() as i64),
    }
}

/// "2026-12-08T09:00:00.123456789+05:00" (a space for the T; no zone is taken as UTC).
fn rfc3339_ns(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = b.get(r)?;
        t.iter().all(u8::is_ascii_digit).then_some(())?;
        std::str::from_utf8(t).ok()?.parse().ok()
    };
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let mut i = 19;
    let mut frac: i64 = 0;
    if b.get(i) == Some(&b'.') || b.get(i) == Some(&b',') {
        i += 1;
        let mut digits = 0;
        while let Some(c) = b.get(i).filter(|c| c.is_ascii_digit()) {
            if digits < 9 {
                frac = frac * 10 + (c - b'0') as i64;
                digits += 1;
            }
            i += 1;
        }
        if digits == 0 {
            return None;
        }
        frac *= 10i64.pow(9 - digits);
    }
    let zone_min = match b.get(i) {
        None => 0,
        Some(b'Z' | b'z') if i + 1 == b.len() => 0,
        Some(&c @ (b'+' | b'-')) => {
            let hh = num(i + 1..i + 3)?;
            let rest = &b[i + 3..];
            let mm = match rest {
                [] => 0,
                [b':', ..] => num(i + 4..i + 6)?,
                _ => num(i + 3..i + 5)?,
            };
            let m = hh * 60 + mm;
            if c == b'-' {
                -m
            } else {
                m
            }
        }
        _ => return None,
    };
    let days = crate::timestamp::days_from_civil(y, mo, d) - epoch_days();
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - zone_min * 60;
    secs.checked_mul(1_000_000_000)?.checked_add(frac)
}

/// A duration as nanoseconds: a number in `unit`, or text with its own units ("250ms",
/// "1.5s", "1m2.5s", "350µs", "120ns"; a bare number is in `unit`).
fn duration_of(v: &Value, unit: Unit) -> Option<i64> {
    let scale = |u: Unit| match u {
        Unit::Ns => 1.0,
        Unit::Us => 1e3,
        Unit::Ms => 1e6,
        Unit::S => 1e9,
    };
    match v {
        Value::Number(n) => n.as_f64().map(|f| (f * scale(unit)) as i64),
        Value::String(s) => {
            let s = s.trim();
            if let Ok(f) = s.parse::<f64>() {
                return Some((f * scale(unit)) as i64);
            }
            go_duration(s)
        }
        _ => None,
    }
}

/// "1h2m3.5s", "250ms", "350us", "350µs", "120ns", "2 s".
fn go_duration(s: &str) -> Option<i64> {
    let mut total = 0f64;
    let mut rest = s.trim();
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let n = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let value: f64 = rest[..n].parse().ok()?;
        rest = rest[n..].trim_start();
        let u = rest
            .find(|c: char| c.is_ascii_digit() || c.is_whitespace())
            .unwrap_or(rest.len());
        let scale = match &rest[..u] {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1e3,
            "ms" => 1e6,
            "s" | "sec" => 1e9,
            "m" | "min" => 60e9,
            "h" => 3600e9,
            _ => return None,
        };
        total += value * scale;
        rest = rest[u..].trim_start();
    }
    Some(total as i64)
}

/// A number, or a number as text (OTLP writes 64-bit numbers as strings).
fn de_num<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Option<i64>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a number")
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(i64::try_from(v).ok())
        }
        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
            Ok(Some(v as i64))
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(v.trim().parse().ok())
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
    }
    d.deserialize_any(V)
}

/// An OTLP status code: 2 or "STATUS_CODE_ERROR" is an error.
fn de_status<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Option<i64>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a status code")
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(i64::try_from(v).ok())
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(match v.trim() {
                "STATUS_CODE_ERROR" | "ERROR" | "Error" | "error" => Some(2),
                "STATUS_CODE_OK" | "OK" | "Ok" => Some(1),
                "STATUS_CODE_UNSET" | "UNSET" | "Unset" => Some(0),
                t => t.parse().ok(),
            })
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
    }
    d.deserialize_any(V)
}

#[derive(Deserialize)]
struct OtlpDoc<'a> {
    #[serde(rename = "resourceSpans", borrow, default)]
    resource_spans: Vec<OtlpResourceSpans<'a>>,
}

#[derive(Deserialize)]
struct OtlpResourceSpans<'a> {
    #[serde(borrow, default)]
    resource: Option<OtlpResource<'a>>,
    #[serde(
        rename = "scopeSpans",
        alias = "instrumentationLibrarySpans",
        borrow,
        default
    )]
    scope_spans: Vec<OtlpScopeSpans<'a>>,
}

#[derive(Deserialize)]
struct OtlpResource<'a> {
    #[serde(borrow, default)]
    attributes: Vec<OtlpAttr<'a>>,
}

#[derive(Deserialize)]
struct OtlpAttr<'a> {
    #[serde(borrow, default)]
    key: Cow<'a, str>,
    #[serde(borrow, default)]
    value: Option<OtlpValue<'a>>,
}

#[derive(Deserialize)]
struct OtlpValue<'a> {
    #[serde(rename = "stringValue", borrow, default)]
    string_value: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct OtlpScopeSpans<'a> {
    #[serde(borrow, default)]
    spans: Vec<OtlpSpan<'a>>,
}

#[derive(Deserialize)]
struct OtlpSpan<'a> {
    #[serde(rename = "traceId", borrow, default)]
    trace_id: Cow<'a, str>,
    #[serde(rename = "spanId", borrow, default)]
    span_id: Cow<'a, str>,
    #[serde(rename = "parentSpanId", borrow, default)]
    parent_span_id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    name: Cow<'a, str>,
    #[serde(rename = "startTimeUnixNano", default, deserialize_with = "de_num")]
    start: Option<i64>,
    #[serde(rename = "endTimeUnixNano", default, deserialize_with = "de_num")]
    end: Option<i64>,
    #[serde(default)]
    status: Option<OtlpStatus>,
}

#[derive(Deserialize)]
struct OtlpStatus {
    #[serde(default, deserialize_with = "de_status")]
    code: Option<i64>,
}

#[derive(Deserialize)]
struct JaegerDoc<'a> {
    #[serde(borrow, default)]
    data: Vec<JaegerTrace<'a>>,
}

#[derive(Deserialize)]
struct JaegerTrace<'a> {
    #[serde(borrow, default)]
    spans: Vec<JaegerSpan<'a>>,
    #[serde(borrow, default)]
    processes: HashMap<Cow<'a, str>, JaegerProcess<'a>>,
}

#[derive(Deserialize)]
struct JaegerProcess<'a> {
    #[serde(rename = "serviceName", borrow, default)]
    service_name: Cow<'a, str>,
}

#[derive(Deserialize)]
struct JaegerSpan<'a> {
    #[serde(rename = "traceID", borrow, default)]
    trace_id: Cow<'a, str>,
    #[serde(rename = "spanID", borrow, default)]
    span_id: Cow<'a, str>,
    #[serde(rename = "parentSpanID", borrow, default)]
    parent_span_id: Option<Cow<'a, str>>,
    #[serde(rename = "operationName", borrow, default)]
    operation_name: Cow<'a, str>,
    #[serde(borrow, default)]
    references: Vec<JaegerRef<'a>>,
    /// Microseconds.
    #[serde(rename = "startTime", default, deserialize_with = "de_num")]
    start: Option<i64>,
    /// Microseconds.
    #[serde(default, deserialize_with = "de_num")]
    duration: Option<i64>,
    #[serde(rename = "processID", borrow, default)]
    process_id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    process: Option<JaegerProcess<'a>>,
    #[serde(borrow, default)]
    tags: Vec<JaegerTag<'a>>,
}

#[derive(Deserialize)]
struct JaegerRef<'a> {
    #[serde(rename = "refType", borrow, default)]
    ref_type: Cow<'a, str>,
    #[serde(rename = "spanID", borrow, default)]
    span_id: Cow<'a, str>,
}

#[derive(Deserialize)]
struct JaegerTag<'a> {
    #[serde(borrow, default)]
    key: Cow<'a, str>,
    #[serde(default)]
    value: Value,
}

#[derive(Deserialize)]
struct ZipkinSpan<'a> {
    #[serde(rename = "traceId", borrow, default)]
    trace_id: Cow<'a, str>,
    #[serde(borrow, default)]
    id: Cow<'a, str>,
    #[serde(rename = "parentId", borrow, default)]
    parent_id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    name: Option<Cow<'a, str>>,
    /// Microseconds.
    #[serde(default, deserialize_with = "de_num")]
    timestamp: Option<i64>,
    /// Microseconds.
    #[serde(default, deserialize_with = "de_num")]
    duration: Option<i64>,
    #[serde(rename = "localEndpoint", borrow, default)]
    local: Option<ZipkinEndpoint<'a>>,
    #[serde(borrow, default)]
    tags: HashMap<Cow<'a, str>, Value>,
}

#[derive(Deserialize)]
struct ZipkinEndpoint<'a> {
    #[serde(rename = "serviceName", borrow, default)]
    service_name: Option<Cow<'a, str>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(text: &str) -> (tempfile::TempDir, TextBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.json");
        std::fs::write(&p, text).unwrap();
        let src = std::sync::Arc::new(
            crate::file::Source::open(&p, crate::file::OpenMode::Auto).unwrap(),
        );
        let idx = crate::index::build_blocking(&src, crate::encoding::Codec::utf8());
        let mut b = TextBuf::new(src, idx, crate::encoding::Codec::utf8());
        b.blocking = true;
        (dir, b)
    }

    fn read_text(text: &str) -> Traces {
        let (_d, b) = buf(text);
        read(&b, &CancelToken::new(), None).unwrap().unwrap()
    }

    /// The tree of trace `t` as "depth name" lines, `!` for an orphan.
    fn shape(tr: &Traces, t: usize) -> Vec<String> {
        tr.tree(t)
            .iter()
            .map(|r| {
                format!(
                    "{}{}{}",
                    "  ".repeat(r.depth as usize),
                    if r.orphan { "!" } else { "" },
                    tr.label(&tr.spans[r.span])
                )
            })
            .collect()
    }

    const OTLP: &str = concat!(
        r#"{"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"checkout"}}]},"scopeSpans":[{"scope":{"name":"x"},"spans":["#,
        r#"{"traceId":"5B8EFFF798038103D269B633813FC60C","spanId":"EEE19B7EC3C1B174","parentSpanId":"","name":"GET /cart","kind":2,"startTimeUnixNano":"1765184400000000000","endTimeUnixNano":"1765184400900000000","attributes":[{"key":"http.status_code","value":{"intValue":"200"}}],"status":{}},"#,
        r#"{"traceId":"5B8EFFF798038103D269B633813FC60C","spanId":"EEE19B7EC3C1B175","parentSpanId":"EEE19B7EC3C1B174","name":"SELECT cart","startTimeUnixNano":1765184400010000000,"endTimeUnixNano":1765184400030000000}"#,
        r#"]}]},{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"payment"}}]},"scopeSpans":[{"spans":["#,
        r#"{"traceId":"5B8EFFF798038103D269B633813FC60C","spanId":"EEE19B7EC3C1B176","parentSpanId":"EEE19B7EC3C1B174","name":"grpc Charge","startTimeUnixNano":"1765184400100000000","endTimeUnixNano":"1765184400600000000","status":{"code":2,"message":"card declined"}},"#,
        r#"{"traceId":"5B8EFFF798038103D269B633813FC60C","spanId":"EEE19B7EC3C1B177","parentSpanId":"EEE19B7EC3C1B176","name":"POST /bank","startTimeUnixNano":"1765184400200000000","endTimeUnixNano":"1765184400500000000","status":{"code":"STATUS_CODE_ERROR"}}"#,
        r#"]}]}]}"#,
        "\n",
        r#"{"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"email"}}]},"scopeSpans":[{"spans":["#,
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","parentSpanId":"00f067aa0ba902b7","name":"send mail","startTimeUnixNano":"1765184401000000000","endTimeUnixNano":"1765184401050000000"}"#,
        r#"]}]}]}"#,
        "\n"
    );

    #[test]
    fn otlp_lines_make_a_tree_per_trace() {
        let tr = read_text(OTLP);
        assert_eq!(tr.format, Some(Format::Otlp));
        assert_eq!(tr.traces.len(), 2);
        assert_eq!(tr.spans.len(), 5);
        let slow = tr.sorted(Sort::Slowest, "");
        let t = &tr.traces[slow[0]];
        assert_eq!(t.id, "5B8EFFF798038103D269B633813FC60C");
        assert_eq!((t.len(), t.errors, t.orphans, t.services), (4, 2, 0, 2));
        assert_eq!(t.dur(), 900_000_000);
        assert_eq!(
            shape(&tr, slow[0]),
            [
                "checkout: GET /cart",
                "  checkout: SELECT cart",
                "  payment: grpc Charge",
                "    payment: POST /bank"
            ]
        );
        assert_eq!(
            tr.spans[t.root].id().text().as_deref(),
            Some("eee19b7ec3c1b174")
        );
        // All spans of the first line point at it; the second line's at the second.
        assert!(tr.spans[t.spans.clone()].iter().all(|s| s.offset == 0));
        let mail = tr.find("0AF7651916CD43DD8448EB211C80319C").unwrap();
        assert_eq!(tr.traces[mail].orphans, 1);
        assert_eq!(shape(&tr, mail), ["!email: send mail"]);
        assert_eq!(
            tr.spans[tr.traces[mail].root].offset,
            OTLP.find('\n').unwrap() as u64 + 1
        );
        // Sorting and the filter.
        assert_eq!(tr.sorted(Sort::Start, "")[0], slow[0]);
        assert_eq!(tr.sorted(Sort::Errors, "")[0], slow[0]);
        assert_eq!(tr.sorted(Sort::Slowest, "MAIL"), [mail]);
        assert_eq!(tr.sorted(Sort::Slowest, "5b8e"), [slow[0]]);
        assert!(tr.sorted(Sort::Slowest, "nothing").is_empty());
        let text = tr.waterfall_text(slow[0]);
        assert!(
            text.starts_with(
                "trace 5B8EFFF798038103D269B633813FC60C  4 spans, 2 services, 900.0 ms, 2 errors, starts 2025-12-08 09:00:00.000\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("   +100.0 ms     500.0 ms    payment: grpc Charge  ERROR\n"),
            "{text}"
        );
        assert!(tr
            .waterfall_text(mail)
            .contains("email: send mail  (parent not in the file)"));
    }

    #[test]
    fn jaeger_and_zipkin_exports() {
        let jaeger = r#"{"data":[{"traceID":"abc1","spans":[
            {"traceID":"abc1","spanID":"01","operationName":"HTTP GET","references":[],"startTime":1765184400000000,"duration":2000,"processID":"p1","tags":[]},
            {"traceID":"abc1","spanID":"02","operationName":"db","references":[{"refType":"CHILD_OF","traceID":"abc1","spanID":"01"}],"startTime":1765184400000500,"duration":1000,"processID":"p2","tags":[{"key":"error","type":"bool","value":true}]}
        ],"processes":{"p1":{"serviceName":"front"},"p2":{"serviceName":"db"}}}]}"#;
        // Pretty-printed over several lines: read whole, ids placed on their lines.
        let tr = read_text(jaeger);
        assert_eq!(tr.format, Some(Format::Jaeger));
        assert_eq!(shape(&tr, 0), ["front: HTTP GET", "  db: db"]);
        assert_eq!(tr.traces[0].errors, 1);
        assert_eq!(tr.traces[0].dur(), 2_000_000);
        let line2 = jaeger
            .find("{\"traceID\":\"abc1\",\"spanID\":\"02\"")
            .unwrap();
        let line2 = jaeger[..line2].rfind('\n').unwrap() + 1;
        assert_eq!(tr.spans[1].offset, line2 as u64);

        let zipkin = concat!(
            r#"[{"traceId":"z1","id":"a","name":"get","timestamp":1765184400000000,"duration":300,"localEndpoint":{"serviceName":"web"}},"#,
            r#"{"traceId":"z1","id":"b","parentId":"a","name":"query","timestamp":1765184400000100,"duration":100,"localEndpoint":{"serviceName":"sql"},"tags":{"error":"timeout"}}]"#,
            "\n",
            r#"{"traceId":"z2","id":"c","name":"alone","timestamp":1765184401000000,"duration":5}"#,
            "\n"
        );
        let tr = read_text(zipkin);
        assert_eq!(tr.format, Some(Format::Zipkin));
        assert_eq!(tr.traces.len(), 2);
        let z1 = tr.find("z1").unwrap();
        assert_eq!(shape(&tr, z1), ["web: get", "  sql: query"]);
        assert_eq!(tr.traces[z1].errors, 1);
        assert_eq!(tr.spans[tr.traces[tr.find("z2").unwrap()].root].dur, 5_000);
    }

    #[test]
    fn json_log_lines_with_durations_are_spans_and_others_are_counted() {
        let log = concat!(
            r#"{"time":"2025-12-08T09:00:00.000000100+05:00","trace_id":"t1","span_id":"s1","name":"checkout","service":"shop","duration_ms":12.5}"#,
            "\n",
            r#"{"time":"2025-12-08T09:00:00.002+05:00","trace_id":"t1","span_id":"s2","parent_span_id":"s1","msg":"charge","duration":"3ms","level":"ERROR"}"#,
            "\n",
            r#"{"trace":{"id":"t1"},"span":{"id":"s3"},"parent":{"id":"s2"},"start":1765166400003,"end":1765166400004,"name":"bank","status":503}"#,
            "\n",
            r#"{"time":"2025-12-08T09:00:00.005+05:00","trace_id":"t1","span_id":"s1","msg":"a log line inside the span"}"#,
            "\n",
            "plain text line\n",
            "{not json\n"
        );
        let tr = read_text(log);
        assert_eq!(tr.format, Some(Format::Fields));
        assert_eq!((tr.spans.len(), tr.log_lines, tr.other_lines), (3, 1, 2));
        assert_eq!(shape(&tr, 0), ["shop: checkout", "  charge", "    bank"]);
        let t = &tr.traces[0];
        assert_eq!(t.errors, 2);
        // 09:00:00+05:00 is 04:00:00 UTC; the fraction keeps its nanoseconds.
        assert_eq!(t.start, 1_765_166_400_000_000_100);
        assert_eq!(tr.spans[t.root].dur, 12_500_000);
        assert_eq!(tr.spans[t.spans.start + 1].dur, 3_000_000);
        assert_eq!(tr.spans[t.spans.start + 2].dur, 1_000_000);
    }

    #[test]
    fn a_loop_of_parents_and_shared_ids_still_show_every_span() {
        let log = concat!(
            r#"{"trace_id":"t","span_id":"a","parent_span_id":"b","start":1765166400000,"duration_ms":1,"name":"x"}"#,
            "\n",
            r#"{"trace_id":"t","span_id":"b","parent_span_id":"a","start":1765166400001,"duration_ms":1,"name":"y"}"#,
            "\n",
            r#"{"trace_id":"t","span_id":"c","parent_span_id":"c","start":1765166400002,"duration_ms":1,"name":"self"}"#,
            "\n",
            r#"{"trace_id":"t","span_id":"c","start":1765166400003,"duration_ms":1,"name":"again"}"#,
            "\n"
        );
        let tr = read_text(log);
        let rows = tr.tree(0);
        assert_eq!(rows.len(), 4);
        let mut spans: Vec<usize> = rows.iter().map(|r| r.span).collect();
        spans.sort();
        assert_eq!(spans, [0, 1, 2, 3]);
        assert_eq!(shape(&tr, 0), ["!self", "again", "!x", "  y"]);
    }

    #[test]
    fn times_and_durations() {
        assert_eq!(rfc3339_ns("1970-01-01T00:00:01Z"), Some(1_000_000_000));
        assert_eq!(rfc3339_ns("1970-01-01 00:00:01.5"), Some(1_500_000_000));
        assert_eq!(rfc3339_ns("1970-01-01T05:00:00+05:00"), Some(0));
        assert_eq!(
            rfc3339_ns("1970-01-01T00:00:00-0130"),
            Some(5_400_000_000_000)
        );
        assert_eq!(
            rfc3339_ns("1970-01-01T00:00:00.123456789123Z"),
            Some(123_456_789)
        );
        assert_eq!(rfc3339_ns("1970-13-01T00:00:00Z"), None);
        assert_eq!(rfc3339_ns("yesterday"), None);
        let n = |v: &str| time_of(&serde_json::from_str(v).unwrap());
        assert_eq!(n("1765166400"), Some(1_765_166_400_000_000_000));
        assert_eq!(n("1765166400.25"), Some(1_765_166_400_250_000_000));
        assert_eq!(n("1765166400123"), Some(1_765_166_400_123_000_000));
        assert_eq!(n("1765166400123456"), Some(1_765_166_400_123_456_000));
        assert_eq!(
            n("\"1765166400123456789\""),
            Some(1_765_166_400_123_456_789)
        );
        assert_eq!(n("true"), None);
        assert_eq!(go_duration("1m2.5s"), Some(62_500_000_000));
        assert_eq!(go_duration("350µs"), Some(350_000));
        assert_eq!(go_duration("2 s"), Some(2_000_000_000));
        assert_eq!(go_duration("12 parsecs"), None);
        let d = |v: &str, u| duration_of(&serde_json::from_str(v).unwrap(), u);
        assert_eq!(d("12", Unit::Ms), Some(12_000_000));
        assert_eq!(d("\"12\"", Unit::Us), Some(12_000));
        assert_eq!(d("\"1.5s\"", Unit::Ms), Some(1_500_000_000));
        assert_eq!(dur_text(850), "850 ns");
        assert_eq!(dur_text(12_500), "12.5 µs");
        assert_eq!(dur_text(2_310_000_000), "2.31 s");
        assert_eq!(dur_text(243_000_000_000), "4 min 3 s");
        assert_eq!(
            time_text(1_765_184_400_123_000_000),
            "2025-12-08 09:00:00.123"
        );
        assert_eq!(SpanId::of("0000000000000000"), None);
        assert_eq!(SpanId::of("00f0").unwrap().text().as_deref(), Some("00f0"));
        let b64 = SpanId::of("W47/95gDgQPSabYzgT/GDA==").unwrap();
        assert_eq!((b64.digits, b64.text()), (0, None));
    }

    #[test]
    fn text_that_is_not_traces_reads_as_none() {
        let tr = read_text("2026-12-08 09:00:00 INFO trace_id=abc span_id=def hello\n");
        assert!(tr.traces.is_empty());
        assert_eq!(tr.other_lines, 1);
        let tr = read_text("{\"a\":1}\n[1,2]\n");
        assert!(tr.traces.is_empty());
    }
}
