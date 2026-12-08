//! Investigation cases (`.bigtext-case`): a small JSON file that ties the findings of an
//! investigation to the files they came from (local, on a server, inside an archive) without
//! copying the files. Each piece of evidence keeps its byte range, line number, timestamp, a
//! short excerpt and the SHA-256 of its bytes, so a case can be checked later: it tells which
//! findings no longer point at the text they were made from (a rotated, edited or replaced log)
//! and can find a moved line again.
//!
//! The format is versioned: a reader skips fields it does not know and refuses a newer version
//! instead of rewriting it.

use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::file::{OpenMode, Source};
use crate::filter::{line_end_at, line_start_at};
use crate::jobs::{human_bytes, CancelToken};
use crate::remote::{self, Address, HttpOpen, HttpRange, SshFile, SshRange};
use crate::search::{self, Matcher, Query};
use crate::text::TextBuf;
use crate::timestamp;

/// The file name extension of a case.
pub const EXTENSION: &str = "bigtext-case";
const FORMAT: &str = "bigtext-case";
/// The format version this BigText writes and the newest it reads.
pub const VERSION: u32 = 1;
/// Bytes at a file's start whose hash tells a replaced file from the same one grown.
pub const HEAD_BYTES: u64 = 64 * 1024;
/// The most one piece of evidence may span.
pub const MAX_EVIDENCE: u64 = 1024 * 1024;
/// Characters of a piece of evidence kept in the case.
pub const EXCERPT_CHARS: usize = 1000;
/// Places checked when a moved line is looked for, at most.
const RELOCATE_CANDIDATES: usize = 10_000;

const DAY_MS: i64 = 86_400_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Case {
    pub format: String,
    pub version: u32,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub summary: String,
    /// UTC, RFC 3339.
    #[serde(default)]
    pub created: String,
    #[serde(default)]
    pub updated: String,
    #[serde(default)]
    pub sources: Vec<SourceRef>,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
}

/// A file the evidence comes from, and what it was like when the evidence was taken.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceRef {
    pub id: u32,
    /// The full local path, or an address (`https://…`, `s3://…`, `ssh://…`, `user@host:path`)
    /// without passwords and signatures.
    pub path: String,
    /// The path from the case's folder (with `/`), when the file is beside it or below it: a
    /// case moved to another computer with its folder still finds the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel: Option<String>,
    /// The file inside an archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
    /// The offsets are in the unpacked text of a compressed file or archive member.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unpacked: bool,
    pub size: u64,
    /// The change time (UTC, RFC 3339), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    pub head_sha256: String,
    pub head_len: u64,
    #[serde(default)]
    pub encoding: String,
}

/// One finding: a range of whole lines in a source, with a note.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub source: u32,
    pub start: u64,
    /// Past the last byte of the last line, its line break not included.
    pub end: u64,
    /// 1-based.
    pub line: u64,
    /// False when the line number was an estimate (the file was still being indexed).
    #[serde(default = "yes")]
    pub line_exact: bool,
    pub sha256: String,
    /// The text, cut after [`EXCERPT_CHARS`] characters.
    pub text: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub text_cut: bool,
    /// The timestamp as the line writes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    /// The line's offset from UTC (`+05:00`, `Z`) when it gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    /// The time in UTC (RFC 3339) when the line has a date and an offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc: Option<String>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub added: String,
}

fn yes() -> bool {
    true
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// `t` in UTC as RFC 3339 (`2026-12-08T09:30:00Z`).
pub fn utc_text(t: SystemTime) -> String {
    let ms = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    };
    let epoch = timestamp::days_from_civil(1970, 1, 1) * DAY_MS;
    rfc3339(epoch + ms)
}

/// Milliseconds since 0000-03-01 (as [`timestamp::Stamp`] counts) as RFC 3339 UTC.
fn rfc3339(ms: i64) -> String {
    let (y, m, d) = timestamp::civil_from_days(ms.div_euclid(DAY_MS));
    let s = ms.rem_euclid(DAY_MS) / 1000;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

/// The current time as [`utc_text`] writes it.
pub fn now() -> String {
    utc_text(SystemTime::now())
}

fn sha256_hex(b: &[u8]) -> String {
    let d = Sha256::digest(b);
    let mut s = String::with_capacity(64);
    for x in d {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// `addr` without what must not be kept in a file others may read: the password of
/// `user:password@`, and query parameters that are credentials (S3 and other signatures,
/// tokens, keys).
pub fn clean_address(addr: &str) -> String {
    let a = addr.trim();
    let Some(scheme_end) = a.find("://") else {
        return a.to_string();
    };
    let (scheme, rest) = a.split_at(scheme_end + 3);
    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let authority = match authority.rsplit_once('@') {
        Some((user, host)) => {
            let user = user.split(':').next().unwrap_or(user);
            format!("{user}@{host}")
        }
        None => authority.to_string(),
    };
    let (path, fragment) = match tail.split_once('#') {
        Some((p, f)) => (p, Some(f)),
        None => (tail, None),
    };
    let path = match path.split_once('?') {
        Some((p, q)) => {
            let kept: Vec<&str> = q
                .split('&')
                .filter(|kv| {
                    let k = kv.split('=').next().unwrap_or(kv).to_ascii_lowercase();
                    !(k.starts_with("x-amz-")
                        || k.starts_with("x-goog-")
                        || matches!(
                            k.as_str(),
                            "sig"
                                | "signature"
                                | "token"
                                | "access_token"
                                | "auth"
                                | "key"
                                | "apikey"
                                | "api_key"
                                | "password"
                                | "secret"
                                | "se"
                                | "sp"
                                | "sv"
                                | "sr"
                                | "skoid"
                                | "sktid"
                                | "expires"
                                | "awsaccesskeyid"
                        ))
                })
                .filter(|kv| !kv.is_empty())
                .collect();
            if kept.is_empty() {
                p.to_string()
            } else {
                format!("{p}?{}", kept.join("&"))
            }
        }
        None => path.to_string(),
    };
    let mut out = format!("{scheme}{authority}{path}");
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// `path` from `dir` with `/` separators, when it is inside `dir`.
pub fn relative_to(path: &Path, dir: &Path) -> Option<String> {
    let rel = path.strip_prefix(dir).ok()?;
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

impl Case {
    pub fn new(title: &str) -> Case {
        let t = now();
        Case {
            format: FORMAT.into(),
            version: VERSION,
            title: title.trim().to_string(),
            summary: String::new(),
            created: t.clone(),
            updated: t,
            sources: Vec::new(),
            evidence: Vec::new(),
        }
    }

    /// Reads a case, refusing other JSON and newer versions.
    pub fn parse(text: &str) -> Result<Case, String> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let v: serde_json::Value =
            serde_json::from_str(text).map_err(|e| format!("Not a BigText case: {e}"))?;
        if v.get("format").and_then(|f| f.as_str()) != Some(FORMAT) {
            return Err("Not a BigText case (no \"format\": \"bigtext-case\").".into());
        }
        let version = v.get("version").and_then(|n| n.as_u64()).unwrap_or(0);
        if version > VERSION as u64 {
            return Err(format!(
                "This case was made by a newer BigText (format version {version}); update BigText to open it."
            ));
        }
        let mut c: Case =
            serde_json::from_value(v).map_err(|e| format!("Not a BigText case: {e}"))?;
        c.evidence.retain(|e| e.start <= e.end);
        Ok(c)
    }

    pub fn load(path: &Path) -> Result<Case, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Case::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The case as it is written: indented JSON ending in a line break.
    pub fn to_json(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).unwrap_or_default();
        s.push('\n');
        s
    }

    /// Writes the case to `path` whole or not at all, with the time of this change.
    pub fn save(&mut self, path: &Path) -> io::Result<()> {
        self.updated = now();
        self.format = FORMAT.into();
        self.version = VERSION;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
        let r = (|| {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(self.to_json().as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, path)
        })();
        if r.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        r
    }

    pub fn source(&self, id: u32) -> Option<&SourceRef> {
        self.sources.iter().find(|s| s.id == id)
    }

    /// The source's short name: its file name, or the archive member's.
    pub fn source_name(&self, id: u32) -> String {
        self.source(id).map(SourceRef::name).unwrap_or_default()
    }

    /// Adds `ev`, taken from `src` (`sr` is what [`source_ref`] made of it): the source is the
    /// one already in the case with the same file and the same start (its size and time
    /// become the new ones: a log that grew), or a new one. Evidence of the same range is not
    /// added twice: a new note replaces the old one. Returns the evidence's index.
    pub fn add(&mut self, sr: SourceRef, src: &Source, mut ev: Evidence) -> usize {
        let same_start = |s: &SourceRef| {
            s.path == sr.path
                && s.member == sr.member
                && s.unpacked == sr.unpacked
                && s.head_len <= src.len()
                && src
                    .read(0..s.head_len)
                    .is_ok_and(|b| sha256_hex(&b) == s.head_sha256)
        };
        let id = match self.sources.iter_mut().find(|s| same_start(s)) {
            Some(s) => {
                s.size = sr.size;
                s.modified = sr.modified.clone();
                s.head_len = sr.head_len;
                s.head_sha256 = sr.head_sha256.clone();
                if sr.rel.is_some() {
                    s.rel = sr.rel.clone();
                }
                s.id
            }
            None => {
                let id = self.sources.iter().map(|s| s.id).max().unwrap_or(0) + 1;
                self.sources.push(SourceRef { id, ..sr });
                id
            }
        };
        ev.source = id;
        if ev.added.is_empty() {
            ev.added = now();
        }
        if let Some(i) = self
            .evidence
            .iter()
            .position(|e| e.source == id && e.start == ev.start && e.end == ev.end)
        {
            let old = &mut self.evidence[i];
            if !ev.note.trim().is_empty() {
                old.note = ev.note;
            }
            old.sha256 = ev.sha256;
            old.text = ev.text;
            old.text_cut = ev.text_cut;
            old.line = ev.line;
            old.line_exact = ev.line_exact;
            return i;
        }
        self.evidence.push(ev);
        self.evidence.len() - 1
    }

    /// Removes sources no evidence points to.
    pub fn drop_unused_sources(&mut self) {
        let used: Vec<u32> = self.evidence.iter().map(|e| e.source).collect();
        self.sources.retain(|s| used.contains(&s.id));
    }

    /// Evidence in time order: by UTC where known, else by the time as written (lines
    /// without a time keep their place after the timed ones of their source). A stable sort.
    pub fn sort_by_time(&mut self) {
        let key = |e: &Evidence| {
            e.utc.clone().or_else(|| {
                e.time.as_deref().and_then(timestamp::parse).map(|st| {
                    if st.has_date {
                        rfc3339(st.utc_ms())
                    } else {
                        format!("~{:012}", st.time_of_day())
                    }
                })
            })
        };
        self.evidence.sort_by(|a, b| match (key(a), key(b)) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
    }
}

impl SourceRef {
    /// The file name, or the archive member's, or the address's.
    pub fn name(&self) -> String {
        if let Some(m) = &self.member {
            return m.rsplit(['/', '\\']).next().unwrap_or(m).to_string();
        }
        if let Some(a) = remote::parse_address(&self.path).filter(|_| self.is_remote()) {
            return a.title();
        }
        Path::new(&self.path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.clone())
    }

    /// An address rather than a local path.
    pub fn is_remote(&self) -> bool {
        let p = self.path.trim_start();
        p.contains("://") || (remote::parse_address(p).is_some() && !Path::new(p).is_absolute())
    }
}

/// What [`fingerprint`] learns of a file.
pub struct Fingerprint {
    pub size: u64,
    pub head_sha256: String,
    pub head_len: u64,
}

/// The length of `src` and the hash of its first [`HEAD_BYTES`].
pub fn fingerprint(src: &Source) -> io::Result<Fingerprint> {
    let head_len = src.len().min(HEAD_BYTES);
    let head = src.read(0..head_len)?;
    Ok(Fingerprint {
        size: src.len(),
        head_sha256: sha256_hex(&head),
        head_len,
    })
}

/// Why a range cannot become evidence.
#[derive(Debug, PartialEq, Eq)]
pub enum CaptureError {
    /// More than [`MAX_EVIDENCE`] bytes.
    TooLong,
    /// An empty line (at the end of the file).
    Empty,
    /// The text could not be read.
    Read,
}

/// The whole lines touched by `range` of `buf` as evidence (without a source or note): its
/// range, line number, hash, excerpt and timestamp. An empty range takes its line.
pub fn capture(buf: &TextBuf, range: Range<u64>) -> Result<Evidence, CaptureError> {
    let len = buf.len();
    let start = line_start_at(buf, range.start.min(len)).ok_or(CaptureError::Read)?;
    let last = if range.end > range.start {
        range.end - 1
    } else {
        range.start
    };
    // A selection ending at a line start does not take that line.
    let last = last.max(start).min(len);
    let mut end = line_end_at(buf, last).ok_or(CaptureError::Read)?;
    end = strip_break(buf, start, end);
    if end - start > MAX_EVIDENCE {
        return Err(CaptureError::TooLong);
    }
    if end == start {
        return Err(CaptureError::Empty);
    }
    let bytes = buf.read(start..end).ok_or(CaptureError::Read)?.to_vec();
    let decoded = buf.codec.decode_lossy(&bytes);
    let (text, text_cut) = match decoded.char_indices().nth(EXCERPT_CHARS) {
        Some((i, _)) => (decoded[..i].to_string(), true),
        None => (decoded, false),
    };
    let (n, exact) = buf.line_of(start);
    let (time, zone, utc) = time_of(buf, start);
    Ok(Evidence {
        source: 0,
        start,
        end,
        line: n + 1,
        line_exact: exact,
        sha256: sha256_hex(&bytes),
        text,
        text_cut,
        time,
        zone,
        utc,
        note: String::new(),
        added: String::new(),
    })
}

/// `end` (a line end with its break) without the break: LF, CRLF or CR.
fn strip_break(buf: &TextBuf, start: u64, end: u64) -> u64 {
    let unit = buf.codec.unit() as u64;
    let mut e = end;
    let ends_with = |e: u64, what: &[u8]| {
        e >= start + unit && buf.read(e - unit..e).is_some_and(|b| &b[..] == what)
    };
    if ends_with(e, buf.codec.nl_unit()) {
        e -= unit;
        if buf.codec.nl_unit() != buf.codec.cr_unit() && ends_with(e, buf.codec.cr_unit()) {
            e -= unit;
        }
    }
    e
}

/// The timestamp of the line at `ls`: as written, its offset, and UTC when both a date and an
/// offset are there.
fn time_of(buf: &TextBuf, ls: u64) -> (Option<String>, Option<String>, Option<String>) {
    let Some(text) = timestamp::stamp_text_at(buf, ls) else {
        return (None, None, None);
    };
    let st = timestamp::stamp_at(buf, ls);
    let zone = st.and_then(|s| s.tz).map(|tz| {
        if tz == 0 {
            "Z".to_string()
        } else {
            let a = tz.unsigned_abs();
            format!(
                "{}{:02}:{:02}",
                if tz < 0 { '-' } else { '+' },
                a / 60,
                a % 60
            )
        }
    });
    let utc = st
        .filter(|s| s.has_date && s.tz.is_some())
        .map(|s| rfc3339(s.utc_ms()));
    (Some(text), zone, utc)
}

/// A source as found for a check, or where evidence is taken from.
pub struct Opened {
    pub source: Arc<Source>,
    pub modified: Option<SystemTime>,
}

/// A source's state at a check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceState {
    /// The same length, change time and start.
    Same,
    /// Longer, with the same start: lines were added (a log that grows).
    Grown,
    /// The same start, but another length or change time: edited or cut.
    Changed,
    /// Another start: rotated, or replaced by another file.
    Replaced,
    /// It could not be opened (the reason).
    Missing(String),
    /// Not checked: inside an archive or a compressed file (checked when it is open in
    /// BigText).
    NotChecked,
}

/// A piece of evidence's state at a check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceState {
    /// Its bytes are what they were.
    Ok,
    /// Its bytes are different now.
    Changed,
    /// The file is shorter than its range.
    OutOfRange,
    /// Its source was not checked or not found.
    Unchecked,
}

/// What a check found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub sources: Vec<(u32, SourceState)>,
    /// In the order of [`Case::evidence`].
    pub evidence: Vec<EvidenceState>,
}

impl Report {
    pub fn source_state(&self, id: u32) -> Option<&SourceState> {
        self.sources.iter().find(|s| s.0 == id).map(|s| &s.1)
    }

    /// Every piece of evidence is where it was.
    pub fn all_ok(&self) -> bool {
        self.evidence.iter().all(|e| *e == EvidenceState::Ok)
    }

    pub fn count(&self, state: EvidenceState) -> usize {
        self.evidence.iter().filter(|e| **e == state).count()
    }
}

/// Opens `s` to check it: a local file (by its full path, else by its path from `case_dir`), a
/// web or S3 address (range requests), an SSH address (the system's `ssh`). Archive members
/// and compressed files are not unpacked here.
pub fn open_source(s: &SourceRef, case_dir: Option<&Path>) -> Result<Opened, SourceState> {
    if s.member.is_some() || s.unpacked {
        return Err(SourceState::NotChecked);
    }
    if s.is_remote() {
        let missing = |e: String| SourceState::Missing(e);
        let web = |o: HttpOpen| match o {
            HttpOpen::Ranges(r, len) => Ok(Opened {
                source: Arc::new(Source::remote(Box::new(r), len, None)),
                modified: None,
            }),
            HttpOpen::NoRanges => Err(SourceState::Missing(
                "The server sends only whole files, so it is not checked.".into(),
            )),
        };
        return match remote::parse_address(&s.path) {
            Some(Address::Http { url }) => web(HttpRange::open(&url).map_err(missing)?),
            Some(Address::S3 { bucket, key }) => {
                web(HttpRange::open_s3(&crate::s3::config(), &bucket, &key).map_err(missing)?)
            }
            Some(Address::Ssh { target, port, path }) => {
                let (r, len) = SshRange::open(&SshFile { target, port, path }).map_err(missing)?;
                Ok(Opened {
                    source: Arc::new(Source::remote(Box::new(r), len, None)),
                    modified: None,
                })
            }
            None => Err(SourceState::Missing(
                "Not an address BigText can open.".into(),
            )),
        };
    }
    let full = PathBuf::from(&s.path);
    let found = if full.is_file() {
        Some(full)
    } else {
        s.rel
            .as_deref()
            .zip(case_dir)
            .map(|(r, d)| d.join(r))
            .filter(|p| p.is_file())
    };
    let Some(path) = found else {
        return Err(SourceState::Missing("The file was not found.".into()));
    };
    // Read, not mapped: a check reads little, and a mapping would keep a writer (a log being
    // rotated) from truncating the file on Windows.
    let src = Source::open(&path, OpenMode::Chunked)
        .map_err(|e| SourceState::Missing(format!("{}: {e}", path.display())))?;
    Ok(Opened {
        modified: src.modified(),
        source: Arc::new(src),
    })
}

/// The state of a source found as `o`.
pub fn source_state(s: &SourceRef, o: &Opened) -> SourceState {
    let src = &o.source;
    if src.len() < s.head_len {
        return SourceState::Replaced;
    }
    match src.read(0..s.head_len) {
        Ok(head) if sha256_hex(&head) == s.head_sha256 => {}
        Ok(_) => return SourceState::Replaced,
        Err(e) => return SourceState::Missing(e.to_string()),
    }
    let modified = o.modified.map(utc_text);
    let same_time = s.modified.is_none() || modified.is_none() || modified == s.modified;
    if src.len() == s.size && same_time {
        SourceState::Same
    } else if src.len() > s.size {
        SourceState::Grown
    } else {
        SourceState::Changed
    }
}

/// The state of `ev` in its source found as `src`.
pub fn evidence_state(src: &Source, ev: &Evidence) -> EvidenceState {
    if ev.end > src.len() {
        return EvidenceState::OutOfRange;
    }
    match src.read(ev.start..ev.end) {
        Ok(b) if sha256_hex(&b) == ev.sha256 => EvidenceState::Ok,
        Ok(_) => EvidenceState::Changed,
        Err(_) => EvidenceState::Unchecked,
    }
}

/// Checks every source and piece of evidence, opening the sources with `open` (usually
/// [`open_source`]; the editor passes the text of a file open in it).
pub fn check(
    case: &Case,
    open: &mut dyn FnMut(&SourceRef) -> Result<Opened, SourceState>,
) -> Report {
    let mut report = Report {
        evidence: vec![EvidenceState::Unchecked; case.evidence.len()],
        ..Default::default()
    };
    for s in &case.sources {
        let opened = open(s);
        let state = match &opened {
            Ok(o) => source_state(s, o),
            Err(st) => st.clone(),
        };
        if let Ok(o) = &opened {
            for (i, ev) in case.evidence.iter().enumerate() {
                if ev.source == s.id {
                    report.evidence[i] = evidence_state(&o.source, ev);
                }
            }
        }
        report.sources.push((s.id, state));
    }
    report
}

/// Looks in `buf` for the lines of `ev` that are no longer at its range: a line start where
/// the excerpt's first line is, whose bytes have the evidence's hash; the one nearest the old
/// place wins. `None` when they are nowhere (or the search was cancelled).
pub fn relocate(buf: &TextBuf, ev: &Evidence, cancel: &CancelToken) -> Option<Range<u64>> {
    let first = ev.text.split('\n').next().unwrap_or_default();
    let first = first.strip_suffix('\r').unwrap_or(first);
    if first.is_empty() {
        return None;
    }
    let m = Matcher::new(
        &Query {
            pattern: first.to_string(),
            case_sensitive: true,
            ..Default::default()
        },
        buf.codec,
    )
    .ok()?;
    let len = ev.end - ev.start;
    let unit = buf.codec.unit() as u64;
    let nl = buf.codec.nl_unit();
    let mut best: Option<u64> = None;
    let mut tried = 0;
    search::search_forward_par(buf, &m, 0..buf.len(), cancel, None, |s, _| {
        let at_line_start =
            s <= buf.codec.bom_len as u64 || buf.read(s - unit..s).is_some_and(|b| &b[..] == nl);
        if at_line_start && s + len <= buf.len() {
            tried += 1;
            let ok = buf
                .read(s..s + len)
                .is_some_and(|b| sha256_hex(&b) == ev.sha256);
            if ok && best.is_none_or(|b| s.abs_diff(ev.start) < b.abs_diff(ev.start)) {
                best = Some(s);
            }
        }
        tried < RELOCATE_CANDIDATES
    });
    if cancel.is_cancelled() {
        return None;
    }
    best.map(|s| s..s + len)
}

impl Evidence {
    /// How many lines the excerpt holds, `None` when it was cut short.
    pub fn lines(&self) -> Option<u64> {
        if self.text_cut {
            return None;
        }
        let b = self.text.as_bytes();
        let breaks = b
            .iter()
            .enumerate()
            .filter(|&(i, &c)| c == b'\n' || (c == b'\r' && b.get(i + 1) != Some(&b'\n')))
            .count();
        Some(breaks as u64 + 1)
    }

    /// The lines it covers, `12` or `12–14` (`~` in front of an estimated number, `12–…`
    /// when the excerpt was cut short), and whether that is more than one line.
    pub fn line_span(&self) -> (String, bool) {
        let first = if self.line_exact {
            count(self.line)
        } else {
            format!("~{}", count(self.line))
        };
        match self.lines() {
            Some(1) => (first, false),
            Some(n) => (format!("{first}–{}", count(self.line + n - 1)), true),
            None => (format!("{first}–…"), true),
        }
    }
}

fn count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "Same", "Grown", … for a report.
pub fn source_state_text(s: &SourceState) -> &'static str {
    match s {
        SourceState::Same => "Unchanged",
        SourceState::Grown => "Grown (lines added)",
        SourceState::Changed => "Changed",
        SourceState::Replaced => "Replaced (another file)",
        SourceState::Missing(_) => "Not found",
        SourceState::NotChecked => "Not checked",
    }
}

pub fn evidence_state_text(s: EvidenceState) -> &'static str {
    match s {
        EvidenceState::Ok => "In place",
        EvidenceState::Changed => "Changed since it was added",
        EvidenceState::OutOfRange => "Past the end of the file",
        EvidenceState::Unchecked => "Not checked",
    }
}

/// A fence longer than any run of backticks in `text`.
fn fence(text: &str) -> String {
    let (mut run, mut longest) = (0, 0);
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    "`".repeat((longest + 1).max(3))
}

/// The case as a Markdown report: title, summary, the sources and the evidence with notes,
/// lines and times; with a check's states when given. `tr` translates the headings.
pub fn markdown(
    case: &Case,
    report: Option<&Report>,
    tr: &dyn Fn(&'static str) -> String,
) -> String {
    let title = if case.title.trim().is_empty() {
        tr("Investigation case")
    } else {
        case.title.trim().to_string()
    };
    let mut s = format!("# {title}\n\n");
    if !case.summary.trim().is_empty() {
        s.push_str(case.summary.trim());
        s.push_str("\n\n");
    }
    s.push_str(&format!("## {}\n\n", tr("Sources")));
    if case.sources.is_empty() {
        s.push_str(&format!("{}\n\n", tr("None yet.")));
    } else {
        s.push_str(&format!(
            "| # | {} | {} | {} |{}\n| --- | --- | ---: | --- |{}\n",
            tr("File"),
            tr("Size"),
            tr("Modified"),
            if report.is_some() {
                format!(" {} |", tr("Check result"))
            } else {
                String::new()
            },
            if report.is_some() { " --- |" } else { "" }
        ));
        for src in &case.sources {
            let mut file = format!("`{}`", src.path.replace('|', "\\|"));
            if let Some(m) = &src.member {
                file.push_str(&format!(" › `{}`", m.replace('|', "\\|")));
            }
            s.push_str(&format!(
                "| {} | {file} | {} | {} |",
                src.id,
                human_bytes(src.size),
                src.modified.as_deref().unwrap_or("")
            ));
            if let Some(r) = report {
                let st = r.source_state(src.id).map(|x| tr(source_state_text(x)));
                s.push_str(&format!(" {} |", st.unwrap_or_default()));
            }
            s.push('\n');
        }
        s.push('\n');
    }
    s.push_str(&format!("## {}\n\n", tr("Evidence")));
    if case.evidence.is_empty() {
        s.push_str(&format!("{}\n\n", tr("None yet.")));
    }
    for (i, ev) in case.evidence.iter().enumerate() {
        let (span, many) = ev.line_span();
        let line = if many {
            tr("Lines {n}")
        } else {
            tr("Line {n}")
        }
        .replace("{n}", &span);
        let mut head = format!("### {}. {}, {line}", i + 1, case.source_name(ev.source));
        if let Some(t) = &ev.time {
            head.push_str(&format!(" · {t}"));
            if let Some(z) = ev.zone.as_deref().filter(|z| !t.ends_with(*z)) {
                head.push_str(&format!(" {z}"));
            }
        }
        s.push_str(&head);
        s.push_str("\n\n");
        if !ev.note.trim().is_empty() {
            s.push_str(ev.note.trim());
            s.push_str("\n\n");
        }
        let f = fence(&ev.text);
        let cut = if ev.text_cut { "…" } else { "" };
        s.push_str(&format!("{f}text\n{}{cut}\n{f}\n\n", ev.text));
        if let Some(st) = report
            .and_then(|r| r.evidence.get(i))
            .filter(|st| **st != EvidenceState::Ok)
        {
            s.push_str(&format!("> {}\n\n", tr(evidence_state_text(*st))));
        }
    }
    s.truncate(s.trim_end().len());
    s.push('\n');
    s
}

/// A source for evidence taken from the file at `path` (or archive member, or address), as
/// `src` shows it now.
pub fn source_ref(
    path: &str,
    member: Option<String>,
    unpacked: bool,
    src: &Source,
    modified: Option<SystemTime>,
    encoding: &str,
    case_dir: Option<&Path>,
) -> io::Result<SourceRef> {
    let fp = fingerprint(src)?;
    let remote = remote::parse_address(path).is_some() && !Path::new(path).is_absolute();
    let path = if remote {
        clean_address(path)
    } else {
        path.to_string()
    };
    let rel = (!remote)
        .then(|| case_dir.and_then(|d| relative_to(Path::new(&path), d)))
        .flatten();
    Ok(SourceRef {
        id: 0,
        path,
        rel,
        member,
        unpacked,
        size: fp.size,
        modified: modified.map(utc_text),
        head_sha256: fp.head_sha256,
        head_len: fp.head_len,
        encoding: encoding.to_string(),
    })
}

/// A buffer over `src` with its detected encoding, to take evidence from or look for moved
/// lines in; with `index`, its lines are counted first (exact line numbers, one pass over the
/// file).
pub fn buffer_of(src: Arc<Source>, index: bool) -> io::Result<TextBuf> {
    let n = src.len().min(1 << 20);
    let det = crate::encoding::detect(&src.read(0..n)?, n == src.len());
    let lines = if index {
        crate::index::build_blocking(&src, det.codec)
    } else {
        crate::index::LineIndex::new(src.len())
    };
    let mut buf = TextBuf::new(src, lines, det.codec);
    buf.blocking = true;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, text).unwrap();
        p
    }

    fn take(path: &Path, case: &mut Case, line: usize, note: &str) -> usize {
        let o = open_source(
            &SourceRef {
                id: 0,
                path: path.display().to_string(),
                rel: None,
                member: None,
                unpacked: false,
                size: 0,
                modified: None,
                head_sha256: String::new(),
                head_len: 0,
                encoding: String::new(),
            },
            None,
        )
        .ok()
        .unwrap();
        let buf = buffer_of(o.source.clone(), true).unwrap();
        let ls = buf.line_start(line as u64).unwrap().0;
        let mut ev = capture(&buf, ls..ls).unwrap();
        ev.note = note.into();
        let sr = source_ref(
            &path.display().to_string(),
            None,
            false,
            &o.source,
            o.modified,
            buf.codec.enc.name(),
            path.parent(),
        )
        .unwrap();
        case.add(sr, &o.source, ev)
    }

    const LOG: &str = "2026-12-08T09:00:00+05:00 INFO start\n\
                       2026-12-08T09:01:02+05:00 ERROR pay timeout id=7\n\
                       2026-12-08T09:01:05+05:00 WARN retry id=7\n";

    #[test]
    fn evidence_is_taken_and_checked() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "app.log", LOG);
        let mut case = Case::new("Outage");
        let i = take(&p, &mut case, 1, "the first error");
        let ev = &case.evidence[i];
        assert_eq!(ev.line, 2);
        assert!(ev.line_exact);
        assert_eq!(ev.text, "2026-12-08T09:01:02+05:00 ERROR pay timeout id=7");
        assert_eq!(ev.time.as_deref(), Some("2026-12-08T09:01:02+05:00"));
        assert_eq!(ev.zone.as_deref(), Some("+05:00"));
        assert_eq!(ev.utc.as_deref(), Some("2026-12-08T04:01:02Z"));
        assert_eq!(case.sources.len(), 1);
        assert_eq!(case.sources[0].rel.as_deref(), Some("app.log"));
        // The same line again: no second piece of evidence, the new note wins.
        assert_eq!(take(&p, &mut case, 1, "pay provider"), i);
        assert_eq!(case.evidence.len(), 1);
        assert_eq!(case.evidence[0].note, "pay provider");

        let r = check(&case, &mut |s| open_source(s, Some(dir.path())));
        assert_eq!(r.sources, vec![(1, SourceState::Same)]);
        assert!(r.all_ok());

        // Lines added at the end: grown, the evidence still in place.
        std::fs::write(&p, format!("{LOG}2026-12-08T09:02:00+05:00 INFO ok\n")).unwrap();
        let r = check(&case, &mut |s| open_source(s, None));
        assert_eq!(r.sources[0].1, SourceState::Grown);
        assert!(r.all_ok());

        // A line inserted above: the evidence moved; relocation finds it.
        let moved = format!("2026-12-08T08:59:59+05:00 INFO boot\n{LOG}");
        std::fs::write(&p, &moved).unwrap();
        let r = check(&case, &mut |s| open_source(s, None));
        assert_eq!(r.sources[0].1, SourceState::Replaced);
        assert_eq!(r.evidence, vec![EvidenceState::Changed]);
        let o = open_source(&case.sources[0], None).ok().unwrap();
        let buf = buffer_of(o.source, false).unwrap();
        let ev = &case.evidence[0];
        let to = relocate(&buf, ev, &CancelToken::new()).unwrap();
        assert_eq!(to.start, ev.start + 36);
        assert_eq!(to.end - to.start, ev.end - ev.start);
        drop(buf);

        // The line edited: nowhere to be found.
        std::fs::write(&p, LOG.replace("pay timeout", "pay  timeout")).unwrap();
        let r = check(&case, &mut |s| open_source(s, None));
        assert_eq!(r.evidence, vec![EvidenceState::Changed]);
        let o = open_source(&case.sources[0], None).ok().unwrap();
        assert!(relocate(
            &buffer_of(o.source, false).unwrap(),
            &case.evidence[0],
            &CancelToken::new()
        )
        .is_none());

        // Cut short, then gone; the case moved with its folder finds the file by `rel`.
        std::fs::write(&p, "x\n").unwrap();
        let r = check(&case, &mut |s| open_source(s, None));
        assert_eq!(r.evidence, vec![EvidenceState::OutOfRange]);
        std::fs::write(&p, LOG).unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::rename(&p, other.path().join("app.log")).unwrap();
        let r = check(&case, &mut |s| open_source(s, None));
        assert!(matches!(r.sources[0].1, SourceState::Missing(_)));
        assert_eq!(r.evidence, vec![EvidenceState::Unchecked]);
        let r = check(&case, &mut |s| open_source(s, Some(other.path())));
        assert!(r.all_ok(), "{r:?}");
    }

    #[test]
    fn a_selection_takes_its_whole_lines_without_the_last_break() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "crlf.log", "a one\r\nb two\r\nc three\r\n");
        let o = open_source(
            &SourceRef {
                id: 0,
                path: p.display().to_string(),
                rel: None,
                member: None,
                unpacked: false,
                size: 0,
                modified: None,
                head_sha256: String::new(),
                head_len: 0,
                encoding: String::new(),
            },
            None,
        )
        .ok()
        .unwrap();
        let buf = buffer_of(o.source, true).unwrap();
        // From inside line 1 to the start of line 3: lines 1 and 2.
        let ev = capture(&buf, 2..14).unwrap();
        assert_eq!((ev.start, ev.end), (0, 12));
        assert_eq!(ev.text, "a one\r\nb two");
        assert_eq!(ev.time, None);
        // The last line.
        let ev = capture(&buf, 15..15).unwrap();
        assert_eq!(ev.text, "c three");
        assert_eq!(ev.line, 3);
    }

    #[test]
    fn utf16_lines_are_found_again() {
        let dir = tempfile::tempdir().unwrap();
        let enc = |s: &str| {
            let mut b = vec![0xFF, 0xFE];
            for u in s.encode_utf16() {
                b.extend_from_slice(&u.to_le_bytes());
            }
            b
        };
        let p = dir.path().join("u16.log");
        std::fs::write(&p, enc("один\nдва ошибка\nтри\n")).unwrap();
        let src = Arc::new(Source::open(&p, OpenMode::Chunked).unwrap());
        let buf = buffer_of(src, true).unwrap();
        let ls = buf.line_start(1).unwrap().0;
        let ev = capture(&buf, ls..ls).unwrap();
        assert_eq!(ev.text, "два ошибка");
        drop(buf);
        std::fs::write(&p, enc("ноль\nодин\nдва ошибка\nтри\n")).unwrap();
        let src = Arc::new(Source::open(&p, OpenMode::Chunked).unwrap());
        let buf = buffer_of(src, false).unwrap();
        let to = relocate(&buf, &ev, &CancelToken::new()).unwrap();
        assert_eq!(to.start, ev.start + 10);
    }

    #[test]
    fn the_format_round_trips_and_refuses_newer_versions() {
        let mut c = Case::new("  T  ");
        assert_eq!(c.title, "T");
        c.summary = "s".into();
        c.sources.push(SourceRef {
            id: 1,
            path: "/var/log/a.log".into(),
            rel: None,
            member: Some("x/y.log".into()),
            unpacked: true,
            size: 10,
            modified: None,
            head_sha256: "00".into(),
            head_len: 10,
            encoding: "UTF-8".into(),
        });
        let back = Case::parse(&c.to_json()).unwrap();
        assert_eq!(back, c);
        // Unknown fields are skipped; missing optional ones take their defaults.
        let text = r#"{"format":"bigtext-case","version":1,"future":[1],
            "evidence":[{"source":1,"start":5,"end":9,"line":3,"sha256":"ab","text":"x","color":"red"}]}"#;
        let c = Case::parse(text).unwrap();
        assert!(c.evidence[0].line_exact);
        assert_eq!(c.title, "");
        let newer = r#"{"format":"bigtext-case","version":2}"#;
        assert!(Case::parse(newer).unwrap_err().contains("newer BigText"));
        assert!(Case::parse(r#"{"version":1}"#).is_err());
        assert!(Case::parse("not json").is_err());
    }

    #[test]
    fn addresses_lose_their_secrets() {
        assert_eq!(
            clean_address(
                "https://ann:secret@x.org/a/b.log?X-Amz-Signature=1&part=2&X-Amz-Credential=k#top"
            ),
            "https://ann@x.org/a/b.log?part=2#top"
        );
        assert_eq!(
            clean_address("https://acct.blob.core.windows.net/c/a.log?sv=2024&se=x&sig=y"),
            "https://acct.blob.core.windows.net/c/a.log"
        );
        assert_eq!(clean_address("s3://logs/a.gz"), "s3://logs/a.gz");
        assert_eq!(clean_address("ann@web1:/var/log/x"), "ann@web1:/var/log/x");
        assert_eq!(
            clean_address("ssh://ann:pw@web1:2222/var/log/x"),
            "ssh://ann@web1:2222/var/log/x"
        );
    }

    #[test]
    fn times_sort_and_report() {
        let ev = |time: Option<&str>, utc: Option<&str>, note: &str| Evidence {
            source: 1,
            start: 0,
            end: 1,
            line: 1,
            line_exact: true,
            sha256: String::new(),
            text: "a ```b```".into(),
            text_cut: false,
            time: time.map(Into::into),
            zone: None,
            utc: utc.map(Into::into),
            note: note.into(),
            added: String::new(),
        };
        let mut c = Case::new("Outage");
        c.sources.push(SourceRef {
            id: 1,
            path: "/var/log/app.log".into(),
            rel: None,
            member: None,
            unpacked: false,
            size: 2048,
            modified: Some("2026-12-08T09:00:00Z".into()),
            head_sha256: String::new(),
            head_len: 0,
            encoding: "UTF-8".into(),
        });
        c.evidence = vec![
            ev(None, None, "no time"),
            ev(Some("2026-12-08 10:00:00"), None, "ten"),
            ev(
                Some("2026-12-08T09:30:00+05:00"),
                Some("2026-12-08T04:30:00Z"),
                "half past nine",
            ),
        ];
        c.sort_by_time();
        let notes: Vec<&str> = c.evidence.iter().map(|e| e.note.as_str()).collect();
        assert_eq!(notes, ["half past nine", "ten", "no time"]);
        let r = Report {
            sources: vec![(1, SourceState::Grown)],
            evidence: vec![EvidenceState::Ok, EvidenceState::Changed, EvidenceState::Ok],
        };
        let md = markdown(&c, Some(&r), &|t| t.to_string());
        assert!(md.starts_with(
            "# Outage\n\n## Sources\n\n| # | File | Size | Modified | Check result |"
        ));
        assert!(md.contains(
            "| 1 | `/var/log/app.log` | 2.00 KB | 2026-12-08T09:00:00Z | Grown (lines added) |"
        ));
        assert!(md.contains("### 2. app.log, Line 1 · 2026-12-08 10:00:00\n\nten\n\n````text\na ```b```\n````\n\n> Changed since it was added"));
        assert!(md.ends_with("````\n"));
        assert_eq!(utc_text(UNIX_EPOCH), "1970-01-01T00:00:00Z");

        // Several lines: a span, CRLF and a lone CR count as one break each.
        let mut e = ev(None, None, "");
        e.line = 1234;
        e.text = "a\r\nb\rc\nd".into();
        assert_eq!(e.lines(), Some(4));
        assert_eq!(e.line_span(), ("1,234–1,237".to_string(), true));
        e.line_exact = false;
        e.text_cut = true;
        assert_eq!(e.line_span(), ("~1,234–…".to_string(), true));
        c.evidence = vec![e];
        let md = markdown(&c, None, &|t| t.to_string());
        assert!(md.contains("### 1. app.log, Lines ~1,234–…\n"), "{md}");
    }
}
