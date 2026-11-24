//! Multi-page Overview Zoom and unified `Ctrl + wheel` magnification for the writer.
//!
//! A single `Ctrl + wheel` gesture spans magnification on a single page (`page_zoom > 1.0`),
//! a detent stop at normal single-page view (`1.0`), and five overview levels:
//! `4×2 → 4×4 → 6×6 → 8×8 → Whole Document`.
//!
//! - Zooming out selects the page where the user started (`origin_page`).
//! - Zooming in follows the page under the cursor (snapping to the nearest cell in gutters).
//! - Single-clicking any page in overview jumps straight to that page at normal view,
//!   leaving the text caret untouched until clicked; pressing `Space` returns to the caret.
//! - Chapter titles are rendered as perceptible UI-scale overlays across all scales.

use std::time::Duration;

use docwrite_typeset::{Document, Face};
use liminalkit_raster::{Painter, Rect};
use liminalkit_shell::scroll::Zoom;

use crate::Editor;
use crate::commands::PageSlot;

/// Minimum single-page magnification (normal fit).
pub const MIN_PAGE_ZOOM: f32 = 1.0;
/// Maximum single-page magnification.
pub const MAX_PAGE_ZOOM: f32 = 3.0;
/// Per-notch magnification factor at normal single-page view.
const MAGNIFY_STEP: f32 = 1.15;
/// Pause after which fractional zoom carry resets.
const DETENT_RESET_GAP: Duration = Duration::from_millis(350);
/// Physical pixel threshold for one discrete overview step on pixel-delta touchpads.
const PIXELS_PER_ZOOM_STEP: f64 = 80.0;

/// Micro-thumbnail dimensions (width × height) for Tier C whole-document rendering.
const MICRO_W: usize = 24;
const MICRO_H: usize = 36;

/// Discrete overview zoom levels (L0..L5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum OverviewLevel {
    /// L0: normal 1-page (or spread) editing view, optionally magnified via `page_zoom`.
    #[default]
    Normal,
    /// L1: 4 columns × 2 rows (8 pages visible).
    Grid4x2,
    /// L2: 4 columns × 4 rows (16 pages visible).
    Grid4x4,
    /// L3: 6 columns × 6 rows (36 pages visible).
    Grid6x6,
    /// L4: 8 columns × 8 rows (64 pages visible).
    Grid8x8,
    /// L5: entire document fitted into the viewport (suited for 500+ pages).
    WholeDocument,
}

impl OverviewLevel {
    /// Fixed `(cols, rows)` for L1–L4, or `None` for `Normal` and `WholeDocument`.
    pub const fn fixed_grid(self) -> Option<(u32, u32)> {
        match self {
            Self::Grid4x2 => Some((4, 2)),
            Self::Grid4x4 => Some((4, 4)),
            Self::Grid6x6 => Some((6, 6)),
            Self::Grid8x8 => Some((8, 8)),
            Self::Normal | Self::WholeDocument => None,
        }
    }

    /// Capacity of a fixed grid level.
    pub const fn capacity(self) -> Option<u32> {
        match self.fixed_grid() {
            Some((c, r)) => Some(c * r),
            None => None,
        }
    }

    /// Step one level further out for a document of `page_count` pages.
    ///
    /// If the next grid already holds the whole document, jumps straight to
    /// [`Self::WholeDocument`] so there are no dead clicks on short documents.
    pub fn zoom_out(self, page_count: u32) -> Self {
        let next = match self {
            Self::Normal => Self::Grid4x2,
            Self::Grid4x2 => Self::Grid4x4,
            Self::Grid4x4 => Self::Grid6x6,
            Self::Grid6x6 => Self::Grid8x8,
            Self::Grid8x8 | Self::WholeDocument => Self::WholeDocument,
        };
        if next
            .capacity()
            .is_some_and(|cap| page_count <= cap && self != Self::Normal)
        {
            Self::WholeDocument
        } else if self == Self::Normal && page_count <= 1 {
            Self::Normal
        } else {
            next
        }
    }

    /// Step one level closer in for a document of `page_count` pages.
    pub fn zoom_in(self, page_count: u32) -> Self {
        match self {
            Self::Normal => Self::Normal,
            Self::Grid4x2 => Self::Normal,
            Self::Grid4x4 => Self::Grid4x2,
            Self::Grid6x6 => Self::Grid4x4,
            Self::Grid8x8 => Self::Grid6x6,
            Self::WholeDocument => {
                // Return to the largest fixed grid that is strictly smaller than the whole document,
                // or Grid4x2 for short documents.
                for candidate in [Self::Grid8x8, Self::Grid6x6, Self::Grid4x4, Self::Grid4x2] {
                    if candidate.capacity().is_some_and(|cap| cap < page_count) {
                        return candidate;
                    }
                }
                Self::Grid4x2
            }
        }
    }

    /// Short human-readable label for the status/HUD pill.
    pub fn label(self, page_count: u32) -> String {
        match self {
            Self::Normal => "1 Page".into(),
            Self::Grid4x2 => "4×2".into(),
            Self::Grid4x4 => "4×4".into(),
            Self::Grid6x6 => "6×6".into(),
            Self::Grid8x8 => "8×8".into(),
            Self::WholeDocument => format!("All {page_count} pp."),
        }
    }
}

/// Accumulates lossless fractional wheel or touchpad zoom samples into discrete detent steps.
#[derive(Clone, Copy, Debug, Default)]
pub struct ZoomDetent {
    carry: f64,
    last_at: Option<Duration>,
}

impl ZoomDetent {
    /// Feed a `liminalkit` [`Zoom`] sample at timestamp `at` and display scale `ui_scale`.
    ///
    /// Returns whole detent steps: positive = zoom in (wheel away), negative = zoom out (wheel toward).
    pub fn push(&mut self, zoom: Zoom, at: Duration, ui_scale: f32) -> i32 {
        let delta = if let Some(notches) = zoom.notches {
            notches
        } else if let Some(pixels) = zoom.pixels {
            pixels / (PIXELS_PER_ZOOM_STEP * f64::from(ui_scale.max(0.5)))
        } else {
            return 0;
        };
        if !delta.is_finite() || delta == 0.0 {
            return 0;
        }
        if let Some(prev) = self.last_at {
            if at.saturating_sub(prev) > DETENT_RESET_GAP {
                self.carry = 0.0;
            }
        }
        if (self.carry > 0.0 && delta < 0.0) || (self.carry < 0.0 && delta > 0.0) {
            self.carry = 0.0;
        }
        self.last_at = Some(at);
        self.carry += delta;
        let steps = self.carry.trunc() as i32;
        self.carry -= f64::from(steps);
        steps
    }

    /// Forget any partial carry (on focus loss, modifier release, or reset).
    pub fn reset(&mut self) {
        self.carry = 0.0;
        self.last_at = None;
    }
}

/// Computed grid geometry for one overview frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverviewGridLayout {
    pub cols: u32,
    pub visible_rows: u32,
    pub total_rows: u32,
    pub page_w: i32,
    pub page_h: i32,
    pub gap: i32,
    pub row_pitch: i32,
    pub content_left: i32,
    pub content_w: i32,
    pub top: i32,
    pub height: i32,
    pub row_left: i32,
    pub scale: f32,
}

impl OverviewGridLayout {
    /// Compute the grid geometry for `level` over `page_count` pages inside the content rect.
    #[allow(clippy::too_many_arguments)]
    pub fn compute(
        level: OverviewLevel,
        page_count: u32,
        content_left: i32,
        top: i32,
        content_w: i32,
        height: i32,
        trim_w: f32,
        trim_h: f32,
        ui_scale: f32,
    ) -> Self {
        let page_count = page_count.max(1);
        let content_w = content_w.max(1);
        let height = height.max(1);
        let trim_w = trim_w.max(1.0);
        let trim_h = trim_h.max(1.0);
        let aspect = trim_w / trim_h;

        let gap = match level {
            OverviewLevel::Normal | OverviewLevel::Grid4x2 => {
                (10.0 * ui_scale).round().max(4.0) as i32
            }
            OverviewLevel::Grid4x4 => (7.0 * ui_scale).round().max(3.0) as i32,
            OverviewLevel::Grid6x6 => (4.0 * ui_scale).round().max(2.0) as i32,
            OverviewLevel::Grid8x8 => (3.0 * ui_scale).round().max(2.0) as i32,
            OverviewLevel::WholeDocument => {
                if page_count > 300 {
                    (1.5 * ui_scale).round().max(1.0) as i32
                } else {
                    (2.5 * ui_scale).round().max(1.0) as i32
                }
            }
        };

        let (cols, visible_rows) = match level.fixed_grid() {
            Some((c, r)) => (c, r),
            None => solve_whole_document_grid(page_count, content_w, height, aspect, gap),
        };

        let total_rows = page_count.div_ceil(cols).max(1);
        let avail_w = (content_w - (cols as i32 + 1) * gap).max(1);
        let avail_h = (height - (visible_rows as i32 + 1) * gap).max(1);
        let cell_w = (avail_w / cols as i32).max(1);
        let cell_h = (avail_h / visible_rows as i32).max(1);

        let scale = (cell_w as f32 / trim_w)
            .min(cell_h as f32 / trim_h)
            .max(0.005);
        let page_w = (trim_w * scale).floor().max(2.0) as i32;
        let page_h = (trim_h * scale).floor().max(2.0) as i32;
        let row_pitch = (page_h + gap).max(1);
        let row_w = cols as i32 * page_w + (cols as i32 - 1) * gap;
        let row_left = content_left + ((content_w - row_w) / 2).max(0);

        Self {
            cols,
            visible_rows,
            total_rows,
            page_w,
            page_h,
            gap,
            row_pitch,
            content_left,
            content_w,
            top,
            height,
            row_left,
            scale,
        }
    }

    /// Maximum `scroll_row` value (0.0 when everything fits on screen).
    pub fn max_scroll_row(&self) -> f64 {
        let total_h = f64::from(self.total_rows as i32 * self.row_pitch + self.gap);
        let excess = (total_h - f64::from(self.height)).max(0.0);
        excess / f64::from(self.row_pitch)
    }

    /// Top Y offset for row 0 when scrolled by `scroll_row` rows.
    ///
    /// When the entire grid is shorter than the viewport, vertically centers it.
    pub fn origin_y(&self, scroll_row: f64) -> i32 {
        let total_h = self.total_rows as i32 * self.row_pitch + self.gap;
        if total_h < self.height {
            self.top + (self.height - total_h) / 2 + self.gap
        } else {
            self.top + self.gap - (scroll_row * f64::from(self.row_pitch)).round() as i32
        }
    }

    /// Compute `scroll_row` that places 1-based `page`'s center at `anchor_y` (in window pixels).
    pub fn scroll_row_for_anchor(&self, page: u32, anchor_y: f32) -> f64 {
        let max_scroll = self.max_scroll_row();
        if max_scroll <= 0.0 {
            return 0.0;
        }
        let row = page.saturating_sub(1) / self.cols;
        let page_center_from_top = f64::from(row) * f64::from(self.row_pitch)
            + f64::from(self.page_h) * 0.5
            + f64::from(self.gap);
        let desired_from_top = f64::from(anchor_y) - f64::from(self.top);
        let scroll_px = page_center_from_top - desired_from_top;
        (scroll_px / f64::from(self.row_pitch)).clamp(0.0, max_scroll)
    }

    /// Build all visible [`PageSlot`]s for `scroll_row`.
    pub fn visible_slots(&self, page_count: u32, scroll_row: f64) -> Vec<PageSlot> {
        let scroll_row = scroll_row.clamp(0.0, self.max_scroll_row());
        let origin_y = self.origin_y(scroll_row);
        let mut slots = Vec::with_capacity((self.cols * (self.visible_rows + 2)) as usize);
        let first_row = ((self.top - origin_y - self.page_h) / self.row_pitch).max(0) as u32;
        let last_row = (((self.top + self.height - origin_y) / self.row_pitch) + 1)
            .max(0)
            .min(self.total_rows as i32) as u32;

        for row in first_row..last_row {
            let y = origin_y + row as i32 * self.row_pitch;
            if y + self.page_h <= self.top || y >= self.top + self.height {
                continue;
            }
            for col in 0..self.cols {
                let page = row * self.cols + col + 1;
                if page > page_count {
                    break;
                }
                let x = self.row_left + col as i32 * (self.page_w + self.gap);
                slots.push(PageSlot {
                    page,
                    left: x,
                    top: y,
                    width: self.page_w,
                    height: self.page_h,
                    scale: self.scale,
                });
            }
        }
        slots
    }
}

/// Solve `(cols, rows)` for [`OverviewLevel::WholeDocument`] so every page fits with maximal area.
fn solve_whole_document_grid(
    page_count: u32,
    content_w: i32,
    height: i32,
    aspect: f32,
    gap: i32,
) -> (u32, u32) {
    let n = page_count.max(1) as f64;
    let w = f64::from(content_w.max(1));
    let h = f64::from(height.max(1));
    let a = f64::from(aspect.max(0.1));
    let approx = (n * (w / h) / a).sqrt().ceil().max(1.0) as u32;

    let min_c = approx.saturating_sub(2).max(1);
    let max_c = (approx + 3).min(page_count.max(1));
    let mut best = (
        approx.min(page_count.max(1)),
        page_count.div_ceil(approx.max(1)).max(1),
    );
    let mut best_scale = -1.0_f64;

    for cols in min_c..=max_c {
        let rows = page_count.div_ceil(cols).max(1);
        let cw = (w - f64::from(cols + 1) * f64::from(gap)) / f64::from(cols);
        let ch = (h - f64::from(rows + 1) * f64::from(gap)) / f64::from(rows);
        if cw <= 0.0 || ch <= 0.0 {
            continue;
        }
        let scale = (cw / a).min(ch);
        if scale > best_scale {
            best_scale = scale;
            best = (cols, rows);
        }
    }
    best
}

/// Hit-test `(x, y)` against `slots`, falling back to the nearest cell center if inside the canvas.
pub fn hit_test_or_nearest(slots: &[PageSlot], x: f32, y: f32) -> Option<u32> {
    if let Some(exact) = slots.iter().find(|s| {
        x >= s.left as f32
            && x < (s.left + s.width) as f32
            && y >= s.top as f32
            && y < (s.top + s.height) as f32
    }) {
        return Some(exact.page);
    }
    slots
        .iter()
        .min_by(|a, b| {
            let da = dist_sq_to_center(a, x, y);
            let db = dist_sq_to_center(b, x, y);
            da.total_cmp(&db)
        })
        .map(|s| s.page)
}

/// Exact hit-test against `slots` (no gutter snapping, used for hover/click).
pub fn hit_test_exact(slots: &[PageSlot], x: f32, y: f32) -> Option<u32> {
    slots
        .iter()
        .find(|s| {
            x >= s.left as f32
                && x < (s.left + s.width) as f32
                && y >= s.top as f32
                && y < (s.top + s.height) as f32
        })
        .map(|s| s.page)
}

fn dist_sq_to_center(slot: &PageSlot, x: f32, y: f32) -> f32 {
    let cx = slot.left as f32 + slot.width as f32 * 0.5;
    let cy = slot.top as f32 + slot.height as f32 * 0.5;
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy
}

/// Anchor request resolved during the next overview layout pass.
#[derive(Clone, Copy, Debug)]
pub struct ZoomAnchor {
    pub page: u32,
    pub screen_y: f32,
}

/// One chapter opening extracted from `Document::contents()`.
#[derive(Clone, Debug)]
pub struct ChapterStart {
    pub page: u32,
    pub title: String,
    pub index: usize,
}

/// Cached chapter openings for fast per-page lookup in overview rendering.
#[derive(Clone, Debug, Default)]
pub struct ChapterIndex {
    generation: u64,
    starts: Vec<ChapterStart>,
}

impl ChapterIndex {
    pub fn ensure(&mut self, generation: u64, document: &Document) {
        if self.generation == generation && generation != 0 {
            return;
        }
        self.generation = generation;
        self.starts.clear();
        for (title, page) in document.contents() {
            if title.trim().is_empty() {
                continue;
            }
            // Keep the first heading if two headings land on the same page.
            if self.starts.last().is_some_and(|prev| prev.page == page) {
                continue;
            }
            let index = self.starts.len();
            self.starts.push(ChapterStart { page, title, index });
        }
    }

    /// Chapter starting on `page`, if any.
    pub fn start_on_page(&self, page: u32) -> Option<&ChapterStart> {
        self.starts
            .binary_search_by_key(&page, |c| c.page)
            .ok()
            .map(|i| &self.starts[i])
    }

    /// The chapter that contains `page` (latest chapter with `start.page <= page`).
    pub fn chapter_of_page(&self, page: u32) -> Option<&ChapterStart> {
        let pos = self.starts.partition_point(|c| c.page <= page);
        pos.checked_sub(1).map(|i| &self.starts[i])
    }
}

/// Compact 24×36 alpha density thumbnail for a single page (Tier C whole-document view).
#[derive(Clone, Debug)]
pub struct PageMicroThumb {
    /// Row-major `MICRO_W * MICRO_H` ink coverage bytes (`0..=255`).
    pub alpha: Vec<u8>,
}

impl PageMicroThumb {
    fn rasterize(document: &Document, page: u32) -> Self {
        let mut alpha = vec![0u8; MICRO_W * MICRO_H];
        let geom = document.geometry();
        let pw = geom.page_width.max(1.0);
        let ph = geom.page_height.max(1.0);
        let body_em = geom.font_size.max(1.0);
        let inset = document.page_content_inset(page);
        let lines = document.page_painted_lines(page);
        for line in &lines {
            let line_w: f32 = line.glyphs.iter().map(|g| g.x_advance).sum();
            if line_w <= 0.1 {
                continue;
            }
            let x0 = (((inset + line.indent) / pw) * MICRO_W as f32)
                .floor()
                .clamp(0.0, (MICRO_W - 1) as f32) as usize;
            let x1 = (((inset + line.indent + line_w) / pw) * MICRO_W as f32)
                .ceil()
                .clamp((x0 + 1) as f32, MICRO_W as f32) as usize;
            let y_top = (((line.baseline - line.em * 0.75) / ph) * MICRO_H as f32)
                .floor()
                .clamp(0.0, (MICRO_H - 1) as f32) as usize;
            let y_bot = (((line.baseline + line.em * 0.15) / ph) * MICRO_H as f32)
                .ceil()
                .clamp((y_top + 1) as f32, MICRO_H as f32) as usize;
            let strength: u8 = if line.em > body_em * 1.18 { 215 } else { 130 };
            for y in y_top..y_bot {
                let row = &mut alpha[y * MICRO_W..(y + 1) * MICRO_W];
                for cell in &mut row[x0..x1] {
                    *cell = (*cell).max(strength);
                }
            }
        }
        Self { alpha }
    }
}

/// Complete overview zoom state owned by [`Editor`].
#[derive(Clone, Debug, Default)]
pub struct OverviewState {
    pub level: OverviewLevel,
    /// 1-based page where the user started zooming out from L0.
    pub origin_page: u32,
    /// 1-based currently selected page in the overview.
    pub selected_page: u32,
    /// 1-based page currently under the pointer.
    pub hovered_page: Option<u32>,
    /// Scroll offset in overview grid rows.
    pub scroll_row: f64,
    /// Pending cursor/center anchor resolved on the next layout pass.
    pub pending_anchor: Option<ZoomAnchor>,
    pub detent: ZoomDetent,
    /// Last painted grid geometry for hit-testing and scrolling.
    pub last_grid: Option<OverviewGridLayout>,
    pub chapters: ChapterIndex,
    micro_thumbs: Vec<PageMicroThumb>,
    micro_thumbs_generation: u64,
}

impl OverviewState {
    pub fn is_active(&self) -> bool {
        self.level != OverviewLevel::Normal
    }

    pub fn ensure_micro_thumbs(&mut self, generation: u64, document: &Document) {
        let count = document.page_count() as usize;
        if self.micro_thumbs_generation == generation && self.micro_thumbs.len() == count {
            return;
        }
        self.micro_thumbs_generation = generation;
        self.micro_thumbs.clear();
        self.micro_thumbs.reserve(count);
        for page in 1..=document.page_count() {
            self.micro_thumbs
                .push(PageMicroThumb::rasterize(document, page));
        }
    }
}

/// Blend two `0x00RRGGBB` colors by `alpha` in `0..=255`.
fn blend_rgb(bg: u32, fg: u32, alpha: u8) -> u32 {
    let a = u32::from(alpha);
    let inv = 255 - a;
    let r = (((bg >> 16) & 0xFF) * inv + ((fg >> 16) & 0xFF) * a) / 255;
    let g = (((bg >> 8) & 0xFF) * inv + ((fg >> 8) & 0xFF) * a) / 255;
    let b = ((bg & 0xFF) * inv + (fg & 0xFF) * a) / 255;
    (r << 16) | (g << 8) | b
}

/// Draw a `thickness`-px rectangle outline inside `rect`.
fn stroke_rect(painter: &mut Painter<'_>, rect: Rect, thickness: i32, color: u32) {
    let t = thickness.max(1);
    painter.fill_rect(Rect::new(rect.x, rect.y, rect.w, t.min(rect.h)), color);
    painter.fill_rect(
        Rect::new(
            rect.x,
            rect.y + rect.h - t.min(rect.h),
            rect.w,
            t.min(rect.h),
        ),
        color,
    );
    painter.fill_rect(Rect::new(rect.x, rect.y, t.min(rect.w), rect.h), color);
    painter.fill_rect(
        Rect::new(
            rect.x + rect.w - t.min(rect.w),
            rect.y,
            t.min(rect.w),
            rect.h,
        ),
        color,
    );
}

impl Editor {
    /// Current overview zoom level.
    pub fn overview_level(&self) -> OverviewLevel {
        self.overview.level
    }

    /// Whether the editor is currently in a multi-page overview grid (`L1..L5`).
    pub fn in_overview(&self) -> bool {
        self.overview.is_active()
    }

    /// Current single-page magnification factor (`1.0` = normal fit, up to `3.0`).
    pub fn page_zoom(&self) -> f32 {
        self.page_zoom
    }

    /// The 1-based page selected in overview mode, if active.
    pub fn overview_selected_page(&self) -> Option<u32> {
        self.overview
            .is_active()
            .then_some(self.overview.selected_page)
    }

    /// The 1-based origin page captured when zooming out, if overview is active.
    pub fn overview_origin_page(&self) -> Option<u32> {
        self.overview
            .is_active()
            .then_some(self.overview.origin_page)
    }

    /// Whether the viewport is detached from the caret (after jumping via overview without clicking).
    pub fn is_detached_from_caret(&self) -> bool {
        self.detached_from_caret
    }

    /// Return the viewport to the text caret's position (exiting overview if active).
    ///
    /// Bound to `Space` in overview mode and while detached from the caret.
    pub fn return_to_caret(&mut self) {
        self.overview.level = OverviewLevel::Normal;
        self.overview.pending_anchor = None;
        self.overview.hovered_page = None;
        self.overview.detent.reset();
        self.detached_from_caret = false;
        self.follow_caret = true;
        self.refresh_layout();
    }

    /// Exit overview back to the origin page (or reset single-page magnification to `1.0`).
    pub fn reset_zoom_or_exit_overview(&mut self) -> bool {
        if self.overview.is_active() {
            let origin = self.overview.origin_page.max(1);
            self.overview.level = OverviewLevel::Normal;
            self.overview.pending_anchor = None;
            self.overview.hovered_page = None;
            self.overview.detent.reset();
            self.page_zoom = MIN_PAGE_ZOOM;
            self.pager.jump_to(origin.saturating_sub(1));
            self.detached_from_caret = self.caret_page() != Some(origin);
            return true;
        }
        if (self.page_zoom - MIN_PAGE_ZOOM).abs() > 1e-4 {
            self.page_zoom = MIN_PAGE_ZOOM;
            self.overview.detent.reset();
            return true;
        }
        false
    }

    /// Handle `Ctrl + wheel` zoom input from `liminalkit`'s [`WheelInterpreter`].
    pub(crate) fn zoom_wheel(&mut self, zoom: Zoom, at: Duration) {
        self.refresh_layout();
        let page_count = self
            .document
            .as_ref()
            .map_or(1, |doc| doc.page_count())
            .max(1);
        let steps = self.overview.detent.push(zoom, at, self.ui_scale);
        if steps == 0 {
            return;
        }
        let direction = steps.signum();
        for _ in 0..steps.unsigned_abs() {
            if direction > 0 {
                self.step_zoom_in(page_count);
            } else {
                self.step_zoom_out(page_count);
            }
        }
    }

    fn step_zoom_out(&mut self, page_count: u32) {
        if !self.overview.is_active() {
            // If magnified above 1.0, demagnify down to the 1.0 detent stop first.
            if self.page_zoom > MIN_PAGE_ZOOM + 1e-3 {
                let next = self.page_zoom / MAGNIFY_STEP;
                if next <= MIN_PAGE_ZOOM + 0.03 {
                    self.page_zoom = MIN_PAGE_ZOOM;
                } else {
                    self.page_zoom = next;
                }
                return;
            }
            if page_count <= 1 {
                return;
            }
            // Cross from L0 (1.0) into L1 (4×2).
            let origin = self.current_focus_page(page_count);
            self.overview.level = OverviewLevel::Normal.zoom_out(page_count);
            self.overview.origin_page = origin;
            self.overview.selected_page = origin;
            self.overview.hovered_page = None;
            let mid_y = (self.toolbar_height() + self.frame_height) as f32 * 0.5;
            self.overview.pending_anchor = Some(ZoomAnchor {
                page: origin,
                screen_y: mid_y,
            });
            return;
        }

        let next = self.overview.level.zoom_out(page_count);
        if next != self.overview.level {
            self.overview.level = next;
            let anchor_y = self
                .slots
                .iter()
                .find(|s| s.page == self.overview.selected_page)
                .map_or(
                    (self.toolbar_height() + self.frame_height) as f32 * 0.5,
                    |s| s.top as f32 + s.height as f32 * 0.5,
                );
            self.overview.pending_anchor = Some(ZoomAnchor {
                page: self.overview.selected_page,
                screen_y: anchor_y,
            });
        }
    }

    fn step_zoom_in(&mut self, page_count: u32) {
        if !self.overview.is_active() {
            self.page_zoom = (self.page_zoom * MAGNIFY_STEP).min(MAX_PAGE_ZOOM);
            return;
        }
        // Cursor-following: pick the page under the pointer (or nearest in gutter).
        let (cx, cy) = self.cursor;
        let in_canvas = cx >= self.sidebar_width() as f32
            && cx < (self.frame_width - self.pane_width() - self.scrollbar_width()) as f32
            && cy >= self.toolbar_height() as f32
            && cy < self.frame_height as f32;
        let target = if in_canvas {
            hit_test_or_nearest(&self.slots, cx, cy).unwrap_or(self.overview.selected_page)
        } else {
            self.overview.selected_page
        }
        .clamp(1, page_count);

        self.overview.selected_page = target;
        let next = self.overview.level.zoom_in(page_count);
        if next == OverviewLevel::Normal {
            self.jump_from_overview(target);
        } else {
            self.overview.level = next;
            let anchor_y = if in_canvas {
                cy
            } else {
                (self.toolbar_height() + self.frame_height) as f32 * 0.5
            };
            self.overview.pending_anchor = Some(ZoomAnchor {
                page: target,
                screen_y: anchor_y,
            });
        }
    }

    /// Exit overview and jump the viewport to 1-based `page`, leaving the caret untouched.
    pub(crate) fn jump_from_overview(&mut self, page: u32) {
        self.overview.level = OverviewLevel::Normal;
        self.overview.pending_anchor = None;
        self.overview.hovered_page = None;
        self.overview.detent.reset();
        self.page_zoom = MIN_PAGE_ZOOM;
        self.pager.jump_to(page.saturating_sub(1));
        self.follow_caret = false;
        self.detached_from_caret = self.caret_page() != Some(page);
    }

    /// 1-based page holding the caret, if laid out.
    pub(crate) fn caret_page(&self) -> Option<u32> {
        let document = self.document.as_ref()?;
        self.line_end
            .filter(|(position, _, _)| *position == self.book.selection().focus)
            .map(|(_, page, _)| page)
            .or_else(|| {
                crate::focus_mark(&self.book, document)
                    .and_then(|(paragraph, byte)| document.page_of(paragraph, byte))
            })
    }

    /// Best page to select when leaving L0: the caret's page if visible, else the top visible page.
    fn current_focus_page(&self, page_count: u32) -> u32 {
        let top_visible = (self.pager.page_top() + 1).clamp(1, page_count);
        if let Some(caret_page) = self.caret_page()
            && self.slots.iter().any(|s| s.page == caret_page)
        {
            return caret_page.clamp(1, page_count);
        }
        top_visible
    }

    /// Scroll the overview grid vertically by `rows` (positive moves toward later pages).
    pub(crate) fn overview_scroll_by_rows(&mut self, rows: f64) {
        let Some(grid) = self.overview.last_grid else {
            return;
        };
        let max_scroll = grid.max_scroll_row();
        if max_scroll <= 0.0 {
            self.overview.scroll_row = 0.0;
            return;
        }
        self.overview.pending_anchor = None;
        self.overview.scroll_row = (self.overview.scroll_row + rows).clamp(0.0, max_scroll);
    }

    /// Set overview scroll directly (used by scrollbar dragging).
    pub(crate) fn overview_set_scroll_row(&mut self, row: f64) {
        let Some(grid) = self.overview.last_grid else {
            return;
        };
        self.overview.pending_anchor = None;
        self.overview.scroll_row = row.clamp(0.0, grid.max_scroll_row());
    }

    /// Update hovered overview cell on pointer motion.
    pub(crate) fn overview_hover(&mut self, x: f32, y: f32) {
        if !self.overview.is_active() {
            return;
        }
        self.overview.hovered_page = hit_test_exact(&self.slots, x, y);
    }

    /// Handle a left-button press in overview mode: single-click jumps straight to that page.
    pub(crate) fn overview_pointer(&mut self, pressed: bool) -> bool {
        if !self.overview.is_active() {
            return false;
        }
        if !pressed {
            return true;
        }
        let (x, y) = self.cursor;
        if let Some(page) = hit_test_exact(&self.slots, x, y) {
            self.jump_from_overview(page);
        }
        true
    }

    /// Navigate overview selection with arrow / page / enter / escape / space keys.
    /// Returns `true` if the key was consumed by overview mode.
    pub fn overview_navigate(&mut self, action: OverviewKey) -> bool {
        if !self.overview.is_active() {
            if matches!(action, OverviewKey::Space) && self.detached_from_caret {
                self.return_to_caret();
                return true;
            }
            return false;
        }
        let page_count = self
            .document
            .as_ref()
            .map_or(1, |doc| doc.page_count())
            .max(1);
        let cols = self.overview.last_grid.map_or(4, |g| g.cols);
        let visible_rows = self.overview.last_grid.map_or(2, |g| g.visible_rows);
        match action {
            OverviewKey::Escape => {
                self.reset_zoom_or_exit_overview();
            }
            OverviewKey::Space => {
                self.return_to_caret();
            }
            OverviewKey::Enter => {
                let target = self.overview.selected_page.clamp(1, page_count);
                self.jump_from_overview(target);
            }
            OverviewKey::Left => {
                self.overview.selected_page = self.overview.selected_page.saturating_sub(1).max(1);
                self.ensure_selected_visible();
            }
            OverviewKey::Right => {
                self.overview.selected_page = (self.overview.selected_page + 1).min(page_count);
                self.ensure_selected_visible();
            }
            OverviewKey::Up => {
                self.overview.selected_page =
                    self.overview.selected_page.saturating_sub(cols).max(1);
                self.ensure_selected_visible();
            }
            OverviewKey::Down => {
                self.overview.selected_page = (self.overview.selected_page + cols).min(page_count);
                self.ensure_selected_visible();
            }
            OverviewKey::PageUp => {
                let jump = cols * visible_rows;
                self.overview.selected_page =
                    self.overview.selected_page.saturating_sub(jump).max(1);
                self.ensure_selected_visible();
            }
            OverviewKey::PageDown => {
                let jump = cols * visible_rows;
                self.overview.selected_page = (self.overview.selected_page + jump).min(page_count);
                self.ensure_selected_visible();
            }
            OverviewKey::Home => {
                self.overview.selected_page = 1;
                self.ensure_selected_visible();
            }
            OverviewKey::End => {
                self.overview.selected_page = page_count;
                self.ensure_selected_visible();
            }
        }
        true
    }

    fn ensure_selected_visible(&mut self) {
        let Some(grid) = self.overview.last_grid else {
            return;
        };
        let row = f64::from(self.overview.selected_page.saturating_sub(1) / grid.cols);
        let vis = f64::from(grid.visible_rows).max(1.0);
        if row < self.overview.scroll_row {
            self.overview.scroll_row = row;
        } else if row + 1.0 > self.overview.scroll_row + vis {
            self.overview.scroll_row = (row + 1.0 - vis).clamp(0.0, grid.max_scroll_row());
        }
    }

    /// Paint the multi-page overview grid, chapter overlays, selection/origin highlights, and HUD.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn paint_overview(
        &mut self,
        painter: &mut Painter<'_>,
        document: &Document,
        content_left: i32,
        content_w: i32,
        bar: i32,
        height: i32,
    ) {
        let page_count = document.page_count().max(1);
        let geom = document.geometry();
        let view_h = (height - bar).max(1);
        let grid = OverviewGridLayout::compute(
            self.overview.level,
            page_count,
            content_left,
            bar,
            content_w,
            view_h,
            geom.page_width,
            geom.page_height,
            self.ui_scale,
        );
        self.overview.last_grid = Some(grid);
        self.row_pitch = f64::from(grid.row_pitch);
        self.per_row = grid.cols;

        if let Some(anchor) = self.overview.pending_anchor.take() {
            self.overview.scroll_row = grid.scroll_row_for_anchor(anchor.page, anchor.screen_y);
        } else {
            self.overview.scroll_row = self.overview.scroll_row.clamp(0.0, grid.max_scroll_row());
        }

        self.overview
            .chapters
            .ensure(self.layout_generation, document);
        let tier_c = grid.scale < 0.08;
        if tier_c {
            self.overview
                .ensure_micro_thumbs(self.layout_generation, document);
        }

        let slots = grid.visible_slots(page_count, self.overview.scroll_row);
        self.slots = slots.clone();

        painter.push_clip(Rect::new(content_left, bar, content_w, view_h));

        let theme = self.theme_now;
        let selected_page = self.overview.selected_page;
        let origin_page = self.overview.origin_page;
        let hovered_page = self.overview.hovered_page;
        let tint_alt_chapters = matches!(
            self.overview.level,
            OverviewLevel::Grid6x6 | OverviewLevel::Grid8x8 | OverviewLevel::WholeDocument
        );
        let alt_paper = blend_rgb(theme.page, theme.selection, 14);
        let border_subtle = blend_rgb(theme.desk, theme.rule, 140);

        for slot in &slots {
            let rect = Rect::new(slot.left, slot.top, slot.width, slot.height);
            let chapter_parity = self
                .overview
                .chapters
                .chapter_of_page(slot.page)
                .map_or(0, |c| c.index % 2);
            let paper_color = if tint_alt_chapters && chapter_parity == 1 {
                alt_paper
            } else {
                theme.page
            };
            painter.fill_rect(rect, paper_color);

            // Render the page content at the appropriate scale tier.
            if grid.scale >= 0.28 {
                self.paint_page(
                    painter,
                    document,
                    slot.page,
                    slot.left,
                    slot.top,
                    slot.width,
                    slot.height,
                    &[],
                    None,
                );
            } else if grid.scale >= 0.08 {
                self.paint_page_greeked(painter, document, slot, paper_color);
            } else {
                self.paint_page_micro(painter, slot);
            }

            // Subtle page edge.
            if slot.width >= 12 {
                stroke_rect(painter, rect, 1, border_subtle);
            }

            // Chapter-start accent bar at top of opening page.
            if self.overview.chapters.start_on_page(slot.page).is_some() {
                let accent_h = match self.overview.level {
                    OverviewLevel::Grid4x2 | OverviewLevel::Grid4x4 => {
                        (3.0 * self.ui_scale).round().max(2.0) as i32
                    }
                    _ => (2.0 * self.ui_scale).round().max(2.0) as i32,
                };
                painter.fill_rect(
                    Rect::new(slot.left, slot.top, slot.width, accent_h.min(slot.height)),
                    theme.selection,
                );
                if self.overview.level == OverviewLevel::WholeDocument && slot.width >= 6 {
                    painter.fill_rect(
                        Rect::new(slot.left, slot.top, 2.min(slot.width), slot.height),
                        theme.selection,
                    );
                }
            }

            // Origin page secondary breadcrumb (when user moved selection elsewhere).
            if slot.page == origin_page && origin_page != selected_page {
                let badge = (6.0 * self.ui_scale).round().max(4.0) as i32;
                let badge_w = badge.min(slot.width);
                let badge_h = badge.min(slot.height);
                painter.fill_rect(
                    Rect::new(slot.left + slot.width - badge_w, slot.top, badge_w, badge_h),
                    theme.ink,
                );
                stroke_rect(painter, rect, 1, theme.ink);
            }

            // Hovered page highlight.
            if hovered_page == Some(slot.page) && slot.page != selected_page {
                let t = (2.0 * self.ui_scale).round().max(1.0) as i32;
                stroke_rect(painter, rect, t, blend_rgb(theme.selection, theme.ink, 90));
            }

            // Selected page strong accent border.
            if slot.page == selected_page {
                let t = (3.0 * self.ui_scale).round().max(2.0) as i32;
                stroke_rect(painter, rect, t, theme.selection);
            }
        }

        // Perceptible UI-scale chapter title overlays on chapter-starting pages.
        self.paint_chapter_overlays(painter, document.face(), &slots, &grid);

        // Floating hover / level HUD pill at bottom-right of canvas.
        self.paint_overview_hud(
            painter,
            document.face(),
            content_left,
            content_w,
            bar,
            view_h,
            page_count,
        );

        painter.pop_clip();
    }

    /// Tier B: fast line-level greeking from real typeset `PaintedLine`s (L2–L4).
    fn paint_page_greeked(
        &self,
        painter: &mut Painter<'_>,
        document: &Document,
        slot: &PageSlot,
        paper_color: u32,
    ) {
        let geom = document.geometry();
        let scale = slot.scale;
        let body_em = geom.font_size.max(1.0);
        let inset = document.page_content_inset(slot.page);
        let body_bar = blend_rgb(paper_color, self.theme_now.ink, 125);
        let head_bar = blend_rgb(paper_color, self.theme_now.ink, 210);

        painter.push_clip(Rect::new(slot.left, slot.top, slot.width, slot.height));
        for line in document.page_painted_lines(slot.page) {
            let line_w: f32 = line.glyphs.iter().map(|g| g.x_advance).sum();
            if line_w <= 0.1 {
                continue;
            }
            let x = slot.left + ((inset + line.indent) * scale).round() as i32;
            let w = (line_w * scale).round().max(1.0) as i32;
            let h = (line.em * 0.55 * scale).round().max(1.0) as i32;
            let y = slot.top + ((line.baseline - line.em * 0.65) * scale).round() as i32;
            let color = if line.em > body_em * 1.18 {
                head_bar
            } else {
                body_bar
            };
            painter.fill_rect(Rect::new(x, y, w, h), color);
        }
        if let Some((rule_y, rule_w)) = document.page_footnote_rule(slot.page) {
            painter.fill_rect(
                Rect::new(
                    slot.left + (inset * scale) as i32,
                    slot.top + (rule_y * scale) as i32,
                    (rule_w * scale).max(2.0) as i32,
                    1,
                ),
                body_bar,
            );
        }
        painter.pop_clip();
    }

    /// Tier C: blit cached 24×36 micro-thumbnail via `blend_coverage_row` (L5 Whole Document).
    fn paint_page_micro(&self, painter: &mut Painter<'_>, slot: &PageSlot) {
        let Some(thumb) = self
            .overview
            .micro_thumbs
            .get(slot.page.saturating_sub(1) as usize)
        else {
            return;
        };
        let w = slot.width.max(1) as usize;
        let h = slot.height.max(1) as usize;
        let mut row_buf = vec![0u8; w];
        for dy in 0..h {
            let sy = (dy * MICRO_H) / h;
            let src_row = &thumb.alpha[sy * MICRO_W..(sy + 1) * MICRO_W];
            for (dx, dst) in row_buf.iter_mut().enumerate() {
                let sx = (dx * MICRO_W) / w;
                *dst = src_row[sx];
            }
            painter.blend_coverage_row(
                slot.left,
                slot.top + dy as i32,
                self.theme_now.ink,
                &row_buf,
            );
        }
    }

    /// Draw perceptible UI-scale chapter title pills anchored at chapter-starting pages.
    fn paint_chapter_overlays(
        &mut self,
        painter: &mut Painter<'_>,
        face: &Face,
        slots: &[PageSlot],
        grid: &OverviewGridLayout,
    ) {
        let s = self.ui_scale;
        let font_size = match self.overview.level {
            OverviewLevel::Grid4x2 => 11.0 * s,
            OverviewLevel::Grid4x4 => 10.5 * s,
            OverviewLevel::Grid6x6 | OverviewLevel::Grid8x8 => 10.0 * s,
            OverviewLevel::WholeDocument => 9.5 * s,
            OverviewLevel::Normal => return,
        };
        let pad_x = (5.0 * s).round().max(3.0) as i32;
        let pill_h = (font_size + 6.0 * s).round().max(14.0) as i32;
        let max_pill_w = match self.overview.level {
            OverviewLevel::Grid4x2 => (grid.page_w - 4).max(40),
            OverviewLevel::Grid4x4 => (grid.page_w * 2).min(240.0_f32.mul_add(s, 0.0) as i32),
            _ => (180.0 * s).round() as i32,
        };
        let canvas_right = grid.content_left + grid.content_w - 4;
        let pill_bg = blend_rgb(self.theme_now.chrome, self.theme_now.selection, 55);
        let pill_border = self.theme_now.selection;
        let pill_ink = self.theme_now.chrome_ink;

        // Simple collision tracker of already-drawn pills so dense chapters don't overlap into mush.
        let mut placed: Vec<Rect> = Vec::new();

        // Collect chapter starts visible in the current slots (cloned to avoid borrowing self.overview while painting).
        let visible_chapters: Vec<(PageSlot, String)> = slots
            .iter()
            .filter_map(|slot| {
                self.overview
                    .chapters
                    .start_on_page(slot.page)
                    .map(|ch| (*slot, ch.title.clone()))
            })
            .collect();

        for (slot, title) in visible_chapters {
            let text_w = self.labels.width(face, &title, font_size).ceil() as i32;
            let pill_w = (text_w + 2 * pad_x).min(max_pill_w).max(24);
            let px = slot
                .left
                .min((canvas_right - pill_w).max(grid.content_left + 2));
            let mut py = slot.top + (3.0 * s).round() as i32;

            // Avoid colliding with an earlier pill by staggering down slightly, or skip if crowded.
            let mut rect = Rect::new(px, py, pill_w, pill_h);
            if placed.iter().any(|r| rects_overlap(*r, rect)) {
                py += pill_h + 2;
                rect = Rect::new(px, py, pill_w, pill_h);
                if py + pill_h > grid.top + grid.height
                    || placed.iter().any(|r| rects_overlap(*r, rect))
                {
                    continue;
                }
            }
            placed.push(rect);

            painter.fill_rect(rect, pill_bg);
            stroke_rect(painter, rect, 1, pill_border);
            painter.push_clip(Rect::new(
                rect.x + pad_x,
                rect.y,
                (rect.w - 2 * pad_x).max(1),
                rect.h,
            ));
            let baseline = rect.y + (pill_h + font_size.round() as i32) / 2 - (2.0 * s) as i32;
            self.paint_label_with_color(
                painter,
                face,
                &title,
                rect.x + pad_x,
                baseline,
                font_size,
                pill_ink,
            );
            painter.pop_clip();
        }
    }

    /// Floating HUD pill showing the active overview level and hovered/selected page + chapter.
    #[allow(clippy::too_many_arguments)]
    fn paint_overview_hud(
        &mut self,
        painter: &mut Painter<'_>,
        face: &Face,
        content_left: i32,
        content_w: i32,
        bar: i32,
        view_h: i32,
        page_count: u32,
    ) {
        let s = self.ui_scale;
        let focus_page = self
            .overview
            .hovered_page
            .unwrap_or(self.overview.selected_page)
            .clamp(1, page_count);
        let level_label = self.overview.level.label(page_count);
        let text = match self.overview.chapters.chapter_of_page(focus_page) {
            Some(ch) => format!(
                "{level_label}  ·  {}  —  p. {focus_page} / {page_count}",
                ch.title
            ),
            None => format!("{level_label}  ·  p. {focus_page} / {page_count}"),
        };
        let font_size = 11.5 * s;
        let pad_x = (10.0 * s).round() as i32;
        let pill_h = (24.0 * s).round() as i32;
        let text_w = self.labels.width(face, &text, font_size).ceil() as i32;
        let pill_w = (text_w + 2 * pad_x).min((content_w - 16).max(60));
        let margin = (10.0 * s).round() as i32;
        let x = content_left + content_w - pill_w - margin;
        let y = bar + view_h - pill_h - margin;
        let rect = Rect::new(x, y, pill_w, pill_h);
        painter.fill_rect(rect, self.theme_now.chrome);
        stroke_rect(painter, rect, 1, self.theme_now.rule);
        painter.push_clip(Rect::new(
            rect.x + pad_x,
            rect.y,
            (rect.w - 2 * pad_x).max(1),
            rect.h,
        ));
        let baseline = rect.y + (pill_h + font_size.round() as i32) / 2 - (2.0 * s) as i32;
        self.paint_label(painter, face, &text, rect.x + pad_x, baseline, font_size);
        painter.pop_clip();
    }
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.w && a.x + a.w > b.x && a.y < b.y + b.h && a.y + a.h > b.y
}

/// Keyboard navigation actions for overview mode (and `Space` caret-return).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverviewKey {
    /// Move selection one page left.
    Left,
    /// Move selection one page right.
    Right,
    /// Move selection one row up.
    Up,
    /// Move selection one row down.
    Down,
    /// Move selection one viewport up.
    PageUp,
    /// Move selection one viewport down.
    PageDown,
    /// Jump selection to the first page.
    Home,
    /// Jump selection to the last page.
    End,
    /// Open the selected page in normal view.
    Enter,
    /// Exit overview back to the origin page.
    Escape,
    /// Return the viewport to the text caret's position.
    Space,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use liminalkit_shell::Modifiers;
    use liminalkit_shell::scroll::{GesturePhase, WheelSample};

    fn ctrl_wheel(raw_120: f32, ms: u64) -> WheelSample {
        WheelSample::from_lines(
            0.0,
            raw_120 / 120.0,
            true,
            GesturePhase::Moved,
            Duration::from_millis(ms),
        )
        .with_modifiers(Modifiers {
            control: true,
            ..Modifiers::default()
        })
    }

    #[test]
    fn whole_document_grid_fits_500_pages_inside_viewport() {
        let grid = OverviewGridLayout::compute(
            OverviewLevel::WholeDocument,
            500,
            0,
            0,
            1280,
            800,
            432.0,
            648.0,
            1.0,
        );
        assert!(grid.cols * grid.total_rows >= 500);
        assert_eq!(grid.max_scroll_row(), 0.0);
        let slots = grid.visible_slots(500, 0.0);
        assert_eq!(slots.len(), 500);
        for slot in &slots {
            assert!(slot.left >= 0 && slot.left + slot.width <= 1280);
            assert!(slot.top >= 0 && slot.top + slot.height <= 800);
            assert!(slot.width >= 10 && slot.height >= 15);
        }
    }

    #[test]
    fn detent_accumulates_fractional_touchpad_deltas_to_one_step() {
        let mut detent = ZoomDetent::default();
        let mut total = 0;
        for step in 0..40 {
            total += detent.push(
                Zoom {
                    notches: Some(-3.0 / 120.0),
                    pixels: None,
                },
                Duration::from_millis(step * 18),
                1.0,
            );
        }
        assert_eq!(total, -1);
    }

    #[test]
    fn unified_ctrl_wheel_magnifies_demagnifies_with_detent_then_steps_grids() {
        let mut editor = Editor::new_document("Long");
        editor.paste_text(&"Dense prose filling many pages of a book.\n".repeat(2500));
        editor.move_document_start(false);
        let mut buf = liminalkit_raster::WindowBuffer::new(1100, 800);
        editor.paint(&mut buf);
        assert!(editor.pages_painted() >= 70);

        // Ctrl+wheel up at L0 magnifies above 1.0.
        editor.wheel_sample(&ctrl_wheel(120.0, 0));
        assert!(!editor.in_overview());
        assert!(editor.page_zoom() > 1.1);

        // Ctrl+wheel down demagnifies back to 1.0 (detent stop, does not enter grid yet).
        editor.wheel_sample(&ctrl_wheel(-120.0, 400));
        assert!(!editor.in_overview());
        assert!((editor.page_zoom() - 1.0).abs() < 1e-4);

        // Next 5 clicks out step through 4x2 -> 4x4 -> 6x6 -> 8x8 -> WholeDocument.
        let expected = [
            OverviewLevel::Grid4x2,
            OverviewLevel::Grid4x4,
            OverviewLevel::Grid6x6,
            OverviewLevel::Grid8x8,
            OverviewLevel::WholeDocument,
        ];
        for (i, level) in expected.iter().enumerate() {
            editor.wheel_sample(&ctrl_wheel(-120.0, 800 + i as u64 * 400));
            assert_eq!(editor.overview_level(), *level);
            editor.paint(&mut buf);
        }
    }

    #[test]
    fn cursor_following_zoom_in_and_space_return_to_caret() {
        let mut editor = Editor::new_document("Chapters");
        editor.paste_text(&"Line of manuscript prose.\n".repeat(1200));
        editor.move_document_start(false);
        let mut buf = liminalkit_raster::WindowBuffer::new(1100, 800);
        editor.paint(&mut buf);
        let start_caret = editor.book().selection();

        // Zoom out to 4x2; origin page 1 is selected.
        editor.wheel_sample(&ctrl_wheel(-120.0, 0));
        assert_eq!(editor.overview_level(), OverviewLevel::Grid4x2);
        assert_eq!(editor.overview_origin_page(), Some(1));
        assert_eq!(editor.overview_selected_page(), Some(1));
        editor.paint(&mut buf);

        // Hover over page 6 and Ctrl+wheel up to zoom back into page 6.
        let slot6 = *editor
            .slots
            .iter()
            .find(|s| s.page == 6)
            .expect("page 6 visible");
        editor.hover(
            slot6.left as f32 + slot6.width as f32 * 0.5,
            slot6.top as f32 + slot6.height as f32 * 0.5,
        );
        editor.wheel_sample(&ctrl_wheel(120.0, 400));
        assert!(!editor.in_overview());
        assert_eq!(editor.pager().page_top() + 1, 6);
        // Caret stayed where it was until clicked.
        assert_eq!(editor.book().selection(), start_caret);
        assert!(editor.is_detached_from_caret());

        // Pressing Space returns to the caret's page without inserting a space.
        assert!(editor.overview_navigate(OverviewKey::Space));
        assert!(!editor.is_detached_from_caret());
        assert_eq!(editor.pager().page_top() + 1, 1);
    }

    #[test]
    fn single_click_in_overview_jumps_straight_to_clicked_page() {
        let mut editor = Editor::new_document("Click");
        editor.paste_text(&"Paragraph text across pages.\n".repeat(1200));
        editor.move_document_start(false);
        let mut buf = liminalkit_raster::WindowBuffer::new(1100, 800);
        editor.paint(&mut buf);

        editor.wheel_sample(&ctrl_wheel(-120.0, 0));
        editor.paint(&mut buf);
        let slot4 = *editor
            .slots
            .iter()
            .find(|s| s.page == 4)
            .expect("page 4 visible");
        editor.hover(
            slot4.left as f32 + slot4.width as f32 * 0.5,
            slot4.top as f32 + slot4.height as f32 * 0.5,
        );
        editor.pointer(true);
        assert!(!editor.in_overview());
        assert_eq!(editor.pager().page_top() + 1, 4);
    }
}
