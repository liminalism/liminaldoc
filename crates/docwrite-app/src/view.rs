//! How the window is arranged: the resizable Book Map, its collapsed tab,
//! and the full-screen writing mode.

use docwrite_typeset::Face;

use crate::{Editor, SIDEBAR_W, family_defs, load_family_def};

/// Colors one view paints with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    /// Behind the pages.
    pub desk: u32,
    /// The paper.
    pub page: u32,
    /// Text and caret.
    pub ink: u32,
    /// Behind selected text.
    pub selection: u32,
    /// Between pages in full screen; the page edge in the page view.
    pub rule: u32,
    /// Window controls and side panels.
    pub chrome: u32,
    /// Text on window controls.
    pub chrome_ink: u32,
}

/// Lege viewer light palette.
pub const PAPER: Theme = Theme {
    desk: 0x00C9C9C9,
    page: 0x00FFFFFF,
    ink: 0x00181818,
    selection: 0x00568BD2,
    rule: 0x00909090,
    chrome: 0x00ECECEC,
    chrome_ink: 0x00181818,
};

/// Lege viewer night palette.
pub const NIGHT: Theme = Theme {
    desk: 0x00161616,
    page: 0x00252525,
    ink: 0x00D8D1C4,
    selection: 0x00638BC0,
    rule: 0x00484848,
    chrome: 0x00212121,
    chrome_ink: 0x00D8D1C4,
};

/// Lege viewer warm paper palette.
pub const WARM: Theme = Theme {
    desk: 0x00C9BFAA,
    page: 0x00F2E8D2,
    ..PAPER
};

/// Lege viewer Sanzo Earth palette.
pub const SANZO_EARTH: Theme = Theme {
    desk: 0x002C2825,
    page: 0x00F2E5D2,
    ink: 0x003A3430,
    selection: 0x00C78050,
    rule: 0x0098765B,
    chrome: 0x004C443D,
    chrome_ink: 0x00F7EEE2,
};

/// Lege viewer Sanzo Sea palette.
pub const SANZO_SEA: Theme = Theme {
    desk: 0x0017272C,
    page: 0x00E9F0E9,
    ink: 0x001D3035,
    selection: 0x004CA5A0,
    rule: 0x006A9294,
    chrome: 0x00264147,
    chrome_ink: 0x00E7F3EF,
};

/// Full screen: WordPerfect 5.1's blue field, light text, block in reverse.
pub const WORDPERFECT: Theme = Theme {
    desk: 0x0000_00AA,
    page: 0x0000_00AA,
    ink: 0x00E0_E0E0,
    selection: 0x0000_AAAA,
    rule: 0x0000_4ACC,
    chrome: 0x0000_00AA,
    chrome_ink: 0x00E0_E0E0,
};

/// Sidebar widths in logical pixels.
const SIDEBAR_MIN_OPEN: f32 = 96.0;
/// Released narrower than this, the sidebar folds into its tab.
const SIDEBAR_COLLAPSE_BELOW: f32 = 90.0;
const SIDEBAR_MAX: f32 = 640.0;
/// The drag handle's half-width around the sidebar's right edge.
const HANDLE: f32 = 5.0;
/// The tab a collapsed sidebar leaves at the window's left edge.
const TAB_W: f32 = 22.0;
const TAB_TOP: f32 = crate::toolbar::TOOLBAR_H + 4.0;
const TAB_H: f32 = 84.0;

/// The Book Map's width and whether it is folded away.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Sidebar {
    /// Current width in logical pixels, live while dragging.
    pub width: f32,
    /// Width to restore when the tab is clicked.
    pub open_width: f32,
    pub collapsed: bool,
    pub dragging: bool,
}

impl Default for Sidebar {
    fn default() -> Self {
        Self {
            width: SIDEBAR_W as f32,
            open_width: SIDEBAR_W as f32,
            collapsed: false,
            dragging: false,
        }
    }
}

/// The pointer shape the window should show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerShape {
    /// The platform arrow.
    Arrow,
    /// An I-beam, over text.
    Text,
    /// A hand, over something to click.
    Hand,
    /// A column-resize arrow, over the Book Map's edge.
    ResizeColumn,
}

/// How the text insertion caret blinks while idle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorBlink {
    /// Slow blink (750 ms on, 750 ms off).
    #[default]
    Slow,
    /// Fast blink (400 ms on, 400 ms off).
    Fast,
    /// Steady caret that never blinks off.
    Off,
}

impl CursorBlink {
    /// Half-cycle duration for blinking, or `None` when steady.
    pub fn interval(self) -> Option<std::time::Duration> {
        match self {
            Self::Slow => Some(std::time::Duration::from_millis(750)),
            Self::Fast => Some(std::time::Duration::from_millis(400)),
            Self::Off => None,
        }
    }

    /// Human-readable label for the settings pane.
    pub fn label(self) -> &'static str {
        match self {
            Self::Slow => "Slow (Default)",
            Self::Fast => "Fast",
            Self::Off => "Steady (Off)",
        }
    }

    /// Next blink mode in the cycle.
    pub fn next(self) -> Self {
        match self {
            Self::Slow => Self::Fast,
            Self::Fast => Self::Off,
            Self::Off => Self::Slow,
        }
    }
}

/// Notional page margin preset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageMargins {
    /// Compact top and side margins.
    Compact,
    /// Default uniform notional page margins.
    #[default]
    Standard,
    /// Wide top and side margins.
    Wide,
}

impl PageMargins {
    /// Uniform top margin in logical pixels at 1x scale.
    pub fn top_px(self) -> f32 {
        match self {
            Self::Compact => 18.0,
            Self::Standard => 28.0,
            Self::Wide => 44.0,
        }
    }

    /// Multiplier for horizontal page margins.
    pub fn inset_factor(self) -> f32 {
        match self {
            Self::Compact => 0.65,
            Self::Standard => 1.0,
            Self::Wide => 1.25,
        }
    }

    /// Human-readable label for the settings pane.
    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Standard => "Default",
            Self::Wide => "Wide",
        }
    }

    /// Next margin preset in the cycle.
    pub fn next(self) -> Self {
        match self {
            Self::Compact => Self::Standard,
            Self::Standard => Self::Wide,
            Self::Wide => Self::Compact,
        }
    }
}

/// Which setting a row in the Settings pane controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingKind {
    /// Cursor blink speed (`Slow`, `Fast`, `Off`).
    CursorBlink,
    /// Notional page margins (`Compact`, `Standard`, `Wide`).
    PageMargins,
    /// WordPerfect 5.1 fullscreen mode (`F11` / `Ctrl+Shift+F`).
    Fullscreen,
    /// Whether WP51 fullscreen uses the classic blue field or the active theme.
    Wp51Palette,
    /// Page color theme (`Paper`, `Night`, `Warm`, `Sanzo Earth`, `Sanzo Sea`).
    Theme,
    /// Manuscript font family.
    FontFamily,
    /// Body font size in points.
    FontSize,
    /// Single page vs facing spread.
    Spread,
}

/// One clickable row in the Settings pane, in window pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsRow {
    /// Which setting this row changes when clicked.
    pub kind: SettingKind,
    /// Setting name shown on the left.
    pub label: String,
    /// Current value shown on the right.
    pub value: String,
    /// Left edge in window pixels.
    pub x: i32,
    /// Top edge in window pixels.
    pub y: i32,
    /// Width in window pixels.
    pub w: i32,
    /// Height in window pixels.
    pub h: i32,
}

impl Editor {
    /// Whether the full-screen writing mode is on.
    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen
    }

    /// Enter or leave full screen: borderless, no chrome, the page edge to
    /// edge in WordPerfect colors, with a status line.
    pub fn toggle_fullscreen(&mut self) {
        self.set_fullscreen(!self.fullscreen);
    }

    /// Enter (`true`) or leave full screen.
    pub fn set_fullscreen(&mut self, on: bool) {
        if self.fullscreen != on {
            self.fullscreen = on;
            self.fullscreen_request = Some(on);
            self.follow_caret = true;
            self.reset_caret_blink();
        }
    }

    /// A full-screen change for the window to apply, once.
    pub fn poll_fullscreen(&mut self) -> Option<bool> {
        self.fullscreen_request.take()
    }

    /// The colors of the current view.
    pub fn theme(&self) -> Theme {
        if self.fullscreen && self.wp51_blue {
            WORDPERFECT
        } else {
            self.view_theme
        }
    }

    /// Name of the current view theme.
    pub fn theme_name(&self) -> &'static str {
        if self.view_theme == PAPER {
            "Paper"
        } else if self.view_theme == NIGHT {
            "Night"
        } else if self.view_theme == WARM {
            "Warm"
        } else if self.view_theme == SANZO_EARTH {
            "Sanzo Earth"
        } else if self.view_theme == SANZO_SEA {
            "Sanzo Sea"
        } else {
            "Custom"
        }
    }

    /// How the insertion caret blinks while idle.
    pub fn cursor_blink(&self) -> CursorBlink {
        self.cursor_blink
    }

    /// Configure how the insertion caret blinks while idle.
    pub fn set_cursor_blink(&mut self, blink: CursorBlink) {
        self.cursor_blink = blink;
        self.reset_caret_blink();
    }

    /// Cycle through `Slow (Default)`, `Fast`, and `Steady (Off)` cursor blink.
    pub fn cycle_cursor_blink(&mut self) {
        self.set_cursor_blink(self.cursor_blink.next());
    }

    /// Whether the insertion caret is currently in the visible half of its blink cycle.
    pub fn caret_visible(&self) -> bool {
        self.caret_visible
    }

    /// Make the caret immediately visible and restart the blink timer.
    pub fn reset_caret_blink(&mut self) {
        self.caret_visible = true;
        self.last_caret_toggle = std::time::Instant::now();
    }

    /// Animation interval needed for cursor blinking, or `None` when steady.
    pub fn cursor_blink_interval(&self) -> Option<std::time::Duration> {
        self.cursor_blink.interval()
    }

    /// Toggle caret visibility if the blink interval has elapsed.
    pub fn tick_cursor_blink(&mut self) -> bool {
        let Some(interval) = self.cursor_blink.interval() else {
            self.caret_visible = true;
            return false;
        };
        let now = std::time::Instant::now();
        if now.saturating_duration_since(self.last_caret_toggle) >= interval {
            self.caret_visible = !self.caret_visible;
            self.last_caret_toggle = now;
            true
        } else {
            false
        }
    }

    /// Advance the cursor blink clock by `elapsed` (useful in deterministic tests).
    pub fn advance_cursor_blink(&mut self, elapsed: std::time::Duration) -> bool {
        let Some(interval) = self.cursor_blink.interval() else {
            self.caret_visible = true;
            return false;
        };
        if elapsed >= interval {
            self.caret_visible = !self.caret_visible;
            self.last_caret_toggle = std::time::Instant::now();
            true
        } else {
            false
        }
    }

    /// The notional page margin preset.
    pub fn page_margins(&self) -> PageMargins {
        self.page_margins
    }

    /// Set the notional page margin preset.
    pub fn set_page_margins(&mut self, margins: PageMargins) {
        self.page_margins = margins;
        self.follow_caret = true;
    }

    /// Cycle through `Default`, `Wide`, and `Compact` notional page margins.
    pub fn cycle_page_margins(&mut self) {
        self.set_page_margins(self.page_margins.next());
    }

    /// Whether WP51 fullscreen mode uses the classic WordPerfect 5.1 blue field.
    pub fn wp51_blue(&self) -> bool {
        self.wp51_blue
    }

    /// Set whether WP51 fullscreen mode uses the classic WordPerfect 5.1 blue field.
    pub fn set_wp51_blue(&mut self, on: bool) {
        self.wp51_blue = on;
    }

    /// Toggle between WordPerfect 5.1 classic blue and the active theme in fullscreen.
    pub fn toggle_wp51_blue(&mut self) {
        self.wp51_blue = !self.wp51_blue;
    }

    /// Whether the Settings pane is open.
    pub fn settings_open(&self) -> bool {
        self.settings_open
    }

    /// Open or close the Settings pane.
    pub fn set_settings_open(&mut self, open: bool) {
        if open {
            self.close_file_menu();
        }
        self.settings_open = open;
    }

    /// Toggle the Settings pane.
    pub fn toggle_settings(&mut self) {
        self.set_settings_open(!self.settings_open);
    }

    /// Uniform top margin in window pixels for the notional page.
    pub(crate) fn top_margin_px(&self) -> f32 {
        self.page_margins.top_px() * self.ui_scale
    }

    /// Convert a layout line baseline (in points from the page top) into a
    /// uniform pixel offset from the top of the notional page.
    pub(crate) fn line_baseline_px(
        &self,
        document: &docwrite_typeset::Document,
        baseline: f32,
        scale: f32,
    ) -> f32 {
        let geometry = document.geometry();
        let first_line_lead = (geometry.leading - geometry.font_size).max(0.0) / 2.0;
        self.top_margin_px() + (baseline - geometry.margin_top - first_line_lead) * scale
    }

    /// Horizontal content inset in points for `page`, scaled by the margin preset.
    pub(crate) fn page_inset_pt(&self, document: &docwrite_typeset::Document, page: u32) -> f32 {
        document.page_content_inset(page) * self.page_margins.inset_factor()
    }

    /// Bounding rectangle of the Settings pane in window pixels.
    pub(crate) fn settings_rect(&self, width: i32) -> liminalkit_raster::Rect {
        let s = self.ui_scale;
        let pane_w = ((310.0 * s).round() as i32).min((width - (16.0 * s).round() as i32).max(160));
        let header_h = (28.0 * s).round() as i32;
        let row_h = (26.0 * s).round() as i32;
        let pad = (6.0 * s).round() as i32;
        let pane_h = header_h + 8 * row_h + pad * 2;
        let x = (width - pane_w - (10.0 * s).round() as i32).max((8.0 * s).round() as i32);
        let y = self.toolbar_height() + (6.0 * s).round() as i32;
        liminalkit_raster::Rect::new(x, y, pane_w, pane_h)
    }

    fn settings_close_rect(&self, width: i32) -> liminalkit_raster::Rect {
        let s = self.ui_scale;
        let rect = self.settings_rect(width);
        let btn_w = (44.0 * s).round() as i32;
        let btn_h = (20.0 * s).round() as i32;
        liminalkit_raster::Rect::new(
            rect.x + rect.w - btn_w - (6.0 * s).round() as i32,
            rect.y + (4.0 * s).round() as i32,
            btn_w,
            btn_h,
        )
    }

    /// The clickable rows in the Settings pane for a window `width` pixels wide.
    pub fn settings_rows(&self, width: i32) -> Vec<SettingsRow> {
        if !self.settings_open {
            return Vec::new();
        }
        let s = self.ui_scale;
        let rect = self.settings_rect(width);
        let header_h = (28.0 * s).round() as i32;
        let row_h = (26.0 * s).round() as i32;
        let pad = (6.0 * s).round() as i32;
        let items = [
            (
                SettingKind::CursorBlink,
                "Cursor Blink",
                self.cursor_blink.label().to_string(),
            ),
            (
                SettingKind::PageMargins,
                "Page Margins",
                self.page_margins.label().to_string(),
            ),
            (
                SettingKind::Fullscreen,
                "WP51 Fullscreen (F11)",
                if self.fullscreen { "On" } else { "Off" }.to_string(),
            ),
            (
                SettingKind::Wp51Palette,
                "WP51 Palette",
                if self.wp51_blue {
                    "Classic Blue"
                } else {
                    "Current Theme"
                }
                .to_string(),
            ),
            (
                SettingKind::Theme,
                "Theme (Ctrl+Shift+T)",
                self.theme_name().to_string(),
            ),
            (
                SettingKind::FontFamily,
                "Font Family (Ctrl+T)",
                self.font_family_name().to_string(),
            ),
            (
                SettingKind::FontSize,
                "Body Size",
                format!("{} pt", self.body_size()),
            ),
            (
                SettingKind::Spread,
                "Page View (Ctrl+Shift+P)",
                if self.spread {
                    "Facing Spread"
                } else {
                    "Single Page"
                }
                .to_string(),
            ),
        ];
        items
            .into_iter()
            .enumerate()
            .map(|(index, (kind, label, value))| SettingsRow {
                kind,
                label: label.into(),
                value,
                x: rect.x + pad,
                y: rect.y + header_h + pad + index as i32 * row_h,
                w: rect.w - pad * 2,
                h: row_h,
            })
            .collect()
    }

    /// Apply a click on one setting in the Settings pane.
    pub fn activate_setting(&mut self, kind: SettingKind) {
        match kind {
            SettingKind::CursorBlink => self.cycle_cursor_blink(),
            SettingKind::PageMargins => self.cycle_page_margins(),
            SettingKind::Fullscreen => self.toggle_fullscreen(),
            SettingKind::Wp51Palette => self.toggle_wp51_blue(),
            SettingKind::Theme => self.cycle_theme(),
            SettingKind::FontFamily => self.cycle_font_family(),
            SettingKind::FontSize => {
                const SIZES: [f32; 7] = [10.0, 11.0, 12.0, 13.0, 14.0, 16.0, 18.0];
                let current = self.body_size();
                let next = SIZES
                    .iter()
                    .copied()
                    .find(|&s| s > current + 0.1)
                    .unwrap_or(SIZES[0]);
                self.set_body_size(next);
            }
            SettingKind::Spread => self.set_spread(!self.spread),
        }
    }

    pub(crate) fn settings_pointer(&mut self, pressed: bool) -> bool {
        if !self.settings_open {
            return false;
        }
        let (x, y) = self.cursor;
        let width = self.frame_width.max(640);
        // Allow clicking the toolbar Settings button itself to toggle the pane closed.
        if y < self.toolbar_height() as f32
            && self.button_at(x, y, width) == Some(crate::Action::Settings)
        {
            return false;
        }
        let rect = self.settings_rect(width);
        let inside = x >= rect.x as f32
            && x < (rect.x + rect.w) as f32
            && y >= rect.y as f32
            && y < (rect.y + rect.h) as f32;
        if !inside {
            if pressed {
                self.settings_open = false;
            }
            return true;
        }
        if !pressed {
            return true;
        }
        let close = self.settings_close_rect(width);
        if x >= close.x as f32
            && x < (close.x + close.w) as f32
            && y >= close.y as f32
            && y < (close.y + close.h) as f32
        {
            self.settings_open = false;
            return true;
        }
        if let Some(row) = self
            .settings_rows(width)
            .into_iter()
            .find(|row| {
                x >= row.x as f32
                    && x < (row.x + row.w) as f32
                    && y >= row.y as f32
                    && y < (row.y + row.h) as f32
            })
        {
            self.activate_setting(row.kind);
        }
        true
    }

    pub(crate) fn paint_settings_pane(
        &mut self,
        painter: &mut liminalkit_raster::Painter<'_>,
        face: &Face,
        width: i32,
    ) {
        if !self.settings_open {
            return;
        }
        let s = self.ui_scale;
        let rect = self.settings_rect(width);
        let border = (1.0 * s).round().max(1.0) as i32;
        painter.fill_rect(rect, self.theme_now.rule);
        painter.fill_rect(
            liminalkit_raster::Rect::new(
                rect.x + border,
                rect.y + border,
                rect.w - border * 2,
                rect.h - border * 2,
            ),
            self.theme_now.chrome,
        );
        let header_h = (28.0 * s).round() as i32;
        painter.fill_rect(
            liminalkit_raster::Rect::new(
                rect.x + border,
                rect.y + header_h,
                rect.w - border * 2,
                border,
            ),
            self.theme_now.rule,
        );
        let title_size = 11.5 * s;
        self.paint_label(
            painter,
            face,
            "Writer Settings",
            rect.x + (12.0 * s).round() as i32,
            rect.y + (19.0 * s).round() as i32,
            title_size,
        );
        let close = self.settings_close_rect(width);
        painter.fill_rect(close, self.theme_now.page);
        let close_size = 10.0 * s;
        self.paint_page_label(
            painter,
            face,
            "Close",
            close.x + (8.0 * s).round() as i32,
            close.y + (14.0 * s).round() as i32,
            close_size,
        );
        let rows = self.settings_rows(width);
        let (cx, cy) = self.cursor;
        let row_size = 10.5 * s;
        for row in rows {
            let hovered = cx >= row.x as f32
                && cx < (row.x + row.w) as f32
                && cy >= row.y as f32
                && cy < (row.y + row.h) as f32;
            let bg = if hovered {
                self.theme_now.selection
            } else {
                self.theme_now.page
            };
            painter.fill_rect(
                liminalkit_raster::Rect::new(row.x, row.y, row.w, row.h - border),
                bg,
            );
            let baseline = row.y + (17.0 * s).round() as i32;
            self.paint_page_label(
                painter,
                face,
                &row.label,
                row.x + (8.0 * s).round() as i32,
                baseline,
                row_size,
            );
            let val_w: f32 = face
                .shape(&row.value, row_size, &[])
                .map(|glyphs| glyphs.iter().map(|glyph| glyph.x_advance).sum())
                .unwrap_or(0.0);
            let val_x = (row.x + row.w - val_w.round() as i32 - (8.0 * s).round() as i32)
                .max(row.x + row.w / 2);
            self.paint_page_label(painter, face, &row.value, val_x, baseline, row_size);
        }
    }

    /// The family the book is set in, as named by discovery.
    pub fn font_family_name(&self) -> &str {
        &self.family_name
    }

    /// Set the book in the next loadable family (serif first). The whole
    /// book is shaped again in the new faces on the next paint.
    pub fn cycle_font_family(&mut self) {
        self.ensure_fonts();
        let defs = family_defs();
        let count = defs.len();
        if count == 0 {
            return;
        }
        for step in 1..=count {
            let index = (self.family_index + step) % count;
            let loaded = defs
                .get(index)
                .and_then(|def| load_family_def(def).map(|loaded| (def.name, loaded)));
            if let Some((name, loaded)) = loaded {
                let (faces, font_files): (Vec<Face>, Vec<Vec<u8>>) = loaded.into_iter().unzip();
                self.faces = faces;
                self.font_files = font_files;
                self.family_index = index;
                self.family_name = name.to_string();
                self.document = None;
                self.layout_stale = true;
                self.follow_caret = true;
                return;
            }
        }
    }

    /// Cycle through the five Lege viewer color modes.
    pub fn cycle_theme(&mut self) {
        self.view_theme = if self.view_theme == PAPER {
            NIGHT
        } else if self.view_theme == NIGHT {
            WARM
        } else if self.view_theme == WARM {
            SANZO_EARTH
        } else if self.view_theme == SANZO_EARTH {
            SANZO_SEA
        } else {
            PAPER
        };
    }

    /// Fold the Book Map into its tab, or open it again.
    pub fn toggle_sidebar(&mut self) {
        if self.sidebar.collapsed {
            self.expand_sidebar();
        } else {
            self.collapse_sidebar();
        }
    }

    /// Whether the Book Map is folded into its tab.
    pub fn sidebar_collapsed(&self) -> bool {
        self.sidebar.collapsed
    }

    /// The Book Map's width in logical pixels (zero when folded away).
    pub fn sidebar_logical_width(&self) -> f32 {
        if self.sidebar.collapsed || !self.has_map() {
            0.0
        } else {
            self.sidebar.width
        }
    }

    /// Whether the Book Map shows at all: only once the book has a structure.
    pub fn has_map(&self) -> bool {
        self.book.has_structure()
    }

    fn collapse_sidebar(&mut self) {
        if self.sidebar.width >= SIDEBAR_MIN_OPEN {
            self.sidebar.open_width = self.sidebar.width;
        }
        self.sidebar.collapsed = true;
        self.sidebar.width = 0.0;
    }

    fn expand_sidebar(&mut self) {
        self.sidebar.collapsed = false;
        self.sidebar.width = self.sidebar.open_width.max(SIDEBAR_MIN_OPEN);
    }

    /// The Book Map's width in window pixels; zero when folded or in full screen.
    pub(crate) fn sidebar_width(&self) -> i32 {
        if self.fullscreen || self.sidebar.collapsed || !self.has_map() {
            return 0;
        }
        (self.sidebar.width * self.ui_scale).round() as i32
    }

    fn near_sidebar_edge(&self, x: f32) -> bool {
        !self.fullscreen
            && self.has_map()
            && !self.sidebar.collapsed
            && (x - self.sidebar_width() as f32).abs() <= HANDLE * self.ui_scale
    }

    fn on_tab(&self, x: f32, y: f32) -> bool {
        let s = self.ui_scale;
        !self.fullscreen
            && self.has_map()
            && self.sidebar.collapsed
            && x < TAB_W * s
            && y >= TAB_TOP * s
            && y < (TAB_TOP + TAB_H) * s
    }

    /// Pointer motion while the sidebar edge is held resizes it. Returns
    /// whether the motion was consumed.
    pub(crate) fn drag_sidebar(&mut self, x: f32) -> bool {
        if !self.sidebar.dragging {
            return false;
        }
        self.sidebar.width = (x / self.ui_scale).clamp(0.0, SIDEBAR_MAX);
        true
    }

    /// Press or release on the sidebar's edge or tab. Returns whether the
    /// pointer event was consumed.
    pub(crate) fn sidebar_pointer(&mut self, pressed: bool) -> bool {
        let (x, y) = self.cursor;
        if pressed {
            if self.on_tab(x, y) {
                self.expand_sidebar();
                return true;
            }
            if self.near_sidebar_edge(x) {
                self.sidebar.dragging = true;
                return true;
            }
            return false;
        }
        if !self.sidebar.dragging {
            return false;
        }
        self.sidebar.dragging = false;
        if self.sidebar.width < SIDEBAR_COLLAPSE_BELOW {
            self.collapse_sidebar();
        } else {
            self.sidebar.open_width = self.sidebar.width;
        }
        true
    }

    /// The pointer shape for where the pointer is now.
    pub fn pointer_shape(&self) -> PointerShape {
        let (x, y) = self.cursor;
        if let Some(menu) = self.menu.as_ref() {
            return if menu.row_at(x, y).is_some() {
                PointerShape::Hand
            } else {
                PointerShape::Arrow
            };
        }
        if self.settings_open {
            let width = self.frame_width.max(640);
            let close = self.settings_close_rect(width);
            let on_close = x >= close.x as f32
                && x < (close.x + close.w) as f32
                && y >= close.y as f32
                && y < (close.y + close.h) as f32;
            let on_row = self.settings_rows(width).iter().any(|row| {
                x >= row.x as f32
                    && x < (row.x + row.w) as f32
                    && y >= row.y as f32
                    && y < (row.y + row.h) as f32
            });
            if on_close || on_row {
                return PointerShape::Hand;
            }
            let rect = self.settings_rect(width);
            if x >= rect.x as f32
                && x < (rect.x + rect.w) as f32
                && y >= rect.y as f32
                && y < (rect.y + rect.h) as f32
            {
                return PointerShape::Arrow;
            }
        }
        if self.scroll_grab.is_some() || self.scrollbar.is_some_and(|bar| bar.contains(x, y)) {
            return PointerShape::Arrow;
        }
        if !self.sidebar.dragging && y < self.toolbar_height() as f32 {
            return if self.button_at(x, y, self.frame_width).is_some() {
                PointerShape::Hand
            } else {
                PointerShape::Arrow
            };
        }
        if self.sidebar.dragging || self.near_sidebar_edge(x) {
            PointerShape::ResizeColumn
        } else if self.on_tab(x, y) || (x < self.sidebar_width() as f32) {
            PointerShape::Hand
        } else if self.slots.iter().any(|slot| {
            x >= slot.left as f32
                && x < (slot.left + slot.width) as f32
                && y >= slot.top as f32
                && y < (slot.top + slot.height) as f32
        }) {
            PointerShape::Text
        } else {
            PointerShape::Arrow
        }
    }

    /// The folded sidebar's tab: a pull handle at the window's left edge.
    pub(crate) fn paint_tab(&self, painter: &mut liminalkit_raster::Painter<'_>) {
        let s = self.ui_scale;
        let rect = liminalkit_raster::Rect::new(
            0,
            (TAB_TOP * s) as i32,
            (TAB_W * s) as i32,
            (TAB_H * s) as i32,
        );
        painter.fill_rect(rect, self.theme_now.chrome);
        painter.fill_rect(
            liminalkit_raster::Rect::new(
                rect.x + rect.w - (2.0 * s) as i32,
                rect.y,
                (2.0 * s) as i32,
                rect.h,
            ),
            self.theme_now.rule,
        );
        // Three short rules: the map, folded.
        for row in 0..3 {
            painter.fill_rect(
                liminalkit_raster::Rect::new(
                    (6.0 * s) as i32,
                    rect.y + (30.0 * s) as i32 + (row as f32 * 8.0 * s) as i32,
                    (9.0 * s) as i32,
                    (2.0 * s).max(1.0) as i32,
                ),
                PAPER.ink,
            );
        }
    }

    /// WordPerfect's bottom line: the book on the left, where the caret is
    /// on the right, in inches from the page's top-left corner.
    pub(crate) fn paint_status_line(
        &mut self,
        painter: &mut liminalkit_raster::Painter<'_>,
        face: &Face,
        width: i32,
        height: i32,
    ) {
        let s = self.ui_scale;
        let bar = (22.0 * s) as i32;
        painter.fill_rect(
            liminalkit_raster::Rect::new(0, height - bar, width, bar),
            self.theme_now.desk,
        );
        let size = 11.0 * s;
        let baseline = height - (7.0 * s) as i32;
        let title = self.book.title().to_string();
        self.paint_label(painter, face, &title, (16.0 * s) as i32, baseline, size);
        let status = match self.caret_status {
            Some((page, line, pos)) => {
                format!(
                    "Pg {page}/{}  Ln {line:.2}\"  Pos {pos:.2}\"",
                    self.pager.pages()
                )
            }
            None => format!("Pg {}/{}", self.pager.page_top() + 1, self.pager.pages()),
        };
        let text_width: f32 = self.labels.width(face, &status, size);
        self.paint_label(
            painter,
            face,
            &status,
            width - text_width as i32 - (16.0 * s) as i32,
            baseline,
            size,
        );
    }
}
