//! Edit → Multiple cursors. Add next occurrence (Ctrl+D) selects the word at the caret, then
//! each press makes the next occurrence of the selection another cursor; Select all
//! occurrences (Alt+F3) makes every one a cursor at once. The searches run on a worker, so a
//! distant occurrence in a large file never blocks the window. Add a cursor on the line
//! above / below (Ctrl+Alt+Up/Down) and Split the selection into lines (Alt+Shift+I) work on
//! the text around the cursors.

use bigtext::jobs::{self, CancelToken};
use bigtext::search::{self, Matcher, Query};

use super::document::Document;
use super::i18n::{tr, trf};
use super::search_panel::FindJob;
use super::{BigTextApp, Msg};
use crate::view::multi;

pub struct CursorFound {
    pub doc: u64,
    pub version: u64,
    pub found: Found,
}

pub enum Found {
    /// The next occurrence without a cursor, if any.
    Next(Option<(u64, u64)>),
    /// Every occurrence in text order (at most [`multi::MAX_CURSORS`]; `more` if there are
    /// more), and the selection searched for.
    All {
        sel: (u64, u64),
        matches: Vec<(u64, u64)>,
        more: bool,
    },
}

/// Selections longer than this are not searched for.
const MAX_SELECTION: u64 = 4096;

impl BigTextApp {
    pub(crate) fn add_next_occurrence(&mut self) {
        let Some(d) = self.docs.get_mut(self.active) else {
            return;
        };
        if !d.is_ready() || d.hex || d.table {
            return;
        }
        let wrap = crate::view::text_view::wrap_cols(&d.view);
        if !d.has_selection() {
            let caret = d.view.caret;
            crate::view::text_view::select_word(d, caret, wrap);
            return;
        }
        let e = d.selection().1;
        let Some(m) = selection_matcher(d, false) else {
            return;
        };
        let taken: Vec<(u64, u64)> = multi::selections(d)
            .into_iter()
            .map(|(s, e, _)| (s, e))
            .collect();
        let from = taken.iter().map(|x| x.1).max().unwrap_or(e);
        if let Some(j) = d.find_job.take() {
            j.cancel.cancel();
        }
        let cancel = CancelToken::new();
        d.find_job = Some(FindJob {
            cancel: cancel.clone(),
        });
        let (snap, id, version) = (d.buf.snapshot(), d.id, d.version);
        let (tx, waker) = (self.tx.clone(), self.waker.clone());
        jobs::spawn("next-occurrence", move || {
            let len = snap.len();
            let first = |range: std::ops::Range<u64>| {
                let mut f = None;
                search::search_forward(&snap, &m, range, &cancel, None, |a, b| {
                    if taken.contains(&(a, b)) {
                        return true;
                    }
                    f = Some((a, b));
                    false
                });
                f
            };
            let found = first(from..len).or_else(|| first(0..(from + m.overlap()).min(len)));
            if !cancel.is_cancelled() {
                let _ = tx.send(Msg::CursorFound(Box::new(CursorFound {
                    doc: id,
                    version,
                    found: Found::Next(found),
                })));
                waker();
            }
        });
    }

    pub(super) fn on_cursor_found(&mut self, f: CursorFound) {
        let Some(d) = self.docs.iter_mut().find(|d| d.id == f.doc) else {
            return;
        };
        d.find_job = None;
        if d.version != f.version {
            return;
        }
        match f.found {
            Found::Next(Some((s, e))) => {
                multi::add_cursor(d, s, e);
                d.view.center_caret = true;
            }
            Found::Next(None) => {
                self.notify(tr("Every occurrence already has a cursor").into(), None)
            }
            Found::All { more: true, .. } => {
                let n = multi::MAX_CURSORS.to_string();
                let text = trf(
                    "More than {n} occurrences: too many for cursors (Find all lists them)",
                    &[("n", &n)],
                );
                self.notify(text, None);
            }
            Found::All { sel, matches, .. } => {
                if matches.len() < 2 {
                    self.notify(tr("Every occurrence already has a cursor").into(), None);
                    return;
                }
                let primary = matches.iter().position(|&x| x == sel).unwrap_or(0);
                multi::set_all(d, &matches, primary);
            }
        }
    }

    /// Edit → Multiple cursors → Select all occurrences (Alt+F3). Without a selection, the
    /// word at the caret, as a whole word.
    pub(crate) fn select_all_occurrences(&mut self) {
        let Some(d) = self.docs.get_mut(self.active) else {
            return;
        };
        if !d.is_ready() || d.hex || d.table {
            return;
        }
        let whole_word = !d.has_selection();
        if whole_word {
            let wrap = crate::view::text_view::wrap_cols(&d.view);
            let caret = d.view.caret;
            crate::view::text_view::select_word(d, caret, wrap);
            if !d.has_selection() {
                return;
            }
        }
        let sel = d.selection();
        let Some(m) = selection_matcher(d, whole_word) else {
            return;
        };
        if let Some(j) = d.find_job.take() {
            j.cancel.cancel();
        }
        let cancel = CancelToken::new();
        d.find_job = Some(FindJob {
            cancel: cancel.clone(),
        });
        let (snap, id, version) = (d.buf.snapshot(), d.id, d.version);
        let (tx, waker) = (self.tx.clone(), self.waker.clone());
        jobs::spawn("all-occurrences", move || {
            let mut matches = Vec::new();
            let mut more = false;
            search::search_forward_par(&snap, &m, 0..snap.len(), &cancel, None, |a, b| {
                if matches.len() == multi::MAX_CURSORS {
                    more = true;
                    return false;
                }
                matches.push((a, b));
                true
            });
            if !cancel.is_cancelled() {
                let _ = tx.send(Msg::CursorFound(Box::new(CursorFound {
                    doc: id,
                    version,
                    found: Found::All { sel, matches, more },
                })));
                waker();
            }
        });
    }

    /// Edit → Multiple cursors → Add a cursor on the line above / below (Ctrl+Alt+Up/Down).
    pub(crate) fn add_cursor_line(&mut self, up: bool) {
        let Some(d) = self.docs.get_mut(self.active) else {
            return;
        };
        if !d.is_ready() || d.hex || d.table {
            return;
        }
        let wrap = crate::view::text_view::wrap_cols(&d.view);
        multi::add_cursor_line(d, up, wrap);
    }

    /// Edit → Multiple cursors → Split the selection into lines (Alt+Shift+I).
    pub(crate) fn split_into_lines(&mut self) {
        let Some(d) = self.docs.get_mut(self.active) else {
            return;
        };
        if !d.is_ready() || d.hex || d.table || !d.has_selection() {
            return;
        }
        if multi::split_into_lines(d).is_none() {
            let n = multi::MAX_CURSORS.to_string();
            let text = trf("More than {n} lines: too many for cursors", &[("n", &n)]);
            self.notify(text, None);
        }
    }
}

/// A literal, case-sensitive matcher for the selected text (`None` if it is too long).
fn selection_matcher(d: &Document, whole_word: bool) -> Option<Matcher> {
    let (s, e) = d.selection();
    if e - s > MAX_SELECTION {
        return None;
    }
    let text = d.buf.read(s..e).map(|b| d.buf.codec.decode_lossy(&b))?;
    Matcher::new(
        &Query {
            pattern: text,
            regex: false,
            case_sensitive: true,
            whole_word,
            dot_all: false,
        },
        d.buf.codec,
    )
    .ok()
}
