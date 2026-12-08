//! Right-to-left text in reading order: the Unicode Bidirectional Algorithm (UAX #9) over one
//! row. A row whose characters all read left to right (nearly every row, told from its bytes
//! before anything is decoded) keeps its cells; in a row with Hebrew, Arabic or other
//! right-to-left letters each cluster (a character with the zero-width marks after it) gets its
//! cells in display order, while the caret, the selection and the search keep the stored order.
//!
//! Each row is a paragraph of its own, reading the way of its first strong character: an Arabic
//! sentence right to left, a log line that starts with a date and a level left to right. The text
//! still starts at the left edge. Explicit embeddings, overrides and isolates (U+202A–U+202E,
//! U+2066–U+2069) are not applied: they could show text in another order than it is stored, as
//! "Trojan Source" code does. View → Right-to-left text in reading order turns all of this off
//! ([`set_enabled`]), to see the stored order.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use unicode_bidi::{bidi_class, BidiClass, Level, ParagraphBidiInfo};

use super::rows::{char_cells, for_each_cell, CellKind, TAB_WIDTH};
use crate::encoding::{Codec, Encoding};

static ENABLED: AtomicBool = AtomicBool::new(true);

/// Whether rows with right-to-left text are shown in reading order (on unless turned off).
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Longer rows keep the stored order. The algorithm takes about 60 ns a byte of right-to-left
/// text and runs for every row on screen in every frame: a 4 KB row costs a quarter of a
/// millisecond, a 64 KB piece of an unwrapped line (minified JSON) almost 4. With word wrap on,
/// rows are as wide as the window.
pub const MAX_ROW_BYTES: usize = 4096;

/// True when `bytes` may hold right-to-left text: Hebrew, Arabic, Syriac, Thaana, N'Ko and the
/// other scripts of U+0590–U+08FF, their presentation forms, the right-to-left scripts above
/// U+FFFF, or a right-to-left mark. A look at the encoded bytes, so that other rows skip the
/// algorithm; a few other characters pass too (Armenian, Latin ligatures), which the algorithm
/// then finds all left to right.
pub fn may_have_rtl(codec: &Codec, bytes: &[u8]) -> bool {
    match codec.enc {
        Encoding::Utf8 => utf8_may_have_rtl(bytes),
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let le = codec.enc == Encoding::Utf16Le;
            bytes.chunks_exact(2).any(|u| {
                let v = if le {
                    u16::from_le_bytes([u[0], u[1]])
                } else {
                    u16::from_be_bytes([u[0], u[1]])
                };
                // High surrogates of U+10800–U+10FFF and U+1E800–U+1EFFF.
                matches!(v, 0x0590..=0x08FF | 0x200F | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0xD802..=0xD803 | 0xD83A..=0xD83B)
            })
        }
        // Windows-1252, Windows-1251 and Latin-1 have no right-to-left letters.
        _ => false,
    }
}

fn utf8_may_have_rtl(b: &[u8]) -> bool {
    let next = |i: usize, n: usize| b.get(i + n).copied().unwrap_or(0);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        // ASCII, continuation bytes and two-byte characters below U+0580.
        if c < 0xD6 {
            i += 1;
            continue;
        }
        let hit = match c {
            // U+0580–U+07FF.
            0xD6..=0xDF => true,
            // U+0800–U+08FF.
            0xE0 => matches!(next(i, 1), 0xA0..=0xA3),
            // U+200F RIGHT-TO-LEFT MARK.
            0xE2 => next(i, 1) == 0x80 && next(i, 2) == 0x8F,
            // U+FB00–U+FDFF and U+FE40–U+FEFF.
            0xEF => matches!(next(i, 1), 0xAC..=0xB7 | 0xB9..=0xBB),
            // U+10800–U+10FFF and U+1E000–U+1EFFF.
            0xF0 => (next(i, 1) == 0x90 && next(i, 2) >= 0xA0) || next(i, 1) == 0x9E,
            _ => false,
        };
        if hit {
            return true;
        }
        i += 1;
    }
    false
}

/// A letter that reads right to left (Hebrew, Arabic, …), not a digit or a neutral.
pub fn is_rtl_letter(c: char) -> bool {
    matches!(bidi_class(c), BidiClass::R | BidiClass::AL)
}

/// A letter of a script whose letters join (Arabic, Syriac, Thaana, …): a word of them is
/// shaped as one, not letter by letter.
pub fn joins(c: char) -> bool {
    bidi_class(c) == BidiClass::AL
}

/// The character the algorithm sees for `c`: explicit embeddings, overrides and isolates, and
/// paragraph separators within a row, count as neutral, as do control characters and invalid
/// bytes (drawn as placeholders).
fn for_algorithm(c: char, kind: CellKind) -> char {
    const NEUTRAL: char = '\u{FFFC}';
    match kind {
        CellKind::Tab => '\t',
        CellKind::Normal => match c {
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => NEUTRAL,
            c if bidi_class(c) == BidiClass::B => NEUTRAL,
            c => c,
        },
        _ => NEUTRAL,
    }
}

/// The clusters of a row in display order. `chars` gives each character as the algorithm sees
/// it and whether it starts a cluster. Returns each cluster's level, the clusters left to right
/// on the screen, and whether the paragraph reads right to left; `None` when everything reads
/// left to right.
fn reorder(chars: impl Iterator<Item = (char, bool)>) -> Option<(Vec<Level>, Vec<usize>, bool)> {
    let mut text = String::new();
    let mut heads = Vec::new();
    for (c, head) in chars {
        if head || heads.is_empty() {
            heads.push(text.len());
        }
        text.push(c);
    }
    if text.is_empty() {
        return None;
    }
    let info = ParagraphBidiInfo::new(&text, None);
    if !info.has_rtl() {
        return None;
    }
    let levels = info.reordered_levels(0..text.len());
    let levels: Vec<Level> = heads.iter().map(|&b| levels[b]).collect();
    let order = ParagraphBidiInfo::reorder_visual(&levels);
    Some((levels, order, info.paragraph_level.is_rtl()))
}

/// A character of a row with right-to-left text, with its cells in display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Char {
    pub off: u64,
    pub len: u32,
    pub ch: char,
    pub kind: CellKind,
    /// Its first cell, counted from the left of the screen row, and how many it takes. A
    /// zero-width mark is at the end of its cluster's cells, as in the stored order.
    pub cell: u32,
    pub width: u32,
    /// Its cluster reads right to left.
    pub rtl: bool,
    /// It starts a cluster.
    pub head: bool,
}

/// A row with right-to-left text in display order.
#[derive(Clone, Debug)]
pub struct VisualRow {
    /// The characters in the order they are stored.
    pub chars: Vec<Char>,
    /// The first characters of the clusters (indexes into `chars`), left to right on the screen.
    pub order: Vec<usize>,
    /// Cells the row takes.
    pub width: u32,
    /// The row reads right to left (its first strong character does).
    pub rtl: bool,
    /// Where the row ends.
    pub end: u64,
}

/// The row `bytes` (at document offset `base`, no line break) in display order, or `None` when
/// it reads left to right throughout, is longer than [`MAX_ROW_BYTES`] or reading order is off.
pub fn visual_row(codec: &Codec, bytes: &[u8], base: u64) -> Option<VisualRow> {
    if !enabled() || bytes.len() > MAX_ROW_BYTES || !may_have_rtl(codec, bytes) {
        return None;
    }
    let mut chars: Vec<Char> = Vec::new();
    for_each_cell(codec, bytes, base, |c| {
        let head = chars.is_empty() || c.width > 0 || c.kind != CellKind::Normal;
        chars.push(Char {
            off: c.off,
            len: c.len,
            ch: c.ch,
            kind: c.kind,
            cell: c.cell,
            width: c.width,
            rtl: false,
            head,
        });
        true
    });
    let (levels, order, rtl) =
        reorder(chars.iter().map(|c| (for_algorithm(c.ch, c.kind), c.head)))?;
    let heads: Vec<usize> = (0..chars.len()).filter(|&i| chars[i].head).collect();
    let mut cell = 0u32;
    for &k in &order {
        let h = heads[k];
        let end = heads.get(k + 1).copied().unwrap_or(chars.len());
        // A tab reaches the next tab stop from where it shows.
        let width = if chars[h].kind == CellKind::Tab {
            TAB_WIDTH as u32 - cell % TAB_WIDTH as u32
        } else {
            chars[h].width
        };
        let rtl = levels[k].is_rtl();
        for (n, c) in chars[h..end].iter_mut().enumerate() {
            c.rtl = rtl;
            if n == 0 {
                c.cell = cell;
                c.width = width;
            } else {
                c.cell = cell + width;
            }
        }
        cell += width;
    }
    Some(VisualRow {
        order: order.iter().map(|&k| heads[k]).collect(),
        chars,
        width: cell,
        rtl,
        end: base + bytes.len() as u64,
    })
}

impl VisualRow {
    /// The cell edge where the caret at `off` is drawn: the leading edge of the cluster it is
    /// before (its right edge when the cluster reads right to left), or the trailing edge of the
    /// row's last cluster at the end.
    pub fn caret_cell(&self, off: u64) -> u32 {
        let i = self.chars.partition_point(|c| c.off < off);
        match self.chars[i..].iter().find(|c| c.head) {
            Some(c) if c.rtl => c.cell + c.width,
            Some(c) => c.cell,
            None => match self.chars.iter().rev().find(|c| c.head) {
                Some(c) if c.rtl => c.cell,
                Some(c) => c.cell + c.width,
                None => 0,
            },
        }
    }

    /// The caret offset drawn nearest to the cell edge `col` (a click, a step up or down).
    pub fn offset_at(&self, col: u32) -> u64 {
        let mut best = (self.caret_cell(self.end).abs_diff(col), self.end);
        for c in self.chars.iter().filter(|c| c.head) {
            let edge = if c.rtl { c.cell + c.width } else { c.cell };
            let d = edge.abs_diff(col);
            if d < best.0 || (d == best.0 && c.off < best.1) {
                best = (d, c.off);
            }
        }
        best.1
    }

    /// The start of the cluster whose cells cover cell `col`, or the row's end past them.
    pub fn char_at(&self, col: u32) -> u64 {
        self.order
            .iter()
            .map(|&i| &self.chars[i])
            .find(|c| c.cell <= col && col < c.cell + c.width)
            .map_or(self.end, |c| c.off)
    }

    /// The cells of the clusters that start in `range`, as left-to-right spans with neighbours
    /// merged: a selection or a match, which may show in pieces.
    pub fn spans(&self, range: Range<u64>) -> Vec<Range<u32>> {
        let mut out: Vec<Range<u32>> = Vec::new();
        for c in self.order.iter().map(|&i| &self.chars[i]) {
            if !range.contains(&c.off) || c.width == 0 {
                continue;
            }
            match out.last_mut() {
                Some(l) if l.end == c.cell => l.end = c.cell + c.width,
                _ => out.push(c.cell..c.cell + c.width),
            }
        }
        out
    }
}

/// A byte range of a line and whether it is a word of right-to-left letters.
pub type Piece = (Range<usize>, bool);

/// `text` (a line, no line breaks) as pieces to lay out left to right: byte ranges of `text`.
/// A piece that reads right to left is a word of right-to-left letters in the stored order, for
/// a shaper to turn around and join; the others are in display order. Also whether the line
/// reads right to left. `None` when it all reads left to right, is longer than
/// [`MAX_ROW_BYTES`] or reading order is off.
pub fn display_pieces(text: &str) -> Option<(Vec<Piece>, bool)> {
    if !enabled() || text.len() > MAX_ROW_BYTES || !utf8_may_have_rtl(text.as_bytes()) {
        return None;
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let head = |i: usize| i == 0 || char_cells(chars[i].1) > 0;
    let (levels, order, rtl) = reorder(chars.iter().enumerate().map(|(i, &(_, c))| {
        let kind = if c == '\t' {
            CellKind::Tab
        } else if c.is_control() {
            CellKind::Control
        } else {
            CellKind::Normal
        };
        (for_algorithm(c, kind), head(i))
    }))?;
    let heads: Vec<usize> = (0..chars.len()).filter(|&i| head(i)).collect();
    let mut pieces: Vec<(Range<usize>, bool)> = Vec::new();
    for &k in &order {
        let h = heads[k];
        let start = chars[h].0;
        let end = heads.get(k + 1).map_or(text.len(), |&n| chars[n].0);
        let letter = levels[k].is_rtl() && is_rtl_letter(chars[h].1);
        match pieces.last_mut() {
            // Right to left, the letter before in the text shows to the right.
            Some((r, true)) if letter && r.start == end => r.start = start,
            Some((r, false)) if !letter && r.end == start => r.end = end,
            _ => pieces.push((start..end, letter)),
        }
    }
    Some((pieces, rtl))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(s: &str) -> Option<VisualRow> {
        visual_row(&Codec::utf8(), s.as_bytes(), 0)
    }

    /// The row as it shows: its clusters left to right.
    fn shown(s: &str) -> String {
        let v = row(s).unwrap();
        let mut out = String::new();
        for &h in &v.order {
            let end = v.chars[h + 1..]
                .iter()
                .position(|c| c.head)
                .map_or(v.chars.len(), |n| h + 1 + n);
            out.extend(v.chars[h..end].iter().map(|c| c.ch));
        }
        out
    }

    #[test]
    fn rows_without_right_to_left_text_are_left_alone() {
        for s in [
            "plain ascii",
            "Привет, мир",
            "日本語のテキスト",
            "café ﬁ",
            "Ձ armenian",
        ] {
            assert!(row(s).is_none(), "{s}");
        }
        assert!(!may_have_rtl(
            &Codec::utf8(),
            "2026-12-08 ERROR x".as_bytes()
        ));
        assert!(may_have_rtl(&Codec::utf8(), "שלום".as_bytes()));
        assert!(may_have_rtl(&Codec::utf8(), "سلام".as_bytes()));
        assert!(may_have_rtl(&Codec::utf8(), "a\u{200F}b".as_bytes()));
        // A row longer than the limit keeps the stored order; one at the limit does not.
        let word = "שלום ";
        let at_limit = format!(
            "{}{}",
            word.repeat(MAX_ROW_BYTES / word.len()),
            "x".repeat(MAX_ROW_BYTES % word.len())
        );
        assert_eq!(at_limit.len(), MAX_ROW_BYTES);
        assert!(row(&at_limit).is_some());
        assert!(display_pieces(&at_limit).is_some());
        let over = format!("{at_limit}x");
        assert!(row(&over).is_none());
        assert!(display_pieces(&over).is_none());
        let utf16: Vec<u8> = "abc שלום"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let le = Codec::new(Encoding::Utf16Le, crate::encoding::NlByte::Lf, 0);
        assert!(may_have_rtl(&le, &utf16));
        assert!(!may_have_rtl(
            &le,
            &"abc"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<u8>>()
        ));
    }

    #[test]
    fn hebrew_and_arabic_words_read_right_to_left_in_a_left_to_right_line() {
        // A log line: left to right, the Hebrew words turned around in place; a number after them
        // goes with them (UAX #9: digits after right-to-left letters read in their run).
        assert_eq!(shown("ERROR שלום עולם 42"), "ERROR 42 םלוע םולש");
        assert_eq!(shown("id=7 مرحبا بالعالم!"), "id=7 ملاعلاب ابحرم!");
        // A Hebrew line reads right to left; the number after a Latin word reads with it (W7).
        assert_eq!(shown("שלום world 123"), "world 123 םולש");
        let v = row("שלום world").unwrap();
        assert!(v.rtl);
        assert!(!row("abc שלום").unwrap().rtl);
        // Arabic-Indic digits inside Arabic stay in their order.
        assert_eq!(shown("رقم ١٢٣"), "١٢٣ مقر");
    }

    #[test]
    fn marks_stay_on_their_letters_and_cells_follow_the_display() {
        // Hebrew with points: each letter keeps its marks after it.
        let s = "שָׁלוֹם";
        let shown_s = shown(s);
        let clusters: Vec<String> = {
            let v = row(s).unwrap();
            v.order
                .iter()
                .map(|&h| {
                    let mut t = String::from(v.chars[h].ch);
                    t.extend(
                        v.chars[h + 1..]
                            .iter()
                            .take_while(|c| !c.head)
                            .map(|c| c.ch),
                    );
                    t
                })
                .collect()
        };
        assert_eq!(clusters, ["ם", "וֹ", "ל", "שָׁ"]);
        assert_eq!(shown_s, "םוֹלשָׁ");
        let v = row("ab שלום cd").unwrap();
        // a b ␠ ם ו ל ש ␠ c d: cells 0..10, stored offsets: ש at 3, ם at 9 (UTF-8: 2 bytes each).
        let cell_of = |off: u64| v.chars.iter().find(|c| c.off == off).unwrap().cell;
        assert_eq!(
            [cell_of(0), cell_of(3), cell_of(5), cell_of(9), cell_of(12)],
            [0, 6, 5, 3, 8]
        );
        assert_eq!(v.width, 10);
    }

    #[test]
    fn the_caret_selection_and_clicks_follow_the_display() {
        // "ab שלום cd": ש(3) ל(5) ו(7) ם(9) show at cells 6, 5, 4, 3.
        let v = row("ab שלום cd").unwrap();
        // Before ש (stored first, shown rightmost of the word): its right edge.
        assert_eq!(v.caret_cell(3), 7);
        // Before ל: between ש and ל on the screen.
        assert_eq!(v.caret_cell(5), 6);
        // After ם, before the space: the space's left edge (left to right again).
        assert_eq!(v.caret_cell(11), 7);
        assert_eq!(v.caret_cell(0), 0);
        assert_eq!(v.caret_cell(v.end), 10);
        // A click on the edge between ל and ו puts the caret before ו.
        assert_eq!(v.offset_at(5), 7);
        assert_eq!(v.offset_at(6), 5);
        assert_eq!(v.offset_at(0), 0);
        assert_eq!(v.offset_at(40), v.end);
        assert_eq!(v.char_at(6), 3);
        assert_eq!(v.char_at(3), 9);
        assert_eq!(v.char_at(40), v.end);
        // Selecting "b של" (stored order) shows as two pieces.
        assert_eq!(v.spans(1..7), vec![1..3, 5..7]);
        assert_eq!(v.spans(3..11), vec![3..7]);
        // A line that ends in Hebrew: the caret at the end is at the word's left edge.
        let w = row("abc שלום").unwrap();
        assert_eq!(w.caret_cell(w.end), 4);
    }

    #[test]
    fn tabs_reach_the_next_stop_where_they_show() {
        let v = row("שלום\tabc").unwrap();
        // Right to left: "abc", the tab, then the word; the tab fills cells 3..4.
        assert_eq!(
            v.chars
                .iter()
                .find(|c| c.ch == '\t')
                .map(|c| (c.cell, c.width)),
            Some((3, 1))
        );
        assert_eq!(v.width, 8);
    }

    #[test]
    fn explicit_overrides_are_not_applied() {
        // "Trojan Source": a right-to-left override must not turn Latin code around.
        assert!(row("if (a \u{202E}} {\u{2066}").is_none());
        // With a Hebrew word, only the word turns.
        assert_eq!(shown("x\u{202E}y שלום"), "x\u{202E}y םולש");
    }

    #[test]
    fn pieces_for_a_shaper() {
        let p = |s: &str| {
            display_pieces(s).map(|(v, rtl)| {
                (
                    v.into_iter()
                        .map(|(r, letters)| (s[r].to_string(), letters))
                        .collect::<Vec<_>>(),
                    rtl,
                )
            })
        };
        assert_eq!(p("plain"), None);
        let s = |t: &str, l: bool| (t.to_string(), l);
        // Words stay in stored order for the shaper; their order and the spaces are the display's.
        assert_eq!(
            p("مرحبا بالعالم"),
            Some((
                vec![s("بالعالم", true), s(" ", false), s("مرحبا", true)],
                true
            ))
        );
        assert_eq!(
            p("total: 12 שקל"),
            Some((vec![s("total: 12 ", false), s("שקל", true)], false))
        );
        assert_eq!(
            p("שלום world 123"),
            Some((
                vec![s("world 123", false), s(" ", false), s("שלום", true)],
                true
            ))
        );
    }
}
