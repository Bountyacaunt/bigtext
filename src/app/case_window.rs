//! File → Investigation case…: the findings of an investigation across files, kept in a
//! `.bigtext-case` file (see [`bigtext::case`]): a title and summary, the files, and lines
//! from them with notes and times. Edit → Add line to case takes the caret's line (or the
//! selected lines); Check tells which lines are no longer where they were taken, and Find moved
//! lines looks for them. The files themselves never go into the case.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bigtext::case::{self, Case, EvidenceState, Opened, Report, SourceRef, SourceState};
use bigtext::file;
use bigtext::jobs::{self, human_bytes, CancelToken};

use super::document::{Document, Restore};
use super::i18n::{tr, trf};
use super::BigTextApp;

/// An excerpt in the window is cut after this many characters.
const SHOWN_CHARS: usize = 140;

/// What to do once unsaved changes are discarded.
#[derive(Clone, Debug, PartialEq)]
enum Pending {
    New,
    Open(PathBuf),
    Choose,
}

/// What a background job of the window ends with.
enum Outcome {
    Checked(Report),
    /// Evidence found again (index, range, 1-based line and whether it is exact), the sources
    /// as they are now, and the check after.
    Relocated {
        moved: Vec<(usize, Range<u64>, u64, bool)>,
        fresh: Vec<SourceRef>,
        report: Report,
    },
}

struct Job {
    cancel: CancelToken,
    result: Arc<Mutex<Option<Outcome>>>,
    relocating: bool,
}

#[derive(Default)]
pub struct CaseUi {
    pub open: bool,
    pub case: Option<Case>,
    pub path: Option<PathBuf>,
    pub dirty: bool,
    pub report: Option<Report>,
    /// Lines found again by the last Find moved lines (for its message).
    pub moved: Option<usize>,
    pub error: Option<String>,
    /// Give this evidence's note the keyboard on the next frame.
    focus: Option<usize>,
    pending: Option<Pending>,
    job: Option<Job>,
}

impl CaseUi {
    pub fn running(&self) -> bool {
        self.job.is_some()
    }

    fn case_dir(&self) -> Option<PathBuf> {
        self.path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
    }
}

/// Where a document's text comes from, as a case names it: a local path, an archive member
/// or compressed file (unpacked), or a remote address. `None` for text with no file.
pub fn origin(d: &Document) -> Option<(String, Option<String>, bool)> {
    if let Some(a) = &d.remote_addr {
        return Some((a.clone(), None, false));
    }
    // Some columns of a Parquet file: its offsets are in no copy the case could open again.
    if d.columnar_part {
        return None;
    }
    if let Some(p) = &d.unpacked_from {
        return Some((file::display_path(p), d.member.clone(), true));
    }
    let p = d.path.as_deref().filter(|_| !d.temporary)?;
    Some((file::display_path(p), None, false))
}

fn state_color(ui: &egui::Ui, ok: bool, warn: bool) -> egui::Color32 {
    if ok {
        ui.visuals().weak_text_color()
    } else if warn {
        ui.visuals().warn_fg_color
    } else {
        ui.visuals().error_fg_color
    }
}

impl BigTextApp {
    pub(crate) fn open_case_window(&mut self) {
        self.case.open = true;
    }

    /// Opens the case file `path` in the window (after asking about unsaved changes).
    pub(crate) fn open_case_file(&mut self, path: PathBuf) {
        self.case.open = true;
        if self.case.dirty {
            self.case.pending = Some(Pending::Open(path));
            return;
        }
        self.load_case(&path);
    }

    /// Reads the case at `path` into the window.
    pub(crate) fn load_case(&mut self, path: &Path) {
        let ui = &mut self.case;
        ui.open = true;
        match Case::load(path) {
            Ok(c) => {
                ui.case = Some(c);
                ui.path = Some(std::path::absolute(path).unwrap_or(path.to_path_buf()));
                ui.dirty = false;
                ui.report = None;
                ui.moved = None;
                ui.error = None;
                if let Some(j) = ui.job.take() {
                    j.cancel.cancel();
                }
            }
            Err(e) => ui.error = Some(e),
        }
    }

    /// Writes the case to `path` (it becomes the case's file).
    pub(crate) fn save_case_to(&mut self, path: &Path) -> bool {
        let ui = &mut self.case;
        let Some(c) = ui.case.as_mut() else {
            return false;
        };
        let path = std::path::absolute(path).unwrap_or(path.to_path_buf());
        let old_dir = ui
            .path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let new_dir = path.parent().map(Path::to_path_buf);
        // Paths from the case's folder follow it to its new place.
        if old_dir != new_dir {
            for s in &mut c.sources {
                if !s.is_remote() {
                    s.rel = new_dir
                        .as_deref()
                        .and_then(|d| case::relative_to(Path::new(&s.path), d));
                }
            }
        }
        match c.save(&path) {
            Ok(()) => {
                ui.path = Some(path.clone());
                ui.dirty = false;
                self.notify(
                    trf(
                        "Case saved to {file}.",
                        &[("file", &file::display_path(&path))],
                    ),
                    Some(path),
                );
                true
            }
            Err(e) => {
                ui.error = Some(super::friendly_io(&e, &path));
                false
            }
        }
    }

    fn save_case(&mut self, choose: bool) {
        match self.case.path.clone() {
            Some(p) if !choose => {
                self.save_case_to(&p);
            }
            _ => {
                let name = self
                    .case
                    .case
                    .as_ref()
                    .map(|c| c.title.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "investigation".into());
                let safe: String = name
                    .chars()
                    .map(|c| {
                        if c.is_alphanumeric() || " -_.".contains(c) {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let mut dlg = super::native_dialog::file()
                    .set_title(tr("Save the investigation case"))
                    .set_file_name(format!("{safe}.{}", case::EXTENSION))
                    .add_filter(tr("Investigation case"), &[case::EXTENSION]);
                if let Some(dir) = self.case.case_dir() {
                    dlg = dlg.set_directory(dir);
                }
                if let Some(p) = dlg.save_file() {
                    self.save_case_to(&p);
                }
            }
        }
    }

    fn choose_case_file(&mut self) {
        let mut dlg = super::native_dialog::file()
            .set_title(tr("Open an investigation case"))
            .add_filter(tr("Investigation case"), &[case::EXTENSION]);
        if let Some(dir) = self.case.case_dir() {
            dlg = dlg.set_directory(dir);
        }
        if let Some(p) = dlg.pick_file() {
            self.load_case(&p);
        }
    }

    fn new_case(&mut self) {
        let ui = &mut self.case;
        if let Some(j) = ui.job.take() {
            j.cancel.cancel();
        }
        ui.case = Some(Case::new(""));
        ui.path = None;
        ui.dirty = false;
        ui.report = None;
        ui.moved = None;
        ui.error = None;
    }

    fn do_pending(&mut self, p: Pending) {
        self.case.dirty = false;
        match p {
            Pending::New => self.new_case(),
            Pending::Open(path) => self.load_case(&path),
            Pending::Choose => self.choose_case_file(),
        }
    }

    /// Edit → Add line to case: the caret's line, or the selected lines, of the active
    /// document. Returns the evidence's index.
    pub(crate) fn add_line_to_case(&mut self) -> Option<usize> {
        let d = self.docs.get(self.active)?;
        let range = d.selection();
        self.add_range_to_case(range.0..range.1, String::new())
    }

    /// Puts the lines of `range` of the active document into the case with `note`.
    pub(crate) fn add_range_to_case(&mut self, range: Range<u64>, note: String) -> Option<usize> {
        let r = self.capture_from_active(range, note);
        self.case.open = true;
        match r {
            Ok(i) => {
                self.case.dirty = true;
                self.case.focus = Some(i);
                self.case.error = None;
                Some(i)
            }
            Err(e) => {
                self.case.error = Some(e);
                None
            }
        }
    }

    fn capture_from_active(&mut self, range: Range<u64>, note: String) -> Result<usize, String> {
        let d = self
            .docs
            .get(self.active)
            .filter(|d| d.is_ready())
            .ok_or_else(|| tr("Open a file first.").to_string())?;
        if d.is_modified() {
            return Err(
                tr("Save the file first: the case points into the file as it is on disk.").into(),
            );
        }
        let (path, member, unpacked) = origin(d).ok_or_else(|| {
            tr("This tab has no file the case could point to: save it first.").to_string()
        })?;
        let mut buf = d.buf.snapshot();
        buf.blocking = true;
        let mut ev = case::capture(&buf, range).map_err(|e| match e {
            case::CaptureError::TooLong => tr("Select less than 1 MB of lines.").to_string(),
            case::CaptureError::Empty => tr("The line is empty.").to_string(),
            case::CaptureError::Read => tr("The lines could not be read.").to_string(),
        })?;
        ev.note = note;
        let dir = self.case.case_dir();
        let src = d.buf.source.clone();
        let sr = case::source_ref(
            &path,
            member,
            unpacked,
            &src,
            src.modified(),
            d.buf.codec.enc.name(),
            dir.as_deref(),
        )
        .map_err(|e| e.to_string())?;
        let c = self.case.case.get_or_insert_with(|| Case::new(""));
        let i = c.add(sr, &src, ev);
        // The check before this line was added says nothing about it.
        self.case.report = None;
        Ok(i)
    }

    /// The Bookmarks window's Add to case: every bookmark of the active document with its note.
    pub(crate) fn add_bookmarks_to_case(&mut self) -> usize {
        let Some(d) = self.docs.get(self.active) else {
            return 0;
        };
        let marks: Vec<(u64, String)> = d
            .bookmarks
            .iter()
            .map(|&at| (at, d.bookmark_notes.get(&at).cloned().unwrap_or_default()))
            .collect();
        let mut added = 0;
        for (at, note) in marks {
            match self.capture_from_active(at..at, note) {
                Ok(_) => added += 1,
                Err(e) => {
                    self.case.error = Some(e);
                    break;
                }
            }
        }
        self.case.open = true;
        if added > 0 {
            self.case.dirty = true;
            self.notify(
                trf(
                    "{n} bookmarks added to the case.",
                    &[("n", &added.to_string())],
                ),
                None,
            );
        }
        added
    }

    /// The text of an open, unedited tab for the source `s` (archive members, compressed files
    /// and remote files are read from there rather than again).
    fn tab_for(&self, s: &SourceRef) -> Option<Opened> {
        self.docs.iter().find_map(|d| {
            let (path, member, unpacked) = origin(d)?;
            (d.is_ready()
                && !d.is_modified()
                && path == s.path
                && member == s.member
                && unpacked == s.unpacked)
                .then(|| Opened {
                    source: d.buf.source.clone(),
                    modified: d.buf.source.modified(),
                })
        })
    }

    /// Check (`relocate` false) or Find moved lines, in the background.
    pub(crate) fn start_case_job(&mut self, relocate: bool) {
        let Some(c) = self.case.case.clone() else {
            return;
        };
        if let Some(j) = self.case.job.take() {
            j.cancel.cancel();
        }
        self.case.error = None;
        self.case.moved = None;
        // Sources open in tabs that cannot be read again here: archives, compressed, remote.
        let tabs: Vec<(u32, Opened)> = c
            .sources
            .iter()
            .filter(|s| s.member.is_some() || s.unpacked || s.is_remote())
            .filter_map(|s| self.tab_for(s).map(|o| (s.id, o)))
            .collect();
        let dir = self.case.case_dir();
        let cancel = CancelToken::new();
        let result = Arc::new(Mutex::new(None));
        self.case.job = Some(Job {
            cancel: cancel.clone(),
            result: result.clone(),
            relocating: relocate,
        });
        let waker = self.waker.clone();
        jobs::spawn("case-check", move || {
            let mut open = |s: &SourceRef| -> Result<Opened, SourceState> {
                if let Some((_, o)) = tabs.iter().find(|t| t.0 == s.id) {
                    return Ok(Opened {
                        source: o.source.clone(),
                        modified: o.modified,
                    });
                }
                case::open_source(s, dir.as_deref())
            };
            let report = case::check(&c, &mut open);
            let outcome = if !relocate {
                Outcome::Checked(report)
            } else {
                let mut moved = Vec::new();
                let mut fresh = Vec::new();
                let mut c2 = c.clone();
                for s in &c.sources {
                    let lost: Vec<usize> = (0..c.evidence.len())
                        .filter(|&i| {
                            c.evidence[i].source == s.id
                                && matches!(
                                    report.evidence[i],
                                    EvidenceState::Changed | EvidenceState::OutOfRange
                                )
                        })
                        .collect();
                    if lost.is_empty() || cancel.is_cancelled() {
                        continue;
                    }
                    let Ok(o) = open(s) else { continue };
                    let index = !o.source.is_remote();
                    let Ok(buf) = case::buffer_of(o.source.clone(), index) else {
                        continue;
                    };
                    let before = moved.len();
                    for i in lost {
                        if let Some(to) = case::relocate(&buf, &c.evidence[i], &cancel) {
                            let (n, exact) = buf.line_of(to.start);
                            let ev = &mut c2.evidence[i];
                            ev.start = to.start;
                            ev.end = to.end;
                            moved.push((i, to, n + 1, exact));
                        }
                    }
                    if moved.len() > before {
                        if let Ok(f) = case::source_ref(
                            &s.path,
                            s.member.clone(),
                            s.unpacked,
                            &o.source,
                            o.modified,
                            &s.encoding,
                            dir.as_deref(),
                        ) {
                            let f = SourceRef {
                                id: s.id,
                                rel: f.rel.clone().or(s.rel.clone()),
                                ..f
                            };
                            if let Some(x) = c2.sources.iter_mut().find(|x| x.id == s.id) {
                                *x = f.clone();
                            }
                            fresh.push(f);
                        }
                    }
                }
                let report = if moved.is_empty() {
                    report
                } else {
                    case::check(&c2, &mut open)
                };
                Outcome::Relocated {
                    moved,
                    fresh,
                    report,
                }
            };
            if !cancel.is_cancelled() {
                *result.lock().unwrap() = Some(outcome);
            }
            waker();
        });
    }

    /// Takes a finished check.
    pub(super) fn poll_case_job(&mut self) {
        let ui = &mut self.case;
        let Some(j) = &ui.job else { return };
        let Some(r) = j.result.lock().unwrap().take() else {
            return;
        };
        ui.job = None;
        match r {
            Outcome::Checked(report) => ui.report = Some(report),
            Outcome::Relocated {
                moved,
                fresh,
                report,
            } => {
                if let Some(c) = ui.case.as_mut() {
                    for (i, to, line, exact) in &moved {
                        if let Some(ev) = c.evidence.get_mut(*i) {
                            ev.start = to.start;
                            ev.end = to.end;
                            ev.line = *line;
                            ev.line_exact = *exact;
                        }
                    }
                    for f in fresh {
                        if let Some(x) = c.sources.iter_mut().find(|x| x.id == f.id) {
                            *x = f;
                        }
                    }
                }
                if !moved.is_empty() {
                    ui.dirty = true;
                }
                ui.moved = Some(moved.len());
                ui.report = Some(report);
            }
        }
    }

    /// Opens the evidence's file (if it is not open) and selects its lines.
    pub(crate) fn goto_evidence(&mut self, i: usize) {
        let Some(c) = &self.case.case else { return };
        let Some(ev) = c.evidence.get(i).cloned() else {
            return;
        };
        let Some(s) = c.source(ev.source).cloned() else {
            return;
        };
        let at = self.docs.iter().position(|d| {
            origin(d).is_some_and(|(p, m, u)| p == s.path && m == s.member && u == s.unpacked)
        });
        if let Some(i) = at {
            self.active = i;
            let d = &mut self.docs[i];
            if d.is_ready() {
                let len = d.buf.len();
                d.select(ev.start.min(len), ev.end.min(len));
                d.view.center();
            } else {
                d.restore = Some(Restore {
                    select: Some((ev.start, ev.end)),
                    ..Default::default()
                });
            }
            return;
        }
        if s.is_remote() {
            if let Err(e) = self.open_remote(&s.path, super::remote::How::InPlace) {
                self.case.error = Some(e);
                return;
            }
        } else {
            let mut path = PathBuf::from(&s.path);
            if !path.exists() {
                if let Some(p) = s
                    .rel
                    .as_deref()
                    .zip(self.case.case_dir())
                    .map(|(r, d)| d.join(r))
                    .filter(|p| p.exists())
                {
                    path = p;
                } else {
                    self.case.error = Some(trf("{file} was not found.", &[("file", &s.path)]));
                    return;
                }
            }
            self.open_path_member(path, s.member.clone());
        }
        if let Some(d) = self.docs.get_mut(self.active) {
            if d.is_ready() {
                let len = d.buf.len();
                d.select(ev.start.min(len), ev.end.min(len));
                d.view.center();
            } else {
                d.restore = Some(Restore {
                    select: Some((ev.start, ev.end)),
                    ..Default::default()
                });
            }
        }
    }

    /// The case as Markdown, with the last check's states.
    pub(crate) fn case_markdown(&self) -> Option<String> {
        let c = self.case.case.as_ref()?;
        Some(case::markdown(c, self.case.report.as_ref(), &|t| {
            tr(t).to_string()
        }))
    }

    fn save_case_report(&mut self) {
        let Some(md) = self.case_markdown() else {
            return;
        };
        let stem = self
            .case
            .path
            .as_deref()
            .and_then(Path::file_stem)
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "investigation".into());
        let mut dlg = super::native_dialog::file()
            .set_title(tr("Save the case as Markdown"))
            .set_file_name(format!("{stem}.md"))
            .add_filter("Markdown", &["md"]);
        if let Some(dir) = self.case.case_dir() {
            dlg = dlg.set_directory(dir);
        }
        let Some(path) = dlg.save_file() else { return };
        match std::fs::write(&path, md) {
            Ok(()) => self.notify(
                trf(
                    "Report saved to {file}.",
                    &[("file", &path.display().to_string())],
                ),
                Some(path),
            ),
            Err(e) => self.case.error = Some(super::friendly_io(&e, &path)),
        }
    }

    pub(super) fn case_window(&mut self, ctx: &egui::Context) {
        self.poll_case_job();
        if !self.case.open {
            return;
        }
        let mut open = true;
        // What the frame's clicks ask for, done after the window is drawn.
        #[derive(Default)]
        struct Asked {
            new: bool,
            open: bool,
            save: bool,
            save_as: bool,
            check: bool,
            relocate: bool,
            sort: bool,
            copy: bool,
            report: bool,
            add_line: bool,
            add_marks: bool,
            goto: Option<usize>,
            source_open: Option<usize>,
            up: Option<usize>,
            down: Option<usize>,
            remove: Option<usize>,
            discard: bool,
            keep: bool,
            cancel_job: bool,
        }
        let mut a = Asked::default();
        let can_add = self
            .docs
            .get(self.active)
            .is_some_and(|d| d.is_ready() && origin(d).is_some());
        let has_marks = self
            .docs
            .get(self.active)
            .is_some_and(|d| !d.bookmarks.is_empty());
        let ui_state = &mut self.case;
        let title = match &ui_state.path {
            Some(p) => format!(
                "{} — {}{}",
                tr("Investigation case"),
                p.file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default(),
                if ui_state.dirty { " •" } else { "" }
            ),
            None => format!(
                "{}{}",
                tr("Investigation case"),
                if ui_state.dirty { " •" } else { "" }
            ),
        };
        egui::Window::new(title)
            .id(egui::Id::new("case_window"))
            .open(&mut open)
            .default_size([820.0, 520.0])
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                let running = ui_state.job.is_some();
                let has = ui_state.case.is_some();
                ui.horizontal_wrapped(|ui| {
                    a.new = ui.button(tr("New")).clicked();
                    a.open = ui.button(tr("Open…")).clicked();
                    a.save = ui.add_enabled(has, egui::Button::new(tr("Save"))).clicked();
                    a.save_as = ui
                        .add_enabled(has, egui::Button::new(tr("Save as…")))
                        .clicked();
                    ui.separator();
                    let any = ui_state.case.as_ref().is_some_and(|c| !c.evidence.is_empty());
                    a.check = ui
                        .add_enabled(any && !running, egui::Button::new(tr("Check")))
                        .on_hover_text(tr("Reads each file again and tells which lines are no longer where they were taken"))
                        .clicked();
                    let lost = ui_state.report.as_ref().is_some_and(|r| {
                        r.count(EvidenceState::Changed) + r.count(EvidenceState::OutOfRange) > 0
                    });
                    a.relocate = ui
                        .add_enabled(lost && !running, egui::Button::new(tr("Find moved lines")))
                        .on_hover_text(tr("Looks for the changed lines in their files and moves them to where they are now"))
                        .clicked();
                    a.sort = ui
                        .add_enabled(any, egui::Button::new(tr("Sort by time")))
                        .clicked();
                    ui.separator();
                    a.copy = ui
                        .add_enabled(has, egui::Button::new(tr("Copy as Markdown")))
                        .clicked();
                    a.report = ui
                        .add_enabled(has, egui::Button::new(tr("Save report…")))
                        .clicked();
                });
                if let Some(p) = &ui_state.pending {
                    ui.horizontal(|ui| {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            tr("The case has unsaved changes."),
                        );
                        a.discard = ui.button(tr("Discard")).clicked();
                        a.keep = ui.button(tr("Cancel")).clicked();
                        let _ = p;
                    });
                }
                if let Some(e) = &ui_state.error {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
                if running {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        let relocating = ui_state.job.as_ref().is_some_and(|j| j.relocating);
                        ui.label(if relocating {
                            tr("Looking for the moved lines…")
                        } else {
                            tr("Checking the files…")
                        });
                        a.cancel_job = ui.button(tr("Cancel")).clicked();
                    });
                }
                ui.separator();
                let Some(c) = ui_state.case.as_mut() else {
                    ui.weak(tr("No case is open. Edit → Add line to case (Ctrl+Alt+F2) starts one with the caret's line; New starts an empty one, Open… opens a .bigtext-case file."));
                    ui.horizontal(|ui| {
                        a.add_line = ui
                            .add_enabled(can_add, egui::Button::new(tr("Add the caret's line")))
                            .clicked();
                    });
                    return;
                };
                egui::Grid::new("case_head").num_columns(2).show(ui, |ui| {
                    ui.label(tr("Title"));
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut c.title)
                                .desired_width(f32::INFINITY)
                                .hint_text(tr("What is being investigated")),
                        )
                        .changed()
                    {
                        ui_state.dirty = true;
                    }
                    ui.end_row();
                    ui.label(tr("Summary"));
                    if ui
                        .add(
                            egui::TextEdit::multiline(&mut c.summary)
                                .desired_rows(3)
                                .desired_width(f32::INFINITY)
                                .hint_text(tr("What happened, the cause, what was done")),
                        )
                        .changed()
                    {
                        ui_state.dirty = true;
                    }
                    ui.end_row();
                });
                ui.horizontal(|ui| {
                    a.add_line = ui
                        .add_enabled(can_add, egui::Button::new(tr("Add the caret's line")))
                        .on_hover_text(tr("The caret's line, or the selected lines, of the active tab (Ctrl+Alt+F2)"))
                        .clicked();
                    a.add_marks = ui
                        .add_enabled(can_add && has_marks, egui::Button::new(tr("Add this file's bookmarks")))
                        .clicked();
                });
                ui.weak(tr("The case keeps where each line is, its time and a short excerpt, never the files. Kept beside the files (or above them), it finds them again on another computer."));
                if let Some(r) = &ui_state.report {
                    let ok = r.count(EvidenceState::Ok);
                    let mut text = trf(
                        "{ok} of {n} lines in place",
                        &[("ok", &ok.to_string()), ("n", &r.evidence.len().to_string())],
                    );
                    let changed = r.count(EvidenceState::Changed) + r.count(EvidenceState::OutOfRange);
                    if changed > 0 {
                        text.push_str(&format!(
                            ", {}",
                            trf("{n} changed", &[("n", &changed.to_string())])
                        ));
                    }
                    let unchecked = r.count(EvidenceState::Unchecked);
                    if unchecked > 0 {
                        text.push_str(&format!(
                            ", {}",
                            trf("{n} not checked", &[("n", &unchecked.to_string())])
                        ));
                    }
                    if let Some(m) = ui_state.moved {
                        text.push_str(&format!(
                            " · {}",
                            trf("{n} found again", &[("n", &m.to_string())])
                        ));
                    }
                    ui.colored_label(state_color(ui, r.all_ok(), unchecked > 0 && changed == 0), text);
                }
                ui.separator();
                egui::CollapsingHeader::new(trf(
                    "Files ({n})",
                    &[("n", &c.sources.len().to_string())],
                ))
                .id_salt("case_sources")
                .default_open(true)
                .show(ui, |ui| {
                    egui::Grid::new("case_sources_grid")
                        .striped(true)
                        .num_columns(5)
                        .show(ui, |ui| {
                            for (k, s) in c.sources.iter().enumerate() {
                                ui.label(s.id.to_string());
                                let mut shown = s.path.clone();
                                if let Some(m) = &s.member {
                                    shown.push_str(&format!(" › {m}"));
                                }
                                ui.label(egui::RichText::new(s.name()).strong())
                                    .on_hover_text(&shown);
                                ui.weak(human_bytes(s.size));
                                match ui_state.report.as_ref().and_then(|r| r.source_state(s.id)) {
                                    Some(st) => {
                                        let ok = matches!(st, SourceState::Same | SourceState::Grown);
                                        let warn = matches!(st, SourceState::NotChecked | SourceState::Changed);
                                        let resp = ui.colored_label(
                                            state_color(ui, ok, warn),
                                            tr(case::source_state_text(st)),
                                        );
                                        if let SourceState::Missing(e) = st {
                                            resp.on_hover_text(e);
                                        }
                                    }
                                    None => {
                                        ui.weak("");
                                    }
                                }
                                if ui.small_button(tr("Open")).clicked() {
                                    a.source_open = Some(k);
                                }
                                ui.end_row();
                            }
                        });
                });
                ui.separator();
                ui.strong(trf(
                    "Lines ({n})",
                    &[("n", &c.evidence.len().to_string())],
                ));
                let focus = ui_state.focus.take();
                let names: Vec<(u32, String)> =
                    c.sources.iter().map(|s| (s.id, s.name())).collect();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Grid::new("case_evidence")
                            .striped(true)
                            .num_columns(6)
                            .show(ui, |ui| {
                                let n = c.evidence.len();
                                for (i, ev) in c.evidence.iter_mut().enumerate() {
                                    let name = names
                                        .iter()
                                        .find(|x| x.0 == ev.source)
                                        .map(|x| x.1.as_str())
                                        .unwrap_or("?");
                                    let line = ev.line_span().0;
                                    ui.weak(format!("{}.", i + 1));
                                    if ui
                                        .link(format!("{name}:{line}"))
                                        .on_hover_text(tr("Open the file at these lines"))
                                        .clicked()
                                    {
                                        a.goto = Some(i);
                                    }
                                    ui.vertical(|ui| {
                                        let resp = ui.add_sized(
                                            [260.0, ui.spacing().interact_size.y],
                                            egui::TextEdit::singleline(&mut ev.note)
                                                .hint_text(tr("Add a note")),
                                        );
                                        if focus == Some(i) {
                                            resp.request_focus();
                                            resp.scroll_to_me(Some(egui::Align::Center));
                                        }
                                        if resp.changed() {
                                            ui_state.dirty = true;
                                        }
                                        if let Some(t) = &ev.time {
                                            let mut time = t.clone();
                                            if let Some(z) = ev.zone.as_deref().filter(|z| !t.ends_with(*z)) {
                                                time.push(' ');
                                                time.push_str(z);
                                            }
                                            ui.weak(time);
                                        }
                                    });
                                    let first = ev.text.lines().next().unwrap_or_default();
                                    let mut shown: String = first.chars().take(SHOWN_CHARS).collect();
                                    if first.chars().count() > SHOWN_CHARS || ev.text.contains('\n') || ev.text_cut {
                                        shown.push('…');
                                    }
                                    ui.label(egui::RichText::new(shown).monospace().weak())
                                        .on_hover_text(&ev.text);
                                    match ui_state.report.as_ref().and_then(|r| r.evidence.get(i)) {
                                        Some(st) => {
                                            ui.colored_label(
                                                state_color(ui, *st == EvidenceState::Ok, *st == EvidenceState::Unchecked),
                                                tr(case::evidence_state_text(*st)),
                                            );
                                        }
                                        None => {
                                            ui.weak("");
                                        }
                                    }
                                    ui.horizontal(|ui| {
                                        if ui.add_enabled(i > 0, egui::Button::new("↑").small()).on_hover_text(tr("Move up")).clicked() {
                                            a.up = Some(i);
                                        }
                                        if ui.add_enabled(i + 1 < n, egui::Button::new("↓").small()).on_hover_text(tr("Move down")).clicked() {
                                            a.down = Some(i);
                                        }
                                        if ui.small_button("×").on_hover_text(tr("Remove from the case")).clicked() {
                                            a.remove = Some(i);
                                        }
                                    });
                                    ui.end_row();
                                }
                            });
                    });
            });
        let ui = &mut self.case;
        if a.cancel_job {
            if let Some(j) = ui.job.take() {
                j.cancel.cancel();
            }
        }
        if a.discard {
            if let Some(p) = ui.pending.take() {
                self.do_pending(p);
            }
        } else if a.keep {
            ui.pending = None;
        }
        let ui = &mut self.case;
        if let Some(c) = ui.case.as_mut() {
            let moved = |ui: &mut CaseUi| {
                ui.dirty = true;
                // The states follow their lines.
                ui.report = None;
            };
            if let Some(i) = a.up.filter(|&i| i > 0 && i < c.evidence.len()) {
                c.evidence.swap(i, i - 1);
                moved(ui);
            } else if let Some(i) = a.down.filter(|&i| i + 1 < c.evidence.len()) {
                c.evidence.swap(i, i + 1);
                moved(ui);
            } else if let Some(i) = a.remove.filter(|&i| i < c.evidence.len()) {
                c.evidence.remove(i);
                c.drop_unused_sources();
                moved(ui);
            } else if a.sort {
                c.sort_by_time();
                moved(ui);
            }
        }
        if a.new || a.open {
            let p = if a.new { Pending::New } else { Pending::Choose };
            if self.case.dirty {
                self.case.pending = Some(p);
            } else {
                self.do_pending(p);
            }
        }
        if a.save {
            self.save_case(false);
        }
        if a.save_as {
            self.save_case(true);
        }
        if a.check {
            self.start_case_job(false);
        }
        if a.relocate {
            self.start_case_job(true);
        }
        if a.copy {
            if let (Some(md), Some(ctx)) = (self.case_markdown(), self.ctx_clone()) {
                ctx.copy_text(md);
                self.notify(tr("Case copied as Markdown.").into(), None);
            }
        }
        if a.report {
            self.save_case_report();
        }
        if a.add_line {
            self.add_line_to_case();
        }
        if a.add_marks {
            self.add_bookmarks_to_case();
        }
        if let Some(i) = a.goto {
            self.goto_evidence(i);
        }
        if let Some(k) = a.source_open {
            let first = self.case.case.as_ref().and_then(|c| {
                let id = c.sources.get(k)?.id;
                c.evidence.iter().position(|e| e.source == id)
            });
            if let Some(i) = first {
                self.goto_evidence(i);
            }
        }
        self.case.open = open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_names_where_its_text_comes_from() {
        let mut d = Document::loading(1, PathBuf::from("/var/log/app.log"));
        assert_eq!(
            origin(&d).map(|o| o.0.replace('\\', "/")).as_deref(),
            Some("/var/log/app.log")
        );
        d.temporary = true;
        assert_eq!(origin(&d), None);
        d.unpacked_from = Some(PathBuf::from("/var/log/old.zip"));
        d.member = Some("x/app.log".into());
        let o = origin(&d).unwrap();
        assert_eq!((o.1.as_deref(), o.2), (Some("x/app.log"), true));
        d.remote_addr = Some("https://x.org/a.log".into());
        assert_eq!(
            origin(&d),
            Some(("https://x.org/a.log".into(), None, false))
        );
    }
}
