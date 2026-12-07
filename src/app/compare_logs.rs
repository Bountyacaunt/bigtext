//! Search → Compare logs (before / after)…: two open logs, or two time ranges of the active one,
//! side by side (see [`bigtext::log_compare`]): the summary, then the message patterns by their
//! change in share, the new and the gone ones; a row goes to an example line.

use std::path::Path;
use std::sync::{Arc, Mutex};

use bigtext::jobs::{self, CancelToken, Progress};
use bigtext::log_compare::{self, Comparison, Row, Side, View};
use bigtext::loglevel::Level;
use bigtext::timestamp;

use super::filter_panel::fmt_count;
use super::i18n::{tr, trf};
use super::BigTextApp;

/// Rows shown in each section of the Markdown.
const MARKDOWN_TOP: usize = 20;

/// What the background comparison ends with: the comparison (`None` when cancelled) or an
/// error.
type Outcome = Result<Option<Comparison>, String>;

/// A comparison running in the background.
struct Job {
    cancel: CancelToken,
    progress: Progress,
    result: Arc<Mutex<Option<Outcome>>>,
    sides: Sides,
}

/// The documents compared (A before, B after) and their names in the report.
#[derive(Clone)]
struct Sides {
    a: u64,
    b: u64,
    a_name: String,
    b_name: String,
}

#[derive(Default)]
pub struct CompareLogsUi {
    pub open: bool,
    /// Two time ranges of the active log, rather than two logs.
    pub by_time: bool,
    /// The log after (B), when two logs are compared.
    pub b_doc: Option<u64>,
    pub a_from: String,
    pub a_to: String,
    pub b_from: String,
    pub b_to: String,
    pub view: View,
    error: Option<String>,
    job: Option<Job>,
    done: Option<(Comparison, Sides)>,
}

impl CompareLogsUi {
    /// The result (for the self-test).
    pub fn result(&self) -> Option<&Comparison> {
        self.done.as_ref().map(|d| &d.0)
    }

    pub fn running(&self) -> bool {
        self.job.is_some()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

/// "+20.0 %", or N/A.
fn rel(a: f64, b: f64) -> String {
    if a <= 0.0 {
        return tr("N/A").into();
    }
    let d = (b - a) * 100.0 / a;
    format!("{}{:.1} %", if d >= 0.0 { "+" } else { "−" }, d.abs())
}

fn or_na(v: Option<String>) -> String {
    v.unwrap_or_else(|| tr("N/A").into())
}

impl BigTextApp {
    pub(crate) fn open_compare_logs(&mut self) {
        let ui = &mut self.compare_logs;
        ui.open = true;
        let active = self.docs.get(self.active).map(|d| d.id);
        let open = |id: u64| self.docs.iter().any(|d| d.id == id);
        // B: the tab used last before the active one, at first.
        if ui.b_doc.is_none_or(|b| Some(b) == active || !open(b)) {
            ui.b_doc = self
                .mru
                .iter()
                .copied()
                .find(|&id| Some(id) != active && open(id))
                .or_else(|| {
                    self.docs
                        .iter()
                        .map(|d| d.id)
                        .find(|&id| Some(id) != active)
                });
        }
    }

    /// Starts the comparison with the window's choices.
    pub(crate) fn start_compare_logs(&mut self) {
        let ui = &mut self.compare_logs;
        if let Some(j) = ui.job.take() {
            j.cancel.cancel();
        }
        ui.error = None;
        let Some(a) = self.docs.get(self.active).filter(|d| d.is_ready()) else {
            return;
        };
        let b = if ui.by_time {
            a
        } else {
            match self.docs.iter().find(|d| Some(d.id) == ui.b_doc) {
                Some(b) if b.is_ready() => b,
                _ => {
                    ui.error = Some(tr("Choose the log after (B).").into());
                    return;
                }
            }
        };
        let (sa, sb) = (a.buf.snapshot(), b.buf.snapshot());
        let cancel = CancelToken::new();
        // The time ranges, found by binary search in the log.
        let range = |buf: &bigtext::text::TextBuf, from: &str, to: &str| {
            let parse = |t: &str| {
                let t = t.trim();
                if t.is_empty() {
                    return Ok(None);
                }
                timestamp::parse_input(t)
                    .map(Some)
                    .ok_or_else(|| trf("Not a time: {text}", &[("text", t)]))
            };
            let (f, t) = (parse(from)?, parse(to)?);
            if f.is_none() && t.is_none() {
                return Ok((0, buf.len()));
            }
            log_compare::time_span(buf, f, t, &cancel)
                .map_err(|_| tr("The log has no timestamps.").to_string())
        };
        let (ra, rb) = if ui.by_time {
            match (
                range(&sa, &ui.a_from, &ui.a_to),
                range(&sb, &ui.b_from, &ui.b_to),
            ) {
                (Ok(x), Ok(y)) => (x, y),
                (Err(e), _) | (_, Err(e)) => {
                    ui.error = Some(e);
                    return;
                }
            }
        } else {
            ((0, sa.len()), (0, sb.len()))
        };
        let name = |title: &str, from: &str, to: &str| {
            if !ui.by_time || (from.trim().is_empty() && to.trim().is_empty()) {
                title.to_string()
            } else {
                format!("{title} ({} – {})", from.trim(), to.trim())
            }
        };
        let sides = Sides {
            a: a.id,
            b: b.id,
            a_name: name(&a.title, &ui.a_from, &ui.a_to),
            b_name: name(&b.title, &ui.b_from, &ui.b_to),
        };
        let progress = Progress::new(0);
        let result = Arc::new(Mutex::new(None));
        ui.job = Some(Job {
            cancel: cancel.clone(),
            progress: progress.clone(),
            result: result.clone(),
            sides,
        });
        let waker = self.waker.clone();
        jobs::spawn("compare-logs", move || {
            let r = log_compare::compare(
                &Side {
                    buf: &sa,
                    range: ra,
                },
                &Side {
                    buf: &sb,
                    range: rb,
                },
                &cancel,
                Some(&progress),
            );
            *result.lock().unwrap() = Some(r.map_err(|e| e.to_string()));
            waker();
        });
    }

    /// Takes the finished comparison.
    fn poll_compare_logs(&mut self) {
        let ui = &mut self.compare_logs;
        let Some(j) = &ui.job else { return };
        let Some(r) = j.result.lock().unwrap().take() else {
            return;
        };
        let sides = j.sides.clone();
        ui.job = None;
        match r {
            Ok(Some(c)) => ui.done = Some((c, sides)),
            Ok(None) => {}
            Err(e) => ui.error = Some(e),
        }
    }

    /// The finished comparison as Markdown.
    pub(crate) fn compare_logs_markdown(&self) -> Option<String> {
        let (c, s) = self.compare_logs.done.as_ref()?;
        Some(c.markdown(&s.a_name, &s.b_name, MARKDOWN_TOP, &|t| tr(t).to_string()))
    }

    fn save_compare_logs_markdown(&mut self) {
        let Some(md) = self.compare_logs_markdown() else {
            return;
        };
        let Some(path) = super::native_dialog::file()
            .set_title(tr("Save the comparison as Markdown"))
            .set_file_name("log comparison.md")
            .add_filter("Markdown", &["md"])
            .save_file()
        else {
            return;
        };
        match std::fs::write(&path, md) {
            Ok(()) => self.notify(
                trf(
                    "Comparison saved to {file}.",
                    &[("file", &path.display().to_string())],
                ),
                Some(path),
            ),
            Err(e) => self.notify(format!("{}: {e}", path.display()), None),
        }
    }

    /// Shows the example line of a row: its first line after (B) for a new pattern, else before (A).
    pub(crate) fn goto_compare_row(&mut self, r: &Row) {
        let Some((_, s)) = &self.compare_logs.done else {
            return;
        };
        let (doc, off) = match (r.a_first, r.b_first) {
            (Some(a), _) => (s.a, a),
            (None, Some(b)) => (s.b, b),
            _ => return,
        };
        if let Some(i) = self.docs.iter().position(|d| d.id == doc) {
            self.active = i;
            let d = &mut self.docs[i];
            if off <= d.buf.len() {
                d.goto_offset(off);
            }
        }
    }

    pub(super) fn compare_logs_window(&mut self, ctx: &egui::Context) {
        if !self.compare_logs.open {
            return;
        }
        self.poll_compare_logs();
        let mut open = true;
        let (mut start, mut copy, mut save, mut cancel) = (false, false, false, false);
        let mut goto: Option<Row> = None;
        let active = self.docs.get(self.active);
        let others: Vec<(u64, String)> = self
            .docs
            .iter()
            .filter(|d| Some(d.id) != active.map(|a| a.id))
            .map(|d| (d.id, d.title.clone()))
            .collect();
        let ui_state = &mut self.compare_logs;
        egui::Window::new(tr("Compare logs: before and after"))
            .open(&mut open)
            .default_size([820.0, 560.0])
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                let Some(a) = active else {
                    ui.weak(tr("Open a log first."));
                    return;
                };
                ui.horizontal(|ui| {
                    ui.radio_value(&mut ui_state.by_time, false, tr("Two logs"));
                    ui.radio_value(&mut ui_state.by_time, true, tr("Two time ranges of this log"));
                });
                if ui_state.by_time {
                    egui::Grid::new("compare_logs_times").num_columns(5).show(ui, |ui| {
                        for (label, from, to) in [
                            (tr("A (before)"), &mut ui_state.a_from, &mut ui_state.a_to),
                            (tr("B (after)"), &mut ui_state.b_from, &mut ui_state.b_to),
                        ] {
                            ui.label(label);
                            ui.label(tr("from"));
                            ui.add(egui::TextEdit::singleline(from).hint_text("14:00").desired_width(150.0));
                            ui.label(tr("to"));
                            ui.add(egui::TextEdit::singleline(to).hint_text("14:30").desired_width(150.0));
                            ui.end_row();
                        }
                    });
                    ui.weak(tr("A range takes its from time, not its to time, so 14:00–14:30 and 14:30–15:00 share no line. A time without a date is on the log's first day; an empty field is the start or the end of the log."));
                } else {
                    egui::Grid::new("compare_logs_files").num_columns(2).show(ui, |ui| {
                        ui.label(tr("A (before)"));
                        ui.strong(&a.title);
                        ui.end_row();
                        ui.label(tr("B (after)"));
                        let shown = others
                            .iter()
                            .find(|o| Some(o.0) == ui_state.b_doc)
                            .map_or_else(|| tr("Open the other log in a tab").to_string(), |o| o.1.clone());
                        egui::ComboBox::from_id_salt("compare_logs_b")
                            .selected_text(shown)
                            .width(320.0)
                            .show_ui(ui, |ui| {
                                for (id, title) in &others {
                                    ui.selectable_value(&mut ui_state.b_doc, Some(*id), title);
                                }
                            });
                        ui.end_row();
                    });
                }
                ui.horizontal(|ui| {
                    if let Some(j) = &ui_state.job {
                        ui.spinner();
                        ui.label(format!("{:.0} %", j.progress.fraction() * 100.0));
                        if ui.button(tr("Cancel")).clicked() {
                            cancel = true;
                        }
                    } else if ui
                        .add_enabled(a.is_ready(), egui::Button::new(tr("Compare")))
                        .clicked()
                    {
                        start = true;
                    }
                    let done = ui_state.done.is_some();
                    if ui.add_enabled(done, egui::Button::new(tr("Copy as Markdown"))).clicked() {
                        copy = true;
                    }
                    if ui.add_enabled(done, egui::Button::new(tr("Save as Markdown…"))).clicked() {
                        save = true;
                    }
                });
                if let Some(e) = &ui_state.error {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
                let Some((c, s)) = &ui_state.done else { return };
                ui.separator();
                summary(ui, c, s);
                ui.separator();
                ui.horizontal(|ui| {
                    let n = |v| c.view(v).len() as u64;
                    for (v, label) in [
                        (View::Changes, tr("Changes")),
                        (View::New, tr("Only in B")),
                        (View::Gone, tr("Only in A")),
                        (View::All, tr("All")),
                    ] {
                        let text = if v == View::Changes { label.to_string() } else { format!("{label} ({})", fmt_count(n(v))) };
                        ui.selectable_value(&mut ui_state.view, v, text);
                    }
                });
                let rows = c.view(ui_state.view);
                if rows.is_empty() {
                    ui.weak(tr("None."));
                    return;
                }
                let h = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
                egui::ScrollArea::both().auto_shrink([false, false]).show_rows(ui, h, rows.len(), |ui, range| {
                    egui::Grid::new("compare_logs_rows").striped(true).num_columns(7).show(ui, |ui| {
                        for head in ["A", "B"] {
                            ui.strong(head);
                        }
                        ui.strong(format!("{} A", tr("Share")));
                        ui.strong(format!("{} B", tr("Share")));
                        ui.strong(tr("Change"));
                        ui.strong(tr("Level"));
                        ui.strong(tr("Message pattern"));
                        ui.end_row();
                        for r in &rows[range] {
                            ui.label(fmt_count(r.a));
                            ui.label(fmt_count(r.b));
                            ui.label(or_na(c.share_a(r).map(log_compare::pct_text)));
                            ui.label(or_na(c.share_b(r).map(log_compare::pct_text)));
                            let d = c.delta(r);
                            let text = or_na(d.map(log_compare::pp_text));
                            // Warnings and errors: more is worse, fewer is better.
                            let bad = matches!(r.level, Some(Level::Error | Level::Warn));
                            match d.filter(|_| bad) {
                                Some(d) if d >= 0.5 => ui.colored_label(super::theme::warn_text(ui), text),
                                Some(d) if d <= -0.5 => ui.colored_label(super::theme::ok_text(ui), text),
                                _ => ui.label(text),
                            };
                            ui.label(r.level.map(Level::name).unwrap_or_default());
                            if ui
                                .link(egui::RichText::new(&r.text).monospace())
                                .on_hover_text(tr("Go to an example line"))
                                .clicked()
                            {
                                goto = Some((*r).clone());
                            }
                            ui.end_row();
                        }
                    });
                });
            });
        if cancel {
            if let Some(j) = self.compare_logs.job.take() {
                j.cancel.cancel();
            }
        }
        if start {
            self.start_compare_logs();
        }
        if copy {
            if let (Some(md), Some(ctx)) = (self.compare_logs_markdown(), self.ctx_clone()) {
                ctx.copy_text(md);
                self.notify(tr("Comparison copied as Markdown.").into(), None);
            }
        }
        if save {
            self.save_compare_logs_markdown();
        }
        if let Some(r) = goto {
            self.goto_compare_row(&r);
        }
        if !open {
            if let Some(j) = self.compare_logs.job.take() {
                j.cancel.cancel();
            }
        }
        self.compare_logs.open = open;
    }
}

/// The summary: lines, time span, patterns, and for web logs requests, error rates and request
/// times, A against B.
fn summary(ui: &mut egui::Ui, c: &Comparison, s: &Sides) {
    let (a, b) = (&c.a, &c.b);
    let short = |n: &str| {
        Path::new(n)
            .file_name()
            .map_or_else(|| n.to_string(), |x| x.to_string_lossy().into_owned())
    };
    egui::Grid::new("compare_logs_summary")
        .striped(true)
        .num_columns(4)
        .show(ui, |ui| {
            ui.label("");
            ui.strong(format!("A: {}", short(&s.a_name)));
            ui.strong(format!("B: {}", short(&s.b_name)));
            ui.strong(tr("Change"));
            ui.end_row();
            let mut row = |label: &str, x: String, y: String, d: String| {
                ui.label(label);
                ui.label(x);
                ui.label(y);
                ui.label(d);
                ui.end_row();
            };
            row(
                tr("Lines"),
                fmt_count(a.lines),
                fmt_count(b.lines),
                rel(a.lines as f64, b.lines as f64),
            );
            let span = |st: &log_compare::Stats| match (&st.first_time, &st.last_time) {
                (Some(f), Some(l)) => format!("{f} – {l}"),
                _ => tr("N/A").into(),
            };
            row(tr("Time"), span(a), span(b), String::new());
            let (pa, pb) = (a.patterns() as i64, b.patterns() as i64);
            row(
                tr("Message patterns"),
                fmt_count(pa as u64),
                fmt_count(pb as u64),
                format!("{}{}", if pb >= pa { "+" } else { "−" }, (pb - pa).abs()),
            );
            if a.web.is_none() && b.web.is_none() {
                return;
            }
            let req = |st: &log_compare::Stats| st.web.as_ref().map(|w| w.requests);
            row(
                tr("Requests"),
                or_na(req(a).map(fmt_count)),
                or_na(req(b).map(fmt_count)),
                match (req(a), req(b)) {
                    (Some(x), Some(y)) => rel(x as f64, y as f64),
                    _ => tr("N/A").into(),
                },
            );
            type Rate = fn(&log_compare::Web) -> Option<f64>;
            for (label, f) in [
                ("4xx", log_compare::Web::client_rate as Rate),
                ("5xx", log_compare::Web::server_rate),
            ] {
                let (x, y) = (a.web.as_ref().and_then(f), b.web.as_ref().and_then(f));
                row(
                    label,
                    or_na(x.map(log_compare::pct_text)),
                    or_na(y.map(log_compare::pct_text)),
                    or_na(x.zip(y).map(|(x, y)| log_compare::pp_text(y - x))),
                );
            }
            for (label, q) in [("p50", 0.5), ("p95", 0.95), ("p99", 0.99)] {
                let (x, y) = (
                    a.web.as_ref().and_then(|w| w.quantile(q)),
                    b.web.as_ref().and_then(|w| w.quantile(q)),
                );
                row(
                    label,
                    or_na(x.map(log_compare::secs_text)),
                    or_na(y.map(log_compare::secs_text)),
                    match (x, y) {
                        (Some(x), Some(y)) => rel(x, y),
                        _ => tr("N/A").into(),
                    },
                );
            }
        });
}
