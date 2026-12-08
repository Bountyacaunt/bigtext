//! Search → Trace waterfall…: the traces of an OpenTelemetry, Jaeger or Zipkin export (or of
//! JSON log lines with span ids and durations, see [`bigtext::trace`]) as a list, and the chosen
//! one as a waterfall: each span under its parent with a bar for when it ran. A click on a span
//! goes to its record; ▸ folds the spans under it.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bigtext::jobs::{self, CancelToken, Progress};
use bigtext::trace::{self, Row, Sort, Traces, NO_OFFSET};

use super::filter_panel::fmt_count;
use super::i18n::{tr, trf};
use super::BigTextApp;

/// What the background reading ends with: the traces (`None` when cancelled) or an error.
type Outcome = Result<Option<Traces>, String>;

/// Indentation per level of the waterfall, and the deepest level indented.
const INDENT: f32 = 12.0;
const INDENT_MAX: u32 = 24;

struct Job {
    cancel: CancelToken,
    progress: Progress,
    result: Arc<Mutex<Option<Outcome>>>,
    doc: u64,
    version: u64,
}

#[derive(Default)]
pub struct TracesUi {
    pub open: bool,
    job: Option<Job>,
    /// What was read: the document, its version and the traces.
    pub data: Option<(u64, u64, Arc<Traces>)>,
    pub error: Option<String>,
    pub sort: Sort,
    pub filter: String,
    /// The list's order for (sort, filter).
    order: Option<((Sort, String), Vec<usize>)>,
    /// The chosen trace.
    pub selected: Option<usize>,
    /// Its waterfall, the spans folded and the rows shown.
    tree: Vec<Row>,
    collapsed: HashSet<usize>,
    pub visible: Vec<Row>,
    /// A trace id to choose once the reading ends (the caret's).
    want: Option<String>,
}

impl TracesUi {
    pub fn running(&self) -> bool {
        self.job.is_some()
    }

    pub fn traces(&self) -> Option<&Traces> {
        self.data.as_ref().map(|d| &*d.2)
    }

    /// Shows the rows of the chosen trace's waterfall, without those under folded spans.
    fn refresh_rows(&mut self) {
        self.visible.clear();
        let mut hide_below: Option<u32> = None;
        for r in &self.tree {
            if let Some(d) = hide_below {
                if r.depth > d {
                    continue;
                }
                hide_below = None;
            }
            self.visible.push(*r);
            if self.collapsed.contains(&r.span) {
                hide_below = Some(r.depth);
            }
        }
    }

    /// Chooses trace `t`: its waterfall, nothing folded.
    pub fn select(&mut self, t: usize) {
        let Some(data) = self.traces() else { return };
        if t >= data.traces.len() {
            return;
        }
        self.tree = data.tree(t);
        self.selected = Some(t);
        self.collapsed.clear();
        self.refresh_rows();
    }

    /// Folds or unfolds the spans under `span`.
    pub fn toggle(&mut self, span: usize) {
        if !self.collapsed.remove(&span) {
            self.collapsed.insert(span);
        }
        self.refresh_rows();
    }

    /// The list of traces in the chosen order, kept until the order or the filter changes.
    fn order(&mut self) -> Vec<usize> {
        let key = (self.sort, self.filter.clone());
        if self.order.as_ref().map(|o| &o.0) != Some(&key) {
            let v = self
                .traces()
                .map(|d| d.sorted(self.sort, &self.filter))
                .unwrap_or_default();
            self.order = Some((key, v));
        }
        self.order.as_ref().map(|o| o.1.clone()).unwrap_or_default()
    }
}

/// What the window asks for after it is drawn.
enum Act {
    Select(usize),
    Toggle(usize),
    Goto(usize),
    Filter,
    Rerun,
}

/// A color per service (by its number), for the bars.
fn service_color(service: u32, dark: bool) -> egui::Color32 {
    const DARK: [(u8, u8, u8); 8] = [
        (86, 156, 214),
        (78, 201, 176),
        (220, 180, 90),
        (197, 134, 192),
        (156, 220, 120),
        (120, 170, 250),
        (230, 150, 110),
        (180, 180, 200),
    ];
    const LIGHT: [(u8, u8, u8); 8] = [
        (30, 100, 180),
        (20, 140, 120),
        (170, 120, 20),
        (150, 70, 150),
        (70, 140, 40),
        (60, 100, 200),
        (190, 90, 40),
        (110, 110, 140),
    ];
    let (r, g, b) = if dark { DARK } else { LIGHT }[service as usize % 8];
    egui::Color32::from_rgb(r, g, b)
}

impl BigTextApp {
    /// Opens the window and reads the active document's spans, unless they were read from this
    /// version already; the trace on the caret's line is chosen.
    pub(crate) fn open_traces(&mut self) {
        self.traces.open = true;
        self.traces.want = self
            .caret_ids()
            .into_iter()
            .find(|f| f.key.to_ascii_lowercase().contains("trace"))
            .map(|f| f.value);
        let Some(d) = self.docs.get(self.active) else {
            return;
        };
        let fresh = self
            .traces
            .data
            .as_ref()
            .is_some_and(|x| x.0 == d.id && x.1 == d.version);
        let running = self
            .traces
            .job
            .as_ref()
            .is_some_and(|j| j.doc == d.id && j.version == d.version);
        if fresh {
            self.choose_wanted_trace();
        } else if !running {
            self.start_traces();
        }
    }

    /// Reads the active document's spans in the background.
    pub(crate) fn start_traces(&mut self) {
        let ui = &mut self.traces;
        if let Some(j) = ui.job.take() {
            j.cancel.cancel();
        }
        ui.error = None;
        let Some(d) = self.docs.get(self.active).filter(|d| d.is_ready()) else {
            return;
        };
        let snap = d.buf.snapshot();
        let (cancel, progress) = (CancelToken::new(), Progress::new(d.buf.len()));
        let result = Arc::new(Mutex::new(None));
        ui.job = Some(Job {
            cancel: cancel.clone(),
            progress: progress.clone(),
            result: result.clone(),
            doc: d.id,
            version: d.version,
        });
        let waker = self.waker.clone();
        jobs::spawn("traces", move || {
            let r = trace::read(&snap, &cancel, Some(&progress));
            *result.lock().unwrap() = Some(r.map_err(|e| e.to_string()));
            waker();
        });
    }

    /// Takes the finished reading.
    fn poll_traces(&mut self) {
        let ui = &mut self.traces;
        let Some(j) = &ui.job else { return };
        let Some(r) = j.result.lock().unwrap().take() else {
            return;
        };
        let (doc, version) = (j.doc, j.version);
        ui.job = None;
        match r {
            Ok(Some(t)) => {
                ui.data = Some((doc, version, Arc::new(t)));
                ui.order = None;
                ui.selected = None;
                ui.tree.clear();
                ui.visible.clear();
                self.choose_wanted_trace();
            }
            Ok(None) => {}
            Err(e) if e == trace::NOT_UTF8 => ui.error = Some(tr(trace::NOT_UTF8).to_string()),
            Err(e) => ui.error = Some(e),
        }
    }

    /// Chooses the caret's trace, else keeps the choice, else the first of the list.
    fn choose_wanted_trace(&mut self) {
        let ui = &mut self.traces;
        let want = ui.want.take();
        let Some(data) = ui.data.as_ref().map(|d| d.2.clone()) else {
            return;
        };
        if let Some(t) = want.and_then(|w| data.find(&w)) {
            ui.select(t);
        } else if ui.selected.is_none() {
            if let Some(&t) = ui.order().first() {
                ui.select(t);
            }
        }
    }

    /// Goes to the record of span `i` in the document it was read from: its id selected when
    /// the record holds several spans, else the whole line.
    pub(crate) fn goto_trace_span(&mut self, i: usize) {
        let Some((doc, _, data)) = self.traces.data.clone() else {
            return;
        };
        let Some(s) = data.spans.get(i) else { return };
        let Some(at) = self.docs.iter().position(|d| d.id == doc) else {
            return;
        };
        self.active = at;
        let d = &mut self.docs[at];
        if s.offset == NO_OFFSET || s.offset >= d.buf.len() {
            return;
        }
        let Some((ls, le, _)) = d.line_bounds(s.offset, 64 << 20) else {
            d.goto_offset(s.offset);
            return;
        };
        let id = s.id().text();
        let found = id.and_then(|id| {
            let line = d.buf.read(ls..le)?;
            let hay = line.to_ascii_lowercase();
            memchr::memmem::find_iter(&hay, id.as_bytes())
                .find(|&k| {
                    // The id itself, not a longer one that ends or starts with it.
                    let before = k.checked_sub(1).map(|b| hay[b]);
                    let after = hay.get(k + id.len()).copied();
                    !before.is_some_and(|c| c.is_ascii_alphanumeric())
                        && !after.is_some_and(|c| c.is_ascii_alphanumeric())
                })
                .map(|k| (ls + k as u64, ls + (k + id.len()) as u64))
        });
        let (a, b) = found.unwrap_or((ls, le));
        d.select(a, b);
        d.view.center();
    }

    /// Filters the document to the chosen trace's id (Follow an id).
    pub(crate) fn filter_to_trace(&mut self) {
        let Some((doc, _, data)) = self.traces.data.clone() else {
            return;
        };
        let Some(t) = self.traces.selected.and_then(|t| data.traces.get(t)) else {
            return;
        };
        if let Some(at) = self.docs.iter().position(|d| d.id == doc) {
            self.active = at;
            self.follow_id(&t.id);
        }
    }

    pub(super) fn traces_window(&mut self, ctx: &egui::Context) {
        self.poll_traces();
        if !self.traces.open {
            return;
        }
        let mut open = true;
        let mut act: Option<Act> = None;
        let current = self.docs.iter().map(|d| (d.id, d.version, d.title.clone()));
        let current: Vec<(u64, u64, String)> = current.collect();
        let order = self.traces.order();
        let ui_state = &mut self.traces;
        let title = ui_state
            .data
            .as_ref()
            .and_then(|x| current.iter().find(|c| c.0 == x.0))
            .map(|c| format!("{} — {}", tr("Trace waterfall"), c.2))
            .unwrap_or_else(|| tr("Trace waterfall").to_string());
        egui::Window::new(title)
            .id(egui::Id::new("trace_waterfall"))
            .open(&mut open)
            .default_size([980.0, 620.0])
            .resizable(true)
            .show(ctx, |ui| {
                let dark = ui.visuals().dark_mode;
                // The reading.
                if let Some(j) = &ui_state.job {
                    ui.horizontal(|ui| {
                        ui.label(tr("Reading the spans…"));
                        let f = j.progress.fraction();
                        ui.add(
                            egui::ProgressBar::new(f)
                                .desired_width(160.0)
                                .text(format!("{:.0}%", f * 100.0)),
                        );
                        ui.ctx().request_repaint_after(Duration::from_millis(100));
                        if ui.small_button(tr("Cancel")).clicked() {
                            j.cancel.cancel();
                        }
                    });
                }
                if let Some(e) = &ui_state.error {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
                let Some((doc, version, data)) = ui_state.data.clone() else {
                    if ui_state.job.is_none() && ui_state.error.is_none() {
                        ui.weak(tr("Open a trace export or a JSON log first."));
                    }
                    return;
                };
                let stale = !current.iter().any(|c| c.0 == doc && c.1 == version);
                ui.horizontal_wrapped(|ui| {
                    if let Some(f) = data.format {
                        ui.strong(trf(
                            "{n} traces, {spans} spans",
                            &[
                                ("n", &fmt_count(data.traces.len() as u64)),
                                ("spans", &fmt_count(data.spans.len() as u64)),
                            ],
                        ));
                        let name = match f {
                            trace::Format::Fields => tr("JSON log lines"),
                            other => other.name(),
                        };
                        ui.label(format!("· {name}"));
                    }
                    if stale {
                        ui.colored_label(
                            super::theme::warn_text(ui),
                            tr("stale (document changed)"),
                        );
                    }
                    if ui_state.job.is_none() && ui.small_button(tr("Run again")).clicked() {
                        act = Some(Act::Rerun);
                    }
                });
                if data.log_lines > 0 {
                    ui.weak(trf(
                        "{n} JSON lines have trace and span ids but no duration: they are log lines written inside spans (Search → Follow id at caret filters them).",
                        &[("n", &fmt_count(data.log_lines))],
                    ));
                }
                if data.dropped > 0 {
                    ui.colored_label(
                        super::theme::warn_text(ui),
                        trf(
                            "Only the first {n} spans were read; {more} more were left out.",
                            &[
                                ("n", &fmt_count(trace::SPANS_MAX as u64)),
                                ("more", &fmt_count(data.dropped)),
                            ],
                        ),
                    );
                }
                if data.traces.is_empty() {
                    ui.label(tr("No spans found. BigText reads OpenTelemetry (OTLP JSON), Jaeger and Zipkin JSON exports, and JSON log lines with a trace id, a span id and a duration or an end time."));
                    return;
                }
                // The list of traces.
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut ui_state.filter)
                            .hint_text(tr("Trace id, span name or service"))
                            .desired_width(260.0),
                    );
                    for (s, label) in [
                        (Sort::Slowest, tr("Slowest")),
                        (Sort::Errors, tr("Most errors")),
                        (Sort::Spans, tr("Most spans")),
                        (Sort::Start, tr("Earliest")),
                    ] {
                        ui.radio_value(&mut ui_state.sort, s, label);
                    }
                    ui.weak(trf(
                        "{n} shown",
                        &[("n", &fmt_count(order.len() as u64))],
                    ));
                });
                let font = egui::FontId::monospace(12.5);
                let row_h = ui.ctx().fonts_mut(|f| f.row_height(&font)) + 4.0;
                ui.label(
                    egui::RichText::new(format!(
                        "{:<23}  {:>10}  {:>7}  {:>6}  {}",
                        tr("Start (UTC)"),
                        tr("Duration"),
                        tr("Spans"),
                        tr("Errors"),
                        tr("Root span")
                    ))
                    .font(font.clone())
                    .weak(),
                );
                egui::ScrollArea::vertical()
                    .id_salt("trace_list")
                    .max_height(170.0)
                    .auto_shrink([false, true])
                    .show_rows(ui, row_h, order.len(), |ui, range| {
                        for &t in &order[range.start.min(order.len())..range.end.min(order.len())]
                        {
                            let tr_ = &data.traces[t];
                            let text = format!(
                                "{:<23}  {:>10}  {:>7}  {:>6}  {}",
                                trace::time_text(tr_.start),
                                trace::dur_text(tr_.dur()),
                                fmt_count(tr_.len() as u64),
                                fmt_count(tr_.errors as u64),
                                data.label(&data.spans[tr_.root])
                            );
                            let mut rich = egui::RichText::new(text).font(font.clone());
                            // Red for errors, but not on the selection's background.
                            if tr_.errors > 0 && ui_state.selected != Some(t) {
                                rich = rich.color(ui.visuals().error_fg_color);
                            }
                            let resp = ui
                                .add(
                                    egui::Button::selectable(ui_state.selected == Some(t), rich)
                                        .wrap_mode(egui::TextWrapMode::Extend),
                                )
                                .on_hover_text(&tr_.id);
                            if resp.clicked() {
                                act = Some(Act::Select(t));
                            }
                        }
                    });
                ui.separator();
                // The chosen trace.
                let Some(t) = ui_state.selected.filter(|&t| t < data.traces.len()) else {
                    ui.weak(tr("Choose a trace above."));
                    return;
                };
                let tr_ = &data.traces[t];
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("{} {}", tr("Trace"), tr_.id));
                    if ui.small_button(tr("Copy trace id")).clicked() {
                        ui.ctx().copy_text(tr_.id.clone());
                    }
                    if ui
                        .add_enabled(!stale, egui::Button::new(tr("Filter the log to this trace")).small())
                        .clicked()
                    {
                        act = Some(Act::Filter);
                    }
                    if ui.small_button(tr("Copy as text")).clicked() {
                        ui.ctx().copy_text(data.waterfall_text(t));
                    }
                });
                let mut facts = vec![
                    trf("{n} spans", &[("n", &fmt_count(tr_.len() as u64))]),
                    trf("{n} services", &[("n", &tr_.services.to_string())]),
                    trace::dur_text(tr_.dur()),
                    trf("{n} errors", &[("n", &tr_.errors.to_string())]),
                ];
                if tr_.orphans > 0 {
                    facts.push(trf(
                        "{n} spans whose parent is not in the file",
                        &[("n", &fmt_count(tr_.orphans as u64))],
                    ));
                }
                ui.label(format!(
                    "{} · {}",
                    trace::time_text(tr_.start),
                    facts.join(" · ")
                ));
                // The axis.
                let width = ui.available_width();
                let left_w = (width * 0.42).clamp(160.0, 460.0);
                let bar_w = (width - left_w - 8.0).max(40.0);
                let dur = tr_.dur().max(1) as f32;
                let text_color = ui.visuals().text_color();
                let weak = ui.visuals().weak_text_color();
                {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(width, row_h), egui::Sense::hover());
                    let p = ui.painter();
                    for k in 0..=4 {
                        let x = rect.left() + left_w + bar_w * k as f32 / 4.0;
                        let align = match k {
                            0 => egui::Align2::LEFT_CENTER,
                            4 => egui::Align2::RIGHT_CENTER,
                            _ => egui::Align2::CENTER_CENTER,
                        };
                        p.text(
                            egui::pos2(x, rect.center().y),
                            align,
                            trace::dur_text((tr_.dur() as f64 * k as f64 / 4.0) as i64),
                            egui::FontId::proportional(11.0),
                            weak,
                        );
                    }
                }
                let visible = &ui_state.visible;
                egui::ScrollArea::both()
                    .id_salt("trace_rows")
                    .auto_shrink([false, false])
                    .show_rows(ui, row_h, visible.len(), |ui, range| {
                        for r in &visible[range.start.min(visible.len())..range.end.min(visible.len())]
                        {
                            let s = &data.spans[r.span];
                            let (rect, resp) = ui.allocate_exact_size(
                                egui::vec2(width, row_h),
                                egui::Sense::click(),
                            );
                            let p = ui.painter_at(rect);
                            if resp.hovered() {
                                p.rect_filled(rect, 2.0, ui.visuals().widgets.hovered.weak_bg_fill);
                            }
                            let indent = INDENT * r.depth.min(INDENT_MAX) as f32;
                            let x0 = rect.left() + 4.0 + indent;
                            let toggle = egui::Rect::from_min_size(
                                egui::pos2(x0, rect.top()),
                                egui::vec2(14.0, row_h),
                            );
                            if r.children > 0 {
                                let folded = ui_state.collapsed.contains(&r.span);
                                p.text(
                                    toggle.center(),
                                    egui::Align2::CENTER_CENTER,
                                    if folded { "▸" } else { "▾" },
                                    font.clone(),
                                    weak,
                                );
                            }
                            let mut label = data.label(s);
                            if r.orphan {
                                label = format!("⚠ {label}");
                            }
                            let color = if s.error() {
                                ui.visuals().error_fg_color
                            } else {
                                text_color
                            };
                            let left = egui::Rect::from_min_max(
                                rect.left_top(),
                                egui::pos2(rect.left() + left_w - 6.0, rect.bottom()),
                            );
                            p.with_clip_rect(left).text(
                                egui::pos2(toggle.right() + 2.0, rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                label,
                                font.clone(),
                                color,
                            );
                            // The bar.
                            let bx = rect.left() + left_w;
                            let a = ((s.start - tr_.start) as f32 / dur).clamp(0.0, 1.0);
                            let w = (s.dur as f32 / dur).clamp(0.0, 1.0) * bar_w;
                            let bar = egui::Rect::from_min_size(
                                egui::pos2(bx + a * bar_w, rect.top() + 3.0),
                                egui::vec2(w.max(2.0), row_h - 6.0),
                            );
                            let fill = if s.error() {
                                egui::Color32::from_rgb(220, 70, 70)
                            } else {
                                service_color(s.service, dark)
                            };
                            p.rect_filled(bar, 2.0, fill);
                            let d_text = trace::dur_text(s.dur);
                            let small = egui::FontId::proportional(11.0);
                            // After the bar; inside it when it reaches the right edge; else
                            // before it.
                            if bar.right() + 70.0 < rect.right() {
                                p.text(
                                    egui::pos2(bar.right() + 4.0, rect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    d_text,
                                    small,
                                    weak,
                                );
                            } else if bar.width() > 80.0 {
                                p.text(
                                    egui::pos2(bar.right() - 4.0, rect.center().y),
                                    egui::Align2::RIGHT_CENTER,
                                    d_text,
                                    small,
                                    egui::Color32::from_gray(20),
                                );
                            } else {
                                p.text(
                                    egui::pos2(bar.left() - 4.0, rect.center().y),
                                    egui::Align2::RIGHT_CENTER,
                                    d_text,
                                    small,
                                    weak,
                                );
                            }
                            let resp = resp.on_hover_ui(|ui| {
                                ui.strong(data.label(s));
                                ui.label(trf(
                                    "Starts {time} after the trace",
                                    &[("time", &trace::dur_text(s.start - tr_.start))],
                                ));
                                ui.label(trf("Took {time}", &[("time", &trace::dur_text(s.dur))]));
                                if let Some(id) = s.id().text() {
                                    ui.label(trf("Span id {id}", &[("id", &id)]));
                                }
                                if let Some(pid) = s.parent().and_then(|p| p.text()) {
                                    ui.label(trf("Parent {id}", &[("id", &pid)]));
                                }
                                if r.orphan {
                                    ui.colored_label(
                                        super::theme::warn_text(ui),
                                        tr("Its parent span is not in the file."),
                                    );
                                }
                                if s.error() {
                                    ui.colored_label(ui.visuals().error_fg_color, tr("Error"));
                                }
                                ui.weak(tr("Click: go to its record; ▸ folds the spans under it"));
                            });
                            if resp.clicked() {
                                let on_toggle = r.children > 0
                                    && resp
                                        .interact_pointer_pos()
                                        .is_some_and(|pos| toggle.contains(pos));
                                act = Some(if on_toggle {
                                    Act::Toggle(r.span)
                                } else {
                                    Act::Goto(r.span)
                                });
                            }
                        }
                    });
            });
        self.traces.open = open;
        match act {
            Some(Act::Select(t)) => self.traces.select(t),
            Some(Act::Toggle(s)) => self.traces.toggle(s),
            Some(Act::Goto(s)) => self.goto_trace_span(s),
            Some(Act::Filter) => self.filter_to_trace(),
            Some(Act::Rerun) => {
                let doc = self.traces.data.as_ref().map(|d| d.0);
                if let Some(at) = doc.and_then(|id| self.docs.iter().position(|d| d.id == id)) {
                    self.active = at;
                }
                self.start_traces();
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding_hides_the_spans_under_a_span() {
        let row = |span, depth, children| Row {
            span,
            depth,
            orphan: false,
            children,
        };
        let mut ui = TracesUi {
            tree: vec![
                row(0, 0, 2),
                row(1, 1, 1),
                row(2, 2, 0),
                row(3, 1, 0),
                row(4, 0, 0),
            ],
            ..Default::default()
        };
        ui.refresh_rows();
        assert_eq!(ui.visible.len(), 5);
        ui.toggle(1);
        let spans: Vec<usize> = ui.visible.iter().map(|r| r.span).collect();
        assert_eq!(spans, [0, 1, 3, 4]);
        ui.toggle(0);
        let spans: Vec<usize> = ui.visible.iter().map(|r| r.span).collect();
        assert_eq!(spans, [0, 4]);
        ui.toggle(0);
        ui.toggle(1);
        assert_eq!(ui.visible.len(), 5);
    }
}
