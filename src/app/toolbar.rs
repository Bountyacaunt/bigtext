//! View → Toolbar: the most used commands as a row of icon buttons under the menu. A button
//! runs the same command as its menu item; toggles show pressed while on, and buttons that do
//! not fit the window go into a » menu at the end.

use egui::{vec2, Align2, Color32, FontId, Sense, Stroke, StrokeKind, Ui, Vec2};
use egui_phosphor::regular as icon;

use super::commands::{key_text, Cmd};
use super::i18n::tr;
use super::BigTextApp;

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
                    if self.icon_button(ui, cmd, glyph) {
                        run = Some(cmd);
                    }
                }
            }
        }
        if fit < items.len() {
            ui.menu_button("»", |ui| {
                for item in &items[fit..] {
                    if let Button(cmd, glyph) = *item {
                        let on = BigTextApp::is_toggle(cmd) && self.is_on(cmd);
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

    fn icon_button(&self, ui: &mut Ui, cmd: Cmd, glyph: &str) -> bool {
        let enabled = self.button_enabled(cmd);
        let on = BigTextApp::is_toggle(cmd) && self.is_on(cmd);
        // Not focusable: a click leaves the keyboard focus in the text, where Copy and Paste
        // act.
        let sense = if enabled {
            Sense::CLICK
        } else {
            Sense::hover()
        };
        let (rect, resp) = ui.allocate_exact_size(BUTTON, sense);
        let v = ui.visuals();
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
        let color = if enabled {
            v.text_color()
        } else {
            v.weak_text_color().gamma_multiply(0.6)
        };
        p.text(
            rect.center(),
            Align2::CENTER_CENTER,
            glyph,
            FontId::proportional(ICON_SIZE),
            color,
        );
        let tip = match self.keymap.get(cmd) {
            Some(k) => format!("{} ({})", tr(cmd.label()), key_text(k)),
            None => tr(cmd.label()).to_string(),
        };
        let resp = resp.on_hover_text(tip);
        enabled && resp.clicked()
    }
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
