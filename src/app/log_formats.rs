//! File → Convert data → Log formats: log formats of the user's own. Each is a regular expression with a named
//! group per column; a log whose first lines mostly match one is read as that format, after the
//! known ones, by Open log as table, field queries and the command line.

use std::sync::Arc;

use bigtext::logformat::{self, Custom, CustomError, Format, Split, Splitter};

use super::filter_panel::fmt_count;
use super::i18n::{tr, trf};
use super::BigTextApp;

/// Lines of the active document shown split into the columns of the pattern being typed.
const PREVIEW_ROWS: usize = 5;

/// A pattern shown in the list is cut after this many characters.
const SHOWN_CHARS: usize = 72;

/// What `\S+ \S+` and friends look like as a start, for the empty pattern field.
const HINT: &str = r"(?P<time>\S+ \S+) (?P<level>\w+) (?P<msg>.*)";

#[derive(Default)]
pub struct LogFormatsUi {
    pub open: bool,
    /// The format being typed: its name and pattern.
    pub name: String,
    pub pattern: String,
    /// The active document's first lines, to try the pattern on, with the document's id and
    /// length when they were read.
    sample: Option<(u64, u64)>,
    lines: Vec<Vec<u8>>,
    /// The pattern tried on the lines.
    trial: Option<Trial>,
}

impl LogFormatsUi {
    /// The pattern last tried on the active document: lines that matched, of the lines that
    /// are not blank (for the self-test).
    pub fn tried(&self) -> Option<(usize, usize)> {
        let t = self.trial.as_ref()?;
        (t.pattern == self.pattern && t.custom.is_ok()).then_some((t.matched, t.lines))
    }
}

/// What the pattern being typed makes of the sample lines.
struct Trial {
    pattern: String,
    sample: Option<(u64, u64)>,
    custom: Result<Arc<Custom>, CustomError>,
    /// Lines that are not blank, and how many of them match.
    lines: usize,
    matched: usize,
    /// The known format the lines are in: they are read as that before the user's formats.
    known: Option<&'static str>,
    /// The first matching lines, split into the columns.
    rows: Vec<Vec<String>>,
}

impl Trial {
    fn new(pattern: &str, sample: Option<(u64, u64)>, lines: &[Vec<u8>]) -> Trial {
        let custom = Custom::new("", pattern).map(Arc::new);
        let data: Vec<&Vec<u8>> = lines
            .iter()
            .filter(|l| !l.trim_ascii().is_empty())
            .collect();
        let (mut matched, mut rows) = (0, Vec::new());
        if let Ok(c) = &custom {
            let f = Format::custom(c.clone());
            let mut s = Splitter::new(&f);
            for l in &data {
                if s.split(l) != Split::Row {
                    continue;
                }
                matched += 1;
                if rows.len() < PREVIEW_ROWS {
                    rows.push(
                        s.values(l)
                            .iter()
                            .map(|v| String::from_utf8_lossy(v).into_owned())
                            .collect(),
                    );
                }
            }
        }
        Trial {
            pattern: pattern.to_string(),
            sample,
            custom,
            lines: data.len(),
            matched,
            known: Format::guess_with(lines, &[]).map(|f| f.kind.name()),
            rows,
        }
    }
}

/// What is wrong with a pattern, in the user's language (a syntax error as the regex crate
/// words it).
fn error_text(e: &CustomError) -> String {
    match e {
        CustomError::Empty => tr("The regular expression is empty.").into(),
        CustomError::Syntax(t) => t.clone(),
        CustomError::Twice(n) => trf("The group name “{name}” is used twice.", &[("name", n)]),
        CustomError::NoGroups => {
            format!("{} {HINT}", tr("No named groups: name each column, as in"))
        }
    }
}

/// `s` cut to `n` characters, with an ellipsis when it was longer.
fn cut(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

impl BigTextApp {
    /// Makes the user's log formats (those that compile) known to everything that reads logs.
    pub(crate) fn apply_log_formats(&self) {
        let list = self
            .settings
            .log_formats
            .iter()
            .filter_map(|(n, p)| Custom::new(n, p).ok().map(Arc::new))
            .collect();
        logformat::set_custom_formats(list);
    }

    /// Adds the format being typed, or replaces the one of that name.
    pub(crate) fn save_log_format(&mut self) {
        let name = self.log_formats.name.trim().to_string();
        let pattern = self.log_formats.pattern.clone();
        if name.is_empty() || Custom::new(&name, &pattern).is_err() {
            return;
        }
        match self.settings.log_formats.iter_mut().find(|x| x.0 == name) {
            Some(x) => x.1 = pattern,
            None => self.settings.log_formats.push((name, pattern)),
        }
        self.apply_log_formats();
        self.persist_state();
    }

    pub(super) fn log_formats_window(&mut self, ctx: &egui::Context) {
        if !self.log_formats.open {
            return;
        }
        // The lines to try the pattern on: the active document's first, read again after it
        // changes.
        let doc = self
            .docs
            .get(self.active)
            .filter(|d| d.is_ready() && d.buf.codec.unit() == 1);
        let key = doc.map(|d| (d.id, d.buf.len()));
        let ui_state = &mut self.log_formats;
        if ui_state.sample != key || (key.is_none() && !ui_state.lines.is_empty()) {
            ui_state.sample = key;
            ui_state.lines = doc
                .and_then(|d| logformat::sample(&d.buf).ok())
                .unwrap_or_default();
        }
        if ui_state
            .trial
            .as_ref()
            .is_none_or(|t| t.pattern != ui_state.pattern || t.sample != ui_state.sample)
        {
            ui_state.trial = Some(Trial::new(
                &ui_state.pattern,
                ui_state.sample,
                &ui_state.lines,
            ));
        }
        let title = doc.map(|d| d.title.clone());
        let saved = &self.settings.log_formats;
        let is_saved = saved.iter().any(|(_, p)| *p == ui_state.pattern);
        let (mut open, mut edit, mut remove, mut save, mut table) =
            (true, None, None, false, false);
        egui::Window::new(tr("Log formats"))
            .open(&mut open)
            .default_size([680.0, 460.0])
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.weak(tr("A log format of your own: a regular expression with a named group per column. A log whose first lines mostly match it opens with File → Convert data → Open log as table, and field queries and bigtext-cli use its columns."));
                ui.add_space(4.0);
                if saved.is_empty() {
                    ui.weak(tr("No log formats yet."));
                } else {
                    egui::Grid::new("log_formats_list")
                        .striped(true)
                        .num_columns(3)
                        .show(ui, |ui| {
                            for (i, (n, p)) in saved.iter().enumerate() {
                                ui.strong(n);
                                ui.label(egui::RichText::new(cut(p, SHOWN_CHARS)).monospace())
                                    .on_hover_text(p);
                                ui.horizontal(|ui| {
                                    if ui.small_button(tr("Change")).clicked() {
                                        edit = Some(i);
                                    }
                                    if ui
                                        .small_button("×")
                                        .on_hover_text(tr("Delete this format"))
                                        .clicked()
                                    {
                                        remove = Some(i);
                                    }
                                });
                                ui.end_row();
                            }
                        });
                }
                ui.separator();
                egui::Grid::new("log_format_edit")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label(tr("Name"));
                        ui.add(
                            egui::TextEdit::singleline(&mut ui_state.name)
                                .hint_text(tr("My app"))
                                .desired_width(240.0),
                        );
                        ui.end_row();
                        ui.label(tr("Pattern"));
                        ui.add(
                            egui::TextEdit::singleline(&mut ui_state.pattern)
                                .hint_text(HINT)
                                .font(egui::TextStyle::Monospace)
                                .desired_width(f32::INFINITY),
                        );
                        ui.end_row();
                    });
                let Some(t) = &ui_state.trial else { return };
                match &t.custom {
                    Err(_) if ui_state.pattern.is_empty() => {}
                    Err(e) => {
                        ui.colored_label(ui.visuals().error_fg_color, error_text(e));
                    }
                    Ok(c) => {
                        ui.label(trf("Columns: {list}", &[("list", &c.columns().join(", "))]));
                    }
                }
                ui.horizontal(|ui| {
                    let ok = t.custom.is_ok() && !ui_state.name.trim().is_empty();
                    let replaces = saved.iter().any(|x| x.0 == ui_state.name.trim());
                    let label = if replaces { tr("Save changes") } else { tr("Save") };
                    if ui.add_enabled(ok, egui::Button::new(label)).clicked() {
                        save = true;
                    }
                    if ui.button(tr("New")).clicked() {
                        ui_state.name.clear();
                        ui_state.pattern.clear();
                    }
                });
                ui.separator();
                let Some(title) = &title else {
                    ui.weak(tr("Open a log to try the pattern on its first lines."));
                    return;
                };
                if t.custom.is_err() {
                    return;
                }
                let enough = t.matched > 0 && t.matched * 2 >= t.lines;
                let text = trf(
                    "{name}: {n} of the first {total} lines match.",
                    &[
                        ("name", title),
                        ("n", &fmt_count(t.matched as u64)),
                        ("total", &fmt_count(t.lines as u64)),
                    ],
                );
                if enough {
                    ui.colored_label(super::theme::ok_text(ui), text);
                } else {
                    ui.colored_label(super::theme::warn_text(ui), text);
                    ui.weak(tr("A log is read as your format when at least half of its first lines match."));
                }
                if let Some(k) = t.known {
                    ui.colored_label(
                        super::theme::warn_text(ui),
                        trf(
                            "This log is recognised as {format}: the known formats come before yours.",
                            &[("format", tr(k))],
                        ),
                    );
                }
                if let Ok(c) = &t.custom {
                    if !t.rows.is_empty() {
                        egui::ScrollArea::both()
                            .max_height(180.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                egui::Grid::new("log_format_preview")
                                    .striped(true)
                                    .num_columns(c.columns().len())
                                    .show(ui, |ui| {
                                        for name in c.columns() {
                                            ui.strong(name);
                                        }
                                        ui.end_row();
                                        for row in &t.rows {
                                            for v in row {
                                                ui.label(
                                                    egui::RichText::new(cut(v, 60)).monospace(),
                                                );
                                            }
                                            ui.end_row();
                                        }
                                    });
                            });
                    }
                }
                if ui
                    .add_enabled(
                        is_saved && enough && t.known.is_none(),
                        egui::Button::new(tr("Open log as table")),
                    )
                    .on_disabled_hover_text(tr("Save the format first; at least half of the lines must match."))
                    .clicked()
                {
                    table = true;
                }
            });
        if let Some(i) = edit {
            if let Some((n, p)) = self.settings.log_formats.get(i) {
                self.log_formats.name = n.clone();
                self.log_formats.pattern = p.clone();
            }
        }
        if let Some(i) = remove {
            self.settings.log_formats.remove(i);
            self.apply_log_formats();
            self.persist_state();
        }
        if save {
            self.save_log_format();
        }
        if table {
            self.open_log_table();
        }
        self.log_formats.open = open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trial_counts_the_matching_lines_and_splits_the_first() {
        let lines: Vec<Vec<u8>> = [
            "2024-05-01 10:00:00 INFO started",
            "",
            "2024-05-01 10:00:01 WARN slow disk",
            "--- restart ---",
        ]
        .iter()
        .map(|l| l.as_bytes().to_vec())
        .collect();
        let t = Trial::new(HINT, None, &lines);
        assert_eq!((t.lines, t.matched, t.known), (3, 2, None));
        assert_eq!(t.rows[1], ["2024-05-01 10:00:01", "WARN", "slow disk"]);
        let bad = Trial::new("(?P<x>", None, &lines);
        assert!(bad.custom.is_err() && bad.matched == 0);
        assert_eq!(cut("abcdef", 3), "abc…");
        assert_eq!(cut("abc", 3), "abc");
    }
}
