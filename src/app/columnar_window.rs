//! File → Parquet / Arrow file info…: the columns of the active tab's Parquet or Arrow file with
//! their types and statistics, how Parquet stores them, its row groups (an Arrow file's record
//! batches), its metadata and its schema, read from the file's footer in the background. The
//! columns checked open in a new tab, as a table or as JSON Lines.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;

use bigtext::columnar::{self, clip, Info, Kind, Options, Output};
use bigtext::jobs::human_bytes;

use super::filter_panel::fmt_count;
use super::i18n::{tr, trf};
use super::BigTextApp;

/// A message of `bigtext::columnar` in the interface's language.
pub(crate) fn tr_columnar(msg: &str) -> String {
    bigtext::template::localize(msg, &columnar::TEXTS, &tr)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Columns,
    Storage,
    Groups,
    Metadata,
    Schema,
}

#[derive(Default)]
pub struct ColumnarUi {
    pub open: bool,
    /// The file and its kind.
    pub file: Option<(PathBuf, Kind)>,
    /// What its footer says.
    pub info: Option<Arc<Info>>,
    pub error: Option<String>,
    job: Option<Receiver<Result<Info, String>>>,
    /// The top-level columns checked to open.
    pub checked: Vec<bool>,
    pub tab: Tab,
}

impl ColumnarUi {
    pub fn running(&self) -> bool {
        self.job.is_some()
    }
}

/// "3 row groups", "1 record batch", in the interface's language.
fn groups_text(info: &Info) -> String {
    let n = info.groups.len().to_string();
    if info.format == Kind::Parquet.name() {
        trf("{n} row groups", &[("n", &n)])
    } else {
        trf("{n} record batches", &[("n", &n)])
    }
}

impl BigTextApp {
    /// File → Parquet / Arrow file info…
    pub(crate) fn open_columnar_info(&mut self) {
        let Some(d) = self.docs.get(self.active) else {
            return;
        };
        let (Some(kind), Some(path)) = (d.columnar, d.unpacked_from.clone()) else {
            return;
        };
        let c = &mut self.columnar;
        c.open = true;
        if c.file.as_ref().is_some_and(|(p, _)| *p == path) && (c.info.is_some() || c.running()) {
            return;
        }
        c.file = Some((path.clone(), kind));
        c.info = None;
        c.error = None;
        c.checked.clear();
        c.tab = Tab::Columns;
        let (tx, rx) = channel();
        c.job = Some(rx);
        let waker = self.waker.clone();
        bigtext::jobs::spawn("columnar-info", move || {
            let r = columnar::info(&path, kind).map_err(|e| tr_columnar(&e.to_string()));
            let _ = tx.send(r);
            waker();
        });
    }

    fn poll_columnar(&mut self) {
        let c = &mut self.columnar;
        let Some(rx) = &c.job else { return };
        let r = match rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(tr("The file could not be read.").into()),
        };
        c.job = None;
        match r {
            Ok(i) => {
                c.checked = vec![true; i.fields.len()];
                c.info = Some(Arc::new(i));
            }
            Err(e) => c.error = Some(e),
        }
    }

    /// The checked columns of the info window's file in a new tab: a table or JSON Lines.
    pub(crate) fn columnar_open_checked(&mut self, output: Output) {
        let c = &self.columnar;
        let (Some((path, kind)), Some(info)) = (c.file.clone(), c.info.clone()) else {
            return;
        };
        let names: Vec<String> = info
            .fields
            .iter()
            .zip(&c.checked)
            .filter(|(_, on)| **on)
            .map(|(f, _)| f.name.clone())
            .collect();
        if names.is_empty() {
            self.notify(tr("Check a column first.").into(), None);
            return;
        }
        let all = names.len() == info.fields.len();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let title = match (all, output) {
            (true, Output::Csv) => name,
            (true, Output::Jsonl) => format!("{name}.jsonl"),
            (false, Output::Csv) => format!("{name} ({})", clip(&names.join(", "), 60)),
            (false, Output::Jsonl) => {
                format!("{name}.jsonl ({})", clip(&names.join(", "), 60))
            }
        };
        let opts = Options {
            columns: (!all).then_some(names),
            limit: None,
            output,
        };
        self.open_columnar_copy(path, kind, opts, title);
    }

    pub(super) fn columnar_window(&mut self, ctx: &egui::Context) {
        if !self.columnar.open {
            return;
        }
        self.poll_columnar();
        let mut open = true;
        let mut run: Option<Output> = None;
        egui::Window::new(tr("Parquet / Arrow file info"))
            .id(egui::Id::new("columnar-info"))
            .open(&mut open)
            .default_size([780.0, 460.0])
            .resizable(true)
            .show(ctx, |ui| {
                let c = &mut self.columnar;
                let name = c
                    .file
                    .as_ref()
                    .and_then(|(p, _)| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if c.running() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(tr("Reading the file's footer…"));
                    });
                    return;
                }
                if let Some(e) = &c.error {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                    return;
                }
                let Some(info) = c.info.clone() else { return };
                ui.horizontal_wrapped(|ui| {
                    ui.strong(&name);
                    ui.label(trf(
                        "{format}: {rows} rows, {groups}, {size}",
                        &[
                            ("format", &info.format),
                            ("rows", &info.rows.map_or("?".into(), fmt_count)),
                            ("groups", &groups_text(&info)),
                            ("size", &human_bytes(info.size)),
                        ],
                    ));
                });
                if let Some(by) = &info.created_by {
                    ui.weak(by);
                }
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut c.tab, Tab::Columns, tr("Columns"));
                    if !info.columns.is_empty() {
                        ui.selectable_value(&mut c.tab, Tab::Storage, tr("Storage"));
                    }
                    let groups = if info.format == Kind::Parquet.name() {
                        tr("Row groups")
                    } else {
                        tr("Record batches")
                    };
                    ui.selectable_value(&mut c.tab, Tab::Groups, groups);
                    ui.selectable_value(&mut c.tab, Tab::Metadata, tr("Metadata"));
                    ui.selectable_value(&mut c.tab, Tab::Schema, tr("Schema"));
                });
                ui.separator();
                let mono = |ui: &mut egui::Ui, s: &str, n: usize| {
                    let r = ui.monospace(clip(s, n));
                    if s.chars().count() > n {
                        r.on_hover_text(clip(s, 2000));
                    }
                };
                match c.tab {
                    Tab::Columns => {
                        ui.horizontal(|ui| {
                            if ui
                                .button(tr("Open the checked columns as a table"))
                                .clicked()
                            {
                                run = Some(Output::Csv);
                            }
                            if ui
                                .button(tr("Open as JSON Lines"))
                                .on_hover_text(tr("Nested values stay JSON objects and arrays"))
                                .clicked()
                            {
                                run = Some(Output::Jsonl);
                            }
                            if ui.small_button(tr("All")).clicked() {
                                c.checked.fill(true);
                            }
                            if ui.small_button(tr("None")).clicked() {
                                c.checked.fill(false);
                            }
                        });
                        egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                            egui::Grid::new("columnar-fields")
                                .striped(true)
                                .show(ui, |ui| {
                                    ui.label("");
                                    for h in [
                                        tr("Column"),
                                        tr("Type"),
                                        tr("Nulls"),
                                        tr("Min"),
                                        tr("Max"),
                                    ] {
                                        ui.strong(h);
                                    }
                                    ui.end_row();
                                    for (i, f) in info.fields.iter().enumerate() {
                                        if let Some(on) = c.checked.get_mut(i) {
                                            ui.checkbox(on, "");
                                        }
                                        mono(ui, &f.name, 40);
                                        let t = if f.nullable {
                                            f.data_type.clone()
                                        } else {
                                            format!("{} {}", f.data_type, tr("not null"))
                                        };
                                        mono(ui, &t, 48);
                                        ui.label(f.nulls.map(fmt_count).unwrap_or_default());
                                        mono(ui, f.min.as_deref().unwrap_or(""), 32);
                                        mono(ui, f.max.as_deref().unwrap_or(""), 32);
                                        ui.end_row();
                                    }
                                });
                        });
                    }
                    Tab::Storage => {
                        egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                            egui::Grid::new("columnar-storage")
                                .striped(true)
                                .show(ui, |ui| {
                                    for h in [
                                        tr("Column"),
                                        tr("Physical type"),
                                        tr("Compression"),
                                        tr("Compressed"),
                                        tr("Uncompressed"),
                                        tr("Nulls"),
                                    ] {
                                        ui.strong(h);
                                    }
                                    ui.end_row();
                                    for col in &info.columns {
                                        mono(ui, &col.path, 48);
                                        let t = match &col.converted {
                                            Some(k) => format!("{} ({k})", col.physical),
                                            None => col.physical.clone(),
                                        };
                                        ui.monospace(t);
                                        ui.label(&col.compression);
                                        ui.label(human_bytes(col.compressed));
                                        ui.label(human_bytes(col.uncompressed));
                                        ui.label(col.nulls.map(fmt_count).unwrap_or_default());
                                        ui.end_row();
                                    }
                                });
                        });
                    }
                    Tab::Groups => {
                        egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                            egui::Grid::new("columnar-groups")
                                .striped(true)
                                .show(ui, |ui| {
                                    for h in [
                                        "#".to_string(),
                                        tr("Rows").to_string(),
                                        tr("Compressed").to_string(),
                                        tr("Uncompressed").to_string(),
                                    ] {
                                        ui.strong(h);
                                    }
                                    ui.end_row();
                                    for (i, g) in info.groups.iter().enumerate() {
                                        ui.label(i.to_string());
                                        ui.label(fmt_count(g.rows));
                                        ui.label(human_bytes(g.compressed));
                                        ui.label(human_bytes(g.uncompressed));
                                        ui.end_row();
                                    }
                                });
                        });
                    }
                    Tab::Metadata => {
                        if info.metadata.is_empty() {
                            ui.weak(tr("The file has no key-value metadata."));
                        }
                        egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                            egui::Grid::new("columnar-meta")
                                .striped(true)
                                .show(ui, |ui| {
                                    for (k, v) in &info.metadata {
                                        ui.monospace(k);
                                        mono(ui, v, 90);
                                        if ui.small_button(tr("Copy")).clicked() {
                                            ui.ctx().copy_text(v.clone());
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                    }
                    Tab::Schema => {
                        egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                            let mut s = info.schema.as_str();
                            ui.add(
                                egui::TextEdit::multiline(&mut s)
                                    .font(egui::TextStyle::Monospace)
                                    .desired_width(f32::INFINITY),
                            );
                        });
                    }
                }
                ui.separator();
                if ui.button(tr("Copy as text")).clicked() {
                    ui.ctx().copy_text(info.text(&name));
                }
            });
        if !open {
            self.columnar.open = false;
        }
        if let Some(output) = run {
            self.columnar_open_checked(output);
        }
    }
}
