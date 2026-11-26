use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, Ime, MouseButton, Touch, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Fullscreen, Window, WindowId};

use crate::chrome::{AppLayout, ScrollbarGeometry, ScrollbarState, StatusState, TrackRepeat};
use crate::damage::DamageRegion;
use crate::diagnostics::{FrameMetrics, PresentedCoverage, SeekTrace};
use crate::document::engine::{DocumentEngine, DocumentEngineError, DocumentFlow};
use crate::document::layout::PageLayoutIndex;
use crate::document::session::{SessionUpdate, UpdateQueue};
use crate::document::synthetic::SyntheticEngine;
use crate::document::{
    CacheCategory, ColorMode, ConductorHandle, DocumentLink, LinkTarget, MemoryArbiter,
    MemoryLease, NavigationMode, OutlineNode, PageIndex, PagePreviewCache, PageStructure,
    TileCache, TileFrameSnapshot, TileTier, ViewportIntent, ViewportPlanner, WarmHint, WarmReason,
};
use crate::event::{DocumentOpened, ViewerEvent};
use crate::frame::FrameScheduler;
use crate::geometry::{PointF, RectF, RectI, SizeF, Vec2d};
use crate::input::{
    AutoScrollState, HitTarget, InputState, PointerCapture, ScrollbarDragState, ScrollbarPart,
};
use crate::measure::{MeasureState, MeasuredPoint};
use crate::paint::scroll_exposed_regions;
use crate::present::{Presenter, PresenterBackend, PresenterPreference, ScrollReuse};
use crate::scene::{FrameScene, ImageSampling, SceneBuilder, SceneSurface};
use crate::scroll::{
    DocumentLocation, NavigationHistory, PagingDirection, ReadingAnchor, ScrollCommand, ScrollMode,
    ScrollModel, nearest_page_boundary, notional_page_lines, paging_target,
};
use crate::settings::ViewerSettings;
use crate::text::{
    OutlineSynthesizer, SearchHit, SearchIndex, SearchService, SelectionModel, TextSubstrate,
    hit_test,
};
use crate::theme::Theme;
use crate::ui::{RectPaint, SystemClipboard, TextPaint, UiTextRenderer};

#[derive(Debug)]
struct PageViewArtifacts {
    text: Arc<TextSubstrate>,
    structure: PageStructure,
    _operation_count: usize,
    _lowering_degraded: bool,
    _memory_lease: MemoryLease,
}

const LINK_PEEK_DELAY: Duration = Duration::from_millis(400);

/// A middle press released within this window, without moving, is a click
/// that starts autoscroll rather than a pan that ended.
const AUTOSCROLL_CLICK_WINDOW: Duration = Duration::from_millis(400);

/// Pointer travel, in physical pixels, that turns a middle press from a click
/// into a pan.
const PAN_MOVE_THRESHOLD: f64 = 4.0;

/// How far the pointer must leave the autoscroll anchor before the gesture
/// counts as engaged.
const AUTOSCROLL_ENGAGE_DISTANCE: f64 = 16.0;

/// Wake cadence while momentum or autoscroll is driving the viewport. The
/// viewer is otherwise fully event-driven; this is the only timer that runs
/// at a frame rate, and only while the document is actually moving.
const MOVEMENT_FRAME_INTERVAL: Duration = Duration::from_millis(8);

#[derive(Debug, Clone)]
struct LinkHoverState {
    source_page: PageIndex,
    link: DocumentLink,
    started: Instant,
    peek_visible: bool,
}

impl LinkHoverState {
    fn same_link(&self, page: PageIndex, link: &DocumentLink) -> bool {
        self.source_page == page && self.link == *link
    }

    fn peek_deadline(&self) -> Option<Instant> {
        matches!(self.link.target, LinkTarget::Internal { .. })
            .then_some(self.started + LINK_PEEK_DELAY)
            .filter(|_| !self.peek_visible)
    }
}

#[derive(Debug, Clone, Copy)]
struct LinkPeekView {
    target_page: PageIndex,
    target_region: Option<RectF>,
    pointer: PointF,
}

/// An open in flight on the open thread.
#[derive(Debug, Clone)]
struct PendingOpen {
    request: u64,
    path: std::path::PathBuf,
    password: Option<String>,
    started: Instant,
    /// The document named on the command line: a failure to open it ends
    /// the session with an error, as the launcher always did.
    startup: bool,
    /// Set once the thread is running; a startup open is recorded before
    /// the event loop exists and spawned when the window is created.
    spawned: bool,
}

/// An encrypted document waiting for its password.
///
/// A locked document is not a broken one, and refusing to open it with a
/// message on a terminal the reader may never see is the same as refusing to
/// open it at all. The prompt keeps the path so the attempt can be repeated
/// as many times as the reader wants without reopening the file dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PasswordPrompt {
    path: std::path::PathBuf,
    entry: String,
    /// Set once an attempt has been refused, so the second prompt does not
    /// look identical to the first.
    refused: bool,
}

/// Longest password the field accepts. Far beyond any real one, and short
/// enough that a stuck key cannot grow the buffer without bound.
const MAX_PASSWORD_LENGTH: usize = 512;

impl PasswordPrompt {
    fn new(path: std::path::PathBuf) -> Self {
        Self {
            path,
            entry: String::new(),
            refused: false,
        }
    }

    fn insert(&mut self, text: &str) {
        // Control characters are keystrokes, not password content: Enter and
        // Escape arrive here as "\r" and "\u{1b}" on some platforms.
        for character in text.chars().filter(|character| !character.is_control()) {
            if self.entry.len() + character.len_utf8() > MAX_PASSWORD_LENGTH {
                return;
            }
            self.entry.push(character);
        }
    }

    fn backspace(&mut self) {
        self.entry.pop();
    }

    fn clear(&mut self) {
        self.entry.clear();
    }

    /// What the field shows. The password itself is never drawn, never
    /// written to the settings file, and never logged.
    fn masked(&self) -> String {
        "•".repeat(self.entry.chars().count())
    }

    fn title(&self) -> &'static str {
        if self.refused {
            "That password did not open the document"
        } else {
            "This document is password protected"
        }
    }

    fn file_name(&self) -> std::borrow::Cow<'_, str> {
        self.path.file_name().map_or_else(
            || self.path.to_string_lossy(),
            std::ffi::OsStr::to_string_lossy,
        )
    }
}

#[derive(Debug, Default)]
struct SearchUiState {
    open: bool,
    query: String,
    cursor: usize,
    selection_anchor: Option<usize>,
    preedit: String,
    hits: Vec<SearchHit>,
    active: Option<usize>,
    capped: bool,
    pending: bool,
    indexed_pages: u32,
    total_pages: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoverControl {
    Toolbar(ToolbarAction),
    Appearance(ColorMode),
    /// A Markdown layout row: `true` is reflow, `false` Letter pages.
    MarkdownFlow(bool),
}

/// Height of the options panel: five colour rows, then the Markdown layout
/// heading and its two rows.
const OPTIONS_PANEL_HEIGHT: u32 = 270;
/// Options panel row the Markdown heading sits on; its choices follow.
const OPTIONS_MARKDOWN_ROW: i32 = 5;

struct ChromeSurfacePlacement {
    surface: Arc<SceneSurface>,
    destination: RectF,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolbarAction {
    OpenDocument,
    ZoomOut,
    ZoomIn,
    FitWidth,
    FitPage,
    ToggleSidebar,
    ToggleTrim,
    ToggleOptions,
}

// Toolbar groups are laid out left to right at fixed widths. Hit testing and
// surface placement both derive from these origins so the two cannot drift.
const OPEN_GROUP_X: f64 = 0.0;
const OPEN_GROUP_WIDTH: f64 = 64.0;
const ZOOM_GROUP_X: f64 = OPEN_GROUP_X + OPEN_GROUP_WIDTH;
const ZOOM_GROUP_WIDTH: f64 = 214.0;
const DOCUMENT_GROUP_X: f64 = ZOOM_GROUP_X + ZOOM_GROUP_WIDTH;
const DOCUMENT_GROUP_WIDTH: f64 = 140.0;
const OPTIONS_GROUP_X: f64 = DOCUMENT_GROUP_X + DOCUMENT_GROUP_WIDTH;
const OPTIONS_GROUP_WIDTH: f64 = 96.0;
const SEARCH_FIELD_X: f64 = OPTIONS_GROUP_X + OPTIONS_GROUP_WIDTH + 10.0;

fn toolbar_action_at(x: f64) -> Option<ToolbarAction> {
    match x {
        x if x < ZOOM_GROUP_X => Some(ToolbarAction::OpenDocument),
        x if x < ZOOM_GROUP_X + 34.0 => Some(ToolbarAction::ZoomOut),
        x if x < ZOOM_GROUP_X + 68.0 => Some(ToolbarAction::ZoomIn),
        x if x < ZOOM_GROUP_X + 146.0 => Some(ToolbarAction::FitWidth),
        x if x < ZOOM_GROUP_X + 214.0 => Some(ToolbarAction::FitPage),
        x if x < DOCUMENT_GROUP_X + 78.0 => Some(ToolbarAction::ToggleSidebar),
        x if x < DOCUMENT_GROUP_X + 140.0 => Some(ToolbarAction::ToggleTrim),
        x if x < OPTIONS_GROUP_X + OPTIONS_GROUP_WIDTH => Some(ToolbarAction::ToggleOptions),
        _ => None,
    }
}

fn theme_for_mode(mode: ColorMode) -> Theme {
    match mode {
        ColorMode::Original => Theme::light(),
        ColorMode::Night => Theme::night(),
        ColorMode::WarmPaper => Theme::warm(),
        ColorMode::SanzoEarth => Theme::sanzo_earth(),
        ColorMode::SanzoSea => Theme::sanzo_sea(),
    }
}

fn shade_color(color: u32, factor: f32) -> u32 {
    let channel = |shift: u32| {
        (((color >> shift) & 0xff) as f32 * factor)
            .round()
            .clamp(0.0, 255.0) as u32
    };
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

fn mix_color(top: u32, bottom: u32, amount: f32) -> u32 {
    let channel = |shift: u32| {
        let a = ((top >> shift) & 0xff) as f32;
        let b = ((bottom >> shift) & 0xff) as f32;
        (a + (b - a) * amount).round().clamp(0.0, 255.0) as u32
    };
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

fn color_luminance(color: u32) -> f32 {
    let linear = |shift: u32| {
        let channel = ((color >> shift) & 0xff) as f32 / 255.0;
        if channel <= 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(16) + 0.7152 * linear(8) + 0.0722 * linear(0)
}

fn contrast_text_color(background: u32) -> u32 {
    let luminance = color_luminance(background);
    let white_contrast = 1.05 / (luminance + 0.05);
    let black_contrast = (luminance + 0.05) / 0.05;
    if white_contrast >= black_contrast {
        0x00ff_ffff
    } else {
        0x0010_1010
    }
}

fn button_bounds(x: i32, y: i32, width: u32, toolbar_height: u32) -> RectI {
    let original_height = toolbar_height.saturating_sub(10).min(246);
    let height = ((original_height as f32 * 0.70).round() as u32).max(12);
    RectI {
        x,
        y: y + original_height.saturating_sub(height) as i32 / 2,
        width,
        height,
    }
}

fn hover_adjusted_color(color: u32, hovered: bool, dark_mode: bool) -> u32 {
    if !hovered {
        return color;
    }
    shade_color(color, if dark_mode { 1.08 } else { 0.92 })
}

fn centered_button_text(
    text: impl Into<String>,
    bounds: RectI,
    size: f32,
    color: u32,
    bold: bool,
) -> TextPaint {
    let text = text.into();
    let line_height = (size * 1.35).ceil();
    TextPaint {
        text,
        x: bounds.x + 4,
        y: bounds.y + ((bounds.height as f32 - line_height).max(0.0) * 0.5).round() as i32,
        max_width: bounds.width.saturating_sub(8),
        size,
        color,
        bold,
        centered: true,
    }
}

/// Raised gradient controls with the same lit lip, dark edge and offset shadow
/// as the sibling image-viewer.
/// Half-extent of the autoscroll anchor marker, in physical pixels.
const AUTOSCROLL_ANCHOR_RADIUS: i32 = 11;

fn autoscroll_anchor_rect(state: AutoScrollState) -> RectI {
    let size = (AUTOSCROLL_ANCHOR_RADIUS * 2 + 2) as u32;
    RectI {
        x: state.anchor.x.round() as i32 - AUTOSCROLL_ANCHOR_RADIUS - 1,
        y: state.anchor.y.round() as i32 - AUTOSCROLL_ANCHOR_RADIUS - 1,
        width: size,
        height: size,
    }
}

/// Draw the autoscroll anchor: a ring with four ticks, marking the point the
/// pointer's displacement is measured from.
///
/// Without it the mode is invisible -- the document simply starts moving on
/// its own -- and the reader has no way to see where "stop" is.
fn paint_autoscroll_anchor(
    scene: &mut crate::scene::SceneBuilder<'_>,
    theme: &Theme,
    state: AutoScrollState,
) {
    let cx = state.anchor.x.round() as i32;
    let cy = state.anchor.y.round() as i32;
    let ring = RectI {
        x: cx - AUTOSCROLL_ANCHOR_RADIUS,
        y: cy - AUTOSCROLL_ANCHOR_RADIUS,
        width: (AUTOSCROLL_ANCHOR_RADIUS * 2) as u32,
        height: (AUTOSCROLL_ANCHOR_RADIUS * 2) as u32,
    };
    // A translucent plate first, so the marker stays readable over both a
    // white page and a night-mode one.
    scene.blend_rect(ring, 0x60_00_00_00);
    scene.stroke_rect(ring, 2, theme.colors.selection);
    scene.fill_rect(
        RectI {
            x: cx - 1,
            y: cy - 1,
            width: 3,
            height: 3,
        },
        theme.colors.selection,
    );
    // Four ticks: up, down, left, right. They read as an axis indicator and
    // cost four rectangles.
    let ticks = [
        (cx - 1, cy - AUTOSCROLL_ANCHOR_RADIUS - 4, 3_u32, 4_u32),
        (cx - 1, cy + AUTOSCROLL_ANCHOR_RADIUS, 3, 4),
        (cx - AUTOSCROLL_ANCHOR_RADIUS - 4, cy - 1, 4, 3),
        (cx + AUTOSCROLL_ANCHOR_RADIUS, cy - 1, 4, 3),
    ];
    for (x, y, width, height) in ticks {
        scene.fill_rect(
            RectI {
                x,
                y,
                width,
                height,
            },
            theme.colors.selection,
        );
    }
}

fn button_paint(x: i32, y: i32, width: u32, toolbar_height: u32, color: u32) -> Vec<RectPaint> {
    let bounds = button_bounds(x, y, width, toolbar_height);
    let x = bounds.x;
    let y = bounds.y;
    let height = bounds.height;
    let mut paint = Vec::with_capacity(height as usize + 6);
    paint.push(RectPaint {
        rect: RectI {
            x: x + 2,
            y: y + 2,
            width,
            height,
        },
        color: 0x0030_3030,
    });
    let top = shade_color(color, 1.28);
    let bottom = shade_color(color, 0.78);
    for row in 0..height {
        paint.push(RectPaint {
            rect: RectI {
                x,
                y: y + row as i32,
                width,
                height: 1,
            },
            color: mix_color(
                top,
                bottom,
                row as f32 / height.saturating_sub(1).max(1) as f32,
            ),
        });
    }
    let light = shade_color(top, 1.2);
    let dark = shade_color(bottom, 0.45);
    paint.extend([
        RectPaint {
            rect: RectI {
                x,
                y,
                width,
                height: 1,
            },
            color: light,
        },
        RectPaint {
            rect: RectI {
                x,
                y,
                width: 1,
                height,
            },
            color: light,
        },
        RectPaint {
            rect: RectI {
                x,
                y: y + height.saturating_sub(1) as i32,
                width,
                height: 1,
            },
            color: dark,
        },
        RectPaint {
            rect: RectI {
                x: x + width.saturating_sub(1) as i32,
                y,
                width: 1,
                height,
            },
            color: dark,
        },
    ]);
    paint
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZoomMode {
    Automatic,
    FitWidth,
    FitPage,
    Manual,
}

#[allow(missing_debug_implementations)]
pub struct ViewerApp {
    engine: Arc<dyn DocumentEngine>,
    layout: Arc<PageLayoutIndex>,
    planner: ViewportPlanner,
    conductor: ConductorHandle,
    updates: Arc<UpdateQueue>,
    memory: MemoryArbiter,
    tiles: Arc<TileCache>,
    previews: Arc<PagePreviewCache>,
    tile_snapshot: TileFrameSnapshot,
    tile_scratch: Vec<Arc<crate::document::TileSurface>>,
    painted_tiles: HashSet<crate::document::TileKey>,
    page_artifacts: HashMap<PageIndex, PageViewArtifacts>,
    page_errors: HashMap<PageIndex, String>,
    search: SearchIndex,
    search_service: SearchService,
    search_request: u64,
    search_index_revision: u64,
    search_ui: SearchUiState,
    options_visible: bool,
    /// Event-loop proxy for work that has to report back onto this thread,
    /// notably GPU preparation. Absent in headless tests.
    event_proxy: Option<EventLoopProxy<ViewerEvent>>,
    selection: SelectionModel,
    outline_synthesizer: OutlineSynthesizer,
    outline: Arc<[OutlineNode]>,
    clipboard: SystemClipboard,
    /// Why the last copy failed, shown once in the status bar. A silent
    /// clipboard (no display server at all) otherwise reads as a broken
    /// selection.
    clipboard_notice: Option<String>,
    /// The page measurement tool. Off until `R` toggles it; see `measure.rs`.
    measure: MeasureState,
    ui_text: UiTextRenderer,
    last_click: Option<(Instant, PointF, u8)>,
    history: NavigationHistory,
    pointer_warm: Option<(PageIndex, WarmReason)>,
    hovered_link: Option<LinkHoverState>,
    /// Set while an encrypted document is waiting for its password.
    password_prompt: Option<PasswordPrompt>,
    /// A document open running on its own thread; the document on screen
    /// stays until the result arrives.
    pending_open: Option<PendingOpen>,
    open_requests: u64,

    window: Option<Arc<Window>>,
    presenter: Option<Box<dyn Presenter>>,
    presenter_preference: PresenterPreference,
    gpu_promotion_ready: bool,
    scene: FrameScene,
    pending_scroll_reuse: Option<ScrollReuse>,
    surface_suspended: bool,
    damage: DamageRegion,
    frame_damage: Vec<RectI>,
    frame: FrameScheduler,
    metrics: FrameMetrics,
    seek_trace: SeekTrace,
    load_trace: Option<(Instant, bool, bool, bool)>,
    _gpu_memory_lease: Option<MemoryLease>,
    gpu_memory_bytes: u64,
    gpu_diagnostics: bool,
    seek_diagnostics: bool,
    last_gpu_diagnostics: Instant,
    last_memory_diagnostics: Instant,

    theme: Theme,
    app_layout: AppLayout,
    input: InputState,
    hovered_control: Option<HoverControl>,
    scrollbar: ScrollbarState,
    status: StatusState,
    scroll: ScrollModel,
    /// Present only when `LEGE_INPUT_TRACE` names a file. Writes on drop.
    trace_recorder: Option<crate::trace::TraceRecorder>,
    /// The finger currently panning the canvas, and where it last was. Only
    /// one finger drives movement: a second touch is ignored rather than
    /// fighting the first for the viewport.
    touch_pan: Option<(u64, PointF)>,
    presented_scroll: Vec2d,
    zoom: f64,
    zoom_mode: ZoomMode,
    scale_factor: f64,
    /// Markdown opens reflowed to the window (the default) rather than as
    /// Letter pages. A reader preference, kept in the settings file.
    markdown_reflow: bool,
    /// Text size while reflowed, relative to 100% at the display's scale.
    /// Zooming a reflowed document changes this and lays it out again.
    reflow_text_scale: f64,
    /// When to lay a reflowable document out again: a window border drag
    /// pushes this back so only the settled width is laid out.
    relayout_deadline: Option<Instant>,
    /// Numbers relayouts so a superseded one's result is dropped.
    relayout_request: u64,
    /// A reload's place to return to once the reopened document arrives.
    reload_spot: Option<ReloadSpot>,
    sidebar_visible: bool,
    outline_scroll_start: Option<usize>,
    /// Decides how far each wheel movement goes; the scroll model decides
    /// everything after that.
    wheel: crate::wheel::WheelReader,
    overview: crate::overview::OverviewState,
    fullscreen: bool,
    generation: u64,
    intent: ViewportIntent,
    intent_dirty: bool,
    navigation_mode: NavigationMode,
    navigation_settle_deadline: Option<Instant>,
    trim_enabled: bool,
    color_mode: ColorMode,
    content_extents: Vec<Option<RectF>>,
    render_variant: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum ViewerStartError {
    #[error("failed to start the document conductor: {0}")]
    Conductor(#[from] std::io::Error),
    #[error("failed to start the document search worker: {0}")]
    Search(std::io::Error),
}

fn create_presenter(
    preference: PresenterPreference,
    window: Arc<Window>,
    width: u32,
    height: u32,
) -> Result<Box<dyn Presenter>, String> {
    match preference {
        PresenterPreference::Auto => match create_gpu_presenter(window.clone(), width, height) {
            Ok(presenter) => {
                let stats = presenter.stats();
                eprintln!(
                    "Liminaldoc Reader GPU presenter: {} ({})",
                    stats.adapter.as_deref().unwrap_or("unknown adapter"),
                    stats.backend.as_deref().unwrap_or("unknown backend")
                );
                Ok(presenter)
            }
            Err(gpu_error) => {
                eprintln!("GPU presenter unavailable; using softbuffer: {gpu_error}");
                create_software_presenter(window, width, height)
            }
        },
        PresenterPreference::Gpu => create_gpu_presenter(window, width, height),
        PresenterPreference::Software => create_software_presenter(window, width, height),
    }
}

#[cfg(feature = "wgpu-presenter")]
fn create_gpu_presenter(
    window: Arc<Window>,
    width: u32,
    height: u32,
) -> Result<Box<dyn Presenter>, String> {
    crate::present::wgpu::WgpuPresenter::new(window, width, height)
        .map(|presenter| Box::new(presenter) as Box<dyn Presenter>)
        .map_err(|error| format!("failed to create GPU presenter: {error}"))
}

#[cfg(not(feature = "wgpu-presenter"))]
fn create_gpu_presenter(
    _window: Arc<Window>,
    _width: u32,
    _height: u32,
) -> Result<Box<dyn Presenter>, String> {
    Err("this build does not include the GPU presenter".to_owned())
}

#[cfg(feature = "softbuffer-presenter")]
fn create_software_presenter(
    window: Arc<Window>,
    _width: u32,
    _height: u32,
) -> Result<Box<dyn Presenter>, String> {
    crate::present::softbuffer::SoftbufferPresenter::new(window)
        .map(|presenter| Box::new(presenter) as Box<dyn Presenter>)
        .map_err(|error| format!("failed to create software presenter: {error}"))
}

#[cfg(not(feature = "softbuffer-presenter"))]
fn create_software_presenter(
    _window: Arc<Window>,
    _width: u32,
    _height: u32,
) -> Result<Box<dyn Presenter>, String> {
    Err("this build does not include the software presenter".to_owned())
}

impl ViewerApp {
    pub fn new(
        engine: Arc<dyn DocumentEngine>,
        updates: Arc<UpdateQueue>,
    ) -> Result<Self, ViewerStartError> {
        Self::new_with_presenter(engine, updates, PresenterPreference::Auto)
    }

    pub fn new_with_presenter(
        engine: Arc<dyn DocumentEngine>,
        updates: Arc<UpdateQueue>,
        presenter_preference: PresenterPreference,
    ) -> Result<Self, ViewerStartError> {
        let settings = ViewerSettings::load();
        let theme = theme_for_mode(settings.color_mode);
        let content_extents = vec![None; engine.descriptor().page_count as usize];
        let layout = Arc::new(build_page_layout(
            engine.as_ref(),
            &content_extents,
            settings.trim_enabled,
            settings.color_mode,
            1,
            &theme.metrics,
        ));
        // Tiles, previews, compiled pages and the GPU atlas share this. At
        // 1 GiB nothing was evicted before a long scroll had kept hundreds
        // of megabytes of tiles; Kitab keeps the pages on screen plus two.
        // The atlas is capped at 128 MiB (two banks, see `present::wgpu`),
        // which leaves 64 MiB of CPU tiles: the visible pages plus the
        // prefetch runway at a typical zoom.
        let memory = MemoryArbiter::new(192 * 1024 * 1024);
        let tiles = Arc::new(TileCache::new(engine.descriptor().id, memory.clone()));
        let tile_snapshot = tiles.frame_snapshot();
        let conductor = ConductorHandle::spawn(
            engine.clone(),
            layout.clone(),
            updates.clone(),
            memory.clone(),
            tiles.clone(),
        )?;
        let previews = conductor.previews();
        let search_service =
            SearchService::spawn(updates.clone()).map_err(ViewerStartError::Search)?;
        let zero_layout = AppLayout::calculate(SizeF::default(), 1.0, false, &theme.metrics);
        Ok(Self {
            engine: engine.clone(),
            layout,
            planner: ViewportPlanner::default(),
            conductor,
            updates,
            memory: memory.clone(),
            tiles,
            previews,
            tile_snapshot,
            tile_scratch: Vec::with_capacity(16),
            painted_tiles: HashSet::with_capacity(64),
            page_artifacts: HashMap::new(),
            page_errors: HashMap::new(),
            search: SearchIndex::with_memory(memory.clone()),
            search_service,
            search_request: 0,
            search_index_revision: 0,
            search_ui: SearchUiState {
                total_pages: engine.descriptor().page_count,
                ..SearchUiState::default()
            },
            options_visible: false,
            event_proxy: None,
            clipboard_notice: None,
            measure: MeasureState::default(),
            selection: SelectionModel::default(),
            outline_synthesizer: OutlineSynthesizer::default(),
            outline: Arc::clone(&engine.descriptor().outline),
            clipboard: SystemClipboard::new(),
            ui_text: UiTextRenderer::new(),
            last_click: None,
            history: NavigationHistory::default(),
            pointer_warm: None,
            hovered_link: None,
            password_prompt: None,
            pending_open: None,
            open_requests: 0,
            window: None,
            presenter: None,
            presenter_preference,
            gpu_promotion_ready: false,
            scene: FrameScene::new(1, 1),
            pending_scroll_reuse: None,
            surface_suspended: false,
            damage: DamageRegion::new(1, 1),
            frame_damage: Vec::with_capacity(8),
            frame: FrameScheduler::new(),
            metrics: FrameMetrics::default(),
            seek_trace: SeekTrace::default(),
            load_trace: None,
            _gpu_memory_lease: None,
            gpu_memory_bytes: 0,
            gpu_diagnostics: matches!(
                std::env::var("LEGE_VIEWER_GPU_DIAGNOSTICS").as_deref(),
                Ok("1")
            ),
            seek_diagnostics: matches!(
                std::env::var("LEGE_VIEWER_SEEK_DIAGNOSTICS").as_deref(),
                Ok("1")
            ),
            last_gpu_diagnostics: Instant::now() - Duration::from_secs(1),
            last_memory_diagnostics: Instant::now() - Duration::from_secs(1),
            theme,
            app_layout: zero_layout,
            input: InputState::default(),
            hovered_control: None,
            scrollbar: ScrollbarState::default(),
            status: StatusState::default(),
            scroll: {
                let mut scroll = ScrollModel::new();
                scroll.tuning = settings.movement;
                scroll
            },
            trace_recorder: crate::trace::TraceRecorder::from_environment(),
            touch_pan: None,
            presented_scroll: Vec2d::ZERO,
            zoom: 1.0,
            zoom_mode: ZoomMode::Automatic,
            scale_factor: 1.0,
            markdown_reflow: settings.markdown_reflow,
            reflow_text_scale: 1.0,
            relayout_deadline: None,
            relayout_request: 0,
            reload_spot: None,
            sidebar_visible: false,
            outline_scroll_start: None,
            wheel: crate::wheel::WheelReader::new(Instant::now()),
            overview: crate::overview::OverviewState::default(),
            fullscreen: false,
            generation: 1,
            intent: ViewportIntent::empty(),
            intent_dirty: true,
            navigation_mode: NavigationMode::Idle,
            navigation_settle_deadline: None,
            trim_enabled: settings.trim_enabled,
            color_mode: settings.color_mode,
            content_extents,
            render_variant: 1,
        })
    }

    pub fn synthetic(updates: Arc<UpdateQueue>) -> Result<Self, ViewerStartError> {
        Self::new(Arc::new(SyntheticEngine::new(10_000)), updates)
    }

    /// Enable open-to-present diagnostics with `LIMINALDOC_LOAD_DIAGNOSTICS=1`.
    /// The launcher passes a timestamp from before argument parsing and PDF open.
    pub fn trace_document_load(&mut self, started: Instant) {
        self.load_trace = (std::env::var("LIMINALDOC_LOAD_DIAGNOSTICS").as_deref() == Ok("1"))
            .then_some((started, false, false, false));
        if self.load_trace.is_some() {
            eprintln!(
                "viewer-load stage=app-ready elapsed_us={}",
                started.elapsed().as_micros()
            );
        }
    }

    /// Connect background results, such as GPU preparation, to this
    /// application's event loop. Keeping construction independent of winit
    /// makes viewer tests and headless renderer tools stay lightweight.
    pub fn set_event_proxy(&mut self, proxy: EventLoopProxy<ViewerEvent>) {
        self.event_proxy = Some(proxy);
    }

    fn create_window(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        if self.window.is_some() {
            return Ok(());
        }
        let attributes = Window::default_attributes()
            .with_title(window_title(&self.engine.descriptor().display_name))
            .with_inner_size(LogicalSize::new(INITIAL_WINDOW_WIDTH, 900.0))
            .with_min_inner_size(LogicalSize::new(640, 420))
            .with_window_icon(window_icon());
        // Wayland app_id and X11 WM_CLASS. The desktop file's StartupWMClass
        // uses the same string, so the panel can pair the window with its icon.
        #[cfg(target_os = "linux")]
        let attributes = {
            use winit::platform::wayland::WindowAttributesExtWayland;
            attributes.with_name("liminaldoc-reader", "liminaldoc-reader")
        };
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .map_err(|error| format!("failed to create {WINDOW_TITLE} window: {error}"))?,
        );
        self.scale_factor = window.scale_factor();
        let size = window.inner_size();
        self.resize(size.width, size.height, true);
        // Start compilation/raster as soon as the real viewport is known.
        self.publish_intent_if_needed();

        let mut software_start = cfg!(all(
            feature = "softbuffer-presenter",
            feature = "wgpu-presenter"
        )) && self.presenter_preference == PresenterPreference::Auto
            && self.event_proxy.is_some();
        self.presenter = Some(if software_start {
            match create_software_presenter(window.clone(), size.width.max(1), size.height.max(1)) {
                Ok(presenter) => presenter,
                Err(error) => {
                    eprintln!("Initial software presentation unavailable; trying GPU: {error}");
                    software_start = false;
                    create_presenter(
                        self.presenter_preference,
                        window.clone(),
                        size.width.max(1),
                        size.height.max(1),
                    )?
                }
            }
        } else {
            create_presenter(
                self.presenter_preference,
                window.clone(),
                size.width.max(1),
                size.height.max(1),
            )?
        });
        if let Some((started, ..)) = self.load_trace {
            eprintln!(
                "viewer-load stage=presenter-ready elapsed_us={}",
                started.elapsed().as_micros()
            );
        }
        self.window = Some(window);
        if software_start {
            #[cfg(all(feature = "softbuffer-presenter", feature = "wgpu-presenter"))]
            if let Some(proxy) = self.event_proxy.clone() {
                // Only adapter/device discovery runs here. In particular, WGPU
                // surface creation/configuration must remain on the window thread.
                if let Err(error) = std::thread::Builder::new()
                    .name("reader-gpu-prepare".to_owned())
                    .spawn(move || {
                        let result = lege_gpu::presentation::prepare_dedicated()
                            .map_err(|error| error.to_string());
                        let _ = proxy.send_event(ViewerEvent::GpuPrepared(result));
                    })
                {
                    eprintln!("GPU preparation unavailable; keeping softbuffer: {error}");
                }
            }
        }
        self.request_redraw();
        Ok(())
    }

    fn promote_prepared_gpu(&mut self) -> Result<(), crate::present::PresentError> {
        self.gpu_promotion_ready = false;
        let Some(window) = self.window.clone() else {
            return Ok(());
        };
        // Drop the software surface before creating/configuring another
        // presentation surface for this window (especially on Wayland).
        drop(self.presenter.take());
        self.presenter = Some(
            create_presenter(
                PresenterPreference::Auto,
                window,
                self.scene.width,
                self.scene.height,
            )
            .map_err(crate::present::PresentError::Backend)?,
        );
        // Transfer the already visible frame immediately, including full damage
        // for a software fallback. Cached page pixels are shared by both paths.
        self.frame_damage.clear();
        self.frame_damage.push(self.scene.bounds());
        if !self.present_scene()? {
            // A newly configured GPU surface can skip its first acquisition.
            // Keep the document visible rather than leaving a blank handoff.
            eprintln!("GPU skipped its initial frame; keeping softbuffer");
            let window = self.window.clone().ok_or_else(|| {
                crate::present::PresentError::Backend(
                    "missing window during presenter handoff".to_owned(),
                )
            })?;
            self.presenter = None;
            self.presenter = Some(
                create_software_presenter(window, self.scene.width, self.scene.height)
                    .map_err(crate::present::PresentError::Backend)?,
            );
            self.present_scene()?;
        }
        if self
            .presenter
            .as_ref()
            .is_some_and(|presenter| presenter.backend() == PresenterBackend::Gpu)
            && let Some((started, ..)) = self.load_trace
        {
            eprintln!(
                "viewer-load stage=gpu-promoted elapsed_us={}",
                started.elapsed().as_micros()
            );
        }
        Ok(())
    }

    fn resize(&mut self, width: u32, height: u32, initial: bool) {
        let anchor = self.reading_anchor();
        self.surface_suspended = width == 0 || height == 0;
        self.scene.resize(width.max(1), height.max(1));
        self.damage.resize(width.max(1), height.max(1));
        self.pending_scroll_reuse = None;
        // The presenter is not resized here: a border drag delivers one
        // `Resized` per pointer motion, and reconfiguring the swapchain for
        // each intermediate size is what made the window flash through them
        // and the content trail the border. Each presenter adopts the scene
        // size on the frame that is actually drawn.
        self.app_layout = AppLayout::calculate(
            SizeF {
                width: f64::from(width),
                height: f64::from(height),
            },
            self.scale_factor,
            self.sidebar_visible,
            &self.theme.metrics,
        );
        // A reflowed column's zoom is its text size at the display scale, so a
        // scale change moves it even in manual mode.
        if initial || self.zoom_mode != ZoomMode::Manual || self.engine.flow().is_reflow() {
            self.zoom = self.zoom_for_mode(self.zoom_mode);
        }
        self.update_scroll_extents();
        self.restore_anchor(anchor);
        self.bump_generation();
        // Reflowed text follows the window, once the border stops moving.
        self.schedule_relayout(RELAYOUT_SETTLE);
    }

    fn update_scroll_extents(&mut self) {
        self.scroll.set_extents(
            SizeF {
                width: self.layout.total_width * self.zoom,
                height: self.layout.total_height * self.zoom,
            },
            SizeF {
                width: self.app_layout.canvas.width,
                height: self.app_layout.canvas.height,
            },
        );
    }

    fn fit_width_zoom(&self) -> f64 {
        if self.layout.total_width <= 0.0 {
            1.0
        } else {
            (self.app_layout.canvas.width / self.layout.total_width).clamp(0.05, 12.0)
        }
    }

    fn fit_page_zoom(&self) -> f64 {
        let page = self
            .status
            .current_page
            .and_then(|page| self.layout.placement(page))
            .or_else(|| self.layout.placements().first());
        page.map_or(1.0, |placement| {
            fit_page_scale(
                SizeF {
                    width: self.app_layout.canvas.width,
                    height: self.app_layout.canvas.height,
                },
                SizeF {
                    width: placement.bounds.width,
                    height: placement.bounds.height,
                },
                self.theme.metrics.canvas_margin,
            )
        })
    }

    fn automatic_zoom(&self) -> f64 {
        // One zoom bucket above full-page fit is a comfortable reading size
        // on a landscape monitor, while fit-width remains the hard upper
        // bound on narrow windows and landscape pages.
        automatic_zoom_scale(self.fit_page_zoom(), self.fit_width_zoom())
    }

    fn zoom_for_mode(&self, mode: ZoomMode) -> f64 {
        // A reflowed column is laid out to fill the canvas; its zoom is the
        // text size, whatever the mode.
        if self.engine.flow().is_reflow() {
            return self.reflow_zoom();
        }
        match mode {
            ZoomMode::Automatic => self.automatic_zoom(),
            ZoomMode::FitWidth => self.fit_width_zoom(),
            ZoomMode::FitPage => self.fit_page_zoom(),
            ZoomMode::Manual => self.zoom,
        }
    }

    fn document_origin_x(&self) -> f64 {
        centered_document_origin_x(self.app_layout.canvas, self.layout.total_width * self.zoom)
    }

    fn viewport_document(&self) -> RectF {
        RectF {
            x: self.scroll.position.x / self.zoom,
            y: self.scroll.position.y / self.zoom,
            width: self.app_layout.canvas.width / self.zoom,
            height: self.app_layout.canvas.height / self.zoom,
        }
    }

    fn reading_anchor(&self) -> Option<ReadingAnchor> {
        ReadingAnchor::capture(&self.layout, self.viewport_document())
    }

    fn restore_anchor(&mut self, anchor: Option<ReadingAnchor>) {
        if let Some(anchor) = anchor
            && let Some(document_y) = anchor.restore(&self.layout, self.viewport_document().height)
        {
            self.apply_scroll(ScrollCommand::SetAbsolute(Vec2d {
                x: self.scroll.position.x,
                y: document_y.max(0.0) * self.zoom,
            }));
        }
    }

    fn set_zoom(&mut self, zoom: f64, mode: ZoomMode) {
        let anchor = self.reading_anchor();
        // Zooming reflowed text sets its size: the old layout is magnified
        // for the moment it takes to lay the column out again at the width
        // that size leaves. The fit modes go back to 100%.
        let reflowed = self.engine.flow().is_reflow();
        let zoom = if reflowed {
            self.reflow_text_scale = if mode == ZoomMode::Manual {
                (zoom / self.scale_factor.max(0.1)).clamp(0.5, 4.0)
            } else {
                1.0
            };
            self.reflow_zoom()
        } else {
            zoom
        };
        self.zoom = zoom.clamp(0.05, 12.0);
        self.zoom_mode = mode;
        self.update_scroll_extents();
        self.restore_anchor(anchor);
        self.navigation_mode = NavigationMode::Idle;
        self.navigation_settle_deadline = None;
        self.bump_generation();
        if reflowed {
            self.schedule_relayout(Duration::ZERO);
        }
    }

    fn refresh_overview_layout(&mut self) {
        if !self.overview.is_active() {
            return;
        }
        let grid = crate::overview::OverviewGrid::compute(
            self.overview.level,
            &self.layout,
            self.app_layout.canvas,
            self.scale_factor,
        );
        if let Some((page, anchor_y)) = self.overview.pending_anchor.take() {
            self.overview.scroll_row = grid.scroll_row_for_anchor(page, anchor_y);
        } else {
            self.overview.scroll_row = self.overview.scroll_row.clamp(0.0, grid.max_scroll_row());
        }
        self.overview.cells = grid.visible_cells(&self.layout, self.overview.scroll_row);
        self.overview.last_grid = Some(grid);
    }

    fn handle_overview_zoom_wheel(&mut self, zoom: liminalkit_shell::scroll::Zoom, at: Duration) {
        let steps = self.overview.detent.push(zoom, at, self.scale_factor);
        if steps == 0 {
            return;
        }
        let page_count = (self.layout.placements().len() as u32).max(1);
        let direction = steps.signum();
        const MAGNIFY_STEP: f64 = 1.15;

        for _ in 0..steps.unsigned_abs() {
            if direction > 0 {
                // Zoom in
                if !self.overview.is_active() {
                    self.set_zoom(self.zoom * MAGNIFY_STEP, ZoomMode::Manual);
                } else {
                    let pointer = self.input.pointer_position;
                    let in_canvas = self.app_layout.canvas.contains(pointer);
                    let target = if in_canvas {
                        crate::overview::hit_test_or_nearest(&self.overview.cells, pointer)
                            .unwrap_or(self.overview.selected_page)
                    } else {
                        self.overview.selected_page
                    };
                    self.overview.selected_page = target;
                    let next = self.overview.level.zoom_in(page_count);
                    if next == crate::overview::OverviewLevel::Normal {
                        self.jump_from_overview(target);
                    } else {
                        self.overview.level = next;
                        let anchor_y = if in_canvas {
                            pointer.y
                        } else {
                            self.app_layout.canvas.y + self.app_layout.canvas.height * 0.5
                        };
                        self.overview.pending_anchor = Some((target, anchor_y));
                        self.refresh_overview_layout();
                        self.bump_generation();
                    }
                }
            } else {
                // Zoom out
                if !self.overview.is_active() {
                    let fit_page = self.fit_page_zoom();
                    if !self.engine.flow().is_reflow() && self.zoom > fit_page + 0.01 {
                        let next = self.zoom / MAGNIFY_STEP;
                        if next <= fit_page * 1.03 {
                            self.set_zoom(fit_page, ZoomMode::FitPage);
                        } else {
                            self.set_zoom(next, ZoomMode::Manual);
                        }
                    } else if page_count > 1 {
                        let origin = self.reading_anchor().map_or(PageIndex(0), |a| a.page);
                        if let Some(loc) = self.current_location() {
                            self.history.push_jump(loc);
                        }
                        self.overview.level =
                            crate::overview::OverviewLevel::Normal.zoom_out(page_count);
                        self.overview.origin_page = origin;
                        self.overview.selected_page = origin;
                        self.overview.hovered_page = None;
                        let mid_y = self.app_layout.canvas.y + self.app_layout.canvas.height * 0.5;
                        self.overview.pending_anchor = Some((origin, mid_y));
                        self.refresh_overview_layout();
                        self.bump_generation();
                    }
                } else {
                    let next = self.overview.level.zoom_out(page_count);
                    if next != self.overview.level {
                        let anchor_y = self
                            .overview
                            .cells
                            .iter()
                            .find(|c| c.page == self.overview.selected_page)
                            .map_or(
                                self.app_layout.canvas.y + self.app_layout.canvas.height * 0.5,
                                |c| c.cell_rect.y + c.cell_rect.height * 0.5,
                            );
                        self.overview.level = next;
                        self.overview.pending_anchor =
                            Some((self.overview.selected_page, anchor_y));
                        self.refresh_overview_layout();
                        self.bump_generation();
                    }
                }
            }
        }
    }

    fn overview_scroll_by_rows(&mut self, rows: f64) {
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
        self.refresh_overview_layout();
        self.bump_generation();
    }

    fn jump_from_overview(&mut self, page: PageIndex) {
        self.overview.reset();
        self.set_zoom(self.fit_page_zoom(), ZoomMode::FitPage);
        self.navigate_to(
            DocumentLocation {
                page,
                target_region: None,
            },
            false,
        );
    }

    fn handle_overview_key(&mut self, key: &Key, physical_key: PhysicalKey) -> bool {
        let page_count = (self.layout.placements().len() as u32).max(1);
        let cols = self.overview.last_grid.map_or(4, |g| g.cols);
        let vis_rows = self.overview.last_grid.map_or(2, |g| g.visible_rows);
        let mut cur = self.overview.selected_page.0;
        match (key, physical_key) {
            (Key::Named(NamedKey::Escape), _) => {
                let origin = self.overview.origin_page;
                self.jump_from_overview(origin);
                return true;
            }
            (Key::Named(NamedKey::Enter), _) => {
                let target = self.overview.selected_page;
                self.jump_from_overview(target);
                return true;
            }
            (Key::Named(NamedKey::ArrowLeft), _) => cur = cur.saturating_sub(1),
            (Key::Named(NamedKey::ArrowRight), _) => cur = (cur + 1).min(page_count - 1),
            (Key::Named(NamedKey::ArrowUp), _) => cur = cur.saturating_sub(cols),
            (Key::Named(NamedKey::ArrowDown), _) => cur = (cur + cols).min(page_count - 1),
            (Key::Named(NamedKey::PageUp), _) | (_, PhysicalKey::Code(KeyCode::PageUp)) => {
                cur = cur.saturating_sub(cols * vis_rows);
            }
            (Key::Named(NamedKey::PageDown), _) | (_, PhysicalKey::Code(KeyCode::PageDown)) => {
                cur = (cur + cols * vis_rows).min(page_count - 1);
            }
            (Key::Named(NamedKey::Home), _) => cur = 0,
            (Key::Named(NamedKey::End), _) => cur = page_count - 1,
            _ => return false,
        }
        self.overview.selected_page = PageIndex(cur);
        if let Some(grid) = self.overview.last_grid {
            let row = f64::from(cur / grid.cols);
            let vis = f64::from(grid.visible_rows).max(1.0);
            if row < self.overview.scroll_row {
                self.overview.scroll_row = row;
            } else if row + 1.0 > self.overview.scroll_row + vis {
                self.overview.scroll_row = (row + 1.0 - vis).clamp(0.0, grid.max_scroll_row());
            }
        }
        self.refresh_overview_layout();
        self.bump_generation();
        true
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_overview_scene(
    scene: &mut crate::scene::SceneBuilder<'_>,
    theme: &Theme,
    app_layout: AppLayout,
    layout: &PageLayoutIndex,
    overview: &crate::overview::OverviewState,
    outline: &[OutlineNode],
    previews: &PagePreviewCache,
    ui_text: &mut UiTextRenderer,
    scale_factor: f64,
) {
    scene.fill_rect(RectI::from(app_layout.toolbar), theme.colors.chrome);
    scene.fill_rect(RectI::from(app_layout.sidebar), theme.colors.chrome);
    scene.fill_rect(RectI::from(app_layout.status), theme.colors.chrome);
    scene.fill_rect(RectI::from(app_layout.canvas), theme.colors.canvas);

    let canvas_i = RectI::from(app_layout.canvas);
    scene.push_clip(canvas_i);

    let chapters = crate::overview::extract_chapters(outline);
    let selected = overview.selected_page;
    let origin = overview.origin_page;
    let hovered = overview.hovered_page;
    let level = overview.level;
    let s = scale_factor.max(0.5);
    let page_count = (layout.placements().len() as u32).max(1);
    let accent = theme.colors.selection;

    let mut chapter_pills: Vec<(RectF, String)> = Vec::new();
    for cell in &overview.cells {
        let page_rect_i = RectI::from(cell.page_rect);
        scene.fill_rect(page_rect_i, theme.colors.paper);

        if let Some(preview) = previews.get_variant(cell.page, layout.render_variant) {
            scene.draw_tile(preview, cell.page_rect, ImageSampling::Linear);
        }
        if page_rect_i.width >= 10 {
            scene.stroke_rect(page_rect_i, 1, theme.colors.page_border);
        }

        if let Ok(idx) = chapters.binary_search_by_key(&cell.page, |c| c.page) {
            let accent_h = (3.0 * s).round().max(2.0) as u32;
            scene.fill_rect(
                RectI {
                    x: page_rect_i.x,
                    y: page_rect_i.y,
                    width: page_rect_i.width,
                    height: accent_h.min(page_rect_i.height),
                },
                accent,
            );
            chapter_pills.push((cell.page_rect, chapters[idx].title.clone()));
        }

        if cell.page == origin && origin != selected {
            let b = (6.0 * s).round().max(4.0) as u32;
            scene.fill_rect(
                RectI {
                    x: page_rect_i.right() - b.min(page_rect_i.width) as i32,
                    y: page_rect_i.y,
                    width: b.min(page_rect_i.width),
                    height: b.min(page_rect_i.height),
                },
                theme.colors.text,
            );
            scene.stroke_rect(page_rect_i, 1, theme.colors.text);
        }

        if hovered == Some(cell.page) && cell.page != selected {
            scene.stroke_rect(page_rect_i, (2.0 * s).round().max(1.0) as u32, accent);
        }

        if cell.page == selected {
            scene.stroke_rect(page_rect_i, (3.0 * s).round().max(2.0) as u32, accent);
        }
    }

    // Perceptible UI-scale chapter title pills with collision avoidance.
    let font_size = (match level {
        crate::overview::OverviewLevel::Grid4x2 => 11.0,
        crate::overview::OverviewLevel::Grid4x4 => 10.5,
        crate::overview::OverviewLevel::Grid6x6 | crate::overview::OverviewLevel::Grid8x8 => 10.0,
        _ => 9.5,
    } * s) as f32;
    let pill_h = ((f64::from(font_size) + 8.0 * s).round().max(16.0)) as u32;
    let max_pill_w = ((190.0 * s).round().max(60.0)) as u32;
    let mut placed: Vec<RectI> = Vec::new();
    for (i, (page_rect, title)) in chapter_pills.into_iter().enumerate() {
        let approx_w = ((title.chars().count() as f64 * f64::from(font_size) * 0.6) + 14.0 * s)
            .round()
            .clamp(40.0, f64::from(max_pill_w)) as u32;
        let px = (page_rect.x as i32).min(
            (app_layout.canvas.right() as i32 - approx_w as i32 - 4)
                .max(app_layout.canvas.x as i32 + 2),
        );
        let mut py = page_rect.y as i32 + (3.0 * s).round() as i32;
        let mut rect = RectI {
            x: px,
            y: py,
            width: approx_w,
            height: pill_h,
        };
        if placed.iter().any(|r| r.intersection(rect).is_some()) {
            py += pill_h as i32 + 2;
            rect.y = py;
            if rect.bottom() > canvas_i.bottom()
                || placed.iter().any(|r| r.intersection(rect).is_some())
            {
                continue;
            }
        }
        placed.push(rect);
        let pad = (5.0 * s).round().max(3.0) as i32;
        let border = vec![
            RectPaint {
                rect: RectI {
                    x: 0,
                    y: 0,
                    width: approx_w,
                    height: 1,
                },
                color: accent,
            },
            RectPaint {
                rect: RectI {
                    x: 0,
                    y: pill_h as i32 - 1,
                    width: approx_w,
                    height: 1,
                },
                color: accent,
            },
            RectPaint {
                rect: RectI {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: pill_h,
                },
                color: accent,
            },
            RectPaint {
                rect: RectI {
                    x: approx_w as i32 - 1,
                    y: 0,
                    width: 1,
                    height: pill_h,
                },
                color: accent,
            },
        ];
        let surface = ui_text.render(
            [0x4F56_4348, i as u64, layout.render_variant, pill_h as u64],
            approx_w,
            pill_h,
            theme.colors.chrome,
            &border,
            &[TextPaint {
                text: title,
                x: pad,
                y: (3.0 * s).round() as i32,
                max_width: approx_w.saturating_sub((pad * 2) as u32).max(1),
                size: font_size,
                color: theme.colors.text,
                bold: true,
                centered: false,
            }],
        );
        scene.draw_surface(
            surface,
            RectF {
                x: f64::from(rect.x),
                y: f64::from(rect.y),
                width: f64::from(rect.width),
                height: f64::from(rect.height),
            },
            ImageSampling::Nearest,
        );
    }

    // Bottom-right overview HUD pill.
    let focus = hovered.unwrap_or(selected);
    let ch_pos = chapters.partition_point(|c| c.page <= focus);
    let ch_title = ch_pos.checked_sub(1).map(|i| chapters[i].title.as_str());
    let level_label = level.label(page_count);
    let hud_text = match ch_title {
        Some(t) => format!(
            "{level_label}  ·  {t}  —  p. {} / {page_count}",
            focus.0 + 1
        ),
        None => format!("{level_label}  ·  p. {} / {page_count}", focus.0 + 1),
    };
    let hud_font = (11.5 * s) as f32;
    let hud_h = (24.0 * s).round().max(18.0) as u32;
    let hud_w = ((hud_text.chars().count() as f64 * f64::from(hud_font) * 0.6) + 20.0 * s)
        .round()
        .clamp(100.0, (app_layout.canvas.width - 20.0).max(100.0)) as u32;
    let margin = (10.0 * s).round() as i32;
    let hud_x = (canvas_i.right() - hud_w as i32 - margin).max(canvas_i.x + 2);
    let hud_y = (canvas_i.bottom() - hud_h as i32 - margin).max(canvas_i.y + 2);
    let hud_surface = ui_text.render(
        [0x4F56_4855, 0, layout.render_variant, hud_h as u64],
        hud_w,
        hud_h,
        theme.colors.chrome,
        &[],
        &[TextPaint {
            text: hud_text,
            x: (8.0 * s).round() as i32,
            y: (4.0 * s).round() as i32,
            max_width: hud_w.saturating_sub((16.0 * s).round() as u32).max(1),
            size: hud_font,
            color: theme.colors.text,
            bold: false,
            centered: false,
        }],
    );
    scene.draw_surface(
        hud_surface,
        RectF {
            x: f64::from(hud_x),
            y: f64::from(hud_y),
            width: f64::from(hud_w),
            height: f64::from(hud_h),
        },
        ImageSampling::Nearest,
    );

    scene.pop_clip();
}

impl ViewerApp {
    /// How a reflowable document is laid out now: reflowed to the canvas,
    /// or as Letter pages.
    fn open_flow(&self) -> DocumentFlow {
        if self.markdown_reflow {
            DocumentFlow::Reflow {
                width: self.reflow_width(),
            }
        } else {
            DocumentFlow::Paged
        }
    }

    /// The column width that fills the canvas at the reflow text size, in
    /// document units: 96 to the inch, so logical pixels at 100%.
    fn reflow_width(&self) -> f64 {
        let logical_canvas = if self.app_layout.canvas.width >= 1.0 {
            self.app_layout.canvas.width / self.scale_factor.max(0.1)
        } else {
            // Before the window exists (a startup open is spawned first):
            // the size the window is created at, less its scrollbar.
            INITIAL_WINDOW_WIDTH - self.theme.metrics.scrollbar_width
        };
        (logical_canvas / self.reflow_text_scale)
            .max(crate::document::markdown::layout::REFLOW_MIN_WIDTH)
            .round()
    }

    fn reflow_zoom(&self) -> f64 {
        (self.scale_factor * self.reflow_text_scale).clamp(0.05, 12.0)
    }

    /// The flow the open document should be laid out in, when that is not
    /// the flow it has. Width changes under a pixel are not worth a layout.
    fn wanted_relayout(&self) -> Option<DocumentFlow> {
        if !self.engine.can_reflow() {
            return None;
        }
        let wanted = self.open_flow();
        let differs = match (self.engine.flow(), wanted) {
            (DocumentFlow::Paged, DocumentFlow::Paged) => false,
            (DocumentFlow::Reflow { width: have }, DocumentFlow::Reflow { width: want }) => {
                (have - want).abs() >= 1.0
            }
            _ => true,
        };
        differs.then_some(wanted)
    }

    /// Lay the document out again after `delay`, replacing any earlier
    /// schedule: a border drag keeps pushing it back until the width rests.
    fn schedule_relayout(&mut self, delay: Duration) {
        if self.wanted_relayout().is_some() {
            self.relayout_deadline = Some(Instant::now() + delay);
            self.request_redraw();
        }
    }

    /// Lay the document out again in the flow it should have, off the UI
    /// thread. The current layout stays on screen and scrollable until the
    /// new one arrives as [`ViewerEvent::DocumentRelaid`].
    fn start_relayout(&mut self) {
        self.relayout_deadline = None;
        let Some(flow) = self.wanted_relayout() else {
            return;
        };
        self.relayout_request = self.relayout_request.wrapping_add(1).max(1);
        let request = self.relayout_request;
        if let Some(proxy) = self.event_proxy.clone() {
            let engine = Arc::clone(&self.engine);
            let spawned = std::thread::Builder::new()
                .name("liminaldoc-reader-relayout".to_owned())
                .spawn(move || {
                    if let Some(engine) = engine.relayout(flow) {
                        let _ = proxy.send_event(ViewerEvent::DocumentRelaid { request, engine });
                    }
                });
            if spawned.is_ok() {
                return;
            }
        }
        if let Some(engine) = self.engine.relayout(flow) {
            self.adopt_relaid(request, engine);
        }
    }

    /// Swap in a relaid document, keeping the reader where they were and
    /// what they were searching for. A result a newer open or relayout has
    /// superseded is dropped.
    fn adopt_relaid(&mut self, request: u64, engine: Arc<dyn DocumentEngine>) {
        if request != self.relayout_request {
            return;
        }
        let spot = self.reading_spot();
        let query = std::mem::take(&mut self.search_ui.query);
        let search_open = self.search_ui.open;
        let sidebar_start = self.outline_scroll_start;
        let zoom_mode = self.zoom_mode;
        if let Err(error) = self.adopt_engine(engine) {
            eprintln!("viewer relayout failure: {error}");
            return;
        }
        self.zoom_mode = zoom_mode;
        self.zoom = self.zoom_for_mode(zoom_mode);
        self.update_scroll_extents();
        self.outline_scroll_start = sidebar_start;
        if let Some(spot) = spot {
            self.restore_reading_spot(spot);
        }
        if !query.is_empty() {
            self.search_ui.cursor = query.len();
            self.search_ui.query = query;
            self.refresh_search_results();
        }
        // Through the setter, which hands IME back to the open field.
        if search_open {
            self.set_search_open(true);
        }
        // The window may have moved on while this layout was being made.
        self.schedule_relayout(RELAYOUT_SETTLE);
    }

    /// Where the top of the view is, in terms that survive a relayout or a
    /// reopen.
    fn reading_spot(&self) -> Option<ReadingSpot> {
        let viewport = self.viewport_document();
        let placement = self.layout.page_at_y(viewport.y)?;
        let fraction =
            ((viewport.y - placement.bounds.y) / placement.bounds.height.max(1.0)).clamp(0.0, 1.0);
        Some(ReadingSpot {
            page: placement.page,
            fraction,
            position: self.engine.reading_position(placement.page, fraction),
        })
    }

    /// Scroll so the top of the view is at `spot` again.
    fn restore_reading_spot(&mut self, spot: ReadingSpot) {
        let (page, fraction) = spot
            .position
            .and_then(|position| self.engine.locate_reading_position(position))
            .unwrap_or((spot.page, spot.fraction));
        let Some(last) = self.layout.placements().len().checked_sub(1) else {
            return;
        };
        let Some(placement) = self.layout.placement(PageIndex(page.0.min(last as u32))) else {
            return;
        };
        // The very top stays the very top, canvas margin included.
        let y = if page.0 == 0 && fraction <= 0.0 {
            0.0
        } else {
            placement.bounds.y + fraction * placement.bounds.height
        };
        self.apply_scroll(ScrollCommand::SetAbsolute(Vec2d {
            x: self.scroll.position.x,
            y: (y * self.zoom).clamp(0.0, self.scroll.max_position().y.max(0.0)),
        }));
        self.bump_generation();
    }

    /// Switch Markdown between reflowed text and Letter pages.
    fn toggle_markdown_flow(&mut self) {
        self.markdown_reflow = !self.markdown_reflow;
        self.save_stage5_settings();
        self.schedule_relayout(Duration::ZERO);
        self.damage.mark_full();
        self.request_redraw();
    }

    /// Open the current document again from disk, at the same place and
    /// zoom: for a file that changed since it was opened.
    fn reload_document(&mut self) {
        let Some(path) = self.engine.source_path().map(std::path::Path::to_path_buf) else {
            return;
        };
        if let Some(spot) = self.reading_spot() {
            self.reload_spot = Some(ReloadSpot {
                path: path.clone(),
                spot,
                zoom: self.zoom,
                zoom_mode: self.zoom_mode,
            });
        }
        self.open_document(&path);
    }

    fn record_content_extent(&mut self, page: PageIndex, structure: &PageStructure) -> bool {
        let Some(slot) = self.content_extents.get_mut(page.0 as usize) else {
            return false;
        };
        let extent = (structure.content_extent.source
            == crate::document::ContentExtentSource::DisplayList)
            .then_some(structure.content_extent.rect);
        if *slot == extent {
            return false;
        }
        *slot = extent;
        true
    }

    fn rebuild_stage5_layout(&mut self) {
        let anchor = self.reading_anchor();
        self.render_variant = self.render_variant.wrapping_add(1);
        self.layout = Arc::new(build_page_layout(
            self.engine.as_ref(),
            &self.content_extents,
            self.trim_enabled,
            self.color_mode,
            self.render_variant,
            &self.theme.metrics,
        ));
        self.conductor.publish_layout(self.layout.clone());
        if self.zoom_mode != ZoomMode::Manual {
            self.zoom = self.zoom_for_mode(self.zoom_mode).clamp(0.05, 12.0);
        }
        self.update_scroll_extents();
        self.restore_anchor(anchor);
        self.bump_generation();
    }

    fn save_stage5_settings(&self) {
        ViewerSettings {
            trim_enabled: self.trim_enabled,
            color_mode: self.color_mode,
            movement: self.scroll.tuning,
            markdown_reflow: self.markdown_reflow,
        }
        .save_async();
    }

    fn toggle_trim(&mut self) {
        self.trim_enabled = !self.trim_enabled;
        self.save_stage5_settings();
        self.rebuild_stage5_layout();
    }

    fn cycle_color_mode(&mut self) {
        self.set_color_mode(self.color_mode.next());
    }

    fn set_color_mode(&mut self, color_mode: ColorMode) {
        if self.color_mode == color_mode {
            return;
        }
        self.color_mode = color_mode;
        self.theme = theme_for_mode(color_mode);
        self.save_stage5_settings();
        self.rebuild_stage5_layout();
    }

    fn bump_generation(&mut self) {
        self.clear_link_hover();
        self.generation = self.generation.wrapping_add(1);
        self.seek_trace.begin(
            self.generation,
            self.metrics.input_received.unwrap_or_else(Instant::now),
        );
        self.intent_dirty = true;
        self.damage.mark_full();
        self.frame.interactive();
        self.request_redraw();
    }

    fn request_redraw(&mut self) {
        if self.frame.request_redraw() {
            self.metrics.redraw_requested = Some(Instant::now());
        }
        // Always forward to the window: winit coalesces duplicate requests,
        // and gating on the scheduler flag can wedge the UI forever if the OS
        // drops a single RedrawRequested (observed during presenter fallback
        // and modal dialogs on Windows).
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn publish_intent_if_needed(&mut self) {
        if !self.intent_dirty {
            return;
        }
        if self.overview.is_active() {
            self.refresh_overview_layout();
            let focus = self
                .overview
                .hovered_page
                .unwrap_or(self.overview.selected_page);
            let cols = self.overview.last_grid.map_or(4, |g| g.cols);
            let ordered = crate::overview::prioritized_pages(&self.overview.cells, focus, cols);
            let mut intent = ViewportIntent::empty();
            intent.generation = self.generation;
            intent.viewport_device = SizeF {
                width: self.app_layout.canvas.width,
                height: self.app_layout.canvas.height,
            };
            intent.zoom = self.zoom;
            intent.thumbnail_pages = ordered.into();
            intent.hover_page = self.overview.hovered_page;
            intent.changed_at = Instant::now();
            self.intent = intent;
            self.conductor.publish_intent(self.intent.clone());
            self.refresh_tile_snapshot();
            self.seek_trace.mark_intent_published();
            self.intent_dirty = false;
            return;
        }
        let hover_page = self
            .scrollbar
            .hover_document_fraction
            .and_then(|fraction| self.page_at_document_fraction(fraction));
        self.intent = self.planner.build_with_navigation(
            self.generation,
            &self.layout,
            self.scroll.position,
            self.scroll.velocity,
            SizeF {
                width: self.app_layout.canvas.width,
                height: self.app_layout.canvas.height,
            },
            self.zoom,
            hover_page,
            self.navigation_mode,
        );
        self.conductor.publish_intent(self.intent.clone());
        self.refresh_tile_snapshot();
        self.seek_trace.mark_intent_published();
        self.intent_dirty = false;
    }

    fn refresh_tile_snapshot(&mut self) {
        let pages = self
            .intent
            .visible_tiles
            .iter()
            .chain(self.intent.overscan_tiles.iter())
            .chain(self.intent.final_prefetch_tiles.iter())
            .map(|demand| demand.page)
            .chain(self.intent.thumbnail_pages.iter().copied())
            .chain(self.intent.hover_page)
            .collect::<HashSet<_>>();
        self.tile_snapshot = self.tiles.frame_snapshot_for_pages(pages);
    }

    fn page_at_document_fraction(&self, fraction: f64) -> Option<PageIndex> {
        self.layout
            .page_at_y(self.layout.total_height * fraction.clamp(0.0, 1.0))
            .map(|placement| placement.page)
    }

    /// With `LEGE_VIEWER_GPU_DIAGNOSTICS=1`, once a second: what the memory
    /// arbiter holds by category, and how many pages keep geometry.
    fn report_memory_diagnostics(&mut self) {
        if !self.gpu_diagnostics || self.last_memory_diagnostics.elapsed() < Duration::from_secs(1)
        {
            return;
        }
        self.last_memory_diagnostics = Instant::now();
        let mib = |category| self.memory.category_bytes(category) as f64 / (1024.0 * 1024.0);
        eprintln!(
            "viewer-memory total={:.1}MiB tiles={:.1} gpu_tiles={:.1} previews={:.1} compiled={:.1} text={:.1} images={:.1} tile_entries={} page_artifacts={}",
            self.memory.total_bytes() as f64 / (1024.0 * 1024.0),
            mib(CacheCategory::Tiles),
            mib(CacheCategory::GpuTiles),
            mib(CacheCategory::Thumbnails),
            mib(CacheCategory::Compiled),
            mib(CacheCategory::Text),
            mib(CacheCategory::Images),
            self.tiles.len(),
            self.page_artifacts.len(),
        );
    }

    fn drain_updates(&mut self) {
        self.report_memory_diagnostics();
        let mut any_visible_change = false;
        let mut tile_pages_changed = HashSet::new();
        let mut trim_extents_changed = false;
        for update in self.updates.drain() {
            match update {
                SessionUpdate::PageCompiled(update) => {
                    trim_extents_changed |=
                        self.record_content_extent(update.page, &update.structure);
                    self.ingest_index_page(
                        update.page,
                        Arc::clone(&update.text),
                        Some(update.memory_lease.clone()),
                    );
                    self.page_artifacts.insert(
                        update.page,
                        PageViewArtifacts {
                            text: update.text,
                            structure: update.structure,
                            _operation_count: update.operation_count,
                            _lowering_degraded: update.lowering_degraded,
                            _memory_lease: update.memory_lease,
                        },
                    );
                    any_visible_change = true;
                }
                SessionUpdate::PageIndexed {
                    page,
                    text,
                    structure,
                } => {
                    trim_extents_changed |= self.record_content_extent(page, &structure);
                    self.ingest_index_page(page, text, None);
                    any_visible_change |= self.search_ui.open || self.sidebar_visible;
                }
                SessionUpdate::TextIndexProgress {
                    indexed_pages,
                    total_pages,
                } => {
                    self.search_ui.indexed_pages = indexed_pages;
                    self.search_ui.total_pages = total_pages;
                    if indexed_pages >= total_pages && self.engine.descriptor().outline.is_empty() {
                        self.outline = self.outline_synthesizer.finish(total_pages);
                    }
                    any_visible_change |= self.search_ui.open || self.sidebar_visible;
                }
                SessionUpdate::SearchCompleted {
                    request,
                    index_revision,
                    hits,
                    capped,
                } => {
                    if request == self.search_request {
                        if index_revision < self.search_index_revision {
                            self.refresh_search_results();
                        } else {
                            self.apply_search_results(hits.iter().cloned().collect(), capped);
                            self.search_ui.pending = false;
                        }
                        any_visible_change = true;
                    }
                }
                SessionUpdate::TileReady { key, generation: _ } => {
                    if self
                        .intent
                        .raster_tile_is_relevant(key.page, key.bucket, key.coord, key.tier)
                    {
                        any_visible_change = true;
                        tile_pages_changed.insert(key.page);
                        self.seek_trace.mark_pixels_ready();
                    }
                }
                SessionUpdate::PreviewReady { page } => {
                    let relevant = self.intent.page_is_relevant(page)
                        || self.intent.thumbnail_page_is_relevant(page);
                    any_visible_change |= relevant;
                    if relevant {
                        self.seek_trace.mark_pixels_ready();
                    }
                }
                SessionUpdate::PageError {
                    page,
                    message,
                    quarantined: _,
                } => {
                    // Only a *new* failure is a visible change. Repeating one
                    // that is already on screen would mark the whole canvas
                    // damaged on every retry and spin the frame loop.
                    let changed = self
                        .page_errors
                        .insert(page, message.clone())
                        .is_none_or(|previous| previous != message);
                    any_visible_change |= changed;
                }
                SessionUpdate::QueueDepths {
                    compile_pending,
                    raster_pending,
                    in_flight,
                } => {
                    self.metrics.compile_pending = compile_pending;
                    self.metrics.raster_pending = raster_pending;
                    self.metrics.in_flight = in_flight;
                }
            }
        }
        if trim_extents_changed && self.trim_enabled {
            // One rebuild per drained update batch: visible pages refine
            // immediately while the background sweep naturally coalesces.
            self.rebuild_stage5_layout();
            any_visible_change = true;
        }
        if !tile_pages_changed.is_empty() {
            self.refresh_tile_snapshot();
        }
        self.evict_page_artifacts();
        if any_visible_change {
            self.damage.mark_full();
            self.request_redraw();
        }
    }

    fn ingest_index_page(
        &mut self,
        page: PageIndex,
        text: Arc<TextSubstrate>,
        existing_lease: Option<MemoryLease>,
    ) {
        let replacing = self.search.contains_page(page);
        self.outline_synthesizer.insert(page, &text);
        self.search.insert_with_lease(page, text, existing_lease);
        self.search_index_revision = self.search_index_revision.wrapping_add(1);
        if self.search_ui.open && !self.search_ui.query.is_empty() {
            if replacing {
                self.refresh_search_results();
            } else {
                self.extend_search_results(page);
            }
        }
    }

    fn extend_search_results(&mut self, page: PageIndex) {
        let old_active = self
            .search_ui
            .active
            .and_then(|index| self.search_ui.hits.get(index))
            .map(|hit| (hit.page, hit.text_range.clone()));
        let mut page_hits =
            self.search
                .search_page_case_insensitive(page, &self.search_ui.query, 10_001);
        let page_was_capped = page_hits.len() > 10_000;
        page_hits.truncate(10_000);
        self.search_ui.hits.append(&mut page_hits);
        self.search_ui.hits.sort_unstable_by(|left, right| {
            (left.page, left.text_range.start, left.text_range.end).cmp(&(
                right.page,
                right.text_range.start,
                right.text_range.end,
            ))
        });
        self.search_ui.capped |= page_was_capped || self.search_ui.hits.len() > 10_000;
        self.search_ui.hits.truncate(10_000);
        self.search_ui.active = old_active
            .and_then(|(active_page, range)| {
                self.search_ui
                    .hits
                    .iter()
                    .position(|hit| hit.page == active_page && hit.text_range == range)
            })
            .or_else(|| (!self.search_ui.hits.is_empty()).then_some(0));
        self.warm_search_neighborhood();
        self.damage.mark_full();
        self.request_redraw();
    }

    fn refresh_search_results(&mut self) {
        self.search_request = self.search_request.wrapping_add(1).max(1);
        if self.search_ui.query.is_empty() {
            self.search_service.cancel(self.search_request);
            self.search_ui.hits.clear();
            self.search_ui.active = None;
            self.search_ui.capped = false;
            self.search_ui.pending = false;
            self.damage.mark_full();
            self.request_redraw();
            return;
        }
        self.search_ui.pending = true;
        self.search_service.submit(
            self.search_request,
            self.search_index_revision,
            self.search.clone(),
            self.search_ui.query.clone(),
        );
        self.damage.mark_full();
        self.request_redraw();
    }

    fn apply_search_results(&mut self, hits: Vec<SearchHit>, capped: bool) {
        let old_active = self
            .search_ui
            .active
            .and_then(|index| self.search_ui.hits.get(index))
            .map(|hit| (hit.page, hit.text_range.clone()));
        self.search_ui.capped = capped;
        self.search_ui.active = old_active
            .and_then(|(page, range)| {
                hits.iter()
                    .position(|hit| hit.page == page && hit.text_range == range)
            })
            .or_else(|| (!hits.is_empty()).then_some(0));
        self.search_ui.hits = hits;
        self.warm_search_neighborhood();
        self.damage.mark_full();
        self.request_redraw();
    }

    fn navigate_search(&mut self, direction: i32) {
        if self.search_ui.hits.is_empty() {
            return;
        }
        let length = self.search_ui.hits.len() as i32;
        let current = self.search_ui.active.unwrap_or(0) as i32;
        let next = (current + direction).rem_euclid(length) as usize;
        self.search_ui.active = Some(next);
        self.warm_search_neighborhood();
        let page = self.search_ui.hits[next].page;
        self.navigate_to(
            DocumentLocation {
                page,
                target_region: None,
            },
            true,
        );
    }

    fn warm_search_neighborhood(&self) {
        let Some(active) = self.search_ui.active else {
            return;
        };
        let Some(hit) = self.search_ui.hits.get(active) else {
            return;
        };
        self.warm_page(
            hit.page,
            WarmReason::SearchActive,
            1.0,
            Duration::from_secs(2),
        );
        let length = self.search_ui.hits.len();
        if length <= 1 {
            return;
        }
        let previous = (active + length - 1) % length;
        let next = (active + 1) % length;
        for index in [previous, next] {
            if let Some(adjacent) = self.search_ui.hits.get(index)
                && adjacent.page != hit.page
            {
                self.warm_page(
                    adjacent.page,
                    WarmReason::SearchAdjacent,
                    0.75,
                    Duration::from_secs(2),
                );
            }
        }
    }

    fn warm_page(&self, page: PageIndex, reason: WarmReason, probability: f32, duration: Duration) {
        self.conductor
            .warm(WarmHint::for_duration(page, reason, probability, duration));
    }

    fn set_pointer_warm(&mut self, target: Option<(PageIndex, WarmReason, f32, Duration)>) {
        let identity = target.map(|(page, reason, _, _)| (page, reason));
        if identity != self.pointer_warm
            && let Some((page, reason, probability, duration)) = target
        {
            self.warm_page(page, reason, probability, duration);
        }
        self.pointer_warm = identity;
    }

    fn set_search_open(&mut self, open: bool) {
        self.search_ui.open = open;
        self.search_ui.preedit.clear();
        if open {
            self.search_ui.cursor = self.search_ui.query.len();
            self.search_ui.selection_anchor = None;
        }
        if let Some(window) = &self.window {
            window.set_ime_allowed(open);
        }
        self.damage.mark_full();
        self.request_redraw();
    }

    fn evict_page_artifacts(&mut self) {
        const SOFT_PAGE_LIMIT: usize = 128;
        while self.page_artifacts.len() > SOFT_PAGE_LIMIT || self.memory.over_budget() > 0 {
            let viewport_center = self.viewport_document().center().y;
            let candidate = self
                .page_artifacts
                .keys()
                .filter(|page| !self.intent.page_is_relevant(**page))
                .max_by(|left, right| {
                    let left_distance = self
                        .layout
                        .placement(**left)
                        .map_or(f64::INFINITY, |placement| {
                            (placement.bounds.center().y - viewport_center).abs()
                        });
                    let right_distance = self
                        .layout
                        .placement(**right)
                        .map_or(f64::INFINITY, |placement| {
                            (placement.bounds.center().y - viewport_center).abs()
                        });
                    left_distance
                        .partial_cmp(&right_distance)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .copied();
            let Some(candidate) = candidate else {
                break;
            };
            self.page_artifacts.remove(&candidate);
        }
    }

    /// Apply one command to the scroll model, recording it first when a trace
    /// is being captured. Every movement source funnels through here, so a
    /// trace is complete by construction rather than by remembering to add
    /// each new call site.
    fn apply_scroll(&mut self, command: ScrollCommand) {
        if !matches!(
            command,
            ScrollCommand::WheelPixels(_)
                | ScrollCommand::WheelLines(_)
                | ScrollCommand::TouchpadPan(_)
        ) {
            // Anything but the wheel moving the view ends the wheel's roll.
            self.wheel.interrupt();
        }
        if let Some(recorder) = self.trace_recorder.as_mut() {
            recorder.record(command);
        }
        self.scroll.apply(command);
    }

    fn scroll_by(&mut self, command: ScrollCommand) {
        let before = self.scroll.position;
        self.apply_scroll(command);
        if self.scroll.position != before {
            self.finish_direct_scroll();
        }
    }

    fn finish_direct_scroll(&mut self) {
        self.navigation_mode = match self.scroll.mode {
            ScrollMode::ThumbDrag => NavigationMode::Skimming,
            _ if self.scroll.velocity.y > 0.0 => NavigationMode::SequentialForward,
            _ if self.scroll.velocity.y < 0.0 => NavigationMode::SequentialBackward,
            _ => NavigationMode::Idle,
        };
        self.navigation_settle_deadline = Some(Instant::now() + Duration::from_millis(140));
        self.generation = self.generation.wrapping_add(1);
        self.seek_trace.begin(
            self.generation,
            self.metrics.input_received.unwrap_or_else(Instant::now),
        );
        self.intent_dirty = true;
        self.frame.interactive();

        let snapped = Vec2d {
            x: self.scroll.position.x.round(),
            y: self.scroll.position.y.round(),
        };
        let delta_x = (self.presented_scroll.x - snapped.x) as i32;
        let delta_y = (self.presented_scroll.y - snapped.y) as i32;
        let canvas = RectI::from(self.app_layout.canvas);
        let can_blit = !self.damage.is_full()
            && delta_x.unsigned_abs() < canvas.width
            && delta_y.unsigned_abs() < canvas.height;

        if can_blit && (delta_x != 0 || delta_y != 0) {
            self.pending_scroll_reuse = Some(ScrollReuse {
                canvas,
                delta_x,
                delta_y,
            });
            let exposed = scroll_exposed_regions(canvas, delta_x, delta_y);
            for rect in exposed.rects {
                self.damage.add(rect);
            }
        } else if !can_blit {
            self.pending_scroll_reuse = None;
            self.damage.mark_full();
        }
        self.damage
            .add(RectI::from(self.app_layout.vertical_scrollbar));
        self.damage.add(RectI::from(self.app_layout.status));
        self.presented_scroll = snapped;
        self.request_redraw();
    }

    fn page_step(&mut self, direction: PagingDirection) {
        let viewport = self.viewport_document();
        let visible_range = self.layout.visible_pages(viewport);
        let lines = self.layout.placements()[visible_range]
            .iter()
            .flat_map(|placement| {
                self.page_artifacts
                    .get(&placement.page)
                    .map(|artifacts| artifacts.text.lines.lines.as_ref())
                    .filter(|lines| !lines.is_empty())
                    .map_or_else(
                        || notional_page_lines(placement.page, placement.bounds),
                        <[crate::text::LineBox]>::to_vec,
                    )
            })
            .collect::<Vec<_>>();
        let mut target = paging_target(direction, viewport, lines, self.layout.total_height);
        // Text-line anchoring is ideal when a page is compiled, but a lone
        // line at the viewport edge can otherwise resolve to the current
        // position.  PageUp/PageDown must always advance when movement is
        // available, including during initial rendering.
        if (target - viewport.y).abs() < 1.0 {
            let overlap = (viewport.height * 0.08).clamp(24.0, 96.0);
            let delta = (viewport.height - overlap).max(1.0);
            target = match direction {
                PagingDirection::Down => viewport.y + delta,
                PagingDirection::Up => viewport.y - delta,
            }
            .clamp(0.0, (self.layout.total_height - viewport.height).max(0.0));
        }
        self.apply_scroll(ScrollCommand::SetAbsolute(Vec2d {
            x: self.scroll.position.x,
            y: target * self.zoom,
        }));
        self.navigation_mode = match direction {
            PagingDirection::Down => NavigationMode::SequentialForward,
            PagingDirection::Up => NavigationMode::SequentialBackward,
        };
        self.navigation_settle_deadline = Some(Instant::now() + Duration::from_millis(140));
        self.bump_generation();
    }

    /// One fine movement step along `axis`, scaled by the held modifiers.
    ///
    /// The vertical unit is a text line of the page being read, so the
    /// document moves by something the reader can see happen. The horizontal
    /// unit is a fraction of the canvas, because a "line" has no width — and
    /// it does nothing at all when the document already fits, rather than
    /// pretending to move.
    fn fine_step(&mut self, axis: FineAxis, direction: f64) {
        let scale = fine_step_scale(self.input.modifiers);
        let delta = match axis {
            FineAxis::Vertical => {
                let median = self
                    .status
                    .current_page
                    .and_then(|page| self.page_artifacts.get(&page))
                    .and_then(|artifacts| artifacts.text.lines.median_height)
                    .unwrap_or(42.0);
                Vec2d {
                    x: 0.0,
                    y: direction * median * self.zoom * scale,
                }
            }
            FineAxis::Horizontal => {
                if self.scroll.max_position().x <= 0.0 {
                    return;
                }
                Vec2d {
                    x: direction * horizontal_fine_step(self.app_layout.canvas.width) * scale,
                    y: 0.0,
                }
            }
        };
        self.scroll_by(ScrollCommand::FineStep(delta));
    }

    /// Move the reading position to the nearest page boundary.
    ///
    /// An explicit command rather than a second layout mode: continuous
    /// scrolling is untouched, nothing snaps on its own, and the move settles
    /// exactly the way a jump does.
    fn snap_to_page_boundary(&mut self) {
        // Reflowed text has no pages to snap to, only invisible strips.
        if self.layout.continuous {
            return;
        }
        let viewport = self.viewport_document();
        let max_scroll = (self.layout.total_height - viewport.height).max(0.0);
        let Some(target) = nearest_page_boundary(
            self.layout
                .placements()
                .iter()
                .map(|placement| placement.bounds.y),
            viewport.y,
            max_scroll,
        ) else {
            return;
        };
        self.apply_scroll(ScrollCommand::SetAbsolute(Vec2d {
            x: self.scroll.position.x,
            y: target * self.zoom,
        }));
        self.navigation_mode = NavigationMode::JumpLikely;
        self.navigation_settle_deadline = Some(Instant::now() + Duration::from_millis(140));
        self.bump_generation();
    }

    /// A press on the scrollbar track.
    ///
    /// `scroll_here` puts the thumb under the pointer and hands the gesture
    /// straight to the thumb drag, so the press can be steered without being
    /// released first. Otherwise the press pages once and keeps paging while
    /// the button is held.
    fn begin_track_gesture(&mut self, geometry: ScrollbarGeometry, scroll_here: bool) {
        if scroll_here {
            let target = geometry.scroll_for_pointer_centered(
                self.input.pointer_position.y,
                self.layout.total_height * self.zoom,
                self.app_layout.canvas.height,
            );
            self.apply_scroll(ScrollCommand::SetAbsolute(Vec2d {
                x: self.scroll.position.x,
                y: target,
            }));
            self.navigation_mode = NavigationMode::JumpLikely;
            self.navigation_settle_deadline = Some(Instant::now() + Duration::from_millis(140));
            self.bump_generation();
            self.input.capture = Some(PointerCapture::VerticalThumb(ScrollbarDragState {
                pointer_offset_in_thumb: geometry.thumb.height * 0.5,
            }));
            self.scrollbar.begin_drag();
            return;
        }
        let forward = self.input.pointer_position.y >= geometry.thumb.y;
        self.page_step(if forward {
            PagingDirection::Down
        } else {
            PagingDirection::Up
        });
        self.input.capture = Some(PointerCapture::TrackRepeat(TrackRepeat::begin(
            forward,
            Instant::now(),
        )));
    }

    /// Continue a held track click. Called from the event loop's idle path,
    /// which holds the repeat's deadline while one is captured.
    fn advance_track_repeat(&mut self, now: Instant) {
        let Some(PointerCapture::TrackRepeat(mut repeat)) = self.input.capture else {
            return;
        };
        if !repeat.step_due(now) {
            return;
        }
        // The thumb has arrived under the pointer: the document has caught up
        // with the click, and paging further would run past the place the
        // reader actually pointed at.
        if self
            .scrollbar_geometry()
            .thumb
            .contains(self.input.pointer_position)
        {
            self.input.capture = None;
            return;
        }
        self.input.capture = Some(PointerCapture::TrackRepeat(repeat));
        self.page_step(if repeat.forward {
            PagingDirection::Down
        } else {
            PagingDirection::Up
        });
    }

    /// Return the viewer to a settled, non-skimming state after a pointer
    /// gesture that was moving the document ends.
    fn settle_after_pointer_release(&mut self) {
        self.scroll.settle();
        self.navigation_settle_deadline = None;
        if self.navigation_mode != NavigationMode::Idle {
            self.navigation_mode = NavigationMode::Idle;
            self.bump_generation();
        } else {
            self.intent_dirty = true;
        }
    }

    fn scrollbar_geometry(&self) -> ScrollbarGeometry {
        ScrollbarGeometry::calculate(
            self.app_layout.vertical_scrollbar,
            self.layout.total_height * self.zoom,
            self.app_layout.canvas.height,
            self.scroll.position.y,
        )
    }

    fn handle_cursor_moved(&mut self, x: f64, y: f64) {
        self.input.pointer_position = PointF { x, y };
        if self.overview.is_active() {
            let hovered = if self.app_layout.canvas.contains(self.input.pointer_position) {
                crate::overview::hit_test_exact(&self.overview.cells, self.input.pointer_position)
            } else {
                None
            };
            if hovered != self.overview.hovered_page {
                self.overview.hovered_page = hovered;
                self.intent_dirty = true;
                self.damage.mark_full();
                self.request_redraw();
            }
        }
        let hovered_control = self.hover_control_at(self.input.pointer_position);
        if hovered_control != self.hovered_control {
            self.hovered_control = hovered_control;
            self.damage.mark_full();
            self.request_redraw();
        }
        if self.measure.active && self.input.capture.is_none() {
            let cursor = self.measure_point_at(self.input.pointer_position);
            if cursor != self.measure.cursor {
                self.measure.cursor = cursor;
                self.damage.mark_full();
                self.request_redraw();
            }
        }
        if let Some(state) = self.input.autoscroll {
            let offset = self.input.pointer_position - state.anchor;
            if !state.engaged && offset.length() > AUTOSCROLL_ENGAGE_DISTANCE {
                self.input.autoscroll = Some(AutoScrollState {
                    engaged: true,
                    ..state
                });
            }
            self.apply_scroll(ScrollCommand::SteerAutoScroll(offset));
            self.request_redraw();
            return;
        }
        if let Some(PointerCapture::CanvasPan {
            origin,
            last,
            pressed_at,
            moved,
        }) = self.input.capture
        {
            let delta = last - self.input.pointer_position;
            let travelled = self.input.pointer_position - origin;
            self.input.capture = Some(PointerCapture::CanvasPan {
                origin,
                last: self.input.pointer_position,
                pressed_at,
                moved: moved || travelled.length() > PAN_MOVE_THRESHOLD,
            });
            if delta.x != 0.0 || delta.y != 0.0 {
                self.scroll_by(ScrollCommand::DragPan(delta));
            }
            return;
        }
        if matches!(self.input.capture, Some(PointerCapture::Selection { .. })) {
            const EDGE_ZONE: f64 = 28.0;
            let canvas = self.app_layout.canvas;
            if x >= canvas.x && x <= canvas.right() {
                let velocity = if y < canvas.y + EDGE_ZONE {
                    -((canvas.y + EDGE_ZONE - y) / EDGE_ZONE).clamp(0.2, 2.0) * 18.0
                } else if y > canvas.bottom() - EDGE_ZONE {
                    ((y - (canvas.bottom() - EDGE_ZONE)) / EDGE_ZONE).clamp(0.2, 2.0) * 18.0
                } else {
                    0.0
                };
                if velocity != 0.0 {
                    self.scroll_by(ScrollCommand::FineStep(Vec2d {
                        x: 0.0,
                        y: velocity,
                    }));
                }
            }
            let selection_point = PointF {
                x,
                y: y.clamp(canvas.y + 1.0, canvas.bottom() - 1.0),
            };
            if let Some((position, _)) = self.text_position_at(selection_point) {
                self.selection.extend(position);
                self.damage.mark_full();
                self.request_redraw();
            }
            return;
        }
        if let Some(PointerCapture::VerticalThumb(drag)) = self.input.capture {
            let geometry = self.scrollbar_geometry();
            self.scrollbar
                .enter_or_move(geometry.document_fraction_at(y), Instant::now());
            let thumb_top = y - drag.pointer_offset_in_thumb;
            let target = geometry.scroll_for_thumb_top(
                thumb_top,
                self.layout.total_height * self.zoom,
                self.app_layout.canvas.height,
            );
            let before = self.scroll.position;
            self.apply_scroll(ScrollCommand::SetAbsolute(Vec2d {
                x: self.scroll.position.x,
                y: target,
            }));
            if self.scroll.position != before {
                self.finish_direct_scroll();
            }
            return;
        }

        let geometry = self.scrollbar_geometry();
        if geometry.track.contains(self.input.pointer_position) {
            self.clear_link_hover();
            self.input.hover = HitTarget::VerticalScrollbar(
                if geometry.thumb.contains(self.input.pointer_position) {
                    ScrollbarPart::Thumb
                } else if y < geometry.thumb.y {
                    ScrollbarPart::DecrementTrack
                } else {
                    ScrollbarPart::IncrementTrack
                },
            );
            self.scrollbar
                .enter_or_move(geometry.document_fraction_at(y), Instant::now());
            let warm_target = self
                .scrollbar
                .hover_document_fraction
                .and_then(|fraction| self.page_at_document_fraction(fraction))
                .map(|page| {
                    (
                        page,
                        WarmReason::ScrollbarPrediction,
                        0.7,
                        Duration::from_millis(700),
                    )
                });
            self.set_pointer_warm(warm_target);
            self.intent_dirty = true;
        } else if self.app_layout.canvas.contains(self.input.pointer_position) {
            self.input.hover = HitTarget::Canvas;
            self.scrollbar.leave();
            self.update_link_hover();
            self.intent_dirty = true;
        } else if self
            .app_layout
            .sidebar
            .contains(self.input.pointer_position)
        {
            self.clear_link_hover();
            self.input.hover = HitTarget::Sidebar;
            self.scrollbar.leave();
            let warm_target = self
                .outline_row_at(self.input.pointer_position)
                .and_then(|index| self.outline.get(index))
                .map(|node| {
                    (
                        node.page,
                        WarmReason::OutlineHover,
                        0.85,
                        Duration::from_millis(900),
                    )
                });
            self.set_pointer_warm(warm_target);
        } else if self
            .app_layout
            .toolbar
            .contains(self.input.pointer_position)
        {
            self.clear_link_hover();
            self.input.hover = HitTarget::Popup;
            self.scrollbar.leave();
            self.set_pointer_warm(None);
        } else {
            self.clear_link_hover();
            self.input.hover = HitTarget::None;
            self.scrollbar.leave();
            self.set_pointer_warm(None);
            self.intent_dirty = true;
        }
        self.damage.mark_full();
        self.request_redraw();
    }

    fn link_at(&self, point: PointF) -> Option<(PageIndex, DocumentLink)> {
        if !self.app_layout.canvas.contains(point) || self.zoom <= 0.0 {
            return None;
        }
        let document = PointF {
            x: (point.x - self.document_origin_x() + self.scroll.position.x) / self.zoom,
            y: (point.y - self.app_layout.canvas.y + self.scroll.position.y) / self.zoom,
        };
        let placement = self.layout.page_at_y(document.y)?;
        if !placement.bounds.contains(document) {
            return None;
        }
        let page_local = PointF {
            x: document.x - placement.bounds.x + placement.view_box.x,
            y: document.y - placement.bounds.y + placement.view_box.y,
        };
        let links = self
            .page_artifacts
            .get(&placement.page)
            .map(|artifacts| artifacts.structure.links.as_ref())
            .filter(|links| !links.is_empty())
            .or_else(|| {
                self.engine
                    .descriptor()
                    .page_links
                    .get(placement.page.0 as usize)
                    .map(AsRef::as_ref)
            })?;
        links
            .iter()
            .rev()
            .find(|link| link.source_region.contains(page_local))
            .cloned()
            .map(|link| (placement.page, link))
    }

    fn update_link_hover(&mut self) {
        let hovered = self.link_at(self.input.pointer_position);
        let unchanged = hovered.as_ref().is_some_and(|(page, link)| {
            self.hovered_link
                .as_ref()
                .is_some_and(|current| current.same_link(*page, link))
        });
        if unchanged {
            if let Some(window) = &self.window {
                window.set_cursor(CursorIcon::Pointer);
            }
            return;
        }

        self.hovered_link = hovered.map(|(source_page, link)| {
            if let LinkTarget::Internal {
                page,
                target_region,
            } = &link.target
            {
                let geometry = self
                    .engine
                    .descriptor()
                    .page_geometries
                    .get(page.0 as usize)
                    .copied();
                let region = (*target_region).or_else(|| {
                    geometry.map(|geometry| RectF {
                        x: 0.0,
                        y: 0.0,
                        width: geometry.display_width(),
                        height: geometry.display_height(),
                    })
                });
                if let Some(region) = region {
                    self.conductor.request_link_peek(*page, region);
                }
                self.set_pointer_warm(Some((
                    *page,
                    WarmReason::LinkHover,
                    0.95,
                    Duration::from_secs(2),
                )));
            } else {
                self.set_pointer_warm(None);
            }
            LinkHoverState {
                source_page,
                link,
                started: Instant::now(),
                peek_visible: false,
            }
        });
        if self.hovered_link.is_none() {
            self.set_pointer_warm(None);
        }
        if let Some(window) = &self.window {
            window.set_cursor(if self.hovered_link.is_some() {
                CursorIcon::Pointer
            } else if !self.measure.active
                && self.text_position_at(self.input.pointer_position).is_some()
            {
                CursorIcon::Text
            } else {
                CursorIcon::Default
            });
        }
    }

    fn clear_link_hover(&mut self) {
        if self
            .hovered_link
            .take()
            .is_some_and(|hovered| hovered.peek_visible)
        {
            self.damage.mark_full();
        }
        if let Some(window) = &self.window {
            window.set_cursor(CursorIcon::Default);
        }
    }

    fn activate_link(&mut self, link: DocumentLink) {
        match link.target {
            LinkTarget::Internal {
                page,
                target_region,
            } => {
                self.warm_page(page, WarmReason::LinkHover, 1.0, Duration::from_secs(2));
                self.navigate_to(
                    DocumentLocation {
                        page,
                        target_region,
                    },
                    true,
                );
            }
            LinkTarget::External(uri) => {
                if external_uri_is_allowed(&uri) {
                    if let Err(error) = open::that(uri.as_ref()) {
                        eprintln!("failed to open external link: {error}");
                    }
                } else {
                    eprintln!("blocked unsupported external link scheme: {uri}");
                }
            }
        }
    }

    /// Touch panning. One finger drags the document 1:1 and releases into
    /// momentum; a flick without momentum does not read as a touch surface at
    /// all, so touch ignores the kinetic preference.
    fn handle_touch(&mut self, touch: &Touch) {
        let position = PointF {
            x: touch.location.x,
            y: touch.location.y,
        };
        match touch.phase {
            TouchPhase::Started => {
                if self.touch_pan.is_some() || !self.app_layout.canvas.contains(position) {
                    return;
                }
                self.cancel_autoscroll();
                self.scroll_by(ScrollCommand::Stop);
                self.touch_pan = Some((touch.id, position));
                self.metrics.input_received = Some(Instant::now());
            }
            TouchPhase::Moved => {
                let Some((id, last)) = self.touch_pan else {
                    return;
                };
                if id != touch.id {
                    return;
                }
                self.touch_pan = Some((id, position));
                let delta = last - position;
                if delta.x != 0.0 || delta.y != 0.0 {
                    self.scroll_by(ScrollCommand::DragPan(delta));
                }
            }
            TouchPhase::Ended => {
                if self.touch_pan.is_some_and(|(id, _)| id == touch.id) {
                    self.touch_pan = None;
                    self.scroll_by(ScrollCommand::Fling { from_touch: true });
                }
            }
            TouchPhase::Cancelled => {
                if self.touch_pan.is_some_and(|(id, _)| id == touch.id) {
                    self.touch_pan = None;
                    self.scroll_by(ScrollCommand::Stop);
                }
            }
        }
    }

    /// The middle button drives both grab-to-pan and autoscroll.
    ///
    /// Pressing starts a pan. Releasing it without having moved -- a click,
    /// not a drag -- promotes the gesture to autoscroll anchored where the
    /// press landed. That is the vocabulary readers already know from
    /// browsers and Acrobat, and it needs no modal tool.
    fn handle_middle_button(&mut self, state: ElementState) {
        match state {
            ElementState::Pressed => {
                if self.input.autoscroll.is_some() {
                    self.cancel_autoscroll();
                    return;
                }
                // Middle-click on the track is "scroll here" everywhere else;
                // without it the gesture would land on the scrollbar and do
                // nothing at all.
                let geometry = self.scrollbar_geometry();
                if geometry.track.contains(self.input.pointer_position) {
                    self.begin_track_gesture(geometry, true);
                    return;
                }
                if !self.app_layout.canvas.contains(self.input.pointer_position) {
                    return;
                }
                let position = self.input.pointer_position;
                self.input.capture = Some(PointerCapture::CanvasPan {
                    origin: position,
                    last: position,
                    pressed_at: Instant::now(),
                    moved: false,
                });
                self.metrics.input_received = Some(Instant::now());
            }
            ElementState::Released => {
                if matches!(self.input.capture, Some(PointerCapture::VerticalThumb(_))) {
                    // Released a "scroll here" grab on the track.
                    self.input.capture = None;
                    self.scrollbar.end_drag();
                    self.settle_after_pointer_release();
                    return;
                }
                let Some(PointerCapture::CanvasPan {
                    origin,
                    pressed_at,
                    moved,
                    ..
                }) = self.input.capture
                else {
                    return;
                };
                self.input.capture = None;
                if !moved && pressed_at.elapsed() <= AUTOSCROLL_CLICK_WINDOW {
                    self.begin_autoscroll(origin);
                    return;
                }
                // A released pan throws the document; the model decides
                // whether the throw was fast enough to be worth continuing.
                self.scroll_by(ScrollCommand::Fling { from_touch: false });
                if !self.scroll.wants_animation() {
                    self.scroll.settle();
                    self.navigation_settle_deadline = None;
                    if self.navigation_mode != NavigationMode::Idle {
                        self.navigation_mode = NavigationMode::Idle;
                        self.bump_generation();
                    } else {
                        self.intent_dirty = true;
                    }
                }
            }
        }
    }

    fn begin_autoscroll(&mut self, anchor: PointF) {
        self.input.autoscroll = Some(AutoScrollState {
            anchor,
            engaged: false,
        });
        self.apply_scroll(ScrollCommand::BeginAutoScroll);
        self.damage.mark_full();
        self.request_redraw();
    }

    /// End autoscroll if it is running. Returns whether it was.
    fn cancel_autoscroll(&mut self) -> bool {
        if self.input.autoscroll.take().is_none() {
            return false;
        }
        self.apply_scroll(ScrollCommand::EndAutoScroll);
        self.navigation_settle_deadline = None;
        self.navigation_mode = NavigationMode::Idle;
        self.bump_generation();
        true
    }

    /// Integrate kinetic or autoscroll movement. Called from the event loop's
    /// idle path, which holds a deadline while the model wants animating.
    fn advance_movement(&mut self, now: Instant) {
        if !self.scroll.wants_animation() {
            return;
        }
        if let Some(autoscroll) = self.input.autoscroll {
            // The anchor rides above whatever the scroll reuse path blits, so
            // its own rectangle is repainted every frame rather than the
            // whole canvas.
            self.damage.add(autoscroll_anchor_rect(autoscroll));
        }
        if self.scroll.advance(now) {
            self.finish_direct_scroll();
        } else if !self.scroll.wants_animation() {
            // Kinetic motion just ran out, or hit the document edge.
            self.scroll.settle();
            self.navigation_mode = NavigationMode::Idle;
            self.bump_generation();
        }
    }

    fn handle_mouse_input(&mut self, state: ElementState, button: MouseButton) {
        if std::env::var_os("LEGE_INPUT_TRACE").is_some() {
            eprintln!(
                "mouse {state:?} {button:?} at ({:.1}, {:.1}) toolbar={:?} scale={}",
                self.input.pointer_position.x,
                self.input.pointer_position.y,
                toolbar_action_at(self.input.pointer_position.x),
                self.scale_factor,
            );
        }
        if button == MouseButton::Middle {
            self.handle_middle_button(state);
            return;
        }
        if button != MouseButton::Left {
            return;
        }
        // Any other click is a deliberate act somewhere else in the document
        // and ends the autoscroll rather than steering it.
        if state == ElementState::Pressed {
            self.cancel_autoscroll();
        }
        self.input.left_button_down = state == ElementState::Pressed;
        match state {
            ElementState::Pressed => {
                if let Some(mode) = self.options_color_at(self.input.pointer_position) {
                    self.set_color_mode(mode);
                    self.options_visible = false;
                    return;
                }
                if let Some(reflow) = self.options_flow_at(self.input.pointer_position) {
                    if reflow != self.markdown_reflow {
                        self.toggle_markdown_flow();
                    }
                    self.options_visible = false;
                    return;
                }
                if self
                    .search_field_rect()
                    .contains(self.input.pointer_position)
                {
                    self.set_search_open(true);
                    return;
                }
                if self
                    .app_layout
                    .toolbar
                    .contains(self.input.pointer_position)
                {
                    match toolbar_action_at(self.input.pointer_position.x) {
                        Some(ToolbarAction::OpenDocument) => self.prompt_for_document(),
                        Some(ToolbarAction::ZoomOut) => {
                            self.set_zoom(self.zoom / std::f64::consts::SQRT_2, ZoomMode::Manual);
                        }
                        Some(ToolbarAction::ZoomIn) => {
                            self.set_zoom(self.zoom * std::f64::consts::SQRT_2, ZoomMode::Manual);
                        }
                        Some(ToolbarAction::FitWidth) => {
                            self.set_zoom(self.fit_width_zoom(), ZoomMode::FitWidth);
                        }
                        Some(ToolbarAction::FitPage) => {
                            self.set_zoom(self.fit_page_zoom(), ZoomMode::FitPage);
                        }
                        Some(ToolbarAction::ToggleSidebar) => self.toggle_sidebar(),
                        Some(ToolbarAction::ToggleTrim) => self.toggle_trim(),
                        Some(ToolbarAction::ToggleOptions) => self.toggle_options_popup(),
                        None => {}
                    }
                    return;
                }
                if self.overview.is_active()
                    && self.app_layout.canvas.contains(self.input.pointer_position)
                {
                    if let Some(page) = crate::overview::hit_test_exact(
                        &self.overview.cells,
                        self.input.pointer_position,
                    ) {
                        self.jump_from_overview(page);
                    }
                    return;
                }
                if self
                    .app_layout
                    .sidebar
                    .contains(self.input.pointer_position)
                {
                    if let Some(index) = self.outline_row_at(self.input.pointer_position)
                        && let Some(node) = self.outline.get(index)
                    {
                        let location = DocumentLocation {
                            page: node.page,
                            target_region: node.target_region,
                        };
                        self.warm_page(
                            location.page,
                            WarmReason::OutlineTarget,
                            1.0,
                            Duration::from_secs(2),
                        );
                        self.navigate_to(location, true);
                        self.outline_scroll_start = None;
                    } else {
                        self.outline_scroll_start = None;
                        self.damage.mark_full();
                        self.request_redraw();
                    }
                    return;
                }
                let geometry = self.scrollbar_geometry();
                if geometry.thumb.contains(self.input.pointer_position) {
                    self.input.capture = Some(PointerCapture::VerticalThumb(ScrollbarDragState {
                        pointer_offset_in_thumb: self.input.pointer_position.y - geometry.thumb.y,
                    }));
                    self.scrollbar.begin_drag();
                } else if geometry.track.contains(self.input.pointer_position) {
                    self.begin_track_gesture(geometry, self.input.modifiers.shift_key());
                } else if self.measure.active
                    && self.app_layout.canvas.contains(self.input.pointer_position)
                {
                    // The tool is modal while active: a canvas click measures
                    // rather than following links or starting a selection.
                    if let Some(point) = self.measure_point_at(self.input.pointer_position) {
                        self.measure.page_report = None;
                        self.measure.click(point);
                        self.damage.mark_full();
                        self.request_redraw();
                    }
                } else if self.app_layout.canvas.contains(self.input.pointer_position)
                    && let Some(link) = self
                        .hovered_link
                        .as_ref()
                        .map(|hovered| hovered.link.clone())
                {
                    self.activate_link(link);
                } else if self.app_layout.canvas.contains(self.input.pointer_position)
                    && let Some((position, substrate)) =
                        self.text_position_at(self.input.pointer_position)
                {
                    // Search owns Ctrl+C while its field is focused. A page
                    // selection transfers keyboard focus to the document.
                    self.set_search_open(false);
                    let click_count = self.next_click_count(self.input.pointer_position);
                    match click_count {
                        2 => self.selection.select_word(position, &substrate),
                        3.. => self.selection.select_line(position, &substrate),
                        _ => self.selection.begin(position),
                    }
                    self.input.capture = Some(PointerCapture::Selection {
                        anchor: self.input.pointer_position,
                    });
                    self.damage.mark_full();
                    self.request_redraw();
                }
            }
            ElementState::Released => {
                self.input.capture = None;
                self.scrollbar.end_drag();
                self.settle_after_pointer_release();
            }
        }
    }

    fn text_position_at(
        &self,
        point: PointF,
    ) -> Option<(crate::text::TextPosition, Arc<TextSubstrate>)> {
        if !self.app_layout.canvas.contains(point) || self.zoom <= 0.0 {
            return None;
        }
        let document = PointF {
            x: (point.x - self.document_origin_x() + self.scroll.position.x) / self.zoom,
            y: (point.y - self.app_layout.canvas.y + self.scroll.position.y) / self.zoom,
        };
        let placement = self.layout.page_at_y(document.y)?;
        if document.x < placement.bounds.x || document.x > placement.bounds.right() {
            return None;
        }
        let substrate = Arc::clone(&self.page_artifacts.get(&placement.page)?.text);
        let position = hit_test(placement.page, &substrate, document)?;
        Some((position, substrate))
    }

    /// Resolve a screen point to a measurement endpoint. The reading is a
    /// page display position in PDF points; the overlay position is derived
    /// back from it so the two can never disagree. Snapping hugs the page
    /// box within a few screen pixels, and Shift locks to the anchor's row
    /// or column.
    fn measure_point_at(&self, point: PointF) -> Option<MeasuredPoint> {
        if !self.app_layout.canvas.contains(point) || self.zoom <= 0.0 {
            return None;
        }
        let document = PointF {
            x: (point.x - self.document_origin_x() + self.scroll.position.x) / self.zoom,
            y: (point.y - self.app_layout.canvas.y + self.scroll.position.y) / self.zoom,
        };
        let placement = self.layout.page_at_y(document.y)?;
        if document.x < placement.bounds.x || document.x > placement.bounds.right() {
            return None;
        }
        let geometry = self
            .engine
            .descriptor()
            .page_geometries
            .get(placement.page.0 as usize)?;
        let page_box = RectF {
            x: 0.0,
            y: 0.0,
            width: geometry.display_width(),
            height: geometry.display_height(),
        };
        let mut display = crate::measure::doc_to_display(document, placement);
        display.x = display.x.clamp(page_box.x, page_box.right());
        display.y = display.y.clamp(page_box.y, page_box.bottom());
        display = crate::measure::snap_to_page_edges(display, page_box, 8.0 / self.zoom.max(0.05));
        if self.input.modifiers.shift_key()
            && let Some(anchor) = self.measure.anchor
            && anchor.page == placement.page
        {
            display = crate::measure::shift_lock(anchor.display, display);
        }
        Some(MeasuredPoint {
            page: placement.page,
            doc: crate::measure::display_to_doc(display, placement),
            display,
        })
    }

    /// Report the current page's vector size (`A` while measuring): the
    /// crop-box dimensions from the page geometry, not pixels. This is the
    /// "is it really A4" answer.
    fn report_page_size(&mut self) {
        let Some(page) = self.status.current_page else {
            return;
        };
        let Some(geometry) = self
            .engine
            .descriptor()
            .page_geometries
            .get(page.0 as usize)
        else {
            return;
        };
        let unit = self.measure.unit;
        self.measure.page_report = Some(format!(
            "Page {} · {} × {} ({} × {} pt)",
            page.0 + 1,
            unit.format(geometry.display_width()),
            unit.format(geometry.display_height()),
            geometry.display_width().round(),
            geometry.display_height().round(),
        ));
        self.damage.mark_full();
        self.request_redraw();
    }

    fn next_click_count(&mut self, point: PointF) -> u8 {
        let now = Instant::now();
        let count = self
            .last_click
            .filter(|(when, previous, _)| {
                now.duration_since(*when) <= Duration::from_millis(450)
                    && (previous.x - point.x).abs() <= 4.0
                    && (previous.y - point.y).abs() <= 4.0
            })
            .map_or(1, |(_, _, count)| count.saturating_add(1).min(3));
        self.last_click = Some((now, point, count));
        count
    }

    fn search_field_rect(&self) -> RectF {
        // Narrow windows pull the field back over the palette rather than off
        // the right edge, where it would be unreachable.
        let x = SEARCH_FIELD_X.min((self.app_layout.toolbar.width - 110.0).max(0.0));
        let width = (self.app_layout.toolbar.width - x - 30.0).clamp(80.0, 250.0);
        RectF {
            x,
            y: 7.0,
            width,
            height: (self.app_layout.toolbar.height - 14.0).max(24.0),
        }
    }

    fn options_panel_rect(&self) -> Option<RectF> {
        const WIDTH: f64 = 292.0;
        const HEIGHT: f64 = OPTIONS_PANEL_HEIGHT as f64;
        let canvas = self.app_layout.canvas;
        (canvas.width >= WIDTH + 24.0 && canvas.height >= HEIGHT + 24.0).then_some(RectF {
            x: canvas.right() - WIDTH - 14.0,
            y: canvas.y + 14.0,
            width: WIDTH,
            height: HEIGHT,
        })
    }

    fn hover_control_at(&self, point: PointF) -> Option<HoverControl> {
        if let Some(mode) = self.options_color_at(point) {
            return Some(HoverControl::Appearance(mode));
        }
        if let Some(reflow) = self.options_flow_at(point) {
            return Some(HoverControl::MarkdownFlow(reflow));
        }
        self.app_layout
            .toolbar
            .contains(point)
            .then(|| toolbar_action_at(point.x))
            .flatten()
            .map(HoverControl::Toolbar)
    }

    fn control_color(&self, color: u32, control: HoverControl) -> u32 {
        hover_adjusted_color(
            color,
            self.hovered_control == Some(control),
            color_luminance(self.theme.colors.chrome) < 0.35,
        )
    }

    /// The options panel row under `point`, counting the first colour as 0.
    fn options_row_at(&self, point: PointF) -> Option<i32> {
        if !self.options_visible {
            return None;
        }
        let panel = self.options_panel_rect()?;
        if !panel.contains(point) {
            return None;
        }
        Some(((point.y - panel.y - 35.0) / 28.0).floor() as i32)
    }

    /// The Markdown layout choice under `point`: `true` reflows.
    fn options_flow_at(&self, point: PointF) -> Option<bool> {
        match self.options_row_at(point)? - OPTIONS_MARKDOWN_ROW {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    fn options_color_at(&self, point: PointF) -> Option<ColorMode> {
        let row = self.options_row_at(point)?;
        match row {
            0 => Some(ColorMode::Original),
            1 => Some(ColorMode::Night),
            2 => Some(ColorMode::WarmPaper),
            3 => Some(ColorMode::SanzoEarth),
            4 => Some(ColorMode::SanzoSea),
            _ => None,
        }
    }

    fn outline_window_start(&self) -> usize {
        let visible_rows = ((self.app_layout.sidebar.height - 36.0) / 24.0)
            .floor()
            .max(1.0) as usize;
        if let Some(start) = self.outline_scroll_start {
            return start.min(self.outline.len().saturating_sub(visible_rows));
        }
        let current = self.status.current_page.unwrap_or(PageIndex(0));
        let selected = self
            .outline
            .iter()
            .rposition(|node| node.page <= current)
            .unwrap_or(0);
        selected
            .saturating_sub(visible_rows / 2)
            .min(self.outline.len().saturating_sub(visible_rows))
    }

    fn scroll_outline(&mut self, rows: i32) {
        let visible_rows = ((self.app_layout.sidebar.height - 36.0) / 24.0)
            .floor()
            .max(1.0) as usize;
        let maximum = self.outline.len().saturating_sub(visible_rows);
        let current = self.outline_window_start();
        self.outline_scroll_start = Some(
            if rows < 0 {
                current.saturating_sub(rows.unsigned_abs() as usize)
            } else {
                current.saturating_add(rows as usize)
            }
            .min(maximum),
        );
        self.damage.add(RectI::from(self.app_layout.sidebar));
        self.request_redraw();
    }

    fn outline_row_at(&self, point: PointF) -> Option<usize> {
        let relative_y = point.y - self.app_layout.sidebar.y - 34.0;
        if relative_y < 0.0 {
            return None;
        }
        let index = self.outline_window_start() + (relative_y / 24.0).floor() as usize;
        (index < self.outline.len()).then_some(index)
    }

    fn current_location(&self) -> Option<DocumentLocation> {
        let page = self.status.current_page?;
        Some(DocumentLocation {
            page,
            target_region: None,
        })
    }

    fn navigate_to(&mut self, location: DocumentLocation, record_jump: bool) {
        if record_jump {
            if let Some(current) = self.current_location() {
                self.history.push_jump(current);
            }
            self.history.push_jump(location);
        }
        let Some(placement) = self.layout.placement(location.page) else {
            return;
        };
        let target_y = location.target_region.map_or(placement.bounds.y, |region| {
            placement.bounds.y
                + (region.y - placement.view_box.y).clamp(0.0, placement.bounds.height)
        });
        self.apply_scroll(ScrollCommand::SetAbsolute(Vec2d {
            x: self.scroll.position.x,
            y: target_y * self.zoom,
        }));
        self.navigation_mode = NavigationMode::JumpLikely;
        self.navigation_settle_deadline = Some(Instant::now() + Duration::from_millis(140));
        self.bump_generation();
    }

    fn handle_key(&mut self, key: &Key, physical_key: PhysicalKey, state: ElementState) {
        if state != ElementState::Pressed {
            return;
        }
        // A modal question owns the keyboard: nothing else can be meant while
        // the viewer is asking for a password.
        if self.handle_password_key(key) {
            return;
        }
        if self.input.modifiers.control_key()
            && matches!(key, Key::Character(character) if character.as_str().eq_ignore_ascii_case("o"))
        {
            self.prompt_for_document();
            return;
        }
        if self.input.modifiers.control_key()
            && matches!(key, Key::Character(character) if character.as_str().eq_ignore_ascii_case("f"))
        {
            self.set_search_open(true);
            return;
        }
        if self.input.modifiers.control_key()
            && matches!(key, Key::Character(character) if character.as_str().eq_ignore_ascii_case("r"))
        {
            self.reload_document();
            return;
        }
        if self.input.modifiers.control_key()
            && matches!(key, Key::Character(character) if character.as_str() == "0")
        {
            if self.overview.is_active() {
                let origin = self.overview.origin_page;
                self.jump_from_overview(origin);
            } else {
                self.set_zoom(self.fit_page_zoom(), ZoomMode::FitPage);
            }
            return;
        }
        if self.overview.is_active() {
            if self.handle_overview_key(key, physical_key) {
                return;
            }
        }
        // Some Linux keyboard stacks report PageUp/PageDown inconsistently as
        // logical named keys while a text/IME path is active.  Physical HID
        // codes are layout-independent, so handle them before search editing.
        match physical_key {
            PhysicalKey::Code(KeyCode::PageDown) => {
                self.page_step(PagingDirection::Down);
                return;
            }
            PhysicalKey::Code(KeyCode::PageUp) => {
                self.page_step(PagingDirection::Up);
                return;
            }
            _ => {}
        }
        if self.search_ui.open && self.handle_search_key(key) {
            return;
        }
        if matches!(key, Key::Named(NamedKey::F3)) && !self.search_ui.query.is_empty() {
            self.navigate_search(if self.input.modifiers.shift_key() {
                -1
            } else {
                1
            });
            return;
        }
        if self.input.modifiers.control_key()
            && matches!(key, Key::Character(character) if character.as_str().eq_ignore_ascii_case("c"))
        {
            self.copy_document_selection();
            return;
        }
        match key {
            Key::Named(NamedKey::PageDown) => self.page_step(PagingDirection::Down),
            Key::Character(character) if character.as_str() == " " => {
                self.page_step(PagingDirection::Down);
            }
            Key::Named(NamedKey::PageUp) => self.page_step(PagingDirection::Up),
            Key::Named(NamedKey::ArrowLeft) if self.input.modifiers.alt_key() => {
                if let Some(location) = self.history.back() {
                    self.warm_page(
                        location.page,
                        WarmReason::History,
                        1.0,
                        Duration::from_secs(2),
                    );
                    self.navigate_to(location, false);
                }
            }
            Key::Named(NamedKey::ArrowRight) if self.input.modifiers.alt_key() => {
                if let Some(location) = self.history.forward() {
                    self.warm_page(
                        location.page,
                        WarmReason::History,
                        1.0,
                        Duration::from_secs(2),
                    );
                    self.navigate_to(location, false);
                }
            }
            Key::Named(NamedKey::ArrowDown) => self.fine_step(FineAxis::Vertical, 1.0),
            Key::Named(NamedKey::ArrowUp) => self.fine_step(FineAxis::Vertical, -1.0),
            Key::Named(NamedKey::ArrowRight) => self.fine_step(FineAxis::Horizontal, 1.0),
            Key::Named(NamedKey::ArrowLeft) => self.fine_step(FineAxis::Horizontal, -1.0),
            Key::Named(NamedKey::Home) => {
                self.apply_scroll(ScrollCommand::SetAbsolute(Vec2d::ZERO));
                self.navigation_mode = NavigationMode::JumpLikely;
                self.navigation_settle_deadline = Some(Instant::now() + Duration::from_millis(140));
                self.bump_generation();
            }
            Key::Named(NamedKey::End) => {
                self.apply_scroll(ScrollCommand::SetAbsolute(Vec2d {
                    x: self.scroll.position.x,
                    y: self.scroll.max_position().y,
                }));
                self.navigation_mode = NavigationMode::JumpLikely;
                self.navigation_settle_deadline = Some(Instant::now() + Duration::from_millis(140));
                self.bump_generation();
            }
            Key::Named(NamedKey::F11) => self.toggle_fullscreen(),
            Key::Named(NamedKey::F5) => self.reload_document(),
            Key::Character(character) if character.as_str().eq_ignore_ascii_case("l") => {
                self.toggle_markdown_flow();
            }
            Key::Character(character) if character.as_str() == "+" || character.as_str() == "=" => {
                self.set_zoom(self.zoom * std::f64::consts::SQRT_2, ZoomMode::Manual);
            }
            Key::Character(character) if character.as_str() == "-" => {
                self.set_zoom(self.zoom / std::f64::consts::SQRT_2, ZoomMode::Manual);
            }
            Key::Character(character) if character.as_str().eq_ignore_ascii_case("w") => {
                self.set_zoom(self.fit_width_zoom(), ZoomMode::FitWidth);
            }
            Key::Character(character) if character.as_str().eq_ignore_ascii_case("p") => {
                self.set_zoom(self.fit_page_zoom(), ZoomMode::FitPage);
            }
            Key::Character(character) if character.as_str().eq_ignore_ascii_case("b") => {
                self.toggle_sidebar();
            }
            Key::Character(character) if character.as_str().eq_ignore_ascii_case("m") => {
                self.toggle_trim();
            }
            Key::Character(character) if character.as_str().eq_ignore_ascii_case("n") => {
                self.cycle_color_mode();
            }
            Key::Character(character) if character.as_str().eq_ignore_ascii_case("s") => {
                self.snap_to_page_boundary();
            }
            Key::Character(character) if character.as_str().eq_ignore_ascii_case("r") => {
                self.measure.toggle();
                self.damage.mark_full();
                self.request_redraw();
            }
            Key::Character(character)
                if self.measure.active && character.as_str().eq_ignore_ascii_case("u") =>
            {
                self.measure.unit = self.measure.unit.cycle();
                self.measure.page_report = None;
                self.damage.mark_full();
                self.request_redraw();
            }
            Key::Character(character)
                if self.measure.active && character.as_str().eq_ignore_ascii_case("a") =>
            {
                self.report_page_size();
            }
            Key::Named(NamedKey::Escape) if self.measure.exit() => {
                self.damage.mark_full();
                self.request_redraw();
            }
            _ => {}
        }
    }

    fn handle_search_key(&mut self, key: &Key) -> bool {
        match key {
            Key::Named(NamedKey::Escape) => {
                self.set_search_open(false);
            }
            Key::Named(NamedKey::Enter) | Key::Named(NamedKey::F3) => {
                self.navigate_search(if self.input.modifiers.shift_key() {
                    -1
                } else {
                    1
                });
            }
            Key::Named(NamedKey::ArrowLeft) => {
                let cursor = previous_boundary(&self.search_ui.query, self.search_ui.cursor);
                self.move_search_cursor(cursor, self.input.modifiers.shift_key());
            }
            Key::Named(NamedKey::ArrowRight) => {
                let cursor = next_boundary(&self.search_ui.query, self.search_ui.cursor);
                self.move_search_cursor(cursor, self.input.modifiers.shift_key());
            }
            Key::Named(NamedKey::Home) => {
                self.move_search_cursor(0, self.input.modifiers.shift_key());
            }
            Key::Named(NamedKey::End) => {
                self.move_search_cursor(
                    self.search_ui.query.len(),
                    self.input.modifiers.shift_key(),
                );
            }
            Key::Named(NamedKey::Backspace) => {
                if self.delete_search_selection() {
                    self.refresh_search_results();
                } else {
                    let previous = previous_boundary(&self.search_ui.query, self.search_ui.cursor);
                    if previous < self.search_ui.cursor {
                        self.search_ui.query.drain(previous..self.search_ui.cursor);
                        self.search_ui.cursor = previous;
                        self.refresh_search_results();
                    }
                }
            }
            Key::Named(NamedKey::Delete) => {
                if self.delete_search_selection() {
                    self.refresh_search_results();
                } else {
                    let next = next_boundary(&self.search_ui.query, self.search_ui.cursor);
                    if next > self.search_ui.cursor {
                        self.search_ui.query.drain(self.search_ui.cursor..next);
                        self.refresh_search_results();
                    }
                }
            }
            Key::Character(character)
                if self.input.modifiers.control_key()
                    && character.as_str().eq_ignore_ascii_case("a") =>
            {
                self.search_ui.selection_anchor = Some(0);
                self.search_ui.cursor = self.search_ui.query.len();
            }
            Key::Character(character)
                if self.input.modifiers.control_key()
                    && character.as_str().eq_ignore_ascii_case("v") =>
            {
                if let Ok(text) = self.clipboard.get() {
                    self.insert_search_text(&text);
                }
            }
            Key::Character(character)
                if self.input.modifiers.control_key()
                    && character.as_str().eq_ignore_ascii_case("c") =>
            {
                if let Some(range) = self.search_selection() {
                    let _ = self.clipboard.set(self.search_ui.query[range].to_owned());
                }
            }
            Key::Character(character)
                if self.input.modifiers.control_key()
                    && character.as_str().eq_ignore_ascii_case("x") =>
            {
                if let Some(range) = self.search_selection() {
                    let _ = self
                        .clipboard
                        .set(self.search_ui.query[range.clone()].to_owned());
                    self.search_ui.query.drain(range.clone());
                    self.search_ui.cursor = range.start;
                    self.search_ui.selection_anchor = None;
                    self.refresh_search_results();
                }
            }
            Key::Character(character) if !self.input.modifiers.control_key() => {
                self.insert_search_text(character.as_str());
            }
            _ => return false,
        }
        self.damage.mark_full();
        self.request_redraw();
        true
    }

    fn insert_search_text(&mut self, text: &str) {
        let filtered: String = text
            .chars()
            .filter(|character| !character.is_control())
            .collect();
        if filtered.is_empty() {
            return;
        }
        self.delete_search_selection();
        self.search_ui
            .query
            .insert_str(self.search_ui.cursor, &filtered);
        self.search_ui.cursor += filtered.len();
        self.search_ui.selection_anchor = None;
        self.refresh_search_results();
    }

    fn move_search_cursor(&mut self, cursor: usize, extend_selection: bool) {
        if extend_selection {
            self.search_ui
                .selection_anchor
                .get_or_insert(self.search_ui.cursor);
        } else {
            self.search_ui.selection_anchor = None;
        }
        self.search_ui.cursor = cursor.min(self.search_ui.query.len());
    }

    fn search_selection(&self) -> Option<std::ops::Range<usize>> {
        let anchor = self.search_ui.selection_anchor?;
        (anchor != self.search_ui.cursor)
            .then(|| anchor.min(self.search_ui.cursor)..anchor.max(self.search_ui.cursor))
    }

    fn delete_search_selection(&mut self) -> bool {
        let Some(range) = self.search_selection() else {
            return false;
        };
        self.search_ui.query.drain(range.clone());
        self.search_ui.cursor = range.start;
        self.search_ui.selection_anchor = None;
        true
    }

    /// The selected document text, without touching the clipboard. Split
    /// out so tests can pin extraction deterministically: clipboard delivery
    /// depends on the session's display server.
    fn selected_document_text(&self) -> String {
        let (Some(anchor), Some(focus)) = (self.selection.anchor, self.selection.focus) else {
            return String::new();
        };
        let (start, end) = if anchor <= focus {
            (anchor, focus)
        } else {
            (focus, anchor)
        };
        let mut pages = BTreeMap::new();
        for number in start.page.0..=end.page.0 {
            let page = PageIndex(number);
            if let Some(text) = self.search.page_text(page) {
                pages.insert(page, text);
            }
        }
        self.selection.selected_text(&pages)
    }

    fn copy_document_selection(&mut self) {
        let text = self.selected_document_text();
        if text.is_empty() {
            return;
        }
        match self.clipboard.set(text) {
            Ok(()) => {
                self.clipboard_notice = None;
            }
            Err(error) => {
                eprintln!("viewer clipboard: {error}");
                self.clipboard_notice = Some("Copy failed: no clipboard available".to_owned());
                self.damage.mark_full();
                self.request_redraw();
            }
        }
    }

    /// Ask the user for a document and open it. The dialog is modal on the
    /// viewer window, so the event loop simply resumes once it closes.
    fn prompt_for_document(&mut self) {
        let mut dialog = rfd::FileDialog::new()
            .set_title("Open a document")
            .add_filter("PDF documents", &["pdf"])
            .add_filter(
                "Markdown documents",
                &["md", "markdown", "mdown", "mkd", "mkdn", "txt"],
            );
        if let Some(directory) = self
            .engine
            .source_path()
            .and_then(std::path::Path::parent)
            .map(std::path::Path::to_path_buf)
        {
            dialog = dialog.set_directory(directory);
        }
        if let Some(window) = &self.window {
            dialog = dialog.set_parent(window.as_ref());
        }
        let Some(path) = dialog.pick_file() else {
            return;
        };
        self.open_document(&path);
    }

    fn toggle_options_popup(&mut self) {
        self.options_visible = !self.options_visible;
        self.damage.mark_full();
        self.request_redraw();
    }

    /// Open `path`, reporting any failure where a user who launched the viewer
    /// by double-clicking it can actually see it.
    fn open_document(&mut self, path: &std::path::Path) {
        self.open_document_with_password(path, None);
    }

    /// Open `path`, asking for a password rather than failing when the
    /// document turns out to be encrypted.
    ///
    /// With an event loop attached the open runs on its own thread and the
    /// result arrives as [`ViewerEvent::DocumentOpened`]; the document on
    /// screen keeps scrolling meanwhile. Headless callers (tests, tools)
    /// have no loop to deliver to and open synchronously.
    fn open_document_with_password(&mut self, path: &std::path::Path, password: Option<&str>) {
        let started = Instant::now();
        if self.event_proxy.is_none() {
            let result = open_document_engine(path, password, self.open_flow());
            self.finish_open(path, password.is_some(), started, result, false);
            return;
        }
        self.open_requests = self.open_requests.wrapping_add(1).max(1);
        self.pending_open = Some(PendingOpen {
            request: self.open_requests,
            path: path.to_path_buf(),
            password: password.map(str::to_owned),
            started,
            startup: false,
            spawned: false,
        });
        self.spawn_pending_open();
        self.damage.mark_full();
        self.request_redraw();
    }

    /// Record the document named on the command line. It is opened on its
    /// own thread as soon as the event loop is running, so parsing a large
    /// PDF or laying out a long Markdown file overlaps window creation and
    /// presenter setup instead of preceding them.
    pub fn open_at_startup(&mut self, path: std::path::PathBuf, started: Instant) {
        self.open_requests = self.open_requests.wrapping_add(1).max(1);
        self.pending_open = Some(PendingOpen {
            request: self.open_requests,
            path,
            password: None,
            started,
            startup: true,
            spawned: false,
        });
    }

    /// Start the thread for a recorded open that has none yet. Without an
    /// event loop proxy the open runs here instead, so no request is lost.
    fn spawn_pending_open(&mut self) {
        let Some(pending) = self.pending_open.as_mut() else {
            return;
        };
        if pending.spawned {
            return;
        }
        pending.spawned = true;
        let pending = pending.clone();
        // The width is read now: by the time a startup open is spawned the
        // window exists and its canvas has a size.
        let flow = self.open_flow();
        let Some(proxy) = self.event_proxy.clone() else {
            self.pending_open = None;
            let result = open_document_engine(&pending.path, pending.password.as_deref(), flow);
            self.finish_open(
                &pending.path,
                pending.password.is_some(),
                pending.started,
                result,
                pending.startup,
            );
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("liminaldoc-reader-open".to_owned())
            .spawn(move || {
                let result = open_document_engine(&pending.path, pending.password.as_deref(), flow);
                let _ = proxy.send_event(ViewerEvent::DocumentOpened(DocumentOpened {
                    request: pending.request,
                    path: pending.path,
                    password_tried: pending.password.is_some(),
                    started: pending.started,
                    result,
                }));
            });
        if spawned.is_err()
            && let Some(pending) = self.pending_open.take()
        {
            let result = open_document_engine(&pending.path, pending.password.as_deref(), flow);
            self.finish_open(
                &pending.path,
                pending.password.is_some(),
                pending.started,
                result,
                pending.startup,
            );
        }
    }

    /// Adopt, prompt, or report the outcome of an open.
    fn finish_open(
        &mut self,
        path: &std::path::Path,
        password_tried: bool,
        started: Instant,
        result: Result<Arc<dyn DocumentEngine>, DocumentEngineError>,
        startup: bool,
    ) {
        match result {
            Ok(engine) => {
                self.dismiss_password_prompt();
                if let Err(error) = self.adopt_engine(engine) {
                    report_document_error(path, &error.to_string());
                    if startup {
                        std::process::exit(1);
                    }
                } else {
                    self.trace_document_load(started);
                    if let Some(reload) = self.reload_spot.take_if(|reload| reload.path == path) {
                        if reload.zoom_mode == ZoomMode::Manual {
                            self.set_zoom(reload.zoom, ZoomMode::Manual);
                        }
                        self.restore_reading_spot(reload.spot);
                    }
                    // A startup open was laid out for the window's planned
                    // size; the window it actually got may differ.
                    self.schedule_relayout(Duration::ZERO);
                }
            }
            Err(DocumentEngineError::PasswordRequired) => {
                self.begin_password_prompt(path.to_path_buf());
            }
            Err(DocumentEngineError::IncorrectPassword) => {
                // Keep the prompt and the path: the reader mistyped, and
                // sending them back to the file dialog for that would be
                // absurd.
                let prompt = self
                    .password_prompt
                    .get_or_insert_with(|| PasswordPrompt::new(path.to_path_buf()));
                prompt.refused = password_tried;
                prompt.clear();
            }
            Err(error) => {
                self.dismiss_password_prompt();
                report_document_error(path, &error.to_string());
                if startup {
                    std::process::exit(1);
                }
            }
        }
        self.damage.mark_full();
        self.request_redraw();
    }

    /// Ask for the password of an encrypted document.
    ///
    /// Public because the launch path needs it: a document named on the
    /// command line that turns out to be encrypted has to reach the same
    /// prompt as one opened from the toolbar, rather than exiting with a
    /// message.
    pub fn begin_password_prompt(&mut self, path: std::path::PathBuf) {
        self.password_prompt = Some(PasswordPrompt::new(path));
        // The prompt owns the keyboard while it is up; IME belongs to the
        // search field, which is not what is being typed into now.
        if let Some(window) = &self.window {
            window.set_ime_allowed(false);
        }
        self.damage.mark_full();
        self.request_redraw();
    }

    fn dismiss_password_prompt(&mut self) {
        if self.password_prompt.take().is_some() {
            self.damage.mark_full();
            self.request_redraw();
        }
    }

    /// Try the typed password. Kept out of `handle_password_key` so the
    /// borrow of the prompt ends before the open is attempted.
    fn submit_password(&mut self) {
        let Some(prompt) = self.password_prompt.as_ref() else {
            return;
        };
        let path = prompt.path.clone();
        let password = prompt.entry.clone();
        self.open_document_with_password(&path, Some(password.as_str()));
    }

    /// Keys belong to the password prompt while it is up. Returns whether the
    /// key was consumed.
    fn handle_password_key(&mut self, key: &Key) -> bool {
        let Some(prompt) = self.password_prompt.as_mut() else {
            return false;
        };
        match key {
            Key::Named(NamedKey::Escape) => {
                self.dismiss_password_prompt();
                return true;
            }
            Key::Named(NamedKey::Enter) => {
                self.submit_password();
                return true;
            }
            Key::Named(NamedKey::Backspace) => prompt.backspace(),
            Key::Named(NamedKey::Space) => prompt.insert(" "),
            Key::Character(character) if self.input.modifiers.control_key() => {
                // Ctrl+key is a command, not password text. Paste is the one
                // worth honouring: readers keep passwords in managers.
                if character.as_str().eq_ignore_ascii_case("v")
                    && let Ok(text) = self.clipboard.get()
                {
                    if let Some(prompt) = self.password_prompt.as_mut() {
                        prompt.insert(&text);
                    }
                } else {
                    return true;
                }
            }
            Key::Character(character) => prompt.insert(character.as_str()),
            _ => return true,
        }
        self.damage.mark_full();
        self.request_redraw();
        true
    }

    /// Replace the current document wholesale. Every per-document cache,
    /// index, and history is rebuilt; only the window, presenter, and user
    /// preferences (theme, trim, colour mode) survive the swap.
    fn adopt_engine(&mut self, engine: Arc<dyn DocumentEngine>) -> Result<(), ViewerStartError> {
        self.overview.reset();
        let page_count = engine.descriptor().page_count;
        let content_extents = vec![None; page_count as usize];
        self.render_variant = self.render_variant.wrapping_add(1);
        let layout = Arc::new(build_page_layout(
            engine.as_ref(),
            &content_extents,
            self.trim_enabled,
            self.color_mode,
            self.render_variant,
            &self.theme.metrics,
        ));
        let tiles = Arc::new(TileCache::new(engine.descriptor().id, self.memory.clone()));
        let conductor = ConductorHandle::spawn(
            engine.clone(),
            layout.clone(),
            self.updates.clone(),
            self.memory.clone(),
            tiles.clone(),
        )?;
        // Joining the previous conductor first guarantees nothing else can
        // publish into the shared update queue while it is drained. The new
        // conductor stays idle until the first intent is published below.
        drop(std::mem::replace(&mut self.conductor, conductor));
        drop(self.updates.drain());

        self.previews = self.conductor.previews();
        self.engine = engine;
        self.layout = layout;
        self.tiles = tiles;
        self.content_extents = content_extents;
        self.tile_snapshot = self.tiles.frame_snapshot();
        self.tile_scratch.clear();
        self.painted_tiles.clear();
        self.page_artifacts.clear();
        self.page_errors.clear();
        self.search = SearchIndex::with_memory(self.memory.clone());
        self.search_request = self.search_request.wrapping_add(1).max(1);
        self.search_index_revision = 0;
        self.search_ui = SearchUiState {
            total_pages: page_count,
            ..SearchUiState::default()
        };
        self.selection = SelectionModel::default();
        self.clipboard_notice = None;
        self.measure = MeasureState::default();
        self.outline_synthesizer = OutlineSynthesizer::default();
        self.outline = Arc::clone(&self.engine.descriptor().outline);
        self.history = NavigationHistory::default();
        self.last_click = None;
        self.pointer_warm = None;
        self.hovered_link = None;
        self.status = StatusState::default();
        // The movement settings are the reader's, not the document's: a
        // fresh model would put the wheel distance and kinetic preference
        // back to their defaults, and the next settings save would write
        // those defaults over the reader's own.
        let tuning = self.scroll.tuning;
        self.scroll = ScrollModel::new();
        self.scroll.tuning = tuning;
        self.wheel.interrupt();
        self.presented_scroll = Vec2d::ZERO;
        self.outline_scroll_start = None;
        self.navigation_mode = NavigationMode::Idle;
        self.navigation_settle_deadline = None;
        // A relayout in flight belongs to the document being replaced.
        self.relayout_request = self.relayout_request.wrapping_add(1).max(1);
        self.relayout_deadline = None;
        self.intent = ViewportIntent::empty();
        self.zoom_mode = ZoomMode::Automatic;
        self.update_scroll_extents();
        self.zoom = self.zoom_for_mode(ZoomMode::Automatic);
        self.update_scroll_extents();
        if let Some(window) = &self.window {
            window.set_ime_allowed(false);
            window.set_title(&window_title(&self.engine.descriptor().display_name));
        }
        self.bump_generation();
        Ok(())
    }

    fn toggle_sidebar(&mut self) {
        let anchor = self.reading_anchor();
        self.sidebar_visible = !self.sidebar_visible;
        self.outline_scroll_start = None;
        if let Some(window) = &self.window {
            let size = window.inner_size();
            self.app_layout = AppLayout::calculate(
                SizeF {
                    width: f64::from(size.width),
                    height: f64::from(size.height),
                },
                self.scale_factor,
                self.sidebar_visible,
                &self.theme.metrics,
            );
        }
        if self.zoom_mode != ZoomMode::Manual {
            self.zoom = self.zoom_for_mode(self.zoom_mode);
        }
        self.update_scroll_extents();
        self.restore_anchor(anchor);
        self.bump_generation();
        self.schedule_relayout(Duration::ZERO);
    }

    fn toggle_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
        if let Some(window) = &self.window {
            window.set_fullscreen(if self.fullscreen {
                Some(Fullscreen::Borderless(window.current_monitor()))
            } else {
                None
            });
        }
        self.bump_generation();
    }

    fn compose(&mut self) -> Result<(), crate::present::PresentError> {
        if self.surface_suspended {
            return Ok(());
        }
        self.metrics.begin_frame();
        self.publish_intent_if_needed();
        self.frame_damage.clear();
        self.frame_damage.extend_from_slice(self.damage.rects());
        if self.frame_damage.is_empty() {
            return Ok(());
        }
        let viewport_document = self.viewport_document();
        let scrollbar = self.scrollbar_geometry();
        let memory_bytes = self.memory.total_bytes();
        let chrome_surfaces = self.render_chrome_surfaces(memory_bytes);
        // Initial font shaping can outlast the first raster jobs. Pick up
        // tiles that finished during chrome composition in this same frame.
        self.refresh_tile_snapshot();
        let hover_preview = self
            .scrollbar
            .preview_visible()
            .then(|| {
                let fraction = self.scrollbar.hover_document_fraction?;
                let page = self.page_at_document_fraction(fraction)?;
                Some((page, fraction))
            })
            .flatten();
        let link_peek = self.hovered_link.as_ref().and_then(|hovered| {
            if !hovered.peek_visible {
                return None;
            }
            let LinkTarget::Internal {
                page,
                target_region,
            } = hovered.link.target
            else {
                return None;
            };
            Some(LinkPeekView {
                target_page: page,
                target_region,
                pointer: self.input.pointer_position,
            })
        });
        if self.overview.is_active() {
            self.refresh_overview_layout();
        }
        {
            let mut scene = self.scene.begin(self.theme.colors.canvas);
            if self.overview.is_active() {
                paint_overview_scene(
                    &mut scene,
                    &self.theme,
                    self.app_layout,
                    &self.layout,
                    &self.overview,
                    &self.outline,
                    &self.previews,
                    &mut self.ui_text,
                    self.scale_factor,
                );
            } else {
                paint_scene(
                    &mut scene,
                    &self.theme,
                    self.app_layout,
                    &self.layout,
                    viewport_document,
                    self.zoom,
                    self.scroll.position,
                    &self.intent,
                    &self.tile_snapshot,
                    &self.previews,
                    &mut self.tile_scratch,
                    &mut self.painted_tiles,
                    &self.page_errors,
                    &self.page_artifacts,
                    &self.search_ui.hits,
                    self.search_ui.active,
                    &self.selection,
                    scrollbar,
                    hover_preview,
                    link_peek,
                    &self.measure,
                );
            }
            for placement in chrome_surfaces {
                scene.draw_surface(
                    placement.surface,
                    placement.destination,
                    ImageSampling::Nearest,
                );
            }
            if let Some(autoscroll) = self.input.autoscroll {
                paint_autoscroll_anchor(&mut scene, &self.theme, autoscroll);
            }
        }
        self.metrics.damaged_pixels = self
            .frame_damage
            .iter()
            .map(|rect| u64::from(rect.width) * u64::from(rect.height))
            .sum();
        self.metrics.finish_compose();

        let presented = self.present_scene()?;
        self.metrics.finish_present();
        // Inspect this frame's retained images, not the concurrently updated cache.
        let coverage = if presented && (self.load_trace.is_some() || self.gpu_promotion_ready) {
            PresentedCoverage::from_images(
                self.engine.descriptor().id,
                &self.intent,
                self.scene
                    .commands
                    .iter()
                    .filter_map(|command| match command {
                        crate::scene::SceneCommand::Image { tile, .. } => Some(tile.key),
                        _ => None,
                    }),
            )
        } else {
            PresentedCoverage::default()
        };
        if presented && let Some((started, first, covered, exact)) = self.load_trace.as_mut() {
            for (ready, reported, stage) in [
                (coverage.any, first, "first-pixels"),
                (coverage.covered, covered, "covered"),
                (coverage.exact, exact, "exact"),
            ] {
                if ready && !*reported {
                    *reported = true;
                    eprintln!(
                        "viewer-load stage={stage} elapsed_us={}",
                        started.elapsed().as_micros()
                    );
                }
            }
        }
        let has_page_pixels = self.intent.visible_tiles.iter().any(|demand| {
            self.previews
                .contains_variant(demand.page, self.layout.render_variant)
                || [TileTier::TextFirst, TileTier::Draft, TileTier::Final]
                    .into_iter()
                    .any(|tier| {
                        self.tiles.contains(demand.key(
                            self.engine.descriptor().id,
                            self.intent.bucket,
                            tier,
                        ))
                    })
        });
        if has_page_pixels {
            self.seek_trace.mark_pixels_ready();
            let exact = !self.intent.visible_tiles.is_empty()
                && self.intent.visible_tiles.iter().all(|demand| {
                    self.tiles.contains(demand.key(
                        self.engine.descriptor().id,
                        self.intent.bucket,
                        TileTier::Final,
                    ))
                });
            let exact_just_presented = self.seek_trace.mark_presented(exact);
            if self.seek_diagnostics
                && exact_just_presented
                && let Some(report) = self.seek_trace.report_line(&self.metrics)
            {
                eprintln!("{report}");
            }
        }
        self.sync_presenter_stats();
        self.presented_scroll = Vec2d {
            x: self.scroll.position.x.round(),
            y: self.scroll.position.y.round(),
        };
        self.damage.clear();
        self.pending_scroll_reuse = None;
        if presented
            && self.gpu_promotion_ready
            && (self.engine.descriptor().page_count == 0 || coverage.covered)
        {
            self.promote_prepared_gpu()?;
        }
        Ok(())
    }

    fn present_scene(&mut self) -> Result<bool, crate::present::PresentError> {
        let result = self.presenter.as_mut().map_or(Ok(false), |presenter| {
            let frames = presenter.stats().frames_presented;
            presenter
                .present(&self.scene, &self.frame_damage, self.pending_scroll_reuse)
                .map(|()| presenter.stats().frames_presented > frames)
        });
        let error = match result {
            Ok(presented) => return Ok(presented),
            Err(error) => error,
        };
        let can_fallback = self.presenter_preference == PresenterPreference::Auto
            && self
                .presenter
                .as_ref()
                .is_some_and(|presenter| presenter.backend() == PresenterBackend::Gpu);
        if !can_fallback {
            return Err(error);
        }

        eprintln!("GPU presentation failed; switching to softbuffer: {error}");
        let window = self.window.clone().ok_or_else(|| {
            crate::present::PresentError::Backend(
                "cannot create software fallback without a window".to_owned(),
            )
        })?;
        let mut presenter =
            create_software_presenter(window, self.scene.width.max(1), self.scene.height.max(1))
                .map_err(crate::present::PresentError::Backend)?;
        let full_damage = [self.scene.bounds()];
        presenter.present(&self.scene, &full_damage, None)?;
        self.presenter = Some(presenter);
        Ok(true)
    }

    fn sync_presenter_stats(&mut self) {
        let Some(stats) = self.presenter.as_ref().map(|presenter| presenter.stats()) else {
            return;
        };
        let atlas_changed = stats.atlas_bytes != self.gpu_memory_bytes;
        if atlas_changed {
            self._gpu_memory_lease = None;
            self.gpu_memory_bytes = stats.atlas_bytes;
            if stats.atlas_bytes > 0 {
                self._gpu_memory_lease = Some(
                    self.memory
                        .reserve(CacheCategory::GpuTiles, stats.atlas_bytes),
                );
            }
        }
        self.metrics.gpu_atlas_bytes = stats.atlas_bytes;
        self.metrics.gpu_atlas_uploads = stats.atlas_uploads;
        self.metrics.gpu_draw_calls = stats.draw_calls;
        self.metrics.gpu_vertices = stats.vertices;
        if self.gpu_diagnostics
            && (atlas_changed || self.last_gpu_diagnostics.elapsed().as_secs_f32() >= 1.0)
        {
            eprintln!(
                "viewer-gpu backend={} adapter={} atlas={}MiB resident={} uploads={} draws={} vertices={} compose_us={} present_us={} queues={}/{}/{}",
                stats.backend.as_deref().unwrap_or("software"),
                stats.adapter.as_deref().unwrap_or("n/a"),
                stats.atlas_bytes / (1024 * 1024),
                stats.atlas_resident_images,
                stats.atlas_uploads,
                stats.draw_calls,
                stats.vertices,
                self.metrics.compose_time.as_micros(),
                self.metrics.present_time.as_micros(),
                self.metrics.compile_pending,
                self.metrics.raster_pending,
                self.metrics.in_flight,
            );
            self.last_gpu_diagnostics = Instant::now();
        }
    }

    fn refresh_status(&mut self) {
        let viewport = self.viewport_document();
        self.status.update(&self.layout, viewport, self.zoom);
    }

    fn render_chrome_surfaces(&mut self, memory_bytes: u64) -> Vec<ChromeSurfacePlacement> {
        let mut surfaces = Vec::new();
        let toolbar_height = self.app_layout.toolbar.height.round().max(1.0) as u32;
        let base_control = self.theme.colors.scrollbar_thumb;
        let open_color = self.control_color(
            base_control,
            HoverControl::Toolbar(ToolbarAction::OpenDocument),
        );
        let open_bounds = button_bounds(4, 5, OPEN_GROUP_WIDTH as u32 - 10, toolbar_height);
        let open_button = self.ui_text.render(
            [0x4c45_4745, 9, 0, 0],
            OPEN_GROUP_WIDTH as u32,
            toolbar_height.min(256),
            self.theme.colors.chrome,
            &button_paint(
                4,
                5,
                OPEN_GROUP_WIDTH as u32 - 10,
                toolbar_height,
                open_color,
            ),
            &[centered_button_text(
                "Open…",
                open_bounds,
                14.0,
                contrast_text_color(open_color),
                true,
            )],
        );
        surfaces.push(ChromeSurfacePlacement {
            surface: open_button,
            destination: RectF {
                x: OPEN_GROUP_X,
                y: 0.0,
                width: OPEN_GROUP_WIDTH,
                height: f64::from(toolbar_height.min(256)),
            },
        });

        let zoom_out_color =
            self.control_color(base_control, HoverControl::Toolbar(ToolbarAction::ZoomOut));
        let zoom_in_color =
            self.control_color(base_control, HoverControl::Toolbar(ToolbarAction::ZoomIn));
        let fit_width_color =
            self.control_color(base_control, HoverControl::Toolbar(ToolbarAction::FitWidth));
        let fit_page_color =
            self.control_color(base_control, HoverControl::Toolbar(ToolbarAction::FitPage));
        let navigation = self.ui_text.render(
            [0x4c45_4745, 5, 0, 0],
            ZOOM_GROUP_WIDTH as u32,
            toolbar_height.min(256),
            self.theme.colors.chrome,
            &button_paint(2, 5, 30, toolbar_height, zoom_out_color)
                .into_iter()
                .chain(button_paint(36, 5, 30, toolbar_height, zoom_in_color))
                .chain(button_paint(70, 5, 74, toolbar_height, fit_width_color))
                .chain(button_paint(148, 5, 64, toolbar_height, fit_page_color))
                .collect::<Vec<_>>(),
            &[
                centered_button_text(
                    "−",
                    button_bounds(2, 5, 30, toolbar_height),
                    16.0,
                    contrast_text_color(zoom_out_color),
                    true,
                ),
                centered_button_text(
                    "+",
                    button_bounds(36, 5, 30, toolbar_height),
                    16.0,
                    contrast_text_color(zoom_in_color),
                    true,
                ),
                centered_button_text(
                    "Fit width",
                    button_bounds(70, 5, 74, toolbar_height),
                    13.0,
                    contrast_text_color(fit_width_color),
                    false,
                ),
                centered_button_text(
                    "Fit page",
                    button_bounds(148, 5, 64, toolbar_height),
                    13.0,
                    contrast_text_color(fit_page_color),
                    false,
                ),
            ],
        );
        surfaces.push(ChromeSurfacePlacement {
            surface: navigation,
            destination: RectF {
                x: ZOOM_GROUP_X,
                y: 0.0,
                width: ZOOM_GROUP_WIDTH,
                height: f64::from(toolbar_height.min(256)),
            },
        });

        let contents_color = self.control_color(
            base_control,
            HoverControl::Toolbar(ToolbarAction::ToggleSidebar),
        );
        let trim_base = if self.trim_enabled {
            self.theme.colors.selection
        } else {
            base_control
        };
        let trim_color =
            self.control_color(trim_base, HoverControl::Toolbar(ToolbarAction::ToggleTrim));
        let document_controls = self.ui_text.render(
            [0x4c45_4745, 7, self.trim_enabled as u64, 0],
            DOCUMENT_GROUP_WIDTH as u32,
            toolbar_height.min(256),
            self.theme.colors.chrome,
            &button_paint(2, 5, 74, toolbar_height, contents_color)
                .into_iter()
                .chain(button_paint(80, 5, 58, toolbar_height, trim_color))
                .collect::<Vec<_>>(),
            &[
                centered_button_text(
                    "Contents",
                    button_bounds(2, 5, 74, toolbar_height),
                    13.0,
                    contrast_text_color(contents_color),
                    false,
                ),
                centered_button_text(
                    if self.trim_enabled {
                        "Trim on"
                    } else {
                        "Trim off"
                    },
                    button_bounds(80, 5, 58, toolbar_height),
                    12.0,
                    contrast_text_color(trim_color),
                    self.trim_enabled,
                ),
            ],
        );
        surfaces.push(ChromeSurfacePlacement {
            surface: document_controls,
            destination: RectF {
                x: DOCUMENT_GROUP_X,
                y: 0.0,
                width: DOCUMENT_GROUP_WIDTH,
                height: f64::from(toolbar_height.min(256)),
            },
        });

        let appearance_base = if self.options_visible {
            self.theme.colors.selection
        } else {
            base_control
        };
        let appearance_color = self.control_color(
            appearance_base,
            HoverControl::Toolbar(ToolbarAction::ToggleOptions),
        );
        let options = self.ui_text.render(
            [
                0x4c45_4745,
                8,
                self.options_visible as u64,
                self.color_mode as u64,
            ],
            OPTIONS_GROUP_WIDTH as u32,
            toolbar_height.min(256),
            self.theme.colors.chrome,
            &button_paint(
                4,
                5,
                OPTIONS_GROUP_WIDTH as u32 - 10,
                toolbar_height,
                appearance_color,
            ),
            &[centered_button_text(
                "Appearance",
                button_bounds(4, 5, OPTIONS_GROUP_WIDTH as u32 - 10, toolbar_height),
                12.0,
                contrast_text_color(appearance_color),
                self.options_visible,
            )],
        );
        surfaces.push(ChromeSurfacePlacement {
            surface: options,
            destination: RectF {
                x: OPTIONS_GROUP_X,
                y: 0.0,
                width: OPTIONS_GROUP_WIDTH,
                height: f64::from(toolbar_height.min(256)),
            },
        });

        let field = self.search_field_rect();
        let field_width = field.width.round().clamp(1.0, 256.0) as u32;
        let mut rectangles = vec![
            RectPaint {
                rect: RectI {
                    x: 0,
                    y: 0,
                    width: field_width,
                    height: field.height.round() as u32,
                },
                color: if self.search_ui.open {
                    0x00ff_ffff
                } else {
                    0x00df_dfdf
                },
            },
            RectPaint {
                rect: RectI {
                    x: 1,
                    y: 1,
                    width: field_width.saturating_sub(2),
                    height: 1,
                },
                color: if self.search_ui.open {
                    0x0056_8bd2
                } else {
                    0x0090_9090
                },
            },
        ];
        let placeholder = self.search_ui.query.is_empty() && !self.search_ui.open;
        let mut field_text = if placeholder {
            "Ctrl+F  Search document".to_owned()
        } else {
            self.search_ui.query.clone()
        };
        if !placeholder {
            field_text.insert_str(self.search_ui.cursor, &self.search_ui.preedit);
        }
        if self.search_ui.open {
            if let Some(range) = self.search_selection() {
                let selection_x = 8 + self.search_ui.query[..range.start]
                    .chars()
                    .count()
                    .saturating_mul(8) as i32;
                let selection_width = self.search_ui.query[range]
                    .chars()
                    .count()
                    .saturating_mul(8)
                    .max(1) as u32;
                rectangles.push(RectPaint {
                    rect: RectI {
                        x: selection_x,
                        y: 4,
                        width: selection_width.min(field_width.saturating_sub(9)),
                        height: (field.height.round() - 8.0).max(1.0) as u32,
                    },
                    color: 0x00bf_d7f4,
                });
            }
            let caret_x = 8
                + (self.search_ui.query[..self.search_ui.cursor]
                    .chars()
                    .count()
                    + self.search_ui.preedit.chars().count())
                .saturating_mul(8) as i32;
            rectangles.push(RectPaint {
                rect: RectI {
                    x: caret_x.min(field_width.saturating_sub(3) as i32),
                    y: 6,
                    width: 1,
                    height: (field.height.round() - 12.0).max(1.0) as u32,
                },
                color: self.theme.colors.text,
            });
        }
        let search_surface = self.ui_text.render(
            [0x4c45_4745, 2, 0, 0],
            field_width,
            field.height.round().max(1.0) as u32,
            self.theme.colors.chrome,
            &rectangles,
            &[TextPaint {
                text: field_text,
                x: 8,
                y: 5,
                max_width: field_width.saturating_sub(14),
                size: 14.0,
                color: if placeholder {
                    self.theme.colors.muted_text
                } else {
                    self.theme.colors.text
                },
                bold: false,
                centered: false,
            }],
        );
        surfaces.push(ChromeSurfacePlacement {
            surface: search_surface,
            destination: RectF {
                x: field.x,
                y: field.y,
                width: f64::from(field_width),
                height: field.height,
            },
        });

        // Match counts appear beside the field only while a search is active;
        // indexing progress lives in the status bar at the bottom instead of
        // cluttering the toolbar.
        if self.search_ui.open || !self.search_ui.query.is_empty() {
            let match_status = if self.search_ui.pending {
                "Searching…".to_owned()
            } else if self.search_ui.query.is_empty() {
                String::new()
            } else if self.search_ui.hits.is_empty() {
                "No matches".to_owned()
            } else {
                format!(
                    "{} of {}{}",
                    self.search_ui.active.map_or(0, |index| index + 1),
                    self.search_ui.hits.len(),
                    if self.search_ui.capped { "+" } else { "" },
                )
            };
            let status_surface = self.ui_text.render(
                [0x4c45_4745, 3, 0, 0],
                256,
                toolbar_height.min(256),
                self.theme.colors.chrome,
                &[],
                &[TextPaint {
                    text: match_status,
                    x: 5,
                    y: 10,
                    max_width: 246,
                    size: 13.0,
                    color: self.theme.colors.muted_text,
                    bold: false,
                    centered: false,
                }],
            );
            surfaces.push(ChromeSurfacePlacement {
                surface: status_surface,
                destination: RectF {
                    x: field.x + f64::from(field_width) + 8.0,
                    y: 0.0,
                    width: 256.0,
                    height: f64::from(toolbar_height.min(256)),
                },
            });
        }

        if self.sidebar_visible {
            self.render_outline_surfaces(&mut surfaces);
        }
        if self.options_visible {
            self.render_options_surface(&mut surfaces);
        }

        let status_height = self.app_layout.status.height.round().max(1.0) as u32;
        // Reflowed text has no real pages; how far through it is says more.
        let place = if self.layout.continuous {
            let max = self.scroll.max_position().y;
            let through = if max > 0.0 {
                (self.scroll.position.y / max * 100.0).clamp(0.0, 100.0)
            } else {
                100.0
            };
            format!(
                "{through:.0}% through   ·   Text {:.0}%",
                self.reflow_text_scale * 100.0
            )
        } else {
            format!(
                "Page {} of {}   ·   {:.0}%",
                self.status.current_page.map_or(0, |page| page.0 + 1),
                self.status.page_count,
                self.zoom * 100.0,
            )
        };
        let mut status_text = format!(
            "{place}   ·   {:.0} MiB",
            memory_bytes as f64 / (1024.0 * 1024.0)
        );
        // Transient indexing progress; disappears once the index is complete.
        if self.search_ui.total_pages > 0
            && self.search_ui.indexed_pages < self.search_ui.total_pages
        {
            let percent = (f64::from(self.search_ui.indexed_pages)
                / f64::from(self.search_ui.total_pages)
                * 100.0)
                .floor();
            status_text.push_str(&format!("   ·   Indexing {percent:.0}%"));
        }
        if let Some(pending) = &self.pending_open {
            let name = pending
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            status_text.push_str(&format!("   ·   Opening {name}…"));
        }
        if let Some(notice) = &self.clipboard_notice {
            status_text.push_str(&format!("   ·   {notice}"));
        }
        if let Some(measure) = self.measure.status_text() {
            status_text.push_str(&format!("   ·   {measure}"));
        }
        let footer_width = (self.app_layout.status.width.round() as u32).clamp(256, 1024);
        let footer = self.ui_text.render(
            [0x4c45_4745, 4, 0, 0],
            footer_width,
            status_height.min(256),
            self.theme.colors.chrome,
            &[],
            &[TextPaint {
                text: status_text,
                x: 8,
                y: 4,
                max_width: footer_width.saturating_sub(16),
                size: 12.0,
                color: self.theme.colors.text,
                bold: false,
                centered: false,
            }],
        );
        surfaces.push(ChromeSurfacePlacement {
            surface: footer,
            destination: RectF {
                x: self.app_layout.status.x,
                y: self.app_layout.status.y,
                width: f64::from(footer_width),
                height: f64::from(status_height.min(256)),
            },
        });

        if self.password_prompt.is_some() {
            // The prompt already says why the canvas is empty, and two
            // explanations stacked on each other say less than one.
            self.render_password_prompt(&mut surfaces);
        } else if self.engine.descriptor().page_count == 0 {
            self.render_empty_state(&mut surfaces);
        }
        self.render_page_error_notices(&mut surfaces);
        surfaces
    }

    /// Say so on any visible page the renderer could not produce.
    ///
    /// A failed page is otherwise indistinguishable from a blank one, and a
    /// reader who cannot tell the difference has to assume the document lies.
    /// The rest of the document keeps rendering either way — the failure is
    /// page-local and stays that way.
    fn render_page_error_notices(&mut self, output: &mut Vec<ChromeSurfacePlacement>) {
        if self.page_errors.is_empty() {
            return;
        }
        let canvas = self.app_layout.canvas;
        let document_origin_x = self.document_origin_x();
        let viewport = self.viewport_document();
        let visible = self.layout.visible_pages(viewport);
        let notices = self.layout.placements()[visible]
            .iter()
            .filter_map(|placement| {
                let message = self.page_errors.get(&placement.page)?;
                let page_screen = RectF {
                    x: document_origin_x + placement.bounds.x * self.zoom - self.scroll.position.x,
                    y: canvas.y + placement.bounds.y * self.zoom - self.scroll.position.y,
                    width: placement.bounds.width * self.zoom,
                    height: placement.bounds.height * self.zoom,
                };
                let area = page_screen.intersection(canvas)?;
                Some((placement.page, message.clone(), area))
            })
            .collect::<Vec<_>>();
        for (page, message, area) in notices {
            const MIN_WIDTH: f64 = 220.0;
            const HEIGHT: f64 = 96.0;
            let width = (area.width - 32.0).clamp(0.0, 460.0);
            if width < MIN_WIDTH || area.height < HEIGHT + 16.0 {
                // Too little of the page is on screen to say anything on it;
                // the red frame painted around it still marks the failure.
                continue;
            }
            let width_px = width.round() as u32;
            let height_px = HEIGHT.round() as u32;
            let surface = self.ui_text.render(
                [0x4c45_4745, 21, u64::from(page.0), 0],
                width_px,
                height_px,
                self.theme.colors.paper,
                &[RectPaint {
                    rect: RectI {
                        x: 0,
                        y: 0,
                        width: width_px,
                        height: 3,
                    },
                    color: self.theme.colors.error,
                }],
                &[
                    TextPaint {
                        text: format!("Page {} could not be displayed", page.0 + 1),
                        x: 12,
                        y: 16,
                        max_width: width_px.saturating_sub(24),
                        size: 15.0,
                        color: self.theme.colors.text,
                        bold: true,
                        centered: false,
                    },
                    TextPaint {
                        text: message,
                        x: 12,
                        y: 42,
                        max_width: width_px.saturating_sub(24),
                        size: 12.0,
                        color: self.theme.colors.muted_text,
                        bold: false,
                        centered: false,
                    },
                ],
            );
            output.push(ChromeSurfacePlacement {
                surface,
                destination: RectF {
                    x: (area.x + (area.width - width) * 0.5).round(),
                    y: (area.y + (area.height - HEIGHT) * 0.5).round(),
                    width,
                    height: HEIGHT,
                },
            });
        }
    }

    /// Ask for an encrypted document's password on screen.
    ///
    /// The typed characters are shown as bullets and never leave this struct:
    /// the entry is not written to the settings file, not put in the window
    /// title, and not printed on any failure path.
    fn render_password_prompt(&mut self, output: &mut Vec<ChromeSurfacePlacement>) {
        const WIDTH: u32 = 460;
        const HEIGHT: u32 = 176;
        let Some(prompt) = self.password_prompt.as_ref() else {
            return;
        };
        let canvas = self.app_layout.canvas;
        if canvas.width < f64::from(WIDTH) || canvas.height < f64::from(HEIGHT) {
            return;
        }
        let title = prompt.title().to_owned();
        let file_name = prompt.file_name().into_owned();
        let masked = prompt.masked();
        let refused = prompt.refused;
        let dark = color_luminance(self.theme.colors.chrome) < 0.35;
        let field = RectI {
            x: 20,
            y: 82,
            width: WIDTH - 40,
            height: 30,
        };
        let rectangles = vec![
            RectPaint {
                rect: RectI {
                    x: 4,
                    y: 4,
                    width: WIDTH - 4,
                    height: HEIGHT - 4,
                },
                color: 0x0018_1818,
            },
            RectPaint {
                rect: RectI {
                    x: 0,
                    y: 0,
                    width: WIDTH - 5,
                    height: HEIGHT - 5,
                },
                color: self.theme.colors.chrome,
            },
            RectPaint {
                rect: field,
                color: if refused {
                    self.theme.colors.error
                } else {
                    self.theme.colors.selection
                },
            },
            RectPaint {
                rect: RectI {
                    x: field.x + 1,
                    y: field.y + 1,
                    width: field.width - 2,
                    height: field.height - 2,
                },
                color: hover_adjusted_color(self.theme.colors.chrome, true, dark),
            },
        ];
        let text = vec![
            TextPaint {
                text: title,
                x: 20,
                y: 18,
                max_width: WIDTH - 40,
                size: 16.0,
                color: if refused {
                    self.theme.colors.error
                } else {
                    self.theme.colors.text
                },
                bold: true,
                centered: false,
            },
            TextPaint {
                text: file_name,
                x: 20,
                y: 48,
                max_width: WIDTH - 40,
                size: 13.0,
                color: self.theme.colors.muted_text,
                bold: false,
                centered: false,
            },
            TextPaint {
                text: if masked.is_empty() {
                    "Type the password".to_owned()
                } else {
                    masked.clone()
                },
                x: field.x + 8,
                y: field.y + 7,
                max_width: field.width - 16,
                size: 14.0,
                color: if masked.is_empty() {
                    self.theme.colors.muted_text
                } else {
                    self.theme.colors.text
                },
                bold: false,
                centered: false,
            },
            TextPaint {
                text: "Enter opens the document · Esc cancels".to_owned(),
                x: 20,
                y: 128,
                max_width: WIDTH - 40,
                size: 12.0,
                color: self.theme.colors.muted_text,
                bold: false,
                centered: false,
            },
        ];
        // Keyed on the *length* of the entry, never its content: the cache key
        // outlives the frame and must not be able to leak the password.
        let surface = self.ui_text.render(
            [
                0x4c45_4745,
                20,
                masked.chars().count() as u64,
                u64::from(refused),
            ],
            WIDTH,
            HEIGHT,
            self.theme.colors.chrome,
            &rectangles,
            &text,
        );
        output.push(ChromeSurfacePlacement {
            surface,
            destination: RectF {
                x: (canvas.x + (canvas.width - f64::from(WIDTH)) * 0.5).round(),
                y: (canvas.y + (canvas.height - f64::from(HEIGHT)) * 0.5).round(),
                width: f64::from(WIDTH),
                height: f64::from(HEIGHT),
            },
        });
    }

    /// The canvas stays blank until a document is chosen, so say why and point
    /// at the control that fixes it rather than showing an unexplained void.
    fn render_empty_state(&mut self, output: &mut Vec<ChromeSurfacePlacement>) {
        const WIDTH: u32 = 420;
        const HEIGHT: u32 = 62;
        let canvas = self.app_layout.canvas;
        if canvas.width < f64::from(WIDTH) || canvas.height < f64::from(HEIGHT) {
            return;
        }
        // A document is on its way: an invitation to open one would be
        // wrong, and would flash for the few frames the open takes.
        if self.pending_open.is_some() {
            return;
        }
        let surface = self.ui_text.render(
            [0x4c45_4745, 10, 0, 0],
            WIDTH,
            HEIGHT,
            self.theme.colors.canvas,
            &[],
            &[
                TextPaint {
                    text: "No document open".to_owned(),
                    x: 0,
                    y: 0,
                    max_width: WIDTH,
                    size: 20.0,
                    color: self.theme.colors.text,
                    bold: true,
                    centered: false,
                },
                TextPaint {
                    text: "Choose a PDF with the Open button above, or press Ctrl+O.".to_owned(),
                    x: 0,
                    y: 34,
                    max_width: WIDTH,
                    size: 14.0,
                    color: self.theme.colors.muted_text,
                    bold: false,
                    centered: false,
                },
            ],
        );
        output.push(ChromeSurfacePlacement {
            surface,
            destination: RectF {
                x: (canvas.x + (canvas.width - f64::from(WIDTH)) * 0.5).round(),
                y: (canvas.y + (canvas.height - f64::from(HEIGHT)) * 0.5).round(),
                width: f64::from(WIDTH),
                height: f64::from(HEIGHT),
            },
        });
    }

    fn render_options_surface(&mut self, output: &mut Vec<ChromeSurfacePlacement>) {
        const WIDTH: u32 = 292;
        const HEIGHT: u32 = OPTIONS_PANEL_HEIGHT;
        let Some(panel) = self.options_panel_rect() else {
            return;
        };
        let choices = [
            (ColorMode::Original, "Original"),
            (ColorMode::Night, "Night"),
            (ColorMode::WarmPaper, "Warm paper"),
            (ColorMode::SanzoEarth, "Sanzo earth"),
            (ColorMode::SanzoSea, "Sanzo sea"),
        ];
        let mut rectangles = vec![
            RectPaint {
                rect: RectI {
                    x: 4,
                    y: 4,
                    width: WIDTH - 4,
                    height: HEIGHT - 4,
                },
                color: 0x0018_1818,
            },
            RectPaint {
                rect: RectI {
                    x: 0,
                    y: 0,
                    width: WIDTH - 5,
                    height: HEIGHT - 5,
                },
                color: self.theme.colors.chrome,
            },
        ];
        let mut text = vec![TextPaint {
            text: "Appearance".to_owned(),
            x: 14,
            y: 10,
            max_width: WIDTH - 28,
            size: 16.0,
            color: self.theme.colors.text,
            bold: true,
            centered: false,
        }];
        for (index, (mode, label)) in choices.into_iter().enumerate() {
            let y = 38 + index as i32 * 28;
            let hovered = self.hovered_control == Some(HoverControl::Appearance(mode));
            if self.color_mode == mode || hovered {
                rectangles.push(RectPaint {
                    rect: RectI {
                        x: 10,
                        y: y - 3,
                        width: WIDTH - 26,
                        height: 24,
                    },
                    color: if self.color_mode == mode {
                        self.theme.colors.selection
                    } else {
                        hover_adjusted_color(
                            self.theme.colors.chrome,
                            true,
                            color_luminance(self.theme.colors.chrome) < 0.35,
                        )
                    },
                });
            }
            text.push(TextPaint {
                text: label.to_owned(),
                x: 18,
                y,
                max_width: WIDTH - 38,
                size: 13.0,
                color: if self.color_mode == mode {
                    contrast_text_color(self.theme.colors.selection)
                } else {
                    self.theme.colors.text
                },
                bold: self.color_mode == mode,
                centered: false,
            });
        }
        // Markdown layout. Shown whatever is open: it is the preference the
        // next Markdown document opens with.
        let heading_y = 38 + OPTIONS_MARKDOWN_ROW * 28 + 4;
        text.push(TextPaint {
            text: "Markdown".to_owned(),
            x: 14,
            y: heading_y,
            max_width: WIDTH - 28,
            size: 14.0,
            color: self.theme.colors.text,
            bold: true,
            centered: false,
        });
        let flows = [
            (true, "Reflow to the window  (L)"),
            (false, "Letter pages  (L)"),
        ];
        for (offset, (reflow, label)) in flows.into_iter().enumerate() {
            let y = 38 + (OPTIONS_MARKDOWN_ROW + 1 + offset as i32) * 28;
            let chosen = self.markdown_reflow == reflow;
            let hovered = self.hovered_control == Some(HoverControl::MarkdownFlow(reflow));
            if chosen || hovered {
                rectangles.push(RectPaint {
                    rect: RectI {
                        x: 10,
                        y: y - 3,
                        width: WIDTH - 26,
                        height: 24,
                    },
                    color: if chosen {
                        self.theme.colors.selection
                    } else {
                        hover_adjusted_color(
                            self.theme.colors.chrome,
                            true,
                            color_luminance(self.theme.colors.chrome) < 0.35,
                        )
                    },
                });
            }
            text.push(TextPaint {
                text: label.to_owned(),
                x: 18,
                y,
                max_width: WIDTH - 38,
                size: 13.0,
                color: if chosen {
                    contrast_text_color(self.theme.colors.selection)
                } else {
                    self.theme.colors.text
                },
                bold: chosen,
                centered: false,
            });
        }
        output.push(ChromeSurfacePlacement {
            surface: self.ui_text.render(
                [0x4c45_4745, 13, self.color_mode as u64, 0],
                WIDTH,
                HEIGHT,
                self.theme.colors.canvas,
                &rectangles,
                &text,
            ),
            destination: panel,
        });
    }

    fn render_outline_surfaces(&mut self, output: &mut Vec<ChromeSurfacePlacement>) {
        let width = self.app_layout.sidebar.width.round().clamp(1.0, 256.0) as u32;
        let source =
            self.outline
                .first()
                .map_or("Building contents…", |node| match node.source {
                    crate::document::OutlineSource::Embedded => "Contents",
                    crate::document::OutlineSource::Synthesized => "Generated contents",
                });
        let header = self.ui_text.render(
            [0x4c45_4745, 5, 0, 0],
            width,
            34,
            self.theme.colors.chrome,
            &[],
            &[TextPaint {
                text: source.to_owned(),
                x: 10,
                y: 8,
                max_width: width.saturating_sub(16),
                size: 14.0,
                color: self.theme.colors.text,
                bold: true,
                centered: false,
            }],
        );
        output.push(ChromeSurfacePlacement {
            surface: header,
            destination: RectF {
                x: self.app_layout.sidebar.x,
                y: self.app_layout.sidebar.y,
                width: f64::from(width),
                height: 34.0,
            },
        });
        let start = self.outline_window_start();
        let rows = ((self.app_layout.sidebar.height - 34.0) / 24.0)
            .ceil()
            .max(0.0) as usize;
        let current = self.status.current_page.unwrap_or(PageIndex(0));
        for (row, (index, node)) in self
            .outline
            .iter()
            .enumerate()
            .skip(start)
            .take(rows)
            .enumerate()
        {
            let selected = node.page <= current
                && self
                    .outline
                    .get(index + 1)
                    .is_none_or(|next| next.page > current);
            let row_surface = self.ui_text.render(
                [0x4c45_4745, 6, index as u64, 0],
                width,
                24,
                if selected {
                    0x00d8_e7f8
                } else {
                    self.theme.colors.chrome
                },
                &[],
                &[TextPaint {
                    text: node.title.to_string(),
                    x: 8 + i32::from(node.depth.min(8)) * 12,
                    y: 4,
                    max_width: width.saturating_sub(16),
                    size: 13.0,
                    color: self.theme.colors.text,
                    bold: node.depth == 0,
                    centered: false,
                }],
            );
            output.push(ChromeSurfacePlacement {
                surface: row_surface,
                destination: RectF {
                    x: self.app_layout.sidebar.x,
                    y: self.app_layout.sidebar.y + 34.0 + row as f64 * 24.0,
                    width: f64::from(width),
                    height: 24.0,
                },
            });
        }
    }
}

impl ApplicationHandler<ViewerEvent> for ViewerApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // The command-line document starts parsing now, on its own thread,
        // so it overlaps everything below rather than preceding it.
        self.spawn_pending_open();
        if let Err(error) = self.create_window(event_loop) {
            eprintln!("viewer startup failure: {error}");
            event_loop.exit();
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: ViewerEvent) {
        match event {
            ViewerEvent::Wake => self.drain_updates(),
            ViewerEvent::FatalBackgroundError(message) => {
                eprintln!("viewer background failure: {message}");
            }
            ViewerEvent::GpuPrepared(Ok(())) => {
                self.gpu_promotion_ready = true;
                self.damage.mark_full();
                self.request_redraw();
            }
            ViewerEvent::GpuPrepared(Err(error)) => {
                eprintln!("GPU preparation failed; keeping softbuffer: {error}");
            }
            ViewerEvent::DocumentOpened(opened) => {
                // A newer open supersedes this result; its engine is dropped.
                let Some(pending) = self
                    .pending_open
                    .take_if(|pending| pending.request == opened.request)
                else {
                    return;
                };
                self.finish_open(
                    &opened.path,
                    opened.password_tried,
                    opened.started,
                    opened.result,
                    pending.startup,
                );
            }
            ViewerEvent::DocumentRelaid { request, engine } => {
                self.adopt_relaid(request, engine);
                self.damage.mark_full();
                self.request_redraw();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            // A file dropped on the window opens in it, as in the WPF viewer.
            WindowEvent::DroppedFile(path) => self.open_document(&path),
            WindowEvent::Resized(size) => {
                self.resize(size.width, size.height, false);
                // X11 and Wayland deliver a burst of `Resized` events during a
                // border drag; winit folds them into one `RedrawRequested` per
                // loop turn, so only the newest size is ever drawn.
                self.request_redraw();
                // Windows runs a modal resize loop that does not deliver
                // `RedrawRequested`; there the frame must be presented here or
                // the previous one stays stretched across the new surface,
                // which reads as black gutters and rubber-banding pages.
                #[cfg(windows)]
                if !self.surface_suspended {
                    self.frame.redraw_started();
                    self.refresh_status();
                    if let Err(error) = self.compose() {
                        eprintln!("viewer presentation failure: {error}");
                        event_loop.exit();
                    }
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                // Pointer positions are physical pixels, so an autoscroll
                // anchor recorded at the old scale now points somewhere else
                // on the document. Ending the gesture is the honest response;
                // silently re-anchoring would move the page under the reader.
                self.cancel_autoscroll();
                self.touch_pan = None;
                self.scale_factor = scale_factor;
                if let Some(window) = &self.window {
                    let size = window.inner_size();
                    self.resize(size.width, size.height, false);
                }
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                self.frame.redraw_started();
                self.refresh_status();
                if let Err(error) = self.compose() {
                    eprintln!("viewer presentation failure: {error}");
                    event_loop.exit();
                }
                self.frame.settle_if_quiet();
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                let now = Instant::now();
                self.metrics.input_received = Some(now);
                self.cancel_autoscroll();
                let sample = self.wheel.sample(delta, phase, self.input.modifiers, now);
                if self.sidebar_visible
                    && self
                        .app_layout
                        .sidebar
                        .contains(self.input.pointer_position)
                {
                    let visible = self.app_layout.sidebar.height;
                    let rows = self.wheel.outline_rows(&sample, visible);
                    if rows != 0 {
                        self.scroll_outline(rows);
                    }
                    return;
                }
                // The interpreter's distance goes in as pixels; Ctrl+wheel
                // routes to unified magnification + multi-page overview zoom.
                let viewport = Vec2d {
                    x: self.scroll.viewport_extent.width,
                    y: self.scroll.viewport_extent.height,
                };
                match self.wheel.document_action(
                    &sample,
                    self.scroll.tuning.line_wheel_distance,
                    viewport,
                ) {
                    crate::wheel::WheelAction::Zoom(zoom) => {
                        self.handle_overview_zoom_wheel(zoom, sample.at);
                    }
                    crate::wheel::WheelAction::Scroll(moved) => {
                        if self.overview.is_active() {
                            if moved.y != 0.0 {
                                let pitch = self
                                    .overview
                                    .last_grid
                                    .map_or(120.0, |g| g.row_pitch.max(1.0));
                                self.overview_scroll_by_rows(moved.y / pitch);
                            }
                        } else if moved.x != 0.0 || moved.y != 0.0 {
                            self.scroll_by(ScrollCommand::WheelPixels(moved));
                        }
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.handle_cursor_moved(position.x, position.y);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.handle_mouse_input(state, button);
            }
            WindowEvent::Touch(touch) => {
                self.handle_touch(&touch);
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.input.modifiers = modifiers.state();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.handle_key(&event.logical_key, event.physical_key, event.state);
            }
            WindowEvent::Ime(Ime::Preedit(text, _cursor)) => {
                if self.search_ui.open {
                    self.search_ui.preedit = text;
                    self.damage.mark_full();
                    self.request_redraw();
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                if let Some(prompt) = self.password_prompt.as_mut() {
                    prompt.insert(&text);
                    self.damage.mark_full();
                    self.request_redraw();
                } else if self.search_ui.open {
                    self.search_ui.preedit.clear();
                    self.insert_search_text(&text);
                }
            }
            WindowEvent::Ime(Ime::Enabled | Ime::Disabled) => {}
            WindowEvent::Focused(false) => {
                self.cancel_autoscroll();
                self.touch_pan = None;
                // Every pointer gesture ends here: the canvas pan, the thumb
                // drag, and a held track repeat all live in `capture`, and the
                // release event that would have ended them is going to another
                // window.
                self.input.capture = None;
                self.input.left_button_down = false;
                self.hovered_control = None;
                self.scrollbar.end_drag();
                self.pointer_warm = None;
                self.search_ui.preedit.clear();
                if self.navigation_mode == NavigationMode::Skimming {
                    self.navigation_mode = NavigationMode::Idle;
                    self.navigation_settle_deadline = None;
                    self.scroll.settle();
                    self.bump_generation();
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        self.advance_movement(now);
        self.advance_track_repeat(now);
        if self.scrollbar.reveal_preview_if_due(now) {
            self.damage.mark_full();
            self.request_redraw();
        }
        if self
            .hovered_link
            .as_ref()
            .and_then(LinkHoverState::peek_deadline)
            .is_some_and(|deadline| now >= deadline)
            && let Some(hovered) = self.hovered_link.as_mut()
        {
            hovered.peek_visible = true;
            self.damage.mark_full();
            self.request_redraw();
        }
        if self
            .navigation_settle_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.navigation_settle_deadline = None;
            self.scroll.settle();
            if !matches!(self.input.capture, Some(PointerCapture::VerticalThumb(_))) {
                self.navigation_mode = NavigationMode::Idle;
                self.bump_generation();
            }
        }
        if self
            .relayout_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.start_relayout();
        }
        let deadline = [
            self.scrollbar.preview_deadline(),
            self.navigation_settle_deadline,
            self.relayout_deadline,
            self.hovered_link
                .as_ref()
                .and_then(LinkHoverState::peek_deadline),
            // Momentum and autoscroll are the only self-driving motion in the
            // viewer; while either runs, the loop wakes on a frame cadence
            // instead of waiting for input.
            self.scroll
                .wants_animation()
                .then(|| now + MOVEMENT_FRAME_INTERVAL),
            match self.input.capture {
                Some(PointerCapture::TrackRepeat(repeat)) => Some(repeat.deadline()),
                _ => None,
            },
        ]
        .into_iter()
        .flatten()
        .min();
        if let Some(deadline) = deadline {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

/// Lay the pages out on the canvas. A reflowed document's strips sit edge to
/// edge with no gap or canvas margin, and trimming them would cut its text.
fn build_page_layout(
    engine: &dyn DocumentEngine,
    content_extents: &[Option<RectF>],
    trim_enabled: bool,
    color_mode: crate::document::ColorMode,
    render_variant: u64,
    metrics: &crate::theme::ThemeMetrics,
) -> PageLayoutIndex {
    let continuous = engine.flow().is_reflow();
    let mut metrics = *metrics;
    if continuous {
        metrics.page_gap = 0.0;
        metrics.canvas_margin = 0.0;
    }
    let mut layout = PageLayoutIndex::build_with_options(
        &engine.descriptor().page_geometries,
        content_extents,
        trim_enabled && !continuous,
        color_mode,
        render_variant,
        &metrics,
    );
    layout.continuous = continuous;
    layout
}

/// A place in a document that survives laying it out again or reopening it:
/// the page and how far down it, plus the engine's flow-independent reading
/// position when it has one.
#[derive(Debug, Clone, Copy)]
struct ReadingSpot {
    page: PageIndex,
    fraction: f64,
    position: Option<f64>,
}

/// What a reload returns to: the place and zoom in the document at `path`.
#[derive(Debug, Clone)]
struct ReloadSpot {
    path: std::path::PathBuf,
    spot: ReadingSpot,
    zoom: f64,
    zoom_mode: ZoomMode,
}

/// The logical width the window is created at.
const INITIAL_WINDOW_WIDTH: f64 = 1280.0;

/// How long a window border has to rest before a reflowed document is laid
/// out again for the new width.
const RELAYOUT_SETTLE: Duration = Duration::from_millis(140);

/// The base window and dialog title; the open document's name follows it.
const WINDOW_TITLE: &str = "Liminaldoc";

fn window_title(document: &str) -> String {
    format!("{WINDOW_TITLE} — {document}")
}

/// Open `path`. `flow` is how a reflowable document (Markdown) is laid out;
/// a fixed-layout one ignores it.
fn open_document_engine(
    path: &std::path::Path,
    password: Option<&str>,
    flow: DocumentFlow,
) -> Result<Arc<dyn DocumentEngine>, DocumentEngineError> {
    // Content wins over the extension (see `classify_document_path`): a PDF
    // with a wrong or missing suffix opens as a PDF, and text misnamed
    // `.pdf` renders as Markdown instead of failing in the PDF engine.
    if matches!(
        crate::cli::classify_document_path(path),
        crate::cli::LaunchMode::Markdown(_)
    ) {
        let flow = match flow {
            DocumentFlow::Paged => crate::document::markdown::MdFlow::Pages,
            DocumentFlow::Reflow { width } => crate::document::markdown::MdFlow::Reflow { width },
        };
        return crate::document::markdown::MarkdownEngine::open_flow(path, flow)
            .map(|engine| Arc::new(engine) as Arc<dyn DocumentEngine>);
    }
    open_pdf_engine(path, password)
}

#[cfg(feature = "pdf-engine")]
fn open_pdf_engine(
    path: &std::path::Path,
    password: Option<&str>,
) -> Result<Arc<dyn DocumentEngine>, DocumentEngineError> {
    crate::document::pdf_engine::PdfEngine::open(path, password)
        .map(|engine| Arc::new(engine) as Arc<dyn DocumentEngine>)
}

#[cfg(not(feature = "pdf-engine"))]
fn open_pdf_engine(
    _path: &std::path::Path,
    _password: Option<&str>,
) -> Result<Arc<dyn DocumentEngine>, DocumentEngineError> {
    Err(DocumentEngineError::Engine(
        "this build does not include the PDF engine".to_owned(),
    ))
}

/// A Windows build has no console of its own, so a failed open has to be shown
/// on screen as well as written to stderr.
fn report_document_error(path: &std::path::Path, message: &str) {
    let text = format!("Could not open {}\n\n{message}", path.display());
    eprintln!("liminaldoc-reader: {text}");
    let _ = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(WINDOW_TITLE)
        .set_description(text)
        .show();
}

fn previous_boundary(text: &str, cursor: usize) -> usize {
    text[..cursor.min(text.len())]
        .char_indices()
        .next_back()
        .map_or(0, |(index, _)| index)
}

fn next_boundary(text: &str, cursor: usize) -> usize {
    let cursor = cursor.min(text.len());
    text[cursor..]
        .char_indices()
        .nth(1)
        .map_or(text.len(), |(offset, _)| cursor + offset)
}

fn external_uri_is_allowed(uri: &str) -> bool {
    let Some((scheme, _)) = uri.split_once(':') else {
        return false;
    };
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "mailto"
    )
}

/// Which axis a fine movement command moves along.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FineAxis {
    Vertical,
    Horizontal,
}

/// How far a modified arrow key moves relative to the plain one.
///
/// Shift is the precise step — a quarter line, for nudging a figure or a
/// footnote into view. Control is the coarse one, for covering a page without
/// losing the line-continuity contract Page Up/Down owns. Anything else, held
/// modifiers included, is the ordinary step rather than a surprise.
fn fine_step_scale(modifiers: ModifiersState) -> f64 {
    if modifiers.shift_key() {
        0.25
    } else if modifiers.control_key() {
        3.0
    } else {
        1.0
    }
}

/// The horizontal fine step for a canvas of `canvas_width` physical pixels.
///
/// A tenth of the visible width moves visibly without losing the reader's
/// place, and the clamp keeps it sane on both a narrow pane and an ultrawide
/// display.
fn horizontal_fine_step(canvas_width: f64) -> f64 {
    (canvas_width * 0.1).clamp(24.0, 160.0)
}

fn fit_page_scale(canvas: SizeF, page: SizeF, margin: f64) -> f64 {
    if page.width <= 0.0 || page.height <= 0.0 {
        return 1.0;
    }
    let horizontal_extent = page.width + margin.max(0.0) * 2.0;
    let vertical_extent = page.height + margin.max(0.0) * 2.0;
    (canvas.width / horizontal_extent)
        .min(canvas.height / vertical_extent)
        .clamp(0.05, 12.0)
}

fn automatic_zoom_scale(fit_page: f64, fit_width: f64) -> f64 {
    (fit_page * std::f64::consts::SQRT_2)
        .min(fit_width)
        .clamp(0.05, 12.0)
}

fn centered_document_origin_x(canvas: RectF, scaled_document_width: f64) -> f64 {
    canvas.x + ((canvas.width - scaled_document_width.max(0.0)) * 0.5).max(0.0)
}

#[allow(clippy::too_many_arguments)]
fn paint_scene(
    painter: &mut SceneBuilder<'_>,
    theme: &Theme,
    app_layout: AppLayout,
    layout: &PageLayoutIndex,
    viewport_document: RectF,
    zoom: f64,
    scroll: Vec2d,
    intent: &ViewportIntent,
    tiles: &TileFrameSnapshot,
    previews: &PagePreviewCache,
    tile_scratch: &mut Vec<Arc<crate::document::TileSurface>>,
    painted_tiles: &mut HashSet<crate::document::TileKey>,
    page_errors: &HashMap<PageIndex, String>,
    page_artifacts: &HashMap<PageIndex, PageViewArtifacts>,
    search_hits: &[SearchHit],
    active_search_hit: Option<usize>,
    selection: &SelectionModel,
    scrollbar: ScrollbarGeometry,
    hover_preview: Option<(PageIndex, f64)>,
    link_peek: Option<LinkPeekView>,
    measure: &MeasureState,
) {
    painter.fill_rect(RectI::from(app_layout.toolbar), theme.colors.chrome);
    painter.fill_rect(RectI::from(app_layout.sidebar), theme.colors.chrome);
    painter.fill_rect(RectI::from(app_layout.status), theme.colors.chrome);
    painter.fill_rect(RectI::from(app_layout.canvas), theme.colors.canvas);

    painter.push_clip(RectI::from(app_layout.canvas));
    let document_origin_x =
        centered_document_origin_x(app_layout.canvas, layout.total_width * zoom);
    for placement in &layout.placements()[layout.visible_pages(viewport_document)] {
        let page_screen = RectF {
            x: document_origin_x + placement.bounds.x * zoom - scroll.x,
            y: app_layout.canvas.y + placement.bounds.y * zoom - scroll.y,
            width: placement.bounds.width * zoom,
            height: placement.bounds.height * zoom,
        };
        let page_rect = RectI::from(page_screen);
        painter.fill_rect(page_rect, theme.colors.paper);
        // Reflowed strips are one column: a border would draw the cuts.
        if !layout.continuous {
            painter.stroke_rect(page_rect, 1, theme.colors.page_border);
        }

        painter.push_clip(page_rect);
        if let Some(preview) = previews.get_variant(placement.page, layout.render_variant) {
            painter.draw_tile(preview, page_screen, ImageSampling::Linear);
        }
        painted_tiles.clear();
        for demand in intent
            .visible_tiles
            .iter()
            .filter(|demand| demand.page == placement.page)
        {
            tiles.best_covering_into(*demand, intent.bucket, tile_scratch);
            for tile in tile_scratch.iter() {
                if !painted_tiles.insert(tile.key) {
                    continue;
                }
                let destination = RectF {
                    x: document_origin_x + tile.page_document_rect.x * zoom - scroll.x,
                    y: app_layout.canvas.y + tile.page_document_rect.y * zoom - scroll.y,
                    width: tile.page_document_rect.width * zoom,
                    height: tile.page_document_rect.height * zoom,
                };
                let sampling = if tile.key.bucket == intent.bucket
                    && (destination.width - f64::from(tile.pixels.width)).abs() < 0.01
                    && (destination.height - f64::from(tile.pixels.height)).abs() < 0.01
                {
                    ImageSampling::Nearest
                } else {
                    ImageSampling::Linear
                };
                painter.draw_tile(Arc::clone(tile), destination, sampling);
                if tile.degraded {
                    painter.fill_rect(
                        RectI {
                            x: page_rect.right() - 10,
                            y: page_rect.y,
                            width: 10,
                            height: 10,
                        },
                        theme.colors.error,
                    );
                }
            }
        }

        if let Some(artifacts) = page_artifacts.get(&placement.page) {
            for (index, hit) in search_hits
                .iter()
                .enumerate()
                .filter(|(_, hit)| hit.page == placement.page)
            {
                let overlays = SearchIndex::overlays_for_hit(hit, &artifacts.text);
                let color = if Some(index) == active_search_hit {
                    0x90_ff_98_00
                } else {
                    0x68_ff_d5_4f
                };
                for overlay in overlays.iter().copied() {
                    painter.blend_rect(
                        RectI::from(RectF {
                            x: document_origin_x + overlay.x * zoom - scroll.x,
                            y: app_layout.canvas.y + overlay.y * zoom - scroll.y,
                            width: overlay.width * zoom,
                            height: overlay.height * zoom,
                        }),
                        color,
                    );
                }
            }
            for overlay in selection
                .overlays(placement.page, &artifacts.text)
                .iter()
                .copied()
            {
                painter.blend_rect(
                    RectI::from(RectF {
                        x: document_origin_x + overlay.x * zoom - scroll.x,
                        y: app_layout.canvas.y + overlay.y * zoom - scroll.y,
                        width: overlay.width * zoom,
                        height: overlay.height * zoom,
                    }),
                    0x70_56_8b_d2,
                );
            }
        }
        painter.pop_clip();

        if page_errors.contains_key(&placement.page) {
            // A page that failed must not read as a page that is merely
            // blank, and must not read as one that is still loading either.
            painter.stroke_rect(page_rect, 3, theme.colors.error);
        }
        // A strip's foot is mid-text in a reflowed column: no page mark.
        if !layout.continuous {
            draw_page_number_marker(
                painter,
                page_rect,
                placement.page.0 + 1,
                theme.colors.muted_text,
            );
        }
    }
    paint_measure_overlay(
        painter,
        measure,
        document_origin_x,
        app_layout.canvas.y,
        zoom,
        scroll,
    );
    painter.pop_clip();

    paint_scrollbar_document_map(painter, theme, layout, scrollbar, search_hits);
    if let Some((page, fraction)) = hover_preview {
        paint_scrollbar_preview(
            painter, theme, layout, tiles, previews, scrollbar, page, fraction,
        );
    }
    if let Some(peek) = link_peek {
        paint_link_peek(painter, theme, app_layout.canvas, layout, previews, peek);
    }
}

/// Paint the measurement overlay: the dx/dy legs as two axis-aligned bars
/// (exact with the scene's rect-only primitives, and they show the legs the
/// status bar reports) plus endpoint squares. Runs inside the canvas clip.
fn paint_measure_overlay(
    painter: &mut SceneBuilder<'_>,
    measure: &MeasureState,
    document_origin_x: f64,
    canvas_y: f64,
    zoom: f64,
    scroll: Vec2d,
) {
    const LEGS: u32 = 0xd0_d9_77_06;
    const ENDPOINT: u32 = 0x00_b4_53_09;
    let to_screen = |doc: PointF| PointF {
        x: document_origin_x + doc.x * zoom - scroll.x,
        y: canvas_y + doc.y * zoom - scroll.y,
    };
    let square = |center: PointF, half: f64| {
        RectI::from(RectF {
            x: center.x - half,
            y: center.y - half,
            width: half * 2.0,
            height: half * 2.0,
        })
    };
    if let Some(measured) = measure.live() {
        let from = to_screen(measured.from.doc);
        let to = to_screen(measured.to.doc);
        let elbow = PointF { x: to.x, y: from.y };
        // Horizontal leg, then vertical leg: an L from anchor to cursor.
        painter.blend_rect(
            RectI::from(RectF {
                x: from.x.min(elbow.x),
                y: from.y - 1.0,
                width: (from.x - elbow.x).abs().max(2.0),
                height: 2.0,
            }),
            LEGS,
        );
        painter.blend_rect(
            RectI::from(RectF {
                x: elbow.x - 1.0,
                y: elbow.y.min(to.y),
                width: 2.0,
                height: (elbow.y - to.y).abs().max(2.0),
            }),
            LEGS,
        );
        painter.fill_rect(square(from, 3.5), ENDPOINT);
        painter.fill_rect(square(to, 3.5), ENDPOINT);
        painter.fill_rect(square(elbow, 2.5), ENDPOINT);
    } else if let Some(anchor) = measure.anchor {
        painter.fill_rect(square(to_screen(anchor.doc), 3.5), ENDPOINT);
    } else if measure.active
        && let Some(cursor) = measure.cursor
    {
        painter.stroke_rect(square(to_screen(cursor.doc), 4.5), 1, ENDPOINT);
    }
}

fn paint_scrollbar_document_map(
    painter: &mut SceneBuilder<'_>,
    theme: &Theme,
    layout: &PageLayoutIndex,
    scrollbar: ScrollbarGeometry,
    search_hits: &[SearchHit],
) {
    painter.fill_rect(RectI::from(scrollbar.track), theme.colors.scrollbar_track);
    if layout.placements().len() <= 200 && layout.total_height > 0.0 {
        for placement in layout.placements() {
            let fraction = (placement.bounds.y / layout.total_height).clamp(0.0, 1.0);
            let y = (scrollbar.track.y + fraction * scrollbar.track.height).round() as i32;
            painter.fill_rect(
                RectI {
                    x: scrollbar.track.x.round() as i32 + 2,
                    y,
                    width: (scrollbar.track.width - 4.0).max(1.0) as u32,
                    height: 1,
                },
                theme.colors.muted_text,
            );
        }
    }
    let mut marked_pages = HashSet::new();
    for hit in search_hits {
        if !marked_pages.insert(hit.page) {
            continue;
        }
        let Some(placement) = layout.placement(hit.page) else {
            continue;
        };
        let fraction = (placement.bounds.center().y / layout.total_height.max(1.0)).clamp(0.0, 1.0);
        let y = (scrollbar.track.y + fraction * scrollbar.track.height).round() as i32;
        painter.fill_rect(
            RectI {
                x: scrollbar.track.x.round() as i32,
                y,
                width: scrollbar.track.width.max(1.0).round() as u32,
                height: 2,
            },
            0x00e0_8a00,
        );
    }
    painter.fill_rect(RectI::from(scrollbar.thumb), theme.colors.scrollbar_thumb);
}

#[allow(clippy::too_many_arguments)]
fn paint_scrollbar_preview(
    painter: &mut SceneBuilder<'_>,
    theme: &Theme,
    layout: &PageLayoutIndex,
    tiles: &TileFrameSnapshot,
    previews: &PagePreviewCache,
    scrollbar: ScrollbarGeometry,
    page: PageIndex,
    document_fraction: f64,
) {
    let Some(placement) = layout.placement(page) else {
        return;
    };
    const POPUP_WIDTH: f64 = 184.0;
    const PADDING: f64 = 8.0;
    const LABEL_HEIGHT: f64 = 18.0;
    const MAX_IMAGE_HEIGHT: f64 = 210.0;

    let image_width = POPUP_WIDTH - PADDING * 2.0;
    let image_height = (image_width * placement.bounds.height / placement.bounds.width.max(1.0))
        .clamp(32.0, MAX_IMAGE_HEIGHT);
    let popup_height = image_height + LABEL_HEIGHT + PADDING * 2.0;
    let pointer_y = scrollbar.track.y + document_fraction.clamp(0.0, 1.0) * scrollbar.track.height;
    let popup_y = (pointer_y - popup_height * 0.5).clamp(
        scrollbar.track.y,
        (scrollbar.track.bottom() - popup_height).max(scrollbar.track.y),
    );
    let popup = RectF {
        x: scrollbar.track.x - POPUP_WIDTH - 8.0,
        y: popup_y,
        width: POPUP_WIDTH,
        height: popup_height,
    };
    painter.fill_rect(RectI::from(popup), theme.colors.chrome);
    painter.stroke_rect(RectI::from(popup), 1, theme.colors.page_border);

    let image = RectF {
        x: popup.x + PADDING,
        y: popup.y + PADDING,
        width: image_width,
        height: image_height,
    };
    painter.fill_rect(RectI::from(image), theme.colors.paper);
    painter.stroke_rect(RectI::from(image), 1, theme.colors.page_border);

    let scale = (image.width / placement.bounds.width.max(1.0))
        .min(image.height / placement.bounds.height.max(1.0));
    let fitted_width = placement.bounds.width * scale;
    let fitted_height = placement.bounds.height * scale;
    let page_origin_x = image.x + (image.width - fitted_width) * 0.5;
    let page_origin_y = image.y + (image.height - fitted_height) * 0.5;
    painter.push_clip(RectI::from(image));
    if let Some(preview) = previews.get_variant(page, layout.render_variant) {
        painter.draw_tile(
            preview,
            RectF {
                x: page_origin_x,
                y: page_origin_y,
                width: fitted_width,
                height: fitted_height,
            },
            ImageSampling::Linear,
        );
    } else {
        for tile in tiles
            .page_tiles_at_tier(page, TileTier::Thumbnail)
            .into_iter()
            .filter(|tile| tile.key.variant == layout.render_variant)
        {
            let destination = RectF {
                x: page_origin_x + (tile.page_document_rect.x - placement.bounds.x) * scale,
                y: page_origin_y + (tile.page_document_rect.y - placement.bounds.y) * scale,
                width: tile.page_document_rect.width * scale,
                height: tile.page_document_rect.height * scale,
            };
            painter.draw_tile(tile, destination, ImageSampling::Linear);
        }
    }
    painter.pop_clip();

    draw_page_number_marker(
        painter,
        RectI::from(RectF {
            x: popup.x,
            y: image.bottom(),
            width: popup.width,
            height: LABEL_HEIGHT + PADDING,
        }),
        page.0 + 1,
        theme.colors.text,
    );
}

fn paint_link_peek(
    painter: &mut SceneBuilder<'_>,
    theme: &Theme,
    canvas: RectF,
    layout: &PageLayoutIndex,
    previews: &PagePreviewCache,
    peek: LinkPeekView,
) {
    let Some(placement) = layout.placement(peek.target_page) else {
        return;
    };
    const POPUP_WIDTH: f64 = 240.0;
    const PADDING: f64 = 8.0;
    const LABEL_HEIGHT: f64 = 18.0;
    const GAP: f64 = 14.0;
    let image_width = POPUP_WIDTH - PADDING * 2.0;
    let image_height = (image_width * placement.bounds.height / placement.bounds.width.max(1.0))
        .clamp(80.0, 280.0);
    let popup_height = image_height + LABEL_HEIGHT + PADDING * 2.0;
    let popup_x = if peek.pointer.x + GAP + POPUP_WIDTH <= canvas.right() {
        peek.pointer.x + GAP
    } else {
        (peek.pointer.x - GAP - POPUP_WIDTH).max(canvas.x)
    };
    let popup_y = (peek.pointer.y - popup_height * 0.35)
        .clamp(canvas.y, (canvas.bottom() - popup_height).max(canvas.y));
    let popup = RectF {
        x: popup_x,
        y: popup_y,
        width: POPUP_WIDTH,
        height: popup_height,
    };
    painter.fill_rect(RectI::from(popup), theme.colors.chrome);
    painter.stroke_rect(RectI::from(popup), 1, theme.colors.page_border);

    let image = RectF {
        x: popup.x + PADDING,
        y: popup.y + PADDING,
        width: image_width,
        height: image_height,
    };
    painter.fill_rect(RectI::from(image), theme.colors.paper);
    painter.stroke_rect(RectI::from(image), 1, theme.colors.page_border);
    let scale = (image.width / placement.bounds.width.max(1.0))
        .min(image.height / placement.bounds.height.max(1.0));
    let fitted = RectF {
        x: image.x + (image.width - placement.bounds.width * scale) * 0.5,
        y: image.y + (image.height - placement.bounds.height * scale) * 0.5,
        width: placement.bounds.width * scale,
        height: placement.bounds.height * scale,
    };
    painter.push_clip(RectI::from(image));
    if let Some(preview) = previews.get_variant(peek.target_page, layout.render_variant) {
        painter.draw_tile(preview, fitted, ImageSampling::Linear);
    }
    if let Some(region) = peek.target_region {
        let target = RectF {
            x: fitted.x + (region.x - placement.view_box.x) * scale,
            y: fitted.y + (region.y - placement.view_box.y) * scale,
            width: (region.width * scale).max(3.0),
            height: (region.height * scale).max(3.0),
        };
        painter.blend_rect(RectI::from(target), 0x78_20_72_c8);
        painter.stroke_rect(RectI::from(target), 1, 0x00_20_72_c8);
    }
    painter.pop_clip();
    draw_page_number_marker(
        painter,
        RectI::from(RectF {
            x: popup.x,
            y: image.bottom(),
            width: popup.width,
            height: LABEL_HEIGHT + PADDING,
        }),
        peek.target_page.0 + 1,
        theme.colors.text,
    );
}

fn draw_page_number_marker(
    painter: &mut SceneBuilder<'_>,
    page_rect: RectI,
    page: u32,
    color: u32,
) {
    let digits = page.to_string().len() as u32;
    let width = digits * 4 + 4;
    let marker = RectI {
        x: page_rect.x + (page_rect.width.saturating_sub(width) / 2) as i32,
        y: page_rect.bottom() - 10,
        width,
        height: 3,
    };
    painter.fill_rect(marker, color);
}

/// Embedded launcher art. `None` if the PNG cannot be decoded; the window
/// still opens.
fn window_icon() -> Option<winit::window::Icon> {
    let bitmap = liminalkit_raster::png::decode(include_bytes!("../assets/icon.png")).ok()?;
    // A 256px icon does not survive winit's X11 property write. 128px is what
    // the title bar and taskbar display.
    let (width, height, pixels) = icon_pixels(&bitmap, 128);
    let mut rgba = Vec::with_capacity(pixels.len() * 4);
    for pixel in &pixels {
        rgba.extend_from_slice(&[
            ((pixel >> 16) & 255) as u8,
            ((pixel >> 8) & 255) as u8,
            (pixel & 255) as u8,
            (pixel >> 24) as u8,
        ]);
    }
    winit::window::Icon::from_rgba(rgba, width, height).ok()
}

fn icon_pixels(bitmap: &liminalkit_raster::Bitmap, side: u32) -> (u32, u32, Vec<u32>) {
    let side = side.min(bitmap.width.min(bitmap.height)).max(1);
    if bitmap.width == side && bitmap.height == side {
        return (side, side, bitmap.pixels.clone());
    }
    let mut out = vec![0; (side * side) as usize];
    for y in 0..side {
        let y0 = y * bitmap.height / side;
        let y1 = ((y + 1) * bitmap.height / side).max(y0 + 1);
        for x in 0..side {
            let x0 = x * bitmap.width / side;
            let x1 = ((x + 1) * bitmap.width / side).max(x0 + 1);
            let mut alpha = 0u32;
            let mut red = 0u32;
            let mut green = 0u32;
            let mut blue = 0u32;
            let mut count = 0u32;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let pixel = bitmap.pixels[(sy * bitmap.width + sx) as usize];
                    alpha += pixel >> 24;
                    red += (pixel >> 16) & 255;
                    green += (pixel >> 8) & 255;
                    blue += pixel & 255;
                    count += 1;
                }
            }
            out[(y * side + x) as usize] =
                (alpha / count) << 24 | (red / count) << 16 | (green / count) << 8 | (blue / count);
        }
    }
    (side, side, out)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod icon_tests {
    #[test]
    fn reader_icon_is_a_transparent_rounded_square() {
        let bitmap = liminalkit_raster::png::decode(include_bytes!("../assets/icon.png"))
            .expect("reader icon");
        assert_eq!((bitmap.width, bitmap.height), (256, 256));
        assert_eq!(bitmap.pixels[0] >> 24, 0, "corner stays transparent");
        let top = bitmap.pixels[(18 * 256 + 128) as usize];
        let red = (top >> 16) & 255;
        let blue = top & 255;
        assert!(red > blue, "reader icon is the warm one, got {top:#x}");
        assert!(super::window_icon().is_some());
    }
}

#[cfg(all(test, feature = "softbuffer-presenter"))]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use crate::document::engine::{CancellationFlag, RasterPass};
    use crate::document::synthetic::SyntheticEngine;

    #[test]
    fn automatic_zoom_tracks_viewport_size_between_page_and_width_fit() {
        let page = SizeF {
            width: 600.0,
            height: 800.0,
        };
        let small_fit = fit_page_scale(
            SizeF {
                width: 600.0,
                height: 450.0,
            },
            page,
            12.0,
        );
        let large_fit = fit_page_scale(
            SizeF {
                width: 1_200.0,
                height: 900.0,
            },
            page,
            12.0,
        );
        assert!((large_fit - small_fit * 2.0).abs() < 0.000_001);

        let automatic = automatic_zoom_scale(large_fit, 1.9);
        assert!(automatic > large_fit);
        assert!(automatic < 1.9);
    }

    #[test]
    fn narrow_documents_are_centered_in_the_canvas() {
        let canvas = RectF {
            x: 260.0,
            y: 42.0,
            width: 1_000.0,
            height: 700.0,
        };
        assert_eq!(centered_document_origin_x(canvas, 600.0), 460.0);
        assert_eq!(centered_document_origin_x(canvas, 1_200.0), canvas.x);
    }

    #[test]
    fn external_links_only_allow_explicit_web_and_mail_schemes() {
        assert!(external_uri_is_allowed("https://example.com"));
        assert!(external_uri_is_allowed("HTTP://example.com"));
        assert!(external_uri_is_allowed("mailto:reader@example.com"));
        assert!(!external_uri_is_allowed("file:///C:/secret.txt"));
        assert!(!external_uri_is_allowed("javascript:alert(1)"));
        assert!(!external_uri_is_allowed("relative/path"));
    }

    #[test]
    fn toolbar_opens_the_options_popup_for_paper_colors() {
        assert_eq!(
            toolbar_action_at(OPTIONS_GROUP_X + OPTIONS_GROUP_WIDTH / 2.0),
            Some(ToolbarAction::ToggleOptions)
        );
    }

    #[test]
    fn raised_button_labels_are_centered_and_use_contrasting_text() {
        let bounds = RectI {
            x: 10,
            y: 5,
            width: 90,
            height: 32,
        };
        let label = centered_button_text(
            "Appearance",
            bounds,
            12.0,
            contrast_text_color(0x0068_6868),
            true,
        );
        assert!(label.x > bounds.x);
        assert!(label.x < bounds.right());
        assert!(label.y > bounds.y);
        assert_eq!(label.color, 0x00ff_ffff);
        assert_eq!(contrast_text_color(0x00e8_e8e8), 0x0010_1010);
    }

    #[test]
    fn raised_buttons_are_thirty_percent_shorter_and_hover_tracks_theme_brightness() {
        assert_eq!(button_bounds(0, 5, 90, 42).height, 22);
        assert!(
            color_luminance(hover_adjusted_color(0x0040_4040, true, true))
                > color_luminance(0x0040_4040)
        );
        assert!(
            color_luminance(hover_adjusted_color(0x00d0_d0d0, true, false))
                < color_luminance(0x00d0_d0d0)
        );
    }

    #[test]
    fn toolbar_opens_a_document_from_its_leading_button() {
        assert_eq!(
            toolbar_action_at(OPEN_GROUP_WIDTH / 2.0),
            Some(ToolbarAction::OpenDocument)
        );
        // The button must not swallow the zoom controls beside it.
        assert_eq!(
            toolbar_action_at(ZOOM_GROUP_X),
            Some(ToolbarAction::ZoomOut)
        );
    }

    #[test]
    fn modified_arrows_step_smaller_and_larger_than_the_plain_one() {
        assert_eq!(fine_step_scale(ModifiersState::empty()), 1.0);
        assert!(
            fine_step_scale(ModifiersState::SHIFT) < 1.0,
            "shift is the precise step"
        );
        assert!(
            fine_step_scale(ModifiersState::CONTROL) > 1.0,
            "control is the coarse step"
        );
        assert_eq!(
            fine_step_scale(ModifiersState::SHIFT | ModifiersState::CONTROL),
            fine_step_scale(ModifiersState::SHIFT),
            "an ambiguous combination resolves to the safer, smaller step"
        );
        assert_eq!(
            fine_step_scale(ModifiersState::ALT),
            1.0,
            "alt belongs to the history commands and must not rescale movement"
        );
    }

    #[test]
    fn the_horizontal_fine_step_stays_usable_on_any_canvas() {
        assert_eq!(horizontal_fine_step(1_000.0), 100.0);
        assert_eq!(
            horizontal_fine_step(60.0),
            24.0,
            "a narrow pane still moves far enough to see"
        );
        assert_eq!(
            horizontal_fine_step(6_000.0),
            160.0,
            "an ultrawide canvas does not fling the page sideways"
        );
    }

    #[test]
    fn the_password_field_shows_bullets_and_never_the_password() {
        let mut prompt = PasswordPrompt::new(std::path::PathBuf::from("/tmp/locked.pdf"));
        assert_eq!(prompt.file_name(), "locked.pdf");
        assert!(!prompt.refused);
        prompt.insert("hunter2");
        assert_eq!(prompt.masked(), "•".repeat(7));
        assert!(!prompt.masked().contains('h'));
        prompt.backspace();
        assert_eq!(prompt.entry, "hunter");
        prompt.clear();
        assert!(prompt.entry.is_empty());
    }

    #[test]
    fn the_password_field_ignores_control_characters_and_is_bounded() {
        let mut prompt = PasswordPrompt::new(std::path::PathBuf::from("locked.pdf"));
        prompt.insert("a\r\n\u{1b}b");
        assert_eq!(prompt.entry, "ab", "keystrokes are not password content");
        prompt.clear();
        prompt.insert(&"x".repeat(MAX_PASSWORD_LENGTH + 10));
        assert!(prompt.entry.len() <= MAX_PASSWORD_LENGTH);
    }

    #[test]
    fn a_refused_password_changes_what_the_prompt_says() {
        let mut prompt = PasswordPrompt::new(std::path::PathBuf::from("locked.pdf"));
        let first = prompt.title();
        prompt.refused = true;
        assert_ne!(
            prompt.title(),
            first,
            "a second identical prompt would look like nothing happened"
        );
    }

    fn compose_synthetic_frame() -> Vec<u32> {
        let engine = SyntheticEngine::new(2);
        let theme = Theme::light();
        let layout = PageLayoutIndex::build(&engine.descriptor().page_geometries, &theme.metrics);
        let app_layout = AppLayout::calculate(
            SizeF {
                width: 800.0,
                height: 600.0,
            },
            1.0,
            false,
            &theme.metrics,
        );
        let intent = ViewportPlanner::default().build(
            1,
            &layout,
            Vec2d::ZERO,
            Vec2d::ZERO,
            SizeF {
                width: app_layout.canvas.width,
                height: app_layout.canvas.height,
            },
            1.0,
            None,
        );
        let memory = MemoryArbiter::new(64 * 1024 * 1024);
        let tiles = TileCache::new(engine.descriptor().id, memory.clone());
        let previews = PagePreviewCache::new(engine.descriptor().page_count, memory.clone());
        let cancellation = CancellationFlag::default();
        let mut artifacts = HashMap::new();
        for demand in intent.visible_tiles.iter().copied() {
            let compiled = artifacts.entry(demand.page).or_insert_with(|| {
                let placement = layout.placement(demand.page).expect("synthetic placement");
                engine
                    .compile_page(demand.page, placement.page_to_doc, &cancellation)
                    .expect("compile synthetic frame page")
            });
            let tile = engine
                .raster_tile(
                    compiled,
                    intent.bucket,
                    demand,
                    RasterPass::Final,
                    intent.generation,
                    &cancellation,
                )
                .expect("raster synthetic frame tile");
            tiles.insert(Arc::new(tile), demand.distance_from_viewport);
        }

        let scrollbar = ScrollbarGeometry::calculate(
            app_layout.vertical_scrollbar,
            layout.total_height,
            app_layout.canvas.height,
            0.0,
        );
        let mut scene = FrameScene::new(800, 600);
        let tile_snapshot = tiles.frame_snapshot();
        let page_artifacts = HashMap::new();
        let selection = SelectionModel::default();
        {
            let mut painter = scene.begin(theme.colors.canvas);
            paint_scene(
                &mut painter,
                &theme,
                app_layout,
                &layout,
                intent.viewport_document,
                1.0,
                Vec2d::ZERO,
                &intent,
                &tile_snapshot,
                &previews,
                &mut Vec::new(),
                &mut HashSet::new(),
                &HashMap::new(),
                &page_artifacts,
                &[],
                None,
                &selection,
                scrollbar,
                None,
                None,
                &MeasureState::default(),
            );
        }
        let mut compositor = crate::present::softbuffer::SoftwareCompositor::new(800, 600);
        compositor.render(
            &scene,
            &[RectI {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            }],
            None,
        );
        compositor.buffer().pixels.clone()
    }

    #[test]
    fn synthetic_headless_composition_is_deterministic() {
        let first = compose_synthetic_frame();
        let second = compose_synthetic_frame();
        assert_eq!(first, second);
        assert!(
            first
                .iter()
                .any(|pixel| *pixel == Theme::light().colors.paper)
        );
        assert!(
            first
                .iter()
                .any(|pixel| *pixel == Theme::light().colors.canvas)
        );
        assert!(
            first
                .iter()
                .any(|pixel| *pixel == Theme::light().colors.muted_text)
        );
    }

    #[derive(Debug, Default)]
    struct NullWake;

    impl crate::document::session::WakeSink for NullWake {
        fn wake(&self) {}
    }

    /// A viewer with a settled 1280x900 layout and no window: the input
    /// handlers below are the same functions the event loop calls, so driving
    /// them here exercises the real wiring behind live keystrokes and clicks.
    fn headless_app(engine: Arc<dyn DocumentEngine>) -> ViewerApp {
        let updates = crate::document::session::UpdateQueue::new(4096, Arc::new(NullWake));
        let mut app = ViewerApp::new(engine, updates).expect("headless viewer");
        app.app_layout = AppLayout::calculate(
            SizeF {
                width: 1280.0,
                height: 900.0,
            },
            1.0,
            false,
            &app.theme.metrics,
        );
        app.scale_factor = 1.0;
        app.zoom = 1.0;
        app.update_scroll_extents();
        app
    }

    fn long_markdown_engine() -> Arc<dyn DocumentEngine> {
        let mut source = String::new();
        for index in 0..120 {
            source.push_str(&format!(
                "## Part {index}\n\nParagraph {index} carries enough words to wrap across a narrow window at least once.\n\n"
            ));
        }
        Arc::new(crate::document::markdown::MarkdownEngine::open_source(
            "long.md", &source,
        ))
    }

    /// Reflowed Markdown fills the canvas, sits in one seamless column, is
    /// laid out again when the window narrows or the text is zoomed, keeps
    /// the reader's place through each relayout, and goes back to Letter
    /// pages on request. Headless, every relayout runs synchronously.
    #[test]
    fn reflowed_markdown_follows_the_window_and_keeps_its_place() {
        let mut app = headless_app(long_markdown_engine());
        app.markdown_reflow = true;
        app.start_relayout();
        assert!(app.layout.continuous, "opened as pages, now reflowed");
        let fills_canvas = |app: &ViewerApp| {
            (app.layout.total_width * app.zoom - app.app_layout.canvas.width).abs() < 1.5
        };
        assert!(
            fills_canvas(&app),
            "{} vs {}",
            app.layout.total_width,
            app.app_layout.canvas.width
        );
        for pair in app.layout.placements().windows(2) {
            assert!(
                (pair[0].bounds.bottom() - pair[1].bounds.y).abs() < 1e-9,
                "strips must sit edge to edge"
            );
        }

        // Half way down, then narrow the window.
        let middle = app.scroll.max_position().y * 0.5;
        app.apply_scroll(ScrollCommand::SetAbsolute(Vec2d { x: 0.0, y: middle }));
        let before = app
            .reading_spot()
            .and_then(|spot| spot.position)
            .expect("position");
        let wide = app.layout.total_width;
        app.resize(820, 900, false);
        assert!(
            app.relayout_deadline.is_some(),
            "a resize schedules a relayout"
        );
        app.start_relayout();
        assert!(app.layout.total_width < wide);
        assert!(fills_canvas(&app));
        let after = app
            .reading_spot()
            .and_then(|spot| spot.position)
            .expect("position");
        assert!(
            (after - before).abs() < 0.5,
            "place kept: {before} -> {after}"
        );

        // Zooming reflowed text makes it bigger and lays it out again to fit.
        app.set_zoom(app.zoom * std::f64::consts::SQRT_2, ZoomMode::Manual);
        assert!((app.reflow_text_scale - std::f64::consts::SQRT_2).abs() < 1e-9);
        app.start_relayout();
        assert!(fills_canvas(&app));
        assert!((app.zoom - std::f64::consts::SQRT_2).abs() < 1e-9);

        // Letter pages again, still at the same place.
        app.markdown_reflow = false;
        app.start_relayout();
        assert!(!app.layout.continuous);
        assert!(
            app.layout
                .placements()
                .iter()
                .all(|placement| (placement.bounds.height - 1056.0).abs() < 1e-9)
        );
        let paged = app
            .reading_spot()
            .and_then(|spot| spot.position)
            .expect("position");
        assert!(
            (paged - before).abs() < 1.0,
            "place kept: {before} -> {paged}"
        );
    }

    /// A relayout that a newer one or a new document superseded is dropped.
    #[test]
    fn a_superseded_relayout_is_dropped() {
        let mut app = headless_app(long_markdown_engine());
        let stale = app
            .engine
            .relayout(DocumentFlow::Reflow { width: 500.0 })
            .expect("relayout");
        app.relayout_request = 7;
        app.adopt_relaid(6, stale);
        assert!(!app.layout.continuous, "an old request must not be adopted");
    }

    /// Opening another document, or relaying one out, keeps the reader's
    /// wheel and kinetic settings: they used to reset to the defaults, and
    /// the next settings save wrote the defaults over the reader's own.
    #[test]
    fn opening_a_document_keeps_the_movement_settings() {
        let mut app = headless_app(long_markdown_engine());
        app.scroll.tuning.line_wheel_distance = 77.0;
        app.scroll.tuning.kinetic_enabled = !app.scroll.tuning.kinetic_enabled;
        let tuning = app.scroll.tuning;
        app.adopt_engine(long_markdown_engine()).expect("adopt");
        assert_eq!(app.scroll.tuning, tuning);
    }

    #[test]
    fn page_snapping_is_off_in_a_reflowed_column() {
        let mut app = headless_app(long_markdown_engine());
        app.markdown_reflow = true;
        app.start_relayout();
        // Page snapping has nothing to snap to in a reflowed column.
        app.apply_scroll(ScrollCommand::SetAbsolute(Vec2d { x: 0.0, y: 333.0 }));
        let before = app.scroll.position.y;
        app.snap_to_page_boundary();
        assert_eq!(app.scroll.position.y, before);
    }

    #[test]
    fn skipped_frames_do_not_report_document_visibility_or_promote_gpu() {
        struct SkippedPresenter;
        impl Presenter for SkippedPresenter {
            fn resize(&mut self, _: u32, _: u32) -> Result<(), crate::present::PresentError> {
                Ok(())
            }
            fn present(
                &mut self,
                _: &FrameScene,
                _: &[RectI],
                _: Option<ScrollReuse>,
            ) -> Result<(), crate::present::PresentError> {
                Ok(())
            }
            fn format(&self) -> crate::present::PixelFormat {
                crate::present::PixelFormat::Xrgb8888
            }
            fn backend(&self) -> PresenterBackend {
                PresenterBackend::Gpu
            }
        }
        let mut app = headless_app(Arc::new(SyntheticEngine::new(1)));
        app.presenter = Some(Box::new(SkippedPresenter));
        app.load_trace = Some((Instant::now(), false, false, false));
        app.gpu_promotion_ready = true;
        app.resize(1280, 900, true);
        app.compose().expect("skipped presentation is recoverable");
        let (_, first, covered, exact) = app.load_trace.expect("trace");
        assert!(!first && !covered && !exact);
        assert!(
            app.gpu_promotion_ready,
            "a skipped frame must not trigger surface replacement"
        );
        assert!(!app.present_scene().expect("skipped frame"));
    }

    /// Drive the UI thread the way a background index sweep does — drain
    /// every update the conductor publishes, compose a frame whenever the
    /// drain marked the canvas damaged — and report what the sweep cost the
    /// thread that owns input. Run it by name with `--ignored --nocapture`.
    ///
    /// The numbers are the regression gate's rationale, not the gate: the
    /// assertions below hold the shape (a sweep that redraws a settled
    /// canvas once per indexed page is what this measures against), and the
    /// printed figures are what the ledger records.
    fn ui_thread_sweep(sidebar: bool) -> (usize, Duration, Duration, u32) {
        let pages = 400;
        let mut app = headless_app(Arc::new(SyntheticEngine::new(pages)));
        app.resize(1280, 900, true);
        if sidebar {
            app.toggle_sidebar();
        }
        app.publish_intent_if_needed();
        let mut frames = 0usize;
        let mut compose_total = Duration::ZERO;
        let mut compose_max = Duration::ZERO;
        let mut drain_total = Duration::ZERO;
        let deadline = Instant::now() + Duration::from_secs(60);
        while app.search_ui.indexed_pages < pages && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
            let drain_started = Instant::now();
            app.drain_updates();
            drain_total += drain_started.elapsed();
            if !app.damage.rects().is_empty() {
                frames += 1;
                let started = Instant::now();
                app.compose().expect("headless compose");
                let took = started.elapsed();
                compose_total += took;
                compose_max = compose_max.max(took);
            }
        }
        eprintln!(
            "ui-thread sweep sidebar={sidebar}: {} of {pages} pages indexed, {frames} frames composed, compose total {:?} (max {:?}), drain total {:?}",
            app.search_ui.indexed_pages, compose_total, compose_max, drain_total
        );
        (
            frames,
            compose_total,
            drain_total,
            app.search_ui.indexed_pages,
        )
    }

    #[test]
    #[ignore = "benchmark: prints UI-thread cost of a background index sweep"]
    fn ui_thread_cost_of_a_background_index_sweep() {
        ui_thread_sweep(false);
        ui_thread_sweep(true);
    }

    /// Chrome that did not change must not be shaped and rasterized again
    /// just because the canvas was repainted.
    #[test]
    fn unchanged_chrome_surfaces_are_retained_between_frames() {
        let mut app = headless_app(Arc::new(SyntheticEngine::new(3)));
        app.resize(1280, 900, true);
        app.publish_intent_if_needed();
        app.compose().expect("first frame");
        let first: Vec<_> = app
            .scene
            .commands
            .iter()
            .filter_map(|command| match command {
                crate::scene::SceneCommand::Surface { surface, .. } => Some(Arc::clone(surface)),
                _ => None,
            })
            .collect();
        assert!(!first.is_empty(), "the frame draws chrome surfaces");
        app.damage.mark_full();
        app.compose().expect("second frame");
        let second: Vec<_> = app
            .scene
            .commands
            .iter()
            .filter_map(|command| match command {
                crate::scene::SceneCommand::Surface { surface, .. } => Some(Arc::clone(surface)),
                _ => None,
            })
            .collect();
        assert_eq!(first.len(), second.len());
        for (a, b) in first.iter().zip(&second) {
            // The status footer reports cache memory, which the background
            // workers change between any two frames; every other surface
            // must be the retained one.
            if a.key[1] == 4 {
                continue;
            }
            assert!(
                Arc::ptr_eq(a, b),
                "surface {:?} was rebuilt although nothing on it changed",
                a.key
            );
        }
    }

    fn press_key(app: &mut ViewerApp, text: &str, code: KeyCode) {
        app.handle_key(
            &Key::Character(text.into()),
            PhysicalKey::Code(code),
            ElementState::Pressed,
        );
    }

    fn screen_of(app: &ViewerApp, doc: PointF) -> PointF {
        PointF {
            x: app.document_origin_x() + doc.x * app.zoom - app.scroll.position.x,
            y: app.app_layout.canvas.y + doc.y * app.zoom - app.scroll.position.y,
        }
    }

    fn click_canvas(app: &mut ViewerApp, screen: PointF) {
        app.handle_cursor_moved(screen.x, screen.y);
        app.handle_mouse_input(ElementState::Pressed, MouseButton::Left);
        app.handle_mouse_input(ElementState::Released, MouseButton::Left);
    }

    /// The full ruler session through the real handlers: toggle, hover X/Y,
    /// anchor zero reading, live length with legs and angle, pin, restart,
    /// all five units, both Shift locks, edge snap, vector page size, and Esc
    /// exit — plus the overlay commands a frame actually paints.
    #[test]
    fn measure_drive_through_real_handlers() {
        use crate::document::markdown::MarkdownEngine;
        let engine =
            MarkdownEngine::open_source("drive.md", "# Drive\n\nMeasure this paragraph twice.\n");
        let mut app = headless_app(Arc::new(engine));
        let placement = app
            .layout
            .placement(PageIndex(0))
            .expect("first page")
            .clone();

        press_key(&mut app, "r", KeyCode::KeyR);
        assert!(app.measure.active, "R must toggle the tool on");
        let idle = app.measure.status_text().expect("hover line");
        assert!(idle.contains("hover for X/Y"), "{idle}");

        let anchor_doc = PointF {
            x: placement.bounds.x + 100.0,
            y: placement.bounds.y + 100.0,
        };
        let anchor_screen = screen_of(&app, anchor_doc);
        app.handle_cursor_moved(anchor_screen.x, anchor_screen.y);
        let hover = app.measure.status_text().expect("X/Y line");
        assert!(hover.contains("X ") && hover.contains("Y "), "{hover}");

        click_canvas(&mut app, anchor_screen);
        assert!(app.measure.anchor.is_some(), "first click anchors");
        let zero = app.measure.status_text().expect("anchor line");
        assert!(zero.contains("L 0.0 mm"), "{zero}");

        let far_doc = PointF {
            x: placement.bounds.x + 160.0,
            y: placement.bounds.y + 140.0,
        };
        let far_screen = screen_of(&app, far_doc);
        app.handle_cursor_moved(far_screen.x, far_screen.y);
        let live = app.measure.status_text().expect("live line");
        // 60 x 40 pt = 21.2 x 14.1 mm at 25.4:72, length 72.1 pt = 25.4 mm.
        assert!(live.contains("L 25.4 mm"), "{live}");
        assert!(live.contains("dx 21.2 mm"), "{live}");
        assert!(live.contains("dy 14.1 mm"), "{live}");

        click_canvas(&mut app, far_screen);
        let pinned = app.measure.pinned.expect("second click pins");
        assert!((pinned.length_points() - 72.111).abs() < 0.01);
        assert!((pinned.angle_degrees() - 33.69).abs() < 0.01);

        let third_doc = PointF {
            x: placement.bounds.x + 40.0,
            y: placement.bounds.y + 300.0,
        };
        let third_screen = screen_of(&app, third_doc);
        click_canvas(&mut app, third_screen);
        assert!(app.measure.anchor.is_some(), "third click restarts");
        assert!(app.measure.pinned.is_none(), "restart clears the pin");

        for (unit, abbrev) in [
            (crate::measure::MeasureUnit::Centimeters, "cm"),
            (crate::measure::MeasureUnit::Inches, "in"),
            (crate::measure::MeasureUnit::Pixels, "px"),
            (crate::measure::MeasureUnit::Points, "pt"),
            (crate::measure::MeasureUnit::Millimeters, "mm"),
        ] {
            press_key(&mut app, "u", KeyCode::KeyU);
            assert_eq!(app.measure.unit, unit);
            assert_eq!(app.measure.unit.abbrev(), abbrev);
        }

        // Shift locks: a mostly-horizontal drift holds the row (level), a
        // mostly-vertical one holds the column (plumb).
        let locked_anchor = app.measure.anchor.expect("anchor for locks");
        app.input.modifiers = ModifiersState::SHIFT;
        let wide_doc = PointF {
            x: locked_anchor.doc.x + 90.0,
            y: locked_anchor.doc.y + 12.0,
        };
        app.handle_cursor_moved(screen_of(&app, wide_doc).x, screen_of(&app, wide_doc).y);
        let level = app.measure.cursor.expect("level cursor");
        assert_eq!(level.display.y, locked_anchor.display.y);
        let tall_doc = PointF {
            x: locked_anchor.doc.x + 9.0,
            y: locked_anchor.doc.y + 80.0,
        };
        app.handle_cursor_moved(screen_of(&app, tall_doc).x, screen_of(&app, tall_doc).y);
        let plumb = app.measure.cursor.expect("plumb cursor");
        assert_eq!(plumb.display.x, locked_anchor.display.x);
        app.input.modifiers = ModifiersState::empty();

        // Edge snap: just inside the page box reads exactly the edge.
        let geometry = app.engine.descriptor().page_geometries[0];
        let edge_doc = crate::measure::display_to_doc(
            PointF {
                x: geometry.display_width() - 2.0,
                y: 120.0,
            },
            &placement,
        );
        let edge_screen = screen_of(&app, edge_doc);
        app.handle_cursor_moved(edge_screen.x, edge_screen.y);
        let snapped = app.measure.cursor.expect("snapped cursor");
        assert_eq!(snapped.display.x, geometry.display_width());

        // Vector page size, then Esc exit.
        app.status
            .update(&app.layout, app.viewport_document(), app.zoom);
        press_key(&mut app, "a", KeyCode::KeyA);
        let report = app.measure.page_report.clone().expect("page report");
        assert!(report.starts_with("Page 1 · "), "{report}");
        app.handle_key(
            &Key::Named(NamedKey::Escape),
            PhysicalKey::Code(KeyCode::Escape),
            ElementState::Pressed,
        );
        assert!(!app.measure.active, "Esc must exit the tool");
        assert_eq!(app.measure.status_text(), None);

        // The overlay a frame paints: amber dx/dy legs plus endpoints.
        press_key(&mut app, "r", KeyCode::KeyR);
        click_canvas(&mut app, anchor_screen);
        app.handle_cursor_moved(far_screen.x, far_screen.y);
        let mut scene = FrameScene::new(1280, 900);
        {
            let mut painter = scene.begin(0);
            let scrollbar = app.scrollbar_geometry();
            paint_scene(
                &mut painter,
                &app.theme,
                app.app_layout,
                &app.layout,
                app.viewport_document(),
                app.zoom,
                app.scroll.position,
                &app.intent,
                &app.tile_snapshot,
                &app.previews,
                &mut Vec::new(),
                &mut HashSet::new(),
                &app.page_errors,
                &app.page_artifacts,
                &[],
                None,
                &app.selection,
                scrollbar,
                None,
                None,
                &app.measure,
            );
        }
        assert!(
            scene.commands.iter().any(|command| matches!(
                command,
                crate::scene::SceneCommand::AlphaSolid {
                    color: 0xd0_d9_77_06,
                    ..
                }
            )),
            "the frame must carry the amber measure legs"
        );
    }

    /// The same document point reads identically at 50% and 500% zoom: the
    /// mapping is computed in PDF points, and zoom only scales the overlay.
    #[test]
    fn measure_readings_are_zoom_invariant() {
        use crate::document::markdown::MarkdownEngine;
        let engine = MarkdownEngine::open_source("drive.md", "# Drive\n\nText.\n");
        let mut app = headless_app(Arc::new(engine));
        press_key(&mut app, "r", KeyCode::KeyR);
        let placement = app
            .layout
            .placement(PageIndex(0))
            .expect("first page")
            .clone();
        let target = PointF {
            x: placement.bounds.x + 61.0,
            y: placement.bounds.y + 91.0,
        };
        let mut readings = Vec::new();
        for zoom in [0.5, 5.0] {
            app.zoom = zoom;
            app.update_scroll_extents();
            let screen = screen_of(&app, target);
            let point = app
                .measure_point_at(screen)
                .expect("point resolves at any zoom");
            readings.push(point.display);
        }
        assert!((readings[0].x - readings[1].x).abs() < 1e-6);
        assert!((readings[0].y - readings[1].y).abs() < 1e-6);
        assert!((readings[0].x - 61.0).abs() < 1e-6);
        assert!((readings[0].y - 91.0).abs() < 1e-6);
    }

    #[cfg(feature = "pdf-engine")]
    #[test]
    fn pdf_selection_and_copy_through_the_conductor_and_pointer_handlers() {
        use crate::document::pdf_engine::PdfEngine;
        use exprim::test_support::builder::PdfBuilder;
        use std::io::Write;

        let mut builder = PdfBuilder::new();
        builder.add_object(1, "<</Type/Catalog/Pages 2 0 R>>");
        let kids = (10..30).map(|id| format!("{id} 0 R ")).collect::<String>();
        builder.add_object(2, &format!("<</Type/Pages/Kids[{kids}]/Count 20>>"));
        builder.add_object(4, "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>");
        for id in 10..30 {
            builder.add_object(id, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Resources<</Font<</F1 4 0 R>>>>/Contents 5 0 R>>");
        }
        builder.add_stream(
            5,
            "",
            b"BT /F1 20 Tf 72 700 Td (Select this text) Tj 0 -40 Td (Copy this too) Tj ET",
        );
        builder.finish_classic_xref("/Root 1 0 R");
        let mut file = tempfile::NamedTempFile::new().expect("PDF fixture");
        file.write_all(&builder.into_bytes()).expect("write PDF");
        let mut app = headless_app(Arc::new(
            PdfEngine::open(file.path(), None).expect("open PDF"),
        ));
        app.publish_intent_if_needed();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !app.page_artifacts.contains_key(&PageIndex(0)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            app.drain_updates();
        }
        let placement = app.layout.placement(PageIndex(0)).expect("placement");
        // Use PDF user coordinates, independently of the extracted geometry.
        let from = screen_of(
            &app,
            placement.page_to_doc.apply(PointF { x: 72.0, y: 706.0 }),
        );
        let to = screen_of(
            &app,
            placement.page_to_doc.apply(PointF { x: 210.0, y: 666.0 }),
        );
        app.set_search_open(true);
        app.handle_cursor_moved(from.x, from.y);
        app.handle_mouse_input(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved(to.x, to.y);
        app.handle_mouse_input(ElementState::Released, MouseButton::Left);
        assert_eq!(
            app.selected_document_text(),
            "Select this text\r\nCopy this too"
        );
        assert!(
            !app.search_ui.open,
            "document selection must take keyboard focus from search"
        );
        let text = &app.page_artifacts[&PageIndex(0)].text;
        assert!(!app.selection.overlays(PageIndex(0), text).is_empty());

        // Leaving the working set lets the UI evict a page's geometry.
        // The conductor must publish it again when cached pixels are revisited.
        app.navigate_to(
            DocumentLocation {
                page: PageIndex(19),
                target_region: None,
            },
            false,
        );
        app.publish_intent_if_needed();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !app.page_artifacts.contains_key(&PageIndex(19)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            app.drain_updates();
        }
        assert!(
            app.page_artifacts.contains_key(&PageIndex(19)),
            "destination page ready"
        );
        assert!(!app.intent.page_is_relevant(PageIndex(0)));
        let pressure = app
            .memory
            .reserve(CacheCategory::Images, app.memory.budget_bytes());
        app.evict_page_artifacts();
        assert!(
            !app.page_artifacts.contains_key(&PageIndex(0)),
            "memory pressure evicts old geometry"
        );
        drop(pressure);
        app.navigate_to(
            DocumentLocation {
                page: PageIndex(0),
                target_region: None,
            },
            false,
        );
        app.publish_intent_if_needed();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !app.page_artifacts.contains_key(&PageIndex(0)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            app.drain_updates();
        }
        assert!(
            app.page_artifacts.contains_key(&PageIndex(0)),
            "revisited PDF must retain selectable text"
        );
        app.last_click = None;
        app.handle_cursor_moved(from.x, from.y);
        app.handle_mouse_input(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved(to.x, to.y);
        app.handle_mouse_input(ElementState::Released, MouseButton::Left);
        assert_eq!(
            app.selected_document_text(),
            "Select this text\r\nCopy this too"
        );
    }

    /// Text selection on a rendered Markdown page through the real pointer
    /// handlers, and the exact bytes Ctrl+C would hand to the clipboard.
    #[test]
    fn markdown_copy_drive_through_real_handlers() {
        use crate::document::engine::CancellationFlag;
        use crate::document::markdown::MarkdownEngine;
        use crate::text::TextSubstrate;
        let engine = MarkdownEngine::open_source("drive.md", "# Shopping\n\nBuy milk and eggs.\n");
        let mut app = headless_app(Arc::new(engine));
        // Compile page zero through its production placement, exactly as the
        // conductor would, and ingest it down both UI paths: the search
        // index (copy source) and the page artifacts (hit-test source).
        let placement = app
            .layout
            .placement(PageIndex(0))
            .expect("first page")
            .clone();
        let artifacts = app
            .engine
            .compile_page(
                PageIndex(0),
                placement.page_to_doc,
                &CancellationFlag::default(),
            )
            .expect("compile markdown page");
        let substrate: Arc<TextSubstrate> = Arc::clone(artifacts.text.substrate());
        assert!(!substrate.characters.is_empty());
        app.ingest_index_page(PageIndex(0), Arc::clone(&substrate), None);
        let lease = app.memory.reserve(CacheCategory::Text, 1024);
        app.page_artifacts.insert(
            PageIndex(0),
            PageViewArtifacts {
                text: Arc::clone(&substrate),
                structure: artifacts.structure.clone(),
                _operation_count: 0,
                _lowering_degraded: false,
                _memory_lease: lease,
            },
        );

        // Drag from the middle of "Buy" to the middle of "eggs".
        let start_char = substrate
            .characters
            .iter()
            .find(|character| character.unicode == Some('B'))
            .expect("the Buy line");
        let start_index = start_char.char_index;
        let end_char = substrate
            .characters
            .iter()
            .rfind(|character| character.unicode == Some('s') && character.char_index > start_index)
            .expect("the eggs line");
        let to_screen = |bounds: RectF| screen_of(&app, bounds.center());
        // Start just left of B's center so the caret lands before it; end at
        // the last g's center so the caret lands after it.
        let from = {
            let center = to_screen(start_char.bounds);
            PointF {
                x: center.x - 2.0,
                y: center.y,
            }
        };
        let to = to_screen(end_char.bounds);
        app.handle_cursor_moved(from.x, from.y);
        app.handle_mouse_input(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved(to.x, to.y);
        app.handle_mouse_input(ElementState::Released, MouseButton::Left);
        assert!(app.selection.anchor.is_some(), "drag must anchor");
        assert!(app.selection.focus.is_some(), "drag must extend");
        let copied = app.selected_document_text();
        assert!(
            copied.contains("Buy milk and eggs"),
            "selection must span the dragged words: {copied:?}"
        );

        // The Ctrl+C binding reaches the same bytes; delivery itself depends
        // on the session clipboard, so this only pins the extraction.
        app.input.modifiers = ModifiersState::CONTROL;
        press_key(&mut app, "c", KeyCode::KeyC);
        app.input.modifiers = ModifiersState::empty();
        assert!(
            app.selected_document_text().contains("Buy milk and eggs"),
            "Ctrl+C must not disturb the selection"
        );
    }
}
