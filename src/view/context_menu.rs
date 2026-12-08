//! A right-click menu that every right click opens.

use egui::containers::menu::MenuState;
use egui::{Id, PointerButton, Popup, PopupCloseBehavior, Response, Ui};

/// The menu's id. The line numbers have a menu of their own on the same widget as the text: with
/// one id the second would open in the width of the first.
fn menu_id(resp: &Response, on_lines: bool) -> Id {
    let id = Popup::default_response_id(resp);
    if on_lines {
        id.with("lines")
    } else {
        id
    }
}

pub fn is_open(resp: &Response, on_lines: bool) -> bool {
    Popup::is_id_open(&resp.ctx, menu_id(resp, on_lines))
}

/// As [`Response::context_menu`], which closes an open menu on any click, so that every other
/// right click only closes it: here a right click on `resp` opens the menu again at the pointer,
/// and one on the menu itself leaves it open.
pub fn show(resp: &Response, on_lines: bool, add_contents: impl FnOnce(&mut Ui)) {
    let id = menu_id(resp, on_lines);
    let again = resp.secondary_clicked();
    if again {
        // A submenu left open belongs to the old place.
        MenuState::from_id(&resp.ctx, id, |s| s.open_item = None);
    }
    let right = resp
        .ctx
        .input(|i| i.pointer.button_clicked(PointerButton::Secondary));
    Popup::context_menu(resp)
        .id(id)
        .close_behavior(match (again, right) {
            (true, _) => PopupCloseBehavior::IgnoreClicks,
            (false, true) => PopupCloseBehavior::CloseOnClickOutside,
            (false, false) => PopupCloseBehavior::CloseOnClick,
        })
        .show(add_contents);
}
