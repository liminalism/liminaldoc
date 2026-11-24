//! Multi-page Overview Zoom for the reader (`Ctrl + mousewheel`).
//!
//! Shares the exact zoom ladder and interaction rules with the writer:
//! - Magnified (`zoom > fit_page_zoom`) ↔ Normal (`fit_page_zoom` detent stop)
//!   ↔ `4×2` ↔ `4×4` ↔ `6×6` ↔ `8×8` ↔ `Whole Document` (500+ pages).
//! - Zooming out selects the origin page; zooming in follows the page under the cursor.
//! - Single-clicking a page in overview jumps straight to that page at normal view.
//! - Every page is rendered via `PagePreviewCache` (scheduled outward from the cursor/selection)
//!   with perceptible UI-scale chapter title overlays from the document's outline.

use std::time::Duration;

use liminalkit_shell::scroll::Zoom;

use crate::document::{OutlineNode, PageIndex, PageLayoutIndex};
use crate::geometry::{PointF, RectF};

const DETENT_RESET_GAP: Duration = Duration::from_millis(350);
const PIXELS_PER_ZOOM_STEP: f64 = 80.0;

/// Discrete overview zoom levels (L0..L5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum OverviewLevel {
    /// L0: normal continuous/single-page reading view (may be magnified above Fit Page).
    #[default]
    Normal,
    /// L1: 4 columns × 2 rows (8 pages).
    Grid4x2,
    /// L2: 4 columns × 4 rows (16 pages).
    Grid4x4,
    /// L3: 6 columns × 6 rows (36 pages).
    Grid6x6,
    /// L4: 8 columns × 8 rows (64 pages).
    Grid8x8,
    /// L5: entire document fitted into the canvas (500+ pages).
    WholeDocument,
}

impl OverviewLevel {
    pub const fn fixed_grid(self) -> Option<(u32, u32)> {
        match self {
            Self::Grid4x2 => Some((4, 2)),
            Self::Grid4x4 => Some((4, 4)),
            Self::Grid6x6 => Some((6, 6)),
            Self::Grid8x8 => Some((8, 8)),
            Self::Normal | Self::WholeDocument => None,
        }
    }

    pub const fn capacity(self) -> Option<u32> {
        match self.fixed_grid() {
            Some((c, r)) => Some(c * r),
            None => None,
        }
    }

    pub fn zoom_out(self, page_count: u32) -> Self {
        if page_count <= 1 {
            return Self::Normal;
        }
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
        } else {
            next
        }
    }

    pub fn zoom_in(self, page_count: u32) -> Self {
        match self {
            Self::Normal => Self::Normal,
            Self::Grid4x2 => Self::Normal,
            Self::Grid4x4 => Self::Grid4x2,
            Self::Grid6x6 => Self::Grid4x4,
            Self::Grid8x8 => Self::Grid6x6,
            Self::WholeDocument => {
                for candidate in [Self::Grid8x8, Self::Grid6x6, Self::Grid4x4, Self::Grid4x2] {
                    if candidate.capacity().is_some_and(|cap| cap < page_count) {
                        return candidate;
                    }
                }
                Self::Grid4x2
            }
        }
    }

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

/// Lossless accumulator turning fractional wheel/touchpad zoom deltas into discrete steps.
#[derive(Clone, Copy, Debug, Default)]
pub struct ZoomDetent {
    carry: f64,
    last_at: Option<Duration>,
}

impl ZoomDetent {
    pub fn push(&mut self, zoom: Zoom, at: Duration, scale_factor: f64) -> i32 {
        let delta = if let Some(notches) = zoom.notches {
            notches
        } else if let Some(pixels) = zoom.pixels {
            pixels / (PIXELS_PER_ZOOM_STEP * scale_factor.max(0.5))
        } else {
            return 0;
        };
        if !delta.is_finite() || delta == 0.0 {
            return 0;
        }
        if let Some(prev) = self.last_at
            && at.saturating_sub(prev) > DETENT_RESET_GAP
        {
            self.carry = 0.0;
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

    pub fn reset(&mut self) {
        self.carry = 0.0;
        self.last_at = None;
    }
}

/// One positioned page cell in the overview canvas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverviewCell {
    pub page: PageIndex,
    /// Outer cell slot rect in window pixels.
    pub cell_rect: RectF,
    /// Aspect-fitted page rect centered inside `cell_rect`.
    pub page_rect: RectF,
}

/// Computed overview grid geometry over `PageLayoutIndex`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverviewGrid {
    pub cols: u32,
    pub visible_rows: u32,
    pub total_rows: u32,
    pub cell_w: f64,
    pub cell_h: f64,
    pub gap: f64,
    pub row_pitch: f64,
    pub canvas: RectF,
    pub row_left: f64,
}

impl OverviewGrid {
    pub fn compute(
        level: OverviewLevel,
        layout: &PageLayoutIndex,
        canvas: RectF,
        scale_factor: f64,
    ) -> Self {
        let page_count = (layout.placements().len() as u32).max(1);
        let scale_factor = scale_factor.max(0.5);
        let ref_aspect = layout
            .placements()
            .first()
            .map_or(612.0 / 792.0, |p| {
                p.bounds.width.max(1.0) / p.bounds.height.max(1.0)
            })
            .clamp(0.25, 4.0);

        let gap = match level {
            OverviewLevel::Normal | OverviewLevel::Grid4x2 => {
                (10.0 * scale_factor).round().max(4.0)
            }
            OverviewLevel::Grid4x4 => (7.0 * scale_factor).round().max(3.0),
            OverviewLevel::Grid6x6 => (4.0 * scale_factor).round().max(2.0),
            OverviewLevel::Grid8x8 => (3.0 * scale_factor).round().max(2.0),
            OverviewLevel::WholeDocument => {
                if page_count > 300 {
                    (1.5 * scale_factor).round().max(1.0)
                } else {
                    (2.5 * scale_factor).round().max(1.0)
                }
            }
        };

        let (cols, visible_rows) = match level.fixed_grid() {
            Some((c, r)) => (c, r),
            None => solve_whole_document_grid(
                page_count,
                canvas.width.max(1.0),
                canvas.height.max(1.0),
                ref_aspect,
                gap,
            ),
        };

        let total_rows = page_count.div_ceil(cols).max(1);
        let avail_w = (canvas.width - f64::from(cols + 1) * gap).max(1.0);
        let avail_h = (canvas.height - f64::from(visible_rows + 1) * gap).max(1.0);
        let raw_w = (avail_w / f64::from(cols)).max(2.0);
        let raw_h = (avail_h / f64::from(visible_rows)).max(2.0);
        let fit_scale = (raw_w / ref_aspect).min(raw_h);
        let cell_w = (fit_scale * ref_aspect).floor().max(2.0);
        let cell_h = fit_scale.floor().max(2.0);
        let row_pitch = (cell_h + gap).max(1.0);
        let row_w = f64::from(cols) * cell_w + f64::from(cols.saturating_sub(1)) * gap;
        let row_left = canvas.x + ((canvas.width - row_w) * 0.5).max(0.0);

        Self {
            cols,
            visible_rows,
            total_rows,
            cell_w,
            cell_h,
            gap,
            row_pitch,
            canvas,
            row_left,
        }
    }

    pub fn max_scroll_row(&self) -> f64 {
        let total_h = f64::from(self.total_rows) * self.row_pitch + self.gap;
        let excess = (total_h - self.canvas.height).max(0.0);
        excess / self.row_pitch
    }

    pub fn origin_y(&self, scroll_row: f64) -> f64 {
        let total_h = f64::from(self.total_rows) * self.row_pitch + self.gap;
        if total_h < self.canvas.height {
            self.canvas.y + (self.canvas.height - total_h) * 0.5 + self.gap
        } else {
            self.canvas.y + self.gap - scroll_row * self.row_pitch
        }
    }

    pub fn scroll_row_for_anchor(&self, page: PageIndex, anchor_y: f64) -> f64 {
        let max_scroll = self.max_scroll_row();
        if max_scroll <= 0.0 {
            return 0.0;
        }
        let row = page.0 / self.cols;
        let page_center = f64::from(row) * self.row_pitch + self.cell_h * 0.5 + self.gap;
        let desired = anchor_y - self.canvas.y;
        ((page_center - desired) / self.row_pitch).clamp(0.0, max_scroll)
    }

    pub fn visible_cells(&self, layout: &PageLayoutIndex, scroll_row: f64) -> Vec<OverviewCell> {
        let placements = layout.placements();
        let page_count = placements.len() as u32;
        if page_count == 0 {
            return Vec::new();
        }
        let scroll_row = scroll_row.clamp(0.0, self.max_scroll_row());
        let origin_y = self.origin_y(scroll_row);
        let first_row = ((self.canvas.y - origin_y - self.cell_h) / self.row_pitch)
            .floor()
            .max(0.0) as u32;
        let last_row = (((self.canvas.bottom() - origin_y) / self.row_pitch).ceil() + 1.0)
            .max(0.0)
            .min(f64::from(self.total_rows)) as u32;

        let mut cells = Vec::with_capacity((self.cols * (self.visible_rows + 2)) as usize);
        for row in first_row..last_row {
            let y = origin_y + f64::from(row) * self.row_pitch;
            if y + self.cell_h <= self.canvas.y || y >= self.canvas.bottom() {
                continue;
            }
            for col in 0..self.cols {
                let index = row * self.cols + col;
                if index >= page_count {
                    break;
                }
                let x = self.row_left + f64::from(col) * (self.cell_w + self.gap);
                let cell_rect = RectF {
                    x,
                    y,
                    width: self.cell_w,
                    height: self.cell_h,
                };
                let bounds = placements[index as usize].bounds;
                let pw = bounds.width.max(1.0);
                let ph = bounds.height.max(1.0);
                let s = (self.cell_w / pw).min(self.cell_h / ph);
                let rw = (pw * s).max(2.0);
                let rh = (ph * s).max(2.0);
                let page_rect = RectF {
                    x: x + (self.cell_w - rw) * 0.5,
                    y: y + (self.cell_h - rh) * 0.5,
                    width: rw,
                    height: rh,
                };
                cells.push(OverviewCell {
                    page: PageIndex(index),
                    cell_rect,
                    page_rect,
                });
            }
        }
        cells
    }
}

fn solve_whole_document_grid(
    page_count: u32,
    width: f64,
    height: f64,
    aspect: f64,
    gap: f64,
) -> (u32, u32) {
    let n = f64::from(page_count.max(1));
    let approx = (n * (width / height) / aspect).sqrt().ceil().max(1.0) as u32;
    let min_c = approx.saturating_sub(2).max(1);
    let max_c = (approx + 3).min(page_count.max(1));
    let mut best = (
        approx.min(page_count.max(1)),
        page_count.div_ceil(approx.max(1)).max(1),
    );
    let mut best_scale = -1.0_f64;

    for cols in min_c..=max_c {
        let rows = page_count.div_ceil(cols).max(1);
        let cw = (width - f64::from(cols + 1) * gap) / f64::from(cols);
        let ch = (height - f64::from(rows + 1) * gap) / f64::from(rows);
        if cw <= 0.0 || ch <= 0.0 {
            continue;
        }
        let scale = (cw / aspect).min(ch);
        if scale > best_scale {
            best_scale = scale;
            best = (cols, rows);
        }
    }
    best
}

/// Exact hit test against visible overview cells.
pub fn hit_test_exact(cells: &[OverviewCell], point: PointF) -> Option<PageIndex> {
    cells
        .iter()
        .find(|c| c.page_rect.contains(point))
        .map(|c| c.page)
}

/// Hit test against visible overview cells, snapping to nearest cell center if in a gutter.
pub fn hit_test_or_nearest(cells: &[OverviewCell], point: PointF) -> Option<PageIndex> {
    if let Some(exact) = hit_test_exact(cells, point) {
        return Some(exact);
    }
    cells
        .iter()
        .min_by(|a, b| {
            let da = dist_sq(a.cell_rect, point);
            let db = dist_sq(b.cell_rect, point);
            da.total_cmp(&db)
        })
        .map(|c| c.page)
}

fn dist_sq(rect: RectF, point: PointF) -> f64 {
    let cx = rect.x + rect.width * 0.5;
    let cy = rect.y + rect.height * 0.5;
    let dx = point.x - cx;
    let dy = point.y - cy;
    dx * dx + dy * dy
}

/// Order visible pages outward from `focus` so the conductor renders around the cursor first.
pub fn prioritized_pages(cells: &[OverviewCell], focus: PageIndex, cols: u32) -> Vec<PageIndex> {
    let cols = cols.max(1);
    let fr = (focus.0 / cols) as i64;
    let fc = (focus.0 % cols) as i64;
    let mut pages: Vec<PageIndex> = cells.iter().map(|c| c.page).collect();
    pages.sort_by_key(|p| {
        let r = (p.0 / cols) as i64;
        let c = (p.0 % cols) as i64;
        let dr = r - fr;
        let dc = c - fc;
        (dr * dr + dc * dc, p.0)
    });
    pages
}

/// Top-level chapter opening extracted from the document outline.
#[derive(Clone, Debug)]
pub struct ChapterMarker {
    pub page: PageIndex,
    pub title: String,
    pub index: usize,
}

/// Extract perceptible top-level chapter starts from `outline`.
pub fn extract_chapters(outline: &[OutlineNode]) -> Vec<ChapterMarker> {
    if outline.is_empty() {
        return Vec::new();
    }
    let min_depth = outline.iter().map(|n| n.depth).min().unwrap_or(0);
    let top_count = outline.iter().filter(|n| n.depth == min_depth).count();
    let max_depth = if top_count <= 2 {
        min_depth.saturating_add(1)
    } else {
        min_depth
    };
    let mut sorted: Vec<&OutlineNode> = outline
        .iter()
        .filter(|n| n.depth <= max_depth && !n.title.trim().is_empty())
        .collect();
    sorted.sort_by_key(|n| n.page);

    let mut out = Vec::new();
    for node in sorted {
        // Ignore generic "Page N" fallback entries as chapter banners.
        if node.title.starts_with("Page ")
            && node.title[5..].trim().chars().all(|c| c.is_ascii_digit())
        {
            continue;
        }
        if out
            .last()
            .is_some_and(|prev: &ChapterMarker| prev.page == node.page)
        {
            continue;
        }
        let index = out.len();
        out.push(ChapterMarker {
            page: node.page,
            title: node.title.to_string(),
            index,
        });
    }
    out
}

/// Complete overview state owned by `ViewerApp`.
#[derive(Clone, Debug)]
pub struct OverviewState {
    pub level: OverviewLevel,
    pub origin_page: PageIndex,
    pub selected_page: PageIndex,
    pub hovered_page: Option<PageIndex>,
    pub scroll_row: f64,
    pub pending_anchor: Option<(PageIndex, f64)>,
    pub detent: ZoomDetent,
    pub last_grid: Option<OverviewGrid>,
    pub cells: Vec<OverviewCell>,
}

impl Default for OverviewState {
    fn default() -> Self {
        Self {
            level: OverviewLevel::Normal,
            origin_page: PageIndex(0),
            selected_page: PageIndex(0),
            hovered_page: None,
            scroll_row: 0.0,
            pending_anchor: None,
            detent: ZoomDetent::default(),
            last_grid: None,
            cells: Vec::new(),
        }
    }
}

impl OverviewState {
    pub fn is_active(&self) -> bool {
        self.level != OverviewLevel::Normal
    }

    pub fn reset(&mut self) {
        self.level = OverviewLevel::Normal;
        self.hovered_page = None;
        self.pending_anchor = None;
        self.scroll_row = 0.0;
        self.detent.reset();
        self.last_grid = None;
        self.cells.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::PageGeometry;
    use crate::theme::Theme;

    fn layout_of(n: usize) -> PageLayoutIndex {
        let pages = vec![
            PageGeometry {
                crop: RectF {
                    x: 0.0,
                    y: 0.0,
                    width: 612.0,
                    height: 792.0,
                },
                rotation: 0,
            };
            n
        ];
        PageLayoutIndex::build(&pages, &Theme::light().metrics)
    }

    #[test]
    fn whole_document_grid_fits_500_pdf_pages_inside_canvas() {
        let layout = layout_of(500);
        let canvas = RectF {
            x: 0.0,
            y: 40.0,
            width: 1280.0,
            height: 760.0,
        };
        let grid = OverviewGrid::compute(OverviewLevel::WholeDocument, &layout, canvas, 1.0);
        assert_eq!(grid.max_scroll_row(), 0.0);
        let cells = grid.visible_cells(&layout, 0.0);
        assert_eq!(cells.len(), 500);
        for cell in &cells {
            assert!(cell.page_rect.x >= canvas.x);
            assert!(cell.page_rect.right() <= canvas.right() + 0.5);
            assert!(cell.page_rect.y >= canvas.y);
            assert!(cell.page_rect.bottom() <= canvas.bottom() + 0.5);
        }
    }

    #[test]
    fn prioritized_pages_orders_outward_from_cursor() {
        let layout = layout_of(32);
        let canvas = RectF {
            x: 0.0,
            y: 0.0,
            width: 1000.0,
            height: 800.0,
        };
        let grid = OverviewGrid::compute(OverviewLevel::Grid4x4, &layout, canvas, 1.0);
        let cells = grid.visible_cells(&layout, 0.0);
        let ordered = prioritized_pages(&cells, PageIndex(5), grid.cols);
        assert_eq!(ordered[0], PageIndex(5));
        // Immediate neighbors of (row=1, col=1) are pages 1, 4, 6, 9.
        assert!(ordered[1..=4].contains(&PageIndex(1)));
        assert!(ordered[1..=4].contains(&PageIndex(4)));
        assert!(ordered[1..=4].contains(&PageIndex(6)));
        assert!(ordered[1..=4].contains(&PageIndex(9)));
    }
}
