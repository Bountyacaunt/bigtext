//! View → Toolbar: the most used commands as a row of icon buttons under the menu. A button
//! runs the same command as its menu item; toggles show pressed while on, and buttons that do
//! not fit the window go into a » menu at the end.

use egui::{vec2, Color32, FontId, Sense, Stroke, StrokeKind, Ui, Vec2};
use egui_phosphor::regular as icon;

use bigtext::csv::{Dialect, DELIMITERS};
use bigtext::textops::Op;

use super::commands::{key_text, Cmd};
use super::document::Document;
use super::i18n::{tr, trf};
use super::BigTextApp;
use crate::view::table_view::{self, TableAction};

/// A button, or the line between two groups of them.
#[derive(Clone, Copy)]
pub(super) enum Item {
    Button(Cmd, &'static str),
    Gap,
}

use Item::{Button, Gap};

const MAIN: &[Item] = &[
    Button(Cmd::New, icon::FILE_PLUS),
    Button(Cmd::Open, icon::FOLDER_OPEN),
    Button(Cmd::Save, icon::FLOPPY_DISK),
    Gap,
    Button(Cmd::Cut, icon::SCISSORS),
    Button(Cmd::Copy, icon::COPY),
    Button(Cmd::Paste, icon::CLIPBOARD_TEXT),
    Gap,
    Button(Cmd::Undo, icon::ARROW_COUNTER_CLOCKWISE),
    Button(Cmd::Redo, icon::ARROW_CLOCKWISE),
    Gap,
    Button(Cmd::Find, icon::MAGNIFYING_GLASS),
    Button(Cmd::FindPrev, icon::CARET_UP),
    Button(Cmd::FindNext, icon::CARET_DOWN),
    Button(Cmd::Replace, icon::SWAP),
    Button(Cmd::GotoLine, icon::HASH),
    Gap,
    Button(Cmd::FindInFiles, icon::FILE_MAGNIFYING_GLASS),
    Button(Cmd::Filter, icon::FUNNEL),
    Gap,
    Button(Cmd::WordWrap, icon::ARROW_U_DOWN_LEFT),
    Gap,
    Button(Cmd::Font, icon::TEXT_AA),
    Gap,
    Button(Cmd::LineNumbers, icon::LIST_NUMBERS),
    Button(Cmd::ColumnRuler, icon::RULER),
    Button(Cmd::ShowWhitespace, icon::DOTS_THREE),
    Button(Cmd::ShowBreaks, icon::KEY_RETURN),
    Gap,
    Button(Cmd::TableView, icon::TABLE),
    Button(Cmd::HexView, icon::BINARY),
    Button(Cmd::SplitView, icon::SQUARE_SPLIT_VERTICAL),
    Gap,
    Button(Cmd::ReadOnly, icon::LOCK_SIMPLE),
    Button(Cmd::Follow, icon::ARROW_LINE_DOWN),
    Gap,
    Button(Cmd::Palette, icon::COMMAND),
];

const BUTTON: Vec2 = vec2(24.0, 22.0);
const GAP_W: f32 = 9.0;
const ICON_SIZE: f32 = 16.0;

impl BigTextApp {
    pub(super) fn toolbar(&mut self, ui: &mut Ui) {
        let run = ui.horizontal(|ui| self.button_row(ui, MAIN)).inner;
        if let Some(c) = run {
            let ctx = ui.ctx().clone();
            self.run(&ctx, c);
        }
    }

    /// The buttons that fit, then a » menu with the rest; returns the command clicked.
    pub(super) fn button_row(&self, ui: &mut Ui, items: &[Item]) -> Option<Cmd> {
        ui.spacing_mut().item_spacing.x = 0.0;
        let width = |i: &Item| match i {
            Button(..) => BUTTON.x,
            Gap => GAP_W,
        };
        let room = ui.available_width();
        let fit = if items.iter().map(width).sum::<f32>() <= room {
            items.len()
        } else {
            let mut used = 0.0;
            items
                .iter()
                .take_while(|i| {
                    used += width(i);
                    used <= room - BUTTON.x
                })
                .count()
        };
        let mut run = None;
        for item in &items[..fit] {
            match *item {
                Gap => gap(ui),
                Button(cmd, glyph) => {
                    if self.cmd_tool(ui, cmd, glyph) {
                        run = Some(cmd);
                    }
                }
            }
        }
        if fit < items.len() {
            ui.menu_button("»", |ui| {
                for item in &items[fit..] {
                    if let Button(cmd, glyph) = *item {
                        let on = self.is_on(cmd);
                        let b =
                            egui::Button::new(format!("{glyph}  {}", tr(cmd.label()))).selected(on);
                        if ui.add_enabled(self.button_enabled(cmd), b).clicked() {
                            run = Some(cmd);
                            ui.close();
                        }
                    }
                }
            });
        }
        run
    }

    /// Save waits for an edit, as in other editors' toolbars; the rest follow the menu.
    fn button_enabled(&self, cmd: Cmd) -> bool {
        match cmd {
            Cmd::Save => self.docs.get(self.active).is_some_and(|d| d.is_modified()),
            _ => self.enabled(cmd),
        }
    }

    /// A command's name with its key, as in the menu.
    fn tip(&self, cmd: Cmd) -> String {
        match self.keymap.get(cmd) {
            Some(k) => format!("{} ({})", tr(cmd.label()), key_text(k)),
            None => tr(cmd.label()).to_string(),
        }
    }

    pub(super) fn csv_bar_visible(&self) -> bool {
        self.docs
            .get(self.active)
            .is_some_and(|d| !d.hex && (d.table || self.settings.csv_bar))
    }

    /// View → CSV toolbar: how the document splits into columns, and the table's tools.
    pub(super) fn csv_bar(&mut self, ui: &mut Ui) {
        let mut run = None;
        let mut action = None;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.visuals_mut().button_frame = false;
            let Some(d) = self.docs.get_mut(self.active) else {
                return;
            };
            // Hex view goes before the table (Cmd::HexView leaves `table` as it was).
            let table = d.table && !d.hex;
            let delim = d.table_state.dialect.map(|x| x.delim);
            let editable = d.editable();
            if tool(
                ui,
                tr("Text"),
                tr("Show the file as text (Ctrl+T)"),
                true,
                !table,
            ) && table
            {
                d.table = false;
            }
            gap(ui);
            for b in DELIMITERS {
                let name = tr(Dialect::new(b).name());
                // The pipe alone would read as a line between groups.
                let shown = if b == b'|' {
                    format!("{name} (|)")
                } else {
                    name.to_string()
                };
                if tool(ui, &shown, name, true, table && delim == Some(b)) {
                    split_at(d, b);
                }
            }
            custom_delim(ui, d, &mut self.settings.custom_delim, table, delim);
            gap(ui);

            let st = &d.table_state;
            let cols: Vec<usize> = st.selected.iter().copied().collect();
            let names = st.selected_names.clone();
            let first = cols.first().copied().zip(names.first().cloned());
            let ncols = st.ncols;
            let hidden = st.hidden.len();
            let menu = format!("{} {} ▾", icon::COLUMNS, tr("Columns"));
            ui.add_enabled_ui(table, |ui| {
                ui.menu_button(menu, |ui| {
                    let mut acts = Vec::new();
                    match &first {
                        Some((col, name)) => table_view::column_menu(
                            ui,
                            &mut acts,
                            *col,
                            name,
                            ncols,
                            cols.clone(),
                            names.clone(),
                            editable,
                        ),
                        None => {
                            ui.weak(tr("Click a column header to select it"));
                        }
                    }
                    action = action.take().or(acts.pop());
                    ui.separator();
                    let shown = trf("{n} hidden · Show all", &[("n", &hidden.to_string())]);
                    if ui
                        .add_enabled(hidden > 0, egui::Button::new(shown))
                        .clicked()
                    {
                        d.table_state.hidden.clear();
                        ui.close();
                    }
                    if ui
                        .add_enabled(!cols.is_empty(), egui::Button::new(tr("Clear selection")))
                        .clicked()
                    {
                        d.table_state.selected.clear();
                        ui.close();
                    }
                })
                .response
                .on_hover_text(tr("What to do with the selected columns"));
            });
            if self.cmd_tool(ui, Cmd::CheckRows, icon::CHECK_SQUARE) {
                run = Some(Cmd::CheckRows);
            }
            gap(ui);
            let sort = table && editable && first.is_some();
            let col = first.as_ref().map_or(0, |f| f.0);
            for (desc, glyph, tip) in [
                (false, icon::SORT_ASCENDING, "Sort ascending (A → Z, 1 → 9)"),
                (
                    true,
                    icon::SORT_DESCENDING,
                    "Sort descending (Z → A, 9 → 1)",
                ),
            ] {
                if tool(ui, glyph, &with_column(tip), sort, false) {
                    action = Some(TableAction::Sort { col, desc });
                }
            }
            gap(ui);
            for (op, glyph) in [
                (Op::Unique, icon::COPY_SIMPLE),
                (Op::CountDuplicates, icon::LIST_NUMBERS),
            ] {
                if self.cmd_tool(ui, Cmd::Text(op), glyph) {
                    run = Some(Cmd::Text(op));
                }
            }
            gap(ui);
            if self.cmd_tool(ui, Cmd::JoinTables, icon::INTERSECT) {
                run = Some(Cmd::JoinTables);
            }
            let extract = table && !cols.is_empty();
            if tool(
                ui,
                icon::EXPORT,
                &with_column("Export selected columns"),
                extract,
                false,
            ) {
                action = Some(TableAction::Export { cols: cols.clone() });
            }
            ui.add_enabled_ui(table, |ui| {
                ui.menu_button(format!("{} ▾", icon::FILE_ARROW_DOWN), |ui| {
                    for format in bigtext::table_export::Format::ALL {
                        if ui.button(format!("{}…", tr(format.name()))).clicked() {
                            action = Some(TableAction::ExportAs { cols: None, format });
                            ui.close();
                        }
                    }
                })
                .response
                .on_hover_text(tr("Export the table as"));
            });
            gap(ui);
            for (cmd, glyph) in [
                (Cmd::LineNumbers, icon::LIST_NUMBERS),
                (Cmd::ColumnRuler, icon::RULER),
            ] {
                if self.cmd_tool(ui, cmd, glyph) {
                    run = Some(cmd);
                }
            }
            gap(ui);
            let Some(d) = self.docs.get_mut(self.active) else {
                return;
            };
            ui.add_enabled_ui(table, |ui| {
                ui.menu_button(format!("{} ▾", tr("Header")), |ui| {
                    table_view::header_menu(ui, d)
                });
            });
        });
        if let Some(a) = action {
            self.on_table_action(a);
        }
        if let Some(c) = run {
            let ctx = ui.ctx().clone();
            self.run(&ctx, c);
        }
    }

    fn cmd_tool(&self, ui: &mut Ui, cmd: Cmd, glyph: &str) -> bool {
        tool(
            ui,
            glyph,
            &self.tip(cmd),
            self.button_enabled(cmd),
            self.is_on(cmd),
        )
    }
}

/// Splits the document into columns at `b`, showing it as a table.
fn split_at(d: &mut Document, b: u8) {
    d.table = true;
    table_view::use_delim(d, b);
}

/// The Custom delimiter: a click splits at the chosen character, ▾ chooses it (at once when
/// none is chosen yet).
fn custom_delim(
    ui: &mut Ui,
    d: &mut Document,
    custom: &mut Option<u8>,
    table: bool,
    delim: Option<u8>,
) {
    let id = ui.id().with("custom-delim");
    let mut chosen = None;
    let field = |ui: &mut Ui, chosen: &mut Option<u8>| {
        ui.label(tr("Delimiter character"));
        let mut s: String = ui.data_mut(|m| m.get_temp(id)).unwrap_or_default();
        let r = ui.add(egui::TextEdit::singleline(&mut s).desired_width(40.0));
        r.request_focus();
        // The last character typed replaces the one before, so the field needs no clearing.
        if let Some(last) = s.chars().last() {
            s = last.to_string();
        }
        if let Some(c) = s.chars().next().filter(|&c| valid_delim(c as u32)) {
            if r.changed() || ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                *chosen = Some(c as u8);
                ui.close();
            }
        }
        ui.data_mut(|m| m.insert_temp(id, s));
    };
    match *custom {
        Some(c) => {
            let label = format!("{} {}", tr("Custom"), char::from(c));
            let on = table && delim == Some(c) && !DELIMITERS.contains(&c);
            if tool(ui, &label, tr("Split at your own character"), true, on) {
                split_at(d, c);
            }
            ui.menu_button("▾", |ui| field(ui, &mut chosen))
                .response
                .on_hover_text(tr("Choose the character"));
        }
        None => {
            ui.menu_button(format!("{} ▾", tr("Custom")), |ui| field(ui, &mut chosen))
                .response
                .on_hover_text(tr("Split at your own character"));
        }
    }
    if let Some(c) = chosen {
        *custom = Some(c);
        split_at(d, c);
    }
}

/// A delimiter one can type and that is not a quote.
/// A Custom delimiter: a character one can type that is not a quote.
pub(super) fn valid_delim(c: u32) -> bool {
    u8::try_from(c).is_ok_and(|b| b.is_ascii_graphic() && b != b'"' && b != b'\'')
}

fn with_column(tip: &'static str) -> String {
    format!("{} — {}", tr(tip), tr("of the selected column"))
}

/// A flat toolbar button: an icon or a short text, pressed while `on`. Not focusable: a click
/// leaves the keyboard focus in the text, where Copy and Paste act.
fn tool(ui: &mut Ui, content: &str, tip: &str, enabled: bool, on: bool) -> bool {
    let font = if content.chars().count() == 1 {
        FontId::proportional(ICON_SIZE)
    } else {
        FontId::proportional(ui.style().text_styles[&egui::TextStyle::Button].size)
    };
    let v = ui.visuals().clone();
    let color = if enabled {
        v.text_color()
    } else {
        v.weak_text_color().gamma_multiply(0.6)
    };
    let galley = ui
        .ctx()
        .fonts_mut(|f| f.layout_no_wrap(content.to_string(), font, color));
    let size = vec2((galley.size().x + 10.0).max(BUTTON.x), BUTTON.y);
    let sense = if enabled {
        Sense::CLICK
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let accent = v.selection.bg_fill;
    let hovered = enabled && resp.hovered();
    let (fill, stroke) = match (on, hovered) {
        (true, true) => (accent.gamma_multiply(0.6), accent),
        (true, false) => (accent.gamma_multiply(0.4), accent.gamma_multiply(0.8)),
        (false, true) => (accent.gamma_multiply(0.2), accent.gamma_multiply(0.5)),
        (false, false) => (Color32::TRANSPARENT, Color32::TRANSPARENT),
    };
    let p = ui.painter();
    p.rect(
        rect.shrink(1.0),
        2.0,
        fill,
        Stroke::new(1.0, stroke),
        StrokeKind::Inside,
    );
    p.galley(rect.center() - galley.size() / 2.0, galley, color);
    let resp = resp.on_hover_text(tip);
    enabled && resp.clicked()
}

fn gap(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(GAP_W, BUTTON.y), Sense::hover());
    let color = ui.visuals().weak_text_color().gamma_multiply(0.5);
    ui.painter().vline(
        ui.painter().round_to_pixel_center(rect.center().x),
        rect.shrink2(vec2(0.0, 3.0)).y_range(),
        Stroke::new(1.0, color),
    );
}
