//! Rendered Markdown viewer and live split-preview widget.
//!
//! Renders CommonMark + GitHub Flavored Markdown blocks parsed by [`bigtext::markdown`] with
//! proportional typography, syntax-highlighted fenced code blocks (via BigText's own
//! [`super::highlight`]), interactive task-list checkboxes, clickable links (external URLs,
//! internal `#heading` anchors, and relative local files), GFM tables, and GitHub callout alerts.

use std::ops::Range;
use std::sync::Arc;

use egui::text::{LayoutJob, TextFormat};
use egui::{
    Align, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Frame, Margin, RichText,
    ScrollArea, Sense, Stroke, Ui, Vec2,
};

use bigtext::jobs::{human_bytes, CancelToken};
use bigtext::markdown::{
    self, AlertKind, Align as ColAlign, Block, BlockKind, Inline, ListItem, ParsedDoc,
};

use crate::app::document::Document;
use crate::app::i18n::{tr, trf};
use crate::view::highlight::{self, Lang};

/// How a Markdown document is displayed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MdMode {
    /// Raw Markdown source editor only.
    #[default]
    Off,
    /// Side-by-side Markdown source editor (left) and live rendered preview (right).
    Split,
    /// Full-width rendered Markdown viewer.
    Preview,
}

/// Per-document state for the Markdown preview.
pub struct MdViewState {
    pub mode: MdMode,
    /// Fraction of width given to the source editor in [`MdMode::Split`] (`0.2..=0.8`).
    pub split_ratio: f32,
    /// Keep preview scrolled with the source editor in split mode.
    pub sync_scroll: bool,
    /// Document version of the cached parse.
    parsed_version: u64,
    /// Anchor byte offset of the cached parse (used when the file exceeds `PREVIEW_MAX_BYTES`).
    parsed_anchor: u64,
    /// Whether the document has been parsed at least once.
    has_parsed: bool,
    /// In-flight background parse job: `(version, anchor, cancel)`.
    pending: Option<(u64, u64, CancelToken)>,
    /// Cached parsed Markdown AST and heading outline.
    pub parsed: Arc<ParsedDoc>,
    /// Measured heights of top-level blocks (`0.0` = unmeasured, use estimate), for viewport culling.
    block_heights: Vec<f32>,
    /// Key `(parsed_version, content_w_px, base_size_tenths, block_count)` that `block_heights` matches.
    heights_key: (u64, u32, u32, usize),
    /// Pending target byte offset to scroll the preview to on the next frame.
    pub scroll_to_offset: Option<u64>,
    /// Pending heading slug to scroll the preview to (from clicking an internal `#anchor` link).
    pub scroll_to_slug: Option<String>,
    /// Last observed `doc.view.top` for editor -> preview sync scrolling.
    last_editor_top: u64,
}

impl Default for MdViewState {
    fn default() -> Self {
        MdViewState {
            mode: MdMode::Off,
            split_ratio: 0.5,
            sync_scroll: true,
            parsed_version: 0,
            parsed_anchor: 0,
            has_parsed: false,
            pending: None,
            parsed: Arc::new(ParsedDoc::default()),
            block_heights: Vec::new(),
            heights_key: (0, 0, 0, 0),
            scroll_to_offset: None,
            scroll_to_slug: None,
            last_editor_top: u64::MAX,
        }
    }
}

impl MdViewState {
    fn window_stale(&self, anchor: u64) -> bool {
        self.parsed.truncated
            && (anchor < self.parsed.base_offset
                || anchor > self.parsed.base_offset + markdown::PREVIEW_MAX_BYTES * 3 / 4)
    }

    /// True if a background parse should be started for `(version, anchor)`.
    pub fn needs_parse(&self, version: u64, anchor: u64) -> bool {
        if let Some((pv, pa, _)) = &self.pending {
            let anchor_ok =
                !self.parsed.truncated || anchor.abs_diff(*pa) <= markdown::PREVIEW_MAX_BYTES / 4;
            if *pv == version && anchor_ok {
                return false;
            }
        }
        !self.has_parsed || self.parsed_version != version || self.window_stale(anchor)
    }

    /// True when the shown parse is of `version` and covers `anchor`.
    pub fn is_current(&self, version: u64, anchor: u64) -> bool {
        self.has_parsed && self.parsed_version == version && !self.window_stale(anchor)
    }

    /// Cancels any previous parse job and records a new in-flight parse for `(version, anchor)`.
    pub fn start_parse(&mut self, version: u64, anchor: u64) -> CancelToken {
        if let Some((_, _, old)) = self.pending.take() {
            old.cancel();
        }
        let cancel = CancelToken::new();
        self.pending = Some((version, anchor, cancel.clone()));
        cancel
    }

    /// Installs a completed background parse result.
    pub fn apply_parsed(&mut self, version: u64, anchor: u64, parsed: Arc<ParsedDoc>) {
        if self
            .pending
            .as_ref()
            .is_some_and(|(pv, pa, _)| *pv == version && *pa == anchor)
        {
            self.pending = None;
        }
        if !self.has_parsed || version >= self.parsed_version {
            self.parsed = parsed;
            self.parsed_version = version;
            self.parsed_anchor = anchor;
            self.has_parsed = true;
            self.block_heights.clear();
            self.heights_key = (0, 0, 0, 0);
        }
    }

    /// True while the initial parse is still running on a worker.
    pub fn is_loading(&self) -> bool {
        !self.has_parsed && self.pending.is_some()
    }

    /// Requests the preview to scroll to the block covering `offset`.
    pub fn scroll_to(&mut self, offset: u64) {
        self.scroll_to_offset = Some(offset);
    }

    /// Resets the cached parse and cancels any in-flight worker (e.g. after reload).
    pub fn invalidate(&mut self) {
        if let Some((_, _, c)) = self.pending.take() {
            c.cancel();
        }
        self.has_parsed = false;
        self.block_heights.clear();
        self.heights_key = (0, 0, 0, 0);
    }
}

/// Actions emitted by user interaction inside the Markdown preview.
#[derive(Clone, Debug)]
pub enum MdAction {
    /// Toggle a GFM task-list checkbox at `offset` (`' '` <-> `'x'`).
    ToggleTask { offset: u64, checked: bool },
    /// Jump the source editor caret to `offset`.
    JumpSource(u64),
    /// Open an external URL (`http://`, `https://`, `mailto:`).
    OpenUrl(String),
    /// Open a relative local file link in a BigText tab.
    OpenLocalFile(String),
    /// Copy a fenced code block to the clipboard.
    CopyCode(String),
}

pub struct MdEnv<'a> {
    pub font_size: &'a mut f32,
    pub actions: &'a mut Vec<MdAction>,
    /// True when shown side-by-side with the source editor.
    pub is_split: bool,
    /// True when the document is read-only.
    pub read_only: bool,
}

#[derive(Clone)]
struct HitLink {
    byte_range: Range<usize>,
    url: String,
    title: String,
}

struct RenderCtx<'a> {
    base_size: f32,
    dark: bool,
    read_only: bool,
    target_offset: Option<u64>,
    target_slug: Option<String>,
    scrolled: bool,
    actions: &'a mut Vec<MdAction>,
    next_id: usize,
}

impl RenderCtx<'_> {
    fn next_salt(&mut self) -> usize {
        self.next_id += 1;
        self.next_id
    }

    fn maybe_scroll(&mut self, ui: &Ui, range: &Range<u64>, rect: egui::Rect) {
        if self.scrolled {
            return;
        }
        if let Some(off) = self.target_offset {
            if range.end >= off {
                ui.scroll_to_rect(rect, Some(Align::TOP));
                self.scrolled = true;
            }
        }
    }

    fn maybe_scroll_slug(&mut self, ui: &Ui, slug: &str, rect: egui::Rect) {
        if self.scrolled {
            return;
        }
        if let Some(target) = self.target_slug.as_deref() {
            if slug.eq_ignore_ascii_case(target) {
                ui.scroll_to_rect(rect, Some(Align::TOP));
                self.scrolled = true;
            }
        }
    }
}

/// Renders the Markdown preview pane for `doc` without doing any I/O or parsing on the UI thread;
/// parsing runs on a worker via `BigTextApp::md_parse_tick`, and only visible blocks are laid out.
pub fn show(ui: &mut Ui, doc: &mut Document, env: &mut MdEnv<'_>) {
    doc.view
        .first_paint
        .get_or_insert_with(std::time::Instant::now);
    let parsed = Arc::clone(&doc.md.parsed);
    let parsed_version = doc.md.parsed_version;
    let is_loading = doc.md.is_loading();

    // Sync preview scroll with editor top offset when in split mode.
    if env.is_split && doc.md.sync_scroll && doc.view.top != doc.md.last_editor_top {
        if doc.md.last_editor_top != u64::MAX {
            doc.md.scroll_to_offset = Some(doc.view.top);
        }
        doc.md.last_editor_top = doc.view.top;
    }

    let target_offset = doc.md.scroll_to_offset.take();
    let target_slug = doc.md.scroll_to_slug.take();

    // Ctrl+wheel zoom inside the preview pane.
    let rect = ui.available_rect_before_wrap();
    if ui.rect_contains_pointer(rect) {
        let zoom_delta = ui.input(|i| {
            if i.modifiers.command && i.smooth_scroll_delta.y != 0.0 {
                i.smooth_scroll_delta.y.signum()
            } else {
                0.0
            }
        });
        if zoom_delta != 0.0 {
            *env.font_size = (*env.font_size + zoom_delta).clamp(8.0, 48.0);
        }
    }

    let dark = ui.visuals().dark_mode;
    let base_size = (*env.font_size / ui.ctx().zoom_factor()).clamp(10.0, 40.0);
    let bg = ui.visuals().extreme_bg_color;
    let mut rctx = RenderCtx {
        base_size,
        dark,
        read_only: env.read_only,
        target_offset,
        target_slug,
        scrolled: false,
        actions: env.actions,
        next_id: 0,
    };

    let doc_id = doc.id;
    let mut internal_jump_slug: Option<String> = None;

    Frame::new()
        .fill(bg)
        .inner_margin(Margin::ZERO)
        .show(ui, |ui| {
            ScrollArea::vertical()
                .id_salt(("md_preview", doc_id))
                .auto_shrink([false, false])
                .show_viewport(ui, |ui, viewport| {
                    let avail = ui.available_width();
                    let max_col = if env.is_split { 920.0 } else { 900.0 };
                    let pad_x = if avail > max_col + 40.0 {
                        ((avail - max_col) * 0.5).floor()
                    } else {
                        20.0
                    };
                    let content_w = (avail - 2.0 * pad_x).max(160.0);
                    let key = (
                        parsed_version,
                        content_w.round() as u32,
                        (base_size * 10.0).round() as u32,
                        parsed.blocks.len(),
                    );
                    if doc.md.heights_key != key {
                        doc.md.heights_key = key;
                        doc.md.block_heights = vec![0.0; parsed.blocks.len()];
                    }
                    let top_origin = ui.cursor().top();
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(pad_x);
                        ui.vertical(|ui| {
                            ui.set_width(content_w);
                            ui.set_max_width(content_w);

                            if parsed.truncated {
                                show_truncated_banner(ui, &parsed, base_size);
                                ui.add_space(10.0);
                            }

                            if is_loading {
                                ui.add_space(16.0);
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        RichText::new(tr("Rendering Markdown…"))
                                            .weak()
                                            .size(base_size),
                                    );
                                });
                            } else if parsed.blocks.is_empty() {
                                ui.add_space(16.0);
                                ui.label(
                                    RichText::new(tr("Empty Markdown document"))
                                        .weak()
                                        .italics()
                                        .size(base_size),
                                );
                            } else {
                                render_blocks_virtualized(
                                    ui,
                                    &parsed.blocks,
                                    &mut doc.md.block_heights,
                                    content_w,
                                    top_origin,
                                    viewport,
                                    &mut rctx,
                                    &mut internal_jump_slug,
                                );
                            }
                        });
                    });
                    ui.add_space(40.0);
                });
        });

    if let Some(slug) = internal_jump_slug {
        // Also jump source caret to the heading if we know its offset.
        if let Some(h) = parsed
            .headings
            .iter()
            .find(|h| h.slug.eq_ignore_ascii_case(&slug))
        {
            env.actions.push(MdAction::JumpSource(h.offset));
        }
        doc.md.scroll_to_slug = Some(slug);
    }
}

fn block_gap(block: &Block, base_size: f32) -> f32 {
    match block.kind {
        BlockKind::Heading { level: 1 | 2, .. } => base_size * 0.9,
        BlockKind::Heading { .. } => base_size * 0.65,
        BlockKind::ThematicBreak => base_size * 0.7,
        _ => base_size * 0.45,
    }
}

fn estimate_block_height(block: &Block, content_w: f32, base_size: f32) -> f32 {
    let chars_per_line = (content_w / (base_size * 0.52)).max(20.0);
    match &block.kind {
        BlockKind::Heading { level, .. } => {
            let scale = match level {
                1 => 1.80,
                2 => 1.45,
                3 => 1.22,
                _ => 1.08,
            };
            base_size * scale * 1.35 + if *level <= 2 { 6.0 } else { 0.0 }
        }
        BlockKind::Paragraph(spans) => {
            let chars = markdown::plain_text(spans).chars().count() as f32;
            let lines = (chars / chars_per_line).ceil().max(1.0);
            lines * base_size * 1.45
        }
        BlockKind::CodeBlock { code, .. } => {
            let lines = code.lines().count().max(1) as f32;
            lines * base_size * 1.25 + 42.0
        }
        BlockKind::BlockQuote { blocks, .. } => {
            let inner: f32 = blocks
                .iter()
                .map(|b| estimate_block_height(b, (content_w - 28.0).max(80.0), base_size))
                .sum();
            inner + 24.0
        }
        BlockKind::List { items, .. } => (items.len().max(1) as f32) * base_size * 1.85,
        BlockKind::Table { rows, .. } => ((rows.len() + 1) as f32) * (base_size * 2.1 + 12.0) + 8.0,
        BlockKind::ThematicBreak => 10.0,
    }
}

fn block_matches_target(block: &Block, ctx: &RenderCtx<'_>) -> bool {
    if ctx.scrolled {
        return false;
    }
    if let Some(off) = ctx.target_offset {
        if block.range.start <= off && off <= block.range.end {
            return true;
        }
        if block.range.end >= off {
            return true;
        }
    }
    if let Some(target) = ctx.target_slug.as_deref() {
        if let BlockKind::Heading { slug, .. } = &block.kind {
            if slug.eq_ignore_ascii_case(target) {
                return true;
            }
        }
    }
    false
}

/// Renders top-level blocks with viewport culling: offscreen blocks reserve their cached/estimated
/// height without building any `LayoutJob` or painting anything.
#[allow(clippy::too_many_arguments)]
fn render_blocks_virtualized(
    ui: &mut Ui,
    blocks: &[Block],
    heights: &mut [f32],
    content_w: f32,
    top_origin: f32,
    viewport: egui::Rect,
    ctx: &mut RenderCtx<'_>,
    internal_slug: &mut Option<String>,
) {
    let overscan = 320.0;
    let vis_top = viewport.min.y - overscan;
    let vis_bot = viewport.max.y + overscan;

    for (idx, block) in blocks.iter().enumerate() {
        if idx > 0 {
            ui.add_space(block_gap(block, ctx.base_size));
        }
        let est_h = heights
            .get(idx)
            .copied()
            .filter(|&h| h > 0.0)
            .unwrap_or_else(|| estimate_block_height(block, content_w, ctx.base_size));
        let y_rel = ui.cursor().top() - top_origin;
        let must_render = block_matches_target(block, ctx);
        let in_view = y_rel + est_h >= vis_top && y_rel <= vis_bot;

        if !must_render && !in_view {
            ui.allocate_space(Vec2::new(content_w, est_h));
            continue;
        }

        let before = ui.cursor().top();
        render_block(ui, block, ctx, internal_slug, 0);
        let measured = (ui.cursor().top() - before).max(1.0);
        if let Some(slot) = heights.get_mut(idx) {
            *slot = measured;
        }
    }
}

fn show_truncated_banner(ui: &mut Ui, parsed: &ParsedDoc, base_size: f32) {
    let accent = ui.visuals().hyperlink_color;
    let fill = accent.linear_multiply(0.10);
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, accent.linear_multiply(0.35)))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            let msg = trf(
                "Large file ({total}): previewing a {window} window around the current position.",
                &[
                    ("total", &human_bytes(parsed.total_bytes)),
                    ("window", &human_bytes(markdown::PREVIEW_MAX_BYTES)),
                ],
            );
            ui.label(RichText::new(msg).size((base_size * 0.88).max(11.0)).weak());
        });
}

fn render_blocks(
    ui: &mut Ui,
    blocks: &[Block],
    ctx: &mut RenderCtx<'_>,
    internal_slug: &mut Option<String>,
    depth: usize,
) {
    for (idx, block) in blocks.iter().enumerate() {
        if idx > 0 {
            let gap = match block.kind {
                BlockKind::Heading { level: 1 | 2, .. } => ctx.base_size * 0.9,
                BlockKind::Heading { .. } => ctx.base_size * 0.65,
                BlockKind::ThematicBreak => ctx.base_size * 0.7,
                _ => ctx.base_size * 0.45,
            };
            ui.add_space(gap);
        }
        render_block(ui, block, ctx, internal_slug, depth);
    }
}

fn render_block(
    ui: &mut Ui,
    block: &Block,
    ctx: &mut RenderCtx<'_>,
    internal_slug: &mut Option<String>,
    depth: usize,
) {
    match &block.kind {
        BlockKind::Heading { level, spans, slug } => {
            let scale = match level {
                1 => 1.80,
                2 => 1.45,
                3 => 1.22,
                4 => 1.08,
                5 => 1.00,
                _ => 0.94,
            };
            let size = ctx.base_size * scale;
            let color = if *level >= 6 {
                ui.visuals().weak_text_color()
            } else {
                ui.visuals().strong_text_color()
            };
            let resp = render_inline_galley(
                ui,
                spans,
                size,
                color,
                true,
                block.range.start,
                ctx,
                internal_slug,
            );
            ctx.maybe_scroll_slug(ui, slug, resp.rect);
            ctx.maybe_scroll(ui, &block.range, resp.rect);
            if *level <= 2 {
                ui.add_space(3.0);
                let rule_color = ui.visuals().widgets.noninteractive.bg_stroke.color;
                let (rule_rect, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter().hline(
                    rule_rect.x_range(),
                    rule_rect.center().y,
                    Stroke::new(1.0, rule_color.linear_multiply(0.65)),
                );
            }
        }
        BlockKind::Paragraph(spans) => {
            let color = ui.visuals().text_color();
            let resp = render_inline_galley(
                ui,
                spans,
                ctx.base_size,
                color,
                false,
                block.range.start,
                ctx,
                internal_slug,
            );
            ctx.maybe_scroll(ui, &block.range, resp.rect);
        }
        BlockKind::CodeBlock { lang, code } => {
            let rect = render_code_block(ui, lang, code, block.range.start, ctx);
            ctx.maybe_scroll(ui, &block.range, rect);
        }
        BlockKind::BlockQuote { alert, blocks } => {
            let rect = render_blockquote(ui, *alert, blocks, ctx, internal_slug, depth);
            ctx.maybe_scroll(ui, &block.range, rect);
        }
        BlockKind::List {
            ordered,
            start,
            items,
        } => {
            render_list(ui, *ordered, *start, items, ctx, internal_slug, depth);
        }
        BlockKind::Table {
            alignments,
            header,
            rows,
        } => {
            let rect = render_table(
                ui,
                alignments,
                header,
                rows,
                block.range.start,
                ctx,
                internal_slug,
            );
            ctx.maybe_scroll(ui, &block.range, rect);
        }
        BlockKind::ThematicBreak => {
            let (rule_rect, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 8.0), Sense::hover());
            let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
            ui.painter().hline(
                rule_rect.x_range(),
                rule_rect.center().y,
                Stroke::new(1.5, stroke.color),
            );
            ctx.maybe_scroll(ui, &block.range, rule_rect);
        }
    }
}

fn render_code_block(
    ui: &mut Ui,
    lang: &str,
    code: &str,
    source_offset: u64,
    ctx: &mut RenderCtx<'_>,
) -> egui::Rect {
    let salt = ctx.next_salt();
    let code_bg = ui.visuals().code_bg_color;
    let border = ui.visuals().widgets.noninteractive.bg_stroke.color;
    let code_size = (ctx.base_size * 0.90).max(10.0);
    let hl_lang = Lang::from_fence(lang);
    let base_fg = ui.visuals().text_color();

    let resp = Frame::new()
        .fill(code_bg)
        .stroke(Stroke::new(1.0, border.linear_multiply(0.6)))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            // Top bar: language tag on the left, Copy button on the right.
            ui.horizontal(|ui| {
                if !lang.is_empty() {
                    ui.label(
                        RichText::new(lang)
                            .monospace()
                            .size((code_size * 0.85).max(10.0))
                            .weak(),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .small_button(tr("Copy"))
                        .on_hover_text(tr("Copy code block"))
                        .clicked()
                    {
                        ctx.actions.push(MdAction::CopyCode(code.to_string()));
                    }
                });
            });
            ui.add_space(4.0);

            ScrollArea::horizontal()
                .id_salt(("md_code", salt))
                .show(ui, |ui| {
                    let mut job = LayoutJob::default();
                    let font = FontId::new(code_size, FontFamily::Monospace);
                    let mut st = highlight::State::start(hl_lang, true);
                    let mut spans = Vec::new();
                    const CODE_RENDER_MAX_BYTES: usize = 64 * 1024;
                    let mut rendered_bytes = 0usize;
                    let mut cut_code = false;
                    for (line_idx, line) in code.split('\n').enumerate() {
                        if rendered_bytes + line.len() > CODE_RENDER_MAX_BYTES && line_idx > 0 {
                            cut_code = true;
                            break;
                        }
                        rendered_bytes += line.len() + 1;
                        if line_idx > 0 {
                            job.append(
                                "\n",
                                0.0,
                                TextFormat {
                                    font_id: font.clone(),
                                    color: base_fg,
                                    ..Default::default()
                                },
                            );
                        }
                        if hl_lang == Lang::Plain {
                            job.append(
                                line,
                                0.0,
                                TextFormat {
                                    font_id: font.clone(),
                                    color: base_fg,
                                    ..Default::default()
                                },
                            );
                        } else {
                            spans.clear();
                            st = highlight::spans_from(hl_lang, st, line, true, &mut spans);
                            let mut pos = 0;
                            for &(s, e, k) in &spans {
                                let s = s.min(line.len());
                                let e = e.min(line.len());
                                if s > pos {
                                    job.append(
                                        &line[pos..s],
                                        0.0,
                                        TextFormat {
                                            font_id: font.clone(),
                                            color: base_fg,
                                            ..Default::default()
                                        },
                                    );
                                }
                                if e > s {
                                    job.append(
                                        &line[s..e],
                                        0.0,
                                        TextFormat {
                                            font_id: font.clone(),
                                            color: highlight::color(k, ctx.dark),
                                            ..Default::default()
                                        },
                                    );
                                }
                                pos = pos.max(e);
                            }
                            if pos < line.len() {
                                job.append(
                                    &line[pos..],
                                    0.0,
                                    TextFormat {
                                        font_id: font.clone(),
                                        color: base_fg,
                                        ..Default::default()
                                    },
                                );
                            }
                        }
                    }
                    if cut_code {
                        job.append(
                            "\n…",
                            0.0,
                            TextFormat {
                                font_id: font,
                                color: ui.visuals().weak_text_color(),
                                ..Default::default()
                            },
                        );
                    }
                    let label = ui.add(egui::Label::new(job).selectable(true));
                    if label.double_clicked() {
                        ctx.actions.push(MdAction::JumpSource(source_offset));
                    }
                });
        })
        .response;
    resp.rect
}

fn alert_color(alert: AlertKind, dark: bool) -> Color32 {
    match (alert, dark) {
        (AlertKind::Note, true) => Color32::from_rgb(88, 166, 255),
        (AlertKind::Note, false) => Color32::from_rgb(9, 105, 218),
        (AlertKind::Tip, true) => Color32::from_rgb(63, 185, 80),
        (AlertKind::Tip, false) => Color32::from_rgb(26, 127, 55),
        (AlertKind::Important, true) => Color32::from_rgb(163, 113, 247),
        (AlertKind::Important, false) => Color32::from_rgb(130, 80, 223),
        (AlertKind::Warning, true) => Color32::from_rgb(210, 153, 34),
        (AlertKind::Warning, false) => Color32::from_rgb(154, 103, 0),
        (AlertKind::Caution, true) => Color32::from_rgb(248, 81, 73),
        (AlertKind::Caution, false) => Color32::from_rgb(207, 34, 46),
    }
}

fn render_blockquote(
    ui: &mut Ui,
    alert: Option<AlertKind>,
    blocks: &[Block],
    ctx: &mut RenderCtx<'_>,
    internal_slug: &mut Option<String>,
    depth: usize,
) -> egui::Rect {
    let bar_color = match alert {
        Some(a) => alert_color(a, ctx.dark),
        None => ui.visuals().widgets.noninteractive.bg_stroke.color,
    };
    let fill = match alert {
        Some(_) => bar_color.linear_multiply(if ctx.dark { 0.12 } else { 0.08 }),
        None => ui.visuals().faint_bg_color.linear_multiply(0.5),
    };

    let resp = Frame::new()
        .fill(fill)
        .corner_radius(CornerRadius {
            nw: 0,
            ne: 6,
            sw: 0,
            se: 6,
        })
        .inner_margin(Margin {
            left: 14,
            right: 12,
            top: 8,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if let Some(a) = alert {
                let label = match a {
                    AlertKind::Note => tr("Note"),
                    AlertKind::Tip => tr("Tip"),
                    AlertKind::Important => tr("Important"),
                    AlertKind::Warning => tr("Warning"),
                    AlertKind::Caution => tr("Caution"),
                };
                ui.label(
                    RichText::new(label)
                        .strong()
                        .color(bar_color)
                        .size(ctx.base_size * 0.96),
                );
                ui.add_space(4.0);
            }
            render_blocks(ui, blocks, ctx, internal_slug, depth + 1);
        })
        .response;

    // Draw crisp 3.5px accent bar along the left edge.
    let bar = egui::Rect::from_min_max(
        resp.rect.min,
        egui::pos2(resp.rect.left() + 3.5, resp.rect.bottom()),
    );
    ui.painter()
        .rect_filled(bar, CornerRadius::same(1), bar_color);
    resp.rect
}

fn render_list(
    ui: &mut Ui,
    ordered: bool,
    start: u64,
    items: &[ListItem],
    ctx: &mut RenderCtx<'_>,
    internal_slug: &mut Option<String>,
    depth: usize,
) {
    let bullet = match depth % 3 {
        0 => "•",
        1 => "◦",
        _ => "▪",
    };
    let indent_px = if depth == 0 { 6.0 } else { 14.0 };

    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            ui.add_space(ctx.base_size * 0.25);
        }
        let resp = ui
            .horizontal_top(|ui| {
                ui.add_space(indent_px);
                if let Some(tb) = &item.task {
                    let mut checked = tb.checked;
                    let cb =
                        ui.add_enabled(!ctx.read_only, egui::Checkbox::without_text(&mut checked));
                    if cb.changed() {
                        ctx.actions.push(MdAction::ToggleTask {
                            offset: tb.check_offset,
                            checked,
                        });
                    }
                } else {
                    let marker = if ordered {
                        format!("{}.", start + idx as u64)
                    } else {
                        bullet.to_string()
                    };
                    let marker_w = if ordered { 26.0 } else { 14.0 };
                    ui.add_sized(
                        [marker_w, ctx.base_size * 1.25],
                        egui::Label::new(
                            RichText::new(marker)
                                .size(ctx.base_size)
                                .color(ui.visuals().weak_text_color()),
                        ),
                    );
                }
                ui.vertical(|ui| {
                    render_blocks(ui, &item.blocks, ctx, internal_slug, depth + 1);
                });
            })
            .response;
        ctx.maybe_scroll(ui, &item.range, resp.rect);
    }
}

fn compute_table_col_widths(
    header: &[Vec<Inline>],
    rows: &[Vec<Vec<Inline>>],
    avail: f32,
    char_w: f32,
) -> Vec<f32> {
    let ncols = header.len().max(1);
    let pad_x = 20.0;
    let mut weights = vec![4.0f32; ncols];
    for (c, cell) in header.iter().enumerate() {
        let len = markdown::plain_text(cell).chars().count() as f32;
        weights[c] = weights[c].max(len.clamp(4.0, 48.0));
    }
    for row in rows.iter().take(64) {
        for (c, cell) in row.iter().enumerate().take(ncols) {
            let len = markdown::plain_text(cell).chars().count() as f32;
            weights[c] = weights[c].max(len.clamp(4.0, 72.0));
        }
    }
    let desired: Vec<f32> = weights
        .iter()
        .map(|&w| (w * char_w + pad_x).clamp(80.0, 480.0))
        .collect();
    let total_desired: f32 = desired.iter().sum();
    let target = avail.max(ncols as f32 * 96.0);
    if total_desired <= target {
        desired
    } else {
        // Scale proportionally to fit available width while keeping columns readable.
        let min_w = 96.0f32;
        let sum_w: f32 = weights.iter().sum::<f32>().max(1.0);
        weights
            .iter()
            .map(|&w| ((w / sum_w) * target).max(min_w).floor())
            .collect()
    }
}

fn render_table(
    ui: &mut Ui,
    alignments: &[ColAlign],
    header: &[Vec<Inline>],
    rows: &[Vec<Vec<Inline>>],
    source_offset: u64,
    ctx: &mut RenderCtx<'_>,
    internal_slug: &mut Option<String>,
) -> egui::Rect {
    let salt = ctx.next_salt();
    let border = ui.visuals().widgets.noninteractive.bg_stroke.color;
    let header_bg = ui.visuals().faint_bg_color;
    let zebra_bg = ui.visuals().faint_bg_color.linear_multiply(0.45);
    let text_color = ui.visuals().text_color();
    let strong_color = ui.visuals().strong_text_color();
    let cell_size = ctx.base_size * 0.93;
    let avail = ui.available_width().max(200.0);
    let col_widths = compute_table_col_widths(header, rows, avail - 4.0, cell_size * 0.56);
    let table_w: f32 = col_widths.iter().sum();

    let resp = ScrollArea::horizontal()
        .id_salt(("md_table", salt))
        .show(ui, |ui| {
            Frame::new()
                .stroke(Stroke::new(1.0, border.linear_multiply(0.7)))
                .corner_radius(CornerRadius::same(4))
                .show(ui, |ui| {
                    ui.set_width(table_w);
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    render_table_row(
                        ui,
                        header,
                        alignments,
                        &col_widths,
                        header_bg,
                        border,
                        strong_color,
                        cell_size,
                        true,
                        source_offset,
                        ctx,
                        internal_slug,
                    );
                    let clip = ui.clip_rect();
                    let cull_rows = rows.len() > 40;
                    for (r_idx, row) in rows.iter().enumerate() {
                        if cull_rows {
                            let est_lines = row
                                .iter()
                                .enumerate()
                                .map(|(c, cell)| {
                                    let w = col_widths.get(c).copied().unwrap_or(120.0);
                                    let cpl = ((w - 20.0) / (cell_size * 0.56)).max(8.0);
                                    let chars = markdown::plain_text(cell).chars().count() as f32;
                                    (chars / cpl).ceil().max(1.0)
                                })
                                .fold(1.0f32, f32::max);
                            let est_h = est_lines * cell_size * 1.35 + 12.0;
                            let y = ui.cursor().top();
                            if y + est_h < clip.min.y - 240.0 || y > clip.max.y + 240.0 {
                                ui.allocate_space(Vec2::new(table_w, est_h));
                                continue;
                            }
                        }
                        let bg = if r_idx % 2 == 1 {
                            zebra_bg
                        } else {
                            Color32::TRANSPARENT
                        };
                        render_table_row(
                            ui,
                            row,
                            alignments,
                            &col_widths,
                            bg,
                            border,
                            text_color,
                            cell_size,
                            false,
                            source_offset,
                            ctx,
                            internal_slug,
                        );
                    }
                });
        });
    resp.inner_rect
}

#[allow(clippy::too_many_arguments)]
fn render_table_row(
    ui: &mut Ui,
    cells: &[Vec<Inline>],
    alignments: &[ColAlign],
    col_widths: &[f32],
    fill: Color32,
    border: Color32,
    color: Color32,
    size: f32,
    bold: bool,
    source_offset: u64,
    ctx: &mut RenderCtx<'_>,
    internal_slug: &mut Option<String>,
) {
    let pad_x = 10.0;
    let pad_y = 6.0;
    let total_w: f32 = col_widths.iter().sum();

    // Lay out every cell's galley up front so all columns share the exact same row height.
    let mut laid: Vec<(Arc<egui::Galley>, Vec<HitLink>)> = Vec::with_capacity(col_widths.len());
    let mut row_h = size * 1.35 + pad_y * 2.0;
    for (c, &w) in col_widths.iter().enumerate() {
        let spans = cells.get(c).map(Vec::as_slice).unwrap_or(&[]);
        let (galley, links) = build_inline_galley(
            ui,
            spans,
            size,
            color,
            bold,
            (w - pad_x * 2.0).max(24.0),
            ctx.dark,
        );
        row_h = row_h.max(galley.size().y + pad_y * 2.0);
        laid.push((galley, links));
    }

    let (row_rect, _) = ui.allocate_exact_size(Vec2::new(total_w, row_h), Sense::hover());
    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(row_rect, CornerRadius::ZERO, fill);
    }

    let mut x = row_rect.left();
    for (c, ((galley, links), &w)) in laid.into_iter().zip(col_widths.iter()).enumerate() {
        let cell_rect =
            egui::Rect::from_min_size(egui::pos2(x, row_rect.top()), Vec2::new(w, row_h));
        let align = alignments.get(c).copied().unwrap_or(ColAlign::Left);
        let gx = match align {
            ColAlign::Left => cell_rect.left() + pad_x,
            ColAlign::Center => {
                (cell_rect.center().x - galley.size().x * 0.5).max(cell_rect.left() + pad_x)
            }
            ColAlign::Right => {
                (cell_rect.right() - pad_x - galley.size().x).max(cell_rect.left() + pad_x)
            }
        };
        let text_pos = egui::pos2(gx, cell_rect.top() + pad_y);
        let cell_resp = ui.interact(
            cell_rect,
            ui.id().with(("md_cell", ctx.next_salt())),
            Sense::click(),
        );
        ui.painter().galley(text_pos, Arc::clone(&galley), color);
        interact_inline_galley(
            ui,
            &galley,
            &links,
            text_pos,
            cell_resp,
            source_offset,
            ctx,
            internal_slug,
        );
        if c > 0 {
            ui.painter().vline(
                x,
                row_rect.y_range(),
                Stroke::new(0.5, border.linear_multiply(0.5)),
            );
        }
        x += w;
    }
    ui.painter().hline(
        row_rect.x_range(),
        row_rect.bottom(),
        Stroke::new(
            if bold { 1.0 } else { 0.5 },
            border.linear_multiply(if bold { 0.8 } else { 0.5 }),
        ),
    );
}

#[derive(Clone, Copy)]
struct InlineStyle {
    size: f32,
    color: Color32,
    link_color: Color32,
    code_bg: Color32,
    code_color: Color32,
    bold: bool,
    italic: bool,
    strike: bool,
    in_link: bool,
}

fn build_inline_galley(
    ui: &mut Ui,
    spans: &[Inline],
    size: f32,
    color: Color32,
    bold: bool,
    max_width: f32,
    dark: bool,
) -> (Arc<egui::Galley>, Vec<HitLink>) {
    let mut job = LayoutJob::default();
    job.wrap.max_width = max_width.max(40.0);
    let mut links = Vec::new();
    let style = InlineStyle {
        size,
        color,
        link_color: ui.visuals().hyperlink_color,
        code_bg: ui.visuals().code_bg_color,
        code_color: if dark {
            Color32::from_rgb(235, 195, 130)
        } else {
            Color32::from_rgb(145, 55, 25)
        },
        bold,
        italic: false,
        strike: false,
        in_link: false,
    };
    append_inlines(&mut job, &mut links, spans, style);
    if job.text.is_empty() {
        job.append(
            " ",
            0.0,
            TextFormat {
                font_id: FontId::new(size, FontFamily::Proportional),
                color,
                ..Default::default()
            },
        );
    }
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    (galley, links)
}

#[allow(clippy::too_many_arguments)]
fn interact_inline_galley(
    ui: &Ui,
    galley: &egui::Galley,
    links: &[HitLink],
    text_pos: egui::Pos2,
    resp: egui::Response,
    source_offset: u64,
    ctx: &mut RenderCtx<'_>,
    internal_slug: &mut Option<String>,
) -> egui::Response {
    let mut hovered_link: Option<&HitLink> = None;
    if !links.is_empty() {
        if let Some(pointer) = resp.hover_pos() {
            let local = pointer - text_pos;
            let cursor = galley.cursor_from_pos(local);
            let char_idx: usize = cursor.index.into();
            let byte_idx = char_to_byte_index(galley.text(), char_idx);
            hovered_link = links
                .iter()
                .find(|l| l.byte_range.start <= byte_idx && byte_idx < l.byte_range.end);
        }
    }

    if let Some(link) = hovered_link {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        let tip = if link.title.is_empty() {
            link.url.clone()
        } else {
            format!("{}\n{}", link.title, link.url)
        };
        let resp = resp.on_hover_text(tip);
        if resp.clicked() {
            handle_link_click(&link.url, ctx.actions, internal_slug);
        }
        return resp;
    }

    if resp.double_clicked() {
        ctx.actions.push(MdAction::JumpSource(source_offset));
    }
    resp
}

#[allow(clippy::too_many_arguments)]
fn render_inline_galley(
    ui: &mut Ui,
    spans: &[Inline],
    size: f32,
    color: Color32,
    bold: bool,
    source_offset: u64,
    ctx: &mut RenderCtx<'_>,
    internal_slug: &mut Option<String>,
) -> egui::Response {
    let (galley, links) = build_inline_galley(
        ui,
        spans,
        size,
        color,
        bold,
        ui.available_width().max(80.0),
        ctx.dark,
    );
    let (rect, resp) = ui.allocate_exact_size(galley.size(), Sense::click());
    ui.painter().galley(rect.min, Arc::clone(&galley), color);
    interact_inline_galley(
        ui,
        &galley,
        &links,
        rect.min,
        resp,
        source_offset,
        ctx,
        internal_slug,
    )
}

fn char_to_byte_index(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

fn handle_link_click(url: &str, actions: &mut Vec<MdAction>, internal_slug: &mut Option<String>) {
    let trimmed = url.trim();
    if let Some(anchor) = trimmed.strip_prefix('#') {
        if !anchor.is_empty() {
            *internal_slug = Some(anchor.to_string());
        }
        return;
    }
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("mailto:")
    {
        actions.push(MdAction::OpenUrl(trimmed.to_string()));
        return;
    }
    if !trimmed.is_empty() {
        actions.push(MdAction::OpenLocalFile(trimmed.to_string()));
    }
}

fn append_inlines(
    job: &mut LayoutJob,
    links: &mut Vec<HitLink>,
    spans: &[Inline],
    style: InlineStyle,
) {
    for span in spans {
        match span {
            Inline::Text(t) => {
                let mut fmt = make_text_format(style, false);
                if style.bold {
                    // egui's default proportional font uses stronger contrast / slight size
                    // emphasis; emulate bold cleanly while keeping baseline crisp.
                    fmt.color = if style.in_link {
                        style.link_color
                    } else {
                        brighten_for_bold(style.color)
                    };
                }
                job.append(t, 0.0, fmt);
            }
            Inline::Strong(inner) => {
                let mut s = style;
                s.bold = true;
                append_inlines(job, links, inner, s);
            }
            Inline::Emphasis(inner) => {
                let mut s = style;
                s.italic = true;
                append_inlines(job, links, inner, s);
            }
            Inline::Strike(inner) => {
                let mut s = style;
                s.strike = true;
                append_inlines(job, links, inner, s);
            }
            Inline::Code(code) => {
                let fmt = make_text_format(style, true);
                job.append(&format!(" {code} "), 0.0, fmt);
            }
            Inline::Link { label, url, title } => {
                let start = job.text.len();
                let mut s = style;
                s.in_link = true;
                s.color = style.link_color;
                append_inlines(job, links, label, s);
                let end = job.text.len();
                if end > start {
                    links.push(HitLink {
                        byte_range: start..end,
                        url: url.clone(),
                        title: title.clone(),
                    });
                }
            }
            Inline::Image { alt, url, title } => {
                let start = job.text.len();
                let label = if alt.is_empty() {
                    format!("[IMG: {url}]")
                } else {
                    format!("[IMG: {alt}]")
                };
                let mut fmt = make_text_format(style, true);
                fmt.color = style.link_color;
                job.append(&label, 0.0, fmt);
                let end = job.text.len();
                if !url.is_empty() && end > start {
                    links.push(HitLink {
                        byte_range: start..end,
                        url: url.clone(),
                        title: title.clone(),
                    });
                }
            }
            Inline::LineBreak => {
                job.append("\n", 0.0, make_text_format(style, false));
            }
        }
    }
}

fn make_text_format(style: InlineStyle, is_code: bool) -> TextFormat {
    let color = if style.in_link {
        style.link_color
    } else if is_code {
        style.code_color
    } else {
        style.color
    };
    let mut fmt = TextFormat {
        font_id: FontId::new(
            if is_code {
                (style.size * 0.90).max(10.0)
            } else {
                style.size
            },
            if is_code {
                FontFamily::Monospace
            } else {
                FontFamily::Proportional
            },
        ),
        color,
        italics: style.italic,
        background: if is_code {
            style.code_bg
        } else {
            Color32::TRANSPARENT
        },
        underline: if style.in_link {
            Stroke::new(1.0, style.link_color)
        } else {
            Stroke::NONE
        },
        strikethrough: if style.strike {
            Stroke::new(1.2, color)
        } else {
            Stroke::NONE
        },
        ..Default::default()
    };
    // Subtle extra stroke/weight distinction for bold when rendering proportional text.
    if style.bold && !is_code {
        fmt.font_id.size = style.size * 1.03;
    }
    fmt
}

fn brighten_for_bold(c: Color32) -> Color32 {
    // Increase contrast gently: brighten on dark themes, darken on light themes.
    let lum = 0.299 * c.r() as f32 + 0.587 * c.g() as f32 + 0.114 * c.b() as f32;
    if lum > 128.0 {
        Color32::from_rgba_unmultiplied(
            c.r().saturating_add(32),
            c.g().saturating_add(32),
            c.b().saturating_add(32),
            c.a(),
        )
    } else {
        Color32::from_rgba_unmultiplied(
            c.r().saturating_sub(32),
            c.g().saturating_sub(32),
            c.b().saturating_sub(32),
            c.a(),
        )
    }
}
