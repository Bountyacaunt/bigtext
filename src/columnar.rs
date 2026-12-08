//! Parquet and Arrow IPC files (`.parquet`, `.arrow`, `.feather`, `.arrows`): their schema, row
//! groups and column statistics, and their rows written out as CSV (a table; nested values as
//! text) or JSON Lines (nesting kept), with a column projection and a row limit. Telling the
//! files apart is always built; reading them needs the `parquet` Cargo feature.
//!
//! The rows are read a batch at a time (a few thousand rows, fewer when they are wide), so a
//! file of any size takes about the memory of one batch and the column chunk pages it reads. A
//! damaged file is an error, never a crash: a panic in the readers is caught and reported.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::jobs::{CancelToken, Progress};

/// The message of a BigText built without the `parquet` feature.
pub const NOT_BUILT: &str =
    "This BigText was built without Parquet and Arrow support (the parquet Cargo feature).";

/// Whether this build reads the files.
pub const AVAILABLE: bool = cfg!(feature = "parquet");

/// A file the readers refused: `{format}` is the kind's name, `{e}` the reader's words.
pub const DAMAGED: &str = "The {format} file is damaged or not supported: {e}";
/// A column asked for that the file does not have.
pub const NO_COLUMN: &str = "There is no column {name}. The columns: {all}.";
/// The messages above, for an interface to translate ([`crate::template::localize`]).
pub const TEXTS: [&str; 3] = [NOT_BUILT, DAMAGED, NO_COLUMN];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Parquet,
    /// The Arrow IPC file format (Feather version 2).
    Arrow,
    /// The Arrow IPC stream format.
    ArrowStream,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Parquet => "Parquet",
            Kind::Arrow => "Arrow IPC",
            Kind::ArrowStream => "Arrow IPC stream",
        }
    }
}

/// The kind of `path`: Parquet starts and ends with `PAR1`, an Arrow file starts with
/// `ARROW1\0\0`; an Arrow stream has no magic of its own, so it needs its extension too.
pub fn detect(path: &Path) -> Option<Kind> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut head = [0u8; 8];
    let n = read_up_to(&mut f, &mut head).ok()?;
    let mut tail = [0u8; 4];
    if len >= 12 {
        f.seek(SeekFrom::Start(len - 4)).ok()?;
        f.read_exact(&mut tail).ok()?;
    }
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    kind_of(&head[..n], &tail, &ext)
}

/// [`detect`] on a file's first 8 and last 4 bytes and its extension.
pub fn kind_of(head: &[u8], tail: &[u8], ext: &str) -> Option<Kind> {
    if head.starts_with(b"PAR1") && tail == b"PAR1" {
        Some(Kind::Parquet)
    } else if head.starts_with(b"ARROW1\0\0") {
        Some(Kind::Arrow)
    } else if matches!(ext, "arrows" | "arrow" | "feather" | "ipc") && head.starts_with(&[0xFF; 4])
    {
        Some(Kind::ArrowStream)
    } else {
        None
    }
}

fn read_up_to(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// How the rows are written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Output {
    /// A header and a row per record; nested values as text (`[1, 2]`, `{a: 1}`).
    #[default]
    Csv,
    /// An object per line, nested values kept, nulls written out.
    Jsonl,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// The top-level columns to write, in this order (all of them when `None`).
    pub columns: Option<Vec<String>>,
    /// At most this many rows.
    pub limit: Option<u64>,
    pub output: Output,
}

/// What was written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub rows: u64,
    pub columns: usize,
}

/// A top-level column, with the statistics of the whole file where it has them.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct FieldInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub nulls: Option<u64>,
    pub min: Option<String>,
    pub max: Option<String>,
}

/// A column as Parquet stores it (a leaf of the schema: `address.city`, `tags.list.element`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct ColumnInfo {
    pub path: String,
    pub physical: String,
    /// The converted type (`UTF8`, `TIMESTAMP_MICROS`), when there is one.
    pub converted: Option<String>,
    /// The compression of its chunks (`SNAPPY`, `ZSTD`; several when row groups differ).
    pub compression: String,
    pub compressed: u64,
    pub uncompressed: u64,
    pub nulls: Option<u64>,
}

/// A row group of a Parquet file, or a record batch of an Arrow file.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct GroupInfo {
    pub rows: u64,
    pub compressed: u64,
    pub uncompressed: u64,
}

/// What the file says about itself, read from its footer (and, for an Arrow stream, by reading
/// it through).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Info {
    pub format: String,
    pub size: u64,
    pub rows: Option<u64>,
    pub created_by: Option<String>,
    pub fields: Vec<FieldInfo>,
    pub columns: Vec<ColumnInfo>,
    pub groups: Vec<GroupInfo>,
    /// Key-value metadata (pandas' and Spark's schema, `ARROW:schema`).
    pub metadata: Vec<(String, String)>,
    /// The schema as the format prints it.
    pub schema: String,
}

impl Info {
    /// The group kind's name: row groups for Parquet, record batches for Arrow.
    pub fn group_name(&self) -> &'static str {
        if self.format == Kind::Parquet.name() {
            "row groups"
        } else {
            "record batches"
        }
    }

    /// "3 row groups", "1 record batch".
    pub fn groups_text(&self) -> String {
        match (self.groups.len(), self.group_name()) {
            (1, "row groups") => "1 row group".into(),
            (1, _) => "1 record batch".into(),
            (n, name) => format!("{n} {name}"),
        }
    }

    /// A report for a terminal (`bigtext-cli parquet FILE`).
    pub fn text(&self, name: &str) -> String {
        use crate::jobs::human_bytes;
        let mut s = format!(
            "{name}: {}, {} rows, {}, {}\n",
            self.format,
            self.rows.map_or("?".into(), |r| r.to_string()),
            self.groups_text(),
            human_bytes(self.size)
        );
        if let Some(c) = &self.created_by {
            s.push_str(&format!("created by: {c}\n"));
        }
        let cell = |o: &Option<String>| o.clone().unwrap_or_default();
        s.push_str("\nColumns:\n");
        let rows: Vec<[String; 5]> = self
            .fields
            .iter()
            .map(|f| {
                [
                    f.name.clone(),
                    format!(
                        "{}{}",
                        f.data_type,
                        if f.nullable { "" } else { " not null" }
                    ),
                    f.nulls.map(|n| n.to_string()).unwrap_or_default(),
                    clip(&cell(&f.min), 40),
                    clip(&cell(&f.max), 40),
                ]
            })
            .collect();
        s.push_str(&table(&["name", "type", "nulls", "min", "max"], &rows));
        if !self.columns.is_empty() {
            s.push_str("\nStorage:\n");
            let rows: Vec<[String; 5]> = self
                .columns
                .iter()
                .map(|c| {
                    [
                        c.path.clone(),
                        match &c.converted {
                            Some(t) => format!("{} ({t})", c.physical),
                            None => c.physical.clone(),
                        },
                        c.compression.clone(),
                        human_bytes(c.compressed),
                        human_bytes(c.uncompressed),
                    ]
                })
                .collect();
            s.push_str(&table(
                &[
                    "column",
                    "physical type",
                    "compression",
                    "compressed",
                    "uncompressed",
                ],
                &rows,
            ));
        }
        s.push_str(&format!("\n{}:\n", capitalized(self.group_name())));
        let rows: Vec<[String; 4]> = self
            .groups
            .iter()
            .enumerate()
            .map(|(i, g)| {
                [
                    i.to_string(),
                    g.rows.to_string(),
                    human_bytes(g.compressed),
                    human_bytes(g.uncompressed),
                ]
            })
            .collect();
        s.push_str(&table(&["#", "rows", "compressed", "uncompressed"], &rows));
        if !self.metadata.is_empty() {
            s.push_str("\nMetadata:\n");
            for (k, v) in &self.metadata {
                s.push_str(&format!("  {k}: {}\n", clip(v, 100)));
            }
        }
        s.push_str("\nSchema:\n");
        for l in self.schema.lines() {
            s.push_str(&format!("  {l}\n"));
        }
        s
    }
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

/// `s` cut to `n` characters, an ellipsis marking the cut; on one line.
pub fn clip(s: &str, n: usize) -> String {
    let one: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if one.chars().count() <= n {
        one
    } else {
        one.chars().take(n.saturating_sub(1)).collect::<String>() + "…"
    }
}

/// Left-aligned columns, two spaces apart, indented by two.
fn table<const N: usize>(head: &[&str; N], rows: &[[String; N]]) -> String {
    let mut w: Vec<usize> = head.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let mut l = String::from(" ");
        for (i, c) in cells.iter().enumerate() {
            l.push(' ');
            l.push_str(c);
            if i + 1 < N {
                l.push_str(&" ".repeat(w[i] - c.chars().count() + 1));
            }
        }
        l.trim_end().to_string() + "\n"
    };
    let mut s = line(head.to_vec());
    for r in rows {
        s.push_str(&line(r.iter().map(String::as_str).collect()));
    }
    s
}

/// Writes the rows of `path` into `out` as `opts` says. `Ok(None)` when cancelled. A damaged
/// file or a column that is not in it is an `InvalidData` / `InvalidInput` error with a message
/// to show; other errors are `out`'s.
pub fn write_rows(
    path: &Path,
    kind: Kind,
    opts: &Options,
    out: &mut dyn Write,
    cancel: &CancelToken,
    progress: Option<&Progress>,
) -> io::Result<Option<Summary>> {
    #[cfg(feature = "parquet")]
    {
        imp::guarded(kind, || {
            imp::write_rows(path, kind, opts, out, cancel, progress)
        })
    }
    #[cfg(not(feature = "parquet"))]
    {
        let _ = (path, kind, opts, out, cancel, progress);
        Err(io::Error::new(io::ErrorKind::Unsupported, NOT_BUILT))
    }
}

/// [`write_rows`] into the new file `target`, calling `ready` once its first megabyte is
/// written (the copy opens while the rest is read). Returns the bytes written, `None` when
/// cancelled.
pub fn write_rows_live(
    path: &Path,
    kind: Kind,
    opts: &Options,
    target: &Path,
    cancel: &CancelToken,
    progress: &Progress,
    ready: impl FnOnce(),
) -> io::Result<Option<u64>> {
    let (summary, bytes) = crate::decompress::write_live(target, ready, |w| {
        write_rows(path, kind, opts, w, cancel, Some(progress))
    })?;
    Ok(summary.map(|_| bytes))
}

/// The schema, row groups and statistics of `path`.
pub fn info(path: &Path, kind: Kind) -> io::Result<Info> {
    #[cfg(feature = "parquet")]
    {
        imp::guarded(kind, || imp::info(path, kind))
    }
    #[cfg(not(feature = "parquet"))]
    {
        let _ = (path, kind);
        Err(io::Error::new(io::ErrorKind::Unsupported, NOT_BUILT))
    }
}

/// Writes `s` as a CSV cell: quoted when it holds a comma, a quote or a line break.
pub fn write_csv_cell(out: &mut dyn Write, s: &str) -> io::Result<()> {
    let mut buf = Vec::with_capacity(s.len() + 2);
    push_csv_cell(&mut buf, s);
    out.write_all(&buf)
}

/// [`write_csv_cell`] into a buffer.
pub fn push_csv_cell(buf: &mut Vec<u8>, s: &str) {
    if s.bytes().any(|b| matches!(b, b',' | b'"' | b'\n' | b'\r')) {
        buf.push(b'"');
        for b in s.bytes() {
            if b == b'"' {
                buf.push(b'"');
            }
            buf.push(b);
        }
        buf.push(b'"');
    } else {
        buf.extend_from_slice(s.as_bytes());
    }
}

#[cfg(feature = "parquet")]
mod imp {
    use super::*;
    use arrow_array::{Array, RecordBatch, RecordBatchReader};
    use arrow_cast::display::{ArrayFormatter, FormatOptions};
    use arrow_schema::{ArrowError, DataType, SchemaRef};
    use parquet::arrow::arrow_reader::statistics::StatisticsConverter;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use parquet::arrow::ProjectionMask;
    use std::io::BufReader;
    use std::sync::Arc;

    /// Rows per batch at most; wide rows get fewer, so a batch is about [`BATCH_BYTES`].
    const BATCH_ROWS: usize = 8192;
    const BATCH_BYTES: u64 = 32 << 20;

    pub(super) fn damaged(kind: Kind, e: impl std::fmt::Display) -> io::Error {
        let e = e.to_string();
        let msg = crate::template::fill(DAMAGED, &[("format", kind.name()), ("e", &e)]);
        io::Error::new(io::ErrorKind::InvalidData, msg)
    }

    /// `f`, with a panic in the readers (a damaged file can cause one) turned into an error.
    pub(super) fn guarded<T>(kind: Kind, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(r) => r,
            Err(p) => {
                let msg = p
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "a reader failed".into());
                Err(damaged(kind, msg))
            }
        }
    }

    fn arrow_err(kind: Kind, e: ArrowError) -> io::Error {
        match e {
            ArrowError::IoError(_, e) => e,
            e => damaged(kind, e),
        }
    }

    /// The indices of `names` among `schema`'s top-level columns.
    fn projection(
        schema: &SchemaRef,
        names: &Option<Vec<String>>,
    ) -> io::Result<Option<Vec<usize>>> {
        let Some(names) = names else { return Ok(None) };
        names
            .iter()
            .map(|n| {
                schema.index_of(n).map_err(|_| {
                    let all: Vec<&str> =
                        schema.fields().iter().map(|f| f.name().as_str()).collect();
                    let all = all.join(", ");
                    let msg = crate::template::fill(NO_COLUMN, &[("name", n), ("all", &all)]);
                    io::Error::new(io::ErrorKind::InvalidInput, msg)
                })
            })
            .collect::<io::Result<Vec<_>>>()
            .map(Some)
    }

    /// Counts what is read from the file (the progress of an Arrow file).
    struct Counting<'a> {
        inner: File,
        done: u64,
        progress: Option<&'a Progress>,
        cancel: &'a CancelToken,
    }

    impl Read for Counting<'_> {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            if self.cancel.is_cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let n = self.inner.read(b)?;
            self.done += n as u64;
            if let Some(p) = self.progress {
                p.set_done(self.done);
            }
            Ok(n)
        }
    }

    impl Seek for Counting<'_> {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            let at = self.inner.seek(pos)?;
            self.done = at;
            Ok(at)
        }
    }

    type Batches<'a> = Box<dyn Iterator<Item = Result<RecordBatch, ArrowError>> + 'a>;

    /// The batches of `path` with `opts`' projection (and, for Parquet, its limit); the schema
    /// they have.
    fn batches<'a>(
        path: &Path,
        kind: Kind,
        opts: &Options,
        cancel: &'a CancelToken,
        progress: Option<&'a Progress>,
    ) -> io::Result<(SchemaRef, Batches<'a>)> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        match kind {
            Kind::Parquet => {
                let b =
                    ParquetRecordBatchReaderBuilder::try_new(file).map_err(|e| damaged(kind, e))?;
                let md = b.metadata().clone();
                let rows = md.file_metadata().num_rows().max(0) as u64;
                let bytes: u64 = md
                    .row_groups()
                    .iter()
                    .map(|g| g.total_byte_size().max(0) as u64)
                    .sum();
                let per_row = bytes.checked_div(rows).unwrap_or(0).max(1);
                let batch = (BATCH_BYTES / per_row).clamp(16, BATCH_ROWS as u64) as usize;
                let mut b = b.with_batch_size(batch);
                if let Some(ix) = projection(b.schema(), &opts.columns)? {
                    let mask = ProjectionMask::roots(b.parquet_schema(), ix.iter().copied());
                    b = b.with_projection(mask);
                    // ProjectionMask keeps the file's order; the columns asked for are put in
                    // theirs below.
                }
                if let Some(n) = opts.limit {
                    b = b.with_limit(n.min(usize::MAX as u64) as usize);
                }
                if let Some(p) = progress {
                    p.set_total(opts.limit.map_or(rows, |n| n.min(rows)));
                }
                let reader = b.build().map_err(|e| damaged(kind, e))?;
                let schema = reader.schema();
                Ok((schema, Box::new(reader)))
            }
            Kind::Arrow | Kind::ArrowStream => {
                if let Some(p) = progress {
                    p.set_total(size);
                }
                let src = Counting {
                    inner: file,
                    done: 0,
                    progress,
                    cancel,
                };
                // The schema first, for the projection's indices.
                let schema = match kind {
                    Kind::Arrow => arrow_ipc::reader::FileReader::try_new(
                        BufReader::new(File::open(path)?),
                        None,
                    )
                    .map_err(|e| arrow_err(kind, e))?
                    .schema(),
                    _ => arrow_ipc::reader::StreamReader::try_new(
                        BufReader::new(File::open(path)?),
                        None,
                    )
                    .map_err(|e| arrow_err(kind, e))?
                    .schema(),
                };
                let ix = projection(&schema, &opts.columns)?;
                let it: Batches<'a> = match kind {
                    Kind::Arrow => Box::new(
                        arrow_ipc::reader::FileReader::try_new(
                            BufReader::with_capacity(1 << 20, src),
                            ix,
                        )
                        .map_err(|e| arrow_err(kind, e))?,
                    ),
                    _ => Box::new(
                        arrow_ipc::reader::StreamReader::try_new(
                            BufReader::with_capacity(1 << 20, src),
                            ix,
                        )
                        .map_err(|e| arrow_err(kind, e))?,
                    ),
                };
                let schema = match &opts.columns {
                    Some(names) => Arc::new(
                        schema
                            .project(
                                &projection(&schema, &Some(names.clone()))?.unwrap_or_default(),
                            )
                            .map_err(|e| damaged(kind, e))?,
                    ),
                    None => schema,
                };
                Ok((schema, it))
            }
        }
    }

    /// `batch`'s columns in the order `names` gives (Parquet's projection keeps the file's).
    fn reorder(batch: RecordBatch, names: &Option<Vec<String>>) -> Result<RecordBatch, ArrowError> {
        let Some(names) = names else { return Ok(batch) };
        let schema = batch.schema();
        let ix: Vec<usize> = names
            .iter()
            .filter_map(|n| schema.index_of(n).ok())
            .collect();
        if ix.windows(2).all(|w| w[0] < w[1]) {
            return Ok(batch);
        }
        batch.project(&ix)
    }

    fn format_options() -> FormatOptions<'static> {
        FormatOptions::new().with_null("").with_display_error(true)
    }

    pub(super) fn write_rows(
        path: &Path,
        kind: Kind,
        opts: &Options,
        out: &mut dyn Write,
        cancel: &CancelToken,
        progress: Option<&Progress>,
    ) -> io::Result<Option<Summary>> {
        let (schema, batches) = batches(path, kind, opts, cancel, progress)?;
        let columns = opts
            .columns
            .as_ref()
            .map_or(schema.fields().len(), Vec::len);
        let rows = match opts.output {
            Output::Jsonl => {
                let mut w = arrow_json::WriterBuilder::new()
                    .with_explicit_nulls(true)
                    .build::<_, arrow_json::writer::LineDelimited>(&mut *out);
                let rows = each_batch(batches, kind, opts, cancel, progress, |b| {
                    w.write(b).map_err(|e| arrow_err(kind, e))
                })?;
                if rows.is_some() {
                    w.finish().map_err(|e| arrow_err(kind, e))?;
                }
                rows
            }
            Output::Csv => {
                let names: Vec<&str> = match &opts.columns {
                    Some(n) => n.iter().map(String::as_str).collect(),
                    None => schema.fields().iter().map(|f| f.name().as_str()).collect(),
                };
                for (i, n) in names.iter().enumerate() {
                    if i > 0 {
                        out.write_all(b",")?;
                    }
                    write_csv_cell(out, n)?;
                }
                out.write_all(b"\n")?;
                let fo = format_options();
                let mut cell = String::new();
                // Rows go out a megabyte at a time, not a cell at a time.
                let mut buf: Vec<u8> = Vec::with_capacity(1 << 20);
                each_batch(batches, kind, opts, cancel, progress, |b| {
                    let fmts = b
                        .columns()
                        .iter()
                        .map(|c| ArrayFormatter::try_new(c.as_ref(), &fo))
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| damaged(kind, e))?;
                    for r in 0..b.num_rows() {
                        for (i, f) in fmts.iter().enumerate() {
                            if i > 0 {
                                buf.push(b',');
                            }
                            cell.clear();
                            use std::fmt::Write as _;
                            let _ = write!(cell, "{}", f.value(r));
                            push_csv_cell(&mut buf, &cell);
                        }
                        buf.push(b'\n');
                        if buf.len() >= 1 << 20 {
                            out.write_all(&buf)?;
                            buf.clear();
                        }
                    }
                    out.write_all(&buf)?;
                    buf.clear();
                    Ok(())
                })?
            }
        };
        out.flush()?;
        Ok(rows.map(|rows| Summary { rows, columns }))
    }

    /// Hands each batch to `f`, its columns in `opts`' order and the limit kept. Returns the
    /// rows, `None` when cancelled.
    fn each_batch(
        batches: Batches<'_>,
        kind: Kind,
        opts: &Options,
        cancel: &CancelToken,
        progress: Option<&Progress>,
        mut f: impl FnMut(&RecordBatch) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        let mut rows = 0u64;
        for b in batches {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let b = match b {
                Ok(b) => b,
                Err(_) if cancel.is_cancelled() => return Ok(None),
                Err(e) => return Err(arrow_err(kind, e)),
            };
            let mut b = reorder(b, &opts.columns).map_err(|e| damaged(kind, e))?;
            // The limit of an Arrow file (Parquet's reader keeps it itself).
            if let Some(n) = opts.limit {
                let left = n.saturating_sub(rows) as usize;
                if left == 0 {
                    break;
                }
                if b.num_rows() > left {
                    b = b.slice(0, left);
                }
            }
            f(&b)?;
            rows += b.num_rows() as u64;
            if let (Some(p), Kind::Parquet) = (progress, kind) {
                p.set_done(rows);
            }
        }
        Ok(Some(rows))
    }

    /// The smallest or largest value of `a` (nulls left out), as text.
    fn extreme(a: &dyn Array, largest: bool) -> Option<String> {
        let cmp = arrow_ord::ord::make_comparator(a, a, Default::default()).ok()?;
        let mut best: Option<usize> = None;
        for i in 0..a.len() {
            if a.is_null(i) {
                continue;
            }
            best = match best {
                Some(b) if (cmp(i, b).is_lt() && !largest) || (cmp(i, b).is_gt() && largest) => {
                    Some(i)
                }
                Some(b) => Some(b),
                None => Some(i),
            };
        }
        let f = ArrayFormatter::try_new(a, &format_options()).ok()?;
        best.map(|i| f.value(i).to_string())
    }

    fn type_text(t: &DataType) -> String {
        format!("{t}")
    }

    fn codec(c: parquet::basic::Compression) -> &'static str {
        use parquet::basic::Compression as C;
        match c {
            C::UNCOMPRESSED => "none",
            C::SNAPPY => "SNAPPY",
            C::GZIP(_) => "GZIP",
            C::LZO => "LZO",
            C::BROTLI(_) => "BROTLI",
            C::LZ4 => "LZ4",
            C::ZSTD(_) => "ZSTD",
            C::LZ4_RAW => "LZ4_RAW",
        }
    }

    pub(super) fn info(path: &Path, kind: Kind) -> io::Result<Info> {
        let size = std::fs::metadata(path)?.len();
        match kind {
            Kind::Parquet => parquet_info(path, size),
            Kind::Arrow => arrow_file_info(path, size),
            Kind::ArrowStream => arrow_stream_info(path, size),
        }
    }

    fn parquet_info(path: &Path, size: u64) -> io::Result<Info> {
        let kind = Kind::Parquet;
        let b = ParquetRecordBatchReaderBuilder::try_new(File::open(path)?)
            .map_err(|e| damaged(kind, e))?;
        let md = b.metadata();
        let fm = md.file_metadata();
        let (schema, pschema) = (b.schema(), b.parquet_schema());
        let groups = md.row_groups();
        let mut info = Info {
            format: kind.name().into(),
            size,
            rows: Some(fm.num_rows().max(0) as u64),
            created_by: fm.created_by().map(str::to_string),
            ..Default::default()
        };
        for f in schema.fields() {
            let mut fi = FieldInfo {
                name: f.name().clone(),
                data_type: type_text(f.data_type()),
                nullable: f.is_nullable(),
                ..Default::default()
            };
            if !f.data_type().is_nested() {
                if let Ok(c) = StatisticsConverter::try_new(f.name(), schema, pschema) {
                    if let Ok(m) = c.row_group_mins(groups.iter()) {
                        fi.min = extreme(m.as_ref(), false);
                    }
                    if let Ok(m) = c.row_group_maxes(groups.iter()) {
                        fi.max = extreme(m.as_ref(), true);
                    }
                    if let Ok(n) = c.row_group_null_counts(groups.iter()) {
                        fi.nulls =
                            (n.null_count() == 0 && !n.is_empty()).then(|| n.values().iter().sum());
                    }
                }
            }
            info.fields.push(fi);
        }
        for i in 0..pschema.num_columns() {
            let d = pschema.column(i);
            let converted = format!("{:?}", d.converted_type());
            let mut c = ColumnInfo {
                path: d.path().string(),
                physical: format!("{:?}", d.physical_type()),
                converted: (converted != "NONE").then_some(converted),
                nulls: Some(0),
                ..Default::default()
            };
            let mut codecs: Vec<&str> = Vec::new();
            for g in groups {
                let ch = g.column(i);
                c.compressed += ch.compressed_size().max(0) as u64;
                c.uncompressed += ch.uncompressed_size().max(0) as u64;
                let name = codec(ch.compression());
                if !codecs.contains(&name) {
                    codecs.push(name);
                }
                c.nulls = match (c.nulls, ch.statistics().and_then(|s| s.null_count_opt())) {
                    (Some(a), Some(b)) => Some(a + b),
                    _ => None,
                };
            }
            c.compression = codecs.join(", ");
            info.columns.push(c);
        }
        info.groups = groups
            .iter()
            .map(|g| GroupInfo {
                rows: g.num_rows().max(0) as u64,
                compressed: g.compressed_size().max(0) as u64,
                uncompressed: g.total_byte_size().max(0) as u64,
            })
            .collect();
        info.metadata = fm
            .key_value_metadata()
            .map(|kv| {
                kv.iter()
                    .map(|k| (k.key.clone(), k.value.clone().unwrap_or_default()))
                    .collect()
            })
            .unwrap_or_default();
        let mut s = Vec::new();
        parquet::schema::printer::print_schema(&mut s, pschema.root_schema());
        info.schema = String::from_utf8_lossy(&s).trim_end().to_string();
        Ok(info)
    }

    fn arrow_fields(
        schema: &arrow_schema::Schema,
    ) -> (Vec<FieldInfo>, String, Vec<(String, String)>) {
        let fields: Vec<FieldInfo> = schema
            .fields()
            .iter()
            .map(|f| FieldInfo {
                name: f.name().clone(),
                data_type: type_text(f.data_type()),
                nullable: f.is_nullable(),
                ..Default::default()
            })
            .collect();
        let text = fields
            .iter()
            .map(|f| {
                format!(
                    "{}: {}{}",
                    f.name,
                    f.data_type,
                    if f.nullable { "" } else { " not null" }
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut meta: Vec<(String, String)> = schema.metadata().clone().into_iter().collect();
        meta.sort();
        (fields, text, meta)
    }

    /// An Arrow file's record batches from its footer: their rows and sizes, without reading
    /// their data.
    fn arrow_file_info(path: &Path, size: u64) -> io::Result<Info> {
        let kind = Kind::Arrow;
        let reader =
            arrow_ipc::reader::FileReader::try_new(BufReader::new(File::open(path)?), None)
                .map_err(|e| arrow_err(kind, e))?;
        let (fields, schema, metadata) = arrow_fields(&reader.schema());
        let mut f = File::open(path)?;
        if size < 18 {
            return Err(damaged(kind, "too short"));
        }
        let mut end = [0u8; 10];
        f.seek(SeekFrom::Start(size - 10))?;
        f.read_exact(&mut end)?;
        let footer_len = i32::from_le_bytes(end[..4].try_into().unwrap_or_default()).max(0) as u64;
        if &end[4..] != b"ARROW1" || footer_len + 10 > size {
            return Err(damaged(kind, "no footer"));
        }
        let mut footer = vec![0u8; footer_len as usize];
        f.seek(SeekFrom::Start(size - 10 - footer_len))?;
        f.read_exact(&mut footer)?;
        let footer = arrow_ipc::root_as_footer(&footer).map_err(|e| damaged(kind, e))?;
        let mut groups = Vec::new();
        let mut codecs: Vec<String> = Vec::new();
        for b in footer.recordBatches().iter().flatten() {
            let (offset, meta_len, body) = (
                b.offset().max(0) as u64,
                b.metaDataLength().max(0) as u64,
                b.bodyLength().max(0) as u64,
            );
            if meta_len < 8 || offset + meta_len > size || meta_len > 64 << 20 {
                return Err(damaged(kind, "a record batch is out of the file"));
            }
            let mut m = vec![0u8; meta_len as usize];
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(&mut m)?;
            // A continuation marker and the length, or (before Arrow 0.15) the length alone.
            let (at, len) = if m[..4] == [0xFF; 4] {
                (
                    8,
                    u32::from_le_bytes(m[4..8].try_into().unwrap_or_default()) as usize,
                )
            } else {
                (
                    4,
                    u32::from_le_bytes(m[..4].try_into().unwrap_or_default()) as usize,
                )
            };
            let msg = m
                .get(at..at + len)
                .ok_or_else(|| damaged(kind, "a record batch is cut"))?;
            let msg = arrow_ipc::root_as_message(msg).map_err(|e| damaged(kind, e))?;
            let rb = msg
                .header_as_record_batch()
                .ok_or_else(|| damaged(kind, "not a record batch"))?;
            if let Some(c) = rb.compression() {
                let name = format!("{:?}", c.codec());
                if !codecs.contains(&name) {
                    codecs.push(name);
                }
            }
            groups.push(GroupInfo {
                rows: rb.length().max(0) as u64,
                compressed: body,
                uncompressed: body,
            });
        }
        let rows = groups.iter().map(|g| g.rows).sum();
        let mut info = Info {
            format: kind.name().into(),
            size,
            rows: Some(rows),
            fields,
            groups,
            metadata,
            schema,
            ..Default::default()
        };
        if !codecs.is_empty() {
            info.created_by = Some(format!("compression: {}", codecs.join(", ")));
        }
        Ok(info)
    }

    /// An Arrow stream has no footer: it is read through for its batches.
    fn arrow_stream_info(path: &Path, size: u64) -> io::Result<Info> {
        let kind = Kind::ArrowStream;
        let reader = arrow_ipc::reader::StreamReader::try_new(
            BufReader::with_capacity(1 << 20, File::open(path)?),
            None,
        )
        .map_err(|e| arrow_err(kind, e))?;
        let (fields, schema, metadata) = arrow_fields(&reader.schema());
        let mut groups = Vec::new();
        for b in reader {
            let b = b.map_err(|e| arrow_err(kind, e))?;
            let bytes = b.get_array_memory_size() as u64;
            groups.push(GroupInfo {
                rows: b.num_rows() as u64,
                compressed: bytes,
                uncompressed: bytes,
            });
        }
        Ok(Info {
            format: kind.name().into(),
            size,
            rows: Some(groups.iter().map(|g| g.rows).sum()),
            fields,
            groups,
            metadata,
            schema,
            ..Default::default()
        })
    }
}

#[cfg(all(test, feature = "parquet"))]
mod tests {
    use super::*;
    use arrow_array::builder::{Int64Builder, ListBuilder, MapBuilder, StringBuilder};
    use arrow_array::{
        ArrayRef, Date32Array, Decimal128Array, Float64Array, Int32Array, Int64Array, RecordBatch,
        StringArray, StructArray, TimestampMicrosecondArray,
    };
    use arrow_schema::{DataType, Field};
    use parquet::arrow::ArrowWriter;
    use parquet::basic::{Compression, ZstdLevel};
    use parquet::file::properties::WriterProperties;
    use std::sync::Arc;

    fn write_parquet(path: &Path, batches: &[RecordBatch], props: WriterProperties) {
        let f = File::create(path).unwrap();
        let mut w = ArrowWriter::try_new(f, batches[0].schema(), Some(props)).unwrap();
        for b in batches {
            w.write(b).unwrap();
        }
        w.close().unwrap();
    }

    fn rows(path: &Path, kind: Kind, opts: &Options) -> io::Result<String> {
        let mut out = Vec::new();
        write_rows(path, kind, opts, &mut out, &CancelToken::new(), None)?;
        Ok(String::from_utf8(out).unwrap())
    }

    /// Flat columns of several types, nested ones (a struct, a list, a map, a list of structs),
    /// nulls among them.
    fn sample() -> RecordBatch {
        let id: ArrayRef = Arc::new(Int64Array::from(vec![1, 2, 3]));
        let msg: ArrayRef = Arc::new(StringArray::from(vec![
            Some("hello, world"),
            None,
            Some("say \"hi\""),
        ]));
        let at: ArrayRef = Arc::new(
            TimestampMicrosecondArray::from(vec![
                1_765_188_000_000_000,
                1_765_188_001_500_000,
                1_765_188_002_000_000,
            ])
            .with_timezone("UTC"),
        );
        let day: ArrayRef = Arc::new(Date32Array::from(vec![20_430, 20_431, 20_432]));
        let price: ArrayRef = Arc::new(
            Decimal128Array::from(vec![12_345, -5, 100_000])
                .with_precision_and_scale(10, 2)
                .unwrap(),
        );
        let score: ArrayRef = Arc::new(Float64Array::from(vec![Some(0.5), Some(-1.25), None]));
        let city: ArrayRef = Arc::new(StringArray::from(vec!["Tashkent", "Samarkand", "Bukhara"]));
        let zip: ArrayRef = Arc::new(Int32Array::from(vec![Some(100000), None, Some(200100)]));
        let address: ArrayRef = Arc::new(StructArray::from(vec![
            (Arc::new(Field::new("city", DataType::Utf8, false)), city),
            (Arc::new(Field::new("zip", DataType::Int32, true)), zip),
        ]));
        let mut tags = ListBuilder::new(Int64Builder::new());
        tags.values().append_value(1);
        tags.values().append_value(2);
        tags.append(true);
        tags.append(false);
        tags.append(true);
        let tags: ArrayRef = Arc::new(tags.finish());
        let mut attrs = MapBuilder::new(None, StringBuilder::new(), Int64Builder::new());
        attrs.keys().append_value("retries");
        attrs.values().append_value(3);
        attrs.append(true).unwrap();
        attrs.append(true).unwrap();
        attrs.keys().append_value("a");
        attrs.values().append_value(1);
        attrs.keys().append_value("b");
        attrs.values().append_null();
        attrs.append(true).unwrap();
        let attrs: ArrayRef = Arc::new(attrs.finish());
        RecordBatch::try_from_iter(vec![
            ("id", id),
            ("msg", msg),
            ("at", at),
            ("day", day),
            ("price", price),
            ("score", score),
            ("address", address),
            ("tags", tags),
            ("attrs", attrs),
        ])
        .unwrap()
    }

    #[test]
    fn parquet_rows_as_csv_and_json_lines_with_nested_types() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sample.parquet");
        let props = WriterProperties::builder()
            .set_compression(Compression::ZSTD(ZstdLevel::default()))
            .set_max_row_group_row_count(Some(2))
            .build();
        write_parquet(&p, &[sample()], props);
        assert_eq!(detect(&p), Some(Kind::Parquet));
        let csv = rows(&p, Kind::Parquet, &Options::default()).unwrap();
        assert_eq!(
            csv,
            "id,msg,at,day,price,score,address,tags,attrs\n\
             1,\"hello, world\",2025-12-08T10:00:00Z,2025-12-08,123.45,0.5,\"{city: Tashkent, zip: 100000}\",\"[1, 2]\",{retries: 3}\n\
             2,,2025-12-08T10:00:01.500Z,2025-12-09,-0.05,-1.25,\"{city: Samarkand, zip: }\",,{}\n\
             3,\"say \"\"hi\"\"\",2025-12-08T10:00:02Z,2025-12-10,1000.00,,\"{city: Bukhara, zip: 200100}\",[],\"{a: 1, b: }\"\n"
        );
        let jsonl = rows(
            &p,
            Kind::Parquet,
            &Options {
                output: Output::Jsonl,
                ..Default::default()
            },
        )
        .unwrap();
        let first: serde_json::Value = serde_json::from_str(jsonl.lines().next().unwrap()).unwrap();
        assert_eq!(first["address"]["city"], "Tashkent");
        assert_eq!(first["tags"], serde_json::json!([1, 2]));
        assert_eq!(first["attrs"]["retries"], 3);
        let second: serde_json::Value =
            serde_json::from_str(jsonl.lines().nth(1).unwrap()).unwrap();
        assert!(
            second["msg"].is_null() && second["tags"].is_null(),
            "{second}"
        );
        assert_eq!(jsonl.lines().count(), 3);
        // Columns in the order asked for, and a limit.
        let some = rows(
            &p,
            Kind::Parquet,
            &Options {
                columns: Some(vec!["score".into(), "id".into()]),
                limit: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(some, "score,id\n0.5,1\n-1.25,2\n");
        let e = rows(
            &p,
            Kind::Parquet,
            &Options {
                columns: Some(vec!["nope".into()]),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(
            e.to_string()
                .starts_with("There is no column nope. The columns: id, msg, at,"),
            "{e}"
        );
    }

    #[test]
    fn parquet_info_has_the_schema_row_groups_and_statistics() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sample.parquet");
        let props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .set_max_row_group_row_count(Some(2))
            .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new(
                "origin".into(),
                "test".to_string(),
            )]))
            .build();
        write_parquet(&p, &[sample()], props);
        let i = info(&p, Kind::Parquet).unwrap();
        assert_eq!(i.rows, Some(3));
        assert_eq!(i.groups.iter().map(|g| g.rows).collect::<Vec<_>>(), [2, 1]);
        let f = |n: &str| i.fields.iter().find(|f| f.name == n).unwrap().clone();
        assert_eq!(
            (f("id").min, f("id").max),
            (Some("1".into()), Some("3".into()))
        );
        assert_eq!(f("msg").nulls, Some(1));
        assert_eq!(f("msg").min.as_deref(), Some("hello, world"));
        assert_eq!(f("at").max.as_deref(), Some("2025-12-08T10:00:02Z"));
        assert_eq!(f("price").min.as_deref(), Some("-0.05"));
        assert_eq!(f("day").data_type, "Date32");
        assert!(
            f("address").data_type.starts_with("Struct("),
            "{}",
            f("address").data_type
        );
        assert!(f("address").min.is_none());
        let zip = i.columns.iter().find(|c| c.path == "address.zip").unwrap();
        assert_eq!(
            (zip.physical.as_str(), zip.compression.as_str(), zip.nulls),
            ("INT32", "SNAPPY", Some(1))
        );
        assert!(i.metadata.iter().any(|(k, v)| k == "origin" && v == "test"));
        assert!(
            i.schema.starts_with("message arrow_schema {"),
            "{}",
            i.schema
        );
        let t = i.text("sample.parquet");
        assert!(
            t.starts_with("sample.parquet: Parquet, 3 rows, 2 row groups, "),
            "{t}"
        );
        assert!(
            t.contains("\nRow groups:\n") && t.contains("address.zip"),
            "{t}"
        );
    }

    #[test]
    fn arrow_files_and_streams() {
        let dir = tempfile::tempdir().unwrap();
        let b = sample();
        let file = dir.path().join("sample.arrow");
        let mut w =
            arrow_ipc::writer::FileWriter::try_new(File::create(&file).unwrap(), &b.schema())
                .unwrap();
        w.write(&b).unwrap();
        w.write(&b.slice(0, 1)).unwrap();
        w.finish().unwrap();
        let stream = dir.path().join("sample.arrows");
        let mut w =
            arrow_ipc::writer::StreamWriter::try_new(File::create(&stream).unwrap(), &b.schema())
                .unwrap();
        w.write(&b).unwrap();
        w.finish().unwrap();
        assert_eq!(detect(&file), Some(Kind::Arrow));
        assert_eq!(detect(&stream), Some(Kind::ArrowStream));
        let i = info(&file, Kind::Arrow).unwrap();
        assert_eq!((i.rows, i.groups.len(), i.fields.len()), (Some(4), 2, 9));
        assert_eq!(info(&stream, Kind::ArrowStream).unwrap().rows, Some(3));
        let opts = Options {
            columns: Some(vec!["msg".into(), "id".into()]),
            limit: Some(4),
            ..Default::default()
        };
        assert_eq!(
            rows(&file, Kind::Arrow, &opts).unwrap(),
            "msg,id\n\"hello, world\",1\n,2\n\"say \"\"hi\"\"\",3\n\"hello, world\",1\n"
        );
        let opts = Options {
            limit: Some(2),
            output: Output::Jsonl,
            ..Default::default()
        };
        let j = rows(&stream, Kind::ArrowStream, &opts).unwrap();
        assert_eq!(j.lines().count(), 2);
        assert!(j.starts_with("{\"id\":1,\"msg\":\"hello, world\","), "{j}");
    }

    /// Files of one dataset written over time: a column added, another dropped, one widened.
    /// Each is read with its own schema, and the rows name their columns, so they line up.
    #[test]
    fn schema_evolution_across_files() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = RecordBatch::try_from_iter(vec![
            ("id", Arc::new(Int32Array::from(vec![1])) as ArrayRef),
            ("old", Arc::new(StringArray::from(vec!["x"])) as ArrayRef),
        ])
        .unwrap();
        let v2 = RecordBatch::try_from_iter(vec![
            (
                "id",
                Arc::new(Int64Array::from(vec![5_000_000_000])) as ArrayRef,
            ),
            (
                "level",
                Arc::new(StringArray::from(vec!["WARN"])) as ArrayRef,
            ),
        ])
        .unwrap();
        let (a, b) = (dir.path().join("v1.parquet"), dir.path().join("v2.parquet"));
        write_parquet(&a, &[v1], WriterProperties::default());
        write_parquet(&b, &[v2], WriterProperties::default());
        let json = Options {
            output: Output::Jsonl,
            ..Default::default()
        };
        assert_eq!(
            rows(&a, Kind::Parquet, &json).unwrap(),
            "{\"id\":1,\"old\":\"x\"}\n"
        );
        assert_eq!(
            rows(&b, Kind::Parquet, &json).unwrap(),
            "{\"id\":5000000000,\"level\":\"WARN\"}\n"
        );
        assert_eq!(
            info(&b, Kind::Parquet).unwrap().fields[0].data_type,
            "Int64"
        );
        // v3: the columns in another order and one more, all null.
        let v3 = RecordBatch::try_from_iter(vec![
            (
                "level",
                Arc::new(StringArray::from(vec!["ERROR"])) as ArrayRef,
            ),
            ("id", Arc::new(Int64Array::from(vec![7])) as ArrayRef),
            (
                "extra",
                Arc::new(Int32Array::from(vec![None::<i32>])) as ArrayRef,
            ),
        ])
        .unwrap();
        let c = dir.path().join("v3.parquet");
        write_parquet(&c, &[v3], WriterProperties::default());
        assert_eq!(
            rows(&c, Kind::Parquet, &json).unwrap(),
            "{\"level\":\"ERROR\",\"id\":7,\"extra\":null}\n"
        );
        // A column is found by its name wherever it is, and in the order asked for.
        let by_name = |columns: &[&str]| Options {
            columns: Some(columns.iter().map(|c| c.to_string()).collect()),
            ..Default::default()
        };
        let ids: Vec<String> = [&a, &b, &c]
            .iter()
            .map(|f| rows(f, Kind::Parquet, &by_name(&["id"])).unwrap())
            .collect();
        assert_eq!(ids, ["id\n1\n", "id\n5000000000\n", "id\n7\n"]);
        assert_eq!(
            rows(&c, Kind::Parquet, &by_name(&["id", "level"])).unwrap(),
            "id,level\n7,ERROR\n"
        );
        // A column the file no longer has is an error that names the ones it has.
        let e = rows(&b, Kind::Parquet, &by_name(&["old"])).unwrap_err();
        assert_eq!(
            (e.kind(), e.to_string()),
            (
                io::ErrorKind::InvalidInput,
                "There is no column old. The columns: id, level.".to_string()
            )
        );
    }

    /// Damaged files: cut short, with bytes changed, or not Parquet at all inside. Each is an
    /// error, never a panic or a hang.
    #[test]
    fn damaged_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.parquet");
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(1))
            .build();
        write_parquet(&good, &[sample()], props);
        let bytes = std::fs::read(&good).unwrap();
        let bad = dir.path().join("bad.parquet");
        let try_all = |data: &[u8]| {
            std::fs::write(&bad, data).unwrap();
            for kind in [Kind::Parquet, Kind::Arrow, Kind::ArrowStream] {
                for output in [Output::Csv, Output::Jsonl] {
                    let opts = Options {
                        output,
                        ..Default::default()
                    };
                    let _ = rows(&bad, kind, &opts);
                }
                let _ = info(&bad, kind);
            }
        };
        // Cut at many places.
        for cut in (0..bytes.len()).step_by(37) {
            try_all(&bytes[..cut]);
        }
        // Bytes changed (a fixed pseudo-random sequence).
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..300 {
            let mut d = bytes.clone();
            for _ in 0..4 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let at = (x as usize) % d.len();
                d[at] = (x >> 32) as u8;
            }
            try_all(&d);
        }
        // A cut file says what is wrong.
        std::fs::write(&bad, &bytes[..bytes.len() / 2]).unwrap();
        let e = rows(&bad, Kind::Parquet, &Options::default()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(
            e.to_string()
                .starts_with("The Parquet file is damaged or not supported: "),
            "{e}"
        );
    }
}

/// What works with and without the `parquet` feature.
#[cfg(test)]
mod plain_tests {
    use super::*;

    #[test]
    fn telling_the_files_apart() {
        assert_eq!(
            kind_of(b"PAR1\x15\x04", b"PAR1", "parquet"),
            Some(Kind::Parquet)
        );
        // A text that starts like one is not one.
        assert_eq!(kind_of(b"PAR1 is a", b"log\n", "txt"), None);
        assert_eq!(kind_of(b"ARROW1\0\0", b"ROW1", "bin"), Some(Kind::Arrow));
        assert_eq!(
            kind_of(&[0xFF; 8], b"\0\0\0\0", "arrows"),
            Some(Kind::ArrowStream)
        );
        assert_eq!(kind_of(&[0xFF; 8], b"\0\0\0\0", "bin"), None);
        let mut out = Vec::new();
        write_csv_cell(&mut out, "a\"b,c").unwrap();
        assert_eq!(out, b"\"a\"\"b,c\"");
        assert_eq!(clip("a\nbcdef", 4), "a b…");
    }

    #[test]
    #[cfg(not(feature = "parquet"))]
    fn without_the_feature_a_file_says_how_it_was_built() {
        let opts = Options {
            columns: None,
            limit: None,
            output: Output::Csv,
        };
        let e = write_rows(
            Path::new("x.parquet"),
            Kind::Parquet,
            &opts,
            &mut Vec::new(),
            &CancelToken::new(),
            None,
        )
        .unwrap_err();
        assert_eq!(
            (e.kind(), e.to_string()),
            (io::ErrorKind::Unsupported, NOT_BUILT.to_string())
        );
        assert!(info(Path::new("x.parquet"), Kind::Parquet).is_err());
        const { assert!(!AVAILABLE) };
    }
}
