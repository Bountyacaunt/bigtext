//! Read-only hex view: 16 bytes per row, trivially virtualized by row index.
//!
//! The selection is the bytes from `view.anchor` to `view.caret`, both included; Ctrl+C copies
//! them as hex pairs.

use std::fmt::Write as _;

use egui::{pos2, Align2, CursorIcon, Event, EventFilter, FontId, Key, Pos2, Rect, Sense, Ui};

use crate::app::document::Document;
use crate::app::i18n::tr;

const PER_ROW: u64 = 16;
const SCROLLBAR: f32 = 14.0;
/// Most bytes copied at once (three characters each as hex).
pub const COPY_MAX: u64 = 1024 * 1024;

/// The selected bytes, `lo..=hi`.
pub fn selected(doc: &Document) -> (u64, u64) {
    let (a, c) = (doc.view.anchor, doc.view.caret);
    (a.min(c), a.max(c))
}

/// `bytes` as hex pairs, 16 to a line, as `xxd -p` and hex editors paste them.
pub fn hex_lines(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            s.push(if i % PER_ROW as usize == 0 { '\n' } else { ' ' });
        }
        let _ = write!(s, "{b:02X}");
    }
    s
}

/// The selection as hex, or why it cannot be copied.
pub fn selection_hex(doc: &Document) -> Result<String, String> {
    let len = doc.buf.len();
    if len == 0 {
        return Ok(String::new());
    }
    let (lo, hi) = selected(doc);
    let hi = hi.min(len - 1);
    if hi - lo + 1 > COPY_MAX {
        return Err(tr("Select 1 MB or less to copy from the hex view.").into());
    }
    let bytes = doc
        .buf
        .read(lo..hi + 1)
        .ok_or_else(|| tr("The bytes are still loading; try again in a moment.").to_string())?;
    Ok(hex_lines(&bytes))
}

/// Shows the view; returns a notice for the status bar (a copy that was too big).
pub fn show(ui: &mut Ui, doc: &mut Document, font_size: f32, take_focus: bool) -> Option<String> {
    let font = FontId::monospace(font_size / ui.ctx().zoom_factor());
    let (cw, rh) = ui
        .ctx()
        .fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
    let full = ui.available_rect_before_wrap();
    let id = ui.id().with(("hexview", doc.id));
    let resp = ui.interact(full, id, Sense::click_and_drag());
    if take_focus && (resp.clicked() || ui.memory(|m| m.focused().is_none())) {
        resp.request_focus();
    }
    ui.memory_mut(|m| {
        m.set_focus_lock_filter(
            id,
            EventFilter {
                tab: true,
                horizontal_arrows: true,
                vertical_arrows: true,
                escape: false,
            },
        )
    });
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::Text);
    }
    let len = doc.buf.len();
    let total_rows = len.div_ceil(PER_ROW).max(1);
    let text = Rect::from_min_max(full.min, pos2(full.right() - SCROLLBAR, full.bottom()));
    let bar = Rect::from_min_max(pos2(text.right(), full.top()), full.max);
    let n = ((text.height() / rh).floor() as u64).max(1);
    let off_digits = if len > 0xFF_FFFF_FFFF { 16 } else { 10 };
    let hex_x = text.left() + 6.0 + (off_digits as f32 + 2.0) * cw;
    let ascii_x = hex_x + (PER_ROW as f32 * 3.0 + 2.0) * cw;
    let last = len.saturating_sub(1);
    // The byte under a point of the view.
    let byte_at = |p: Pos2, top: u64| -> u64 {
        let row = top as i64 + ((p.y - text.top()) / rh).floor() as i64;
        let col = if p.x >= ascii_x {
            ((p.x - ascii_x) / cw) as u64
        } else {
            ((p.x - hex_x) / (3.0 * cw)).max(0.0) as u64
        };
        (row.max(0) as u64 * PER_ROW + col.min(PER_ROW - 1)).min(last)
    };

    // Input.
    let mut caret = doc.view.caret.min(last);
    let mut anchor = doc.view.anchor.min(last);
    let mut moved = false;
    let mut copy = false;
    let mut notice = None;
    if resp.hovered() {
        let d = ui.input(|i| i.smooth_scroll_delta()).y;
        if d != 0.0 {
            let rows = (-d / rh).round() as i64;
            doc.view.hex_top = (doc.view.hex_top as i64 + rows)
                .clamp(0, total_rows.saturating_sub(1) as i64)
                as u64;
        }
    }
    if resp.has_focus() {
        for ev in ui.input(|i| i.events.clone()) {
            match ev {
                Event::Copy => copy = true,
                Event::Key {
                    key: Key::A,
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.command => {
                    anchor = 0;
                    caret = last;
                    moved = true;
                }
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    let col = (caret % PER_ROW) as i64;
                    let delta: i64 = match key {
                        Key::ArrowLeft => -1,
                        Key::ArrowRight => 1,
                        Key::ArrowUp => -(PER_ROW as i64),
                        Key::ArrowDown => PER_ROW as i64,
                        Key::PageUp => -((n * PER_ROW) as i64),
                        Key::PageDown => (n * PER_ROW) as i64,
                        Key::Home if modifiers.command => i64::MIN / 2,
                        Key::End if modifiers.command => i64::MAX / 2,
                        Key::Home => -col,
                        Key::End => PER_ROW as i64 - 1 - col,
                        _ => 0,
                    };
                    if delta != 0 {
                        caret = (caret as i64).saturating_add(delta).clamp(0, last as i64) as u64;
                        if !modifiers.shift {
                            anchor = caret;
                        }
                        moved = true;
                    }
                }
                _ => {}
            }
        }
    }
    if len > 0 {
        let shift = ui.input(|i| i.modifiers.shift);
        if resp.drag_started() && !shift {
            if let Some(o) = ui.input(|i| i.pointer.press_origin()) {
                anchor = byte_at(o, doc.view.hex_top);
            }
        }
        if resp.clicked() || resp.dragged() {
            if let Some(p) = resp.interact_pointer_pos() {
                // Dragging past the top or bottom edge scrolls.
                if resp.dragged() && (p.y < text.top() || p.y > text.bottom()) {
                    let step = if p.y < text.top() { -1 } else { 1 };
                    doc.view.hex_top = (doc.view.hex_top as i64 + step)
                        .clamp(0, total_rows.saturating_sub(1) as i64)
                        as u64;
                    ui.ctx().request_repaint();
                }
                let y = p.y.clamp(text.top(), text.bottom() - 1.0);
                caret = byte_at(pos2(p.x, y), doc.view.hex_top);
                if resp.clicked() && !shift {
                    anchor = caret;
                }
            }
        }
    }
    let mut copy_offset = false;
    super::context_menu::show(&resp, false, |ui| {
        if ui.button(tr("Copy as hex")).clicked() {
            copy = true;
            ui.close();
        }
        if ui.button(tr("Copy the offset")).clicked() {
            copy_offset = true;
            ui.close();
        }
        if ui.button(tr("Select all")).clicked() {
            anchor = 0;
            caret = last;
            ui.close();
        }
    });
    if moved || doc.view.scroll_to_caret || doc.view.center_caret {
        let crow = caret / PER_ROW;
        if doc.view.center_caret {
            doc.view.hex_top = crow.saturating_sub(n / 2);
        } else if crow < doc.view.hex_top {
            doc.view.hex_top = crow;
        } else if crow >= doc.view.hex_top + n {
            doc.view.hex_top = crow + 1 - n;
        }
        doc.view.scroll_to_caret = false;
        doc.view.center_caret = false;
    }
    doc.view.caret = caret;
    doc.view.anchor = anchor;
    if copy && len > 0 {
        match selection_hex(doc) {
            Ok(s) => ui.ctx().copy_text(s),
            Err(e) => notice = Some(e),
        }
    }
    if copy_offset {
        ui.ctx().copy_text(format!("0x{caret:X}"));
    }

    // Paint.
    let painter = ui.painter_at(full);
    let v = ui.visuals().clone();
    painter.rect_filled(full, 0.0, v.extreme_bg_color);
    let start = doc.view.hex_top * PER_ROW;
    let end = (start + n * PER_ROW).min(len);
    let Some(bytes) = doc.buf.read(start..end) else {
        painter.text(
            text.center(),
            Align2::CENTER_CENTER,
            tr("Loading…"),
            FontId::proportional(16.0),
            v.weak_text_color(),
        );
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(30));
        return notice;
    };
    let (lo, hi) = (anchor.min(caret), anchor.max(caret));
    let ranged = lo != hi;
    let sel_bg = v.selection.bg_fill;
    let caret_stroke = egui::Stroke::new(1.5, v.text_color());
    for (i, chunk) in bytes.chunks(PER_ROW as usize).enumerate() {
        let y = text.top() + i as f32 * rh;
        let row_off = start + i as u64 * PER_ROW;
        painter.text(
            pos2(text.left() + 6.0, y),
            Align2::LEFT_TOP,
            format!("{row_off:0w$X}", w = off_digits),
            font.clone(),
            v.weak_text_color(),
        );
        let mut hex = String::with_capacity(PER_ROW as usize * 3);
        let mut ascii = String::with_capacity(PER_ROW as usize);
        for (j, &b) in chunk.iter().enumerate() {
            let at = row_off + j as u64;
            if (lo..=hi).contains(&at) {
                let x = hex_x + j as f32 * 3.0 * cw;
                // Selected neighbours join into one band across the gap between pairs.
                let right = if ranged && at < hi && j + 1 < chunk.len() {
                    x + 3.0 * cw
                } else {
                    x + 2.0 * cw + 1.0
                };
                let hex_rect = Rect::from_min_max(pos2(x - 1.0, y), pos2(right, y + rh));
                let ax = ascii_x + j as f32 * cw;
                let ascii_rect = Rect::from_min_max(pos2(ax, y), pos2(ax + cw, y + rh));
                painter.rect_filled(hex_rect, 2.0, sel_bg);
                painter.rect_filled(ascii_rect, 2.0, sel_bg);
                if ranged && at == caret {
                    let pair =
                        Rect::from_min_max(pos2(x - 1.0, y), pos2(x + 2.0 * cw + 1.0, y + rh));
                    painter.rect_stroke(pair, 2.0, caret_stroke, egui::StrokeKind::Inside);
                    painter.rect_stroke(ascii_rect, 2.0, caret_stroke, egui::StrokeKind::Inside);
                }
            }
            let _ = write!(hex, "{b:02X} ");
            ascii.push(if (0x20..0x7F).contains(&b) {
                b as char
            } else {
                '.'
            });
        }
        painter.text(
            pos2(hex_x, y),
            Align2::LEFT_TOP,
            hex,
            font.clone(),
            v.text_color(),
        );
        painter.text(
            pos2(ascii_x, y),
            Align2::LEFT_TOP,
            ascii,
            font.clone(),
            v.text_color(),
        );
    }

    // Scrollbar.
    painter.rect_filled(bar, 0.0, v.faint_bg_color);
    let track = bar.height();
    let thumb_h = (track * (n as f32 / total_rows as f32)).clamp(24.0_f32.min(track), track);
    let frac = doc.view.hex_top as f64 / total_rows.max(1) as f64;
    let ty = bar.top() + (track - thumb_h) * frac as f32;
    let r = ui.interact(bar, id.with("bar"), Sense::click_and_drag());
    painter.rect_filled(
        Rect::from_min_max(
            pos2(bar.left() + 2.0, ty),
            pos2(bar.right() - 2.0, ty + thumb_h),
        ),
        4.0,
        if r.hovered() {
            v.widgets.hovered.bg_fill
        } else {
            v.widgets.inactive.bg_fill
        },
    );
    let at = r.interact_pointer_pos().map(|p| p.y);
    let to = super::scrollbar::thumb_drag(ui, &r, at, (bar.top(), track), (ty, thumb_h), frac);
    if let Some(f) = to {
        doc.view.hex_top = (f * total_rows.saturating_sub(1) as f64) as u64;
    }
    notice
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_lines_break_after_sixteen_bytes() {
        assert_eq!(hex_lines(b""), "");
        assert_eq!(hex_lines(b"MZ\x90\x00"), "4D 5A 90 00");
        let s = hex_lines(&(0u8..20).collect::<Vec<_>>());
        assert_eq!(
            s,
            "00 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F\n10 11 12 13"
        );
    }
}
