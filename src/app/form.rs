//! Room in forms: padding inside text fields, space between rows, buttons with room around
//! their text, and dialogs that open near the top middle of the window instead of its corner.

use egui::{pos2, vec2, Align2, Context, Margin, TextEdit, Ui, WidgetText, Window};

/// Padding inside a text field, so the text does not touch its border.
pub const FIELD_MARGIN: Margin = Margin::symmetric(8, 5);
/// Space between a form's label column and its fields, and between its rows.
pub const GRID_SPACING: [f32; 2] = [16.0, 10.0];
/// Padding inside a group of fields.
pub const GROUP_MARGIN: Margin = Margin::same(12);

/// Spacing for the form in `ui`: rows apart, buttons and fields tall enough for their text.
pub fn roomy(ui: &mut Ui) {
    let s = ui.spacing_mut();
    s.item_spacing = vec2(8.0, 8.0);
    s.button_padding = vec2(10.0, 4.0);
    s.interact_size.y = s.interact_size.y.max(26.0);
}

/// A one-line field with room around its text.
pub fn line(text: &mut String) -> TextEdit<'_> {
    TextEdit::singleline(text).margin(FIELD_MARGIN)
}

/// A framed group of fields with a heading.
pub fn group(ui: &mut Ui, heading: &str, add: impl FnOnce(&mut Ui)) {
    egui::Frame::group(ui.style())
        .inner_margin(GROUP_MARGIN)
        .corner_radius(6.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.strong(heading);
            ui.add_space(2.0);
            add(ui);
        });
}

/// A dialog window that first opens near the top middle of the main window.
pub fn dialog<'a>(title: impl Into<WidgetText>, ctx: &Context) -> Window<'a> {
    let r = ctx.content_rect();
    Window::new(title)
        .pivot(Align2::CENTER_TOP)
        .default_pos(pos2(r.center().x, r.top() + 64.0))
}
